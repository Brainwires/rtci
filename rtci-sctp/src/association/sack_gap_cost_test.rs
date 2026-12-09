//! What the Gap Ack Blocks of a SACK cost the data sender (perf-1, review item S2). A SACK's
//! Number of Gap Ack Blocks is limited only by the chunk's length: about 280 blocks in a
//! 1200-byte datagram. Received blocks out of order, overlapping or reversed are taken as
//! `sack_validation_test.rs` has it (each TSN a block covers acknowledged once; a reversed block
//! covers nothing), but each block was walked TSN by TSN whatever the blocks before it covered,
//! and each TSN acknowledged by an earlier SACK was checked against every block for a renege:
//! 300 blocks over 1,000 TSNs in flight were 300,000 steps per SACK, from a connected peer, for
//! every SACK it sends. Bounded here at two steps per TSN in flight and two per block.

use super::*;
use crate::chunk::chunk_selective_ack::GapAckBlock;

const IN_FLIGHT: u32 = 1000;
const BLOCKS: usize = 300;
const BOUND: usize = 2 * IN_FLIGHT as usize + 2 * BLOCKS;

/// An established association with `IN_FLIGHT` one-byte messages sent and none acknowledged;
/// the TSN of the first.
fn sending() -> Result<(Association, u32)> {
    let mut a = timed_test_association();
    let now = Instant::now();
    let ppi = PayloadProtocolIdentifier::Binary;
    a.cwnd = 1 << 24;
    a.rwnd = 1 << 24;
    a.open_stream(1, ppi)?;
    for _ in 0..IN_FLIGHT {
        a.stream(1)?
            .write_sctp(now, &Bytes::from_static(b"x"), ppi)?;
    }
    let mut sent = vec![];
    for _ in 0..1000 {
        let more = transmitted_data(&a.gather_outbound(now).0);
        if more.is_empty() {
            break;
        }
        sent.extend(more);
    }
    assert_eq!(
        IN_FLIGHT as usize,
        sent.len(),
        "precondition: everything in flight"
    );
    Ok((a, sent[0].tsn))
}

fn sack(first: u32, blocks: Vec<GapAckBlock>) -> ChunkSelectiveAck {
    ChunkSelectiveAck {
        cumulative_tsn_ack: first.wrapping_sub(1),
        advertised_receiver_window_credit: 1 << 24,
        gap_ack_blocks: blocks,
        duplicate_tsn: vec![],
    }
}

fn gap_acknowledged(a: &Association, first: u32) -> usize {
    (0..IN_FLIGHT)
        .filter(|i| {
            a.inflight_queue
                .get(first.wrapping_add(*i))
                .is_some_and(|c| c.acknowledged)
        })
        .count()
}

/// 300 blocks that each cover every TSN in flight: every TSN acknowledged once (as by one
/// block), for at most two steps per TSN and per block. Then 300 reversed blocks, which cover
/// nothing: every TSN the first SACK acknowledged is reneged on (as by a SACK without blocks),
/// for no more.
#[test]
fn many_overlapping_or_empty_gap_ack_blocks_cost_what_one_block_costs() -> Result<()> {
    let (mut a, first) = sending()?;
    let now = Instant::now();

    let before = a.gap_block_work;
    let every = GapAckBlock {
        start: 1,
        end: IN_FLIGHT as u16,
    };
    // The cumulative TSN ack is the TSN before `first`: offset 1 is `first`.
    a.handle_sack(&sack(first, vec![every; BLOCKS]), now)?;
    let overlapping = a.gap_block_work - before;
    assert_eq!(IN_FLIGHT as usize, gap_acknowledged(&a, first));

    let before = a.gap_block_work;
    let reversed = GapAckBlock { start: 2, end: 1 };
    a.handle_sack(&sack(first, vec![reversed; BLOCKS]), now)?;
    let reversed_work = a.gap_block_work - before;
    assert_eq!(0, gap_acknowledged(&a, first), "every TSN reneged on");
    assert_eq!(
        IN_FLIGHT as usize,
        a.recovery
            .as_ref()
            .map_or(0, |r| r.reneged_in_last_sack.len())
    );

    // Both counts in the log, against the bound and against blocks x TSNs (the walk of every
    // block, and the renege check against every block).
    let product = BLOCKS * IN_FLIGHT as usize;
    eprintln!(
        "{BLOCKS} blocks over {IN_FLIGHT} TSNs: {overlapping} steps; {BLOCKS} reversed blocks \
         against {IN_FLIGHT} gap-acknowledged TSNs: {reversed_work} steps (bound {BOUND} each; \
         blocks x TSNs = {product})"
    );
    assert!(
        overlapping <= BOUND,
        "{BLOCKS} blocks over {IN_FLIGHT} TSNs cost {overlapping} steps, bound {BOUND} (blocks x TSNs = {product})"
    );
    assert!(
        reversed_work <= BOUND,
        "{BLOCKS} reversed blocks against {IN_FLIGHT} gap-acknowledged TSNs cost {reversed_work} steps, bound {BOUND} (blocks x TSNs = {product})"
    );
    Ok(())
}

