//! A FORWARD TSN (RFC 3758 3.6) or I-FORWARD-TSN (RFC 8260 2.3.1) that names a stream the
//! receiver holds no state for yet: the first message sent on it was abandoned before any of
//! it arrived. The receiver "MUST ... mark the stream sequence number(s) as received", so the
//! stream starts after the skipped message when it is created, or its next message waits for
//! the skipped one for good.

use super::robustness_test::*;
use super::*;
use crate::chunk::chunk_forward_tsn::ChunkForwardTsnStream;
use crate::chunk::chunk_i_forward_tsn::ChunkIForwardTsnStream;
use crate::chunk::chunk_type::*;
use crate::endpoint::link_test::Link;
use stream::ReliabilityType;

const PPI: PayloadProtocolIdentifier = PayloadProtocolIdentifier::Binary;

fn receiver() -> Association {
    let mut a = create_association(TransportConfig::default());
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    a.use_forward_tsn = true;
    a
}

fn ordered(tsn: u32, stream: u16, ssn: u16, payload: &'static [u8]) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        stream_sequence_number: ssn,
        beginning_fragment: true,
        ending_fragment: true,
        payload_type: PPI,
        user_data: Bytes::from_static(payload),
        ..Default::default()
    }
}

/// RFC 3758 3.6: the FORWARD TSN skips TSN 1, SSN 0 of stream 5, which this side has never
/// seen. The message with SSN 1 that follows is delivered at once.
#[test]
fn a_forward_tsn_for_a_stream_not_seen_yet_moves_its_first_expected_ssn() -> Result<()> {
    let mut a = receiver();
    let base = a.peer_last_tsn;
    assert!(!a.streams.contains_key(&5), "precondition: no stream 5 yet");
    a.handle_forward_tsn(&ChunkForwardTsn {
        new_cumulative_tsn: base.wrapping_add(1),
        streams: vec![ChunkForwardTsnStream {
            identifier: 5,
            sequence: 0,
        }],
    })?;
    assert_eq!(base.wrapping_add(1), a.peer_last_tsn, "TSN 1 is skipped");
    assert!(!a.streams.contains_key(&5), "no stream is opened by it");

    a.handle_data(&ordered(base.wrapping_add(2), 5, 1, b"second"))?;
    assert_eq!(
        vec![Bytes::from_static(b"second")],
        read_all(&mut a, 5),
        "SSN 1 waited for the skipped SSN 0"
    );
    Ok(())
}

/// The same for I-FORWARD-TSN, by Message Identifier, for ordered and unordered messages:
/// MID 0 of each kind on stream 7 is skipped before stream 7 exists.
#[test]
fn an_i_forward_tsn_for_a_stream_not_seen_yet_moves_its_first_expected_mid() -> Result<()> {
    let mut a = receiver();
    a.set_interleaving(true);
    let base = a.peer_last_tsn;
    a.handle_i_forward_tsn(&ChunkIForwardTsn {
        new_cumulative_tsn: base.wrapping_add(2),
        streams: vec![
            ChunkIForwardTsnStream {
                identifier: 7,
                unordered: false,
                mid: 0,
            },
            ChunkIForwardTsnStream {
                identifier: 7,
                unordered: true,
                mid: 0,
            },
        ],
    })?;
    assert_eq!(base.wrapping_add(2), a.peer_last_tsn);
    assert!(!a.streams.contains_key(&7), "precondition: no stream 7 yet");

    a.handle_data(&ChunkPayloadData {
        i_data: true,
        mid: 1,
        ..ordered(base.wrapping_add(3), 7, 0, b"mid 1")
    })?;
    assert_eq!(
        vec![Bytes::from_static(b"mid 1")],
        read_all(&mut a, 7),
        "MID 1 waited for the skipped MID 0"
    );
    Ok(())
}

