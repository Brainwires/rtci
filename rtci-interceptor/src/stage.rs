//! The interceptor interface since 0.7: a visitor over packets boxed once.
//!
//! A chain hands each interested interceptor a [`Pass`]: a `&mut` borrow of the packet's box. The
//! interceptor reads or edits the packet in place and returns, and the packet goes on to the next
//! one; or it [takes](Pass::take) the box to hold it (a pacer, a jitter buffer) or
//! [discards](Pass::discard) it. What an interceptor makes (a retransmission, a report, a control
//! message) it hands to the [`Context`], which puts it on the chain's work queue at the
//! interceptor's place, so it still passes every interceptor between there and the wire or the
//! application. See [`Interceptor`] and the chain's documentation for the walk.

use crate::control::{ChainEvent, ControlMsg, Leg, SessionId};
use crate::packet::{AttributedPacket, Packet, PacketMeta, TaggedPacket};
use crate::stream_info::StreamInfo;
use shared::TransportContext;
use std::time::Instant;

/// An RTP packet on its way through the chain.
///
/// It is boxed once, in a [`PacketBox`], when it enters the chain (or when an interceptor makes
/// it), and every interceptor reads it through that box: it is not moved again until it leaves.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RtpPacket {
    /// When it arrived, was written or was released: the time an interceptor acts at.
    pub now: Instant,
    /// Where it came from or goes to.
    pub transport: TransportContext,
    /// The packet: header and payload.
    pub rtp: rtp::Packet,
    /// What the interceptors know about it.
    pub meta: PacketMeta,
}

impl RtpPacket {
    /// `rtp`, at `now`, with nothing known about it and the default transport.
    pub fn new(now: Instant, rtp: rtp::Packet) -> Self {
        Self {
            now,
            transport: TransportContext::default(),
            rtp,
            meta: PacketMeta::new(),
        }
    }
}

/// A compound RTCP packet on its way through the chain, boxed once as an [`RtpPacket`] is.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RtcpCompound {
    /// When it arrived or was written.
    pub now: Instant,
    /// Where it came from or goes to.
    pub transport: TransportContext,
    /// The RTCP packets of the compound packet, in order.
    pub packets: Vec<Box<dyn rtcp::Packet>>,
    /// What the interceptors know about it.
    pub meta: PacketMeta,
}

impl RtcpCompound {
    /// `packets`, at `now`, with nothing known about them and the default transport.
    pub fn new(now: Instant, packets: Vec<Box<dyn rtcp::Packet>>) -> Self {
        Self {
            now,
            transport: TransportContext::default(),
            packets,
            meta: PacketMeta::new(),
        }
    }
}

/// A packet's box. A chain keeps the boxes of the packets that left it and gives them to the
/// next packets ([`Context::alloc_rtp`], [`Chain::recycle`](crate::Chain::recycle)), so a
/// packet in steady state costs no allocation for its box.
#[derive(Debug, Clone)]
pub struct PacketBox<T>(Box<T>);

impl<T> PacketBox<T> {
    /// A new box holding `value` (an allocation; [`Context::alloc_rtp`] reuses one).
    pub fn new(value: T) -> Self {
        Self(Box::new(value))
    }

    /// What the box holds.
    pub fn into_inner(self) -> T {
        *self.0
    }
}

impl<T> std::ops::Deref for PacketBox<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for PacketBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// Where a packet sits while one interceptor visits it: the packet, and the box it was
/// discarded in, for the chain to keep.
pub(crate) struct Slot<T> {
    pub(crate) packet: Option<PacketBox<T>>,
    pub(crate) spent: Option<PacketBox<T>>,
}

impl<T> Slot<T> {
    pub(crate) fn full(packet: PacketBox<T>) -> Self {
        Self {
            packet: Some(packet),
            spent: None,
        }
    }
}

const HELD: &str = "a Pass holds its packet until it is taken or discarded";

/// A packet an interceptor is visiting: read or edit it through `Deref` / `DerefMut`, and when
/// the method returns it goes on to the next interceptor. [`take`](Self::take) keeps it here (to
/// emit later, or never); [`discard`](Self::discard) ends it.
pub struct Pass<'a, T> {
    slot: &'a mut Slot<T>,
}

impl<'a, T> Pass<'a, T> {
    pub(crate) fn new(slot: &'a mut Slot<T>) -> Self {
        debug_assert!(slot.packet.is_some());
        Self { slot }
    }

