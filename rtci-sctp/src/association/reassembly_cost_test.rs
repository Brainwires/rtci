//! What fragments sent out of order cost the receiver (perf-1, review item S1). A connected
//! peer (one that completed the association: a data channel peer) chooses the order of the
//! TSNs it sends, and may send up to `MAX_RECEIVE_TSN_WINDOW` (65,535) chunks past the
//! cumulative TSN; with one byte of user data each they take 65 KB of the receive window. The
//! middle fragments of a message (neither B nor E) never complete it, and are held. Each was
//! put in its place in a sorted vector: sent in reverse order every one went to the front and
//! moved all those held (about 2 * 10^11 bytes moved for 65,535 fragments of about 100 bytes),
//! and messages of distinct numbers sent so that each lands in the middle moved half of them.
//! Every case below sends `N` such chunks and bounds `placement_work`, the entries moved to make
//! room (one per insertion for a tree), at two per chunk; where the message can be completed,
//! it is, and is delivered with its bytes in order.

use super::robustness_test::*;
use super::*;

const N: u32 = 4096;
/// Two units per chunk: its message's place (when it is the first of it) and its own.
const BOUND: usize = 2 * N as usize;
const STREAM: u16 = 3;

fn receiver(interleaving: bool) -> Association {
    let mut a = create_association(TransportConfig::default());
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    if interleaving {
        a.set_interleaving(true);
    }
    a
}

/// One byte of user data that says where the fragment is in its message.
fn byte(position: u32) -> Bytes {
    Bytes::from(vec![(position % 251) as u8])
}

#[allow(clippy::too_many_arguments)]
fn fragment(
    tsn: u32,
    sequence: u32,
    position: u32,
    unordered: bool,
    beginning: bool,
    ending: bool,
    interleaving: bool,
) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: STREAM,
        stream_sequence_number: if interleaving { 0 } else { sequence as u16 },
        i_data: interleaving,
        mid: if interleaving { sequence } else { 0 },
        fsn: if interleaving { position } else { 0 },
        unordered,
        beginning_fragment: beginning,
        ending_fragment: ending,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: byte(position),
        ..Default::default()
    }
}

/// The stream's placement work so far; 0 before its first chunk creates it.
fn placement_work(a: &Association) -> usize {
    a.streams
        .get(&STREAM)
        .map_or(0, |s| s.reassembly_queue.placement_work)
}

fn held(a: &Association) -> usize {
    a.streams
        .get(&STREAM)
        .map_or(0, |s| s.get_num_bytes_in_reassembly_queue())
}

/// Fragments and messages walked so far on this test's thread by the reassembly queues'
/// bookkeeping (`reassembly_queue::fragments_walked`).
fn scans(_: &Association) -> usize {
    crate::queue::reassembly_queue::fragments_walked()
}

/// Prints what the case cost, then bounds it: the log shows the measured count against the
/// bound and against what shifting a sorted vector costs (`quadratic`).
fn bound(case: &str, work: usize, quadratic: usize) {
    eprintln!(
        "{case}: {work} placement units for {N} chunks (bound {BOUND}; a sorted vector moves about {quadratic})"
    );
    assert!(
        work <= BOUND,
        "{case}: {work} placement units for {N} chunks, bound {BOUND} (a sorted vector moves about {quadratic})"
    );
}

/// About n^2 / 2: each insertion at the front of n held.
const REVERSE: usize = (N as usize) * (N as usize) / 2;
/// About n^2 / 4: each insertion in the middle of n held (a deque moves the shorter half).
const MIDDLE: usize = (N as usize) * (N as usize) / 4;

