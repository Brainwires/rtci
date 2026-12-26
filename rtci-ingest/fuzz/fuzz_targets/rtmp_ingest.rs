#![no_main]
//! State-machine + parser target: RTMP 1.0 ingest server (`RtmpIngest`), RTMP publisher
//! (`RtmpPublisher`), and AMF0 value/sequence codecs (`decode_amf0`, `decode_amf0_sequence`,
//! `encode_amf0`).

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use rtci_ingest::rtmp::{RtmpIngest, decode_amf0, decode_amf0_sequence, encode_amf0};
use rtci_ingest::rtmp_client::RtmpPublisher;

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }

    // 1. Direct AMF0 single-value & sequence decoding + re-encoding.
    if let Ok((val, consumed)) = decode_amf0(data) {
        assert!(consumed <= data.len());
        let mut buf = BytesMut::new();
        encode_amf0(&val, &mut buf);
        let _ = decode_amf0(&buf);
    }
    if let Ok(vals) = decode_amf0_sequence(data) {
        let mut buf = BytesMut::new();
        for v in vals.iter().take(64) {
            encode_amf0(v, &mut buf);
        }
    }

    // 2. RTMP ingest server: single-shot feed + segmented chunked feed.
    {
        let mut ingest = RtmpIngest::new();
        let _ = ingest.feed(data);
        while ingest.poll_transmit().is_some() {}
        while ingest.poll_event().is_some() {}
    }
    {
        let mut ingest = RtmpIngest::new();
        for chunk in data.chunks(128).take(128) {
            if ingest.feed(chunk).is_err() {
                break;
            }
            while ingest.poll_transmit().is_some() {}
            while ingest.poll_event().is_some() {}
        }
    }

    // 3. RTMP outbound publisher server-response parser.
    {
        let mut pub_client = RtmpPublisher::new("live", "fuzz-stream");
        let _ = pub_client.start();
        while pub_client.poll_transmit().is_some() {}
        let _ = pub_client.feed(data);
        while pub_client.poll_transmit().is_some() {}
        while pub_client.poll_event().is_some() {}
    }
});
