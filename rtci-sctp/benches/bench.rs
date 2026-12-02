//! What a connected peer can make the SCTP receive and SACK paths cost (perf-1, review items S1
//! and S2). Run with `cargo bench -p rtci-sctp --bench bench --features bench`.
//!
//! * `SCTP/recv-reverse-fragments/{unordered,ordered}-N` puts N one-byte middle fragments of
//!   one message in a fresh reassembly queue in descending TSN order. Linear in N: a sorted
//!   vector made it quadratic (each fragment moved every one held).
//! * `SCTP/sack-overlapping-blocks/N-x300` handles a SACK whose 300 Gap Ack Blocks each cover
//!   all N TSNs in flight (the same SACK again: nothing changes). Linear in N: each block was
//!   walked TSN by TSN, 300 x N steps.
//! * `SCTP/part-candidate-run/{ordered,unordered,idata}-N` and
//!   `SCTP/part-candidate-messages/{unordered,idata}-N` put N one-byte chunks in a queue, each
//!   followed by the question the receiver asks after every DATA chunk (which message can start
//!   delivering in parts), above a partial delivery point of 64 bytes: one run growing, or the
//!   first fragments of N messages. Linear in N: a walk of the run, or of every message, per
//!   chunk made it quadratic. `part-candidate-messages/ordered-N` is the first fragments of N
//!   ordered messages, each looking for the messages it supersedes.
//! * `SCTP/orphan-looks/N`: N fragments held, N looks for orphans (cumulative TSN jumps).
//! * `SCTP/renege-largest/N`: the largest TSN held for reordering found and dropped N times.
//! * `SCTP/sack-duplicate-tsns/N-x300`: a SACK listing 300 Duplicate TSNs.
//! * `SCTP/reconfig-performed-with-held/N-x256`: N DATA chunks held back for a peer's reset
//!   whose TSN is not reached, then 256 requests for the stream performed at once. Each looked
//!   at every chunk held (sorted them and checked each against every request).
//! * `SCTP/reconfig-data-past-requests/64x4000-N`: 64 stored requests naming 4,000 streams
//!   each, then N DATA chunks past them on another stream. Each chunk searched every list.
//! * `SCTP/reconfig-every-stream-kept/N-xR`: N streams each holding a message the application
//!   has not read, then R requests of the peer for the reset of every stream, each kept for the
//!   streams still to drain. Each copied the N streams (S4 a); `x1` is a peer that keeps one
//!   request in flight (RFC 6525 5.1.1), `x60` one that keeps many.
//! * `SCTP/reconfig-every-stream-answers/N-x200`: N streams, then 200 rounds of the peer asking
//!   for the reset of every stream of this side's and answering this side's reset of every
//!   stream. Each answer visited every stream (S4 b); `8` streams is a data channel peer's
//!   usual few, `4000` many.
//! * `SCTP/sack-pattern/{repeat,top-down}-N-x1000`: N TSNs in flight, then 1,000 SACKs that
//!   repeat one block over half of them, or acknowledge one TSN more at the top each time.
//!   Each SACK walked what was in flight (earliest outstanding, renege check, the block's
//!   TSNs, the miss indications up to the highest TSN newly acknowledged).
//! * `SCTP/forward-tsn-streams/N-x1000`: N streams holding data (ordered messages waiting for
//!   their predecessor), then 1,000 FORWARD TSNs. Each visited every stream holding data.
//! * `SCTP/recv-gap-blocks/{middle,alternate}-N`: N received TSNs above a gap, each followed by
//!   the Gap Ack Blocks of its SACK (at most 343, as in a 1400-byte packet): each TSN in the
//!   middle of those held (two runs), or every other TSN (N runs). Linear in N: a sorted list
//!   shifted half the TSNs held for each one in the middle, and each SACK walked every TSN held.

