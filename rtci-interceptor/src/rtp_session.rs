//! One interceptor instance per RTP session.
//!
//! A peer connection whose m= sections are not all in one BUNDLE group runs several RTP
//! sessions, each on a transport of its own (RFC 8834 section 4.4, RFC 9429 section 5.2.1).
//! What is kept per session must then be kept per transport: the RTCP session's members,
//! bandwidth and reduced-size use (RFC 3550 section 6, RFC 5506), the transport-wide sequence
//! numbers and the feedback about them, the congestion controller's estimate and the pacer's
//! budget (each path has its own capacity, RFC 8836 section 2).
//!
//! [`PerRtpSession`] holds one instance of an interceptor per session and routes to it:
//!
//! - a stream (bind / unbind) goes to the session its SSRCs were assigned to
//!   ([`RtpSessionAssignment`]), or to the first session while none is known;
//! - a packet carrying [`RtpSession`] goes to that session (the peer connection tags what
//!   it reads with the transport it arrived on), an RTP packet without one to the session of
//!   its SSRC, an RTCP packet to that of the first SSRC it names that has one;
//! - a control message ([`ControlMsg`]) for a session goes to that session's instance; one
//!   for every session (`session: None`) goes to every instance, and leaves the wrapper once,
//!   as the first session's instance hands it on; a session started later is given the ones
//!   of the write leg it missed.
//!
//! What an instance writes or reads out, packets and control messages of its own, is tagged
//! with its session, so the interceptors further along and the peer connection route it to
//! that session's transport. With one session (every section bundled) the wrapper holds one
//! instance and changes nothing.

use crate::control::{ChainEvent, Control, ControlMsg, Leg, Outbox};
use crate::legacy::LegacyInterceptor as Interceptor;
use crate::stream_info::StreamInfo;
use crate::{AttributedPacket, Packet, TaggedPacket};
use sansio::Protocol;
use shared::error::Error;
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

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
/// ([`RtpSessionAssignment::into_control`]); every [`PerRtpSession`] on the way takes note and
/// moves a stream it holds in another session.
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

/// Marks a copy of a control message for every session given to a session other than the
/// first: whatever of it comes out again is dropped, so the message leaves the wrapper once.
#[derive(Debug)]
struct BroadcastCopy;

/// Marks the copy of a control message for every session given to the first session: it
/// leaves the wrapper as it came, untagged.
#[derive(Debug)]
struct Passthrough;

/// The most broadcast control messages kept for a session that starts later.
const MAX_REPLAYED_CONTROLS: usize = 512;

/// The most SSRCs whose session is learned from the reports they send.
const MAX_LEARNED_SSRCS: usize = 4096;

/// The SSRC that sent a sender or receiver report.
fn rtcp_sender_ssrc(packet: &dyn rtcp::Packet) -> Option<u32> {
    let any = packet.as_any();
    any.downcast_ref::<rtcp::receiver_report::ReceiverReport>()
        .map(|rr| rr.ssrc)
        .or_else(|| {
            any.downcast_ref::<rtcp::sender_report::SenderReport>()
                .map(|sr| sr.ssrc)
        })
}

type Factory<T> = Box<dyn FnMut(usize) -> T + Send + Sync>;

/// An interceptor instance per RTP session; see the `rtp_session` module's source documentation.
pub struct PerRtpSession<T: Interceptor> {
    factory: Factory<T>,
    /// Each instance behind a pointer: a B-tree node holds room for eleven values whatever
    /// the count, and an instance is up to a few KB (the congestion controller's about 2.7 KB),
    /// so the one-session map of a bundled connection would otherwise be eleven times that.
    instances: BTreeMap<usize, Box<T>>,
    /// The session of each SSRC, from assignments and tagged reads.
    sessions: BTreeMap<u32, usize>,
    /// The streams bound, by media SSRC and direction (`true`: local), with the session
    /// each is bound in.
    streams: BTreeMap<(bool, u32), (StreamInfo, usize)>,
    /// Control messages of the write leg for every session, for a session that starts later.
    controls: VecDeque<ControlMsg>,
    /// What the instances hand on, packets and control messages in order, per leg.
    read_queue: Outbox,
    write_queue: Outbox,
}

