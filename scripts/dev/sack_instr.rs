//! The driver of `scripts/dev/sack-instr-count.sh`: copied into each tree measured as
//! `rtci-sctp/examples/sack_instr.rs` and built with the feature `bench`, so that every commit
//! runs this same code. It builds the fixture of one SCTP SACK bench of `rtci-sctp/benches/bench.rs`
//! and handles its SACK `iterations` times (`SackGapBlocks`, in `rtci_sctp::fuzzing` since 0.6.0).
//!
//! Usage: sack_instr <overlapping-blocks|duplicate-tsns> <in_flight> <iterations>

use rtci_sctp::fuzzing::SackGapBlocks;
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let kind = args.next().expect("overlapping-blocks or duplicate-tsns");
    let in_flight: u32 = args
        .next()
        .and_then(|s| s.parse().ok())
        .expect("TSNs in flight");
    let iterations: u32 = args
        .next()
        .and_then(|s| s.parse().ok())
        .expect("iterations");
    let now = Instant::now();
    // As the bench builds them: 300 Gap Ack Blocks over every TSN in flight, or 300 Duplicate
    // TSNs and no block.
    let mut sack = Box::new(
        match kind.as_str() {
            "overlapping-blocks" => SackGapBlocks::new(in_flight, 300, now),
            "duplicate-tsns" => SackGapBlocks::with_duplicates(in_flight, 0, 300, now),
            other => panic!("unknown bench {other}"),
        }
        .expect("TSNs in flight"),
    );
    for _ in 0..iterations {
        black_box(&mut *sack).handle().expect("a SACK of TSNs sent");
    }
    black_box(sack);
}