use criterion::{Criterion, criterion_main};
use rtci_sctp::fuzzing::{
    SackGapBlocks, forward_tsns_over_streams, payload_queue_gap_blocks, reassembly_orphan_looks,
    reassembly_part_candidate, reassembly_renege_largest, reassembly_reverse_fragments,
    reconfig_data_past_stored_requests, reconfig_every_stream_requests_kept,
    reconfig_every_stream_reset_answers, reconfig_performed_with_held, sack_pattern,
};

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
    for kind in ["ordered", "unordered", "idata"] {
        for n in [4096u32, 16384] {
            g.bench_function(format!("part-candidate-run/{kind}-{n}"), |b| {
                b.iter(|| assert_eq!(n as usize, reassembly_part_candidate(n, kind, false, 64)));
            });
        }
    }
    for kind in ["unordered", "idata", "ordered"] {
        for n in [4096u32, 16384] {
            g.bench_function(format!("part-candidate-messages/{kind}-{n}"), |b| {
                b.iter(|| assert_eq!(n as usize, reassembly_part_candidate(n, kind, true, 64)));
            });
        }
    }
    for n in [4096u32, 16384] {
        g.bench_function(format!("orphan-looks/{n}"), |b| {
            b.iter(|| assert_eq!(0, reassembly_orphan_looks(n)));
        });
        g.bench_function(format!("renege-largest/{n}"), |b| {
            b.iter(|| assert_eq!(n as usize, reassembly_renege_largest(n)));
        });
    }
    for kind in ["repeat", "top-down"] {
        for n in [2000u32, 8000] {
            let outstanding = if kind == "repeat" {
                (n - n / 2) as usize
            } else {
                (n - 1000) as usize
            };
            g.bench_function(format!("sack-pattern/{kind}-{n}-x1000"), |b| {
                b.iter(|| {
                    assert_eq!(
                        outstanding,
                        sack_pattern(kind, n, 1000, std::time::Instant::now())
                            .expect("SACKs taken")
                    )
                });
            });
        }
    }
    for streams in [1000u16, 4000] {
        g.bench_function(format!("forward-tsn-streams/{streams}-x1000"), |b| {
            b.iter(|| {
                assert_eq!(
                    0,
                    forward_tsns_over_streams(streams, 1000, std::time::Instant::now())
                        .expect("FORWARD TSNs taken")
                )
            });
        });
    }
    for held in [1024u32, 4096] {
        g.bench_function(format!("reconfig-performed-with-held/{held}-x256"), |b| {
            b.iter(|| {
                assert_eq!(
                    held as usize,
                    reconfig_performed_with_held(held, 256, std::time::Instant::now())
                        .expect("requests taken")
                )
            });
        });
    }
    for n in [1024u32, 4096] {
        g.bench_function(format!("reconfig-data-past-requests/64x4000-{n}"), |b| {
            b.iter(|| {
                assert_eq!(
                    64,
                    reconfig_data_past_stored_requests(64, 4000, n, std::time::Instant::now())
                        .expect("requests taken")
                )
            });
        });
    }
    for (streams, requests) in [(4000u16, 1u32), (4000, 60)] {
        g.bench_function(
            format!("reconfig-every-stream-kept/{streams}-x{requests}"),
            |b| {
                b.iter(|| {
                    assert_eq!(
                        requests as usize,
                        reconfig_every_stream_requests_kept(
                            streams,
                            requests,
                            std::time::Instant::now()
                        )
                        .expect("requests taken")
                    )
                });
            },
        );
    }
    for streams in [8u16, 4000] {
        g.bench_function(
            format!("reconfig-every-stream-answers/{streams}-x200"),
            |b| {
                b.iter(|| {
                    assert_eq!(
                        200,
                        reconfig_every_stream_reset_answers(
                            streams,
                            200,
                            std::time::Instant::now()
                        )
                        .expect("answers taken")
                    )
                });
            },
        );
    }
    for (kind, alternate) in [("middle", false), ("alternate", true)] {
        for n in [4096u32, 16384] {
            // Two blocks per SACK, or as many as fit (343) once that many runs are held.
            let blocks = if alternate {
                (1..=n as usize).map(|held| held.min(343)).sum::<usize>()
            } else {
                (1..=n as usize).map(|held| held.min(2)).sum::<usize>() - 1
            };
            g.bench_function(format!("recv-gap-blocks/{kind}-{n}"), |b| {
                b.iter(|| assert_eq!(blocks, payload_queue_gap_blocks(n, alternate, 343)));
            });
        }
    }
    for in_flight in [1000u32, 4000] {
        let mut sack = SackGapBlocks::with_duplicates(in_flight, 0, 300, std::time::Instant::now())
            .expect("TSNs in flight");
        g.bench_function(format!("sack-duplicate-tsns/{in_flight}-x300"), |b| {
            b.iter(|| sack.handle().expect("a SACK of TSNs sent"));
        });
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
