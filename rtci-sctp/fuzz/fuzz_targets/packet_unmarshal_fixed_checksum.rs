#![no_main]
//! The oracle is `rtci_sctp::fuzz_oracles::packet_unmarshal_fixed_checksum`, shared with the replay test of
//! `fuzz/regressions/packet_unmarshal_fixed_checksum/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_sctp::fuzz_oracles::packet_unmarshal_fixed_checksum(data));