/// What is kept is bounded by the negotiated inbound streams: an entry for a stream the peer
/// may not send on keeps nothing (its DATA is discarded anyway, RFC 9260 6.5), an entry for a
/// stream it may use keeps one value, the latest of those skipped.
#[test]
fn what_a_forward_tsn_skips_on_unseen_streams_is_bounded_by_the_stream_count() -> Result<()> {
    let mut a = receiver();
    a.my_max_num_inbound_streams = 16;
    let base = a.peer_last_tsn;
    let entry = |identifier, sequence| ChunkForwardTsnStream {
        identifier,
        sequence,
    };
    a.handle_forward_tsn(&ChunkForwardTsn {
        new_cumulative_tsn: base.wrapping_add(3),
        streams: vec![
            entry(3, 0),
            entry(3, 2),
            entry(3, 1),
            entry(16, 0),
            entry(1000, 0),
        ],
    })?;
    assert_eq!(base.wrapping_add(3), a.peer_last_tsn);
    assert_eq!(
        vec![((3, false), 2)],
        a.recovery
            .as_ref()
            .map(|r| {
                r.skipped_on_absent_streams
                    .iter()
                    .map(|(k, v)| (*k, *v))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        "streams 16 and 1000 are beyond the 16 negotiated"
    );
    assert!(a.streams.is_empty(), "no stream was opened");

    a.handle_data(&ordered(base.wrapping_add(4), 3, 3, b"ssn 3"))?;
    assert_eq!(vec![Bytes::from_static(b"ssn 3")], read_all(&mut a, 3));
    assert!(
        a.recovery
            .as_ref()
            .is_none_or(|r| r.skipped_on_absent_streams.is_empty()),
        "taken by the stream"
    );
    Ok(())
}

/// End to end, the case that stalled: an ordered stream with no retransmissions (a
/// negotiated data channel with maxRetransmits 0 sends no DCEP OPEN first) whose very first
/// message is lost. The sender abandons it and sends FORWARD TSN; the receiver, which never
/// saw the stream, delivers the second message.
#[test]
fn an_ordered_stream_whose_first_message_is_abandoned_does_not_stall() {
    let mut link = Link::new(TransportConfig::default(), TransportConfig::default(), 331);
    link.connect();
    let mut data_packets = 0;
    link.filter = Some(Box::new(move |from_client: bool, datagram: &Bytes| {
        if from_client
            && chunks_of(datagram)
                .iter()
                .any(|c| c[0] == CT_PAYLOAD_DATA.0)
        {
            data_packets += 1;
            return data_packets == 1;
        }
        false
    }));
    let skipped_before = link.server.conn().peer_last_tsn;
    let now = link.now;
    {
        let a = link.client.conn();
        let mut s = a.open_stream(5, PPI).unwrap();
        s.set_reliability_params(false, ReliabilityType::Rexmit, 0)
            .unwrap();
        s.write_sctp(now, &Bytes::from_static(b"first"), PPI)
            .unwrap();
    }
    // The first message is lost, abandoned at the retransmission timeout, and the FORWARD TSN
    // reaches the receiver before any DATA of stream 5 does.
    let deadline = link.now + Duration::from_secs(10);
    assert!(
        link.run_until(deadline, |l| l.server.conn().peer_last_tsn
            != skipped_before),
        "precondition: a FORWARD TSN skipped the lost message"
    );
    assert_eq!(1, link.dropped, "precondition: the first message was lost");
    assert!(
        !link.server.conn().streams.contains_key(&5),
        "precondition: the receiver has not seen stream 5"
    );
    link.client
        .conn()
        .stream(5)
        .unwrap()
        .write_sctp(link.now, &Bytes::from_static(b"second"), PPI)
        .unwrap();

    let deadline = link.now + Duration::from_secs(30);
    assert!(
        link.run_until(deadline, |l| !l.server.received.is_empty()),
        "the second message never arrived"
    );
    assert_eq!(
        vec![(5, Bytes::from_static(b"second"))],
        link.server.received
    );
}
