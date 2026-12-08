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
use crate::Interest;
use crate::TaggedPacket;
use crate::stream_info::StreamInfo;
use sansio::Protocol;
use shared::error::Error;
use std::collections::VecDeque;
use std::time::Instant;

/// A flat list of interceptors, driven as one [`Protocol`].
///
/// The chain is the interceptor too; the interceptors are interceptors inside it.
#[derive(Default)]
pub(crate) struct Chain {
    /// Ordered by distance from the wire: index 0 is closest to the network.
    interceptors: Vec<Box<dyn Interceptor>>,
    /// What each interceptor acts on ([`Interceptor::interest`]), by the same index: read
    /// when the chain is built and after each stream call.
    interests: Vec<Interest>,
    read_outs: VecDeque<TaggedPacket>,
    write_outs: VecDeque<TaggedPacket>,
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
    /// The belt a pass carries packets on, kept between passes so that a pass does not
    /// allocate one.
    belt: VecDeque<TaggedPacket>,
    /// Where packets carried past an interceptor wait while what it has ready goes onto the
    /// belt ahead of them; empty between uses.
    carried: VecDeque<TaggedPacket>,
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
        let mut chain = Self {
            interceptors,
            skips_idle_passes,
            ..Self::default()
        };
        chain.read_interests();
        chain
    }

    /// Reads what each interceptor acts on, after something that may have changed it.
    fn read_interests(&mut self) {
        self.interests.clear();
        self.interests.extend(
            self.interceptors
                .iter()
                .map(|interceptor| interceptor.interest()),
        );
    }

    /// How many interceptors the chain has.
    pub(crate) fn len(&self) -> usize {
        self.interceptors.len()
    }

    /// Whether the chain has no interceptors.
    pub(crate) fn is_empty(&self) -> bool {
        self.interceptors.is_empty()
    }

    /// Something was handed to the chain (a packet, a timeout, a stream): the next pass in
    /// either direction may find something.
    fn called(&mut self) {
        self.read_idle = false;
        self.write_idle = false;
    }

    /// One pass over `interceptors`, feeding each from the belt and collecting what it emits back onto
    /// the belt; whether any interceptor emitted anything.
    ///
    /// `handle` and `poll` pick the direction's method pair; the iterator picks the direction,
    /// and `write` says which leg it is, for the interests. A packet an interceptor emits lands
    /// on the belt *behind* the ones it passed through, and is then carried to every
    /// interceptor still ahead — which is what makes injected packets impossible to bypass with.
    ///
    /// When nothing on the belt is of a kind an interceptor acts on ([`Interceptor::interest`]),
    /// the belt is carried past it: what it has ready goes onto the belt first and the carried
    /// packets behind, the order it would have handed them out in had it been handed them.
    fn walk<'a>(
        interceptors: impl Iterator<Item = (&'a mut Box<dyn Interceptor>, &'a Interest)>,
        belt: &mut VecDeque<TaggedPacket>,
        carried: &mut VecDeque<TaggedPacket>,
        write: bool,
        handle: fn(&mut dyn Interceptor, TaggedPacket) -> Result<(), Error>,
        poll: fn(&mut dyn Interceptor) -> Option<TaggedPacket>,
    ) -> bool {
        let mut moved = false;
        for (interceptor, &interest) in interceptors {
            let carry = interest != Interest::ALL
                && !belt.is_empty()
                && belt.iter().all(|packet| {
                    !interest.intersects(Interest::of(&packet.message.packet, write))
                });
            if carry {
                std::mem::swap(belt, carried);
            } else {
                while let Some(next) = belt.pop_front() {
                    // An interceptor takes the packet and decides what becomes of it: hold it,
                    // drop it, or put it on its own queue to be collected below.
                    if let Err(err) = handle(interceptor.as_mut(), next) {
                        log::warn!("interceptor handle failed: {err}");
                    }
                }
            }
            // Whatever it has ready — passed through, transformed, generated, or released — is
            // what the next interceptor in the walk receives.
            while let Some(next) = poll(interceptor.as_mut()) {
                moved = true;
                belt.push_back(next);
            }
            if carry {
                // As it would have handed them out: behind what it had ready.
                moved = true;
                belt.append(carried);
            }
        }
        moved
    }

    /// Moves what is on the belt behind what `outs` holds, leaving the belt empty (and keeping
    /// both buffers).
    fn unload(belt: &mut VecDeque<TaggedPacket>, outs: &mut VecDeque<TaggedPacket>) {
        if outs.is_empty() {
            std::mem::swap(belt, outs);
        } else {
            outs.extend(belt.drain(..));
        }
    }

    fn walk_read(&mut self) -> bool {
        let moved = Self::walk(
            self.interceptors.iter_mut().zip(&self.interests),
            &mut self.belt,
            &mut self.carried,
            false,
            |s, p| s.handle_read(p),
            |s| s.poll_read(),
        );
        Self::unload(&mut self.belt, &mut self.read_outs);
        moved
    }

    fn walk_write(&mut self) -> bool {
        let moved = Self::walk(
            self.interceptors.iter_mut().zip(&self.interests).rev(),
            &mut self.belt,
            &mut self.carried,
            true,
            |s, p| s.handle_write(p),
            |s| s.poll_write(),
        );
        Self::unload(&mut self.belt, &mut self.write_outs);
        moved
    }

    fn drain_read(&mut self) {
        // A pass that moved nothing made nothing for the write leg either, and is the common
        // case (every `poll_read` that finds the chain idle); it also leaves the chain idle on
        // the read leg until something is handed to it.
        if self.walk_read() {
            self.called();
            self.collect_read_writes();
        } else {
            self.read_idle = true;
        }
    }

    /// What the read leg made for the write leg (a retransmission a NACK asks for, a probe
    /// cluster's padding, an Early RTCP packet, a PAUSED answer) goes down the write leg now,
    /// into `write_outs`, where [`Protocol::poll_timeout`] reports it as due.
    ///
    /// A driver reads after it writes (`poll_write`, `poll_event`, `poll_read`, then
    /// `poll_timeout` and sleep): left in the interceptor that made it, a packet would wait
    /// for whatever wakes the driver next, since no interceptor's own deadline covers what it
    /// has queued for `poll_write`.
    fn collect_read_writes(&mut self) {
        let moved = Self::walk(
            self.interceptors.iter_mut().zip(&self.interests).rev(),
            &mut self.belt,
            &mut self.carried,
            true,
            |s, p| s.handle_write(p),
            |s| s.poll_write(),
        );
        if moved {
            if let Some(made) = self.belt.iter().map(|packet| packet.now).min() {
                self.read_made_due = Some(self.read_made_due.map_or(made, |due| due.min(made)));
            }
            Self::unload(&mut self.belt, &mut self.write_outs);
        }
    }

    fn drain_write(&mut self) {
        if self.walk_write() {
            self.called();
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
        self.belt.push_back(msg);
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
        self.belt.push_back(msg);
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
        self.read_interests();
    }

    /// A local stream this endpoint has stopped sending.
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.unbind_local_stream(info);
        }
        self.read_interests();
    }

    /// A local stream moving to another RTP session: it leaves every interceptor in the chain
    /// without ending.
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.move_local_stream_out(info);
        }
        self.read_interests();
    }

    /// A remote stream this endpoint is now receiving.
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.bind_remote_stream(info);
        }
        self.read_interests();
    }

    /// A remote stream this endpoint has stopped receiving.
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.called();
        for interceptor in self.interceptors.iter_mut() {
            interceptor.unbind_remote_stream(info);
        }
        self.read_interests();
    }

    /// Every kind, whatever its interceptors act on: a chain hands out what it collected on a
    /// call before walking again, so a packet carried past it would leave in another order.
    fn interest(&self) -> Interest {
        Interest::ALL
    }

    /// Whether every interceptor in it is.
    fn idle_until_called(&self) -> bool {
        self.skips_idle_passes
    }

    /// Nothing queued, and a read pass found nothing with nothing handed in since: the pass a
    /// `poll_read` would make is skipped ([`Protocol::poll_read`]).
    fn read_quiescent(&self) -> bool {
        self.read_outs.is_empty() && self.skips_idle_passes && self.read_idle
    }

    /// As [`Interceptor::read_quiescent`], for `poll_write` (which, with nothing queued,
    /// has nothing made by the read leg waiting either).
    fn write_quiescent(&self) -> bool {
        self.write_outs.is_empty() && self.skips_idle_passes && self.write_idle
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

    #[test]
    fn a_chain_with_an_interceptor_that_is_not_idle_until_called_walks_every_time() {
        let (mut chain, polls) = chain([true, false, true]);
        assert!(!chain.idle_until_called());
        assert!(chain.poll_write().is_none());
        let walked = polls.load(Ordering::Relaxed);
        assert!(chain.poll_write().is_none());
        assert!(polls.load(Ordering::Relaxed) > walked);
    }

    /// Logs which packets it is handed, queues them unchanged, and says what it acts on.
    struct Declaring {
        name: &'static str,
        interest: Interest,
        log: Arc<std::sync::Mutex<Vec<(&'static str, u16)>>>,
        reads: VecDeque<TaggedPacket>,
        writes: VecDeque<TaggedPacket>,
        moved: Arc<AtomicUsize>,
        unbound: Arc<AtomicUsize>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Declaring {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = Error;
        type Time = Instant;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.log.lock().unwrap().push((self.name, sequence(&msg)));
            self.reads.push_back(msg);
            Ok(())
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.reads.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.log.lock().unwrap().push((self.name, sequence(&msg)));
            self.writes.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.writes.pop_front()
        }
    }

    impl Interceptor for Declaring {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {
            self.unbound.fetch_add(1, Ordering::Relaxed);
        }
        fn move_local_stream_out(&mut self, _: &StreamInfo) {
            self.moved.fetch_add(1, Ordering::Relaxed);
        }
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
        fn interest(&self) -> Interest {
            self.interest
        }
    }

    /// The default: every kind on both legs.
    struct Custom(Declaring);

    impl Protocol<TaggedPacket, TaggedPacket, ()> for Custom {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = Error;
        type Time = Instant;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.0.handle_read(msg)
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.0.poll_read()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.0.handle_write(msg)
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.0.poll_write()
        }
    }

    impl Interceptor for Custom {
        fn bind_local_stream(&mut self, _: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    }

    type Log = Arc<std::sync::Mutex<Vec<(&'static str, u16)>>>;

    fn declaring(name: &'static str, interest: Interest, log: &Log) -> Declaring {
        Declaring {
            name,
            interest,
            log: log.clone(),
            reads: VecDeque::new(),
            writes: VecDeque::new(),
            moved: Arc::new(AtomicUsize::new(0)),
            unbound: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// An RTP packet numbered `seq`, or (`seq` 0) an attribute carrier.
    fn numbered(seq: u16) -> TaggedPacket {
        let packet = if seq == 0 {
            Packet::Rtcp(vec![])
        } else {
            let mut rtp = rtp::Packet::default();
            rtp.header.sequence_number = seq;
            Packet::Rtp(rtp)
        };
        TaggedPacket {
            now: Instant::now(),
            transport: TransportContext::default(),
            message: AttributedPacket::new(packet),
        }
    }

    fn sequence(msg: &TaggedPacket) -> u16 {
        match &msg.message.packet {
            Packet::Rtp(rtp) => rtp.header.sequence_number,
            _ => 0,
        }
    }

    /// A packet reaches every interceptor that acts on its kind on its leg, and one that
    /// declares nothing (the default) gets everything; the rest are carried past it.
    #[test]
    fn a_packet_reaches_every_interceptor_that_acts_on_it() {
        let log = Log::default();
        let mut chain = Chain::new(vec![
            Box::new(declaring("write-rtp", Interest::WRITE_RTP, &log)),
            Box::new(declaring("read-rtp", Interest::READ_RTP, &log)),
            Box::new(Custom(declaring("custom", Interest::NONE, &log))),
            Box::new(declaring(
                "carriers",
                Interest::READ_CARRIER | Interest::WRITE_CARRIER,
                &log,
            )),
            Box::new(declaring("none", Interest::NONE, &log)),
        ]);

        chain.handle_read(numbered(7)).unwrap();
        let read: Vec<u16> = std::iter::from_fn(|| chain.poll_read())
            .map(|p| sequence(&p))
            .collect();
        assert_eq!(read, vec![7]);
        assert_eq!(*log.lock().unwrap(), vec![("read-rtp", 7), ("custom", 7)]);

        log.lock().unwrap().clear();
        chain.handle_write(numbered(8)).unwrap();
        let written: Vec<u16> = std::iter::from_fn(|| chain.poll_write())
            .map(|p| sequence(&p))
            .collect();
        assert_eq!(written, vec![8]);
        assert_eq!(*log.lock().unwrap(), vec![("custom", 8), ("write-rtp", 8)]);

        log.lock().unwrap().clear();
        chain.handle_write(numbered(0)).unwrap();
        assert_eq!(std::iter::from_fn(|| chain.poll_write()).count(), 1);
        assert_eq!(*log.lock().unwrap(), vec![("carriers", 0), ("custom", 0)]);
    }

    /// A packet carried past an interceptor leaves behind what that interceptor had ready, as
    /// it would had it been handed the packet and queued it.
    #[test]
    fn a_carried_packet_leaves_behind_what_the_interceptor_had_ready() {
        let log = Log::default();
        let mut generator = declaring("generator", Interest::NONE, &log);
        generator.writes.push_back(numbered(1));
        let mut chain = Chain::new(vec![
            Box::new(declaring("wire", Interest::ALL, &log)),
            Box::new(generator),
        ]);
        chain.handle_write(numbered(2)).unwrap();
        let written: Vec<u16> = std::iter::from_fn(|| chain.poll_write())
            .map(|p| sequence(&p))
            .collect();
        assert_eq!(
            written,
            vec![1, 2],
            "what it had ready first, then the carried packet"
        );
        assert_eq!(*log.lock().unwrap(), vec![("wire", 1), ("wire", 2)]);
    }

    /// The chain, a `Box` and a `&mut` pass the interest and a stream's move on; the chain
    /// itself declares every kind.
    #[test]
    fn interest_and_moves_are_passed_on() {
        let log = Log::default();
        let member = declaring("member", Interest::READ_RTCP, &log);
        let (moved, unbound) = (member.moved.clone(), member.unbound.clone());
        let mut boxed: Box<Declaring> = Box::new(declaring("boxed", Interest::WRITE_RTCP, &log));
        assert_eq!(Interceptor::interest(&boxed), Interest::WRITE_RTCP);
        {
            let by_ref = &mut *boxed;
            let by_ref = &by_ref;
            assert_eq!(Interceptor::interest(by_ref), Interest::WRITE_RTCP);
        }
        let mut chain = Chain::new(vec![Box::new(member)]);
        assert_eq!(chain.interests, vec![Interest::READ_RTCP]);
        assert_eq!(chain.interest(), Interest::ALL);
        chain.move_local_stream_out(&StreamInfo::default());
        assert_eq!(moved.load(Ordering::Relaxed), 1);
        assert_eq!(unbound.load(Ordering::Relaxed), 0);
    }
}