/// The walk visits, block by block in the order received, exactly the offsets a walk of every
/// block TSN by TSN visited first, in the same order; the coverage the renege check uses is
/// exactly the union of the blocks. Checked against both done the long way, for blocks of
/// every kind (repeated, overlapping, adjacent, nested, reversed, at offset 0 and 65535).
#[test]
fn the_walk_and_the_coverage_are_the_blocks_taken_once() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = |bound: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % u64::from(bound)) as u32
    };
    for case in 0..2_000u32 {
        // Small blocks near offset 0, near 65535 or in between; now and then any size.
        let (low, span) = if case % 100 == 0 {
            (0, 65_536)
        } else {
            match case % 10 {
                1 | 4 | 7 => (0, 64),
                2 | 5 | 8 => (65_536 - 64, 64),
                _ => (1_000, 64),
            }
        };
        let blocks: Vec<GapAckBlock> = (0..next(12))
            .map(|_| {
                let (a, b) = (low + next(span), low + next(span));
                let (start, end) = if next(8) == 0 {
                    (a.max(b), a.min(b))
                } else {
                    (a.min(b), a.max(b))
                };
                GapAckBlock {
                    start: start.min(65_535) as u16,
                    end: end.min(65_535) as u16,
                }
            })
            .collect();

        let mut first_visits = vec![];
        let mut seen = std::collections::HashSet::new();
        for g in &blocks {
            for i in g.start..=g.end {
                if seen.insert(i) {
                    first_visits.push(i);
                }
            }
        }
        let mut walked = BTreeMap::new();
        let visits: Vec<u16> = blocks
            .iter()
            .flat_map(|g| not_yet_walked(&mut walked, g.start, g.end))
            .flat_map(|(start, end)| start..=end)
            .collect();
        assert_eq!(first_visits, visits, "case {case}: {blocks:?}");

        let coverage = gap_coverage(&blocks);
        let near = low.saturating_sub(2)..(low + span + 2).min(65_537);
        for offset in near.chain([0, 1, 65_534, 65_535, 65_536]) {
            assert_eq!(
                offset <= 65_535 && seen.contains(&(offset as u16)),
                gap_covers(&coverage, offset),
                "case {case}: offset {offset}, {blocks:?}"
            );
        }
    }
}

