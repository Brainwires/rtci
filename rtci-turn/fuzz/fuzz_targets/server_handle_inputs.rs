#![no_main]
//! The TURN server core (`rtci_turn::server`) under a sequence of client datagrams, signed
//! requests, peer datagrams, relay sockets opening and closing and the clock moving
//! (`rtci_turn::fuzzing::server_handle_inputs`). Besides panics it catches data relayed to a
//! denied peer or to the server's own address.

use libfuzzer_sys::fuzz_target;
use rtci_turn::fuzzing::server_handle_inputs;
use std::sync::OnceLock;
use std::time::Instant;

// One base instant for the whole process: the harness only ever adds input-chosen offsets to it,
// so an input replays identically.
static START: OnceLock<Instant> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    server_handle_inputs(data, *START.get_or_init(Instant::now));
});
