#![no_main]
//! The oracle is `rtci_rtp::fuzz_oracles::parse_packet`, shared with the replay test of
//! `fuzz/regressions/parse_packet/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_rtp::fuzz_oracles::parse_packet(data));
