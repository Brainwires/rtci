//! While a new DTLS association forms, data on the old one is still received (RFC 8842 section
//! 5.5):
//!
//! > NOTE: When a new DTLS association is being established, each endpoint needs to be
//! > prepared to receive data on both the new and old DTLS associations as long as both are
//! > alive.
//!
//! Section 5.1 says how the two are told apart over UDP: "The only way to demultiplex packets
//! associated with a previously established DTLS association and the new DTLS association is
//! on the basis of the 5-tuple", which is why a new association comes with a new 3-tuple. The
//! engine allocates one on both sides (`dtls_association_new_three_tuple.rs`), so a DTLS
//! datagram that arrives on a local address of the replaced association is that association's:
//! it is read with the replaced association's endpoint, kept until the new handshake completes
//! (at most `PREVIOUS_ASSOCIATION_MAX`), and what it carries reaches the SCTP association,
//! which the replacement does not affect (RFC 8841 section 10.5).
//!
//! The case it is for: the answerer switches to the new association when it applies its
//! answer, and the offerer only when the answer reaches it. In between the offerer still sends
//! on the old association, over the old path.

mod dtls_sdp_common;

use anyhow::Result;
use bytes::BytesMut;
use dtls_sdp_common::{Peer, World, attribute_values};
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::transport::RTCDtlsTransportState;
use std::time::Duration;

const A: &str = "10.0.0.1:5000";
const B: &str = "10.0.0.2:5000";

/// A asks for a new association (`renew_dtls_association`); B applies the offer and its answer,
/// and so runs the new association beside the old one; the answer has not reached A, which
/// sends a data channel message on the old association. B delivers it, before its new
/// association's handshake could even begin. Then the answer reaches A and the new
/// association carries the channel.
#[test]
fn data_sent_on_the_old_association_while_the_new_one_forms_is_delivered() -> Result<()> {
    let mut world = World::new(
        Peer::new(A, SettingEngineBuilder::new().build())?,
        Peer::new(B, SettingEngineBuilder::new().build())?,
    );
    let (first_offer, first_answer) = world.connect()?;
    world.ping_pong("the first association")?;

    let now = world.now;
    world.peers[0].pc.renew_dtls_association();
    let offer = world.peers[0].pc.create_offer(None)?;
    world.peers[0]
        .pc
        .set_local_description(now, offer.clone())?;
    world.peers[1]
        .pc
        .set_remote_description(now, RTCSessionDescription::offer(offer.sdp.clone())?)?;
    let answer = world.peers[1].pc.create_answer(None)?;
    world.peers[1]
        .pc
        .set_local_description(now, answer.clone())?;
    // Preconditions: the answer starts a new association (a new `tls-id` on both sides, RFC
    // 8842 section 5.3) whose handshake has not run.
    assert_ne!(
        attribute_values(&offer.sdp, "tls-id"),
        attribute_values(&first_offer, "tls-id"),
        "the offer carries a new tls-id"
    );
    assert_ne!(
        attribute_values(&answer.sdp, "tls-id"),
        attribute_values(&first_answer, "tls-id"),
        "the answer carries a new tls-id"
    );
    assert_eq!(
        world.peers[1].dtls_state(now),
        RTCDtlsTransportState::Connecting,
        "B runs the new association's handshake"
    );

    // A has not had the answer: its message goes on the old association, over the old path.
    let payload = b"sent on the old association".to_vec();
    let before = world.peers[1].received.len();
    let channel = world.peers[0].channel.expect("an open channel");
    world.peers[0]
        .pc
        .data_channel(channel)
        .expect("the channel")
        .send(now, BytesMut::from(&payload[..]))?;
    let delivered = world.run_for(Duration::from_secs(2), |peers| {
        peers[1].received.len() > before
    });
    assert!(
        delivered,
        "B delivers what A sent on the old association while the new one forms"
    );
    assert_eq!(world.peers[1].received.last(), Some(&payload));
    let at = world.now;
    assert_eq!(
        world.peers[1].dtls_state(at),
        RTCDtlsTransportState::Connecting,
        "the new association had not been established: the message came on the old one"
    );

    // The answer reaches A; both gather on new ports and the new association carries the
    // channel.
    world.peers[0]
        .pc
        .set_remote_description(at, RTCSessionDescription::answer(answer.sdp)?)?;
    assert!(
        world.regather()?,
        "the new association runs on new addresses"
    );
    world.run("the new association", |peers| {
        peers.iter().all(|p| p.connected())
    })?;
    world.ping_pong("on the new association")?;
    Ok(())
}
