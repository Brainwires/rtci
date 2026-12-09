//! The interceptor chain: a flat list of visitors, driven from a work queue.
//!
//! # The model
//!
//! Interceptors are held in one list ordered by **distance from the wire**: index 0 is closest to
//! the network, the last index closest to the application. Direction is a property of the walk,
//! not of the structure:
//!
//! ```text
//! read   (network → application)   walk forward:  0 → 1 → 2 → … → N
//! write  (application → network)   walk reverse:  N → … → 2 → 1 → 0
//! ```
//!
//! # The walk
//!
//! A packet is boxed once, when it enters the chain, and the chain visits each interceptor
//! interested in it ([`Interest`]) with a `&mut` borrow of the box ([`Pass`]). After each visit
//! the packet goes on while the interceptor left it in place; one that took it holds it (a
//! pacer, a jitter buffer) or ended it. A packet that passes the last interceptor of its leg
//! leaves the chain. The chain works from a FIFO queue of items (a packet or a control message,
//! the leg it travels and where on the leg it is), so the walk is the same whatever the
//! interceptors are: the interested ones of each leg and kind are worked out once, when the
//! chain is built.
//!
//! **What an interceptor emits continues.** An item emitted through the [`Context`] starts at the
//! emitting interceptor's place and passes every interceptor still ahead of it on its leg, so a
//! retransmission emitted mid-chain is still paced, numbered and recorded: there is no way out of
//! the chain except through the interceptors that follow. An item emitted on the other leg (a
//! retransmission answering a NACK that was read) starts at the emitter's place on that leg.
//!
//! **The ordering rule.** The item being visited finishes its walk before anything emitted
//! during that visit starts, and emitted items run in the order emitted. Each interceptor
//! therefore sees the packets in the order they reached it; what differs from the 0.6 belt is
//! only the interleaving across interceptors (the 0.6 belt carried every packet of a pass one
//! interceptor further before any went on; now one packet goes to the end first). An
//! interceptor that has to hand something on ahead of the packet that caused it emits it with
//! a `*_ahead` method of [`Context`]: it runs first, then the visited packet goes on.
//!
//! **Timeouts.** [`Chain::handle_timeout`] calls every interceptor, wire-most first, then runs
//! what they emitted in the order a 0.6 pass left it, where an interceptor's own output went
//! ahead of what passed through it: the write leg's items first, the wire-most interceptor's
//! first, then the read leg's, the application-most interceptor's first. Each interceptor sees
//! what the others made in the order it saw it in 0.6.
//!
//! # Ordering
//!
//! | # | Interceptor | Why there |
//! |---|---|---|
//! | wire | RTCP session | counts what left and arrived per SSRC; every RTCP packet written above leaves in its compound packets |
//! | 0 | congestion control — send history, feedback ingest | records what actually left, after everything |
//! | 1 | FEC wire-image tap | copies departing media as it leaves, below the last thing that edits it |
//! | 2 | TWCC sender | tags every departing packet, before the history keys on it |
//! | 3 | pacer | gates departures; everything that generates a packet sits above it |
//! | 4 | NACK responder | its retransmissions reach 3, 2, 1, 0 |
//! | 5 | FEC encoder | its repair packets reach 4, 3, 2, 1, 0; it reads the media from the tap at 1 |
//! | 6–8 | TWCC receiver, RFC 8888, RTCP receiver reports | **arrival recorders — must precede the FEC decoder and the jitter buffer** |
//! | 9 | FEC decoder | recovery after the recorders saw what arrived, before anything else inspects sequence numbers |
//! | 10 | NACK generator | loss detected from arrivals, after recovery, not from released packets |
//! | 11–12 | RTCP sender reports, interval PLI | generators with no read-side ordering constraint |
//! | 13 | jitter buffer | delays and re-stamps; releases toward the application |
//!
//! TWCC receiver and RFC 8888 do the same job in different formats — a chain carries one or the
//! other — so they are listed together; the receiver reports beside them are RFC 3550 reception
//! quality, not congestion-control feedback. Their order relative to each other does not matter.
//!
//! Arrival recorders precede the FEC decoder because they report what the path delivered: a
//! repair packet is a delivered packet and the decoder consumes it, and a packet the decoder
//! rebuilds was not delivered. A recorder above the decoder reports every repair packet as lost
//! and every recovered packet as received.
//!
//! Arrival recorders precede the jitter buffer because the buffer re-stamps a packet with its
//! *release* instant. A recorder below it would report local playout times to the remote as
//! arrival times, and the remote's congestion controller would read this endpoint's buffering
//! depth as network delay variation.