/// 1..=n in the order that puts each one in the middle of those already sent: 1, n, 2, n-1, ...
fn middle_first(n: u32) -> Vec<u32> {
    let (mut lo, mut hi) = (1, n);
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

/// The whole message `0..=last`, as `fragment` numbers its bytes.
fn message(last: u32) -> Bytes {
    (0..=last)
        .flat_map(|position| byte(position).to_vec())
        .collect()
}

/// Unordered DATA (the review's case): the middle fragments of one message in descending TSN
/// order, above a gap at the cumulative TSN plus one. Then its first and last fragments: the
/// message is delivered whole and in order.
#[test]
fn unordered_fragments_in_reverse_order_cost_no_shifting() -> Result<()> {
    let mut a = receiver(false);
    let base = a.peer_last_tsn;
    let before = placement_work(&a);
    for position in (1..=N).rev() {
        a.handle_data(&fragment(
            base.wrapping_add(1 + position),
            0,
            position,
            true,
            false,
            false,
            false,
        ))?;
    }
    let work = placement_work(&a) - before;
    bound("unordered DATA fragments in reverse order", work, REVERSE);
    assert_eq!(held(&a), N as usize, "every middle fragment is held");
    a.handle_data(&fragment(
        base.wrapping_add(1),
        0,
        0,
        true,
        true,
        false,
        false,
    ))?;
    a.handle_data(&fragment(
        base.wrapping_add(N + 2),
        0,
        N + 1,
        true,
        false,
        true,
        false,
    ))?;
    assert_eq!(read_all(&mut a, STREAM), vec![message(N + 1)]);
    assert_eq!(held(&a), 0);
    Ok(())
}

/// Ordered DATA: the same for the middle fragments of one ordered message (SSN 0, the one due).
#[test]
fn ordered_fragments_of_one_message_in_reverse_order_cost_no_shifting() -> Result<()> {
    let mut a = receiver(false);
    let base = a.peer_last_tsn;
    let before = placement_work(&a);
    for position in (1..=N).rev() {
        a.handle_data(&fragment(
            base.wrapping_add(1 + position),
            0,
            position,
            false,
            false,
            false,
            false,
        ))?;
    }
    let work = placement_work(&a) - before;
    bound("ordered DATA fragments in reverse order", work, REVERSE);
    assert_eq!(held(&a), N as usize);
    a.handle_data(&fragment(
        base.wrapping_add(1),
        0,
        0,
        false,
        true,
        false,
        false,
    ))?;
    a.handle_data(&fragment(
        base.wrapping_add(N + 2),
        0,
        N + 1,
        false,
        false,
        true,
        false,
    ))?;
    assert_eq!(read_all(&mut a, STREAM), vec![message(N + 1)]);
    Ok(())
}

/// Ordered DATA: one middle fragment of each of `N` messages (Stream Sequence Numbers 1 to N),
/// sent so that each message lands in the middle of those held.
#[test]
fn ordered_messages_in_middle_first_order_cost_no_shifting() -> Result<()> {
    let mut a = receiver(false);
    let base = a.peer_last_tsn;
    let before = placement_work(&a);
    for ssn in middle_first(N) {
        a.handle_data(&fragment(
            base.wrapping_add(1 + ssn),
            ssn,
            1,
            false,
            false,
            false,
            false,
        ))?;
    }
    let work = placement_work(&a) - before;
    bound("ordered DATA messages middle first", work, MIDDLE);
    assert_eq!(held(&a), N as usize);
    Ok(())
}

/// I-DATA (RFC 8260): the middle fragments of one unordered message in descending Fragment
/// Sequence Number order, then its first and last.
#[test]
fn interleaved_fragments_in_reverse_order_cost_no_shifting() -> Result<()> {
    let mut a = receiver(true);
    let base = a.peer_last_tsn;
    let before = placement_work(&a);
    for (i, position) in (1..=N).rev().enumerate() {
        a.handle_data(&fragment(
            base.wrapping_add(2 + i as u32),
            0,
            position,
            true,
            false,
            false,
            true,
        ))?;
    }
    let work = placement_work(&a) - before;
    bound("I-DATA fragments in reverse order", work, REVERSE);
    assert_eq!(held(&a), N as usize);
    a.handle_data(&fragment(
        base.wrapping_add(1),
        0,
        0,
        true,
        true,
        false,
        true,
    ))?;
    a.handle_data(&fragment(
        base.wrapping_add(N + 2),
        0,
        N + 1,
        true,
        false,
        true,
        true,
    ))?;
    assert_eq!(read_all(&mut a, STREAM), vec![message(N + 1)]);
    Ok(())
}

/// I-DATA: one middle fragment of each of `N` unordered messages (Message Identifiers 1 to N),
/// then of `N` ordered ones, each landing in the middle of those held.
#[test]
fn interleaved_messages_in_middle_first_order_cost_no_shifting() -> Result<()> {
    for unordered in [true, false] {
        let mut a = receiver(true);
        let base = a.peer_last_tsn;
        let before = placement_work(&a);
        for mid in middle_first(N) {
            a.handle_data(&fragment(
                base.wrapping_add(1 + mid),
                mid,
                1,
                unordered,
                false,
                false,
                true,
            ))?;
        }
        let work = placement_work(&a) - before;
        let case = if unordered {
            "unordered I-DATA messages middle first"
        } else {
            "ordered I-DATA messages middle first"
        };
        bound(case, work, MIDDLE);
        assert_eq!(held(&a), N as usize, "unordered: {unordered}");
    }
    Ok(())
}

/// After every DATA chunk the receiver looks for a message that can start delivering in parts
/// (`Association::reindex_stream`, RFC 9260 6.9). A message whose first fragment came and whose
/// middle fragments follow in order, never its last, has a run that only grows: walked whole
/// for each chunk, `N` chunks cost about N^2 / 2 fragments walked. Below the partial delivery
/// point (half the receive buffer by default) no message can start delivering in parts, and
/// nothing is walked. Ordered and unordered DATA; the runs are held, not delivered.
#[test]
fn a_run_growing_below_the_partial_delivery_point_is_not_walked_for_each_chunk() -> Result<()> {
    for unordered in [false, true] {
        let mut a = receiver(false);
        let base = a.peer_last_tsn;
        a.handle_data(&fragment(
            base.wrapping_add(1),
            0,
            0,
            unordered,
            true,
            false,
            false,
        ))?;
        let before = scans(&a);
        for position in 1..=N {
            a.handle_data(&fragment(
                base.wrapping_add(1 + position),
                0,
                position,
                unordered,
                false,
                false,
                false,
            ))?;
        }
        let walked = scans(&a) - before;
        let case = if unordered {
            "unordered DATA run growing in order"
        } else {
            "ordered DATA run growing in order"
        };
        eprintln!(
            "{case}: {walked} fragments walked for {N} chunks (bound {BOUND}; walking the run each time is about {REVERSE})"
        );
        assert!(
            walked <= BOUND,
            "{case}: {walked} fragments walked for {N} chunks, bound {BOUND} (walking the run each time is about {REVERSE})"
        );
        assert_eq!(held(&a), N as usize + 1, "{case}: the run is held");
        assert!(
            read_all(&mut a, STREAM).is_empty(),
            "{case}: nothing is whole"
        );
    }
    Ok(())
}

/// The same above the partial delivery point (here 64 bytes), where messages start delivering
/// in parts and the receiver keeps asking which can, after every chunk, while the application
/// reads nothing: an ordered and an unordered DATA run, and an unordered I-DATA one, each a
/// first fragment and then middle fragments in order. The run is not walked for each chunk.
#[test]
fn a_run_growing_above_the_partial_delivery_point_is_not_walked_for_each_chunk() -> Result<()> {
    for (unordered, interleaving) in [(false, false), (true, false), (true, true)] {
        let mut a = create_association(TransportConfig::default().with_partial_delivery_point(64));
        a.control_queue.clear();
        a.timers.stop(Timer::T1Init);
        a.set_state(AssociationState::Established);
        if interleaving {
            a.set_interleaving(true);
        }
        let base = a.peer_last_tsn;
        a.handle_data(&fragment(
            base.wrapping_add(1),
            0,
            0,
            unordered,
            true,
            false,
            interleaving,
        ))?;
        let before = scans(&a);
        for position in 1..=N {
            a.handle_data(&fragment(
                base.wrapping_add(1 + position),
                0,
                position,
                unordered,
                false,
                false,
                interleaving,
            ))?;
        }
        let walked = scans(&a) - before;
        let case =
            format!("unordered {unordered}, I-DATA {interleaving}: run growing above the point");
        eprintln!(
            "{case}: {walked} walked for {N} chunks (bound {BOUND}; walking the run each time is about {REVERSE})"
        );
        assert!(
            walked <= BOUND,
            "{case}: {walked} walked for {N} chunks, bound {BOUND} (walking the run each time is about {REVERSE})"
        );
        assert_eq!(held(&a), N as usize + 1, "{case}: held, nothing read");
    }
    Ok(())
}

/// Each time the cumulative TSN jumps by two or more (a gap filled, which a peer can do with
/// every other chunk) the receiver looks for fragments that lost the start of their message.
/// Only the streams that hold such a candidate at or below the cumulative TSN are looked at:
/// with 1000 streams each holding the first fragment of a message (no candidate), `N` jumps
/// look at none of them (every stream with data, each time, before: 1000 N).
#[test]
fn a_cumulative_tsn_jump_looks_at_no_stream_without_a_candidate_orphan() -> Result<()> {
    const STREAMS: u32 = 1000;
    let mut a = receiver(false);
    let base = a.peer_last_tsn;
    let chunk = |tsn: u32, stream: u16, whole: bool| ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        unordered: true,
        beginning_fragment: true,
        ending_fragment: whole,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"x"),
        ..Default::default()
    };
    for s in 0..STREAMS {
        a.handle_data(&chunk(base.wrapping_add(1 + s), s as u16, false))?;
    }
    let before = a.discard_visits;
    let mut tsn = base.wrapping_add(1 + STREAMS);
    for _ in 0..N {
        // The second first, then the first: the cumulative TSN jumps by two.
        a.handle_data(&chunk(tsn.wrapping_add(1), 0, true))?;
        a.handle_data(&chunk(tsn, 0, true))?;
        tsn = tsn.wrapping_add(2);
    }
    assert_eq!(a.peer_last_tsn, tsn.wrapping_sub(1), "every gap filled");
    let visits = a.discard_visits - before;
    eprintln!(
        "{N} jumps with {STREAMS} streams holding data: {visits} streams looked at \
         (bound {N}; every stream each time is {})",
        N * STREAMS
    );
    assert!(
        visits <= N as usize,
        "{visits} streams looked at for {N} jumps"
    );
    Ok(())
}