impl<T: Interceptor> PerRtpSession<T> {
    /// A wrapper whose sessions are each given an instance `factory` makes. The first is
    /// made now, for session 0.
    pub fn new(mut factory: impl FnMut() -> T + Send + Sync + 'static) -> Self {
        let first = factory();
        Self::with_first(first, factory)
    }

    /// A wrapper whose session 0 is `first` and whose other sessions each get an instance
    /// `factory` makes.
    pub fn with_first(first: T, mut factory: impl FnMut() -> T + Send + Sync + 'static) -> Self {
        Self::with_first_for_sessions(first, move |_| factory())
    }

    /// A wrapper whose session 0 is `first` and whose other sessions each get the instance
    /// `factory` makes for the session's number (to hand out a per-session handle).
    pub fn with_first_for_sessions(
        first: T,
        factory: impl FnMut(usize) -> T + Send + Sync + 'static,
    ) -> Self {
        Self {
            factory: Box::new(factory),
            instances: BTreeMap::from([(0, Box::new(first))]),
            sessions: BTreeMap::new(),
            streams: BTreeMap::new(),
            controls: VecDeque::new(),
            read_queue: Outbox::new(),
            write_queue: Outbox::new(),
        }
    }

    /// The sessions that have an instance, in order.
    pub fn sessions(&self) -> Vec<usize> {
        self.instances.keys().copied().collect()
    }

    /// The instance of `session`, if it has one.
    pub fn instance(&self, session: usize) -> Option<&T> {
        self.instances.get(&session).map(|instance| &**instance)
    }

    /// The first session's instance (the only one while every section is bundled).
    pub fn first(&self) -> &T {
        self.instances
            .values()
            .next()
            .expect("a wrapper always holds an instance")
    }

    fn home(&self) -> usize {
        *self
            .instances
            .keys()
            .next()
            .expect("a wrapper always holds an instance")
    }

    /// The instance of `session`, made (and given the control messages it missed) when it
    /// has none yet.
    fn ensure(&mut self, session: usize) -> &mut T {
        if !self.instances.contains_key(&session) {
            let mut instance = (self.factory)(session);
            for control in &self.controls {
                let copy = control.clone().with(BroadcastCopy);
                // A copy: what comes of it is dropped, here or when it is polled.
                drop(instance.handle_control(Leg::Write, copy));
            }
            self.instances.insert(session, Box::new(instance));
        }
        self.instances
            .get_mut(&session)
            .expect("the instance was just made")
    }

    fn session_of_info(&self, info: &StreamInfo) -> usize {
        std::iter::once(info.ssrc)
            .chain(info.ssrc_rtx)
            .chain(info.ssrc_fec)
            .find_map(|ssrc| self.sessions.get(&ssrc).copied())
            .unwrap_or_else(|| self.home())
    }

    fn bind(&mut self, local: bool, info: &StreamInfo, session: usize) {
        let instance = self.ensure(session);
        if local {
            instance.bind_local_stream(info);
        } else {
            instance.bind_remote_stream(info);
        }
        self.streams
            .insert((local, info.ssrc), (info.clone(), session));
    }

    fn unbind(&mut self, local: bool, ssrc: u32) -> Option<StreamInfo> {
        let (info, session) = self.streams.remove(&(local, ssrc))?;
        if let Some(instance) = self.instances.get_mut(&session) {
            if local {
                instance.unbind_local_stream(&info);
            } else {
                instance.unbind_remote_stream(&info);
            }
        }
        self.drop_if_empty(session);
        Some(info)
    }

    /// A session left with no stream goes, unless it is the only one: its transport is gone
    /// or its sections moved to another.
    fn drop_if_empty(&mut self, session: usize) {
        if self.instances.len() > 1
            && !self.streams.values().any(|(_, s)| *s == session)
            && let Some(mut instance) = self.instances.remove(&session)
        {
            Self::drain_instance(
                session,
                &mut instance,
                &mut self.read_queue,
                &mut self.write_queue,
            );
        }
    }

