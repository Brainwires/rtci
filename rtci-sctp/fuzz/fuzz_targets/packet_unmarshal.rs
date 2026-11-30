#![no_main]
//! The oracle is `rtci_sctp::fuzz_oracles::packet_unmarshal`, shared with the replay test of
//! `fuzz/regressions/packet_unmarshal/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_sctp::fuzz_oracles::packet_unmarshal(data));
