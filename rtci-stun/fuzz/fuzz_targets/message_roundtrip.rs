#![no_main]
//! The oracle is `rtci_stun::fuzz_oracles::message_roundtrip`, shared with the replay test of
//! `fuzz/regressions/message_roundtrip/` (`src/fuzz_regressions_test.rs`).
//! Round trip of a STUN message: lengths, parse(encode(parse(x))) == parse(x), fixed point.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_stun::fuzz_oracles::message_roundtrip(data));
