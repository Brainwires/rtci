//! The I bit (RFC 7053, RFC 9260 3.3.1) on the last DATA chunk after which the sender can send
//! nothing more before its SACK: nothing more queued, a full congestion or receiver window, a
//! stream reset under way, a SHUTDOWN waiting. Without it the receiver holds its SACK for up
//! to `sack_delay` (200 ms) after a lone packet (RFC 9260 6.2), and the sender waits that long
//! to learn its data arrived. Measured here on a link of 10 ms each way, in virtual time.

use super::*;
use crate::endpoint::link_test::Link;
use std::cell::RefCell;
use std::rc::Rc;

const PPI: PayloadProtocolIdentifier = PayloadProtocolIdentifier::Binary;

/// A connected link (10 ms each way) left idle for a second, so nothing is outstanding.
fn idle_link() -> Link {
    let mut link = Link::new(TransportConfig::default(), TransportConfig::default(), 7);
    link.connect();
    link.run_for(Duration::from_secs(1));
    link
}

fn write(link: &mut Link, from_client: bool, stream: u16, data: &[u8]) {
    let now = link.now;
    let peer = if from_client {
        &mut link.client
    } else {
        &mut link.server
    };
    let association = peer.conn();
    let mut s = match association.stream(stream) {
        Ok(s) => s,
        Err(_) => association.open_stream(stream, PPI).unwrap(),
    };
    s.write_sctp(now, &Bytes::copy_from_slice(data), PPI)
        .unwrap();
}

/// Every DATA chunk on the link: (from the client, whether it has the I bit).
fn capture_data(link: &mut Link) -> Rc<RefCell<Vec<(bool, bool)>>> {
    let seen: Rc<RefCell<Vec<(bool, bool)>>> = Rc::default();
    let record = seen.clone();
    link.filter = Some(Box::new(move |from_client, datagram: &Bytes| {
        for chunk in Packet::unmarshal(datagram).unwrap().chunks {
            if let Some(data) = chunk.as_any().downcast_ref::<ChunkPayloadData>() {
                record.borrow_mut().push((from_client, data.immediate_sack));
            }
        }
        false
    }));
    seen
}

/// How many datagrams with a SACK each side sent: `[client, server]`.
fn count_sacks(link: &mut Link) -> Rc<RefCell<[usize; 2]>> {
    let sacks: Rc<RefCell<[usize; 2]>> = Rc::default();
    let record = sacks.clone();
    link.filter = Some(Box::new(move |from_client, datagram: &Bytes| {
        if Packet::unmarshal(datagram)
            .unwrap()
            .chunks
            .iter()
            .any(|chunk| chunk.as_any().is::<ChunkSelectiveAck>())
        {
            record.borrow_mut()[usize::from(!from_client)] += 1;
        }
        false
    }));
    sacks
}

/// RFC 7053 4: a sender that has sent all it had (the SCTP_SENDER_DRY_EVENT case) learns that
/// it arrived one round trip later, not after the receiver's delayed-SACK timer: a 100-octet
/// message on an idle association is acknowledged 20 ms after it was written (the round trip),
/// where a SACK held for `sack_delay` came 220 ms after (10 + 200 + 10).
#[test]
fn a_lone_message_is_acknowledged_a_round_trip_after_it_was_sent() {
    let mut link = idle_link();
    let data = capture_data(&mut link);
    let start = link.now;
    write(&mut link, true, 1, &[1; 100]);
    let deadline = link.now + Duration::from_secs(2);
    assert!(link.run_until(deadline, |l| {
        !l.server.received.is_empty() && l.client.conn().inflight_queue.is_empty()
    }));
    let acknowledged = link.now - start;
    println!("SCTP-IMMEDIATE-SACK lone message acknowledged after {acknowledged:?}");
    assert_eq!(
        vec![(true, true)],
        *data.borrow(),
        "one DATA chunk, with the I bit"
    );
    assert!(
        acknowledged <= Duration::from_millis(25),
        "acknowledged after {acknowledged:?}"
    );
}

/// A request of one packet and its response of one packet: the response leaves as soon as the
/// request is read, and each side learns its message arrived a round trip after sending it.
/// Both are acknowledged 30 ms after the request was written (request out, response back, the
/// response's SACK out). With delayed SACKs the response left without one (only a SACK that is
/// due goes with DATA), the request was acknowledged 220 ms in and the response 230 ms in.
#[test]
fn a_request_and_its_response_are_acknowledged_without_the_delayed_sack_timer() {
    let mut link = idle_link();
    let data = capture_data(&mut link);
    let start = link.now;
    write(&mut link, true, 1, b"request");
    let deadline = link.now + Duration::from_secs(2);
    assert!(link.run_until(deadline, |l| !l.server.received.is_empty()));
    write(&mut link, false, 1, b"response");
    assert!(link.run_until(deadline, |l| !l.client.received.is_empty()));
    let answered = link.now - start;
    assert!(link.run_until(deadline, |l| {
        l.client.conn().inflight_queue.is_empty() && l.server.conn().inflight_queue.is_empty()
    }));
    let settled = link.now - start;
    println!(
        "SCTP-IMMEDIATE-SACK request/response: answered after {answered:?}, both acknowledged \
         after {settled:?}"
    );
    assert_eq!(vec![(true, true), (false, true)], *data.borrow());
    assert_eq!(
        Duration::from_millis(20),
        answered,
        "unchanged: one round trip"
    );
    assert!(
        settled <= Duration::from_millis(35),
        "both acknowledged after {settled:?}"
    );
}

/// The I bit goes on the last chunk of a pass only: two messages sent together, the first
/// without it; and on the chunk that fills the receiver's window although more is queued.
#[test]
fn only_the_chunk_after_which_nothing_can_follow_asks_for_an_immediate_sack() -> Result<()> {
    let mut a = timed_test_association();
    let now = Instant::now();
    {
        let mut s = a.open_stream(1, PPI)?;
        s.write_sctp(now, &Bytes::from_static(b"one"), PPI)?;
        s.write_sctp(now, &Bytes::from_static(b"two"), PPI)?;
    }
    let sent = transmitted_data(&a.gather_outbound(now).0);
    assert_eq!(
        vec![false, true],
        sent.iter().map(|c| c.immediate_sack).collect::<Vec<_>>()
    );

    // The peer's window holds one more 100-octet message of the three queued.
    {
        let mut s = a.stream(1)?;
        for _ in 0..3 {
            s.write_sctp(now, &Bytes::from(vec![9u8; 100]), PPI)?;
        }
    }
    a.rwnd = 150;
    let sent = transmitted_data(&a.gather_outbound(now).0);
    assert_eq!(1, sent.len());
    assert!(sent[0].immediate_sack, "the receiver window is full");
    Ok(())
}

/// What the I bit costs an application-limited sender: a SACK for each of its packets instead
/// of one for every second (RFC 9260 6.2). Fifty 100-octet messages, one every 20 ms: the
/// receiver sends 50 SACKs (25 with the SACK delayed); the sender sends none.
#[test]
fn an_application_limited_sender_gets_a_sack_per_packet() {
    let mut link = idle_link();
    let sacks = count_sacks(&mut link);
    for _ in 0..50 {
        write(&mut link, true, 1, &[3; 100]);
        link.run_for(Duration::from_millis(20));
    }
    link.run_for(Duration::from_secs(1));
    assert_eq!(50, link.server.received.len());
    let [client, server] = *sacks.borrow();
    println!("SCTP-IMMEDIATE-SACK 50 messages 20 ms apart: SACKs client {client}, server {server}");
    assert_eq!(0, client);
    assert_eq!(50, server);
}
