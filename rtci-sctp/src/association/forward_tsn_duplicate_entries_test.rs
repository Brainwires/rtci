//! A FORWARD TSN (RFC 3758 3.6) or I-FORWARD-TSN (RFC 8260 2.3.1) that names one stream many
//! times (sec-9). A sender lists each stream once, with "the largest stream sequence number in
//! this stream being skipped" (RFC 3758 3.5); a connected peer can still repeat an entry
//! thousands of times in one chunk. Each entry used to cost a pass over the stream's whole
//! reassembly queue: the chunk is applied as its largest entry per stream (per stream and U
//! flag for I-FORWARD-TSN), the largest in serial-number order (RFC 1982), with one pass per
//! stream.

use super::robustness_test::*;
use super::*;
use crate::chunk::chunk_forward_tsn::ChunkForwardTsnStream;
use crate::chunk::chunk_i_forward_tsn::ChunkIForwardTsnStream;

const PPI: PayloadProtocolIdentifier = PayloadProtocolIdentifier::Binary;

fn receiver(interleaving: bool) -> Association {
    let mut a = create_association(TransportConfig::default());
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    a.use_forward_tsn = true;
    if interleaving {
        a.set_interleaving(true);
    }
    a
}

/// A DATA chunk (an I-DATA chunk with `mid`) of stream `stream`: a whole message, or only its
/// first fragment when `whole` is false.
fn data(
    tsn: u32,
    stream: u16,
    sequence: u32,
    unordered: bool,
    whole: bool,
    interleaving: bool,
    payload: &'static [u8],
) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        stream_sequence_number: if interleaving { 0 } else { sequence as u16 },
        i_data: interleaving,
        mid: if interleaving { sequence } else { 0 },
        unordered,
        beginning_fragment: true,
        ending_fragment: whole,
        payload_type: PPI,
        user_data: Bytes::from_static(payload),
        ..Default::default()
    }
}

/// What a forward-TSN chunk left: the cumulative TSN, what stream `stream` delivers, the
/// bytes it still holds, its next expected SSN and MID, and what is kept for streams not seen
/// yet.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    peer_last_tsn: u32,
    delivered: Vec<Bytes>,
    held_bytes: usize,
    next_ssn: u16,
    next_mid: u32,
    skipped_on_absent_streams: Vec<((u16, bool), u32)>,
}

fn outcome(a: &mut Association, stream: u16) -> Outcome {
    let delivered = read_all(a, stream);
    let s = &a.streams[&stream];
    let mut skipped: Vec<_> = a
        .recovery
        .as_ref()
        .map(|r| {
            r.skipped_on_absent_streams
                .iter()
                .map(|(k, v)| (*k, *v))
                .collect()
        })
        .unwrap_or_default();
    skipped.sort_unstable();
    Outcome {
        peer_last_tsn: a.peer_last_tsn,
        delivered,
        held_bytes: s.get_num_bytes_in_reassembly_queue(),
        next_ssn: s.reassembly_queue.next_ssn(),
        next_mid: s.reassembly_queue.next_mid(),
        skipped_on_absent_streams: skipped,
    }
}

/// RFC 3758 3.6: stream 3 holds the first fragment of SSN 1, the whole SSN 3 and the first
/// fragment of SSN 5; the chunk skips TSNs up to SSN 2. A chunk that names stream 3 a
/// thousand and five times (SSNs 0, 65534, 2, 1, 2, then 1 a thousand times: the largest in
/// serial-number order is 2, not 65534, which is behind 0) and stream 9, which this side has
/// not seen, three times leaves exactly what the chunk with the single largest entry of each
/// leaves, and costs stream 3 one pass over its reassembly queue.
#[test]
fn a_forward_tsn_naming_a_stream_many_times_is_applied_once_as_its_largest_entry() -> Result<()> {
    let entry = |identifier, sequence| ChunkForwardTsnStream {
        identifier,
        sequence,
    };
    let mut repeated = vec![
        entry(3, 0),
        entry(9, 0),
        entry(3, 65534),
        entry(3, 2),
        entry(9, 3),
        entry(3, 1),
        entry(3, 2),
        entry(9, 1),
    ];
    repeated.extend((0..1000).map(|_| entry(3, 1)));
    let largest = vec![entry(3, 2), entry(9, 3)];

    let mut outcomes = vec![];
    for (streams, passes) in [(repeated, 1), (largest, 1)] {
        let mut a = receiver(false);
        let base = a.peer_last_tsn;
        a.handle_data(&data(
            base.wrapping_add(2),
            3,
            1,
            false,
            false,
            false,
            b"one, part",
        ))?;
        a.handle_data(&data(
            base.wrapping_add(4),
            3,
            3,
            false,
            true,
            false,
            b"three",
        ))?;
        a.handle_data(&data(
            base.wrapping_add(6),
            3,
            5,
            false,
            false,
            false,
            b"five, part",
        ))?;
        assert!(
            read_all(&mut a, 3).is_empty(),
            "precondition: SSN 0 is missing"
        );
        let passes_before = a.streams[&3].reassembly_queue.forward_passes();
        a.handle_forward_tsn(&ChunkForwardTsn {
            new_cumulative_tsn: base.wrapping_add(3),
            streams,
        })?;
        assert_eq!(
            a.streams[&3].reassembly_queue.forward_passes() - passes_before,
            passes,
            "passes over stream 3's reassembly queue for one chunk"
        );
        let result = outcome(&mut a, 3);
        assert_eq!(result.delivered, vec![Bytes::from_static(b"three")]);
        assert_eq!(result.next_ssn, 4);
        assert_eq!(result.skipped_on_absent_streams, vec![((9, false), 3)]);
        outcomes.push((base, result));
    }
    let (base_a, a) = &outcomes[0];
    let (base_b, b) = &outcomes[1];
    assert_eq!(
        (
            a.peer_last_tsn.wrapping_sub(*base_a),
            &a.delivered,
            a.held_bytes,
            a.next_ssn
        ),
        (
            b.peer_last_tsn.wrapping_sub(*base_b),
            &b.delivered,
            b.held_bytes,
            b.next_ssn
        ),
        "the repeated chunk did what its largest entries do"
    );
    assert_eq!(a.skipped_on_absent_streams, b.skipped_on_absent_streams);
    Ok(())
}

