//! What a peer's SACKs cost the data sender beyond what they newly report (perf-1, Batch C),
//! and what the zero window renege's search costs the receiver. With N TSNs in flight, each
//! SACK looked for the earliest outstanding TSN from the lowest in flight (over every TSN
//! acknowledged by a Gap Ack Block before it), checked every gap-acknowledged TSN for a renege,
//! walked every TSN its blocks cover (acknowledged already or not), and walked every TSN up to
//! the highest it newly acknowledged for miss indications (saturated or acknowledged as they
//! were); each Fast Retransmit and each retransmission after T3-rtx walked from the Cumulative
//! TSN Ack Point over every TSN in flight that was not one to send. A peer that repeats its
//! blocks, or acknowledges a new TSN at the top each time, made each SACK cost O(N). Each case
//! bounds the association's counters (`gap_block_work`, `miss_scan_work`, `renege_lookups`)
//! and prints its count.

use super::*;
use crate::chunk::chunk_selective_ack::GapAckBlock;

const IN_FLIGHT: u32 = 2000;
const SACKS: u32 = 1000;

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
    let first = a.my_next_tsn;
    for _ in 0..1000 {
        if a.my_next_tsn.wrapping_sub(first) >= IN_FLIGHT {
            break;
        }
        a.gather_outbound(now);
    }
    // The messages were written before `first` was read: the first TSN sent is the one
    // before the next TSN by `IN_FLIGHT`.
    let first = a.my_next_tsn.wrapping_sub(IN_FLIGHT);
    assert_eq!(
        IN_FLIGHT as usize,
        a.inflight_queue.len(),
        "precondition: everything in flight"
    );
    Ok((a, first))
}

fn sack(first: u32, blocks: Vec<(u16, u16)>) -> ChunkSelectiveAck {
    ChunkSelectiveAck {
        cumulative_tsn_ack: first.wrapping_sub(1),
        advertised_receiver_window_credit: 1 << 24,
        gap_ack_blocks: blocks
            .into_iter()
            .map(|(start, end)| GapAckBlock { start, end })
            .collect(),
        duplicate_tsn: vec![],
    }
}

fn work(a: &Association) -> usize {
    a.gap_block_work + a.miss_scan_work
}

fn bound(case: &str, work: usize, bound: usize, linear: usize) {
    eprintln!(
        "{case}: {work} send-side work units (bound {bound}; a pass over what is in flight per \
         SACK or call is about {linear})"
    );
    assert!(
        work <= bound,
        "{case}: {work} send-side work units, bound {bound} (a pass per SACK or call: {linear})"
    );
}

/// The first half of what is in flight acknowledged by a Gap Ack Block (the Cumulative TSN Ack
/// stays before it), and the same SACK 1,000 times: the first acknowledges, the others report
/// nothing new and cost the block, not the TSNs it covers, nor the TSNs acknowledged before
/// the earliest outstanding one, nor a renege check of each.
#[test]
fn a_sack_repeating_its_blocks_costs_its_blocks() -> Result<()> {
    let (mut a, first) = sending()?;
    let now = Instant::now();
    let half = (IN_FLIGHT / 2) as u16;
    let before = work(&a);
    for _ in 0..SACKS {
        a.handle_sack(&sack(first, vec![(1, half)]), now)?;
    }
    let work = work(&a) - before;
    assert_eq!(
        Some(first.wrapping_add(u32::from(half))),
        a.inflight_queue.first_outstanding(),
        "the earliest outstanding TSN"
    );
    assert!(
        a.recovery
            .as_ref()
            .is_none_or(|r| r.reneged_in_last_sack.is_empty())
    );
    bound(
        "1000 SACKs repeating a block over 1000 TSNs",
        work,
        usize::from(half) + 8 * SACKS as usize,
        usize::from(half) * SACKS as usize,
    );
    Ok(())
}

/// Each SACK acknowledges one TSN more, from the top down: each moves the highest TSN newly
/// acknowledged to just below the one before, so the TSNs below it are reported missing
/// again and again. Each outstanding TSN takes at most three miss indications, and the SACKs
/// look only at those that can still take one.
#[test]
fn miss_indications_look_only_at_tsns_that_can_take_one() -> Result<()> {
    let (mut a, first) = sending()?;
    let now = Instant::now();
    let top = IN_FLIGHT as u16;
    let before = work(&a);
    for k in 0..SACKS as u16 {
        a.handle_sack(&sack(first, vec![(top - k, top)]), now)?;
    }
    let work = work(&a) - before;
    let saturated = (0..IN_FLIGHT - SACKS)
        .filter(|i| {
            a.inflight_queue
                .get(first.wrapping_add(*i))
                .is_some_and(|c| c.miss_indicator == 3)
        })
        .count();
    assert_eq!(
        (IN_FLIGHT - SACKS) as usize,
        saturated,
        "every TSN below the blocks has three miss indications"
    );
    bound(
        "1000 SACKs each acknowledging one TSN lower at the top",
        work,
        4 * IN_FLIGHT as usize + 8 * SACKS as usize,
        (IN_FLIGHT - SACKS / 2) as usize * SACKS as usize,
    );
    Ok(())
}

