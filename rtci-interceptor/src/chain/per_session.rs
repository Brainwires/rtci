//! Per-session stages: one interceptor instance per RTP session, routed by the chain.
//!
//! A peer connection whose m= sections are not all in one BUNDLE group runs several RTP
//! sessions, each on a transport of its own (RFC 8834 section 4.4, RFC 9429 section 5.2.1).
//! What is kept per session must then be kept per transport: the RTCP session's members,
//! bandwidth and reduced-size use (RFC 3550 section 6, RFC 5506), the transport-wide sequence
//! numbers and the feedback about them, the congestion controller's estimate and the pacer's
//! budget (each path has its own capacity, RFC 8836 section 2).
//!
//! A per-session stage ([`Registry::with_per_session`](crate::Registry::with_per_session))
//! holds one instance of an interceptor per session, indexed by the session's number, and
//! routes to it:
//!
//! - a stream (bind / unbind) goes to the session its SSRCs were assigned to
//!   ([`RtpSessionAssignment`](crate::RtpSessionAssignment)), or to the first session while
//!   none is known;
//! - a packet whose metadata names a session ([`PacketMeta::session`](crate::PacketMeta::session))
//!   goes to that session (the peer connection tags what it reads with the transport it
//!   arrived on), an RTP packet without one to the session of its SSRC, an RTCP packet to that
//!   of the first SSRC it names that has one;
//! - a control message ([`ControlMsg`]) for a session goes to that session's instance; one for
//!   every session (`session: None`) goes to every instance once, and leaves the stage once,
//!   as the first session's instance hands it on; a session started later is given the ones of
//!   the write leg it missed (a replay log).
//!
//! What an instance writes or reads out, packets and control messages of its own, is tagged
//! with its session, so the interceptors further along and the peer connection route it to
//! that session's transport. With one session (every section bundled) the stage holds one
//! instance and changes nothing.
//!
//! # Order
//!
//! The stage hands on what its instances make in the order the 0.6 per-session wrapper
//! (`PerRtpSession`, with a 0.7 instance in `compat::Solo` and the wrapper in
//! `compat::Legacy`) handed it on, which the chain's behaviour was tuned against:
//!
//! - after each call into an instance, every instance's output is taken, session by session
//!   in the order of their numbers: on each leg the control messages first, then the packets
//!   (an instance on the 0.6 interface: in the order it hands them out);
//! - of what was taken on the leg of a packet visiting the stage, the first packet of the same
//!   kind goes on in the visited packet's place, what was taken before it goes on ahead of it,
//!   the rest behind it, and then what was taken on the other leg, behind;
//! - a control message passing the stage is handed to its instance (or every instance), and
//!   what comes of it is taken with the next packet visiting the stage or once the chain's
//!   work is done;
//! - a 0.7 instance's own output, within one call, is in the order its walk in a chain of one
//!   would leave it: what it emitted ahead, the visited item if it let it go on, what it
//!   emitted behind.
//!
//! An instance on the 0.6 interface (a built-in interceptor not moved to
//! [`Interceptor`] yet) is driven through that interface, as the wrapper drove it.

use crate::control::{Control, ControlMsg, Leg, SessionId};
use crate::legacy::LegacyInterceptor;
use crate::stage::{
    Boxed, Context, ControlBox, ControlPass, Emissions, Interceptor, Interest, Item, PacketBox,
    Pass, RtcpCompound, RtpPacket, Slot, keep_control_in,
};
use crate::stream_info::StreamInfo;
use shared::error::Error;
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

#[cfg(test)]
mod equivalence_tests;

/// Marks a copy of a control message for every session given to a session other than the
/// first: whatever of it comes out again is dropped, so the message leaves the stage once.
#[derive(Debug)]
struct BroadcastCopy;

/// Marks the copy of a control message for every session given to the first session: it
/// leaves the stage as it came, untagged.
#[derive(Debug)]
struct Passthrough;

/// The most broadcast control messages kept for a session that starts later.
pub(crate) const MAX_REPLAYED_CONTROLS: usize = 512;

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

fn other(leg: Leg) -> Leg {
    match leg {
        Leg::Read => Leg::Write,
        Leg::Write => Leg::Read,
    }
}

/// The interest in packets of `kind` (a [`Boxed::KIND`]) on `leg`.
fn wants(leg: Leg, kind: usize) -> Interest {
    match (leg, kind) {
        (Leg::Read, 0) => Interest::READ_RTP,
        (Leg::Write, 0) => Interest::WRITE_RTP,
        (Leg::Read, _) => Interest::READ_RTCP,
        (Leg::Write, _) => Interest::WRITE_RTCP,
    }
}

/// What the stage and its 0.7 instances hold of what an instance hands on: a packet in its box,
/// or a control message (the chain's work queue holds it in a box of its own, taken only when
/// it is handed to the chain).
pub(crate) enum Out {
    Rtp(PacketBox<RtpPacket>),
    Rtcp(PacketBox<RtcpCompound>),
    Control(ControlMsg),
}

impl Out {
    /// An item of the chain's work queue as one of these, its control message's box kept.
    fn of(item: Item, out: &mut Emissions) -> Self {
        Self::kept(item, &mut out.control_pool)
    }