    /// Takes the packet: it does not go on. Hand it on later with the context's `emit_*`, or
    /// drop it.
    pub fn take(self) -> PacketBox<T> {
        self.slot.packet.take().expect(HELD)
    }

    /// Ends the packet here; the chain keeps its box for another.
    pub fn discard(self) {
        self.slot.spent = self.slot.packet.take();
    }

    /// The slot, for the adapter that hands the packet to a 0.6 interceptor and puts what it
    /// hands back in its place.
    pub(crate) fn slot(&mut self) -> &mut Slot<T> {
        self.slot
    }
}

impl<T> std::ops::Deref for Pass<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.slot.packet.as_deref().expect(HELD)
    }
}

impl<T> std::ops::DerefMut for Pass<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.slot.packet.as_deref_mut().expect(HELD)
    }
}

/// A control message an interceptor is visiting, as [`Pass`] is for a packet: read or change
/// it in place and it goes on; [`take`](Self::take) or [`discard`](Self::discard) it to keep it
/// here.
pub struct ControlPass<'a> {
    slot: &'a mut Option<ControlMsg>,
}

impl<'a> ControlPass<'a> {
    pub(crate) fn new(slot: &'a mut Option<ControlMsg>) -> Self {
        debug_assert!(slot.is_some());
        Self { slot }
    }

    /// Takes the message: it does not go on.
    pub fn take(self) -> ControlMsg {
        self.slot.take().expect(HELD)
    }

    /// Ends the message here.
    pub fn discard(self) {
        *self.slot = None;
    }

    pub(crate) fn slot(&mut self) -> &mut Option<ControlMsg> {
        self.slot
    }
}

impl std::ops::Deref for ControlPass<'_> {
    type Target = ControlMsg;
    fn deref(&self) -> &ControlMsg {
        self.slot.as_ref().expect(HELD)
    }
}

impl std::ops::DerefMut for ControlPass<'_> {
    fn deref_mut(&mut self) -> &mut ControlMsg {
        self.slot.as_mut().expect(HELD)
    }
}

/// What an interceptor wants to be handed: RTP, RTCP and control messages, per leg, and
/// whether it has input of its own ([`Interceptor::external_input`]). A chain asks once, when
/// it is built, and visits an interceptor with nothing else: a packet passes an interceptor
/// that is not interested in it without a call.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Interest(u16);

impl Interest {
    /// Nothing.
    pub const NONE: Self = Self(0);
    /// RTP on the read leg.
    pub const READ_RTP: Self = Self(1 << 0);
    /// RTP on the write leg.
    pub const WRITE_RTP: Self = Self(1 << 1);
    /// RTCP on the read leg.
    pub const READ_RTCP: Self = Self(1 << 2);
    /// RTCP on the write leg.
    pub const WRITE_RTCP: Self = Self(1 << 3);
    /// Control messages on the read leg.
    pub const READ_CONTROL: Self = Self(1 << 4);
    /// Control messages on the write leg.
    pub const WRITE_CONTROL: Self = Self(1 << 5);
    /// Input from outside the chain (a handle, a channel): the chain calls
    /// [`Interceptor::external_input`] whenever it is asked for output and has none.
    pub const EXTERNAL: Self = Self(1 << 6);

    /// RTP on both legs.
    pub const RTP: Self = Self(Self::READ_RTP.0 | Self::WRITE_RTP.0);
    /// RTCP on both legs.
    pub const RTCP: Self = Self(Self::READ_RTCP.0 | Self::WRITE_RTCP.0);
    /// Control messages on both legs.
    pub const CONTROL: Self = Self(Self::READ_CONTROL.0 | Self::WRITE_CONTROL.0);
    /// Everything on the read leg.
    pub const READ: Self = Self(Self::READ_RTP.0 | Self::READ_RTCP.0 | Self::READ_CONTROL.0);
    /// Everything on the write leg.
    pub const WRITE: Self = Self(Self::WRITE_RTP.0 | Self::WRITE_RTCP.0 | Self::WRITE_CONTROL.0);
    /// Every packet and control message on both legs (not [`EXTERNAL`](Self::EXTERNAL)): the
    /// default.
    pub const ALL: Self = Self(Self::READ.0 | Self::WRITE.0);

