//! The I bit (RFC 7053, RFC 9260 3.3.1): set on the last DATA chunk before a SHUTDOWN
//! (`shutdown_test.rs`) and before a stream reset (RFC 7053 5.1: "The sending of an Outgoing
//! SSN Reset Request Parameter or an SSN/TSN Reset Request Parameter is pending"), not
//! elsewhere. Measured and refused: the I bit on a chunk that fills the congestion or
//! receiver window, or that empties the send queue. With them a lone message was acknowledged
//! a round trip after it was sent instead of after the 200 ms delayed SACK (20 ms against
//! 220 ms over 10 ms each way), but a slow reader's window was never seen advertised closed
//! with space left (`zero_window_progress_test.rs`) and an ordered stream with no
//! retransmissions delivered 2153 of 3000 messages under 3 % loss and reordering
//! (`wrap_soak_test.rs`, which requires more than 3/4): run 46413684851.

use super::*;

const PPI: PayloadProtocolIdentifier = PayloadProtocolIdentifier::Binary;

/// RFC 7053 5.1: the last DATA chunk sent before an Outgoing SSN Reset Request asks for an
/// immediate SACK; the one before it does not.
#[test]
fn the_last_data_before_a_stream_reset_asks_for_an_immediate_sack() -> Result<()> {
    let mut a = timed_test_association();
    let now = Instant::now();
    {
        let mut s = a.open_stream(1, PPI)?;
        s.write_sctp(now, &Bytes::from_static(b"one"), PPI)?;
        s.write_sctp(now, &Bytes::from_static(b"two"), PPI)?;
    }
    a.send_reset_request(now, 1)?;
    let sent = transmitted_data(&a.gather_outbound(now).0);
    assert_eq!(
        vec![false, true],
        sent.iter().map(|c| c.immediate_sack).collect::<Vec<_>>()
    );
    Ok(())
}

/// Refused (see the module): no I bit on a chunk that empties the send queue, nor on one that
/// fills the receiver's window.
#[test]
fn a_lone_message_and_a_window_filling_chunk_carry_no_i_bit() -> Result<()> {
    let mut a = timed_test_association();
    let now = Instant::now();
    a.open_stream(1, PPI)?
        .write_sctp(now, &Bytes::from_static(b"lone"), PPI)?;
    let sent = transmitted_data(&a.gather_outbound(now).0);
    assert_eq!(1, sent.len());
    assert!(!sent[0].immediate_sack, "the queue it empties");

    {
        let mut s = a.stream(1)?;
        for _ in 0..3 {
            s.write_sctp(now, &Bytes::from(vec![9u8; 100]), PPI)?;
        }
    }
    a.rwnd = 150;
    let sent = transmitted_data(&a.gather_outbound(now).0);
    assert_eq!(1, sent.len());
    assert!(!sent[0].immediate_sack, "the receiver window it fills");
    Ok(())
}
