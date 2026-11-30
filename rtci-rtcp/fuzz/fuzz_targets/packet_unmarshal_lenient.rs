#![no_main]
//! The oracle is `rtci_rtcp::fuzz_oracles::packet_unmarshal_lenient`, shared with the replay test of
//! `fuzz/regressions/packet_unmarshal_lenient/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_rtcp::fuzz_oracles::packet_unmarshal_lenient(data));
