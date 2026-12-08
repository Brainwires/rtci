//! The interceptor chain: a flat list walked directionally over a shared belt.
//!
//! # The model
//!
//! Interceptors are held in one list ordered by **distance from the wire** — index 0 is closest to
//! the network, the last index closest to the application. Direction is a property of the walk,
//! not of the structure:
//!
//! ```text
//! read   (network → application)   walk forward:  0 → 1 → 2 → … → N
//! write  (application → network)   walk reverse:  N → … → 2 → 1 → 0
//! ```
//!
//! Each interceptor is fed from a belt and its output is collected back onto it, so **what an
//! interceptor emits is seen by every interceptor still ahead of it in the walk**. That is the
//! whole point: a retransmission emitted mid-chain still gets paced, tagged and recorded, because
//! there is no way out of the chain except through the interceptors that follow.
//!
//! The same list serves both directions, so "closest to the wire" means one thing rather than
//! opposite things per direction — the send history and FEC decode both sit near index 0, one
//! being the last thing on the way out and the other the first on the way in.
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

use crate::Interceptor;
use crate::TaggedPacket;
use crate::control::{ChainEvent, ControlMsg, Leg};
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
pub(crate) struct Chain {
    /// Ordered by distance from the wire: index 0 is closest to the network.
    interceptors: Vec<Box<dyn Interceptor>>,
    read_outs: VecDeque<TaggedPacket>,
    write_outs: VecDeque<TaggedPacket>,
    /// Control messages that passed every interceptor of the read leg.
    read_controls: VecDeque<ControlMsg>,
    /// Control messages that passed every interceptor of the write leg.
    write_controls: VecDeque<ControlMsg>,
    /// While packets the read leg made wait in `write_outs`: the earliest instant one of them
    /// was made, which `poll_timeout` reports (see [`Chain::collect_read_writes`]).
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

impl Chain {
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

impl Protocol<TaggedPacket, TaggedPacket, ()> for Chain {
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
impl Interceptor for Chain {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AttributedPacket, Packet};
    use shared::TransportContext;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Passes packets through, queues one of its own on each timeout, and counts its polls.
    struct Counting {
        idle_until_called: bool,
        polls: Arc<AtomicUsize>,
        reads: VecDeque<TaggedPacket>,
        writes: VecDeque<TaggedPacket>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Counting {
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
            self.polls.fetch_add(1, Ordering::Relaxed);
            self.reads.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.writes.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            self.writes.pop_front()
        }
        fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
            self.writes.push_back(packet(now));
            Ok(())
        }
    }

    impl Interceptor for Counting {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
        fn idle_until_called(&self) -> bool {
            self.idle_until_called
        }
    }

