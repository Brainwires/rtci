//! Control messages travel their own lane (`ControlMsg`), not empty RTCP packets.
//!
//! Up to 0.6 a control message (a bandwidth estimate, a probe request, a setting for the RTCP
//! session) rode on `Packet::Rtcp(vec![])`, a "carrier" that every interceptor and the peer
//! connection had to recognise; an empty compound packet was therefore reserved, and these
//! tests held every RTCP generator to never emitting one. Since 0.7 a control message is handed
//! to the chain with `handle_control`, passes every interceptor of its leg in the leg's order
//! (wire to application on the read leg, application to wire on the write leg), may be kept by
//! the one it is for, and leaves at the end of its leg: the read leg's as an event for the
//! application (`poll_chain_event`), the write leg's from `poll_control`. These tests check that
//! delivery through a chain the registry builds, with the interceptors' own messages.
//!
//! An empty compound RTCP packet is no longer reserved, but it is still nothing: RFC 3550
//! section 6.1 has a compound packet start with a report, and an empty one would reach the wire
//! as zero bytes. The generator tests below keep holding every interceptor that generates RTCP
//! to never making one: they drive each through its production path, including a timer firing
//! with nothing to report.

// The test drives interceptors of its own written against the 0.6 interface (`compat`).
#![allow(deprecated)]

use rtci_interceptor::compat::Legacy;
use rtci_interceptor::compat::LegacyInterceptor as Interceptor;
use rtci_interceptor::{
    AttributedPacket, CongestionControlBuilder, ConstantBitrate, ControlMsg,
    IntervalPliInterceptor, Leg, NackGeneratorBuilder, PacerBuilder, PacerPause, Packet,
    RTCPFeedback, RTPHeaderExtension, ReceiverReportBuilder, Registry, Rfc8888Builder,
    RtcpSessionBuilder, RtcpSessionControl, SenderReportBuilder, Slot, StreamInfo, TaggedPacket,
    TargetBitrateChanged, TwccReceiverBuilder,
};
use sansio::Protocol;
use shared::TransportContext;
use shared::error::Error;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod rtcp_to_application;
use rtcp_to_application::DeliverRtcp;

const TRANSPORT_CC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

const SSRC: u32 = 0x1234_5678;
const TICK: Duration = Duration::from_millis(50);

/// Every interceptor in the crate that generates RTCP, in one chain.
///
/// A `DeliverRtcp` at the application end so inbound RTCP is not dropped at the terminus — this
/// test wants to see everything that reaches either end, not only what an application would
/// normally be shown.
fn generators() -> impl Interceptor {
    Registry::new()
        .with(Slot::from(14_000), Legacy::new(DeliverRtcp::new()))
        .with(
            Slot::NackGenerator,
            NackGeneratorBuilder::new().with_interval(TICK).build(),
        )
        .with(
            Slot::TwccReceiver,
            TwccReceiverBuilder::new()
                .with_interval(TICK)
                .with_adaptive_interval(false)
                .build(),
        )
        .with(
            Slot::Rfc8888,
            Rfc8888Builder::new()
                .with_interval(TICK)
                .with_adaptive_interval(false)
                .build(),
        )
        .with(
            Slot::ReceiverReport,
            ReceiverReportBuilder::new().with_interval(TICK).build(),
        )
        .with(
            Slot::SenderReport,
            SenderReportBuilder::new().with_interval(TICK).build(),
        )
        .with(Slot::IntervalPli, IntervalPliInterceptor::new(TICK))
        .build()
}

/// A stream that negotiates everything the generators above key off.
fn stream() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        clock_rate: 90_000,
        mime_type: "video/VP8".to_owned(),
        payload_type: 96,
        rtcp_feedback: vec![
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
            RTCPFeedback {
                typ: "transport-cc".to_owned(),
                parameter: String::new(),
            },
        ],
        rtp_header_extensions: vec![RTPHeaderExtension {
            uri: TRANSPORT_CC_URI.to_owned(),
            id: 5,
        }],
        ..Default::default()
    }
}

fn rtp(now: Instant, sequence_number: u16) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: 96,
                sequence_number,
                timestamp: u32::from(sequence_number) * 3_000,
                ssrc: SSRC,
                ..Default::default()
            },
            payload: vec![0xAA; 100].into(),
        })),
    }
}

