//! What a peer's RE-CONFIG requests cost the receiver (perf-1, Batch B). A request names its
//! streams in a list: up to about 8,000 in a 16 KB chunk, and up to 64 requests are stored
//! while they wait for the peer's TSN or for the application to read. The lists were searched
//! element by element: for each DATA chunk, in each request stored (64 x 4,000 per chunk);
//! for each stream of a request, in the list of streams still to drain (n^2 per request); for
//! each stream skipped by a FORWARD TSN, in the list of a request (each request a pass over all
//! of them); for each stream wanted by an Incoming SSN Reset Request, in the list of this
//! side's request in flight, and in the list of generations noted. And each request performed
//! sorted and checked every DATA chunk held back for another request. Each case bounds the
//! units `reconfig::reset_work` counts (a request looked at, a stream number looked up, a
//! stream or a held chunk looked at for release) and prints the count.

use super::reconfig::reset_work;
use super::*;
use crate::param::param_incoming_reset_request::ParamIncomingResetRequest;

pub(super) fn receiver() -> Association {
    let mut a = create_association(TransportConfig::default());
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    a.use_forward_tsn = true;
    a.peer_rsn_window = None;
    a.cwnd = 1 << 20;
    a.rwnd = 1 << 20;
    a
}

fn chunk_of(param: impl Param + 'static) -> ChunkReconfig {
    ChunkReconfig {
        param_a: Some(Box::new(param)),
        param_b: None,
    }
}

/// The peer's Outgoing SSN Reset Request `rsn` for `streams`, its last TSN `slt`.
pub(super) fn outgoing(rsn: u32, slt: u32, streams: Vec<u16>) -> ChunkReconfig {
    chunk_of(ParamOutgoingResetRequest {
        reconfig_request_sequence_number: rsn,
        reconfig_response_sequence_number: 0,
        sender_last_tsn: slt,
        stream_identifiers: streams,
    })
}

/// A one-chunk unordered message of one byte.
pub(super) fn message(tsn: u32, stream: u16, byte: u8) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        unordered: true,
        beginning_fragment: true,
        ending_fragment: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from(vec![byte]),
        ..Default::default()
    }
}

fn bound(case: &str, work: usize, bound: usize, quadratic: usize) {
    eprintln!(
        "{case}: {work} reset work units (bound {bound}; the lists searched: about {quadratic})"
    );
    assert!(
        work <= bound,
        "{case}: {work} reset work units, bound {bound} (the lists searched: about {quadratic})"
    );
}

/// 64 requests stored, each naming 4,000 streams, none of them the one the DATA is for:
/// each DATA chunk looks at each request once, and looks the stream up in its set.
#[test]
fn a_data_chunk_looks_each_stored_request_up_once() -> Result<()> {
    const N: u32 = 4096;
    const REQUESTS: u32 = MAX_PENDING_RECONFIG_REQUESTS as u32;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    let slt = base.wrapping_add(100);
    let named: Vec<u16> = (1000..5000).collect();
    for i in 0..REQUESTS {
        a.handle_reconfig(&outgoing(base.wrapping_add(1 + i), slt, named.clone()))?;
    }
    assert_eq!(REQUESTS as usize, a.reconfig_requests.len(), "precondition");
    let before = reset_work();
    for i in 0..N {
        // Past the requests' last TSN, above a gap: each is asked about.
        a.handle_data(&message(base.wrapping_add(101 + i), 1, i as u8))?;
    }
    let work = reset_work() - before;
    assert!(
        a.held_reset_data.is_empty(),
        "stream 1 is named by no request"
    );
    bound(
        "DATA past 64 stored requests of 4000 streams",
        work,
        N as usize * (REQUESTS as usize + 1),
        N as usize * REQUESTS as usize * named.len(),
    );
    Ok(())
}

