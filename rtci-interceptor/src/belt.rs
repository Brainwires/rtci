//! The 0.6 chain, kept for the tests: a flat list of 0.6 interceptors walked directionally over
//! a shared belt. `chain.rs`'s equivalence tests run the same interceptors through it and
//! through the 0.7 chain (each in `Legacy`) and compare what they saw.

use crate::TaggedPacket;
use crate::control::{ChainEvent, ControlMsg, Leg};
use crate::legacy::LegacyInterceptor as Interceptor;
use crate::stream_info::StreamInfo;
use sansio::Protocol;
use shared::error::Error;
use std::collections::VecDeque;
use std::time::Instant;

/// What travels the belt: a packet, or a control message of the control lane.
enum Item {
    Packet(TaggedPacket),
    Control(ControlMsg),
}

/// A flat list of interceptors, driven as one [`Protocol`].
///
/// The chain is the interceptor too; the interceptors are interceptors inside it.
///
/// # Control messages
///
/// A control message ([`ControlMsg`]) travels the belt among the packets. Each interceptor is
/// handed the belt's items in order, a control message through
/// [`Interceptor::handle_control`]; before it is, what the interceptor has ready on that leg
/// is taken off it, so the message goes on behind what came before it. What an interceptor
/// hands on is taken in turn: [`Interceptor::poll_control`], then `poll_read` /
/// `poll_write`, until both have nothing. An interceptor hands out a control message only
/// while no packet it queued before it waits (and a packet whatever waits before it), so what
/// it queued in one queue leaves in that order. A control
/// message that passes the last interceptor of the read leg is handed out from
/// [`Interceptor::poll_chain_event`]; one that passes the last of the write leg (the one
/// closest to the wire) leaves from [`Interceptor::poll_control`] for the write leg, for a
/// chain around this one, and is otherwise dropped by its driver: it was for the interceptors.
#[derive(Default)]
pub(crate) struct Belt {
    /// Ordered by distance from the wire: index 0 is closest to the network.
    interceptors: Vec<Box<dyn Interceptor>>,
    read_outs: VecDeque<TaggedPacket>,
    write_outs: VecDeque<TaggedPacket>,
    /// Control messages that passed every interceptor of the read leg.
    read_controls: VecDeque<ControlMsg>,
    /// Control messages that passed every interceptor of the write leg.
    write_controls: VecDeque<ControlMsg>,
    /// While packets the read leg made wait in `write_outs`: the earliest instant one of them
    /// was made, which `poll_timeout` reports (see `Belt::collect_read_writes`).
    read_made_due: Option<Instant>,
    /// Every interceptor is [`Interceptor::idle_until_called`]: a pass that found nothing
    /// finds nothing again until the chain is handed something.
    skips_idle_passes: bool,
    /// A read pass found nothing, and nothing was handed to the chain since.
    read_idle: bool,
    /// A write pass found nothing, and nothing was handed to the chain since.
    write_idle: bool,
    /// The last thing that happened on the read leg was a walk of it: nothing was handed to
    /// the chain since. A `poll_control` for the read leg (`poll_chain_event`) after a
    /// `poll_read` that walked takes what that walk left and does not walk again.
    read_fresh: bool,
    /// As `read_fresh`, for the write leg.
    write_fresh: bool,
    /// The belt a pass carries packets and control messages on, kept between passes so that
    /// a pass does not allocate one.
    belt: VecDeque<Item>,
    /// Where an interceptor's output is collected while the belt still holds what it is fed.
    spare: VecDeque<Item>,
}

impl Belt {
    /// Build a chain from interceptors already in wire-to-application order.
    ///
    /// Crate-private: a chain is built by [`Registry`](crate::Registry), which also appends the
    /// terminus that ends the inbound RTCP path. A caller assembling the vector directly could
    /// leave it out, and the omission would look like working code.
    pub(crate) fn new(interceptors: Vec<Box<dyn Interceptor>>) -> Self {
        let skips_idle_passes = interceptors
            .iter()
            .all(|interceptor| interceptor.idle_until_called());
        Self {
            interceptors,
            skips_idle_passes,
            ..Self::default()
        }
    }

    /// How many interceptors the chain has.
    pub(crate) fn len(&self) -> usize {
        self.interceptors.len()
    }

    /// Whether the chain has no interceptors.
    pub(crate) fn is_empty(&self) -> bool {
        self.interceptors.is_empty()
    }

    /// Something was handed to the chain (a packet, a control message, a timeout, a stream):
    /// the next pass in either direction may find something.
    fn called(&mut self) {
        self.read_idle = false;
        self.write_idle = false;
        self.read_fresh = false;
        self.write_fresh = false;
    }

