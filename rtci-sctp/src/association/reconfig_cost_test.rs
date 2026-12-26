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
    assert_eq!(
        REQUESTS as usize,
        a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
        "precondition"
    );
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
    assert_eq!(
        1,
        a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
        "precondition: each performed"
    );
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
    assert_eq!(
        1,
        a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
        "precondition: each performed"
    );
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

/// The first fragment of an unordered message: a stream holding only it has nothing to read,
/// so a reset of the stream is performed at once.
fn first_fragment(tsn: u32, stream: u16) -> ChunkPayloadData {
    ChunkPayloadData {
        ending_fragment: false,
        ..message(tsn, stream, 0)
    }
}

/// DATA held on 1,000 streams for an every-stream request whose TSN is not reached, then 500
/// rounds of: an every-stream request for the TSN after the cumulative TSN, stored, and
/// performed by the DATA chunk that reaches it. Each round widens the TSNs the every-stream
/// requests leave released back to those of the first request, which releases nothing: no
/// held chunk lies in the TSNs gained, and none is looked at. Then the first request's TSN
/// is reached: everything held is delivered, each stream visited once.
#[test]
fn an_every_stream_request_performed_later_visits_only_what_it_releases() -> Result<()> {
    const STREAMS: u16 = 1000;
    const ROUNDS: u32 = 500;
    const GAP: u32 = 2000;
    const REACHER: u16 = 3000;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    let slt = base.wrapping_add(GAP);
    a.handle_reconfig(&outgoing(base.wrapping_add(1), slt, vec![]))?;
    for i in 0..STREAMS {
        a.handle_data(&message(
            slt.wrapping_add(1 + u32::from(i)),
            i,
            (i % 251) as u8,
        ))?;
    }
    assert_eq!(
        usize::from(STREAMS),
        a.held_reset_data.len(),
        "precondition: held"
    );

    let before = reset_work();
    for i in 0..ROUNDS {
        let tsn = base.wrapping_add(1 + i);
        a.handle_reconfig(&outgoing(base.wrapping_add(2 + i), tsn, vec![]))?;
        assert_eq!(
            2,
            a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
            "precondition: round {i} stored"
        );
        a.handle_data(&first_fragment(tsn, REACHER))?;
        assert_eq!(tsn, a.peer_last_tsn, "precondition: round {i} reached");
        assert_eq!(
            1,
            a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
            "precondition: round {i} performed"
        );
    }
    let work = reset_work() - before;
    assert_eq!(
        usize::from(STREAMS),
        a.held_reset_data.len(),
        "nothing released"
    );
    bound(
        "every-stream requests performed later with DATA held on 1000 streams",
        work,
        64 * ROUNDS as usize,
        usize::from(STREAMS) * 4 * ROUNDS as usize,
    );

    // The gap filled up to the first request's TSN: it is performed and releases all.
    let before = reset_work();
    for i in ROUNDS..GAP {
        a.handle_data(&first_fragment(base.wrapping_add(1 + i), REACHER))?;
    }
    let release = reset_work() - before;
    assert!(a.held_reset_data.is_empty(), "everything released");
    for i in 0..STREAMS {
        let chunks = a
            .stream(i)?
            .read_sctp()?
            .expect("the message held, delivered");
        let mut buf = [0u8; 4];
        let n = chunks.read(&mut buf)?;
        assert_eq!(&[(i % 251) as u8][..], &buf[..n], "stream {i}");
    }
    bound(
        "the first request reached: everything held released",
        release,
        8 * usize::from(STREAMS) + 2 * (GAP - ROUNDS) as usize + 64,
        usize::from(STREAMS),
    );
    Ok(())
}

/// 4,000 streams with nothing to read, then 60 every-stream requests whose TSN is not
/// reached: each is stored, and looks at no stream.
#[test]
fn an_every_stream_request_waiting_for_its_tsn_looks_at_no_stream() -> Result<()> {
    const STREAMS: u16 = 4000;
    const REQUESTS: u32 = 60;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&first_fragment(base.wrapping_add(1 + u32::from(i)), i))?;
    }
    let cum = a.peer_last_tsn;
    assert_eq!(usize::from(STREAMS), a.streams.len(), "precondition");
    let before = reset_work();
    for k in 0..REQUESTS {
        a.handle_reconfig(&outgoing(
            cum.wrapping_add(1 + k),
            cum.wrapping_add(10),
            vec![],
        ))?;
    }
    let work = reset_work() - before;
    assert_eq!(
        REQUESTS as usize,
        a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
        "precondition: each stored"
    );
    assert_eq!(usize::from(STREAMS), a.streams.len(), "none performed");
    bound(
        "every-stream requests waiting for their TSN over 4000 streams",
        work,
        REQUESTS as usize * (REQUESTS as usize + 16),
        REQUESTS as usize * usize::from(STREAMS),
    );
    Ok(())
}

