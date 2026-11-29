#![no_main]
//! The oracle is `rtci_stun::fuzz_oracles::message_unmarshal_binary`, shared with the replay test of
//! `fuzz/regressions/message_unmarshal_binary/` (`src/fuzz_regressions_test.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_stun::fuzz_oracles::message_unmarshal_binary(data));