    /// As [`of`](Self::of), with the chain's boxes for control messages.
    fn kept(item: Item, pool: &mut Vec<ControlBox>) -> Self {
        match item {
            Item::Rtp(packet) => Self::Rtp(packet),
            Item::Rtcp(packet) => Self::Rtcp(packet),
            Item::Control(mut slot) => {
                let msg = slot.take();
                keep_control_in(pool, slot);
                match msg {
                    Some(msg) => Self::Control(msg),
                    None => unreachable!("a control message on the work queue is held"),
                }
            }
        }
    }

    /// A packet as one of these (no control message to unbox).
    fn packet<T: Boxed>(packet: PacketBox<T>) -> Self {
        match T::item(packet) {
            Item::Rtp(packet) => Self::Rtp(packet),
            Item::Rtcp(packet) => Self::Rtcp(packet),
            Item::Control(_) => unreachable!("a packet is not a control message"),
        }
    }

    /// Hands this on along `leg` from the stage `cx` calls, ahead of the visited item or not.
    fn emit(self, leg: Leg, ahead: bool, cx: &mut Context<'_>) {
        match (self, ahead) {
            (Self::Rtp(packet), false) => cx.emit(leg, Item::Rtp(packet)),
            (Self::Rtp(packet), true) => cx.emit_ahead(leg, Item::Rtp(packet)),
            (Self::Rtcp(packet), false) => cx.emit(leg, Item::Rtcp(packet)),
            (Self::Rtcp(packet), true) => cx.emit_ahead(leg, Item::Rtcp(packet)),
            (Self::Control(msg), false) => cx.emit_control(leg, msg),
            (Self::Control(msg), true) => cx.emit_control_ahead(leg, msg),
        }
    }
}

/// An instance of a per-session stage, as a factory makes it: a 0.7 [`Interceptor`], or one of
/// the crate's built-in interceptors still on the 0.6 interface. Made through
/// [`IntoInterceptor`](crate::IntoInterceptor); an application does not name it.
pub struct SessionInstance(pub(crate) Instance);

impl SessionInstance {
    /// A 0.7 interceptor.
    pub(crate) fn native(interceptor: Box<dyn Interceptor>) -> Self {
        Self(Instance::Native(Native::new(interceptor)))
    }

    /// An interceptor on the 0.6 interface, driven through it.
    pub(crate) fn legacy(interceptor: Box<dyn LegacyInterceptor>) -> Self {
        Self(Instance::Legacy(interceptor))
    }
}

/// What a call into an instance needs from the chain: its boxes and lists, and the stage's
/// place.
pub(crate) struct Call<'a> {
    out: &'a mut Emissions,
    stage: usize,
}

/// Where `out`'s lists stood before a call into an instance: what the instance made is what
/// was added after.
#[derive(Clone, Copy)]
struct Mark {
    ahead: usize,
    emitted: usize,
    events: usize,
    deferred: usize,
}

impl Mark {
    fn of(out: &Emissions) -> Self {
        Self {
            ahead: out.ahead.len(),
            emitted: out.emitted.len(),
            events: out.events.len(),
            deferred: out.deferred.len(),
        }
    }
}

/// A 0.7 instance, with what it made waiting to be taken, per leg, as a chain of one around it
/// would hold it: control messages and packets apart, each in the order its walk finished them.
pub(crate) struct Native {
    inner: Box<dyn Interceptor>,
    /// Asked once, as a chain asks.
    interest: Interest,
    /// The time of the last call that had one: the time of a call that has none.
    last_now: Option<Instant>,
    /// A stream was bound or unbound since it was last asked for external input.
    flush_pending: bool,
    read_controls: VecDeque<ControlMsg>,
    read_packets: VecDeque<Out>,
    write_controls: VecDeque<ControlMsg>,
    write_packets: VecDeque<Out>,
}

impl Native {
    fn new(inner: Box<dyn Interceptor>) -> Self {
        let interest = inner.interest();
        Self {
            inner,
            interest,
            last_now: None,
            flush_pending: false,
            read_controls: VecDeque::new(),
            read_packets: VecDeque::new(),
            write_controls: VecDeque::new(),
            write_packets: VecDeque::new(),
        }
    }

    /// `item` came out of the instance's end of `leg`.
    fn finish(&mut self, leg: Leg, item: Out) {
        match (leg, item) {
            (Leg::Read, Out::Control(msg)) => self.read_controls.push_back(msg),
            (Leg::Write, Out::Control(msg)) => self.write_controls.push_back(msg),
            (Leg::Read, packet) => self.read_packets.push_back(packet),
            (Leg::Write, packet) => self.write_packets.push_back(packet),
        }
    }

