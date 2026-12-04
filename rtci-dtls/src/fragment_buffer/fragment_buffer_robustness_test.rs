//! What a sender who can spoof the peer's address can do to reassembly with unauthenticated
//! epoch-0 records: none of it may keep the genuine messages from being reassembled.

use super::*;

/// One epoch-0 handshake record holding one fragment.
fn fragment_record(
    record_sequence: u8,
    handshake_type: u8,
    length: u32,
    message_sequence: u16,
    fragment_offset: u32,
    fragment: &[u8],
) -> Vec<u8> {
    let mut body = vec![handshake_type];
    body.extend_from_slice(&length.to_be_bytes()[1..]);
    body.extend_from_slice(&message_sequence.to_be_bytes());
    body.extend_from_slice(&fragment_offset.to_be_bytes()[1..]);
    body.extend_from_slice(&(fragment.len() as u32).to_be_bytes()[1..]);
    body.extend_from_slice(fragment);
    let mut record = vec![
        0x16,
        0xfe,
        0xfd,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        record_sequence,
    ];
    record.extend_from_slice(&(body.len() as u16).to_be_bytes());
    record.extend_from_slice(&body);
    record
}

/// A complete three-byte ServerHelloDone-shaped message (type 14) under `message_sequence`.
fn genuine_record(record_sequence: u8, message_sequence: u16) -> Vec<u8> {
    fragment_record(
        record_sequence,
        14,
        3,
        message_sequence,
        0,
        &[0x01, 0x02, 0x03],
    )
}

/// A forged first fragment that disagrees with the genuine message's length used to win offset 0
/// for good, so the genuine message never reassembled.
#[test]
fn a_conflicting_forged_fragment_does_not_block_the_genuine_message() -> Result<()> {
    let mut f = FragmentBuffer::new();
    f.push(&fragment_record(0, 14, 1000, 0, 0, &[0xee; 10]))?;
    assert!(f.pop().is_err(), "the forged fragment alone is incomplete");

    f.push(&genuine_record(1, 0))?;
    let (message, epoch) = f.pop()?;
    assert_eq!(epoch, 0);
    assert_eq!(
        &message[HANDSHAKE_HEADER_LENGTH..],
        &[0x01, 0x02, 0x03],
        "the genuine message is reassembled"
    );
    Ok(())
}

/// A later genuine fragment replaces a forged one at the same offset with the same reading.
#[test]
fn a_later_fragment_replaces_a_conflicting_one_at_the_same_offset() -> Result<()> {
    let mut f = FragmentBuffer::new();
    // Forged: the right type and length, but its first fragment ends where nothing follows.
    f.push(&fragment_record(0, 14, 6, 0, 0, &[0xee; 2]))?;
    // Genuine: three bytes at offset 0, then three at offset 3.
    f.push(&fragment_record(1, 14, 6, 0, 0, &[0x01, 0x02, 0x03]))?;
    f.push(&fragment_record(2, 14, 6, 0, 3, &[0x04, 0x05, 0x06]))?;
    let (message, _) = f.pop()?;
    assert_eq!(
        &message[HANDSHAKE_HEADER_LENGTH..],
        &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]
    );
    Ok(())
}

/// Fragments far ahead of the next expected message are evicted, so they cannot take every
/// buffer slot and lock the genuine messages out.
#[test]
fn fragments_far_ahead_are_evicted() -> Result<()> {
    let mut f = FragmentBuffer::new();
    for (index, message_sequence) in (1000u16..1000 + MAX_BUFFERED_MESSAGES as u16 + 8).enumerate()
    {
        // Incomplete: two bytes claimed, one sent.
        f.push(&fragment_record(
            index as u8,
            14,
            2,
            message_sequence,
            0,
            &[0xee],
        ))?;
        // As the connection does after every handshake record.
        assert!(f.pop().is_err());
    }
    assert!(
        f.cache.keys().all(|seq| *seq < MESSAGE_SEQUENCE_WINDOW),
        "nothing beyond the window is kept"
    );

    f.push(&genuine_record(200, 0))?;
    assert!(f.pop().is_ok(), "the genuine message still gets a slot");
    Ok(())
}

/// A message that turned out not to parse hands its sequence number out again, so the genuine
/// message under it is still taken.
#[test]
fn unpop_hands_the_sequence_number_out_again() -> Result<()> {
    let mut f = FragmentBuffer::new();
    f.push(&fragment_record(0, 0xff, 3, 0, 0, &[0xee; 3]))?;
    assert!(f.pop().is_ok());
    f.unpop();

    f.push(&genuine_record(1, 0))?;
    let (message, _) = f.pop()?;
    assert_eq!(&message[HANDSHAKE_HEADER_LENGTH..], &[0x01, 0x02, 0x03]);
    Ok(())
}