use crate::control::{ChainEvent, ControlMsg, Leg};
use crate::legacy::LegacyInterceptor;
use crate::packet::TaggedPacket;
use crate::stage::{
    Boxed, Context, ControlBox, ControlPass, Emissions, Interceptor, Interest, Item, PacketBox,
    Pass, RtcpCompound, RtpPacket, Slot, Work,
};
use crate::stream_info::StreamInfo;
use per_session::PerSession;
use shared::error::Error;
use std::collections::VecDeque;
use std::time::Instant;

pub(crate) mod per_session;

/// One place in a chain: an interceptor, or an interceptor kept once per RTP session
/// ([`Registry::with_per_session`](crate::Registry::with_per_session)), which the chain routes
/// each packet and control message to the instance of its session.
pub(crate) enum Stage<I> {
    /// One interceptor for every session.
    Single(I),
    /// One instance per RTP session.
    PerSession(Box<PerSession>),
}

impl<I: Interceptor> Interceptor for Stage<I> {
    fn interest(&self) -> Interest {
        match self {
            Self::Single(stage) => stage.interest(),
            Self::PerSession(stage) => stage.interest(),
        }
    }
    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.read_rtp(packet, cx),
            Self::PerSession(stage) => stage.read_rtp(packet, cx),
        }
    }
    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.write_rtp(packet, cx),
            Self::PerSession(stage) => stage.write_rtp(packet, cx),
        }
    }
    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.read_rtcp(packet, cx),
            Self::PerSession(stage) => stage.read_rtcp(packet, cx),
        }
    }
    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.write_rtcp(packet, cx),
            Self::PerSession(stage) => stage.write_rtcp(packet, cx),
        }
    }
    fn control(&mut self, leg: Leg, msg: ControlPass<'_>, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.control(leg, msg, cx),
            Self::PerSession(stage) => stage.control(leg, msg, cx),
        }
    }
    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.handle_timeout(now, cx),
            Self::PerSession(stage) => stage.handle_timeout(now, cx),
        }
    }
    fn poll_timeout(&mut self) -> Option<Instant> {
        match self {
            Self::Single(stage) => stage.poll_timeout(),
            Self::PerSession(stage) => stage.poll_timeout(),
        }
    }
    fn external_input(&mut self, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.external_input(cx),
            Self::PerSession(stage) => stage.external_input(cx),
        }
    }
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Single(stage) => stage.bind_local_stream(info),
            Self::PerSession(stage) => stage.bind_local_stream(info),
        }
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Single(stage) => stage.unbind_local_stream(info),
            Self::PerSession(stage) => stage.unbind_local_stream(info),
        }
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        match self {
            Self::Single(stage) => stage.move_local_stream_out(info),
            Self::PerSession(stage) => stage.move_local_stream_out(info),
        }
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Single(stage) => stage.bind_remote_stream(info),
            Self::PerSession(stage) => stage.bind_remote_stream(info),
        }
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        match self {
            Self::Single(stage) => stage.unbind_remote_stream(info),
            Self::PerSession(stage) => stage.unbind_remote_stream(info),
        }
    }
    fn close(&mut self, cx: &mut Context<'_>) {
        match self {
            Self::Single(stage) => stage.close(cx),
            Self::PerSession(stage) => stage.close(cx),
        }
    }
}

/// A packet that left a chain ([`Chain::poll_read_packet`], [`Chain::poll_write_packet`]).
/// Give its box back with [`Chain::recycle`] once done with it.
#[derive(Debug)]
#[non_exhaustive]
pub enum ChainOut {
    /// An RTP packet.
    Rtp(PacketBox<RtpPacket>),
    /// A compound RTCP packet.
    Rtcp(PacketBox<RtcpCompound>),
}

const KINDS: usize = 3;
const CONTROL: usize = 2;

fn leg_index(leg: Leg) -> usize {
    match leg {
        Leg::Read => 0,
        Leg::Write => 1,
    }
}

/// The interceptors interested in each leg and kind, ascending, and those with external input.
#[derive(Default)]
struct Routes {
    lists: [[Vec<u16>; KINDS]; 2],
    external: Vec<u16>,
}

