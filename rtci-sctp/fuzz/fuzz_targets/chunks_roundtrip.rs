#![no_main]
//! The oracle is `rtci_sctp::fuzz_oracles::chunks_roundtrip`, shared with the replay test of
//! `fuzz/regressions/chunks_roundtrip/` (`src/fuzz_regressions_test.rs`).
//! Round trip of a sequence of SCTP chunks behind a fixed common header.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_sctp::fuzz_oracles::chunks_roundtrip(data));