    /// Whether every interest of `other` is in this one.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether this holds nothing.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Both.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for Interest {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl std::ops::BitOrAssign for Interest {
    fn bitor_assign(&mut self, other: Self) {
        *self = self.union(other);
    }
}

impl std::fmt::Debug for Interest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMES: [(Interest, &str); 7] = [
            (Interest::READ_RTP, "READ_RTP"),
            (Interest::WRITE_RTP, "WRITE_RTP"),
            (Interest::READ_RTCP, "READ_RTCP"),
            (Interest::WRITE_RTCP, "WRITE_RTCP"),
            (Interest::READ_CONTROL, "READ_CONTROL"),
            (Interest::WRITE_CONTROL, "WRITE_CONTROL"),
            (Interest::EXTERNAL, "EXTERNAL"),
        ];
        let mut set = f.debug_set();
        for (interest, name) in NAMES {
            if self.contains(interest) {
                set.entry(&format_args!("{name}"));
            }
        }
        set.finish()
    }
}

/// A control message on the chain's work queue, boxed (from boxes the chain keeps) so that an
/// item of the queue is a pointer whatever it holds: a packet's walk moves it several times.
pub(crate) type ControlBox = Box<Option<ControlMsg>>;

/// Keeps an emptied control message box in `pool` for the next (a chain's
/// [`Emissions::control_pool`], borrowed beside its other lists).
pub(crate) fn keep_control_in(pool: &mut Vec<ControlBox>, mut slot: ControlBox) {
    if pool.len() < POOL_LIMIT {
        *slot = None;
        pool.push(slot);
    }
}

/// What travels a chain's work queue.
pub(crate) enum Item {
    Rtp(PacketBox<RtpPacket>),
    Rtcp(PacketBox<RtcpCompound>),
    Control(ControlBox),
}

/// One item on its way along `leg`. On the read leg, `bound` is the first interceptor it is
/// still to pass; on the write leg, it passes the interceptors below `bound`.
pub(crate) struct Work {
    pub(crate) leg: Leg,
    pub(crate) bound: usize,
    pub(crate) item: Item,
}

/// The boxes a chain keeps for the next packets.
pub(crate) struct PacketPool<T> {
    free: Vec<PacketBox<T>>,
}

/// How many free boxes of each kind a chain keeps: a burst beyond it frees what it does not
/// need again.
const POOL_LIMIT: usize = 256;

impl<T> Default for PacketPool<T> {
    fn default() -> Self {
        Self { free: Vec::new() }
    }
}

impl<T> PacketPool<T> {
    /// A box holding `value`: a kept one when there is one.
    pub(crate) fn alloc(&mut self, value: T) -> PacketBox<T> {
        match self.free.pop() {
            Some(mut packet) => {
                *packet = value;
                packet
            }
            None => PacketBox::new(value),
        }
    }

    /// How many boxes are kept.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.free.len()
    }

    /// Keeps `packet`'s box, its content dropped now (the payload's buffer is not held).
    /// Keeps `packet`'s box, which holds nothing the pool must drop (its content was taken).
    pub(crate) fn keep(&mut self, packet: PacketBox<T>) {
        if self.free.len() < POOL_LIMIT {
            self.free.push(packet);
        }
    }

    pub(crate) fn recycle(&mut self, mut packet: PacketBox<T>, blank: T) {
        if self.free.len() < POOL_LIMIT {
            *packet = blank;
            self.free.push(packet);
        }
    }
}

/// A packet kind a chain carries in a box.
pub(crate) trait Boxed: Sized + Send + Sync + 'static {
    /// The kind's index in a chain's routes.
    const KIND: usize;
    /// An empty packet of the kind, at `now`.
    fn blank(now: Instant) -> Self;
    fn now(&self) -> Instant;
    fn meta(&self) -> &PacketMeta;
    fn pool(out: &mut Emissions) -> &mut PacketPool<Self>;
    fn item(packet: PacketBox<Self>) -> Item;
    fn out(packet: PacketBox<Self>) -> crate::ChainOut;
    /// Visits `stage` with the packet on `leg`.
    fn visit<I: Interceptor + ?Sized>(
        stage: &mut I,
        leg: Leg,
        packet: Pass<'_, Self>,
        cx: &mut Context<'_>,
    );
    /// The packet as a 0.6 `TaggedPacket`, leaving the box blank.
    fn take_tagged(&mut self) -> TaggedPacket;
    /// Fills the box from `tagged` when it is a packet of this kind; hands it back otherwise.
    fn fill(&mut self, tagged: TaggedPacket) -> Option<TaggedPacket>;
}