    /// One pass over `interceptors` along `leg`, feeding each from the belt and collecting
    /// what it hands on back onto the belt; whether any interceptor handed on anything.
    ///
    /// The iterator picks the direction. A packet an interceptor emits lands on the belt
    /// *behind* the ones it passed through, and is then carried to every interceptor still
    /// ahead — which is what makes injected packets impossible to bypass with. A control
    /// message is handed to an interceptor after what that interceptor had ready was taken
    /// off it, so it goes on in its place among the packets.
    fn walk<'a>(
        interceptors: impl Iterator<Item = &'a mut Box<dyn Interceptor>>,
        leg: Leg,
        belt: &mut VecDeque<Item>,
        spare: &mut VecDeque<Item>,
    ) -> bool {
        let mut moved = false;
        for interceptor in interceptors {
            let interceptor = interceptor.as_mut();
            while let Some(next) = belt.pop_front() {
                match next {
                    // An interceptor takes the packet and decides what becomes of it: hold
                    // it, drop it, or put it on its own queue to be collected below.
                    Item::Packet(packet) => {
                        let handled = match leg {
                            Leg::Read => interceptor.handle_read(packet),
                            Leg::Write => interceptor.handle_write(packet),
                        };
                        if let Err(err) = handled {
                            log::warn!("interceptor handle failed: {err}");
                        }
                    }
                    Item::Control(msg) => {
                        moved |= Self::collect(interceptor, leg, spare);
                        if let Some(msg) = interceptor.handle_control(leg, msg) {
                            moved = true;
                            spare.push_back(Item::Control(msg));
                        }
                    }
                }
            }
            // Whatever it has ready — passed through, transformed, generated, or released — is
            // what the next interceptor in the walk receives.
            moved |= Self::collect(interceptor, leg, spare);
            std::mem::swap(belt, spare);
        }
        moved
    }

    /// Takes what `interceptor` has ready on `leg` onto `out`: a control message, then a
    /// packet, in turn until it has neither; whether there was anything. (An interceptor hands
    /// out a control message only when no packet it queued earlier waits, so this is the order
    /// it queued them in.)
    fn collect(interceptor: &mut dyn Interceptor, leg: Leg, out: &mut VecDeque<Item>) -> bool {
        let mut moved = false;
        loop {
            if let Some(msg) = interceptor.poll_control(leg) {
                moved = true;
                out.push_back(Item::Control(msg));
                continue;
            }
            let packet = match leg {
                Leg::Read => interceptor.poll_read(),
                Leg::Write => interceptor.poll_write(),
            };
            match packet {
                Some(packet) => {
                    moved = true;
                    out.push_back(Item::Packet(packet));
                }
                None => return moved,
            }
        }
    }

    /// Moves what is on the belt behind what `outs` and `controls` hold, leaving the belt
    /// empty (and keeping its buffer).
    fn unload(
        belt: &mut VecDeque<Item>,
        outs: &mut VecDeque<TaggedPacket>,
        controls: &mut VecDeque<ControlMsg>,
    ) {
        for item in belt.drain(..) {
            match item {
                Item::Packet(packet) => outs.push_back(packet),
                Item::Control(msg) => controls.push_back(msg),
            }
        }
    }

    fn walk_read(&mut self) -> bool {
        let moved = Self::walk(
            self.interceptors.iter_mut(),
            Leg::Read,
            &mut self.belt,
            &mut self.spare,
        );
        Self::unload(&mut self.belt, &mut self.read_outs, &mut self.read_controls);
        self.read_fresh = true;
        moved
    }

    fn walk_write(&mut self) -> bool {
        let moved = Self::walk(
            self.interceptors.iter_mut().rev(),
            Leg::Write,
            &mut self.belt,
            &mut self.spare,
        );
        Self::unload(
            &mut self.belt,
            &mut self.write_outs,
            &mut self.write_controls,
        );
        self.write_fresh = true;
        moved
    }

    fn drain_read(&mut self) {
        // A pass that moved nothing made nothing for the write leg either, and is the common
        // case (every `poll_read` that finds the chain idle); it also leaves the chain idle on
        // the read leg until something is handed to it.
        if self.walk_read() {
            self.called();
            self.collect_read_writes();
            self.read_fresh = true;
        } else {
            self.read_idle = true;
        }
    }

    /// What the read leg made for the write leg (a retransmission a NACK asks for, a probe
    /// cluster's padding, an Early RTCP packet, a PAUSED answer, a setting for the RTCP
    /// session) goes down the write leg now, into `write_outs`, where
    /// [`Protocol::poll_timeout`] reports it as due.
    ///
    /// A driver reads after it writes (`poll_write`, `poll_event`, `poll_read`, then
    /// `poll_timeout` and sleep): left in the interceptor that made it, a packet would wait
    /// for whatever wakes the driver next, since no interceptor's own deadline covers what it
    /// has queued for `poll_write`.
    fn collect_read_writes(&mut self) {
        let moved = Self::walk(
            self.interceptors.iter_mut().rev(),
            Leg::Write,
            &mut self.belt,
            &mut self.spare,
        );
        self.write_fresh = true;
        if moved {
            let made = self
                .belt
                .iter()
                .filter_map(|item| match item {
                    Item::Packet(packet) => Some(packet.now),
                    Item::Control(_) => None,
                })
                .min();
            if let Some(made) = made {
                self.read_made_due = Some(self.read_made_due.map_or(made, |due| due.min(made)));
            }
            Self::unload(
                &mut self.belt,
                &mut self.write_outs,
                &mut self.write_controls,
            );
        }
    }

    fn drain_write(&mut self) {
        if self.walk_write() {
            self.called();
            self.write_fresh = true;
        } else {
            self.write_idle = true;
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Belt {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.called();
        self.belt.push_back(Item::Packet(msg));
        self.walk_read();
        self.collect_read_writes();
        Ok(())
    }

    /// Walks with an **empty belt** when nothing is pending, because a jitter buffer may have
    /// released a packet on `handle_timeout` with no inbound packet since to carry it forward.
    /// A chain whose interceptors are all [`Interceptor::idle_until_called`] does not walk
    /// again while nothing was handed to it since a walk that found nothing.
    fn poll_read(&mut self) -> Option<Self::Rout> {
        if self.read_outs.is_empty() && !(self.skips_idle_passes && self.read_idle) {
            self.drain_read();
        }
        self.read_outs.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.called();
        self.belt.push_back(Item::Packet(msg));
        self.walk_write();
        Ok(())
    }

    /// Same reason as [`poll_read`](Self::poll_read): the pacer releases on a timeout, and
    /// generated RTCP appears with no outbound packet to ride along with.
    fn poll_write(&mut self) -> Option<Self::Wout> {
        if self.write_outs.is_empty() && !(self.skips_idle_passes && self.write_idle) {
            self.drain_write();
        }
        let packet = self.write_outs.pop_front();
        if self.write_outs.is_empty() {
            self.read_made_due = None;
        }
        packet
    }

    fn handle_timeout(&mut self, now: Self::Time) -> Result<(), Self::Error> {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.handle_timeout(now)?;
        }
        Ok(())
    }

    /// The earliest deadline of the interceptors, and at once (the instant it was made) while
    /// a packet the read leg made waits in `write_outs` for `poll_write`. What `handle_write`
    /// put there is not counted: a driver calls `poll_write` after writing.
    fn poll_timeout(&mut self) -> Option<Self::Time> {
        let waiting = self.read_made_due;
        self.interceptors
            .iter_mut()
            .filter_map(|interceptor| interceptor.poll_timeout())
            .chain(waiting)
            .min()
    }

    fn close(&mut self) -> Result<(), Self::Error> {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.close()?;
        }
        Ok(())
    }
}