    fn packet(now: Instant) -> TaggedPacket {
        TaggedPacket {
            now,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![])),
        }
    }

    fn chain(idle: [bool; 3]) -> (Chain, Arc<AtomicUsize>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let interceptors = idle
            .into_iter()
            .map(|idle_until_called| {
                Box::new(Counting {
                    idle_until_called,
                    polls: polls.clone(),
                    reads: VecDeque::new(),
                    writes: VecDeque::new(),
                }) as Box<dyn Interceptor>
            })
            .collect();
        (Chain::new(interceptors), polls)
    }

    #[test]
    fn an_idle_chain_is_not_walked_again_until_it_is_handed_something() {
        let (mut chain, polls) = chain([true; 3]);
        assert!(chain.idle_until_called());
        let now = Instant::now();
        assert!(chain.poll_write().is_none());
        assert!(chain.poll_read().is_none());
        let walked = polls.load(Ordering::Relaxed);
        assert!(walked > 0, "the first passes walk");
        for _ in 0..5 {
            assert!(chain.poll_write().is_none());
            assert!(chain.poll_read().is_none());
        }
        assert_eq!(
            polls.load(Ordering::Relaxed),
            walked,
            "idle: no more passes"
        );

        // What a timeout queues is found by the next pass, as before.
        chain.handle_timeout(now).unwrap();
        let written = std::iter::from_fn(|| chain.poll_write()).count();
        assert_eq!(written, 3, "one packet from each interceptor");
        assert!(polls.load(Ordering::Relaxed) > walked);

        // A packet handed in goes through as it did.
        chain.handle_read(packet(now)).unwrap();
        assert!(chain.poll_read().is_some());
        assert!(chain.poll_read().is_none());
        let walked = polls.load(Ordering::Relaxed);
        assert!(chain.poll_read().is_none());
        assert_eq!(polls.load(Ordering::Relaxed), walked);
    }

    /// What a stage of the order tests saw, by its name: `p<n>` a packet whose `now` is the
    /// epoch plus `n` ms, `c<n>` a control message with `Mark(n)`.
    type Seen = Arc<std::sync::Mutex<Vec<String>>>;

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Mark(u64);

    /// Queues what it is handed (packets and control messages in one queue) and hands it on
    /// in that order; logs what it is handed; on a timeout, as `source`, queues `p1`, `c2`,
    /// `p3`; keeps
    /// control messages marked `keep`.
    struct Fifo {
        name: &'static str,
        epoch: Instant,
        seen: Seen,
        keep: Option<u64>,
        reads: crate::control::Outbox,
        writes: crate::control::Outbox,
        /// A control message for the write leg, made while reading.
        write_control_on_read: bool,
    }

    impl Fifo {
        fn new(name: &'static str, epoch: Instant, seen: &Seen) -> Self {
            Self {
                name,
                epoch,
                seen: seen.clone(),
                keep: None,
                reads: Default::default(),
                writes: Default::default(),
                write_control_on_read: false,
            }
        }

        fn log_packet(&self, packet: &TaggedPacket) {
            let n = packet.now.duration_since(self.epoch).as_millis();
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}:p{n}", self.name));
        }
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Fifo {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = Error;
        type Time = Instant;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.log_packet(&msg);
            if self.write_control_on_read {
                self.writes
                    .push_control(ControlMsg::custom(msg.now, Mark(99)));
            }
            self.reads.push_back(msg);
            Ok(())
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.reads.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.log_packet(&msg);
            self.writes.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.writes.pop_front()
        }
        fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
            if self.name != "source" {
                return Ok(());
            }
            let at = |ms| self.epoch + std::time::Duration::from_millis(ms);
            self.reads.push_back(packet(at(1)));
            self.reads.push_control(ControlMsg::custom(now, Mark(2)));
            self.reads.push_back(packet(at(3)));
            Ok(())
        }
    }

    impl Interceptor for Fifo {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
        fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
            let mark = msg.get::<Mark>().map_or(0, |mark| mark.0);
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}:c{mark}", self.name));
            if self.keep == Some(mark) {
                return None;
            }
            match leg {
                Leg::Read => self.reads.push_control(msg),
                Leg::Write => self.writes.push_control(msg),
            }
            None
        }
        fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
            match leg {
                Leg::Read => self.reads.pop_control(),
                Leg::Write => self.writes.pop_control(),
            }
        }
        fn idle_until_called(&self) -> bool {
            true
        }
    }

    /// A stage that leaves the control lane to its defaults: it hands every message on and
    /// makes none.
    struct Silent {
        reads: VecDeque<TaggedPacket>,
        writes: VecDeque<TaggedPacket>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Silent {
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

    impl Interceptor for Silent {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    }

    fn silent() -> Box<dyn Interceptor> {
        Box::new(Silent {
            reads: VecDeque::new(),
            writes: VecDeque::new(),
        })
    }

    /// A control message keeps its place among the packets through every stage: one that
    /// queues both in one queue, one that leaves the lane to its defaults (and so hands a
    /// message on as soon as it has handed on what it had ready), and the chain's end.
    #[test]
    fn a_control_message_keeps_its_place_among_the_packets() {
        let epoch = Instant::now();
        let seen: Seen = Arc::default();
        let mut chain = Chain::new(vec![
            Box::new(Fifo::new("source", epoch, &seen)),
            silent(),
            Box::new(Fifo::new("reader", epoch, &seen)),
        ]);
        chain.handle_timeout(epoch).unwrap();
        let packets: Vec<u128> = std::iter::from_fn(|| chain.poll_read())
            .map(|packet| packet.now.duration_since(epoch).as_millis())
            .collect();
        assert_eq!(packets, [1, 3]);
        assert_eq!(
            *seen.lock().unwrap(),
            ["reader:p1", "reader:c2", "reader:p3"],
            "the reader is handed them in the order the source made them"
        );
        let event = chain
            .poll_chain_event()
            .expect("the control message leaves");
        assert_eq!(event.control().get::<Mark>(), Some(&Mark(2)));
        assert!(chain.poll_chain_event().is_none());
    }

    /// A control message handed to the chain passes every stage of its leg, in the leg's
    /// order, and leaves at the leg's end: the read leg's as an event for the application,
    /// the write leg's from `poll_control`. A stage that keeps one ends it there.
    #[test]
    fn a_control_message_handed_in_passes_every_stage_of_its_leg() {
        let epoch = Instant::now();
        let seen: Seen = Arc::default();
        let mut wire = Fifo::new("wire", epoch, &seen);
        wire.keep = Some(7);
        let mut chain = Chain::new(vec![
            Box::new(wire),
            silent(),
            Box::new(Fifo::new("app", epoch, &seen)),
        ]);
        assert!(
            chain
                .handle_control(Leg::Read, ControlMsg::custom(epoch, Mark(1)))
                .is_none(),
            "the chain takes it"
        );
        assert!(
            chain
                .handle_control(Leg::Write, ControlMsg::custom(epoch, Mark(2)))
                .is_none()
        );
        assert!(
            chain
                .handle_control(Leg::Write, ControlMsg::custom(epoch, Mark(7)))
                .is_none()
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "wire:c1", "app:c1", "app:c2", "wire:c2", "app:c7", "wire:c7"
            ]
        );
        let event = chain.poll_chain_event().expect("read leg: an event");
        assert_eq!(event.control().get::<Mark>(), Some(&Mark(1)));
        assert!(chain.poll_chain_event().is_none());
        let written = chain.poll_control(Leg::Write).expect("write leg: out");
        assert_eq!(written.get::<Mark>(), Some(&Mark(2)));
        assert!(
            chain.poll_control(Leg::Write).is_none(),
            "the wire-most stage kept the other"
        );
        assert!(chain.poll_read().is_none() && chain.poll_write().is_none());
    }

    /// A control message a stage makes for the write leg while it reads goes down the write
    /// leg at once, through the stages wire-ward of it, as a packet it makes for the write
    /// leg does.
    #[test]
    fn a_control_message_made_for_the_write_leg_while_reading_goes_down_it() {
        let epoch = Instant::now();
        let seen: Seen = Arc::default();
        let mut maker = Fifo::new("maker", epoch, &seen);
        maker.write_control_on_read = true;
        let mut chain = Chain::new(vec![
            Box::new(Fifo::new("wire", epoch, &seen)),
            Box::new(maker),
            Box::new(Fifo::new("app", epoch, &seen)),
        ]);
        chain.handle_read(packet(epoch)).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            ["wire:p0", "maker:p0", "app:p0", "wire:c99"],
            "the stage application-ward of the maker does not see it"
        );
        assert!(chain.poll_read().is_some());
        assert_eq!(
            chain
                .poll_control(Leg::Write)
                .and_then(|msg| msg.get::<Mark>().copied()),
            Some(Mark(99))
        );
    }

    /// A chain inside a chain passes control messages on as a stage does: what leaves its
    /// end goes on through the stages beyond it.
    #[test]
    fn a_chain_inside_a_chain_hands_control_messages_on() {
        let epoch = Instant::now();
        let seen: Seen = Arc::default();
        let inner = Chain::new(vec![Box::new(Fifo::new("inner", epoch, &seen))]);
        let mut chain = Chain::new(vec![
            Box::new(inner),
            Box::new(Fifo::new("outer", epoch, &seen)),
        ]);
        chain.handle_control(Leg::Read, ControlMsg::custom(epoch, Mark(5)));
        chain.handle_control(Leg::Write, ControlMsg::custom(epoch, Mark(6)));
        assert_eq!(
            *seen.lock().unwrap(),
            ["inner:c5", "outer:c5", "outer:c6", "inner:c6"]
        );
        assert!(chain.poll_chain_event().is_some());
        assert!(chain.poll_control(Leg::Write).is_some());
    }

    #[test]
    fn a_chain_with_an_interceptor_that_is_not_idle_until_called_walks_every_time() {
        let (mut chain, polls) = chain([true, false, true]);
        assert!(!chain.idle_until_called());
        assert!(chain.poll_write().is_none());
        let walked = polls.load(Ordering::Relaxed);
        assert!(chain.poll_write().is_none());
        assert!(polls.load(Ordering::Relaxed) > walked);
    }
}