impl Boxed for RtpPacket {
    const KIND: usize = 0;
    fn blank(now: Instant) -> Self {
        Self::new(now, rtp::Packet::default())
    }
    fn now(&self) -> Instant {
        self.now
    }
    fn meta(&self) -> &PacketMeta {
        &self.meta
    }
    fn pool(out: &mut Emissions) -> &mut PacketPool<Self> {
        &mut out.rtp_pool
    }
    fn item(packet: PacketBox<Self>) -> Item {
        Item::Rtp(packet)
    }
    fn out(packet: PacketBox<Self>) -> crate::ChainOut {
        crate::ChainOut::Rtp(packet)
    }
    fn visit<I: Interceptor + ?Sized>(
        stage: &mut I,
        leg: Leg,
        packet: Pass<'_, Self>,
        cx: &mut Context<'_>,
    ) {
        match leg {
            Leg::Read => stage.read_rtp(packet, cx),
            Leg::Write => stage.write_rtp(packet, cx),
        }
    }
    fn take_tagged(&mut self) -> TaggedPacket {
        TaggedPacket {
            now: self.now,
            transport: std::mem::take(&mut self.transport),
            message: AttributedPacket {
                meta: std::mem::take(&mut self.meta),
                packet: Packet::Rtp(std::mem::take(&mut self.rtp)),
            },
        }
    }
    fn fill(&mut self, tagged: TaggedPacket) -> Option<TaggedPacket> {
        match tagged.message.packet {
            Packet::Rtp(rtp) => {
                self.now = tagged.now;
                self.transport = tagged.transport;
                self.rtp = rtp;
                self.meta = tagged.message.meta;
                None
            }
            packet => Some(TaggedPacket {
                now: tagged.now,
                transport: tagged.transport,
                message: AttributedPacket {
                    meta: tagged.message.meta,
                    packet,
                },
            }),
        }
    }
}

impl Boxed for RtcpCompound {
    const KIND: usize = 1;
    fn blank(now: Instant) -> Self {
        Self::new(now, Vec::new())
    }
    fn now(&self) -> Instant {
        self.now
    }
    fn meta(&self) -> &PacketMeta {
        &self.meta
    }
    fn pool(out: &mut Emissions) -> &mut PacketPool<Self> {
        &mut out.rtcp_pool
    }
    fn item(packet: PacketBox<Self>) -> Item {
        Item::Rtcp(packet)
    }
    fn out(packet: PacketBox<Self>) -> crate::ChainOut {
        crate::ChainOut::Rtcp(packet)
    }
    fn visit<I: Interceptor + ?Sized>(
        stage: &mut I,
        leg: Leg,
        packet: Pass<'_, Self>,
        cx: &mut Context<'_>,
    ) {
        match leg {
            Leg::Read => stage.read_rtcp(packet, cx),
            Leg::Write => stage.write_rtcp(packet, cx),
        }
    }
    fn take_tagged(&mut self) -> TaggedPacket {
        TaggedPacket {
            now: self.now,
            transport: std::mem::take(&mut self.transport),
            message: AttributedPacket {
                meta: std::mem::take(&mut self.meta),
                packet: Packet::Rtcp(std::mem::take(&mut self.packets)),
            },
        }
    }
    fn fill(&mut self, tagged: TaggedPacket) -> Option<TaggedPacket> {
        match tagged.message.packet {
            Packet::Rtcp(packets) => {
                self.now = tagged.now;
                self.transport = tagged.transport;
                self.packets = packets;
                self.meta = tagged.message.meta;
                None
            }
            packet => Some(TaggedPacket {
                now: tagged.now,
                transport: tagged.transport,
                message: AttributedPacket {
                    meta: tagged.message.meta,
                    packet,
                },
            }),
        }
    }
}