/// The SACK of the bench `SCTP/sack-overlapping-blocks/1000-x300` (`fuzzing::SackGapBlocks`):
/// 300 blocks that each cover every TSN in flight, handled twice. Its work is the blocks put in
/// order, the one range walked and, the first time only, each TSN gap-acknowledged: 1,303 steps,
/// then 303 for the same SACK again, as in rtci 0.6.0. What the bench gate measured slower after
/// 0.6.0 (x1.19 to x1.35, runs 46887863614 and 46889174082) was not work: it was the layout of
/// `Association` and where the bench held it ([`the_association_stats_keep_0_6_0_size`];
/// `rtci-sctp/benches/bench.rs` holds the fixture page-aligned on the heap since).
#[test]
fn the_overlapping_blocks_sack_costs_its_blocks_and_nothing_else() -> Result<()> {
    let now = Instant::now();
    let (mut a, first) = Association::bench_with_in_flight(IN_FLIGHT, now)?;
    let every = GapAckBlock {
        start: 1,
        end: IN_FLIGHT as u16,
    };
    let d = sack(first, vec![every; BLOCKS]);

    let before = a.gap_block_work;
    a.handle_sack(&d, now)?;
    let first_sack = a.gap_block_work - before;
    assert_eq!(IN_FLIGHT as usize, gap_acknowledged(&a, first));

    let before = a.gap_block_work;
    a.handle_sack(&d, now)?;
    let again = a.gap_block_work - before;

    eprintln!(
        "{BLOCKS} blocks over {IN_FLIGHT} TSNs: {first_sack} steps the first time, {again} for \
         the same SACK again"
    );
    // The blocks counted, the one range covered, one for the renege check, one range walked.
    let per_sack = BLOCKS + 3;
    assert_eq!(per_sack + IN_FLIGHT as usize, first_sack, "the first SACK");
    assert_eq!(per_sack, again, "the same SACK again");
    Ok(())
}

/// The same SACK: of its 300 blocks, each over every TSN in flight, only the first writes the
/// map of ranges walked (one insert); the 299 inside that range are answered from one lookup.
/// Each of them removed the range and inserted it again (599 writes per SACK, each with a
/// vector allocated), which is most of what `SCTP/sack-overlapping-blocks/{1000,4000}-x300` measured
/// (`scripts/dev/sack-instr-count.sh`, run 47233808055).
#[test]
fn a_repeated_block_does_not_write_the_walked_ranges() -> Result<()> {
    let now = Instant::now();
    let (mut a, first) = Association::bench_with_in_flight(IN_FLIGHT, now)?;
    let every = GapAckBlock {
        start: 1,
        end: IN_FLIGHT as u16,
    };
    let d = sack(first, vec![every; BLOCKS]);
    for round in ["the first SACK", "the same SACK again"] {
        let before = walked_map_writes();
        a.handle_sack(&d, now)?;
        assert_eq!(1, walked_map_writes() - before, "{round}");
    }
    assert_eq!(IN_FLIGHT as usize, gap_acknowledged(&a, first));

    // Blocks that overlap without one holding the other still merge, a write each.
    let mut walked = BTreeMap::new();
    let before = walked_map_writes();
    assert_eq!(vec![(1, 10)], not_yet_walked(&mut walked, 1, 10));
    assert!(not_yet_walked(&mut walked, 2, 10).is_empty());
    assert!(not_yet_walked(&mut walked, 1, 1).is_empty());
    assert_eq!(vec![(11, 12)], not_yet_walked(&mut walked, 5, 12));
    assert_eq!(2 + 1, walked_map_writes() - before);
    assert_eq!(Some(&12), walked.get(&1));
    Ok(())
}

/// `AssociationStats` at rtci 0.6.0: thirteen u64 counters.
const STATS_BYTES_0_6_0: usize = 13 * 8;

/// `AssociationStats` keeps rtci 0.6.0's size. One u64 counter more in the stats
/// (`get_num_closed_window_gap_fills`, held inline) moved `Association`'s fields: the SACK path
/// ran the same instructions with other offsets, did the same work
/// ([`the_overlapping_blocks_sack_costs_its_blocks_and_nothing_else`]), and measured x1.34
/// (`SCTP/sack-duplicate-tsns/{1000,4000}-x300`, run 46889174082) against 0.6.0. The two rare
/// counters share eight bytes now (run 46895977788: every SCTP bench within 10 % of 0.6.0). The
/// whole `Association` is not bounded here: a test build carries test-only fields, so its size
/// is not the release layout the benches measure (`scripts/bench-compare.sh` is that check).
#[test]
fn the_association_stats_keep_0_6_0_size() {
    let stats = std::mem::size_of::<AssociationStats>();
    assert!(
        stats <= STATS_BYTES_0_6_0,
        "AssociationStats is {stats} bytes, 0.6.0's {STATS_BYTES_0_6_0}"
    );
}