impl Routes {
    fn new<I: Interceptor>(stages: &[I]) -> Self {
        assert!(
            stages.len() < usize::from(u16::MAX),
            "a chain holds fewer than 65535 interceptors"
        );
        let mut routes = Self::default();
        let wants = [
            [
                Interest::READ_RTP,
                Interest::READ_RTCP,
                Interest::READ_CONTROL,
            ],
            [
                Interest::WRITE_RTP,
                Interest::WRITE_RTCP,
                Interest::WRITE_CONTROL,
            ],
        ];
        for (index, stage) in stages.iter().enumerate() {
            let interest = stage.interest();
            let index = index as u16;
            for (leg, kinds) in wants.iter().enumerate() {
                for (kind, want) in kinds.iter().enumerate() {
                    if interest.contains(*want) {
                        routes.lists[leg][kind].push(index);
                    }
                }
            }
            if interest.contains(Interest::EXTERNAL) {
                routes.external.push(index);
            }
        }
        routes
    }

    fn list(&self, leg: Leg, kind: usize) -> &[u16] {
        &self.lists[leg_index(leg)][kind]
    }
}

/// The interested interceptors an item still has to pass, in the order of its leg.
struct Order<'a> {
    list: &'a [u16],
    lo: usize,
    hi: usize,
    leg: Leg,
}

impl<'a> Order<'a> {
    fn new(list: &'a [u16], leg: Leg, bound: usize) -> Self {
        let split = list.partition_point(|&stage| usize::from(stage) < bound);
        let (lo, hi) = match leg {
            Leg::Read => (split, list.len()),
            Leg::Write => (0, split),
        };
        Self { list, lo, hi, leg }
    }
}

impl Iterator for Order<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.lo >= self.hi {
            return None;
        }
        let stage = match self.leg {
            Leg::Read => {
                self.lo += 1;
                self.list[self.lo - 1]
            }
            Leg::Write => {
                self.hi -= 1;
                self.list[self.hi]
            }
        };
        Some(usize::from(stage))
    }
}

/// Where an item emitted by interceptor `stage` on `leg`, or going on after it, starts.
fn after(leg: Leg, stage: usize) -> usize {
    match leg {
        Leg::Read => stage + 1,
        Leg::Write => stage,
    }
}

#[derive(Default)]
struct State {
    out: Emissions,
    queue: VecDeque<Work>,
    read_outs: VecDeque<ChainOut>,
    write_outs: VecDeque<ChainOut>,
    write_controls: VecDeque<ControlMsg>,
    /// What a batch of calls (a timeout, external input, a close) emitted, per leg (the read
    /// leg's with the interceptor that emitted it).
    batch_write: Vec<Work>,
    batch_read: Vec<(usize, Work)>,
    /// The last instant the chain was handed: the time of a call that has none of its own.
    last_now: Option<Instant>,
    /// A stream was bound or unbound since the interceptors were last asked for what they
    /// have: the next poll asks every one (`external_input`), as a 0.6 chain's next pass
    /// polled every interceptor.
    flush_pending: bool,
    /// The run in progress was started on the read leg.
    from_read: bool,
    /// While packets the read leg made wait in `write_outs`: the earliest instant one of them
    /// was made, which `poll_timeout` reports.
    read_made_due: Option<Instant>,
}

impl State {
    fn finish(&mut self, leg: Leg, out: ChainOut) {
        match leg {
            Leg::Read => self.read_outs.push_back(out),
            Leg::Write => {
                if self.from_read {
                    let made = match &out {
                        ChainOut::Rtp(packet) => packet.now,
                        ChainOut::Rtcp(packet) => packet.now,
                    };
                    self.read_made_due = Some(self.read_made_due.map_or(made, |due| due.min(made)));
                }
                self.write_outs.push_back(out);
            }
        }
    }

    /// After a visit: emitted items go behind everything queued; items emitted ahead go first,
    /// then the visited item (`rest`), which then stops walking here. Whether it stopped.
    fn after_visit(&mut self, rest: impl FnOnce() -> Option<Work>) -> bool {
        self.queue.extend(self.out.emitted.drain(..));
        if self.out.ahead.is_empty() {
            return false;
        }
        if let Some(rest) = rest() {
            self.queue.push_front(rest);
        }
        while let Some(work) = self.out.ahead.pop() {
            self.queue.push_front(work);
        }
        true
    }
}

fn walk<T: Boxed, I: Interceptor>(
    stages: &mut [Stage<I>],
    routes: &Routes,
    st: &mut State,
    leg: Leg,
    bound: usize,
    packet: PacketBox<T>,
) {
    let mut slot = Slot::full(packet);
    for stage in Order::new(routes.list(leg, T::KIND), leg, bound) {
        let Some(packet) = slot.packet.as_ref() else {
            return;
        };
        let (now, session) = (packet.now(), packet.meta().session());
        let mut cx = Context::new(now, stage, session, &mut st.out);
        T::visit(&mut stages[stage], leg, Pass::new(&mut slot), &mut cx);
        if let Some(spent) = slot.spent.take() {
            let now = spent.now();
            T::pool(&mut st.out).recycle(spent, T::blank(now));
        }
        let stopped = st.after_visit(|| {
            slot.packet.take().map(|packet| Work {
                leg,
                bound: after(leg, stage),
                item: T::item(packet),
            })
        });
        if stopped || slot.packet.is_none() {
            return;
        }
    }
    if let Some(packet) = slot.packet.take() {
        st.finish(leg, T::out(packet));
    }
}

