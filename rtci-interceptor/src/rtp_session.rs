//! RTP sessions: which one a packet belongs to, and which SSRCs run in each.
//!
//! A peer connection whose m= sections are not all in one BUNDLE group runs several RTP
//! sessions, each on a transport of its own (RFC 8834 section 4.4, RFC 9429 section 5.2.1).
//! What is kept per transport is kept by an interceptor with one instance per session, which
//! the chain routes each packet and control message to: see
//! [`Registry::with_per_session`](crate::Registry::with_per_session). The peer connection tags
//! what it reads with the session of the transport it arrived on ([`RtpSession`]), and names
//! the SSRCs of each session's m= sections ([`RtpSessionAssignment`]).

use crate::AttributedPacket;
use crate::control::ControlMsg;
use std::time::Instant;

#[cfg(test)]
pub(crate) mod reference;

/// Names the RTP session (the transport) a packet belongs to. A packet carries it in its
/// [`PacketMeta`](crate::PacketMeta) ([`PacketMeta::session`](crate::PacketMeta::session),
/// [`PacketMeta::set_session`](crate::PacketMeta::set_session)); read it with
/// [`RtpSession::of`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RtpSession(pub usize);

impl RtpSession {
    /// The session `packet` is tagged with.
    pub fn of(packet: &AttributedPacket) -> Option<usize> {
        packet.meta.session()
    }
}

/// A control message: the SSRCs (local and remote, media and repair) of the m= sections that
/// run in RTP session `session`. Written into the chain's write leg
/// ([`RtpSessionAssignment::into_control`]); every per-session stage on the way
/// ([`Registry::with_per_session`](crate::Registry::with_per_session)) takes note and moves a
/// stream it holds in another session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpSessionAssignment {
    /// The session.
    pub session: usize,
    /// The SSRCs that belong to it.
    pub ssrcs: Vec<u32>,
}

impl RtpSessionAssignment {
    /// The control message that carries this into the chain at `now`.
    pub fn into_control(self, now: Instant) -> ControlMsg {
        ControlMsg::new(now, self)
    }
}

/// A control message: the transport moved to another selected candidate pair (an ICE restart,
/// a switch to another pair, a move to another network), after its first one. The peer
/// connection hands it to the chain's read leg ([`PathChanged::into_control`]), so it passes
/// the congestion controllers first: they sit wire-most. Each starts its estimate over and
/// forgets what it sent before (RFC 8836 section 2, requirement 1: a congestion controller
/// reacts to a change of the path; as libwebrtc's
/// `RtpTransportControllerSend::OnNetworkRouteChanged` restarts the bandwidth estimate and has
/// its feedback adapter report only the packets sent on the new route).
///
/// The congestion controllers also follow the addresses inbound packets arrive between, which
/// shows most changes; this one is told also when the addresses do not change (a TURN relay
/// that keeps them, or an application that hands every datagram over with one placeholder
/// address pair). With several transports it is for the session ([`ControlMsg::session`]) of
/// the transport whose pair changed, and reaches only that session's instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathChanged;