    /// Takes what the call since `mark` made: the events it handed the application (read-leg
    /// control messages here), what it emitted ahead, the visited item if it went on (`rest`),
    /// what it emitted behind. Whether it asked to be called back.
    fn collect(&mut self, out: &mut Emissions, mark: Mark, rest: Option<(Leg, Out)>) -> bool {
        for event in out.events.drain(mark.events..) {
            self.read_controls.push_back(event.into_control());
        }
        let Emissions {
            ahead,
            emitted,
            control_pool,
            ..
        } = &mut *out;
        for work in ahead.drain(mark.ahead..) {
            self.finish(work.leg, Out::kept(work.item, control_pool));
        }
        if let Some((leg, item)) = rest {
            self.finish(leg, item);
        }
        for work in emitted.drain(mark.emitted..) {
            self.finish(work.leg, Out::kept(work.item, control_pool));
        }
        let deferred = out.deferred.len() > mark.deferred;
        out.deferred.truncate(mark.deferred);
        deferred
    }

    /// After a call: what it made, and, while the instance asks to be called back once the
    /// work is done (`Context::defer`), its external input and what that made.
    fn after_call(
        &mut self,
        call: &mut Call<'_>,
        session: SessionId,
        mark: Mark,
        rest: Option<(Leg, Out)>,
    ) {
        let mut deferred = self.collect(call.out, mark, rest);
        while deferred {
            let Some(now) = self.last_now else {
                return;
            };
            let mark = Mark::of(call.out);
            self.inner
                .external_input(&mut Context::new(now, call.stage, Some(session), call.out));
            deferred = self.collect(call.out, mark, None);
        }
    }

    fn visit<T: Boxed>(
        &mut self,
        leg: Leg,
        packet: PacketBox<T>,
        session: SessionId,
        call: &mut Call<'_>,
    ) {
        let now = packet.now();
        self.last_now = Some(now);
        if !self.interest.contains(wants(leg, T::KIND)) {
            self.finish(leg, Out::packet(packet));
            return;
        }
        let mut slot = Slot::full(packet);
        let mark = Mark::of(call.out);
        T::visit(
            &mut self.inner,
            leg,
            Pass::new(&mut slot),
            &mut Context::new(now, call.stage, Some(session), call.out),
        );
        if let Some(spent) = slot.spent.take() {
            let now = spent.now();
            T::pool(call.out).recycle(spent, T::blank(now));
        }
        let rest = slot.packet.take().map(|packet| (leg, Out::packet(packet)));
        self.after_call(call, session, mark, rest);
    }

    fn control(&mut self, leg: Leg, msg: ControlMsg, session: SessionId, call: &mut Call<'_>) {
        let now = msg.now;
        self.last_now = Some(now);
        let want = match leg {
            Leg::Read => Interest::READ_CONTROL,
            Leg::Write => Interest::WRITE_CONTROL,
        };
        if !self.interest.contains(want) {
            self.finish(leg, Out::Control(msg));
            return;
        }
        let mut slot = Some(msg);
        let mark = Mark::of(call.out);
        self.inner.control(
            leg,
            ControlPass::new(&mut slot),
            &mut Context::new(now, call.stage, Some(session), call.out),
        );
        let rest = slot.map(|msg| (leg, Out::Control(msg)));
        self.after_call(call, session, mark, rest);
    }

    fn handle_timeout(&mut self, now: Instant, session: SessionId, call: &mut Call<'_>) {
        self.last_now = Some(now);
        let mark = Mark::of(call.out);
        self.inner.handle_timeout(
            now,
            &mut Context::new(now, call.stage, Some(session), call.out),
        );
        self.after_call(call, session, mark, None);
        // It was called and handed on what it had.
        self.flush_pending = false;
    }

    /// Closed only once it was handed something, as a chain of one closes nothing before.
    fn close(&mut self, session: SessionId, call: &mut Call<'_>) {
        if let Some(now) = self.last_now {
            let mark = Mark::of(call.out);
            self.inner
                .close(&mut Context::new(now, call.stage, Some(session), call.out));
            self.after_call(call, session, mark, None);
        }
    }

    /// Asked for output with none ready: its external input, once after a stream was bound or
    /// unbound, and whenever it has external input of its own.
    fn external(&mut self, session: SessionId, call: &mut Call<'_>) {
        let Some(now) = self.last_now else {
            return;
        };
        if self.flush_pending {
            self.flush_pending = false;
        } else if !self.interest.contains(Interest::EXTERNAL) {
            return;
        }
        let mark = Mark::of(call.out);
        self.inner
            .external_input(&mut Context::new(now, call.stage, Some(session), call.out));
        self.after_call(call, session, mark, None);
    }

    fn poll_control(
        &mut self,
        leg: Leg,
        session: SessionId,
        call: &mut Call<'_>,
    ) -> Option<ControlMsg> {
        let empty = match leg {
            Leg::Read => self.read_controls.is_empty(),
            Leg::Write => self.write_controls.is_empty(),
        };
        if empty {
            self.external(session, call);
        }
        match leg {
            Leg::Read => self.read_controls.pop_front(),
            Leg::Write => self.write_controls.pop_front(),
        }
    }

    fn poll_packet(&mut self, leg: Leg, session: SessionId, call: &mut Call<'_>) -> Option<Out> {
        let empty = match leg {
            Leg::Read => self.read_packets.is_empty(),
            Leg::Write => self.write_packets.is_empty(),
        };
        if empty {
            self.external(session, call);
        }
        match leg {
            Leg::Read => self.read_packets.pop_front(),
            Leg::Write => self.write_packets.pop_front(),
        }
    }
}

