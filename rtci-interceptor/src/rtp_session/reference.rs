//! The 0.6 per-session wrapper, kept for the tests: `chain/per_session.rs`'s equivalence tests
//! run the same instances through it (in `compat::Legacy`, a 0.7 instance in `compat::Solo`) and
//! through a per-session stage of the chain, and compare what comes out.

use crate::control::{ChainEvent, Control, ControlMsg, Leg, Outbox};
use crate::legacy::LegacyInterceptor as Interceptor;
use crate::stream_info::StreamInfo;
use crate::{Packet, TaggedPacket};
use sansio::Protocol;
use shared::error::Error;
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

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