/// Every TSN in flight but the first acknowledged by a Gap Ack Block, the first with three
/// miss indications: a Fast Retransmit sends it. Then 1,000 more Fast Retransmit gathers with
/// nothing to send: each looks for a candidate, not at every TSN in flight.
#[test]
fn a_fast_retransmit_finds_its_candidates_without_a_walk() -> Result<()> {
    let (mut a, first) = sending()?;
    let now = Instant::now();
    a.handle_sack(&sack(first, vec![(2, IN_FLIGHT as u16)]), now)?;
    if let Some(mut c) = a.inflight_queue.get_mut(first) {
        c.miss_indicator = 3;
    }
    let before = work(&a);
    let mut sent = 0;
    for _ in 0..=SACKS {
        a.will_retransmit_fast = true;
        sent += transmitted_data(&a.gather_outbound_fast_retransmission_packets(vec![], now)).len();
    }
    let work = work(&a) - before;
    assert_eq!(1, sent, "the first TSN, once");
    bound(
        "1001 Fast Retransmit gathers over 2000 TSNs in flight",
        work,
        4 * SACKS as usize,
        IN_FLIGHT as usize * SACKS as usize,
    );
    Ok(())
}

/// The first 1,800 TSNs acknowledged by a Gap Ack Block, the last 200 marked for
/// retransmission (as after T3-rtx) with room for 50 of them: the gathers send what the
/// window allows, and each after that finds the next marked TSN without a walk from the
/// Cumulative TSN Ack Point.
#[test]
fn a_retransmission_finds_the_marked_tsns_without_a_walk() -> Result<()> {
    const MARKED: u32 = 200;
    let (mut a, first) = sending()?;
    let now = Instant::now();
    a.handle_sack(&sack(first, vec![(1, (IN_FLIGHT - MARKED) as u16)]), now)?;
    let newly = a.inflight_queue.mark_all_for_retransmission();
    assert_eq!(MARKED as usize, newly, "precondition: the last TSNs marked");
    a.t3_retransmit_pending = true;
    // Room for 50 of the 200 one-byte chunks: the rest wait for the window.
    a.cwnd = 50;
    let before = work(&a);
    let mut sent = 0;
    for _ in 0..SACKS {
        sent += transmitted_data(&a.gather_data_packets_to_retransmit(vec![], now)).len();
    }
    let work = work(&a) - before;
    assert!(sent > 0, "precondition: something retransmitted");
    assert!(
        a.t3_retransmit_pending,
        "precondition: still waiting for the window"
    );
    bound(
        "1000 retransmission gathers with 200 TSNs marked behind 1800 acknowledged",
        work,
        4 * SACKS as usize + 2 * MARKED as usize,
        (IN_FLIGHT - MARKED) as usize * SACKS as usize,
    );
    Ok(())
}

/// The zero window renege (RFC 9260 6.2, `with_zero_window_renege`): ordered messages held for
/// reordering at every other TSN, above them complete unordered messages up to a full buffer,
/// the window advertised closed. Then 200 gap fillers: each drops the largest TSN held for
/// reordering, found from the index, not by asking every TSN from the top (the unordered
/// messages above are not held for reordering).
#[test]
fn the_renege_finds_the_largest_tsn_held_without_a_walk() -> Result<()> {
    const BUFFER: u32 = 16 * 1024;
    const SIZE: usize = 8;
    // Each filler moves the cumulative TSN up by two (itself and the held TSN after it) and
    // each renege takes the largest held TSN down by two: they meet after HELD / 2 fillers,
    // past which nothing is held above the cumulative TSN to renege.
    const HELD: u32 = 512;
    const FILLERS: u32 = 200;
    const _: () = assert!(FILLERS < HELD / 2, "a held TSN above the cumulative TSN");
    let mut a = create_association(
        TransportConfig::default()
            .with_max_receive_buffer_size(BUFFER)
            .with_max_message_size(16 * 1024)
            .with_zero_window_renege(true),
    );
    a.set_state(AssociationState::Established);
    let base = a.peer_last_tsn;
    let message = |tsn: u32, stream: u16, ssn: u16, unordered: bool| ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        stream_sequence_number: ssn,
        unordered,
        beginning_fragment: true,
        ending_fragment: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from(vec![1u8; SIZE]),
        ..Default::default()
    };
    for i in 1..=HELD {
        a.handle_data(&message(base.wrapping_add(2 * i), 0, i as u16, false))?;
    }
    let mut tsn = base.wrapping_add(2 * HELD + 1);
    while a.get_my_receiver_window_credit() > 0 {
        a.handle_data(&message(tsn, 1, 0, true))?;
        tsn = tsn.wrapping_add(1);
    }
    let above = tsn.wrapping_sub(base.wrapping_add(2 * HELD + 1));
    let closed = a.create_selective_ack_chunk();
    assert_eq!(0, closed.advertised_receiver_window_credit, "precondition");

    let before = a.renege_lookups;
    let reneged_before = a.stats.get_num_reneged();
    for k in 0..FILLERS {
        a.handle_data(&message(base.wrapping_add(2 * k + 1), 2, 0, true))?;
    }
    let lookups = a.renege_lookups - before;
    assert_eq!(
        u64::from(FILLERS),
        a.stats.get_num_reneged() - reneged_before,
        "each filler took the place of the largest TSN held"
    );
    let bound = 2 * FILLERS as usize;
    let walk = above as usize * FILLERS as usize;
    eprintln!(
        "{FILLERS} gap fillers with {above} unordered TSNs above the held ones: {lookups} \
         renege lookups (bound {bound}; asking every TSN from the top is about {walk})"
    );
    assert!(
        lookups <= bound,
        "{lookups} renege lookups for {FILLERS} gap fillers, bound {bound} (from the top: {walk})"
    );
    Ok(())
}
