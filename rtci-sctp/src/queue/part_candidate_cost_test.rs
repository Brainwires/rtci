//! After every DATA chunk the receiver asks which message of a stream can start delivering in
//! parts (RFC 9260 6.9; `Association::reindex_stream` -> `ReassemblyQueue::part_readable`), and
//! a message in partial delivery takes the fragment that follows its last part
//! (`push_to_partial`, `Assembly::expected_tail`). A connected peer chooses the state the
//! question is asked in: below or above the partial delivery point, with the receive window
//! closed (the threshold is then one byte), with one long run or many messages, DATA or I-DATA,
//! a message in the middle of its partial delivery. Each case here drives a queue as the
//! association does, `N` chunks each followed by the question, and bounds the fragments and
//! messages the queue's bookkeeping walked (`fragments_walked`) at a small multiple of `N`:
//! walking a run, or every message, per chunk was about N^2 / 2 (perf-1).

use super::reassembly_queue::{ReassemblyQueue, fragments_walked};
use crate::chunk::chunk_payload_data::{ChunkPayloadData, PayloadProtocolIdentifier};
use bytes::Bytes;

const N: u32 = 4096;
const BOUND: usize = 4 * N as usize;
/// About what a walk of the whole run, or of every message, per chunk costs.
const QUADRATIC: usize = (N as usize) * (N as usize) / 2;
/// The partial delivery point of these cases, and the threshold with the window closed.
const POINT: usize = 64;
const CLOSED: usize = 1;

#[derive(Clone, Copy, Debug)]
enum Kind {
    Ordered,
    Unordered,
    Interleaved,
}

fn queue(kind: Kind) -> ReassemblyQueue {
    let mut q = ReassemblyQueue::new(0);
    q.set_interleaved(matches!(kind, Kind::Interleaved));
    q
}

/// A one-byte fragment: of message `sequence` (SSN or MID), at `position` within it (the FSN
/// with I-DATA), with TSN `tsn`.
fn fragment(
    kind: Kind,
    tsn: u32,
    sequence: u32,
    position: u32,
    beginning: bool,
) -> ChunkPayloadData {
    let interleaved = matches!(kind, Kind::Interleaved);
    ChunkPayloadData {
        tsn,
        stream_identifier: 0,
        stream_sequence_number: if interleaved { 0 } else { sequence as u16 },
        i_data: interleaved,
        mid: if interleaved { sequence } else { 0 },
        fsn: if interleaved { position } else { 0 },
        unordered: !matches!(kind, Kind::Ordered),
        beginning_fragment: beginning,
        ending_fragment: false,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"x"),
        ..Default::default()
    }
}

/// Puts `chunk` in as the association does, then asks the question.
fn receive(q: &mut ReassemblyQueue, chunk: ChunkPayloadData, threshold: usize) {
    q.push(chunk);
    q.part_readable(threshold);
}

fn bound(case: &str, walked: usize) {
    eprintln!(
        "{case}: {walked} walked for {N} chunks (bound {BOUND}; a walk per chunk is about {QUADRATIC})"
    );
    assert!(
        walked <= BOUND,
        "{case}: {walked} walked for {N} chunks, bound {BOUND} (a walk per chunk is about {QUADRATIC})"
    );
}

/// One message: its first fragment, then middle fragments in order, never the last; asked with
/// the partial delivery point and with the window closed.
#[test]
fn one_growing_run_is_not_walked_per_chunk_at_any_threshold() {
    for kind in [Kind::Ordered, Kind::Unordered, Kind::Interleaved] {
        for threshold in [POINT, CLOSED] {
            let mut q = queue(kind);
            receive(&mut q, fragment(kind, 1000, 0, 0, true), threshold);
            let before = fragments_walked();
            for position in 1..=N {
                receive(
                    &mut q,
                    fragment(kind, 1000 + position, 0, position, false),
                    threshold,
                );
            }
            bound(
                &format!("{kind:?}, one run, threshold {threshold}"),
                fragments_walked() - before,
            );
            assert!(
                q.part_readable(threshold),
                "{kind:?}: the run can start delivering in parts"
            );
            assert_eq!(N as usize + 1, q.get_num_bytes());
        }
    }
}