/// Drain both ends, panicking on any empty RTCP packet. Returns how many packets were seen.
/// (What leaves as control messages is taken too: the chain keeps it until asked.)
fn drain(chain: &mut impl Interceptor, whence: &str) -> usize {
    let mut seen = 0;
    let check = |packet: &TaggedPacket| {
        if let Packet::Rtcp(rtcp_packets) = &packet.message.packet {
            assert!(
                !rtcp_packets.is_empty(),
                "{whence}: an interceptor emitted Packet::Rtcp(vec![]), a compound packet with \
                 nothing in it (RFC 3550 6.1: it starts with a report)"
            );
        }
    };
    while let Some(packet) = chain.poll_write() {
        check(&packet);
        seen += 1;
    }
    while let Some(packet) = chain.poll_read() {
        check(&packet);
        seen += 1;
    }
    while chain.poll_chain_event().is_some() {}
    while chain.poll_control(Leg::Write).is_some() {}
    seen
}

/// The case that would produce an empty compound packet: every generator's timer fires with
/// nothing recorded to report on.
#[test]
fn generators_ticking_with_nothing_to_report_emit_no_empty_rtcp() {
    let epoch = Instant::now();
    let mut chain = generators();

    // No streams bound, no packets seen — but the timers still fire.
    for tick in 1..=10 {
        chain.handle_timeout(epoch + TICK * tick).expect("timeout");
        drain(&mut chain, "no streams bound");
    }
}

/// The same, with a stream bound but no traffic on it — a connection that negotiated media and
/// then went silent, which is when a report over an empty set is most tempting to construct.
#[test]
fn generators_ticking_on_a_silent_stream_emit_no_empty_rtcp() {
    let epoch = Instant::now();
    let mut chain = generators();
    chain.bind_remote_stream(&stream());
    chain.bind_local_stream(&stream());

    for tick in 1..=10 {
        chain.handle_timeout(epoch + TICK * tick).expect("timeout");
        drain(&mut chain, "stream bound, no traffic");
    }
}

/// And with traffic, so the generators actually produce their reports — the path that proves the
/// two tests above are not passing merely because nothing was emitted at all.
#[test]
fn generators_under_traffic_emit_no_empty_rtcp() {
    let epoch = Instant::now();
    let mut chain = generators();
    chain.bind_remote_stream(&stream());
    chain.bind_local_stream(&stream());

    let mut emitted = 0;
    for tick in 1..=20u32 {
        let now = epoch + TICK * tick;
        // A gap at 5 so the NACK generator has something to ask for.
        let sequence_number = tick as u16;
        if sequence_number != 5 {
            chain.handle_read(rtp(now, sequence_number)).expect("read");
            chain
                .handle_write(rtp(now, sequence_number))
                .expect("write");
        }
        chain.handle_timeout(now).expect("timeout");
        emitted += drain(&mut chain, "under traffic");
    }

    assert!(
        emitted > 0,
        "the generators emitted nothing at all, so this test proves nothing about what they emit"
    );
}

// `IntervalPliInterceptor::queue_plis` guards against an empty target list, and that guard is now
// unreachable from a test: the periodic path only fires with at least one bound stream, `arm`
// refuses to start without one, and unbinding the last stream clears the timer. The route that did
// reach it — a keyframe request naming only unbound SSRCs — went with the request mechanism. The
// guard stays because the hazard it names is real for any future caller; the tests above still
// cover the invariant for every generator that emits on its own.