/// RFC 8260 2.3.1: the same for I-FORWARD-TSN, per stream and U flag. Stream 7 holds the first
/// fragment of ordered MID 1, the whole ordered MID 3 and the first fragment of unordered
/// MID 0. A chunk that names (7, ordered) a thousand and five times (largest MID 2 in serial
/// order; 0xffff_fff0 is behind 0) and (7, unordered) five hundred times leaves what the chunk
/// with one entry of each leaves, and costs two passes: one per (stream, U flag).
#[test]
fn an_i_forward_tsn_naming_a_stream_many_times_is_applied_once_per_stream_and_flag() -> Result<()> {
    let entry = |unordered, mid| ChunkIForwardTsnStream {
        identifier: 7,
        unordered,
        mid,
    };
    let mut repeated = vec![
        entry(false, 0),
        entry(true, 0),
        entry(false, 0xffff_fff0),
        entry(false, 2),
        entry(false, 1),
        entry(false, 2),
    ];
    repeated.extend((0..1000).map(|_| entry(false, 1)));
    repeated.extend((0..499).map(|_| entry(true, 0)));
    let largest = vec![entry(false, 2), entry(true, 0)];

    let mut outcomes = vec![];
    for streams in [repeated, largest] {
        let mut a = receiver(true);
        let base = a.peer_last_tsn;
        a.handle_data(&data(
            base.wrapping_add(2),
            7,
            1,
            false,
            false,
            true,
            b"one, part",
        ))?;
        a.handle_data(&data(
            base.wrapping_add(3),
            7,
            0,
            true,
            false,
            true,
            b"u0, part",
        ))?;
        a.handle_data(&data(
            base.wrapping_add(5),
            7,
            3,
            false,
            true,
            true,
            b"three",
        ))?;
        assert!(
            read_all(&mut a, 7).is_empty(),
            "precondition: MID 0 is missing"
        );
        let passes_before = a.streams[&7].reassembly_queue.forward_passes();
        a.handle_i_forward_tsn(&ChunkIForwardTsn {
            new_cumulative_tsn: base.wrapping_add(4),
            streams,
        })?;
        assert_eq!(
            a.streams[&7].reassembly_queue.forward_passes() - passes_before,
            2,
            "passes over stream 7's reassembly queue for one chunk"
        );
        let result = outcome(&mut a, 7);
        assert_eq!(result.delivered, vec![Bytes::from_static(b"three")]);
        assert_eq!(result.next_mid, 4);
        outcomes.push((base, result));
    }
    let (base_a, a) = &outcomes[0];
    let (base_b, b) = &outcomes[1];
    assert_eq!(
        (
            a.peer_last_tsn.wrapping_sub(*base_a),
            &a.delivered,
            a.held_bytes,
            a.next_mid
        ),
        (
            b.peer_last_tsn.wrapping_sub(*base_b),
            &b.delivered,
            b.held_bytes,
            b.next_mid
        ),
        "the repeated chunk did what its largest entries do"
    );
    Ok(())
}

/// The reduction itself: one entry per key, the largest in serial-number order, in the order
/// the keys first appear; a list without repeats comes back as it is.
#[test]
fn forward_tsn_entries_reduce_to_the_largest_per_stream_in_serial_order() {
    assert_eq!(
        largest_per_stream(
            [(3u16, 0u16), (9, 7), (3, 65534), (3, 2), (9, 6), (3, 1)],
            sna16lt
        ),
        vec![(3, 2), (9, 7)]
    );
    // Across the wrap: 65535 then 0 then 1 is a forward run, so 1 is the largest.
    assert_eq!(
        largest_per_stream([(1u16, 65535u16), (1, 0), (1, 1)], sna16lt),
        vec![(1, 1)]
    );
    assert_eq!(
        largest_per_stream(
            [
                ((7u16, false), 5u32),
                ((7, true), 1),
                ((7, false), u32::MAX),
                ((7, false), 6)
            ],
            sna32lt
        ),
        vec![((7, false), 6), ((7, true), 1)]
    );
    let distinct = [(1u16, 4u16), (2, 9), (3, 0)];
    assert_eq!(largest_per_stream(distinct, sna16lt), distinct.to_vec());
}