/// One session's instance.
pub(crate) enum Instance {
    Native(Native),
    Legacy(Box<dyn LegacyInterceptor>),
}

impl Instance {
    /// A packet for the instance; its output is taken with the polls.
    fn handle<T: Boxed>(
        &mut self,
        leg: Leg,
        mut packet: PacketBox<T>,
        session: SessionId,
        call: &mut Call<'_>,
    ) -> Result<(), Error> {
        match self {
            Self::Native(native) => {
                native.visit(leg, packet, session, call);
                Ok(())
            }
            Self::Legacy(inner) => {
                let tagged = packet.take_tagged();
                T::pool(call.out).recycle(packet, T::blank(tagged.now));
                match leg {
                    Leg::Read => inner.handle_read(tagged),
                    Leg::Write => inner.handle_write(tagged),
                }
            }
        }
    }

    /// A control message for the instance: what goes on at once (a 0.6 instance's answer);
    /// a 0.7 instance's goes on with its output.
    fn handle_control(
        &mut self,
        leg: Leg,
        msg: ControlMsg,
        session: SessionId,
        call: &mut Call<'_>,
    ) -> Option<ControlMsg> {
        match self {
            Self::Native(native) => {
                native.control(leg, msg, session, call);
                None
            }
            Self::Legacy(inner) => inner.handle_control(leg, msg),
        }
    }

    fn handle_timeout(
        &mut self,
        now: Instant,
        session: SessionId,
        call: &mut Call<'_>,
    ) -> Result<(), Error> {
        match self {
            Self::Native(native) => {
                native.handle_timeout(now, session, call);
                Ok(())
            }
            Self::Legacy(inner) => inner.handle_timeout(now),
        }
    }

    fn close(&mut self, session: SessionId, call: &mut Call<'_>) -> Result<(), Error> {
        match self {
            Self::Native(native) => {
                native.close(session, call);
                Ok(())
            }
            Self::Legacy(inner) => inner.close(),
        }
    }

    fn poll_control(
        &mut self,
        leg: Leg,
        session: SessionId,
        call: &mut Call<'_>,
    ) -> Option<ControlMsg> {
        match self {
            Self::Native(native) => native.poll_control(leg, session, call),
            Self::Legacy(inner) => inner.poll_control(leg),
        }
    }

    fn poll_packet(&mut self, leg: Leg, session: SessionId, call: &mut Call<'_>) -> Option<Out> {
        match self {
            Self::Native(native) => native.poll_packet(leg, session, call),
            Self::Legacy(inner) => {
                let tagged = match leg {
                    Leg::Read => inner.poll_read(),
                    Leg::Write => inner.poll_write(),
                }?;
                let item = call.out.boxed(tagged);
                Some(Out::of(item, call.out))
            }
        }
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        match self {
            Self::Native(native) => native.inner.poll_timeout(),
            Self::Legacy(inner) => inner.poll_timeout(),
        }
    }

    fn idle_until_called(&self) -> bool {
        match self {
            Self::Native(native) => !native.interest.contains(Interest::EXTERNAL),
            Self::Legacy(inner) => inner.idle_until_called(),
        }
    }

    fn bind_local_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Native(native) => {
                native.inner.bind_local_stream(info);
                native.flush_pending = true;
            }
            Self::Legacy(inner) => inner.bind_local_stream(info),
        }
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Native(native) => {
                native.inner.unbind_local_stream(info);
                native.flush_pending = true;
            }
            Self::Legacy(inner) => inner.unbind_local_stream(info),
        }
    }

    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        match self {
            Self::Native(native) => {
                native.inner.move_local_stream_out(info);
                native.flush_pending = true;
            }
            Self::Legacy(inner) => inner.move_local_stream_out(info),
        }
    }

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Native(native) => {
                native.inner.bind_remote_stream(info);
                native.flush_pending = true;
            }
            Self::Legacy(inner) => inner.bind_remote_stream(info),
        }
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Native(native) => {
                native.inner.unbind_remote_stream(info);
                native.flush_pending = true;
            }
            Self::Legacy(inner) => inner.unbind_remote_stream(info),
        }
    }
}

/// What a stage hands on along one leg, packets and control messages in the order queued: a
/// control message is taken only while no packet is queued before it, a packet whatever is
/// queued before it.
#[derive(Default)]
pub(crate) struct Outbox {
    items: VecDeque<Out>,
}

impl Outbox {
    fn push(&mut self, item: Out) {
        crate::enqueue(&mut self.items, item);
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn pop_control(&mut self) -> Option<ControlMsg> {
        if !matches!(self.items.front(), Some(Out::Control(_))) {
            return None;
        }
        match self.items.pop_front() {
            Some(Out::Control(msg)) => Some(msg),
            _ => None,
        }
    }

    fn pop_packet(&mut self) -> Option<Out> {
        let index = self
            .items
            .iter()
            .position(|item| !matches!(item, Out::Control(_)))?;
        self.items.remove(index)
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.items.capacity()
    }
}

/// A packet kind a per-session stage routes.
pub(crate) trait Routed: Boxed {
    /// The session the stage routes it to when it names none.
    fn session_in(&self, stage: &PerSession) -> SessionId;
    /// A packet read on a transport teaches the stage what belongs to that session.
    fn learn(&self, stage: &mut PerSession, session: SessionId, call: &mut Call<'_>);
    /// `item`, when it is a packet of this kind.
    fn from_item(item: Out) -> Option<PacketBox<Self>>;
}

impl Routed for RtpPacket {
    fn session_in(&self, stage: &PerSession) -> SessionId {
        let ssrc = self.rtp.header.ssrc;
        stage
            .sessions
            .get(&ssrc)
            .copied()
            .or_else(|| stage.stream_session(ssrc))
            .unwrap_or_else(|| stage.home())
    }