/// What each [`Stage`] was handed: (its name, the mark of the control message), in order.
type Log = Arc<Mutex<Vec<(&'static str, u8)>>>;

/// A control message of the test's own ([`ControlMsg::custom`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Mark(u8);

/// Passes everything on; logs each control message it is handed, and keeps those marked
/// `keep`.
struct Stage {
    name: &'static str,
    log: Log,
    keep: Option<u8>,
    reads: VecDeque<TaggedPacket>,
    writes: VecDeque<TaggedPacket>,
}

impl Stage {
    fn new(name: &'static str, log: &Log) -> Self {
        Self {
            name,
            log: log.clone(),
            keep: None,
            reads: VecDeque::new(),
            writes: VecDeque::new(),
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Stage {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;
    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.reads.push_back(msg);
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.reads.pop_front()
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.writes.push_back(msg);
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.writes.pop_front()
    }
}

impl Interceptor for Stage {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    fn handle_control(&mut self, _leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        let mark = msg.get::<Mark>().map_or(0, |mark| mark.0);
        self.log.lock().unwrap().push((self.name, mark));
        (self.keep != Some(mark)).then_some(msg)
    }
}

/// A control message passes every interceptor of its leg, in the leg's order, and leaves at
/// its end: the read leg's as an event for the application, the write leg's from
/// `poll_control`. One that an interceptor keeps goes no further. No packet is made for any of
/// it on either leg.
#[test]
fn a_control_message_passes_every_interceptor_of_its_leg_and_leaves_its_end() {
    let epoch = Instant::now();
    let log = Log::default();
    let mut middle = Stage::new("middle", &log);
    middle.keep = Some(3);
    let mut chain = Registry::new()
        .with(Slot::from(1_000), Legacy::new(Stage::new("wire", &log)))
        .with(Slot::from(5_000), Legacy::new(middle))
        .with(
            Slot::from(9_000),
            Legacy::new(Stage::new("application", &log)),
        )
        .build();

    chain.handle_control(Leg::Read, ControlMsg::custom(epoch, Mark(1)));
    chain.handle_control(Leg::Write, ControlMsg::custom(epoch, Mark(2)));
    chain.handle_control(Leg::Read, ControlMsg::custom(epoch, Mark(3)));
    assert_eq!(
        vec![
            ("wire", 1),
            ("middle", 1),
            ("application", 1),
            ("application", 2),
            ("middle", 2),
            ("wire", 2),
            ("wire", 3),
            ("middle", 3),
        ],
        *log.lock().unwrap()
    );

    let events: Vec<u8> = std::iter::from_fn(|| chain.poll_chain_event())
        .filter_map(|event| event.control().get::<Mark>().map(|mark| mark.0))
        .collect();
    assert_eq!(
        vec![1],
        events,
        "the read leg's, past the terminus; the kept one not"
    );
    let written: Vec<u8> = std::iter::from_fn(|| chain.poll_control(Leg::Write))
        .filter_map(|msg| msg.get::<Mark>().map(|mark| mark.0))
        .collect();
    assert_eq!(vec![2], written);
    assert!(chain.poll_read().is_none() && chain.poll_write().is_none());
}

/// A setting for the RTCP session is taken by the session, the wire-most interceptor: nothing
/// of it leaves the chain, and the session acts on it (it starts, and reports).
#[test]
fn a_setting_for_the_rtcp_session_is_taken_there() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(Slot::RtcpSession, RtcpSessionBuilder::new().build())
        .build();
    chain.bind_local_stream(&stream());
    chain.handle_control(
        Leg::Write,
        RtcpSessionControl::Cname("control-delivery".to_owned()).into_control(epoch),
    );
    chain.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(epoch));
    assert!(
        chain.poll_control(Leg::Write).is_none(),
        "taken by the session"
    );
    let mut reports = 0;
    for tick in 1..=40u32 {
        let now = epoch + TICK * tick;
        chain.handle_write(rtp(now, tick as u16)).expect("write");
        chain.handle_timeout(now).expect("timeout");
        while let Some(packet) = chain.poll_write() {
            reports += usize::from(matches!(packet.message.packet, Packet::Rtcp(_)));
        }
    }
    assert!(reports > 0, "the session started and reported");
}

/// What the interceptors make for the application leaves as events: the congestion
/// controller's first target (announced at once, with no packet to follow), through the pacer,
/// which paces at it and passes it on; a target the pacer makes zero while it pauses the source
/// carries the controller's beside it ([`PacerPause`]).
#[test]
fn what_the_interceptors_tell_the_application_leaves_as_events() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(
            Slot::CongestionControl,
            CongestionControlBuilder::new(ConstantBitrate::new(500_000.0)).build(),
        )
        .with(
            Slot::Pacer,
            PacerBuilder::new().with_target_bitrate(1_000_000.0).build(),
        )
        .build();
    chain.bind_local_stream(&stream());
    chain.handle_timeout(epoch).expect("timeout");
    while chain.poll_read().is_some() {}
    let targets: Vec<(f64, Option<f64>)> = std::iter::from_fn(|| chain.poll_chain_event())
        .filter_map(|event| {
            let msg = event.into_control();
            msg.get::<TargetBitrateChanged>().map(|target| {
                (
                    target.bits_per_second,
                    msg.get::<PacerPause>()
                        .map(|pause| pause.target_bits_per_second),
                )
            })
        })
        .collect();
    assert_eq!(vec![(500_000.0, None)], targets);
}