    /// Moves every stream with an SSRC in `ssrcs` that is bound in another session to
    /// `session`.
    fn reassign(&mut self, session: usize, ssrcs: &[u32]) {
        for ssrc in ssrcs {
            self.sessions.insert(*ssrc, session);
        }
        let moving: Vec<(bool, u32)> = self
            .streams
            .iter()
            .filter(|(_, (info, bound))| {
                *bound != session
                    && std::iter::once(info.ssrc)
                        .chain(info.ssrc_rtx)
                        .chain(info.ssrc_fec)
                        .any(|ssrc| ssrcs.contains(&ssrc))
            })
            .map(|(key, _)| *key)
            .collect();
        // Bound in the new session first, so the old one is not the last and kept.
        for (local, ssrc) in moving {
            if let Some((info, from)) = self.streams.get(&(local, ssrc)).cloned() {
                let instance = self.ensure(session);
                if local {
                    instance.bind_local_stream(&info);
                } else {
                    instance.bind_remote_stream(&info);
                }
                self.streams.insert((local, ssrc), (info.clone(), session));
                if let Some(old) = self.instances.get_mut(&from) {
                    if local {
                        // The stream goes on in the other session: it moves, it does not
                        // leave (no BYE on the old transport, RFC 3550 6.6).
                        old.move_local_stream_out(&info);
                    } else {
                        old.unbind_remote_stream(&info);
                    }
                }
                self.drop_if_empty(from);
            }
        }
    }

    /// The session a packet without a tag belongs to.
    fn session_of_packet(&self, packet: &Packet) -> usize {
        match packet {
            Packet::Rtp(rtp) => self
                .sessions
                .get(&rtp.header.ssrc)
                .copied()
                .or_else(|| self.stream_session(rtp.header.ssrc))
                .unwrap_or_else(|| self.home()),
            // The session of the first SSRC the compound packet is about, else that of its
            // sender (a receiver report without blocks names no stream, only who sent it), else
            // the first session.
            Packet::Rtcp(packets) => packets
                .iter()
                .flat_map(|packet| packet.destination_ssrc())
                .chain(
                    packets
                        .iter()
                        .filter_map(|packet| rtcp_sender_ssrc(packet.as_ref())),
                )
                .find_map(|ssrc| {
                    self.sessions
                        .get(&ssrc)
                        .copied()
                        .or_else(|| self.stream_session(ssrc))
                })
                .unwrap_or_else(|| self.home()),
            #[allow(unreachable_patterns)]
            _ => self.home(),
        }
    }

    fn stream_session(&self, ssrc: u32) -> Option<usize> {
        self.streams.values().find_map(|(info, session)| {
            std::iter::once(info.ssrc)
                .chain(info.ssrc_rtx)
                .chain(info.ssrc_fec)
                .any(|s| s == ssrc)
                .then_some(*session)
        })
    }

    /// A packet an instance hands on, tagged with its session.
    fn emit(session: usize, mut packet: TaggedPacket, queue: &mut Outbox) {
        if packet.message.meta.session().is_none() {
            packet.message.meta.set_session(Some(session));
        }
        queue.push_back(packet);
    }

    /// A control message an instance hands on: a copy of a message for every session given
    /// to another session than the first is dropped; the first session's copy leaves as it
    /// came, untagged; a message of the instance's own is tagged with its session.
    fn emit_control(session: usize, mut msg: ControlMsg, queue: &mut Outbox) {
        if !msg.extras.is_empty() {
            if msg.extras.contains::<BroadcastCopy>() {
                return;
            }
            if msg.extras.remove::<Passthrough>() {
                queue.push_control(msg);
                return;
            }
        }
        if msg.session.is_none() {
            msg.session = Some(session);
        }
        queue.push_control(msg);
    }

    /// Takes what `instance` has ready on each leg, control messages and packets in turn.
    fn drain_instance(
        session: usize,
        instance: &mut T,
        read_queue: &mut Outbox,
        write_queue: &mut Outbox,
    ) {
        loop {
            if let Some(msg) = instance.poll_control(Leg::Read) {
                Self::emit_control(session, msg, read_queue);
            } else if let Some(packet) = instance.poll_read() {
                Self::emit(session, packet, read_queue);
            } else {
                break;
            }
        }
        loop {
            if let Some(msg) = instance.poll_control(Leg::Write) {
                Self::emit_control(session, msg, write_queue);
            } else if let Some(packet) = instance.poll_write() {
                Self::emit(session, packet, write_queue);
            } else {
                break;
            }
        }
    }

