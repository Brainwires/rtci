//! What a FORWARD TSN costs the receiver for unordered data (perf-1, item 3). The chunk does
//! not say which streams its skipped unordered messages were on, so each one visited every
//! stream holding data: 2,000 streams each holding an ordered message waiting for its
//! predecessor, and 2,000 FORWARD TSNs that each move the cumulative TSN by one, were 4 million
//! visits (and a Readable event again for every readable stream, each time). Now a FORWARD
//! TSN visits the streams whose unordered data it changes (`forward_index`), counted by
//! `Association::forward_visits`.

use super::*;

const STREAMS: u16 = 2000;
const FORWARDS: u32 = 2000;
/// The stream holding one unordered fragment, which one FORWARD TSN skips.
const UNORDERED: u16 = 5000;

/// Every stream holds an ordered message numbered 1 (0 never comes); stream `UNORDERED`
/// holds a middle fragment at `FORWARDS / 2` above the cumulative TSN. Then each FORWARD TSN
/// moves the cumulative TSN by one: one of them visits `UNORDERED` and drops the fragment;
/// no other visit is needed, and no stream is announced again.
#[test]
fn a_forward_tsn_visits_only_the_streams_whose_unordered_data_it_skips() -> Result<()> {
    let mut a = create_association(TransportConfig::default());
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    a.use_forward_tsn = true;
    let base = a.peer_last_tsn;
    for i in 0..STREAMS {
        a.handle_data(&ChunkPayloadData {
            tsn: base.wrapping_add(1 + u32::from(i)),
            stream_identifier: i,
            stream_sequence_number: 1,
            beginning_fragment: true,
            ending_fragment: true,
            payload_type: PayloadProtocolIdentifier::Binary,
            user_data: Bytes::from_static(b"x"),
            ..Default::default()
        })?;
    }
    let cum = a.peer_last_tsn;
    assert_eq!(base.wrapping_add(u32::from(STREAMS)), cum, "precondition");
    let skipped = cum.wrapping_add(FORWARDS / 2);
    a.handle_data(&ChunkPayloadData {
        tsn: skipped,
        stream_identifier: UNORDERED,
        unordered: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"y"),
        ..Default::default()
    })?;
    assert_eq!(
        1,
        a.streams[&UNORDERED].get_num_bytes_in_reassembly_queue(),
        "precondition: the fragment is held"
    );
    while a.poll().is_some() {}

    let before = a.forward_visits;
    let mut readable = 0;
    for k in 1..=FORWARDS {
        a.handle_forward_tsn(&ChunkForwardTsn {
            new_cumulative_tsn: cum.wrapping_add(k),
            streams: vec![],
        })?;
        while let Some(event) = a.poll() {
            if matches!(event, Event::Stream(StreamEvent::Readable { .. })) {
                readable += 1;
            }
        }
    }
    let visits = a.forward_visits - before;
    assert_eq!(cum.wrapping_add(FORWARDS), a.peer_last_tsn);
    assert_eq!(
        0,
        a.streams
            .get(&UNORDERED)
            .map_or(0, |s| s.get_num_bytes_in_reassembly_queue()),
        "the fragment the FORWARD TSN skipped is dropped"
    );
    for i in 0..STREAMS {
        assert_eq!(
            1,
            a.streams[&i].get_num_bytes_in_reassembly_queue(),
            "stream {i}"
        );
    }
    let bound = FORWARDS as usize + 2;
    let every = FORWARDS as usize * (usize::from(STREAMS) + 1);
    eprintln!(
        "{FORWARDS} FORWARD TSNs over {} streams holding data: {visits} stream visits, \
         {readable} Readable events (bound {bound}; visiting every stream is about {every})",
        STREAMS + 1
    );
    assert!(
        visits <= bound,
        "{visits} stream visits for {FORWARDS} FORWARD TSNs, bound {bound} (every stream: {every})"
    );
    assert_eq!(0, readable, "no stream announced again");
    Ok(())
}