/// 2,000 streams each holding a message the application has not read, and 60 every-stream
/// requests performed at once: each is kept for the 2,000 streams. Then the application
/// reads the streams one by one: each read performs each request's reset of that stream,
/// and none looks at the streams still to drain again.
#[test]
fn streams_still_to_drain_are_not_looked_at_again_as_others_drain() -> Result<()> {
    const STREAMS: u16 = 2000;
    const REQUESTS: u32 = 60;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    let cum = a.peer_last_tsn;
    let before = reset_work();
    for k in 0..REQUESTS {
        a.handle_reconfig(&outgoing(cum.wrapping_add(1 + k), cum, vec![]))?;
    }
    let kept = reset_work() - before;
    assert_eq!(
        REQUESTS as usize,
        a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
        "precondition: each kept"
    );
    eprintln!(
        "60 every-stream requests kept for 2000 streams to drain: {kept} reset work units \
         (each lists the streams once)"
    );

    let before = reset_work();
    for i in 0..STREAMS {
        let chunks = a.stream(i)?.read_sctp()?;
        assert!(
            chunks.is_some(),
            "precondition: stream {i} held its message"
        );
    }
    let work = reset_work() - before;
    assert!(
        a.reconfig
            .as_ref()
            .is_none_or(|r| r.reconfig_requests.is_empty()),
        "every request performed once its streams drained"
    );
    let n = usize::from(STREAMS) * REQUESTS as usize;
    bound(
        "2000 streams drained under 60 kept every-stream requests",
        work,
        8 * n,
        n * usize::from(STREAMS) / 2,
    );
    Ok(())
}