/// What the interceptors of one chain hand to it while they are called: the boxes kept for
/// new packets, what they emit, and the events for the application.
#[derive(Default)]
pub(crate) struct Emissions {
    pub(crate) rtp_pool: PacketPool<RtpPacket>,
    pub(crate) rtcp_pool: PacketPool<RtcpCompound>,
    /// Emitted in order, to run after the item visited finished its walk.
    pub(crate) emitted: Vec<Work>,
    /// Emitted ahead, to run before the item visited goes on.
    pub(crate) ahead: Vec<Work>,
    /// Events for the application, in order.
    pub(crate) events: std::collections::VecDeque<ChainEvent>,
    /// The interceptors to call back (`external_input`) once the work queue is empty.
    pub(crate) deferred: Vec<usize>,
    /// Boxes for control messages on the work queue, kept empty for the next.
    pub(crate) control_pool: Vec<ControlBox>,
}

impl Emissions {
    /// How many RTP boxes are kept.
    #[cfg(test)]
    pub(crate) fn rtp_pool_len(&self) -> usize {
        self.rtp_pool.len()
    }

    /// A TaggedPacket as a boxed item (an allocation only when no box is kept).
    pub(crate) fn boxed(&mut self, tagged: TaggedPacket) -> Item {
        let now = tagged.now;
        match tagged.message.packet {
            Packet::Rtp(rtp) => {
                let mut packet = self.rtp_pool.alloc(RtpPacket::new(now, rtp));
                packet.transport = tagged.transport;
                packet.meta = tagged.message.meta;
                Item::Rtp(packet)
            }
            Packet::Rtcp(packets) => {
                let mut packet = self.rtcp_pool.alloc(RtcpCompound::new(now, packets));
                packet.transport = tagged.transport;
                packet.meta = tagged.message.meta;
                Item::Rtcp(packet)
            }
        }
    }

    /// `msg` as an item of the work queue, in a kept box when there is one.
    pub(crate) fn control_item(&mut self, msg: ControlMsg) -> Item {
        match self.control_pool.pop() {
            Some(mut slot) => {
                *slot = Some(msg);
                Item::Control(slot)
            }
            None => Item::Control(Box::new(Some(msg))),
        }
    }

    /// Keeps an emptied control message box for the next.
    pub(crate) fn keep_control(&mut self, slot: ControlBox) {
        keep_control_in(&mut self.control_pool, slot);
    }

    /// `item` as a TaggedPacket, its box kept.
    pub(crate) fn unbox(&mut self, out: crate::ChainOut) -> TaggedPacket {
        match out {
            // Taking the packet out leaves the box blank: it is kept as it is.
            crate::ChainOut::Rtp(mut packet) => {
                let tagged = packet.take_tagged();
                self.rtp_pool.keep(packet);
                tagged
            }
            crate::ChainOut::Rtcp(mut packet) => {
                let tagged = packet.take_tagged();
                self.rtcp_pool.keep(packet);
                tagged
            }
        }
    }
}

/// What an interceptor is handed with each call: the time, the RTP session of what it visits,
/// boxes for packets it makes, and the ways to hand them (and control messages and events) on.
///
/// # Where emitted items go
///
/// Everything emitted starts at the emitting interceptor's place and passes every interceptor
/// still ahead of it on its leg: a packet emitted on the write leg passes those between here
/// and the wire, one emitted on the read leg those between here and the application. A packet
/// for the other leg than the one being visited (a retransmission a NACK asks for) starts at
/// this interceptor's place on that leg.
///
/// # Order
///
/// The item being visited finishes its walk before anything emitted while visiting it starts;
/// emitted items then run in the order emitted. The `*_ahead` variants run an item first, before
/// the visited one goes on: for an interceptor that has to hand something on ahead of the packet
/// that caused it (a target bit rate ahead of the feedback packet that moved it).
pub struct Context<'a> {
    pub(crate) now: Instant,
    pub(crate) stage: usize,
    pub(crate) session: Option<SessionId>,
    pub(crate) out: &'a mut Emissions,
}

impl<'a> Context<'a> {
    pub(crate) fn new(
        now: Instant,
        stage: usize,
        session: Option<SessionId>,
        out: &'a mut Emissions,
    ) -> Self {
        Self {
            now,
            stage,
            session,
            out,
        }
    }

    /// The time of the call: the instant of the packet or control message visited, or the
    /// instant handed to `handle_timeout`.
    pub fn now(&self) -> Instant {
        self.now
    }

    /// The RTP session of the packet or control message visited, when it has one.
    pub fn session(&self) -> Option<SessionId> {
        self.session
    }

