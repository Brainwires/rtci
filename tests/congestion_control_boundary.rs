//! What the congestion controller tells the application reaching the end of the chain, where it
//! becomes a statistic.
//!
//! An estimate travels the control lane (a `ControlMsg` on the read leg), not the packets: it
//! passes every interceptor after the controller and leaves the chain as an event
//! (`poll_chain_event`). These tests are about that last hop.

use rtci::interceptor::Registry;
use rtci::interceptor::compat::LegacyInterceptor as Interceptor;
use rtci::interceptor::{
    AttributedPacket, ControlMsg, Gcc, Leg, Packet, TaggedPacket, TargetBitrateChanged,
};
use rtci::peer_connection::configuration::interceptor_registry::{
    CongestionFeedback, configure_congestion_control,
};
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use sansio::Protocol;
use shared::TransportContext;
use std::time::Instant;

/// A chain built the way an application would, then driven directly — the peer connection needs a
/// live DTLS session before its handler forwards anything, which is a lot of machinery for a
/// question about one hop.
fn chain_with_congestion_control() -> impl Interceptor {
    let mut media_engine = MediaEngine::default();
    configure_congestion_control(
        Registry::new(),
        Gcc::default(),
        CongestionFeedback::Twcc,
        &mut media_engine,
    )
    .expect("congestion control")
    .build()
}

/// An estimate the congestion controller announces on the read leg (a control message) passes
/// every interceptor after it and the terminus, and leaves the chain as an event: the only way
/// it can reach the handler that turns it into an event of the application's. No packet comes
/// with it.
#[test]
fn an_estimate_reaches_the_end_of_the_chain_as_an_event() {
    let mut chain = chain_with_congestion_control();

    chain.handle_control(
        Leg::Read,
        ControlMsg::new(
            Instant::now(),
            TargetBitrateChanged {
                bits_per_second: 640_000.0,
            },
        ),
    );

    assert!(chain.poll_read().is_none(), "no packet comes with it");
    let mut events = 0;
    while let Some(event) = chain.poll_chain_event() {
        if let Some(TargetBitrateChanged { bits_per_second }) =
            event.control().get::<TargetBitrateChanged>()
        {
            assert_eq!(640_000.0, *bits_per_second);
            events += 1;
        }
    }

    assert_eq!(
        1, events,
        "the estimate must reach the crate boundary, or #840's third requirement cannot be met"
    );
}

/// A report nobody marked still stops at the terminus, so turning this on has not quietly turned
/// inbound RTCP into something the application receives. The first inbound packet is the one the
/// congestion controller announces its starting target with: the target leaves as an event, the
/// report does not. Every report after it leaves nothing.
#[test]
fn an_unannotated_report_still_stops_at_the_terminus() {
    let mut chain = chain_with_congestion_control();
    let report = || TaggedPacket {
        now: Instant::now(),
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(
            rtcp::receiver_report::ReceiverReport::default(),
        )])),
    };

    chain.handle_read(report()).expect("read");
    assert!(
        chain.poll_read().is_none(),
        "the starting target leaves as an event, not with the report"
    );
    assert!(
        std::iter::from_fn(|| chain.poll_chain_event())
            .any(|event| event.control().contains::<TargetBitrateChanged>()),
        "the starting target"
    );

    chain.handle_read(report()).expect("read");
    assert!(
        chain.poll_read().is_none(),
        "inbound RTCP is for the interceptors unless something asked for it"
    );
}
