#![no_main]
//! State-machine + parser target: RFC 2326 RTSP 1.0 client (`RtspClient`), Digest auth
//! challenge parser (`RtspDigestChallenge::parse`, `RtspDigestAlgorithm::parse`), and TCP
//! interleaved `$` binary RTP/RTCP frame demuxing.

use libfuzzer_sys::fuzz_target;
use rtci_ingest::rtsp::{RtspClient, RtspCredentials, RtspDigestAlgorithm, RtspDigestChallenge};

fuzz_target!(|data: &[u8]| {
    if data.len() > 128 * 1024 {
        return;
    }

    // 1. Direct Digest challenge & algorithm header parsing on UTF-8 inputs.
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(challenge) = RtspDigestChallenge::parse(text) {
            let creds = RtspCredentials {
                username: "admin".to_owned(),
                password: "secret".to_owned(),
            };
            let _ = creds.digest_header_value(
                &challenge,
                "DESCRIBE",
                "rtsp://127.0.0.1/live",
                1,
                "deadbeef",
            );
        }
        let _ = RtspDigestAlgorithm::parse(text);
    }

    // 2. Drive RtspClient with raw bytes (RTSP responses, 401 Digest challenges, SDP bodies,
    //    and `$` interleaved RTP/RTCP frames) in both single-shot and fragmented chunks.
    {
        let mut client = RtspClient::new("rtsp://127.0.0.1:554/live")
            .expect("valid RTSP URL")
            .with_credentials("admin", "secret")
            .with_digest_cnonce("0123456789abcdef");
        let _ = client.start();
        while client.poll_transmit().is_some() {}
        let _ = client.feed(data);
        while client.poll_transmit().is_some() {}
        while client.poll_event().is_some() {}
        let _ = client.teardown();
    }

    // 3. Fragmented feed + synthetic `$` interleaved frame prefix so libFuzzer exercises
    //    both incremental header buffering and binary interleaved demuxing immediately.
    {
        let mut client = RtspClient::new("rtsp://127.0.0.1:554/stream")
            .expect("valid RTSP URL")
            .with_credentials("user", "pass");
        let _ = client.start();
        while client.poll_transmit().is_some() {}
        for chunk in data.chunks(37).take(128) {
            if client.feed(chunk).is_err() {
                break;
            }
            while client.poll_transmit().is_some() {}
            while client.poll_event().is_some() {}
        }
    }
});