    /// Its media SSRC belongs to that session from now on.
    fn learn(&self, stage: &mut PerSession, session: SessionId, call: &mut Call<'_>) {
        let ssrc = self.rtp.header.ssrc;
        if stage.sessions.get(&ssrc) != Some(&session) {
            stage.reassign(session, &[ssrc], call);
        }
    }

    fn from_item(item: Out) -> Option<PacketBox<Self>> {
        match item {
            Out::Rtp(packet) => Some(packet),
            _ => None,
        }
    }
}

impl Routed for RtcpCompound {
    /// The session of the first SSRC the compound packet is about, else that of its sender (a
    /// receiver report without blocks names no stream, only who sent it), else the first
    /// session.
    fn session_in(&self, stage: &PerSession) -> SessionId {
        self.packets
            .iter()
            .flat_map(|packet| packet.destination_ssrc())
            .chain(
                self.packets
                    .iter()
                    .filter_map(|packet| rtcp_sender_ssrc(packet.as_ref())),
            )
            .find_map(|ssrc| {
                stage
                    .sessions
                    .get(&ssrc)
                    .copied()
                    .or_else(|| stage.stream_session(ssrc))
            })
            .unwrap_or_else(|| stage.home())
    }

    /// The sender of a report read on a transport is in that transport's session, so a later
    /// report from it routes there without a tag.
    fn learn(&self, stage: &mut PerSession, session: SessionId, _call: &mut Call<'_>) {
        for ssrc in self
            .packets
            .iter()
            .filter_map(|packet| rtcp_sender_ssrc(packet.as_ref()))
        {
            if !stage.sessions.contains_key(&ssrc) && stage.sessions.len() < MAX_LEARNED_SSRCS {
                stage.sessions.insert(ssrc, session);
            }
        }
    }

    fn from_item(item: Out) -> Option<PacketBox<Self>> {
        match item {
            Out::Rtcp(packet) => Some(packet),
            _ => None,
        }
    }
}

type Factory = Box<dyn FnMut(SessionId) -> Instance + Send + Sync>;

/// An interceptor kept once per RTP session, inside the chain; see the module documentation.
pub(crate) struct PerSession {
    factory: Factory,
    /// Each session's instance, by the session's number. Behind a pointer: an instance is up
    /// to a few KB (the congestion controller's about 2.7 KB), and a stage of one session keeps
    /// one.
    pub(crate) instances: Vec<Option<Box<Instance>>>,
    /// How many sessions have an instance.
    live: usize,
    /// The session of each SSRC, from assignments and tagged reads.
    sessions: BTreeMap<u32, SessionId>,
    /// The streams bound, by media SSRC and direction (`true`: local), with the session
    /// each is bound in.
    pub(crate) streams: BTreeMap<(bool, u32), (StreamInfo, SessionId)>,
    /// Control messages of the write leg for every session, for a session that starts later.
    pub(crate) controls: VecDeque<ControlMsg>,
    /// What the instances hand on, packets and control messages in order, per leg.
    read_queue: Outbox,
    pub(crate) write_queue: Outbox,
    /// Asked for output whenever the chain is asked and has none: the first instance has
    /// external input.
    external: bool,
    /// A stream was bound or unbound since the instances' output was last taken.
    pending: bool,
    /// A control message was handed in since the instances' output was last taken.
    deferred: bool,
    /// What was taken on the leg being visited, kept between calls for its buffer.
    scratch: Vec<Out>,
    /// The lists for a call that comes without the chain's (a stream call that makes a
    /// session, or ends one).
    spare: Emissions,
}

impl PerSession {
    /// A stage whose sessions each get the instance `factory` makes for the session's number;
    /// the first, for session 0, is made now.
    pub(crate) fn new(
        mut factory: impl FnMut(SessionId) -> SessionInstance + Send + Sync + 'static,
    ) -> Self {
        let first = factory(0).0;
        let external = !first.idle_until_called();
        Self {
            factory: Box::new(move |session| factory(session).0),
            instances: vec![Some(Box::new(first))],
            live: 1,
            sessions: BTreeMap::new(),
            streams: BTreeMap::new(),
            controls: VecDeque::new(),
            read_queue: Outbox::default(),
            write_queue: Outbox::default(),
            external,
            pending: false,
            deferred: false,
            scratch: Vec::new(),
            spare: Emissions::default(),
        }
    }

    /// The sessions that have an instance, in order.
    pub(crate) fn sessions(&self) -> Vec<SessionId> {
        self.instances
            .iter()
            .enumerate()
            .filter_map(|(session, instance)| instance.as_ref().map(|_| session))
            .collect()
    }

