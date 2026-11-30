#![no_main]
//! The oracle is `rtci_rtp::fuzz_oracles::header_roundtrip`, shared with the replay test of
//! `fuzz/regressions/header_roundtrip/` (`src/fuzz_regressions_test.rs`).
//! Round trip of an RTP packet and header: consumed size, parse(marshal(parse(x))) == parse(x), fixed point.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_rtp::fuzz_oracles::header_roundtrip(data));
