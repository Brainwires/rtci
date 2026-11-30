#![no_main]
//! The oracle is `rtci_sdp::fuzz_oracles::description_session_unmarshal`, shared with the replay test of
//! `fuzz/regressions/description_session_unmarshal/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_sdp::fuzz_oracles::description_session_unmarshal(data));
