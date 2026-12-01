//! What the TSNs a peer sends above a gap cost the receiver's record of them (perf-1, Batch A).
//! The receiver keeps every TSN it holds above the cumulative TSN, to report them in the Gap Ack
//! Blocks of its SACKs, and answers each DATA chunk that leaves a gap with a SACK at once (RFC
//! 9260 6.7). The TSNs were a sorted `VecDeque`: a TSN arriving below others shifted those
//! after it into place (a peer sending each in the middle of those held moved half of them per
//! chunk, about N^2 / 4 in all), and each SACK walked every TSN held (N^2 / 2 in all, even with
//! one block to report). Both are bounded here by the units `tsn_ranges::steps` counts: one per
//! TSN put in or taken out, one per run of consecutive TSNs read for a block. Every SACK's
//! blocks are checked against those a walk of the TSNs held makes.

use super::robustness_test::*;
use super::*;
use crate::chunk::chunk_selective_ack::GapAckBlock;
use crate::queue::tsn_ranges::steps;
use std::collections::BTreeSet;

const N: u32 = 4096;
const STREAM: u16 = 3;

fn receiver() -> Association {
    let mut a = create_association(TransportConfig::default());
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    a
}

/// A middle fragment (neither B nor E) of an unordered message: held, never delivered.
fn middle(tsn: u32) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: STREAM,
        unordered: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"x"),
        ..Default::default()
    }
}

/// The Gap Ack Blocks of every SACK the association sends now.
fn sacks_sent(a: &mut Association, now: Instant) -> Vec<Vec<GapAckBlock>> {
    sent_datagrams(a, now)
        .iter()
        .flat_map(|raw| Packet::unmarshal(raw).expect("a packet").chunks)
        .filter_map(|c| {
            c.as_any()
                .downcast_ref::<ChunkSelectiveAck>()
                .map(|s| s.gap_ack_blocks.clone())
        })
        .collect()
}

/// The blocks a walk of every TSN held (`held`, offsets from the cumulative TSN) makes, the
/// first `room` of them: what the sorted list gave.
fn walked_blocks(held: &BTreeSet<u32>, room: usize) -> Vec<(u16, u16)> {
    let mut blocks: Vec<(u16, u16)> = vec![];
    for &offset in held {
        match blocks.last_mut() {
            Some(b) if u32::from(b.1) + 1 == offset => b.1 += 1,
            _ => blocks.push((offset as u16, offset as u16)),
        }
    }
    blocks.truncate(room);
    blocks
}

/// Sends the chunks at `offsets` above the cumulative TSN, one per packet, each followed by
/// what the association sends; checks every SACK's blocks. Returns the steps counted and the
/// SACKs seen.
fn send(a: &mut Association, offsets: &[u32]) -> (usize, usize) {
    let now = Instant::now();
    let base = a.peer_last_tsn;
    let room = a.sack_room();
    let mut held = BTreeSet::new();
    let mut sacks = 0;
    let before = steps();
    for &offset in offsets {
        let packet = packet_to(a, &[chunk_bytes(&middle(base.wrapping_add(offset)))]);
        inject(a, now, packet);
        held.insert(offset);
        for blocks in sacks_sent(a, now) {
            sacks += 1;
            let got: Vec<(u16, u16)> = blocks.iter().map(|b| (b.start, b.end)).collect();
            assert_eq!(
                walked_blocks(&held, room),
                got,
                "the SACK after offset {offset}"
            );
        }
    }
    let work = steps() - before;
    assert_eq!(base, a.peer_last_tsn, "precondition: the gap stays open");
    assert!(
        sacks >= offsets.len() / 2,
        "precondition: a SACK after (nearly) every chunk; {sacks} for {} chunks",
        offsets.len()
    );
    (work, sacks)
}

/// 2..=n+1 in the order that puts each one in the middle of those already sent.
fn middle_first(n: u32) -> Vec<u32> {
    let (mut lo, mut hi) = (2, n + 1);
    let mut out = Vec::with_capacity(n as usize);
    while lo <= hi {
        out.push(lo);
        if lo != hi {
            out.push(hi);
        }
        lo += 1;
        hi -= 1;
    }
    out
}

/// TSNs above a gap at the cumulative TSN plus one, each sent so that it lands in the middle of
/// those held: at most two runs, so at most two blocks per SACK. Four units per chunk (its
/// TSN put in, the runs read for its SACK). Then the TSN of the gap: the cumulative TSN passes
/// every TSN held, taking each out once.
#[test]
fn tsns_sent_into_the_middle_cost_no_shifting_and_no_walk_per_sack() -> Result<()> {
    let mut a = receiver();
    let base = a.peer_last_tsn;
    let (work, sacks) = send(&mut a, &middle_first(N));
    let bound = 4 * N as usize;
    let quadratic = (N as usize) * (N as usize) / 4 + (N as usize) * (N as usize) / 2;
    eprintln!(
        "middle-first: {work} steps for {N} chunks and {sacks} SACKs (bound {bound}; the sorted \
         list moved and walked about {quadratic})"
    );
    assert!(
        work <= bound,
        "middle-first: {work} steps for {N} chunks and {sacks} SACKs, bound {bound} (the sorted \
         list moved and walked about {quadratic})"
    );

    let now = Instant::now();
    let before = steps();
    let packet = packet_to(&a, &[data_chunk(base.wrapping_add(1), 1, 0, b"y")]);
    inject(&mut a, now, packet);
    let pops = steps() - before;
    assert_eq!(base.wrapping_add(N + 1), a.peer_last_tsn);
    assert!(a.payload_queue.is_empty());
    assert!(!a.payload_queue.has_gap_ack_blocks());
    eprintln!(
        "the gap filled: {pops} steps for {} TSNs passed (bound {})",
        N + 1,
        2 * (N + 1)
    );
    assert!(pops <= 2 * (N as usize + 1), "{pops} steps");
    Ok(())
}

/// Every other TSN above the cumulative TSN, in ascending order: N runs, so each SACK reports
/// as many blocks as it has room for. Its blocks are read, not every TSN held: per chunk one
/// unit for its TSN and one per block reported, plus one.
#[test]
fn a_sack_reads_only_the_blocks_it_has_room_for() -> Result<()> {
    let mut a = receiver();
    let room = a.sack_room();
    let offsets: Vec<u32> = (1..=N).map(|i| 2 * i).collect();
    let (work, sacks) = send(&mut a, &offsets);
    let bound = N as usize * (room + 2);
    let quadratic = (N as usize) * (N as usize) / 2;
    eprintln!(
        "alternate: {work} steps for {N} chunks and {sacks} SACKs of up to {room} blocks (bound \
         {bound}; a walk of every TSN held per SACK is about {quadratic})"
    );
    assert!(
        work <= bound,
        "alternate: {work} steps for {N} chunks and {sacks} SACKs of up to {room} blocks, bound \
         {bound} (a walk of every TSN held per SACK is about {quadratic})"
    );
    Ok(())
}