    fn drain(&mut self) {
        for (session, instance) in self.instances.iter_mut() {
            Self::drain_instance(
                *session,
                instance,
                &mut self.read_queue,
                &mut self.write_queue,
            );
        }
    }

    /// Hands `msg` to its session.
    fn dispatch(&mut self, msg: TaggedPacket, write: bool) -> Result<(), Error> {
        let tag = msg.message.meta.session();
        let session = tag.unwrap_or_else(|| self.session_of_packet(&msg.message.packet));
        // A read names the transport it arrived on: its media SSRC belongs to that session
        // from now on.
        if !write
            && tag.is_some()
            && let Packet::Rtp(rtp) = &msg.message.packet
            && self.sessions.get(&rtp.header.ssrc) != Some(&session)
        {
            let ssrc = rtp.header.ssrc;
            self.reassign(session, &[ssrc]);
        }
        // The sender of a report read on a transport is in that transport's session, so a
        // later report from it routes there without a tag.
        if !write
            && tag.is_some()
            && let Packet::Rtcp(packets) = &msg.message.packet
        {
            for ssrc in packets.iter().filter_map(|p| rtcp_sender_ssrc(p.as_ref())) {
                if !self.sessions.contains_key(&ssrc) && self.sessions.len() < MAX_LEARNED_SSRCS {
                    self.sessions.insert(ssrc, session);
                }
            }
        }
        let instance = self.ensure(session);
        if write {
            instance.handle_write(msg)?;
        } else {
            instance.handle_read(msg)?;
        }
        self.drain();
        Ok(())
    }

    /// The queue of `leg`.
    fn queue(&mut self, leg: Leg) -> &mut Outbox {
        match leg {
            Leg::Read => &mut self.read_queue,
            Leg::Write => &mut self.write_queue,
        }
    }
}

impl<T: Interceptor> Protocol<TaggedPacket, TaggedPacket, ()> for PerRtpSession<T> {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.dispatch(msg, false)
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        if self.read_queue.is_empty() {
            self.drain();
        }
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.dispatch(msg, true)
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        if self.write_queue.is_empty() {
            self.drain();
        }
        self.write_queue.pop_front()
    }

    fn handle_timeout(&mut self, now: Self::Time) -> Result<(), Self::Error> {
        for instance in self.instances.values_mut() {
            instance.handle_timeout(now)?;
        }
        self.drain();
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Self::Time> {
        self.instances
            .values_mut()
            .filter_map(|instance| instance.poll_timeout())
            .min()
    }

    fn close(&mut self) -> Result<(), Self::Error> {
        for instance in self.instances.values_mut() {
            instance.close()?;
        }
        self.drain();
        Ok(())
    }
}

impl<T: Interceptor> Interceptor for PerRtpSession<T> {
    /// As the instances are: the wrapper queues what they hand out, and only on a call.
    fn idle_until_called(&self) -> bool {
        self.first().idle_until_called()
    }

    fn bind_local_stream(&mut self, info: &StreamInfo) {
        let session = match self.streams.get(&(true, info.ssrc)) {
            Some((_, bound)) => *bound,
            None => self.session_of_info(info),
        };
        self.bind(true, info, session);
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.unbind(true, info.ssrc);
    }

