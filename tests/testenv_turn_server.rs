//! `rtci` peers behind symmetric NATs communicating through `examples/turn-server`
//! (`rtci_turn::server`) over UDP, TCP, and TLS in the real-network test environment
//! (`scripts/test-env/run.sh`); ignored elsewhere.
//!
//! `scripts/test-env/rtci-turn/start.sh` builds and runs `examples/turn-server` inside the
//! `turn` network namespace on dedicated ports (`203.0.113.10:3482` UDP/TCP, `:5351` TLS)
//! using the environment's server certificate and key. Both peers sit behind symmetric NATs
//! (`h-symmetric-a` and `h-symmetric-b`) with relay-only candidates so the relay is the sole
//! path between them.

mod common;
mod testenv;

use bytes::BytesMut;
use rtci::data_channel::RTCDataChannelId;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use std::time::{Duration, Instant};
use testenv::{Env, EnvPeer, Gather, TurnTransport, negotiate, pump};

fn dc_open(p: &EnvPeer) -> Option<RTCDataChannelId> {
    p.events.iter().find_map(|e| match e {
        RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) => Some(*id),
        _ => None,
    })
}

fn received_messages(p: &EnvPeer) -> Vec<Vec<u8>> {
    p.reads
        .iter()
        .filter_map(|m| match &m.message {
            RTCMessage::DataChannelMessage(_, msg) => Some(msg.data.to_vec()),
            _ => None,
        })
        .collect()
}

fn relay_through_rtci_turn(transport: TurnTransport) {
    common::install_crypto_provider();
    let env = Env::get().with_rtci_turn();
    let new_pc = || {
        RTCPeerConnectionBuilder::new()
            .build(Instant::now())
            .unwrap()
    };
    let gather = Gather::relay_only(transport);
    let mut a = EnvPeer::new("a", "h-symmetric-a", gather, &env, new_pc()).expect("peer a");
    let mut b = EnvPeer::new("b", "h-symmetric-b", gather, &env, new_pc()).expect("peer b");

    let mut messages = vec![
        format!("rtci-turn-{transport:?}-hello").into_bytes(),
        vec![0xA5u8; 24_000],
    ];
    messages.extend((0..25u8).map(|i| vec![i; 256]));

    a.pc.create_data_channel("rtci-turn", None).unwrap();
    negotiate(&mut a, &mut b).unwrap();

    let mut sent = false;
    let total = messages.len();
    pump(&mut [&mut a, &mut b], Duration::from_secs(30), |p| {
        if !sent && let Some(id) = dc_open(p[0]) {
            let mut dc = p[0].pc.data_channel(id).unwrap();
            for m in &messages {
                dc.send(Instant::now(), BytesMut::from(&m[..])).unwrap();
            }
            sent = true;
        }
        received_messages(p[1]).len() >= total
    })
    .unwrap();

    let got = received_messages(&b);
    eprintln!(
        "rtci-turn ({transport:?}): received {} of {}; a relayed {} / direct {} / errors {:?}, \
         b relayed {} / direct {} / errors {:?}",
        got.len(),
        total,
        a.sent_relayed,
        a.sent_direct,
        a.errors,
        b.sent_relayed,
        b.sent_direct,
        b.errors,
    );
    assert!(
        sent,
        "data channel never opened over rtci-turn {transport:?}"
    );
    assert_eq!(got, messages, "every message must arrive in order");
    assert_eq!(
        a.sent_direct + b.sent_direct,
        0,
        "relay-only peers must not send directly"
    );
    assert!(
        a.sent_relayed > 0 && b.sent_relayed > 0,
        "both peers must relay through rtci-turn"
    );
}

#[test]
#[ignore = "needs scripts/test-env (RTC_TESTENV=1)"]
fn rtci_turn_server_relays_udp_behind_symmetric_nats() {
    relay_through_rtci_turn(TurnTransport::Udp);
}

#[test]
#[ignore = "needs scripts/test-env (RTC_TESTENV=1)"]
fn rtci_turn_server_relays_tcp_behind_symmetric_nats() {
    relay_through_rtci_turn(TurnTransport::Tcp);
}

#[test]
#[ignore = "needs scripts/test-env (RTC_TESTENV=1)"]
fn rtci_turn_server_relays_tls_behind_symmetric_nats() {
    relay_through_rtci_turn(TurnTransport::Tls);
}
