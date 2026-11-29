#![no_main]
//! The oracle is `rtci_dtls::fuzz_oracles::record_roundtrip`, shared with the replay test of
//! `fuzz/regressions/record_roundtrip/` (`src/fuzz_regressions_test.rs`).
//! Round trip of a DTLS 1.2 record: declared sizes, re-read, fixed point.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_dtls::fuzz_oracles::record_roundtrip(data));
