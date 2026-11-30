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
    assert_eq!(IN_FLIGHT as usize, a.reneged_in_last_sack.len());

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