impl PathChanged {
    /// The control message that carries this into the chain's read leg at `now`, for
    /// `session` when the peer connection runs several transports.
    pub fn into_control(self, now: Instant, session: Option<usize>) -> ControlMsg {
        ControlMsg::new(now, self).with_session(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::per_session::{PerSession, SessionInstance};
    use crate::chain::{Chain, Stage};
    use crate::control::{Control, Leg};
    use crate::legacy::LegacyInterceptor as Interceptor;
    use crate::{IntoInterceptor, Packet, StreamInfo, TaggedPacket, TargetBitrateChanged};
    use crate::{RtcpSessionBuilder, RtcpSessionControl};
    use sansio::Protocol;
    use shared::TransportContext;
    use shared::error::Error;
    use std::collections::BTreeSet;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    /// What each instance was given: (instance number, SSRC or `None` for a control).
    type Log = Arc<Mutex<Vec<(usize, Option<u32>)>>>;

    struct Recorder {
        number: usize,
        log: Log,
        queue: VecDeque<TaggedPacket>,
        read: VecDeque<TaggedPacket>,
        /// Control messages of its own, for the read leg.
        made: VecDeque<ControlMsg>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Recorder {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = Error;
        type Time = Instant;
        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.read.push_back(msg);
            Ok(())
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.read.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            let ssrc = match &msg.message.packet {
                Packet::Rtp(rtp) => Some(rtp.header.ssrc),
                _ => None,
            };
            self.log.lock().unwrap().push((self.number, ssrc));
            self.queue.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.queue.pop_front()
        }
    }

    impl Interceptor for Recorder {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
        /// Logs a message of the write leg as `(number, None)`; answers one of the read leg
        /// with an estimate of its own, as a congestion controller answers a path change.
        fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
            match leg {
                Leg::Write => self.log.lock().unwrap().push((self.number, None)),
                Leg::Read => self.made.push_back(ControlMsg::new(
                    msg.now,
                    TargetBitrateChanged {
                        bits_per_second: self.number as f64,
                    },
                )),
            }
            Some(msg)
        }
        fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
            match leg {
                Leg::Read => self.made.pop_front(),
                Leg::Write => None,
            }
        }
    }

    /// A chain of one per-session stage.
    fn per_session(stage: PerSession) -> Chain {
        Chain::from_stages(vec![Stage::PerSession(Box::new(stage))])
    }