    /// A box for an RTP packet this interceptor makes, at [`now`](Self::now), from the chain's
    /// kept boxes.
    pub fn alloc_rtp(&mut self, rtp: rtp::Packet) -> PacketBox<RtpPacket> {
        self.out.rtp_pool.alloc(RtpPacket::new(self.now, rtp))
    }

    /// A box for a compound RTCP packet this interceptor makes, at [`now`](Self::now).
    pub fn alloc_rtcp(&mut self, packets: Vec<Box<dyn rtcp::Packet>>) -> PacketBox<RtcpCompound> {
        self.out
            .rtcp_pool
            .alloc(RtcpCompound::new(self.now, packets))
    }

    /// Gives back the box of an RTP packet this interceptor took and does not hand on.
    pub fn recycle_rtp(&mut self, packet: PacketBox<RtpPacket>) {
        let now = packet.now;
        self.out.rtp_pool.recycle(packet, RtpPacket::blank(now));
    }

    /// Gives back the box of a compound RTCP packet this interceptor took and does not hand on.
    pub fn recycle_rtcp(&mut self, packet: PacketBox<RtcpCompound>) {
        let now = packet.now;
        self.out.rtcp_pool.recycle(packet, RtcpCompound::blank(now));
    }

    pub(crate) fn work(&self, leg: Leg, item: Item) -> Work {
        let bound = match leg {
            Leg::Read => self.stage + 1,
            Leg::Write => self.stage,
        };
        Work { leg, bound, item }
    }

    /// Emits `item` along `leg`, behind the item visited.
    pub(crate) fn emit(&mut self, leg: Leg, item: Item) {
        let work = self.work(leg, item);
        self.out.emitted.push(work);
    }

    /// Emits `item` along `leg`, ahead of the item visited.
    pub(crate) fn emit_ahead(&mut self, leg: Leg, item: Item) {
        let work = self.work(leg, item);
        self.out.ahead.push(work);
    }

    /// Hands an RTP packet on toward the application.
    pub fn emit_read_rtp(&mut self, packet: PacketBox<RtpPacket>) {
        self.emit(Leg::Read, Item::Rtp(packet));
    }

    /// Hands an RTP packet on toward the wire.
    pub fn emit_write_rtp(&mut self, packet: PacketBox<RtpPacket>) {
        self.emit(Leg::Write, Item::Rtp(packet));
    }

    /// Hands a compound RTCP packet on toward the application.
    pub fn emit_read_rtcp(&mut self, packet: PacketBox<RtcpCompound>) {
        self.emit(Leg::Read, Item::Rtcp(packet));
    }

    /// Hands a compound RTCP packet on toward the wire.
    pub fn emit_write_rtcp(&mut self, packet: PacketBox<RtcpCompound>) {
        self.emit(Leg::Write, Item::Rtcp(packet));
    }

    /// Hands a control message on along `leg`.
    pub fn emit_control(&mut self, leg: Leg, msg: ControlMsg) {
        let item = self.out.control_item(msg);
        self.emit(leg, item);
    }

    /// As [`emit_read_rtp`](Self::emit_read_rtp), ahead of the item visited.
    pub fn emit_read_rtp_ahead(&mut self, packet: PacketBox<RtpPacket>) {
        self.emit_ahead(Leg::Read, Item::Rtp(packet));
    }

    /// As [`emit_write_rtp`](Self::emit_write_rtp), ahead of the item visited.
    pub fn emit_write_rtp_ahead(&mut self, packet: PacketBox<RtpPacket>) {
        self.emit_ahead(Leg::Write, Item::Rtp(packet));
    }

    /// As [`emit_read_rtcp`](Self::emit_read_rtcp), ahead of the item visited.
    pub fn emit_read_rtcp_ahead(&mut self, packet: PacketBox<RtcpCompound>) {
        self.emit_ahead(Leg::Read, Item::Rtcp(packet));
    }

    /// As [`emit_write_rtcp`](Self::emit_write_rtcp), ahead of the item visited.
    pub fn emit_write_rtcp_ahead(&mut self, packet: PacketBox<RtcpCompound>) {
        self.emit_ahead(Leg::Write, Item::Rtcp(packet));
    }