    fn home(&self) -> SessionId {
        self.instances
            .iter()
            .position(Option::is_some)
            .expect("a per-session stage always holds an instance")
    }

    fn queue(&mut self, leg: Leg) -> &mut Outbox {
        match leg {
            Leg::Read => &mut self.read_queue,
            Leg::Write => &mut self.write_queue,
        }
    }

    /// Runs `f` with the stage's own lists, for a call that comes without the chain's.
    fn with_spare<R>(&mut self, f: impl FnOnce(&mut Self, &mut Call<'_>) -> R) -> R {
        let mut spare = std::mem::take(&mut self.spare);
        let result = f(
            self,
            &mut Call {
                out: &mut spare,
                stage: 0,
            },
        );
        self.spare = spare;
        result
    }

    /// The instance of `session`, made (and given the control messages it missed) when it has
    /// none yet.
    fn ensure(&mut self, session: SessionId, call: &mut Call<'_>) -> &mut Instance {
        if self.instances.get(session).is_none_or(Option::is_none) {
            let mut instance = (self.factory)(session);
            for control in &self.controls {
                let copy = control.clone().with(BroadcastCopy);
                // A copy: what comes of it is dropped, here or when it is taken.
                drop(instance.handle_control(Leg::Write, copy, session, call));
            }
            if self.instances.len() <= session {
                self.instances.resize_with(session + 1, || None);
            }
            self.instances[session] = Some(Box::new(instance));
            self.live += 1;
        }
        self.instances[session]
            .as_deref_mut()
            .expect("the instance was just made")
    }

    fn session_of_info(&self, info: &StreamInfo) -> SessionId {
        std::iter::once(info.ssrc)
            .chain(info.ssrc_rtx)
            .chain(info.ssrc_fec)
            .find_map(|ssrc| self.sessions.get(&ssrc).copied())
            .unwrap_or_else(|| self.home())
    }

    fn bind(&mut self, local: bool, info: &StreamInfo, session: SessionId, call: &mut Call<'_>) {
        let instance = self.ensure(session, call);
        if local {
            instance.bind_local_stream(info);
        } else {
            instance.bind_remote_stream(info);
        }
        self.streams
            .insert((local, info.ssrc), (info.clone(), session));
    }

    fn unbind(&mut self, local: bool, ssrc: u32, call: &mut Call<'_>) {
        let Some((info, session)) = self.streams.remove(&(local, ssrc)) else {
            return;
        };
        if let Some(instance) = self.instances.get_mut(session).and_then(Option::as_mut) {
            if local {
                instance.unbind_local_stream(&info);
            } else {
                instance.unbind_remote_stream(&info);
            }
        }
        self.drop_if_empty(session, call);
    }

    /// A session left with no stream goes, unless it is the only one: its transport is gone or
    /// its sections moved to another. What its instance had ready goes on.
    fn drop_if_empty(&mut self, session: SessionId, call: &mut Call<'_>) {
        if self.live > 1
            && !self.streams.values().any(|(_, s)| *s == session)
            && let Some(mut instance) = self.instances.get_mut(session).and_then(Option::take)
        {
            self.live -= 1;
            Self::drain_instance(
                session,
                &mut instance,
                &mut self.read_queue,
                &mut self.write_queue,
                call,
            );
        }
    }

    /// Moves every stream with an SSRC in `ssrcs` that is bound in another session to
    /// `session`.
    fn reassign(&mut self, session: SessionId, ssrcs: &[u32], call: &mut Call<'_>) {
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
                let instance = self.ensure(session, call);
                if local {
                    instance.bind_local_stream(&info);
                } else {
                    instance.bind_remote_stream(&info);
                }
                self.streams.insert((local, ssrc), (info.clone(), session));
                if let Some(old) = self.instances.get_mut(from).and_then(Option::as_mut) {
                    if local {
                        // The stream goes on in the other session: it moves, it does not
                        // leave (no BYE on the old transport, RFC 3550 6.6).
                        old.move_local_stream_out(&info);
                    } else {
                        old.unbind_remote_stream(&info);
                    }
                }
                self.drop_if_empty(from, call);
            }
        }
    }

    pub(crate) fn stream_session(&self, ssrc: u32) -> Option<SessionId> {
        self.streams.values().find_map(|(info, session)| {
            std::iter::once(info.ssrc)
                .chain(info.ssrc_rtx)
                .chain(info.ssrc_fec)
                .any(|s| s == ssrc)
                .then_some(*session)
        })
    }

    /// An item an instance hands on, tagged with its session.
    fn emit(session: SessionId, item: Out, queue: &mut Outbox) {
        match item {
            Out::Control(msg) => Self::emit_control(session, msg, queue),
            Out::Rtp(mut packet) => {
                if packet.meta.session().is_none() {
                    packet.meta.set_session(Some(session));
                }
                queue.push(Out::Rtp(packet));
            }
            Out::Rtcp(mut packet) => {
                if packet.meta.session().is_none() {
                    packet.meta.set_session(Some(session));
                }
                queue.push(Out::Rtcp(packet));
            }
        }
    }

