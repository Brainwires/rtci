#![no_main]
//! The oracle is `rtci_sctp::fuzz_oracles::packet_roundtrip`, shared with the replay test of
//! `fuzz/regressions/packet_roundtrip/` (`src/fuzz_regressions_test.rs`).
//! Round trip of an SCTP packet (checksum made valid): declared sizes, re-read, fixed point.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_sctp::fuzz_oracles::packet_roundtrip(data));
