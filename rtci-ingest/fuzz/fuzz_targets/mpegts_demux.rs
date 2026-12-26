#![no_main]
//! State-machine + parser target: 188-byte MPEG-TS PAT/PMT/PES demuxer (`MpegTsDemuxer`)
//! and PES header/timestamp parsers (`parse_pes_packet`, `parse_pes_timestamp`).

use libfuzzer_sys::fuzz_target;
use rtci_ingest::mpegts::{MpegTsDemuxer, parse_pes_packet, parse_pes_timestamp};

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }

    // 1. Direct PES timestamp & PES packet parsers.
    let _ = parse_pes_timestamp(data);
    let _ = parse_pes_packet(data);

    // 2. Single-shot MPEG-TS demux + flush.
    {
        let mut demux = MpegTsDemuxer::new();
        let _ = demux.feed(data);
        let _ = demux.flush();
        while demux.poll_event().is_some() {}
    }

    // 3. Unaligned/fragmented feed to exercise sync-byte (0x47) resynchronization across reads.
    {
        let mut demux = MpegTsDemuxer::new();
        for chunk in data.chunks(53).take(128) {
            if demux.feed(chunk).is_err() {
                break;
            }
            while demux.poll_event().is_some() {}
        }
        let _ = demux.flush();
        while demux.poll_event().is_some() {}
    }
});