    /// A chain of one per-session stage of 0.6 instances `factory` makes.
    fn per_session_legacy<T: Interceptor + 'static>(
        mut factory: impl FnMut(usize) -> T + Send + Sync + 'static,
    ) -> Chain {
        per_session(PerSession::new(move |session| {
            SessionInstance::legacy(Box::new(factory(session)))
        }))
    }

    /// A chain of one per-session stage of the instances `factory` makes, as
    /// `Registry::with_per_session` makes them.
    fn per_session_of<T: IntoInterceptor + 'static>(
        mut factory: impl FnMut(usize) -> T + Send + Sync + 'static,
    ) -> Chain {
        per_session(PerSession::new(move |session| {
            factory(session).into_session_instance()
        }))
    }

    fn recorders(log: &Log) -> Chain {
        let log = log.clone();
        let mut number = 0;
        per_session_legacy(move |_| {
            number += 1;
            Recorder {
                number,
                log: log.clone(),
                queue: VecDeque::new(),
                read: VecDeque::new(),
                made: VecDeque::new(),
            }
        })
    }

    fn rtp(now: Instant, ssrc: u32, sequence_number: u16) -> TaggedPacket {
        TaggedPacket {
            now,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
                header: rtp::header::Header {
                    version: 2,
                    ssrc,
                    sequence_number,
                    payload_type: 111,
                    ..Default::default()
                },
                payload: vec![0u8; 100].into(),
            })),
        }
    }

    /// Everything `wrapper` hands on along `leg`, control messages and packets taken in turn
    /// as a chain takes them.
    fn drain_leg(wrapper: &mut impl Interceptor, leg: Leg) -> (Vec<TaggedPacket>, Vec<ControlMsg>) {
        let (mut packets, mut controls) = (vec![], vec![]);
        loop {
            if let Some(msg) = wrapper.poll_control(leg) {
                controls.push(msg);
                continue;
            }
            let packet = match leg {
                Leg::Read => wrapper.poll_read(),
                Leg::Write => wrapper.poll_write(),
            };
            match packet {
                Some(packet) => packets.push(packet),
                None => return (packets, controls),
            }
        }
    }

    fn stream(ssrc: u32) -> StreamInfo {
        StreamInfo {
            ssrc,
            clock_rate: 48_000,
            mime_type: "audio/opus".to_owned(),
            payload_type: 111,
            ..Default::default()
        }
    }

    #[test]
    fn packets_reach_the_instance_of_their_session_and_leave_tagged_with_it() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        for (session, ssrc) in [(0, 1), (1, 2)] {
            wrapper.handle_control(
                Leg::Write,
                RtpSessionAssignment {
                    session,
                    ssrcs: vec![ssrc],
                }
                .into_control(now),
            );
        }
        wrapper.bind_local_stream(&stream(1));
        wrapper.bind_local_stream(&stream(2));
        for n in 0..3 {
            wrapper.handle_write(rtp(now, 1, n)).unwrap();
            wrapper.handle_write(rtp(now, 2, n)).unwrap();
        }
        assert_eq!(wrapper.per_session(0).sessions(), vec![0, 1]);
        let got = log.lock().unwrap().clone();
        assert!(
            got.iter()
                .filter(|(_, s)| s.is_some())
                .all(|(n, s)| *s == Some(*n as u32)),
            "{got:?}"
        );
        let mut out = vec![];
        for packet in drain_leg(&mut wrapper, Leg::Write).0 {
            if let Packet::Rtp(rtp) = &packet.message.packet {
                out.push((rtp.header.ssrc, RtpSession::of(&packet.message)));
            }
        }
        assert_eq!(out.len(), 6);
        assert!(
            out.iter()
                .all(|(ssrc, session)| *session == Some(*ssrc as usize - 1)),
            "{out:?}"
        );
    }

    /// RFC 5109 section 14.1: a stream's FEC in an RTP session of its own. The media stream
    /// names the FEC stream ([`StreamInfo::fec_session`]) and stays in its own session; the
    /// FEC stream is a stream of the other one.
    #[test]
    fn a_stream_stays_in_its_session_when_its_fec_runs_in_another() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        let (media, fec) = (1, 0x0FEC_0001);
        let mut info = stream(media);
        info.fec_session = Some(crate::FecSessionStream {
            ssrc: fec,
            payload_type: 127,
            one_level_only: false,
        });
        wrapper.bind_local_stream(&info);
        wrapper.bind_local_stream(&stream(fec));
        for (session, ssrc) in [(0, media), (1, fec)] {
            wrapper.handle_control(
                Leg::Write,
                RtpSessionAssignment {
                    session,
                    ssrcs: vec![ssrc],
                }
                .into_control(now),
            );
        }
        wrapper.handle_write(rtp(now, media, 1)).unwrap();
        wrapper.handle_write(rtp(now, fec, 1)).unwrap();
        // A read of the FEC stream on its transport does not move the media stream either.
        let mut read = rtp(now, fec, 2);
        read.message.meta.set_session(Some(1));
        wrapper.handle_read(read).unwrap();
        wrapper.handle_write(rtp(now, media, 2)).unwrap();

        assert_eq!(wrapper.per_session(0).streams[&(true, media)].1, 0);
        assert_eq!(wrapper.per_session(0).streams[&(true, fec)].1, 1);
        let got: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ssrc)| ssrc.is_some())
            .cloned()
            .collect();
        assert_eq!(
            got,
            vec![(1, Some(media)), (2, Some(fec)), (1, Some(media))],
            "the media stream's packets stay with the first session's instance"
        );
    }

    #[test]
    fn a_control_message_reaches_every_session_and_leaves_once() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        wrapper.handle_control(
            Leg::Write,
            RtpSessionAssignment {
                session: 1,
                ssrcs: vec![2],
            }
            .into_control(now),
        );
        wrapper.bind_local_stream(&stream(1));
        wrapper.bind_local_stream(&stream(2));
        drain_leg(&mut wrapper, Leg::Write);
        log.lock().unwrap().clear();
        wrapper.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now));
        let got = log.lock().unwrap().clone();
        assert_eq!(got, vec![(1, None), (2, None)]);
        let (packets, out) = drain_leg(&mut wrapper, Leg::Write);
        assert!(packets.is_empty());
        assert_eq!(out.len(), 1, "the control leaves the wrapper once");
        assert_eq!(out[0].session, None, "as it came, untagged");
        assert!(matches!(
            out[0].body,
            Control::RtcpSession(RtcpSessionControl::Start)
        ));
        assert!(out[0].extras.is_empty(), "the mark is taken off");
    }

    #[test]
    fn a_session_made_later_is_given_the_control_messages_it_missed() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        wrapper.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now));
        drain_leg(&mut wrapper, Leg::Write);
        wrapper.handle_control(
            Leg::Write,
            RtpSessionAssignment {
                session: 4,
                ssrcs: vec![9],
            }
            .into_control(now),
        );
        wrapper.bind_local_stream(&stream(9));
        let got = log.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![(1, None), (2, None)],
            "the new instance got the Start it missed"
        );
        let (_, out) = drain_leg(&mut wrapper, Leg::Write);
        assert!(
            out.iter().all(|msg| !msg.contains::<RtcpSessionControl>()),
            "a replayed control does not leave the wrapper again"
        );
        // The first session lost its last stream to none: it stays while it is not empty.
        assert_eq!(wrapper.per_session(0).sessions(), vec![0, 4]);
    }

    #[test]
    fn a_read_moves_a_remote_stream_to_the_transport_it_arrived_on() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        wrapper.bind_remote_stream(&stream(7));
        wrapper.bind_local_stream(&stream(1));
        let mut packet = rtp(now, 7, 0);
        packet.message.meta.set_session(Some(3));
        wrapper.handle_read(packet).unwrap();
        assert_eq!(wrapper.per_session(0).sessions(), vec![0, 3]);
        assert_eq!(wrapper.per_session(0).stream_session(7), Some(3));
        let out = wrapper.poll_read().expect("the packet goes on");
        assert_eq!(RtpSession::of(&out.message), Some(3));
    }

    /// RFC 3550 section 6 and RFC 8834 section 4.4: each RTP session has its own RTCP
    /// session. With the sections of two transports, each compound packet reports on the
    /// streams of one transport only and is tagged with it.
    #[test]
    fn each_rtcp_session_reports_on_the_streams_of_its_own_transport() {
        let mut wrapper = per_session_of(
            RtcpSessionBuilder::new()
                .with_t_rr_interval(Duration::ZERO)
                .build_per_session(),
        );
        let mut now = Instant::now();
        // Session 0: local 0x10, remote 0x20; session 1: local 0x11, remote 0x21.
        let sessions = [(0usize, [0x10u32, 0x20u32]), (1, [0x11, 0x21])];
        for (session, ssrcs) in sessions {
            wrapper.handle_control(
                Leg::Write,
                RtpSessionAssignment {
                    session,
                    ssrcs: ssrcs.to_vec(),
                }
                .into_control(now),
            );
            wrapper.bind_local_stream(&stream(ssrcs[0]));
            wrapper.bind_remote_stream(&stream(ssrcs[1]));
        }
        wrapper.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now));
        let mut reports = vec![];
        for step in 0..400u16 {
            now += Duration::from_millis(20);
            for (session, ssrcs) in sessions {
                wrapper.handle_write(rtp(now, ssrcs[0], step)).unwrap();
                let mut arrival = rtp(now, ssrcs[1], step);
                arrival.message.meta.set_session(Some(session));
                wrapper.handle_read(arrival).unwrap();
            }
            wrapper.handle_timeout(now).unwrap();
            drain_leg(&mut wrapper, Leg::Read);
            for packet in drain_leg(&mut wrapper, Leg::Write).0 {
                if let Packet::Rtcp(packets) = &packet.message.packet
                    && !packets.is_empty()
                {
                    let named: BTreeSet<u32> =
                        packets.iter().flat_map(|p| p.destination_ssrc()).collect();
                    reports.push((RtpSession::of(&packet.message), named));
                }
            }
        }
        assert!(reports.len() > 10, "{}", reports.len());
        for (tag, named) in &reports {
            let session = tag.expect("tagged with its session");
            let own: BTreeSet<u32> = sessions[session].1.into_iter().collect();
            assert!(named.is_subset(&own), "session {session} named {named:x?}");
        }
        for session in [0, 1] {
            assert!(reports.iter().any(|(tag, _)| *tag == Some(session)));
        }
    }

    /// A receiver report without report blocks names no stream: it is routed by its sender,
    /// to the session the sender's stream is bound in (not to the first session).
    #[test]
    fn a_receiver_report_without_blocks_goes_to_its_senders_session() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        wrapper.handle_control(
            Leg::Write,
            RtpSessionAssignment {
                session: 1,
                ssrcs: vec![0x21],
            }
            .into_control(now),
        );
        wrapper.bind_remote_stream(&stream(0x21));
        wrapper.bind_local_stream(&stream(0x10));
        drain_leg(&mut wrapper, Leg::Write);
        drain_leg(&mut wrapper, Leg::Read);
        let report = TaggedPacket {
            now,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(
                rtcp::receiver_report::ReceiverReport {
                    ssrc: 0x21,
                    ..Default::default()
                },
            )])),
        };
        wrapper.handle_read(report).unwrap();
        let out = wrapper.poll_read().expect("the report goes on");
        assert_eq!(RtpSession::of(&out.message), Some(1));
    }

    /// RFC 3550 section 6.6: BYE is for a source leaving the session. A stream whose section
    /// moves to another transport (a bundling answer) carries on in that session: the session
    /// it leaves, which keeps another section, says no BYE for it, and the session it joins
    /// reports on it.
    #[test]
    fn a_stream_moving_to_another_session_says_no_goodbye() {
        let mut wrapper = per_session_of(
            RtcpSessionBuilder::new()
                .with_t_rr_interval(Duration::ZERO)
                .build_per_session(),
        );
        let mut now = Instant::now();
        let sections = [(0usize, 0x10u32, 0x20u32), (1, 0x11, 0x21), (1, 0x12, 0x22)];
        for (session, local, remote) in sections {
            wrapper.handle_control(
                Leg::Write,
                RtpSessionAssignment {
                    session,
                    ssrcs: vec![local, remote],
                }
                .into_control(now),
            );
            wrapper.bind_local_stream(&stream(local));
            wrapper.bind_remote_stream(&stream(remote));
        }
        wrapper.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now));
        let mut goodbyes = vec![];
        let mut reported_in_zero = false;
        for step in 0..600u16 {
            now += Duration::from_millis(20);
            if step == 200 {
                // The section of 0x11 moves to the first transport; 0x12's stays.
                wrapper.handle_control(
                    Leg::Write,
                    RtpSessionAssignment {
                        session: 0,
                        ssrcs: vec![0x10, 0x20, 0x11, 0x21],
                    }
                    .into_control(now),
                );
            }
            for (_, local, remote) in sections {
                wrapper.handle_write(rtp(now, local, step)).unwrap();
                wrapper.handle_read(rtp(now, remote, step)).unwrap();
            }
            wrapper.handle_timeout(now).unwrap();
            drain_leg(&mut wrapper, Leg::Read);
            for packet in drain_leg(&mut wrapper, Leg::Write).0 {
                if let Packet::Rtcp(packets) = &packet.message.packet {
                    for p in packets {
                        if let Some(bye) = p.as_any().downcast_ref::<rtcp::goodbye::Goodbye>() {
                            goodbyes.extend(bye.sources.iter().copied());
                        }
                        if step > 300
                            && RtpSession::of(&packet.message) == Some(0)
                            && p.as_any()
                                .downcast_ref::<rtcp::sender_report::SenderReport>()
                                .is_some_and(|sr| sr.ssrc == 0x11)
                        {
                            reported_in_zero = true;
                        }
                    }
                }
            }
        }
        assert!(
            !goodbyes.contains(&0x11),
            "no BYE for the stream that moved: {goodbyes:x?}"
        );
        assert!(
            reported_in_zero,
            "the session it moved to sends its sender report"
        );
        assert_eq!(
            wrapper.per_session(0).sessions(),
            vec![0, 1],
            "the second session keeps its section"
        );
    }

    /// A control message read for every session goes to every session. What each session's
    /// instance makes in answer (a congestion controller's estimate) leaves tagged with that
    /// session, the first session's included: it is that transport's, not the transport the
    /// connection happens to be working on. The message itself leaves once, untagged.
    #[test]
    fn what_a_session_makes_in_answer_to_a_broadcast_leaves_tagged_with_it() {
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        wrapper.handle_control(
            Leg::Write,
            RtpSessionAssignment {
                session: 1,
                ssrcs: vec![2],
            }
            .into_control(now),
        );
        wrapper.bind_local_stream(&stream(1));
        wrapper.bind_local_stream(&stream(2));
        drain_leg(&mut wrapper, Leg::Read);
        wrapper.handle_control(Leg::Read, PathChanged.into_control(now, None));
        let mut estimates = vec![];
        let mut changes = vec![];
        for msg in drain_leg(&mut wrapper, Leg::Read).1 {
            if let Some(target) = msg.get::<TargetBitrateChanged>() {
                estimates.push((msg.session, target.bits_per_second));
            }
            if msg.contains::<PathChanged>() {
                changes.push(msg.session);
            }
        }
        estimates.sort_by(|a, b| a.partial_cmp(b).unwrap());
        // Instance 1 serves session 0, instance 2 session 1.
        assert_eq!(estimates, vec![(Some(0), 1.0), (Some(1), 2.0)]);
        assert_eq!(changes, [None], "the broadcast leaves once, as it came");
    }

    /// A B-tree node holds room for eleven values however few there are: the instances are
    /// held behind a pointer, so the one-session map of a bundled connection is a small node
    /// and not eleven instances wide (30 KB for the congestion controller's).
    #[test]
    fn the_instances_are_held_behind_a_pointer() {
        let log = Log::default();
        let wrapper = recorders(&log);
        let held = &wrapper.per_session(0).instances[0];
        assert_eq!(
            std::mem::size_of_val(held),
            std::mem::size_of::<usize>(),
            "an instance in the map is a pointer"
        );
    }

    /// A control message kept for a later session is kept without the room of a whole packet,
    /// and the wrapper's queues, which hand on one message at a time here, keep one place. The
    /// limit is 144 bytes, well under a packet's 248.
    #[test]
    fn a_kept_control_is_small_and_the_queues_keep_one_place() {
        assert!(
            std::mem::size_of::<ControlMsg>() <= 144,
            "a kept control is {} bytes (a packet is {})",
            std::mem::size_of::<ControlMsg>(),
            std::mem::size_of::<TaggedPacket>()
        );
        let log = Log::default();
        let mut wrapper = recorders(&log);
        let now = Instant::now();
        assert_eq!(
            wrapper.per_session(0).write_queue.capacity(),
            0,
            "nothing queued yet"
        );
        for _ in 0..3 {
            wrapper.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now));
            drain_leg(&mut wrapper, Leg::Write);
        }
        assert_eq!(
            wrapper.per_session(0).controls.len(),
            3,
            "each control is kept for a later session"
        );
        assert_eq!(
            wrapper.per_session(0).write_queue.capacity(),
            1,
            "one control at a time: one place"
        );
        // The kept controls replay as they came.
        assert!(wrapper.per_session(0).controls[0].contains::<RtcpSessionControl>());
        assert!(wrapper.per_session(0).controls[0].extras.is_empty());
    }

    /// Counts the moves and unbinds of local streams it is given.
    #[derive(Default)]
    struct Moves {
        moved: Arc<Mutex<(usize, usize)>>,
        queue: VecDeque<TaggedPacket>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Moves {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = Error;
        type Time = Instant;
        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.queue.push_back(msg);
            Ok(())
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.queue.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.queue.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.queue.pop_front()
        }
    }

    impl Interceptor for Moves {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {
            self.moved.lock().unwrap().1 += 1;
        }
        fn move_local_stream_out(&mut self, _: &StreamInfo) {
            self.moved.lock().unwrap().0 += 1;
        }
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    }

    /// A stream moved out of the wrapper reaches its instance as a move, not an unbind.
    #[test]
    fn a_move_out_of_the_wrapper_reaches_the_instance_as_a_move() {
        let counts = Arc::new(Mutex::new((0, 0)));
        let shared = counts.clone();
        let mut wrapper = per_session_legacy(move |_| Moves {
            moved: shared.clone(),
            queue: VecDeque::new(),
        });
        wrapper.bind_local_stream(&stream(5));
        wrapper.move_local_stream_out(&stream(5));
        assert_eq!(*counts.lock().unwrap(), (1, 0));
        // Gone from the wrapper: a later unbind reaches nothing.
        wrapper.unbind_local_stream(&stream(5));
        assert_eq!(*counts.lock().unwrap(), (1, 0));
    }
}