fn walk_control<I: Interceptor>(
    stages: &mut [Stage<I>],
    routes: &Routes,
    st: &mut State,
    leg: Leg,
    bound: usize,
    mut slot: ControlBox,
) {
    for stage in Order::new(routes.list(leg, CONTROL), leg, bound) {
        let Some(msg) = slot.as_ref() else {
            break;
        };
        let (now, session) = (msg.now, msg.session);
        let mut cx = Context::new(now, stage, session, &mut st.out);
        stages[stage].control(leg, ControlPass::new(&mut slot), &mut cx);
        st.queue.extend(st.out.emitted.drain(..));
        if !st.out.ahead.is_empty() {
            // What was emitted ahead runs first, then the message goes on from here.
            if slot.is_some() {
                st.queue.push_front(Work {
                    leg,
                    bound: after(leg, stage),
                    item: Item::Control(slot),
                });
            } else {
                st.out.keep_control(slot);
            }
            while let Some(work) = st.out.ahead.pop() {
                st.queue.push_front(work);
            }
            return;
        }
        if slot.is_none() {
            break;
        }
    }
    if let Some(msg) = slot.take() {
        match leg {
            Leg::Read => st.out.events.push_back(ChainEvent::Control(msg)),
            Leg::Write => st.write_controls.push_back(msg),
        }
    }
    st.out.keep_control(slot);
}

fn run<I: Interceptor>(stages: &mut [Stage<I>], routes: &Routes, st: &mut State) {
    while let Some(work) = st.queue.pop_front() {
        match work.item {
            Item::Rtp(packet) => walk(stages, routes, st, work.leg, work.bound, packet),
            Item::Rtcp(packet) => walk(stages, routes, st, work.leg, work.bound, packet),
            Item::Control(msg) => walk_control(stages, routes, st, work.leg, work.bound, msg),
        }
    }
}

/// A flat list of interceptors, driven as one.
///
/// Built by [`Registry::build`](crate::Registry::build), which appends the terminus that ends
/// the inbound RTCP path. Hand it packets with [`read_rtp`](Self::read_rtp) /
/// [`write_rtp`](Self::write_rtp) (and the RTCP variants) and control messages with
/// [`handle_control`](Self::handle_control); take what left it with
/// [`poll_read_packet`](Self::poll_read_packet), [`poll_write_packet`](Self::poll_write_packet)
/// and [`poll_event`](Self::poll_event); drive its timers with
/// [`handle_timeout`](Self::handle_timeout) and [`poll_timeout`](Self::poll_timeout).
///
/// It also keeps the 0.6 interface (`sansio::Protocol` over `TaggedPacket`, which the peer
/// connection drives): a `TaggedPacket` handed in is boxed (in a kept box) and one handed out is
/// unboxed (its box kept), so that interface costs a move in and out and no allocation.
///
/// What enters the chain is walked at once: by the time a call returns, everything it caused is
/// waiting to be taken. A control message that passes every interceptor of the read leg leaves
/// as a [`ChainEvent`]; one that passes the write leg leaves from
/// [`poll_control`](Self::poll_control) for the write leg (it was for the interceptors; a
/// driver drops it).
pub struct Chain<I: Interceptor = Box<dyn Interceptor>> {
    /// Ordered by distance from the wire: index 0 is closest to the network.
    stages: Vec<Stage<I>>,
    routes: Routes,
    state: State,
}

impl<I: Interceptor> Chain<I> {
    /// A chain of `stages`, already in wire-to-application order.
    ///
    /// Crate-private: a chain is built by [`Registry`](crate::Registry), which also appends the
    /// terminus that ends the inbound RTCP path.
    pub(crate) fn new(stages: Vec<I>) -> Self {
        Self::from_stages(stages.into_iter().map(Stage::Single).collect())
    }

    /// A chain of `stages`, some of them per-session, already in wire-to-application order.
    pub(crate) fn from_stages(stages: Vec<Stage<I>>) -> Self {
        let routes = Routes::new(&stages);
        Self {
            stages,
            routes,
            state: State::default(),
        }
    }

    /// How many interceptors the chain has.
    pub fn len(&self) -> usize {
        self.stages.len()
    }

