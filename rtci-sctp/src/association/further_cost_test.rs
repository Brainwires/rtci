//! Two more per-chunk passes a peer could make the association repeat (perf-1, the further
//! paths): with the receive window closed and nothing readable, every DATA chunk checked every
//! stream holding data for parts to deliver (`offer_partial_delivery`); and each stream reset
//! walked every message queued on the stream to number those still without numbers
//! (`PendingQueue::number_messages`), numbered or not; and each SSN/TSN reset of the peer's
//! numbered again every message queued with numbers (`PendingQueue::renumber`, RFC 6525
//! 5.2.4 G5), which every message of a stream reset with messages queued had.

use super::reconfig_cost_test::{message, outgoing, receiver};
use super::*;

/// 1,000 streams each holding a middle fragment (never readable in parts) fill the window
/// until it is closed with nothing readable (the one-byte threshold for parts); then 300 more
/// fragments: the streams are checked once, not once per chunk.
#[test]
fn a_closed_window_checks_each_stream_for_parts_once() -> Result<()> {
    const STREAMS: u16 = 1000;
    const MORE: u32 = 300;
    let mut a =
        create_association(TransportConfig::default().with_max_receive_buffer_size(16 * 1024));
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    let base = a.peer_last_tsn;
    let middle = |tsn: u32, stream: u16, len: usize| ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        unordered: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from(vec![1u8; len]),
        ..Default::default()
    };
    // Every other TSN: no fragment follows the TSN before it (none is an orphan).
    for i in 0..u32::from(STREAMS) {
        a.handle_data(&middle(base.wrapping_add(2 + 2 * i), i as u16, 16))?;
    }
    assert_eq!(
        1,
        a.partial_delivery_threshold(),
        "precondition: closed, nothing readable"
    );
    let before = a.offer_visits;
    let mut taken = 0;
    for j in 0..MORE {
        let tsn = base.wrapping_add(2 + 2 * u32::from(STREAMS) + 2 * j);
        a.handle_data(&middle(tsn, 5000, 1))?;
        taken += usize::from(a.payload_queue.get(tsn).is_some());
    }
    let visits = a.offer_visits - before;
    assert!(
        taken > 0,
        "precondition: fragments taken through the closed window"
    );
    let bound = usize::from(STREAMS) + MORE as usize + 2;
    let every = usize::from(STREAMS) * MORE as usize;
    eprintln!(
        "{MORE} chunks with the window closed over {STREAMS} streams: {visits} offer visits \
         (bound {bound}; every stream per chunk is about {every})"
    );
    assert!(
        visits <= bound,
        "{visits} offer visits, bound {bound} (per chunk: {every})"
    );
    Ok(())
}

/// 2,000 messages queued on stream 1 (none sent), then 300 rounds of the peer resetting
/// stream 1 and opening it again with a DATA chunk (read, so the next reset need not wait
/// for it): the queued messages are numbered as they reach the head of the queue, not walked
/// by any reset.
#[test]
fn a_stream_reset_walks_its_queued_messages_only_to_number_them() -> Result<()> {
    const QUEUED: u32 = 2000;
    const ROUNDS: u32 = 300;
    let mut a = receiver();
    let now = Instant::now();
    let ppi = PayloadProtocolIdentifier::Binary;
    a.open_stream(1, ppi)?;
    for _ in 0..QUEUED {
        a.stream(1)?
            .write_sctp(now, &Bytes::from_static(b"m"), ppi)?;
    }
    let base = a.peer_last_tsn;
    let before = a.pending_queue.numbering_walked;
    for k in 0..ROUNDS {
        let cum = a.peer_last_tsn;
        a.handle_reconfig(&outgoing(base.wrapping_add(1 + k), cum, vec![1]))?;
        assert!(
            !a.streams.contains_key(&1),
            "precondition: stream 1 reset in round {k}"
        );
        a.handle_data(&message(cum.wrapping_add(1), 1, 0))?;
        // The message is read: a stream holding a message not read yet is not reset until
        // it is (`streams_awaiting_drain`), and the next round's reset would wait for it.
        assert!(
            a.stream(1)?.read_sctp()?.is_some(),
            "precondition: the message reopened stream 1"
        );
    }
    let walked = a.pending_queue.numbering_walked - before;
    let bound = QUEUED as usize + 2 * ROUNDS as usize + 2;
    let every = QUEUED as usize * ROUNDS as usize;
    eprintln!(
        "{ROUNDS} resets of a stream with {QUEUED} messages queued: {walked} messages walked \
         (bound {bound}; walking the queue per reset is about {every})"
    );
    assert!(
        walked <= bound,
        "{walked} messages walked, bound {bound} (per reset: {every})"
    );
    Ok(())
}

/// 2,000 ordered messages queued on stream 1, which the peer resets (the messages go on,
/// numbered by the stream that wrote them), then 300 SSN/TSN Reset Requests of the peer's,
/// each performed at once (nothing is outstanding): each reset numbers the queue again from
/// 0 by visiting the stream once, not each message. The messages then leave numbered 0, 1,
/// 2, ... as numbering each of them again would have numbered them.
#[test]
fn an_ssn_tsn_reset_numbers_the_queued_messages_again_without_walking_them() -> Result<()> {
    const QUEUED: u16 = 2000;
    const ROUNDS: u32 = 300;
    let mut a = receiver();
    let now = Instant::now();
    let ppi = PayloadProtocolIdentifier::Binary;
    a.open_stream(1, ppi)?;
    for _ in 0..QUEUED {
        a.stream(1)?
            .write_sctp(now, &Bytes::from_static(b"m"), ppi)?;
    }
    let base = a.peer_last_tsn;
    a.handle_reconfig(&outgoing(base, base, vec![1]))?;
    assert!(
        !a.streams.contains_key(&1),
        "precondition: stream 1 reset with its messages queued"
    );
    let before = a.pending_queue.numbering_walked;
    let mut resets = 0;
    for k in 0..ROUNDS {
        a.handle_reconfig(&ChunkReconfig {
            param_a: Some(Box::new(
                crate::param::param_ssn_tsn_reset_request::ParamSsnTsnResetRequest {
                    reconfig_request_sequence_number: base.wrapping_add(1 + k),
                },
            )),
            param_b: None,
        })?;
        while let Some(event) = a.poll() {
            if matches!(
                event,
                Event::Reconfig(super::reconfig::ReconfigEvent::AssociationReset { .. })
            ) {
                resets += 1;
            }
        }
    }
    let walked = a.pending_queue.numbering_walked - before;
    assert_eq!(ROUNDS, resets, "precondition: each SSN/TSN reset performed");
    let bound = 4 * ROUNDS as usize + 4;
    let every = usize::from(QUEUED) * ROUNDS as usize;
    eprintln!(
        "{ROUNDS} SSN/TSN resets with {QUEUED} messages queued numbered: {walked} numbering \
         steps (bound {bound}; numbering each queued message again is about {every})"
    );
    assert!(
        walked <= bound,
        "{walked} numbering steps, bound {bound} (each message per reset: {every})"
    );
    for expected in 0..QUEUED {
        let c = a.pending_queue.peek().expect("a message queued").clone();
        assert!(!c.numbers_pending, "message {expected} leaves with numbers");
        assert_eq!(
            (expected, u32::from(expected)),
            (c.stream_sequence_number, c.mid),
            "the numbers of message {expected} after the resets"
        );
        assert!(a.pending_queue.pop(true, false).is_some());
    }
    Ok(())
}
