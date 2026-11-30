//! What a connected peer can make the SCTP receive and SACK paths cost (perf-1, review items S1
//! and S2). Run with `cargo bench -p rtci-sctp --bench bench --features bench`.
//!
//! * `SCTP/recv-reverse-fragments/{unordered,ordered}-N` puts N one-byte middle fragments of
//!   one message in a fresh reassembly queue in descending TSN order. Linear in N: a sorted
//!   vector made it quadratic (each fragment moved every one held).
//! * `SCTP/sack-overlapping-blocks/N-x300` handles a SACK whose 300 Gap Ack Blocks each cover
//!   all N TSNs in flight (the same SACK again: nothing changes). Linear in N: each block was
//!   walked TSN by TSN, 300 x N steps.

use criterion::{Criterion, criterion_main};
use rtci_sctp::fuzzing::{SackGapBlocks, reassembly_reverse_fragments};

fn benches() {
    let mut c = Criterion::default().configure_from_args();
    let mut g = c.benchmark_group("SCTP");
    for (kind, unordered) in [("unordered", true), ("ordered", false)] {
        for n in [4096u32, 16384] {
            g.bench_function(format!("recv-reverse-fragments/{kind}-{n}"), |b| {
                b.iter(|| assert_eq!(n as usize, reassembly_reverse_fragments(n, unordered)));
            });
        }
    }
    for in_flight in [1000u32, 4000] {
        let mut sack =
            SackGapBlocks::new(in_flight, 300, std::time::Instant::now()).expect("TSNs in flight");
        g.bench_function(format!("sack-overlapping-blocks/{in_flight}-x300"), |b| {
            b.iter(|| sack.handle().expect("a SACK of TSNs sent"));
        });
    }
    g.finish();
}

criterion_main!(benches);