    /// Whether the chain has no interceptors.
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    /// Works the queue until it is empty, then calls back the interceptors that asked to be
    /// once it is (`Context::defer`), and works what they hand on, until none asks.
    fn run(&mut self) {
        loop {
            run(&mut self.stages, &self.routes, &mut self.state);
            if self.state.out.deferred.is_empty() {
                return;
            }
            let Some(now) = self.state.last_now else {
                self.state.out.deferred.clear();
                return;
            };
            let mut deferred = std::mem::take(&mut self.state.out.deferred);
            deferred.sort_unstable();
            deferred.dedup();
            let from_read = self.state.from_read;
            self.batch_calls(now, deferred.iter().copied(), |stage, cx| {
                stage.external_input(cx)
            });
            self.state.from_read = from_read;
            deferred.clear();
            if self.state.out.deferred.is_empty() {
                self.state.out.deferred = deferred;
            }
        }
    }

    /// The chain is handed something at `now`.
    fn note(&mut self, now: Instant) {
        self.state.last_now = Some(now);
    }

    fn enter(&mut self, leg: Leg, item: Item, now: Instant) {
        self.note(now);
        self.state.from_read = leg == Leg::Read;
        let bound = match leg {
            Leg::Read => 0,
            Leg::Write => self.stages.len(),
        };
        self.state.queue.push_back(Work { leg, bound, item });
        self.run();
    }

    /// Calls `call` on the interceptors `which`, wire-most first, then runs what they emitted,
    /// in the order a 0.6 pass left it (an interceptor's own output ahead of what passed
    /// through it): the write leg's first, wire-most interceptor's first, then the read leg's,
    /// application-most interceptor's first; each interceptor's in the order it emitted them.
    fn batch(
        &mut self,
        now: Instant,
        from_read: bool,
        which: impl Iterator<Item = usize>,
        call: impl FnMut(&mut Stage<I>, &mut Context<'_>),
    ) {
        self.batch_calls(now, which, call);
        self.state.from_read = from_read;
        self.run();
    }

    /// The calls of [`batch`](Self::batch), and what they emitted queued in order, not run.
    fn batch_calls(
        &mut self,
        now: Instant,
        which: impl Iterator<Item = usize>,
        mut call: impl FnMut(&mut Stage<I>, &mut Context<'_>),
    ) {
        let st = &mut self.state;
        for stage in which {
            let mut cx = Context::new(now, stage, None, &mut st.out);
            call(&mut self.stages[stage], &mut cx);
            for work in st.out.ahead.drain(..).chain(st.out.emitted.drain(..)) {
                match work.leg {
                    Leg::Write => st.batch_write.push(work),
                    Leg::Read => st.batch_read.push((stage, work)),
                }
            }
        }
        st.batch_read.reverse();
        let mut start = 0;
        while start < st.batch_read.len() {
            let stage = st.batch_read[start].0;
            let end = start
                + st.batch_read[start..]
                    .iter()
                    .take_while(|(of, _)| *of == stage)
                    .count();
            st.batch_read[start..end].reverse();
            start = end;
        }
        st.queue.extend(st.batch_write.drain(..));
        st.queue
            .extend(st.batch_read.drain(..).map(|(_, work)| work));
    }

    /// Asks the interceptors with external input for it.
    fn external(&mut self, from_read: bool) {
        let Some(now) = self.state.last_now else {
            return;
        };
        if self.state.flush_pending {
            self.state.flush_pending = false;
            let stages = self.stages.len();
            self.batch(now, from_read, 0..stages, |stage, cx| {
                stage.external_input(cx)
            });
            return;
        }
        if self.routes.external.is_empty() {
            return;
        }
        let external = std::mem::take(&mut self.routes.external);
        self.batch(
            now,
            from_read,
            external.iter().map(|&s| usize::from(s)),
            |stage, cx| stage.external_input(cx),
        );
        self.routes.external = external;
    }

    /// After a stream was bound or unbound: what binding made an interceptor queue is taken
    /// at the next poll, not now. A 0.6 chain asked for it on its next pass, and an
    /// interceptor relies on that: a stream unbound and bound again before then (a
    /// renegotiation re-binding it) says no goodbye.
    fn bound(&mut self) {
        self.state.flush_pending = true;
    }

    /// An RTP packet arrived from the network.
    pub fn read_rtp(&mut self, packet: PacketBox<RtpPacket>) {
        let now = packet.now;
        self.enter(Leg::Read, Item::Rtp(packet), now);
    }

    /// A compound RTCP packet arrived from the network.
    pub fn read_rtcp(&mut self, packet: PacketBox<RtcpCompound>) {
        let now = packet.now;
        self.enter(Leg::Read, Item::Rtcp(packet), now);
    }

    /// The application sends an RTP packet.
    pub fn write_rtp(&mut self, packet: PacketBox<RtpPacket>) {
        let now = packet.now;
        self.enter(Leg::Write, Item::Rtp(packet), now);
    }

    /// The application sends a compound RTCP packet.
    pub fn write_rtcp(&mut self, packet: PacketBox<RtcpCompound>) {
        let now = packet.now;
        self.enter(Leg::Write, Item::Rtcp(packet), now);
    }

    /// Walks `msg` along `leg` at once, as a packet; the chain keeps it (`None`, as the 0.6
    /// chain answered): what passes every interceptor of the read leg leaves as an event
    /// ([`poll_event`](Self::poll_event)), what passes the write leg from
    /// [`poll_control`](Self::poll_control).
    pub fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        let now = msg.now;
        let item = self.state.out.control_item(msg);
        self.enter(leg, item, now);
        None
    }

    /// The next packet that left toward the application.
    pub fn poll_read_packet(&mut self) -> Option<ChainOut> {
        if self.state.read_outs.is_empty() {
            self.external(true);
        }
        self.state.read_outs.pop_front()
    }

    /// The next packet that left toward the wire.
    pub fn poll_write_packet(&mut self) -> Option<ChainOut> {
        if self.state.write_outs.is_empty() {
            self.external(false);
        }
        let packet = self.state.write_outs.pop_front();
        if self.state.write_outs.is_empty() {
            self.state.read_made_due = None;
        }
        packet
    }

    /// The next event for the application: a control message that passed every interceptor of
    /// the read leg, or one an interceptor handed the application directly.
    pub fn poll_event(&mut self) -> Option<ChainEvent> {
        if self.state.out.events.is_empty() {
            self.external(true);
        }
        self.state.out.events.pop_front()
    }

    /// A control message that passed every interceptor of `leg`: on the read leg, the next
    /// event's ([`poll_event`](Self::poll_event)).
    pub fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        match leg {
            Leg::Read => self.poll_event().map(ChainEvent::into_control),
            Leg::Write => {
                if self.state.write_controls.is_empty() {
                    self.external(false);
                }
                self.state.write_controls.pop_front()
            }
        }
    }