    /// As [`emit_control`](Self::emit_control), ahead of the item visited.
    pub fn emit_control_ahead(&mut self, leg: Leg, msg: ControlMsg) {
        let item = self.out.control_item(msg);
        self.emit_ahead(leg, item);
    }

    /// Hands the application an event at once, past the interceptors still ahead on the read
    /// leg. A control message emitted on the read leg leaves the chain as an event too, after
    /// passing them.
    pub fn event(&mut self, event: ChainEvent) {
        self.out.events.push_back(event);
    }

    /// Asks the chain to call this interceptor's `external_input` once the work queue is
    /// empty: for a 0.6 interceptor, which the 0.6 chain asked for its output only after it had
    /// been handed everything of a pass.
    pub(crate) fn defer(&mut self) {
        self.out.deferred.push(self.stage);
    }

    /// Emits a 0.6 packet along `leg`, boxed.
    pub(crate) fn emit_tagged(&mut self, leg: Leg, tagged: TaggedPacket, ahead: bool) {
        let item = self.out.boxed(tagged);
        if ahead {
            self.emit_ahead(leg, item);
        } else {
            self.emit(leg, item);
        }
    }
}

/// One interceptor of packet processing: a visitor the chain calls with each packet and control
/// message it is interested in ([`interest`](Self::interest)).
///
/// Every method has a default, so an interceptor implements only what it needs. The default
/// for a packet or a control message is to let it go on: a counter of outgoing RTP is
///
/// ```
/// use rtci_interceptor::{Context, Interceptor, Interest, Pass, RtpPacket};
///
/// #[derive(Default)]
/// struct Counter { sent: u64 }
///
/// impl Interceptor for Counter {
///     fn interest(&self) -> Interest { Interest::WRITE_RTP }
///     fn write_rtp(&mut self, _packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {
///         self.sent += 1;
///     }
/// }
/// ```
///
/// # The contract
///
/// | To | Do |
/// |---|---|
/// | pass a packet on | nothing: return |
/// | change it | change it through the [`Pass`] |
/// | drop it | [`Pass::discard`] |
/// | delay it | [`Pass::take`], and hand it on later with `cx.emit_*` (from `handle_timeout`, say) |
/// | make one | `cx.alloc_rtp` / `cx.alloc_rtcp`, then `cx.emit_*` |
/// | act on a timer | `handle_timeout`, and report the deadline from `poll_timeout` |
/// | read a control message | [`control`](Self::control); it goes on unless taken |
/// | send a control message | `cx.emit_control` |
///
/// # What you emit continues
///
/// A packet emitted on the write leg passes every interceptor between this one and the wire,
/// and one emitted on the read leg every interceptor between this one and the application:
/// nothing can bypass an interceptor by being made past it. That is why a retransmission is
/// still paced, numbered and recorded.
///
/// # Direction
///
/// Read walks the chain from the wire to the application, write walks it back, so one ordering
/// serves both: the first interceptor is closest to the network in both directions.
pub trait Interceptor: Send + Sync {
    /// What this interceptor is to be handed. Asked once, when the chain is built. Everything
    /// but [`Interest::EXTERNAL`] by default.
    fn interest(&self) -> Interest {
        Interest::ALL
    }

    /// An RTP packet on its way to the application.
    fn read_rtp(&mut self, _packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {}

    /// An RTP packet on its way to the wire.
    fn write_rtp(&mut self, _packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {}

    /// A compound RTCP packet on its way to the application.
    fn read_rtcp(&mut self, _packet: Pass<'_, RtcpCompound>, _cx: &mut Context<'_>) {}

    /// A compound RTCP packet on its way to the wire.
    fn write_rtcp(&mut self, _packet: Pass<'_, RtcpCompound>, _cx: &mut Context<'_>) {}

    /// A control message travelling `leg` ([`ControlMsg`], see [`Control`](crate::Control)).
    /// It goes on as it is after the call, or as changed through the [`ControlPass`], unless
    /// taken.
    fn control(&mut self, _leg: Leg, _msg: ControlPass<'_>, _cx: &mut Context<'_>) {}

    /// The time is `now`: act on what is due.
    fn handle_timeout(&mut self, _now: Instant, _cx: &mut Context<'_>) {}

    /// When this interceptor next needs [`handle_timeout`](Self::handle_timeout).
    fn poll_timeout(&mut self) -> Option<Instant> {
        None
    }

    /// For an interceptor fed from outside the chain (a handle or a channel the application
    /// writes to), with [`Interest::EXTERNAL`]: hand on what arrived. The chain calls it
    /// whenever it is asked for output and has none, and every interceptor at the first poll after a
    /// stream was bound or unbound.
    fn external_input(&mut self, _cx: &mut Context<'_>) {}

    /// A local stream this endpoint now sends.
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}

    /// A local stream this endpoint no longer sends.
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}

    /// The local stream `info` moves to another RTP session (its m= section moved to another
    /// transport, as a bundling answer does): it leaves this one without ending, so nothing
    /// says it left (no RTCP BYE, RFC 3550 section 6.6). Unbinds it by default.
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.unbind_local_stream(info);
    }

    /// A remote stream this endpoint now receives.
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}