    /// A control message an instance hands on: a copy of a message for every session given to
    /// another session than the first is dropped; the first session's copy leaves as it came,
    /// untagged; a message of the instance's own is tagged with its session.
    fn emit_control(session: SessionId, mut msg: ControlMsg, queue: &mut Outbox) {
        if !msg.extras.is_empty() {
            if msg.extras.contains::<BroadcastCopy>() {
                return;
            }
            if msg.extras.remove::<Passthrough>() {
                queue.push(Out::Control(msg));
                return;
            }
        }
        if msg.session.is_none() {
            msg.session = Some(session);
        }
        queue.push(Out::Control(msg));
    }

    /// Takes what `instance` has ready on each leg, control messages and packets in turn.
    fn drain_instance(
        session: SessionId,
        instance: &mut Instance,
        read_queue: &mut Outbox,
        write_queue: &mut Outbox,
        call: &mut Call<'_>,
    ) {
        for (leg, queue) in [(Leg::Read, read_queue), (Leg::Write, write_queue)] {
            loop {
                if let Some(msg) = instance.poll_control(leg, session, call) {
                    Self::emit_control(session, msg, queue);
                } else if let Some(item) = instance.poll_packet(leg, session, call) {
                    Self::emit(session, item, queue);
                } else {
                    break;
                }
            }
        }
    }

    /// Takes what every instance has ready, session by session.
    fn drain(&mut self, call: &mut Call<'_>) {
        for (session, instance) in self.instances.iter_mut().enumerate() {
            if let Some(instance) = instance {
                Self::drain_instance(
                    session,
                    instance,
                    &mut self.read_queue,
                    &mut self.write_queue,
                    call,
                );
            }
        }
    }

    /// Hands `packet` to its session.
    fn dispatch<T: Routed>(
        &mut self,
        leg: Leg,
        packet: PacketBox<T>,
        call: &mut Call<'_>,
    ) -> Result<(), Error> {
        let tag = packet.meta().session();
        let session = tag.unwrap_or_else(|| packet.session_in(self));
        // A read names the transport it arrived on.
        if leg == Leg::Read && tag.is_some() {
            packet.learn(self, session, call);
        }
        self.ensure(session, call)
            .handle(leg, packet, session, call)?;
        self.drain(call);
        Ok(())
    }

