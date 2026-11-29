#![no_main]
//! The oracle is `rtci_dtls::fuzz_oracles::handshake_handshake_message_certificate_unmarshal`, shared with the replay test of
//! `fuzz/regressions/handshake_handshake_message_certificate_unmarshal/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    rtci_dtls::fuzz_oracles::handshake_handshake_message_certificate_unmarshal(data)
});