/// 4,000 streams, one of which has sent, then 60 Incoming SSN Reset Requests of the peer
/// naming no stream (every stream), and the send queue run: each request is handled, and its
/// resets leave, without a look at each stream.
#[test]
fn an_incoming_request_for_every_stream_looks_at_no_stream() -> Result<()> {
    const STREAMS: u16 = 4000;
    const REQUESTS: u32 = 60;
    let mut a = receiver();
    a.peer_supports_reconfig = true;
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    let now = Instant::now();
    a.stream(0)?.write_sctp(
        now,
        &Bytes::from_static(b"x"),
        PayloadProtocolIdentifier::Binary,
    )?;
    let _ = a.gather_outbound(now);
    assert_eq!(
        1, a.streams[&0].sequence_number,
        "precondition: stream 0 sent"
    );
    let rsn = a.peer_last_tsn.wrapping_add(1);
    let before = reset_work();
    for k in 0..REQUESTS {
        let packets = a.handle_reconfig(&chunk_of(ParamIncomingResetRequest {
            reconfig_request_sequence_number: rsn.wrapping_add(k),
            stream_identifiers: vec![],
        }))?;
        assert!(
            packets.is_empty(),
            "precondition: request {k} not answered at once"
        );
    }
    assert_eq!(
        REQUESTS as usize,
        a.reconfig
            .as_ref()
            .map_or(0, |r| r.incoming_resets_waiting.len()),
        "precondition: each accepted"
    );
    let _ = a.gather_outbound(now);
    let work = reset_work() - before;
    let answers = a.reconfig.as_ref().map_or(0, |r| {
        r.reconfig_queue.len() + usize::from(r.in_flight.is_some())
    });
    assert_eq!(
        REQUESTS as usize, answers,
        "precondition: each answered once its resets left"
    );
    bound(
        "60 Incoming SSN Reset Requests for every stream of 4000",
        work,
        16 * REQUESTS as usize,
        2 * usize::from(STREAMS) * REQUESTS as usize,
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
    let waiting: usize = a.reconfig.as_ref().map_or(0, |r| {
        r.reconfig_queue
            .iter()
            .map(|r| match r {
                OwnRequest::OutgoingReset { streams, .. } => streams.len(),
                _ => 0,
            })
            .sum()
    });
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
        a.reconfig
            .as_ref()
            .and_then(|r| r.reconfig_requests.values().next())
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
        a.recovery
            .as_ref()
            .map_or(0, |r| r.skipped_on_absent_streams.len()),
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
        a.recovery
            .as_ref()
            .map_or(0, |r| r.skipped_on_absent_streams.len()),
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
    a.reconfig_mut().in_flight = Some(reconfig::InFlightReconfig {
        rsn: 0,
        chunk: ChunkReconfig::default(),
        request: OwnRequest::OutgoingReset {
            streams: (0..SENT).map(|id| (id, None)).collect(),
            response_to: None,
        },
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
        a.reconfig
            .as_ref()
            .is_none_or(|r| r.incoming_resets_waiting.is_empty()),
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
        if a.reconfig
            .as_ref()
            .is_none_or(|r| r.incoming_resets_waiting.is_empty())
        {
            break;
        }
        a.gather_outbound(now);
    }
    let work = reset_work() - before;
    assert!(
        a.reconfig
            .as_ref()
            .is_none_or(|r| r.incoming_resets_waiting.is_empty()),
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

/// 2,000 streams each holding a message the application has not read, then 60 Outgoing SSN
/// Reset Requests of the peer for every stream, each performed and kept for the streams still
/// to drain (S4 a). Each used to copy the 2,000 streams into its list (120,000 units for the
/// 60, a few bytes of RE-CONFIG each); now each names them by when they began to drain, and
/// costs what a request naming one stream does. Drained, the streams are reset by each
/// request as before.
#[test]
fn an_every_stream_request_kept_for_streams_to_drain_copies_none_of_them() -> Result<()> {
    const STREAMS: u16 = 2000;
    const REQUESTS: u32 = 60;
    let mut a = receiver();
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    let cum = a.peer_last_tsn;
    let before = reset_work();
    for k in 0..REQUESTS {
        a.handle_reconfig(&outgoing(cum.wrapping_add(1 + k), cum, vec![]))?;
    }
    let work = reset_work() - before;
    assert_eq!(
        REQUESTS as usize,
        a.reconfig.as_ref().map_or(0, |r| r.reconfig_requests.len()),
        "precondition: each kept"
    );
    assert_eq!(
        REQUESTS as usize,
        a.reconfig.as_ref().map_or(0, |r| r.deferred_resets.len()),
        "precondition: each kept for the streams to drain"
    );
    bound(
        "60 every-stream requests kept for 2000 streams to drain",
        work,
        4 * REQUESTS as usize,
        usize::from(STREAMS) * REQUESTS as usize,
    );

    for i in 0..STREAMS {
        assert!(
            a.stream(i)?.read_sctp()?.is_some(),
            "precondition: stream {i} held its message"
        );
    }
    assert!(
        a.reconfig
            .as_ref()
            .is_none_or(|r| r.reconfig_requests.is_empty()),
        "every request performed once its streams drained"
    );
    assert!(
        a.reconfig.as_ref().is_none_or(
            |r| r.every_stream.drain_entered.is_empty() && r.deferred_listing.is_empty()
        )
    );
    Ok(())
}

fn response(rsn: u32, result: ReconfigResult) -> ChunkReconfig {
    chunk_of(ParamReconfigResponse {
        reconfig_response_sequence_number: rsn,
        result,
        next_tsns: None,
    })
}

/// 4,000 streams, one of which sends a message each round; each round the peer asks for the
/// reset of every stream of this side's (an Incoming SSN Reset Request naming none), this
/// side asks the peer to perform it (an Outgoing SSN Reset Request naming none), and the peer
/// answers that it did (S4 b). Each answer used to visit the 4,000 streams; now it visits
/// those it changes: the stream that sent.
#[test]
fn an_answer_to_the_reset_of_every_stream_visits_only_the_streams_it_changes() -> Result<()> {
    const STREAMS: u16 = 4000;
    const ROUNDS: u32 = 200;
    let mut a = receiver();
    a.peer_supports_reconfig = true;
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&message(base.wrapping_add(1 + u32::from(i)), i, 1))?;
    }
    let now = Instant::now();
    let rsn = a.peer_last_tsn.wrapping_add(1);
    let mut work = 0;
    for k in 0..ROUNDS {
        a.stream(0)?.write_sctp(
            now,
            &Bytes::from_static(b"x"),
            PayloadProtocolIdentifier::Binary,
        )?;
        let _ = a.gather_outbound(now);
        assert_eq!(
            1, a.streams[&0].sequence_number,
            "precondition: stream 0 sent"
        );
        a.handle_reconfig(&chunk_of(ParamIncomingResetRequest {
            reconfig_request_sequence_number: rsn.wrapping_add(k),
            stream_identifiers: vec![],
        }))?;
        let _ = a.gather_outbound(now);
        let _ = a.gather_outbound(now);
        assert!(
            matches!(
                a.reconfig
                    .as_ref()
                    .and_then(|r| r.in_flight.as_ref().map(|f| &f.request)),
                Some(OwnRequest::OutgoingReset { streams, .. }) if streams.is_empty()
            ),
            "precondition: round {k}: the reset of every stream is in flight"
        );
        let own = *a
            .reconfig
            .as_ref()
            .and_then(|r| r.in_flight.as_ref().map(|f| &f.rsn))
            .expect("a request in flight");
        let before = reset_work();
        a.handle_reconfig(&response(own, ReconfigResult::SuccessPerformed))?;
        work += reset_work() - before;
        assert!(
            a.reconfig.as_ref().is_none_or(|r| r.in_flight.is_none()),
            "round {k}: answered"
        );
        assert_eq!(
            0, a.streams[&0].sequence_number,
            "round {k}: the stream that sent starts over"
        );
        assert!(
            a.streams
                .values()
                .all(|s| !s.reset_pending_under(a.all_streams_reset)),
            "round {k}: no reset is pending"
        );
    }
    bound(
        "200 answers to the reset of every stream of 4000",
        work,
        8 * ROUNDS as usize,
        usize::from(STREAMS) * ROUNDS as usize,
    );
    Ok(())
}