    /// The same as [`poll_event`](Self::poll_event), by its 0.6 name.
    pub fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        self.poll_event()
    }

    /// The time is `now`: every interceptor acts on what is due, and what they emit is walked.
    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.note(now);
        let stages = self.stages.len();
        self.batch(now, false, 0..stages, |stage, cx| {
            stage.handle_timeout(now, cx)
        });
        // Every interceptor was called and handed on what it had.
        self.state.flush_pending = false;
        Ok(())
    }

    /// The earliest deadline of the interceptors, and at once (the instant it was made) while a
    /// packet the read leg made waits to be taken from the write leg. What a write put there is
    /// not counted: a driver takes the write leg's packets after writing.
    pub fn poll_timeout(&mut self) -> Option<Instant> {
        let waiting = self.state.read_made_due;
        self.stages
            .iter_mut()
            .filter_map(|stage| stage.poll_timeout())
            .chain(waiting)
            .min()
    }

    /// Closes every interceptor and walks what they hand on (an RTCP BYE). A chain that was
    /// never handed anything has nothing to say and closes nothing.
    pub fn close(&mut self) -> Result<(), Error> {
        if let Some(now) = self.state.last_now {
            let stages = self.stages.len();
            self.batch(now, false, 0..stages, |stage, cx| stage.close(cx));
        }
        Ok(())
    }

    /// A local stream this endpoint now sends: bound on every interceptor.
    pub fn bind_local_stream(&mut self, info: &StreamInfo) {
        for stage in self.stages.iter_mut() {
            stage.bind_local_stream(info);
        }
        self.bound();
    }

    /// A local stream this endpoint no longer sends.
    pub fn unbind_local_stream(&mut self, info: &StreamInfo) {
        for stage in self.stages.iter_mut() {
            stage.unbind_local_stream(info);
        }
        self.bound();
    }

    /// A local stream moving to another RTP session: it leaves every interceptor without
    /// ending.
    pub fn move_local_stream_out(&mut self, info: &StreamInfo) {
        for stage in self.stages.iter_mut() {
            stage.move_local_stream_out(info);
        }
        self.bound();
    }

    /// A remote stream this endpoint now receives.
    pub fn bind_remote_stream(&mut self, info: &StreamInfo) {
        for stage in self.stages.iter_mut() {
            stage.bind_remote_stream(info);
        }
        self.bound();
    }

    /// A remote stream this endpoint no longer receives.
    pub fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        for stage in self.stages.iter_mut() {
            stage.unbind_remote_stream(info);
        }
        self.bound();
    }

    /// A box for an RTP packet to hand in, from the chain's kept boxes.
    pub fn alloc_rtp(&mut self, now: Instant, rtp: rtp::Packet) -> PacketBox<RtpPacket> {
        self.state.out.rtp_pool.alloc(RtpPacket::new(now, rtp))
    }

    /// A box for a compound RTCP packet to hand in, from the chain's kept boxes.
    pub fn alloc_rtcp(
        &mut self,
        now: Instant,
        packets: Vec<Box<dyn rtcp::Packet>>,
    ) -> PacketBox<RtcpCompound> {
        self.state
            .out
            .rtcp_pool
            .alloc(RtcpCompound::new(now, packets))
    }

    /// Gives a packet's box back to the chain, for the next packet.
    pub fn recycle(&mut self, packet: ChainOut) {
        match packet {
            ChainOut::Rtp(packet) => {
                let now = packet.now;
                self.state
                    .out
                    .rtp_pool
                    .recycle(packet, RtpPacket::blank(now));
            }
            ChainOut::Rtcp(packet) => {
                let now = packet.now;
                self.state
                    .out
                    .rtcp_pool
                    .recycle(packet, RtcpCompound::blank(now));
            }
        }
    }

    /// Whether nothing waits to be taken from the read leg and nothing can appear there
    /// without a call: every interceptor's output comes from what the chain hands it.
    fn read_quiet(&self) -> bool {
        self.state.read_outs.is_empty()
            && self.state.out.events.is_empty()
            && self.routes.external.is_empty()
            && !self.state.flush_pending
    }

    /// As `read_quiet`, for the write leg.
    fn write_quiet(&self) -> bool {
        self.state.write_outs.is_empty()
            && self.state.write_controls.is_empty()
            && self.routes.external.is_empty()
            && !self.state.flush_pending
    }

    /// The interceptor at `index` (wire-most is 0), which is not per-session.
    pub(crate) fn stage(&self, index: usize) -> &I {
        match &self.stages[index] {
            Stage::Single(stage) => stage,
            Stage::PerSession(_) => panic!("stage {index} is per-session"),
        }
    }

    /// The interceptor at `index` (wire-most is 0), which is not per-session.
    pub(crate) fn stage_mut(&mut self, index: usize) -> &mut I {
        match &mut self.stages[index] {
            Stage::Single(stage) => stage,
            Stage::PerSession(_) => panic!("stage {index} is per-session"),
        }
    }

    /// The per-session stage at `index` (wire-most is 0).
    #[cfg(test)]
    pub(crate) fn per_session(&self, index: usize) -> &PerSession {
        match &self.stages[index] {
            Stage::PerSession(stage) => stage,
            Stage::Single(_) => panic!("stage {index} is not per-session"),
        }
    }
}