/// DATA held back on stream 1 for a request whose TSN is not reached, then 1,024 requests for
/// stream 1, each stored and performed when the next DATA chunk reaches its TSN: none releases
/// anything, and none looks at what is held. Then the TSN of the first is reached: everything
/// held is delivered, in TSN order, each chunk looked at once.
#[test]
fn a_request_performed_looks_only_at_the_streams_it_names() -> Result<()> {
    const HELD: u32 = 4096;
    const PERFORMED: u32 = 1024;
    const GAP: u32 = 2000;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    let slt = base.wrapping_add(GAP);
    a.handle_reconfig(&outgoing(base.wrapping_add(1), slt, vec![1]))?;
    for i in 0..HELD {
        a.handle_data(&message(slt.wrapping_add(1 + i), 1, (i % 251) as u8))?;
    }
    assert_eq!(HELD as usize, a.held_reset_data.len(), "precondition: held");

    let before = reset_work();
    for i in 0..PERFORMED {
        // Stored (its TSN is not reached), then performed by the DATA chunk that reaches it.
        let tsn = base.wrapping_add(1 + i);
        a.handle_reconfig(&outgoing(base.wrapping_add(2 + i), tsn, vec![1]))?;
        a.handle_data(&message(tsn, 2, 0))?;
        assert_eq!(tsn, a.peer_last_tsn, "precondition: request {i} reached");
    }
    let work = reset_work() - before;
    assert_eq!(1, a.reconfig_requests.len(), "precondition: each performed");
    assert_eq!(HELD as usize, a.held_reset_data.len(), "nothing released");
    bound(
        "requests performed later with DATA held for another",
        work,
        PERFORMED as usize * 24,
        PERFORMED as usize * HELD as usize,
    );

    // The gap filled up to the stored request's TSN: it is performed and releases all.
    let before = reset_work();
    for i in PERFORMED..GAP {
        a.handle_data(&message(base.wrapping_add(1 + i), 2, 0))?;
    }
    let release = reset_work() - before;
    assert!(a.held_reset_data.is_empty(), "everything released");
    let mut s = a.stream(1)?;
    for i in 0..HELD {
        let chunks = s
            .read_sctp()?
            .expect("a message held, delivered in TSN order");
        let mut buf = [0u8; 4];
        let n = chunks.read(&mut buf)?;
        assert_eq!(&[(i % 251) as u8][..], &buf[..n], "message {i}");
    }
    bound(
        "the request reached: everything held released",
        release,
        2 * HELD as usize + (GAP - PERFORMED) as usize + 64,
        HELD as usize,
    );
    Ok(())
}

