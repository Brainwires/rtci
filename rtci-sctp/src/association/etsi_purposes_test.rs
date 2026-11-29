//! ETSI TS 102 369 test purposes the clause audit found without a test (the nplab
//! ETSI-SCTP-Conformance-Testsuite, BSD-2, lists them; the purposes are re-expressed here,
//! nothing of its scripts is copied), and a forged HEARTBEAT ACK (dcSCTP, BSD-3, idea).

use super::robustness_test::*;
use super::*;
use crate::chunk::chunk_type::*;
use crate::endpoint::Endpoint;
use crate::{ClientConfig, EndpointConfig};

fn types(datagram: &Bytes) -> Vec<u8> {
    chunks_of(datagram).iter().map(|c| c[0]).collect()
}

fn connecting() -> (Association, Instant) {
    let mut endpoint = Endpoint::new(
        remote(),
        TransportProtocol::UDP,
        Arc::new(EndpointConfig::default()),
        None,
    );
    let now = Instant::now();
    let (_, mut a) = endpoint
        .connect(
            now,
            ClientConfig::new(TransportConfig::default()),
            "10.0.0.2:5000".parse().unwrap(),
        )
        .unwrap();
    assert_eq!(
        1,
        chunks_of_type(&sent_datagrams(&mut a, now), CT_INIT.0).len()
    );
    (a, now)
}

/// The server of a connected link after the client's SHUTDOWN: in SHUTDOWN-ACK-SENT, its
/// SHUTDOWN ACK sent.
fn in_shutdown_ack_sent(seed: u64) -> (crate::endpoint::link_test::Link, Instant) {
    let mut link = connected_link(seed);
    let now = link.now;
    let a = link.server.conn();
    let acknowledged = a.my_next_tsn.wrapping_sub(1);
    let raw = packet_to(
        a,
        &[raw_chunk(CT_SHUTDOWN.0, 0, &acknowledged.to_be_bytes())],
    );
    inject(a, now, raw);
    assert_eq!(AssociationState::ShutdownAckSent, a.state(), "precondition");
    assert_eq!(
        1,
        chunks_of_type(&sent_datagrams(a, now), CT_SHUTDOWN_ACK.0).len(),
        "precondition: the SHUTDOWN ACK"
    );
    (link, now)
}

/// bdc-i-7-3: a SHUTDOWN COMPLETE bundled with DATA, in SHUTDOWN-ACK-SENT. RFC 9260 3.1 and
/// 6.10: "INIT, INIT ACK, and SHUTDOWN COMPLETE chunks MUST NOT be bundled with any other
/// chunk into an SCTP packet". Such a packet is discarded, as one that bundles an INIT is
/// (5.1; FreeBSD ignores it, Linux aborts): the association stays in SHUTDOWN-ACK-SENT, sends
/// the SHUTDOWN ACK again at T2-shutdown, and a lone SHUTDOWN COMPLETE ends it.
#[test]
fn a_shutdown_complete_bundled_with_data_is_discarded() {
    let (mut link, now) = in_shutdown_ack_sent(362);
    let a = link.server.conn();
    let tsn = a.peer_last_tsn.wrapping_add(1);
    let raw = packet_to(
        a,
        &[
            raw_chunk(CT_SHUTDOWN_COMPLETE.0, 0, &[]),
            data_chunk(tsn, 1, 0, b"late"),
        ],
    );
    inject(a, now, raw);
    assert!(
        !a.is_ended(),
        "the bundled SHUTDOWN COMPLETE ended the association"
    );
    assert_eq!(AssociationState::ShutdownAckSent, a.state());
    assert_eq!(
        tsn.wrapping_sub(1),
        a.peer_last_tsn,
        "the DATA was not taken"
    );
    assert!(sent_datagrams(a, now).is_empty());

    let due = a.timers.get(Timer::T2Shutdown).expect("T2-shutdown runs");
    a.handle_timeout(due);
    assert_eq!(
        1,
        chunks_of_type(&sent_datagrams(a, due), CT_SHUTDOWN_ACK.0).len(),
        "the SHUTDOWN ACK again"
    );
    let raw = packet_to(a, &[raw_chunk(CT_SHUTDOWN_COMPLETE.0, 0, &[])]);
    inject(a, due, raw);
    assert!(a.is_ended(), "a lone SHUTDOWN COMPLETE ends it");
}

/// bdc-v-7-8: a SHUTDOWN ACK with DATA bundled after it, in SHUTDOWN-SENT. RFC 9260 9.2:
/// "Upon the reception of the SHUTDOWN ACK chunk, the sender of the SHUTDOWN chunk MUST stop
/// the T2-shutdown timer, send a SHUTDOWN COMPLETE chunk to its peer, and remove all record of
/// the association." The DATA after it is not taken (the purpose's expectation: "the DATA
/// chunk has been ignored"): the answer is one packet, a lone SHUTDOWN COMPLETE, and not a
/// SACK and a new SHUTDOWN as well (12.4: one packet of control chunks per packet received).
#[test]
fn a_shutdown_ack_bundled_with_data_completes_the_shutdown_alone() {
    let mut link = connected_link(363);
    let now = link.now;
    let a = link.client.conn();
    a.shutdown().unwrap();
    assert_eq!(
        1,
        chunks_of_type(&sent_datagrams(a, now), CT_SHUTDOWN.0).len(),
        "precondition: the SHUTDOWN"
    );
    assert_eq!(AssociationState::ShutdownSent, a.state(), "precondition");

    let tsn = a.peer_last_tsn.wrapping_add(1);
    let raw = packet_to(
        a,
        &[
            raw_chunk(CT_SHUTDOWN_ACK.0, 0, &[]),
            data_chunk(tsn, 1, 0, b"late"),
        ],
    );
    inject(a, now, raw);
    assert_eq!(tsn.wrapping_sub(1), a.peer_last_tsn, "the DATA was taken");
    let sent = sent_datagrams(a, now);
    assert_eq!(
        vec![vec![CT_SHUTDOWN_COMPLETE.0]],
        sent.iter().map(types).collect::<Vec<_>>(),
        "a lone SHUTDOWN COMPLETE"
    );
    assert!(a.is_ended());
}

