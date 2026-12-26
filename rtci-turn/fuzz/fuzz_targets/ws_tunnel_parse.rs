#![no_main]
//! Parser target: RFC 6455 WebSocket binary/control frame codec (`decode_frame`,
//! `decode_frame_with_limit`, `encode_frame`) and HTTP/1.1 WebSocket Upgrade request/response
//! parsers (`parse_upgrade_request`, `parse_upgrade_response`).

use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use rtci_turn::crypto::{RTCCrypto, RTCCryptoProvider};
use rtci_turn::proto::ws_tunnel::{
    decode_frame, decode_frame_with_limit, encode_frame, parse_upgrade_request,
    parse_upgrade_response,
};

static PROVIDER: OnceLock<Arc<dyn RTCCryptoProvider>> = OnceLock::new();

fn crypto() -> &'static dyn RTCCrypto {
    PROVIDER
        .get_or_init(|| rtci_turn::crypto::default_provider().expect("default crypto provider"))
        .crypto()
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. Frame decode loop + round-trip check for FIN=1 frames.
    let mut offset = 0usize;
    let mut frames = 0usize;
    while offset < data.len() && frames < 32 {
        match decode_frame(&data[offset..]) {
            Ok(Some((frame, consumed))) => {
                assert!(consumed > 0 && consumed <= data.len() - offset);
                if frame.fin {
                    let mask = if frame.masked {
                        Some([0x37, 0xFA, 0x21, 0x3D])
                    } else {
                        None
                    };
                    let encoded = encode_frame(frame.opcode, &frame.payload, mask);
                    let (reparsed, n) = decode_frame(&encoded)
                        .expect("re-encoded WebSocket frame must decode")
                        .expect("re-encoded WebSocket frame must be complete");
                    assert_eq!(n, encoded.len());
                    assert_eq!(reparsed, frame);
                }
                offset += consumed;
                frames += 1;
            }
            Ok(None) | Err(_) => break,
        }
    }

    // 2. Tighter payload limit check.
    let _ = decode_frame_with_limit(data, 1024);

    // 3. HTTP/1.1 Upgrade request parser + trailing WebSocket frame decode.
    if let Ok(Some(req)) = parse_upgrade_request(data) {
        assert!(req.consumed <= data.len());
        let _ = decode_frame(&data[req.consumed..]);
    }

    // 4. HTTP/1.1 101 Switching Protocols response parser + trailing frame decode.
    if let Ok(Some(resp)) = parse_upgrade_response(data, "dGhlIHNhbXBsZSBub25jZQ==", crypto()) {
        assert!(resp.consumed <= data.len());
        let _ = decode_frame(&data[resp.consumed..]);
    }
});