/// The chain's 0.6 interface: a `TaggedPacket` handed in is boxed and walked at once; one
/// handed out is unboxed.
impl<I: Interceptor> sansio::Protocol<TaggedPacket, TaggedPacket, ()> for Chain<I> {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        let now = msg.now;
        let item = self.state.out.boxed(msg);
        self.enter(Leg::Read, item, now);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        let packet = self.poll_read_packet()?;
        Some(self.state.out.unbox(packet))
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        let now = msg.now;
        let item = self.state.out.boxed(msg);
        self.enter(Leg::Write, item, now);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        let packet = self.poll_write_packet()?;
        Some(self.state.out.unbox(packet))
    }

    fn handle_timeout(&mut self, now: Self::Time) -> Result<(), Self::Error> {
        Chain::handle_timeout(self, now)
    }

    fn poll_timeout(&mut self) -> Option<Self::Time> {
        Chain::poll_timeout(self)
    }

    fn close(&mut self) -> Result<(), Self::Error> {
        Chain::close(self)
    }
}

impl<I: Interceptor> LegacyInterceptor for Chain<I> {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        Chain::bind_local_stream(self, info)
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        Chain::unbind_local_stream(self, info)
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        Chain::move_local_stream_out(self, info)
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        Chain::bind_remote_stream(self, info)
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        Chain::unbind_remote_stream(self, info)
    }
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        Chain::handle_control(self, leg, msg)
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        Chain::poll_control(self, leg)
    }
    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        Chain::poll_event(self)
    }
    /// Whether no interceptor in it has external input.
    fn idle_until_called(&self) -> bool {
        self.routes.external.is_empty()
    }
    fn read_quiescent(&self) -> bool {
        self.read_quiet()
    }
    fn write_quiescent(&self) -> bool {
        self.write_quiet()
    }
}

