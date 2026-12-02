//! The SCTP every-stream reset benches (S4), a target of their own so that `benches/bench.rs`
//! calls only what rtci 0.6.0's `fuzzing` module has (`scripts/bench-compare.sh` builds the base
//! with the head's bench file where the base can). Run with
//! `cargo bench -p rtci-sctp --bench reconfig --features bench`.
//!
//! * `SCTP/reconfig-every-stream-kept/N-xR`: N streams each holding a message the application
//!   has not read, then R requests of the peer for the reset of every stream, each kept for the
//!   streams still to drain. Each copied the N streams (S4 a); `x1` is a peer that keeps one
//!   request in flight (RFC 6525 5.1.1), `x60` one that keeps many.
//! * `SCTP/reconfig-every-stream-answers/N-x200`: N streams, then 200 rounds of the peer asking
//!   for the reset of every stream of this side's and answering this side's reset of every
//!   stream. Each answer visited every stream (S4 b); `8` streams is a data channel peer's
//!   usual few, `4000` many.
//!
//! Each iteration builds its association inside the library's bench entry point; this frame
//! holds none.

use criterion::{Criterion, criterion_main};
use rtci_sctp::fuzzing::{
    reconfig_every_stream_requests_kept, reconfig_every_stream_reset_answers,
};

fn benches() {
    let mut c = Criterion::default().configure_from_args();
    let mut g = c.benchmark_group("SCTP");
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
    g.finish();
}

criterion_main!(benches);
