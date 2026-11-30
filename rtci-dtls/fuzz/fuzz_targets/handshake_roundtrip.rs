#![no_main]
//! The oracle is `rtci_dtls::fuzz_oracles::handshake_roundtrip`, shared with the replay test of
//! `fuzz/regressions/handshake_roundtrip/` (`src/fuzz_regressions_test.rs`).
//! Round trip of a DTLS 1.2 handshake message: declared sizes, re-read, fixed point.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_dtls::fuzz_oracles::handshake_roundtrip(data));
