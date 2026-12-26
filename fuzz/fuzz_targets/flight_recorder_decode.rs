#![no_main]
//! Parser + replayer target: binary `RTCIFLT1` flight-recorder trace decoder
//! (`FlightTrace::decode`, `FlightRecordFormat::V1::decode`), RFC 7983 datagram
//! payload scrubber (`scrub_datagram_payload`), and deterministic offline trace analysis
//! (`FlightReplayer::new`, `FlightReplayer::from_bytes`, `summary`, `events_in_window`).

use libfuzzer_sys::fuzz_target;
use rtci::observability::{
    FlightRecordFormat, FlightReplayer, FlightTrace, scrub_datagram_payload,
};

fuzz_target!(|data: &[u8]| {
    if data.len() > 256 * 1024 {
        return;
    }

    // 1. Payload scrubber must never panic and never alter buffer length.
    let mut scratch = data.to_vec();
    scrub_datagram_payload(&mut scratch);
    assert_eq!(scratch.len(), data.len());

    // 2. Binary RTCIFLT1 trace decoding + encode/decode round-trip + FlightReplayer analysis.
    if let Ok(trace) = FlightTrace::decode(data) {
        let reencoded = trace.encode();
        let reparsed =
            FlightTrace::decode(&reencoded).expect("re-encoded FlightTrace must decode cleanly");
        assert_eq!(reparsed.records().len(), trace.records().len());
        assert_eq!(reparsed.pinned_count(), trace.pinned_count());
        assert_eq!(reparsed.scrubbed(), trace.scrubbed());

        let mut replayer = FlightReplayer::new(trace);
        let _ = replayer.summary();
        let _ = replayer.events_in_window(0..u64::MAX);
        let mut steps = 0usize;
        while replayer.peek_event().is_some() && steps < 4096 {
            let _ = replayer.next_event();
            steps += 1;
        }
        replayer.reset();
    }

    // 3. Alternative entry points.
    let _ = FlightRecordFormat::V1.decode(data);
    let _ = FlightReplayer::from_bytes(data);
});
