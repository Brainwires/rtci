//! A DCEP message (RFC 8832, PPI 50) is the data channel layer's own: it takes no part in the
//! stream's buffered amount, so its acknowledgement releases nothing and announces no
//! `BufferedAmountLow` (W3C webrtc-pc `bufferedAmount` counts what `send()` queued). Before,
//! the DATA_CHANNEL_OPEN of a channel opened before its ACK counted: its SACK took the
//! buffered amount from its length to zero, a "crossing" of the default threshold 0 reported
//! while the application's messages were still queued above the channel's real threshold.

use super::*;
use crate::endpoint::link_test::Link;

fn released_or_low(events: &[Event], stream: u16) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Stream(StreamEvent::BufferedAmountLow { id }) if *id == stream => {
                Some("low".to_string())
            }
            Event::Stream(StreamEvent::BufferedAmountReleased { id, n_bytes }) if *id == stream => {
                Some(format!("released {n_bytes}"))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_dcep_message_is_not_buffered_and_its_acknowledgement_releases_nothing() -> Result<()> {
    let mut link = Link::new(TransportConfig::default(), TransportConfig::default(), 3);
    link.connect();
    let now = link.now;
    let mut stream = link
        .client
        .conn()
        .open_stream(1, PayloadProtocolIdentifier::Dcep)?;
    stream.write_sctp(
        now,
        &Bytes::from_static(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, b'o', b'p', b'e', b'n']),
        PayloadProtocolIdentifier::Dcep,
    )?;
    assert_eq!(0, stream.buffered_amount()?, "the OPEN is not counted");
    stream.write_sctp(
        now,
        &Bytes::from(vec![7u8; 100]),
        PayloadProtocolIdentifier::Binary,
    )?;
    assert_eq!(
        100,
        stream.buffered_amount()?,
        "the application's message is"
    );

    let deadline = link.now + Duration::from_secs(5);
    assert!(link.run_until(deadline, |l| {
        l.server.received.len() == 2 && l.client.conn().inflight_queue.is_empty()
    }));
    assert_eq!(0, link.client.conn().stream(1)?.buffered_amount()?);
    assert_eq!(
        vec!["released 100".to_string(), "low".to_string()],
        released_or_low(&link.client.events, 1),
        "only the application's 100 octets are released, and the one crossing is theirs"
    );
    Ok(())
}