    /// A control message for the instances: an assignment is taken note of and handed on as it
    /// came; a message for a session goes to that session's instance; a message for every
    /// session to every instance, and on once, as the first session's instance hands it on (a
    /// message of the write leg is also kept for a session that starts later). What the
    /// instances hand on is queued in order behind what they had ready, and taken when the
    /// stage is next asked for it.
    fn dispatch_control(&mut self, leg: Leg, msg: ControlMsg, call: &mut Call<'_>) {
        // What the instances had ready goes first.
        self.drain(call);
        if let Control::SessionAssignment(assignment) = &msg.body {
            let (session, ssrcs) = (assignment.session, assignment.ssrcs.clone());
            self.reassign(session, &ssrcs, call);
            // Every per-session stage on the way takes note: it goes on as it came.
            self.queue(leg).push(Out::Control(msg));
            return;
        }
        match msg.session {
            Some(session) => {
                let answer = self
                    .ensure(session, call)
                    .handle_control(leg, msg, session, call);
                if let Some(msg) = answer {
                    Self::emit_control(session, msg, self.queue(leg));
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
                let queue = match leg {
                    Leg::Read => &mut self.read_queue,
                    Leg::Write => &mut self.write_queue,
                };
                for (session, instance) in self.instances.iter_mut().enumerate() {
                    let Some(instance) = instance else {
                        continue;
                    };
                    let copy = if session == home {
                        msg.clone().with(Passthrough)
                    } else {
                        msg.clone().with(BroadcastCopy)
                    };
                    if let Some(copy) = instance.handle_control(leg, copy, session, call) {
                        Self::emit_control(session, copy, queue);
                    }
                }
            }
        }
    }

    /// Takes what the instances hand on along `leg` into `scratch`, control messages and
    /// packets in turn, taking the instances' output whenever nothing is queued.
    fn collect(&mut self, leg: Leg, call: &mut Call<'_>) {
        loop {
            if self.queue(leg).is_empty() {
                self.drain(call);
            }
            if let Some(msg) = self.queue(leg).pop_control() {
                self.scratch.push(Out::Control(msg));
                continue;
            }
            if self.queue(leg).is_empty() {
                self.drain(call);
            }
            match self.queue(leg).pop_packet() {
                Some(item) => self.scratch.push(item),
                None => return,
            }
        }
    }

    /// Hands on what the instances hand on along `leg`, in order; `ahead` of the item visited
    /// or behind it.
    fn hand_on(&mut self, leg: Leg, ahead: bool, cx: &mut Context<'_>) {
        let stage = cx.stage;
        self.collect(
            leg,
            &mut Call {
                out: &mut *cx.out,
                stage,
            },
        );
        for item in self.scratch.drain(..) {
            item.emit(leg, ahead, cx);
        }
    }

    /// Both legs, behind the item visited (if any).
    fn hand_on_both(&mut self, cx: &mut Context<'_>) {
        self.pending = false;
        self.deferred = false;
        self.hand_on(Leg::Write, false, cx);
        self.hand_on(Leg::Read, false, cx);
    }

    /// A packet: handed to its session, then what the instances hand on taken. The first
    /// packet of the visited kind goes on in the visited packet's place; what came before it
    /// goes ahead of it, what came after behind it, and the other leg's behind.
    fn visit<T: Routed>(&mut self, leg: Leg, mut pass: Pass<'_, T>, cx: &mut Context<'_>) {
        self.pending = false;
        self.deferred = false;
        let slot = pass.slot();
        let Some(packet) = slot.packet.take() else {
            return;
        };
        let stage = cx.stage;
        {
            let mut call = Call {
                out: &mut *cx.out,
                stage,
            };
            if let Err(err) = self.dispatch(leg, packet, &mut call) {
                log::warn!("interceptor handle failed: {err}");
            }
            self.collect(leg, &mut call);
        }
        let first = self
            .scratch
            .iter()
            .position(|item| matches!((item, T::KIND), (Out::Rtp(_), 0) | (Out::Rtcp(_), 1)));
        for (index, item) in self.scratch.drain(..).enumerate() {
            if Some(index) == first {
                // Of the visited kind: `first` is the first such packet.
                slot.packet = T::from_item(item);
            } else {
                item.emit(leg, first.is_some_and(|first| index < first), cx);
            }
        }
        self.hand_on(other(leg), false, cx);
    }
}

impl Interceptor for PerSession {
    /// Every packet and control message, as its instances are routed each: and external input
    /// when the first instance has it.
    fn interest(&self) -> Interest {
        if self.external {
            Interest::ALL | Interest::EXTERNAL
        } else {
            Interest::ALL
        }
    }

    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        self.visit(Leg::Read, packet, cx);
    }

    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        self.visit(Leg::Write, packet, cx);
    }

    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        self.visit(Leg::Read, packet, cx);
    }

    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        self.visit(Leg::Write, packet, cx);
    }

    /// What the instances had ready on `leg` goes on first (once something may be ready), then
    /// the message reaches its instance or every instance. What comes of it is taken with the
    /// next packet visiting the stage, or once the chain's work is done.
    fn control(&mut self, leg: Leg, mut msg: ControlPass<'_>, cx: &mut Context<'_>) {
        if self.external || self.pending || self.deferred {
            self.pending = false;
            self.deferred = false;
            self.hand_on(leg, true, cx);
            self.hand_on(other(leg), false, cx);
        }
        if let Some(taken) = msg.slot().take() {
            let stage = cx.stage;
            self.dispatch_control(
                leg,
                taken,
                &mut Call {
                    out: &mut *cx.out,
                    stage,
                },
            );
        }
        self.deferred = true;
        cx.defer();
    }

    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {
        let stage = cx.stage;
        let mut call = Call {
            out: &mut *cx.out,
            stage,
        };
        let mut failed = None;
        for (session, instance) in self.instances.iter_mut().enumerate() {
            if let Some(instance) = instance
                && let Err(err) = instance.handle_timeout(now, session, &mut call)
            {
                failed = Some(err);
                break;
            }
        }
        match failed {
            Some(err) => log::warn!("interceptor handle_timeout failed: {err}"),
            None => self.drain(&mut call),
        }
        self.hand_on_both(cx);
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.instances
            .iter_mut()
            .flatten()
            .filter_map(|instance| instance.poll_timeout())
            .min()
    }

    fn external_input(&mut self, cx: &mut Context<'_>) {
        self.hand_on_both(cx);
    }

    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        let session = match self.streams.get(&(true, info.ssrc)) {
            Some((_, bound)) => *bound,
            None => self.session_of_info(info),
        };
        self.with_spare(|stage, call| stage.bind(true, info, session, call));
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.with_spare(|stage, call| stage.unbind(true, info.ssrc, call));
    }

    /// The stream leaves the session it is bound in without ending: that instance is told it
    /// moved, not that it ended.
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.pending = true;
        let Some((info, session)) = self.streams.remove(&(true, info.ssrc)) else {
            return;
        };
        if let Some(instance) = self.instances.get_mut(session).and_then(Option::as_mut) {
            instance.move_local_stream_out(&info);
        }
        self.with_spare(|stage, call| stage.drop_if_empty(session, call));
    }

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        let session = match self.streams.get(&(false, info.ssrc)) {
            Some((_, bound)) => *bound,
            None => self.session_of_info(info),
        };
        self.with_spare(|stage, call| stage.bind(false, info, session, call));
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.with_spare(|stage, call| stage.unbind(false, info.ssrc, call));
    }

    fn close(&mut self, cx: &mut Context<'_>) {
        let stage = cx.stage;
        let mut call = Call {
            out: &mut *cx.out,
            stage,
        };
        let mut failed = None;
        for (session, instance) in self.instances.iter_mut().enumerate() {
            if let Some(instance) = instance
                && let Err(err) = instance.close(session, &mut call)
            {
                failed = Some(err);
                break;
            }
        }
        match failed {
            Some(err) => log::warn!("interceptor close failed: {err}"),
            None => self.drain(&mut call),
        }
        self.hand_on_both(cx);
    }
}