/// The constant a fragment pays besides its own insertion, in the queue the bench
/// `SCTP/recv-reverse-fragments/{ordered,unordered}-N` drives (`ReassemblyQueue::push`, middle
/// fragments in reverse order). The placement bound above stays at two per chunk when each
/// insertion grows dearer: after perf-1 the indexes added for later passes (a byte-sum treap and
/// a cut set per message, the per-message facts) made every fragment remove its key from the
/// treap before putting it in and rewrite every index of its message, and the bench went from
/// 398 µs to 3.14 ms at 4,096 fragments with no test noticing
/// (`handoff/sctp-reassembly-regression.md`). Bounded here, per case:
///
/// * tree nodes entered (`aug_tree::visits`). DATA keeps its runs in a map of runs and needs no
///   byte sums (every removal is at an end of a run): none for unordered DATA, one per
///   fragment for ordered DATA (its message's lowest TSN in `ordered_lowest`). I-DATA keeps the
///   sums (its renege can split a run): one descent per fragment, about ln N + 1 nodes for keys
///   in descending order, 8.3 on average at N = 4,096 in a model of the treap, against 26 to 39
///   for the removal-first insertion;
/// * index entries written (`reassembly_queue::index_writes`): only facts that changed are
///   rewritten, the first fragment's message once and then two entries and the facts per
///   fragment (ordered DATA: the first fragment moves; I-DATA: its TSN map, and the highest TSN
///   and the first fragment move);
/// * fragments walked (`fragments_walked`): none (a DATA run split would walk).
#[test]
fn a_fragment_in_reverse_order_costs_one_descent_and_few_index_writes() {
    use crate::queue::aug_tree::visits;
    use crate::queue::reassembly_queue::{ReassemblyQueue, fragments_walked, index_writes};

    let n = N as usize;
    /// What the removal-first insertion entered per fragment (fewest seen in the model).
    const REMOVAL_FIRST: usize = 26;
    // (case, unordered, I-DATA, tree nodes bound, index writes bound)
    for (case, unordered, interleaved, visit_bound, write_bound) in [
        ("ordered DATA", false, false, n, 3 * n + 4),
        ("unordered DATA", true, false, 0, 0),
        ("ordered I-DATA", false, true, 12 * n, 6 * n),
        ("unordered I-DATA", true, true, 12 * n, 6 * n),
    ] {
        let mut q = ReassemblyQueue::new(0);
        q.interleaved = interleaved;
        let (visits_before, writes_before, walked_before) =
            (visits(), index_writes(), fragments_walked());
        for (i, position) in (1..=N).rev().enumerate() {
            q.push(ChunkPayloadData {
                // DATA: the TSN gives the order (descending); I-DATA: the FSN does, and the TSNs
                // rise as they are sent.
                tsn: 1000u32.wrapping_add(if interleaved { 1 + i as u32 } else { position }),
                stream_identifier: 0,
                fsn: if interleaved { position } else { 0 },
                i_data: interleaved,
                unordered,
                payload_type: PayloadProtocolIdentifier::Binary,
                user_data: byte(position),
                ..Default::default()
            });
        }
        let entered = visits() - visits_before;
        let written = index_writes() - writes_before;
        let walked = fragments_walked() - walked_before;
        eprintln!(
            "{case}: {entered} tree nodes entered (bound {visit_bound}; a removal-first treap \
             insertion per fragment about {} or more), {written} index entries written (bound \
             {write_bound}), {walked} fragments walked for {N} fragments in reverse order",
            REMOVAL_FIRST * n
        );
        assert_eq!(q.get_num_bytes(), n, "{case}: every fragment is held");
        assert!(
            entered <= visit_bound,
            "{case}: {entered} tree nodes entered for {N} fragments, bound {visit_bound}"
        );
        assert!(
            written <= write_bound,
            "{case}: {written} index entries written for {N} fragments, bound {write_bound}"
        );
        assert_eq!(walked, 0, "{case}: fragments walked");
    }
}