/// Many messages, each only its first fragment of one byte: none reaches the point, so the
/// question looks for one among all of them after every chunk; with the window closed every
/// one can start: the first is the answer (ordered: the one due). Each ordered first fragment
/// also looks for the messages after it that it supersedes (`drop_superseded`): from an index,
/// not a pass.
#[test]
fn many_messages_are_not_walked_per_chunk_at_any_threshold() {
    for kind in [Kind::Unordered, Kind::Interleaved, Kind::Ordered] {
        for threshold in [POINT, CLOSED] {
            let mut q = queue(kind);
            let before = fragments_walked();
            for i in 0..N {
                // Gaps between the messages' TSNs: each is a message of its own.
                receive(&mut q, fragment(kind, 1000 + 2 * i, i, 0, true), threshold);
            }
            bound(
                &format!("{kind:?}, many messages, threshold {threshold}"),
                fragments_walked() - before,
            );
            assert_eq!(
                threshold == CLOSED,
                q.part_readable(threshold),
                "{kind:?}, threshold {threshold}"
            );
            assert_eq!(
                N as usize,
                q.get_num_bytes(),
                "{kind:?}: nothing superseded"
            );
        }
    }
}

/// A message in the middle of its partial delivery: a part was read, and the fragments after it
/// keep coming in order while nothing more is read. Each takes its place after the last held
/// (`expected_tail`) and the question is asked; neither walks what is held.
#[test]
fn a_message_in_partial_delivery_takes_its_next_fragments_without_a_walk() {
    for kind in [Kind::Ordered, Kind::Unordered, Kind::Interleaved] {
        let mut q = queue(kind);
        for position in 0..=(POINT as u32) {
            receive(
                &mut q,
                fragment(kind, 1000 + position, 0, position, position == 0),
                POINT,
            );
        }
        let part = q.read_part(POINT).expect("the first part");
        assert!(!part.end_of_record && q.in_partial_delivery(), "{kind:?}");
        let first = POINT as u32 + 1;
        let before = fragments_walked();
        for position in first..first + N {
            receive(
                &mut q,
                fragment(kind, 1000 + position, 0, position, false),
                POINT,
            );
        }
        bound(
            &format!("{kind:?}, in partial delivery"),
            fragments_walked() - before,
        );
        assert_eq!(
            N as usize,
            q.get_num_bytes(),
            "{kind:?}: every fragment after the part held"
        );
        let rest = q.read_part(POINT).expect("the rest so far");
        assert_eq!(N as usize, rest.chunks.len(), "{kind:?}");
    }
}

/// Fragments that may be orphans are looked for each time the cumulative TSN jumps (a gap
/// filled, peer-chosen): with many held that are not (they follow a gap whose TSN is still
/// missing), each look costs nothing held, for unordered and ordered DATA and for I-DATA.
#[test]
fn looking_for_orphans_walks_nothing_held() {
    for kind in [Kind::Unordered, Kind::Ordered, Kind::Interleaved] {
        let mut q = queue(kind);
        for i in 0..N {
            // Middle fragments of messages, far above the cumulative TSN: not yet orphans.
            q.push(fragment(kind, 100_000 + 2 * i, i, 1, false));
        }
        let before = fragments_walked();
        for cum in 0..N {
            assert_eq!(0, q.discard_orphans(1000 + cum), "{kind:?}");
        }
        bound(
            &format!("{kind:?}, looking for orphans"),
            fragments_walked() - before,
        );
        // Once the cumulative TSN reaches them, they all go.
        assert_eq!(N as usize, q.discard_orphans(100_000 + 2 * N), "{kind:?}");
        assert_eq!(0, q.get_num_bytes(), "{kind:?}");
    }
}

/// With the window closed and the renege setting, the receiver drops "the largest TSN held for
/// reordering" (RFC 9260 6.2) for each gap filler: found and taken out from the indexes, not by
/// asking every message about each TSN from the top.
#[test]
fn the_largest_tsn_held_is_found_and_taken_without_a_walk() {
    for kind in [Kind::Ordered, Kind::Unordered, Kind::Interleaved] {
        let mut q = queue(kind);
        for i in 0..N {
            q.push(fragment(kind, 1000 + 2 * i, i + 1, 1, false));
        }
        let before = fragments_walked();
        for i in (0..N).rev() {
            let tsn = 1000 + 2 * i;
            assert_eq!(Some(tsn), q.max_held_tsn(), "{kind:?}");
            assert_eq!(Some(1), q.remove_held(tsn), "{kind:?}");
        }
        bound(
            &format!("{kind:?}, renege of the largest"),
            fragments_walked() - before,
        );
        assert_eq!(None, q.max_held_tsn());
        assert_eq!(0, q.get_num_bytes());
    }
}
