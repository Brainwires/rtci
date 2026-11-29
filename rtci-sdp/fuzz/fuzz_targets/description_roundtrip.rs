#![no_main]
//! The oracle is `rtci_sdp::fuzz_oracles::description_roundtrip`, shared with the replay test of
//! `fuzz/regressions/description_roundtrip/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_sdp::fuzz_oracles::description_roundtrip(data));