/// A message sent again after it was popped is handed out by `pop_stale`, once, and no longer
/// sits in the buffer.
#[test]
fn a_repeated_message_is_taken_by_pop_stale() -> Result<()> {
    let mut f = FragmentBuffer::new();
    f.push(&genuine_record(0, 0))?;
    let (first, _) = f.pop()?;

    f.push(&genuine_record(1, 0))?;
    assert!(f.pop().is_err(), "a repeat is not handed out by pop");
    let (repeat, epoch, message_sequence) = f.pop_stale().expect("the repeat is complete");
    assert_eq!((repeat, epoch, message_sequence), (first, 0, 0));
    assert!(f.pop_stale().is_none());
    assert!(f.cache.is_empty());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// RFC 6347 4.2.3: a receiver handles fragments whose ranges overlap, repeat or arrive in any
// order. A peer that retransmits after its path MTU estimate changed sends exactly that.
// ---------------------------------------------------------------------------------------------

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Pushes `ranges` of a 150-byte message (message sequence 0) and returns what `pop` gives.
fn reassemble(ranges: &[(usize, usize)]) -> Result<(Vec<u8>, u16)> {
    let message = pattern(150);
    let mut f = FragmentBuffer::new();
    for (index, (start, end)) in ranges.iter().enumerate() {
        f.push(&fragment_record(
            index as u8,
            11,
            150,
            0,
            *start as u32,
            &message[*start..*end],
        ))?;
    }
    f.pop()
}

#[test]
fn overlapping_fragments_reassemble() -> Result<()> {
    let (message, _) = reassemble(&[(0, 100), (50, 150)])?;
    assert_eq!(&message[HANDSHAKE_HEADER_LENGTH..], pattern(150).as_slice());
    // The header is rebuilt as for one unfragmented message (RFC 6347 4.2.6).
    assert_eq!(
        &message[..HANDSHAKE_HEADER_LENGTH],
        &[11, 0, 0, 150, 0, 0, 0, 0, 0, 0, 0, 150]
    );
    Ok(())
}

#[test]
fn fragments_in_any_order_with_repeats_and_containment_reassemble() -> Result<()> {
    for ranges in [
        // Reverse order.
        vec![(100, 150), (50, 100), (0, 50)],
        // A repeat of the first fragment.
        vec![(0, 60), (0, 60), (60, 150)],
        // One fragment inside another, then the rest.
        vec![(0, 120), (30, 60), (110, 150)],
        // Different fragmentations of the same message, interleaved.
        vec![(0, 40), (75, 150), (25, 80)],
    ] {
        let (message, _) = reassemble(&ranges)?;
        assert_eq!(
            &message[HANDSHAKE_HEADER_LENGTH..],
            pattern(150).as_slice(),
            "{ranges:?}"
        );
    }
    Ok(())
}

#[test]
fn a_message_with_a_hole_is_not_complete() {
    assert!(reassemble(&[(0, 50), (51, 150)]).is_err());
    assert!(reassemble(&[(1, 150)]).is_err());
    assert!(reassemble(&[(0, 149)]).is_err());
}

/// A fragment that claims bytes past the end of its message is not part of it.
#[test]
fn a_fragment_past_the_end_of_its_message_is_ignored() -> Result<()> {
    let message = pattern(150);
    let mut f = FragmentBuffer::new();
    // Offset 140, 20 bytes, of a 150-byte message.
    f.push(&fragment_record(0, 11, 150, 0, 140, &[0xee; 20]))?;
    f.push(&fragment_record(1, 11, 150, 0, 0, &message[..100]))?;
    assert!(f.pop().is_err());
    f.push(&fragment_record(2, 11, 150, 0, 100, &message[100..]))?;
    let (reassembled, _) = f.pop()?;
    assert_eq!(&reassembled[HANDSHAKE_HEADER_LENGTH..], message.as_slice());
    Ok(())
}

/// A forged fragment that overlaps the genuine ones with other bytes must not corrupt or block
/// the message, whether it arrives before or after them.
#[test]
fn a_conflicting_overlapping_fragment_does_not_corrupt_the_message() -> Result<()> {
    let message = pattern(150);
    for forged_first in [true, false] {
        let mut f = FragmentBuffer::new();
        let mut sequence = 0u8;
        let mut push = |f: &mut FragmentBuffer, offset: usize, data: &[u8]| {
            sequence += 1;
            f.push(&fragment_record(sequence, 11, 150, 0, offset as u32, data))
        };
        if forged_first {
            push(&mut f, 40, &[0xee; 20])?;
        }
        push(&mut f, 0, &message[..100])?;
        push(&mut f, 50, &message[50..])?;
        if !forged_first {
            push(&mut f, 40, &[0xee; 20])?;
        }
        let (reassembled, _) = f.pop()?;
        assert_eq!(
            &reassembled[HANDSHAKE_HEADER_LENGTH..],
            message.as_slice(),
            "forged first: {forged_first}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Repeats and junk under the message being reassembled. Every fragment used to be appended, and
// a message at MAX_FRAGMENTS_PER_MESSAGE refused all later ones: 256 junk fragments, or a lossy
// peer's retransmissions, locked the genuine fragments out for good.
// ---------------------------------------------------------------------------------------------

/// The same fragment 300 times holds one fragment, and the rest of the message still completes.
#[test]
fn the_same_fragment_pushed_300_times_is_held_once() -> Result<()> {
    let message = pattern(150);
    let mut f = FragmentBuffer::new();
    for i in 0..300u32 {
        f.push(&fragment_record(i as u8, 11, 150, 0, 0, &message[..100]))?;
        assert!(f.pop().is_err());
    }
    assert_eq!(f.cache[&0].len(), 1, "a repeat adds nothing");
    f.push(&fragment_record(0, 11, 150, 0, 100, &message[100..]))?;
    let (reassembled, _) = f.pop()?;
    assert_eq!(&reassembled[HANDSHAKE_HEADER_LENGTH..], message.as_slice());
    Ok(())
}

/// A fragment carried by one that arrives later goes: it adds nothing either.
#[test]
fn a_fragment_that_carries_held_ones_replaces_them() -> Result<()> {
    let message = pattern(150);
    let mut f = FragmentBuffer::new();
    for start in (0..100).step_by(10) {
        f.push(&fragment_record(
            0,
            11,
            150,
            0,
            start,
            &message[start as usize..][..10],
        ))?;
    }
    f.push(&fragment_record(0, 11, 150, 0, 0, &message[..120]))?;
    assert_eq!(f.cache[&0].len(), 1);
    f.push(&fragment_record(0, 11, 150, 0, 120, &message[120..]))?;
    let (reassembled, _) = f.pop()?;
    assert_eq!(&reassembled[HANDSHAKE_HEADER_LENGTH..], message.as_slice());
    Ok(())
}

/// 300 junk one-byte fragments under the expected message, of another reading and of the
/// genuine one with other bytes: the genuine message still completes, and what is held stays
/// within the bounds.
#[test]
fn junk_under_the_expected_message_does_not_lock_the_genuine_one_out() -> Result<()> {
    let message = pattern(150);
    for same_reading in [false, true] {
        let mut f = FragmentBuffer::new();
        for i in 0..300u32 {
            // Same reading: other bytes everywhere but offset 0, so the junk never makes a
            // message of its own.
            let (handshake_type, length, offset) = if same_reading {
                (11, 150, 1 + i % 149)
            } else {
                (11, 1000, i)
            };
            f.push(&fragment_record(
                i as u8,
                handshake_type,
                length,
                0,
                offset,
                &[0xee],
            ))?;
            assert!(f.pop().is_err());
            assert!(f.cache[&0].len() <= MAX_FRAGMENTS_PER_MESSAGE);
        }
        f.push(&fragment_record(0, 11, 150, 0, 0, &message[..100]))?;
        f.push(&fragment_record(1, 11, 150, 0, 100, &message[100..]))?;
        let (reassembled, _) = f.pop()?;
        assert_eq!(
            &reassembled[HANDSHAKE_HEADER_LENGTH..],
            message.as_slice(),
            "same reading: {same_reading}"
        );
    }
    Ok(())
}

/// Many readings of one message sequence number are held at most `MAX_ASSEMBLY_CANDIDATES` at a
/// time, the one furthest from complete going first; a message longer than any handshake
/// message is not held at all.
#[test]
fn readings_and_lengths_are_bounded() -> Result<()> {
    let mut f = FragmentBuffer::new();
    for length in 1000..1300u32 {
        f.push(&fragment_record(0, 11, length, 0, 0, &[0xee]))?;
    }
    assert_eq!(readings_of(&f.cache[&0]).len(), MAX_ASSEMBLY_CANDIDATES);
    f.push(&fragment_record(
        0,
        11,
        MAX_HANDSHAKE_MESSAGE_LENGTH as u32 + 1,
        1,
        0,
        &[0xee],
    ))?;
    assert!(!f.cache.contains_key(&1));
    f.push(&genuine_record(0, 0))?;
    assert!(f.pop().is_ok());
    Ok(())
}

/// The bytes one junk record carries in the tests below: under a record's 16 KiB.
const CHUNK: usize = 16_000;

/// Pushes message `seq` of `length` bytes, read from `bytes`, in `CHUNK`-byte fragments up to
/// offset `upto`; after each, pops as the connection does and checks the bound.
fn push_in_chunks(
    f: &mut FragmentBuffer,
    seq: u16,
    length: usize,
    upto: usize,
    bytes: &[u8],
) -> Result<usize> {
    let mut pushed = 0;
    for offset in (0..upto).step_by(CHUNK) {
        let end = (offset + CHUNK).min(upto);
        f.push(&fragment_record(
            (offset / CHUNK) as u8,
            11,
            length as u32,
            seq,
            offset as u32,
            &bytes[offset..end],
        ))?;
        pushed += end - offset;
        assert!(
            f.held() <= MAX_BUFFERED_BYTES,
            "one association holds at most {MAX_BUFFERED_BYTES} bytes ({} held)",
            f.held()
        );
        assert_eq!(
            f.held(),
            f.cache.values().map(|frags| bytes_of(frags)).sum::<usize>(),
            "the bytes held are counted as they come and go"
        );
    }
    Ok(pushed)
}

/// Junk of the longest message length, one byte short of complete, under every message
/// sequence number of the window ahead of the next expected one: about 2 MB, which used to be
/// held until a 2 MB cap refused every further handshake record, the genuine ones included.
/// One association now holds at most `MAX_BUFFERED_BYTES`, and the next expected message, as
/// long as any, still completes: the messages furthest ahead give way to it.
#[test]
fn junk_across_the_window_is_held_within_the_association_bound() -> Result<()> {
    let length = MAX_HANDSHAKE_MESSAGE_LENGTH;
    let junk = vec![0xee; length];
    let mut f = FragmentBuffer::new();
    let mut pushed = 0;
    for seq in 1..MESSAGE_SEQUENCE_WINDOW {
        pushed += push_in_chunks(&mut f, seq, length, length - 1, &junk)?;
        assert!(f.pop().is_err(), "nothing under the expected sequence yet");
    }
    assert!(
        pushed > 2 * MAX_BUFFERED_BYTES,
        "the junk is more than twice the bound ({pushed} bytes)"
    );
    // What is kept is what is wanted soonest: the messages nearest the expected one.
    assert!(f.cache.contains_key(&1), "the nearest junk message stays");
    assert!(
        !f.cache.contains_key(&(MESSAGE_SEQUENCE_WINDOW - 1)),
        "the furthest junk message went"
    );

    let message = pattern(length);
    push_in_chunks(&mut f, 0, length, length, &message)?;
    let (reassembled, _) = f.pop()?;
    assert_eq!(&reassembled[HANDSHAKE_HEADER_LENGTH..], message.as_slice());
    Ok(())
}

/// Messages already handed out (kept to see a retransmitted flight) give way before any message
/// still to come.
#[test]
fn messages_already_handed_out_go_before_messages_to_come() -> Result<()> {
    let length = MAX_HANDSHAKE_MESSAGE_LENGTH;
    let junk = vec![0xee; length];
    let mut f = FragmentBuffer::new();
    f.start_at(8);
    for seq in 0..8 {
        push_in_chunks(&mut f, seq, length, length - 1, &junk)?;
    }
    assert!(
        f.cache.contains_key(&7),
        "the latest handed-out message stays"
    );
    let message = pattern(length);
    push_in_chunks(&mut f, 9, length, length - 1, &message)?;
    assert_eq!(
        f.cache.get(&9).map(|frags| bytes_of(frags)),
        Some(length - 1),
        "a message to come is held whole, the handed-out ones making room"
    );
    assert!(
        !f.cache.contains_key(&0),
        "the oldest handed-out message went first"
    );
    Ok(())
}

/// A message of length 0 holds no bytes. When it is the least wanted, shedding used to drop it
/// alone and report 0 bytes freed, and the endpoint, taking 0 for "nothing held", stopped
/// trimming while this buffer still held a message's bytes (S13 a). Shedding now goes on past
/// the empty messages to bytes, as the DTLS 1.3 reassembly does.
#[test]
fn shedding_goes_past_empty_messages_to_bytes() -> Result<()> {
    let mut f = FragmentBuffer::new();
    // Bytes of message 1, and two empty messages further ahead, the least wanted.
    f.push(&fragment_record(0, 11, 100, 1, 0, &[0xee; 50]))?;
    f.push(&fragment_record(
        1,
        14,
        0,
        MESSAGE_SEQUENCE_WINDOW - 1,
        0,
        &[],
    ))?;
    f.push(&fragment_record(
        2,
        14,
        0,
        MESSAGE_SEQUENCE_WINDOW - 2,
        0,
        &[],
    ))?;
    assert_eq!(f.cache.len(), 3);
    assert_eq!(f.held(), 50);

    assert_eq!(
        f.shed_least_wanted(),
        50,
        "the bytes of message 1 are freed"
    );
    assert!(f.cache.is_empty(), "the empty messages went on the way");
    assert_eq!(f.held(), 0);
    assert_eq!(f.shed_least_wanted(), 0, "nothing is held");
    Ok(())
}