/// One interceptor driven alone, through the 0.6 interface: a chain of one, which hands what
/// the interceptor lets through or emits out of its ends. For tests written against 0.6 that
/// drive one interceptor by hand (`handle_write`, then `poll_write`), and for a 0.7 interceptor
/// that has to sit where a 0.6 one is expected (as the `#[next]` of a derived interceptor). It dereferences to the interceptor.
///
/// A control message handed in comes out of the end of its leg like a packet: read it with
/// [`poll_control`](Self::poll_control) (or [`poll_chain_event`](Self::poll_chain_event) on the
/// read leg); [`handle_control`](Self::handle_control) returns `None`.
pub struct Solo<I: Interceptor> {
    chain: Chain<I>,
}

impl<I: Interceptor> Solo<I> {
    /// Drives `interceptor` alone.
    pub fn new(interceptor: I) -> Self {
        Self {
            chain: Chain::new(vec![interceptor]),
        }
    }

    /// The interceptor, taking ownership.
    pub fn into_inner(self) -> I {
        match self.chain.stages.into_iter().next() {
            Some(Stage::Single(stage)) => stage,
            _ => unreachable!("a Solo holds one interceptor"),
        }
    }

    /// The chain of one it is driven in.
    pub fn chain(&mut self) -> &mut Chain<I> {
        &mut self.chain
    }

    /// See [`Chain::handle_control`].
    pub fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        self.chain.handle_control(leg, msg)
    }

    /// See [`Chain::poll_control`].
    pub fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        self.chain.poll_control(leg)
    }

    /// See [`Chain::poll_event`].
    pub fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        self.chain.poll_event()
    }

    /// See [`Chain::handle_timeout`].
    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.chain.handle_timeout(now)
    }

    /// See [`Chain::poll_timeout`].
    pub fn poll_timeout(&mut self) -> Option<Instant> {
        self.chain.poll_timeout()
    }

    /// See [`Chain::close`].
    pub fn close(&mut self) -> Result<(), Error> {
        self.chain.close()
    }

    /// See [`Chain::bind_local_stream`].
    pub fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.chain.bind_local_stream(info)
    }

    /// See [`Chain::unbind_local_stream`].
    pub fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.chain.unbind_local_stream(info)
    }

    /// See [`Chain::move_local_stream_out`].
    pub fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.chain.move_local_stream_out(info)
    }

    /// See [`Chain::bind_remote_stream`].
    pub fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.chain.bind_remote_stream(info)
    }

    /// See [`Chain::unbind_remote_stream`].
    pub fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.chain.unbind_remote_stream(info)
    }
}

impl<I: Interceptor> std::ops::Deref for Solo<I> {
    type Target = I;
    fn deref(&self) -> &I {
        self.chain.stage(0)
    }
}

impl<I: Interceptor> std::ops::DerefMut for Solo<I> {
    fn deref_mut(&mut self) -> &mut I {
        self.chain.stage_mut(0)
    }
}

impl<I: Interceptor> sansio::Protocol<TaggedPacket, TaggedPacket, ()> for Solo<I> {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.chain.handle_read(msg)
    }
    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.chain.poll_read()
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.chain.handle_write(msg)
    }
    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.chain.poll_write()
    }
    fn handle_timeout(&mut self, now: Self::Time) -> Result<(), Self::Error> {
        self.chain.handle_timeout(now)
    }
    fn poll_timeout(&mut self) -> Option<Self::Time> {
        self.chain.poll_timeout()
    }
    fn close(&mut self) -> Result<(), Self::Error> {
        self.chain.close()
    }
}

impl<I: Interceptor> LegacyInterceptor for Solo<I> {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.chain.bind_local_stream(info)
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.chain.unbind_local_stream(info)
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.chain.move_local_stream_out(info)
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.chain.bind_remote_stream(info)
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.chain.unbind_remote_stream(info)
    }
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        self.chain.handle_control(leg, msg)
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        self.chain.poll_control(leg)
    }
    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        self.chain.poll_event()
    }
    fn idle_until_called(&self) -> bool {
        self.chain.routes.external.is_empty()
    }
    fn read_quiescent(&self) -> bool {
        self.chain.read_quiet()
    }
    fn write_quiescent(&self) -> bool {
        self.chain.write_quiet()
    }
}

#[cfg(test)]
mod chain_tests;