/// A chain is itself an interceptor: it implements the same `Protocol`, and binding a stream
/// on it binds that stream on every interceptor inside it.
impl Interceptor for Belt {
    /// A local stream this endpoint is now sending.
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.bind_local_stream(info);
        }
    }

    /// A local stream this endpoint has stopped sending.
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.unbind_local_stream(info);
        }
    }

    /// A local stream moving to another RTP session: it leaves every interceptor in the chain
    /// without ending.
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.move_local_stream_out(info);
        }
    }

    /// A remote stream this endpoint is now receiving.
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.bind_remote_stream(info);
        }
    }

    /// A remote stream this endpoint has stopped receiving.
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.unbind_remote_stream(info);
        }
    }

    /// Walks `msg` along `leg` at once, as `handle_read` / `handle_write` do a packet; the
    /// chain keeps it (`None`): what passes every interceptor leaves from
    /// [`poll_control`](Interceptor::poll_control) and, on the read leg,
    /// [`poll_chain_event`](Interceptor::poll_chain_event).
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        self.called();
        self.belt.push_back(Item::Control(msg));
        match leg {
            Leg::Read => {
                self.walk_read();
                self.collect_read_writes();
            }
            Leg::Write => {
                self.walk_write();
            }
        }
        None
    }

    /// A control message that passed every interceptor of `leg`; with none queued, walks the
    /// leg first as `poll_read` / `poll_write` do (what an interceptor made on a timeout),
    /// unless the leg was walked with nothing handed to the chain since: a driver that reads
    /// the events after `poll_read` returned `None` takes what that walk left.
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        match leg {
            Leg::Read => {
                if self.read_controls.is_empty()
                    && !self.read_fresh
                    && !(self.skips_idle_passes && self.read_idle)
                {
                    self.drain_read();
                }
                self.read_controls.pop_front()
            }
            Leg::Write => {
                if self.write_controls.is_empty()
                    && !self.write_fresh
                    && !(self.skips_idle_passes && self.write_idle)
                {
                    self.drain_write();
                }
                self.write_controls.pop_front()
            }
        }
    }

    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        self.poll_control(Leg::Read).map(ChainEvent::Control)
    }

    /// Whether every interceptor in it is.
    fn idle_until_called(&self) -> bool {
        self.skips_idle_passes
    }

    /// Nothing queued, and a read pass found nothing with nothing handed in since: the pass a
    /// `poll_read` would make is skipped ([`Protocol::poll_read`]).
    fn read_quiescent(&self) -> bool {
        self.read_outs.is_empty()
            && self.read_controls.is_empty()
            && self.skips_idle_passes
            && self.read_idle
    }

    /// As [`Interceptor::read_quiescent`], for `poll_write` (which, with nothing queued,
    /// has nothing made by the read leg waiting either).
    fn write_quiescent(&self) -> bool {
        self.write_outs.is_empty()
            && self.write_controls.is_empty()
            && self.skips_idle_passes
            && self.write_idle
    }
}