/// DATA held on 1,000 streams for an every-stream request whose TSN is not reached, then 500
/// every-stream requests performed at once: a request stored and performed by one chunk
/// releases nothing held before it, and looks at none of it.
#[test]
fn an_every_stream_request_performed_at_once_looks_at_nothing_held() -> Result<()> {
    const STREAMS: u16 = 1000;
    const PERFORMED: u32 = 500;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    let slt = base.wrapping_add(10);
    a.handle_reconfig(&outgoing(base.wrapping_add(1), slt, vec![]))?;
    for i in 0..STREAMS {
        a.handle_data(&message(slt.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    assert_eq!(
        usize::from(STREAMS),
        a.held_reset_data.len(),
        "precondition: held"
    );
    let before = reset_work();
    for i in 0..PERFORMED {
        a.handle_reconfig(&outgoing(base.wrapping_add(2 + i), base, vec![]))?;
    }
    let work = reset_work() - before;
    assert_eq!(1, a.reconfig_requests.len(), "precondition: each performed");
    assert_eq!(
        usize::from(STREAMS),
        a.held_reset_data.len(),
        "nothing released"
    );
    bound(
        "every-stream requests performed at once with DATA held on 1000 streams",
        work,
        usize::from(STREAMS) + 8 * PERFORMED as usize,
        usize::from(STREAMS) * PERFORMED as usize,
    );
    Ok(())
}

/// 50 requests for 200 streams each (streams this side holds no state for), performed at
/// once: each is answered by resetting this side's direction too, and with a request in
/// flight the echoes join one waiting request of up to 10,000 streams. Each stream joining
/// is looked up in a set, not searched for in the list.
#[test]
fn echoed_streams_join_the_waiting_request_by_set() -> Result<()> {
    const REQUESTS: u16 = 50;
    const L: u16 = 200;
    let mut a = receiver();
    a.peer_supports_reconfig = true;
    let base = a.peer_last_tsn;
    let before = reset_work();
    for k in 0..REQUESTS {
        a.handle_reconfig(&outgoing(
            base.wrapping_add(1 + u32::from(k)),
            base,
            (10_000 + k * L..10_000 + (k + 1) * L).collect(),
        ))?;
    }
    let work = reset_work() - before;
    let waiting: usize = a
        .reconfig_queue
        .iter()
        .map(|r| match r {
            OwnRequest::OutgoingReset { streams, .. } => streams.len(),
            _ => 0,
        })
        .sum();
    assert!(
        waiting >= usize::from((REQUESTS - 2) * L),
        "precondition: the echoes wait in one request ({waiting} streams)"
    );
    let n = usize::from(REQUESTS) * usize::from(L);
    bound(
        "50 echoed resets of 200 streams joining one waiting request",
        work,
        5 * n,
        n * n / 2 / usize::from(L),
    );
    Ok(())
}

/// 2,000 streams that received a message, then 500 SSN/TSN Reset Requests of the peer, each
/// performed: the first resets the 2,000 streams' numbers, the others find no stream whose
/// numbers changed since, and visit none.
#[test]
fn an_ssn_tsn_reset_visits_only_the_streams_whose_numbers_changed() -> Result<()> {
    const STREAMS: u16 = 2000;
    const RESETS: u32 = 500;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    while a.poll().is_some() {}
    let before = reset_work();
    let mut resets = 0;
    for k in 0..RESETS {
        a.handle_reconfig(&chunk_of(
            crate::param::param_ssn_tsn_reset_request::ParamSsnTsnResetRequest {
                reconfig_request_sequence_number: base.wrapping_add(1 + k),
            },
        ))?;
        while let Some(event) = a.poll() {
            if matches!(
                event,
                Event::Reconfig(super::reconfig::ReconfigEvent::AssociationReset { .. })
            ) {
                resets += 1;
            }
        }
    }
    let work = reset_work() - before;
    assert_eq!(RESETS, resets, "precondition: each performed");
    bound(
        "500 SSN/TSN resets over 2000 streams",
        work,
        usize::from(STREAMS) + 8 * RESETS as usize,
        usize::from(STREAMS) * RESETS as usize,
    );
    Ok(())
}

/// A request for 2,000 streams that each hold a message the application has not read: each
/// is looked up once in the streams still to drain.
#[test]
fn the_streams_to_drain_are_looked_up_not_searched() -> Result<()> {
    const L: u16 = 2000;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    for i in 0..L {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    let cum = a.peer_last_tsn;
    assert_eq!(
        base.wrapping_add(u32::from(L)),
        cum,
        "precondition: all received"
    );
    let before = reset_work();
    a.handle_reconfig(&outgoing(base.wrapping_add(1), cum, (0..L).collect()))?;
    let work = reset_work() - before;
    assert_eq!(
        Some(usize::from(L)),
        a.reconfig_requests
            .values()
            .next()
            .map(|p| p.stream_identifiers.len()),
        "precondition: every stream still to drain"
    );
    bound(
        "a request for 2000 streams to drain",
        work,
        5 * usize::from(L),
        usize::from(L) * usize::from(L),
    );
    Ok(())
}

/// 4,096 streams skipped by a FORWARD TSN before any of them existed, then 1,024 requests for
/// one other stream each, performed at once: each takes out its own stream's entries, not a
/// pass over every stream remembered.
#[test]
fn a_request_takes_out_only_its_streams_from_those_skipped() -> Result<()> {
    const K: u16 = 4096;
    const PERFORMED: u16 = 1024;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    a.handle_forward_tsn(&ChunkForwardTsn {
        new_cumulative_tsn: base.wrapping_add(1),
        streams: (0..K)
            .map(|i| ChunkForwardTsnStream {
                identifier: 1000 + i,
                sequence: 3,
            })
            .collect(),
    })?;
    assert_eq!(
        usize::from(K),
        a.skipped_on_absent_streams.len(),
        "precondition"
    );
    let cum = a.peer_last_tsn;
    let before = reset_work();
    for i in 0..PERFORMED {
        a.handle_reconfig(&outgoing(
            base.wrapping_add(1 + u32::from(i)),
            cum,
            vec![20_000 + i],
        ))?;
    }
    let work = reset_work() - before;
    assert_eq!(
        usize::from(K),
        a.skipped_on_absent_streams.len(),
        "none named"
    );
    bound(
        "requests performed with 4096 skipped streams remembered",
        work,
        usize::from(PERFORMED) * 8,
        usize::from(PERFORMED) * usize::from(K),
    );
    Ok(())
}

/// This side's request for 600 streams in flight, and the peer's Incoming SSN Reset Request
/// naming the last of them 8,000 times: covered, answered "Nothing to do", each stream
/// looked up once.
#[test]
fn an_incoming_request_is_checked_against_the_request_in_flight_by_set() -> Result<()> {
    const SENT: u16 = 600;
    const WANTED: usize = 8000;
    let mut a = receiver();
    a.reconfig_in_flight = Some(OwnRequest::OutgoingReset {
        streams: (0..SENT).map(|id| (id, None)).collect(),
        response_to: None,
    });
    let rsn = a.peer_last_tsn.wrapping_add(1);
    let before = reset_work();
    let packets = a.handle_reconfig(&chunk_of(ParamIncomingResetRequest {
        reconfig_request_sequence_number: rsn,
        stream_identifiers: vec![SENT - 1; WANTED],
    }))?;
    let work = reset_work() - before;
    assert!(!packets.is_empty(), "precondition: answered");
    assert!(
        a.incoming_resets_waiting.is_empty(),
        "covered: nothing to do"
    );
    bound(
        "an Incoming SSN Reset Request against the request in flight",
        work,
        2 * (usize::from(SENT) + WANTED),
        usize::from(SENT) * WANTED,
    );
    Ok(())
}

/// The peer's Incoming SSN Reset Request for 4,000 streams this side holds: the answer
/// copies its stream numbers with their generations, each looked up once.
#[test]
fn the_answer_to_an_incoming_request_looks_each_generation_up_once() -> Result<()> {
    const W: u16 = 4000;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    for i in 0..W {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    // One stream has sent: the request is not "Nothing to do".
    if let Some(s) = a.streams.get_mut(&0) {
        s.sequence_number = 1;
    }
    let rsn = a.peer_last_tsn.wrapping_add(1);
    let before = reset_work();
    a.handle_reconfig(&chunk_of(ParamIncomingResetRequest {
        reconfig_request_sequence_number: rsn,
        stream_identifiers: (0..W).collect(),
    }))?;
    let now = Instant::now();
    for _ in 0..100 {
        if a.incoming_resets_waiting.is_empty() {
            break;
        }
        a.gather_outbound(now);
    }
    let work = reset_work() - before;
    assert!(
        a.incoming_resets_waiting.is_empty(),
        "precondition: the answer was sent"
    );
    bound(
        "the answer to an Incoming SSN Reset Request for 4000 streams",
        work,
        3 * usize::from(W),
        usize::from(W) * usize::from(W) / 2,
    );
    Ok(())
}