    /// A remote stream this endpoint no longer receives.
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}

    /// The chain closes: hand on what has to leave now (an RTCP BYE, say).
    fn close(&mut self, _cx: &mut Context<'_>) {}
}

impl<I: Interceptor + ?Sized> Interceptor for Box<I> {
    fn interest(&self) -> Interest {
        (**self).interest()
    }
    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        (**self).read_rtp(packet, cx)
    }
    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        (**self).write_rtp(packet, cx)
    }
    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        (**self).read_rtcp(packet, cx)
    }
    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        (**self).write_rtcp(packet, cx)
    }
    fn control(&mut self, leg: Leg, msg: ControlPass<'_>, cx: &mut Context<'_>) {
        (**self).control(leg, msg, cx)
    }
    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {
        (**self).handle_timeout(now, cx)
    }
    fn poll_timeout(&mut self) -> Option<Instant> {
        (**self).poll_timeout()
    }
    fn external_input(&mut self, cx: &mut Context<'_>) {
        (**self).external_input(cx)
    }
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        (**self).bind_local_stream(info)
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        (**self).unbind_local_stream(info)
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        (**self).move_local_stream_out(info)
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        (**self).bind_remote_stream(info)
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        (**self).unbind_remote_stream(info)
    }
    fn close(&mut self, cx: &mut Context<'_>) {
        (**self).close(cx)
    }
}

impl<I: Interceptor + ?Sized> Interceptor for &mut I {
    fn interest(&self) -> Interest {
        (**self).interest()
    }
    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        (**self).read_rtp(packet, cx)
    }
    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        (**self).write_rtp(packet, cx)
    }
    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        (**self).read_rtcp(packet, cx)
    }
    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        (**self).write_rtcp(packet, cx)
    }
    fn control(&mut self, leg: Leg, msg: ControlPass<'_>, cx: &mut Context<'_>) {
        (**self).control(leg, msg, cx)
    }
    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {
        (**self).handle_timeout(now, cx)
    }
    fn poll_timeout(&mut self) -> Option<Instant> {
        (**self).poll_timeout()
    }
    fn external_input(&mut self, cx: &mut Context<'_>) {
        (**self).external_input(cx)
    }
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        (**self).bind_local_stream(info)
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        (**self).unbind_local_stream(info)
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        (**self).move_local_stream_out(info)
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        (**self).bind_remote_stream(info)
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        (**self).unbind_remote_stream(info)
    }
    fn close(&mut self, cx: &mut Context<'_>) {
        (**self).close(cx)
    }
}

/// What [`Registry::with`](crate::Registry::with) takes: an [`Interceptor`], or one of the
/// crate's built-in interceptors not yet moved to it, which the chain drives through the 0.6
/// adapter. An application does not implement it; its own interceptors implement
/// [`Interceptor`] (or, written for 0.6, are wrapped in `compat::Legacy`).
pub trait IntoInterceptor {
    /// The interceptor, boxed for the chain.
    fn into_interceptor(self) -> Box<dyn Interceptor>;

    /// The interceptor as one session's instance of a per-session stage
    /// ([`Registry::with_per_session`](crate::Registry::with_per_session)).
    #[doc(hidden)]
    fn into_session_instance(self) -> crate::chain::per_session::SessionInstance
    where
        Self: Sized,
    {
        crate::chain::per_session::SessionInstance::native(self.into_interceptor())
    }
}

impl<I: Interceptor + 'static> IntoInterceptor for I {
    fn into_interceptor(self) -> Box<dyn Interceptor> {
        Box::new(self)
    }
}
