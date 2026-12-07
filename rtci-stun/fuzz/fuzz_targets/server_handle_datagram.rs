#![no_main]
//! The oracle is `rtci_stun::fuzz_oracles::server_handle_datagram`, shared with the replay test
//! of `fuzz/regressions/server_handle_datagram/` (`src/fuzz_regressions_test.rs`).
//! One datagram through the Binding server (`rtci_stun::server`), with and without short-term
//! credentials, and through the STUN-over-TCP framer.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rtci_stun::fuzz_oracles::server_handle_datagram(data));