    /// The stream leaves the session it is bound in without ending: that instance is told it
    /// moved, not that it ended.
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        let Some((info, session)) = self.streams.remove(&(true, info.ssrc)) else {
            return;
        };
        if let Some(instance) = self.instances.get_mut(&session) {
            instance.move_local_stream_out(&info);
        }
        self.drop_if_empty(session);
    }

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        let session = match self.streams.get(&(false, info.ssrc)) {
            Some((_, bound)) => *bound,
            None => self.session_of_info(info),
        };
        self.bind(false, info, session);
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.unbind(false, info.ssrc);
    }

    /// An assignment is taken note of and handed on as it came; a message for a session goes
    /// to that session's instance; a message for every session to every instance, and on
    /// once, as the first session's instance hands it on (a message of the write leg is also
    /// kept for a session that starts later). What the instances hand on is queued in order
    /// behind what they had ready, so the wrapper keeps the message (`None`) and hands it on
    /// from [`poll_control`](Interceptor::poll_control).
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        // What the instances had ready goes first.
        self.drain();
        if let Control::SessionAssignment(assignment) = &msg.body {
            let (session, ssrcs) = (assignment.session, assignment.ssrcs.clone());
            self.reassign(session, &ssrcs);
            // Every wrapper on the way takes note: it goes on as it came.
            self.queue(leg).push_control(msg);
            return None;
        }
        match msg.session {
            Some(session) => {
                let instance = self.ensure(session);
                if let Some(msg) = instance.handle_control(leg, msg) {
                    let queue = self.queue(leg);
                    Self::emit_control(session, msg, queue);
                }
            }
            None => {
                if leg == Leg::Write {
                    if self.controls.len() == MAX_REPLAYED_CONTROLS {
                        self.controls.pop_front();
                    }
                    self.controls.push_back(msg.clone());
                }
                let home = self.home();
                let (read_queue, write_queue) = (&mut self.read_queue, &mut self.write_queue);
                for (session, instance) in self.instances.iter_mut() {
                    let copy = if *session == home {
                        msg.clone().with(Passthrough)
                    } else {
                        msg.clone().with(BroadcastCopy)
                    };
                    if let Some(copy) = instance.handle_control(leg, copy) {
                        let queue = match leg {
                            Leg::Read => &mut *read_queue,
                            Leg::Write => &mut *write_queue,
                        };
                        Self::emit_control(*session, copy, queue);
                    }
                }
            }
        }
        // What the instances made in answer is taken when the wrapper is polled: an instance
        // may hold the message until what is handed to it next (the NACK responder applies a
        // target with the packet right behind it).
        None
    }

    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        if self.queue(leg).is_empty() {
            self.drain();
        }
        self.queue(leg).pop_control()
    }

    /// What the instances hand on for the read leg, as [`poll_control`](Interceptor::poll_control)
    /// does.
    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        self.poll_control(Leg::Read).map(ChainEvent::Control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetBitrateChanged;
    use crate::{RtcpSessionBuilder, RtcpSessionControl};
    use shared::TransportContext;
    use std::collections::BTreeSet;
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

    fn recorders(log: &Log) -> PerRtpSession<Recorder> {
        let log = log.clone();
        let mut number = 0;
        PerRtpSession::new(move || {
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
        assert_eq!(wrapper.sessions(), vec![0, 1]);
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

        assert_eq!(wrapper.streams[&(true, media)].1, 0);
        assert_eq!(wrapper.streams[&(true, fec)].1, 1);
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
        assert_eq!(wrapper.sessions(), vec![0, 4]);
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
        assert_eq!(wrapper.sessions(), vec![0, 3]);
        assert_eq!(wrapper.stream_session(7), Some(3));
        let out = wrapper.poll_read().expect("the packet goes on");
        assert_eq!(RtpSession::of(&out.message), Some(3));
    }

    /// RFC 3550 section 6 and RFC 8834 section 4.4: each RTP session has its own RTCP
    /// session. With the sections of two transports, each compound packet reports on the
    /// streams of one transport only and is tagged with it.
    #[test]
    fn each_rtcp_session_reports_on_the_streams_of_its_own_transport() {
        let mut wrapper = RtcpSessionBuilder::new()
            .with_t_rr_interval(Duration::ZERO)
            .build_per_rtp_session();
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
        let mut wrapper = RtcpSessionBuilder::new()
            .with_t_rr_interval(Duration::ZERO)
            .build_per_rtp_session();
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
            wrapper.sessions(),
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
        let held = wrapper.instances.values().next().unwrap();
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
        assert_eq!(wrapper.write_queue.capacity(), 0, "nothing queued yet");
        for _ in 0..3 {
            wrapper.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now));
            drain_leg(&mut wrapper, Leg::Write);
        }
        assert_eq!(
            wrapper.controls.len(),
            3,
            "each control is kept for a later session"
        );
        assert_eq!(
            wrapper.write_queue.capacity(),
            1,
            "one control at a time: one place"
        );
        // The kept controls replay as they came.
        assert!(wrapper.controls[0].contains::<RtcpSessionControl>());
        assert!(wrapper.controls[0].extras.is_empty());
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
        let mut wrapper = PerRtpSession::new(move || Moves {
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
