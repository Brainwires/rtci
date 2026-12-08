//! The chain's tests.
//!
//! The ordering tests of the 0.6 chain run as equivalence tests: the same 0.6 interceptors go
//! through the 0.6 belt (`crate::belt::Belt`) and through this chain (each in `Legacy`), and
//! both must leave the same log of what each interceptor saw, in the order it saw it, and the
//! same output at each end. (The interleaving across interceptors may differ: the belt carried
//! every packet of a pass one interceptor further before any went on, the chain walks one packet
//! to the end first. Where it does not, the tests say so.) The rest
//! hold the walk to its own rules: interest, the ordering rule, `*_ahead`, taking and
//! discarding, the box pool.

use super::*;
use crate::belt::Belt;
use crate::legacy::Legacy;
use crate::{AttributedPacket, Packet};
use sansio::Protocol;
use shared::TransportContext;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the stages of a test saw, by their name: `p<n>` a packet whose `now` is the epoch
/// plus `n` ms, `c<n>` a control message with `Mark(n)`.
type Seen = Arc<Mutex<Vec<String>>>;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Mark(u64);

fn packet(now: Instant) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![])),
    }
}

fn rtp_at(now: Instant) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet::default())),
    }
}

fn ms(epoch: Instant, n: u64) -> Instant {
    epoch + Duration::from_millis(n)
}

/// Queues what it is handed (packets and control messages in one queue) and hands it on in
/// that order; logs what it is handed; on a timeout, as `source`, queues `p1`, `c2`, `p3`, and
/// otherwise the packets of `timeout_reads` on the read leg and what it held on the write leg;
/// keeps control messages marked `keep`; with `echo`, makes one packet of its own (`now` +
/// 100 ms) on the write leg for every packet it reads; holds what it is written while `hold`.
struct Fifo {
    name: &'static str,
    epoch: Instant,
    seen: Seen,
    keep: Option<u64>,
    reads: crate::control::Outbox,
    writes: crate::control::Outbox,
    /// A control message for the write leg, made while reading.
    write_control_on_read: bool,
    /// A packet for the write leg, made while reading.
    echo: bool,
    /// Packets (ms after the epoch) made on the read leg at a timeout.
    timeout_reads: Vec<u64>,
    /// While set, what is written is held until the next timeout.
    hold: Option<Arc<std::sync::atomic::AtomicBool>>,
    held: Vec<TaggedPacket>,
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
            echo: false,
            timeout_reads: Vec::new(),
            hold: None,
            held: Vec::new(),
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
        if self.echo {
            self.writes
                .push_back(packet(msg.now + Duration::from_millis(100)));
        }
        self.reads.push_back(msg);
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.reads.pop_front()
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.log_packet(&msg);
        if self
            .hold
            .as_ref()
            .is_some_and(|hold| hold.load(Ordering::Relaxed))
        {
            self.held.push(msg);
        } else {
            self.writes.push_back(msg);
        }
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.writes.pop_front()
    }
    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        for held in self.held.drain(..) {
            self.writes.push_back(held);
        }
        for at in &self.timeout_reads {
            self.reads.push_back(packet(ms(self.epoch, *at)));
        }
        if self.name != "source" {
            return Ok(());
        }
        self.reads.push_back(packet(ms(self.epoch, 1)));
        self.reads.push_control(ControlMsg::custom(now, Mark(2)));
        self.reads.push_back(packet(ms(self.epoch, 3)));
        Ok(())
    }
}

impl LegacyInterceptor for Fifo {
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

/// A stage that leaves the control lane to its defaults: it hands every message on and makes
/// none.
#[derive(Default)]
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

impl LegacyInterceptor for Silent {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    fn idle_until_called(&self) -> bool {
        true
    }
}

/// What a run of one of the chains left: what each stage saw, in order, and what came out of
/// each end.
#[derive(Debug, PartialEq)]
struct Outcome {
    seen: std::collections::BTreeMap<String, Vec<String>>,
    read: Vec<u128>,
    write: Vec<u128>,
    events: Vec<u64>,
    write_controls: Vec<u64>,
}

/// Runs `drive` on the 0.6 belt and on the 0.7 chain built from the same stages, and checks
/// that both left the same log and the same output; returns it.
fn equivalent(
    stages: impl Fn(Instant, &Seen) -> Vec<Box<dyn LegacyInterceptor>>,
    drive: impl Fn(&mut dyn LegacyInterceptor, Instant),
) -> (Outcome, Vec<String>, Vec<String>) {
    let epoch = Instant::now();
    let outcome = |chain: &mut dyn LegacyInterceptor, seen: &Seen| {
        drive(chain, epoch);
        let since = |now: Instant| now.duration_since(epoch).as_millis();
        let read = std::iter::from_fn(|| chain.poll_read())
            .map(|p| since(p.now))
            .collect();
        let write = std::iter::from_fn(|| chain.poll_write())
            .map(|p| since(p.now))
            .collect();
        let events = std::iter::from_fn(|| chain.poll_chain_event())
            .map(|e| e.control().get::<Mark>().map_or(0, |m| m.0))
            .collect();
        let write_controls = std::iter::from_fn(|| chain.poll_control(Leg::Write))
            .map(|m| m.get::<Mark>().map_or(0, |m| m.0))
            .collect();
        let mut by_stage = std::collections::BTreeMap::<String, Vec<String>>::new();
        for entry in seen.lock().unwrap().iter() {
            let (stage, what) = entry.split_once(':').expect("stage:what");
            by_stage
                .entry(stage.to_owned())
                .or_default()
                .push(what.to_owned());
        }
        Outcome {
            seen: by_stage,
            read,
            write,
            events,
            write_controls,
        }
    };

    let seen: Seen = Arc::default();
    let mut belt = Belt::new(stages(epoch, &seen));
    let old = outcome(&mut belt, &seen);
    let old_log = seen.lock().unwrap().clone();

    let seen: Seen = Arc::default();
    let mut chain = Chain::new(
        stages(epoch, &seen)
            .into_iter()
            .map(|stage| Box::new(Legacy::new(stage)) as Box<dyn Interceptor>)
            .collect(),
    );
    let new = outcome(&mut chain, &seen);
    assert_eq!(old, new, "the 0.6 belt and the 0.7 chain");
    let new_log = seen.lock().unwrap().clone();
    (new, old_log, new_log)
}

/// Where the interleaving across stages is the same on the belt and the chain too: both logs,
/// in the order the stages were called, are `expected`.
fn same_log(old: &[String], new: &[String], expected: &[&str]) {
    fn log(seen: &[String]) -> Vec<&str> {
        seen.iter().map(String::as_str).collect()
    }
    assert_eq!(log(old), expected, "the 0.6 belt");
    assert_eq!(log(new), expected, "the 0.7 chain");
}

/// A control message keeps its place among the packets through every stage: one that queues
/// both in one queue, one that leaves the lane to its defaults, and the chain's end.
#[test]
fn a_control_message_keeps_its_place_among_the_packets() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            vec![
                Box::new(Fifo::new("source", epoch, seen)),
                Box::new(Silent::default()),
                Box::new(Fifo::new("reader", epoch, seen)),
            ]
        },
        |chain, epoch| chain.handle_timeout(epoch).unwrap(),
    );
    assert_eq!(outcome.read, [1, 3]);
    same_log(&old, &new, &["reader:p1", "reader:c2", "reader:p3"]);
    assert_eq!(outcome.events, [2]);
}

/// A control message handed to the chain passes every stage of its leg, in the leg's order,
/// and leaves at the leg's end: the read leg's as an event for the application, the write
/// leg's from `poll_control`. A stage that keeps one ends it there.
#[test]
fn a_control_message_handed_in_passes_every_stage_of_its_leg() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            let mut wire = Fifo::new("wire", epoch, seen);
            wire.keep = Some(7);
            vec![
                Box::new(wire),
                Box::new(Silent::default()),
                Box::new(Fifo::new("app", epoch, seen)),
            ]
        },
        |chain, epoch| {
            for (leg, mark) in [(Leg::Read, 1), (Leg::Write, 2), (Leg::Write, 7)] {
                assert!(
                    chain
                        .handle_control(leg, ControlMsg::custom(epoch, Mark(mark)))
                        .is_none(),
                    "the chain takes it"
                );
            }
        },
    );
    same_log(
        &old,
        &new,
        &[
            "wire:c1", "app:c1", "app:c2", "wire:c2", "app:c7", "wire:c7",
        ],
    );
    assert_eq!(outcome.events, [1]);
    assert_eq!(
        outcome.write_controls,
        [2],
        "the wire-most stage kept the other"
    );
}

/// A control message a stage makes for the write leg while it reads goes down the write leg
/// at once, through the stages wire-ward of it, as a packet it makes for the write leg does.
#[test]
fn a_control_message_made_for_the_write_leg_while_reading_goes_down_it() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            let mut maker = Fifo::new("maker", epoch, seen);
            maker.write_control_on_read = true;
            vec![
                Box::new(Fifo::new("wire", epoch, seen)),
                Box::new(maker),
                Box::new(Fifo::new("app", epoch, seen)),
            ]
        },
        |chain, epoch| chain.handle_read(packet(epoch)).unwrap(),
    );
    same_log(&old, &new, &["wire:p0", "maker:p0", "app:p0", "wire:c99"]);
    assert_eq!(outcome.read, [0]);
    assert_eq!(outcome.write_controls, [99]);
}

/// What a stage makes for the write leg while reading passes the stages wire-ward of it,
/// after the packet read finished its walk.
#[test]
fn a_packet_made_for_the_write_leg_while_reading_goes_down_it() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            let mut maker = Fifo::new("maker", epoch, seen);
            maker.echo = true;
            vec![
                Box::new(Fifo::new("wire", epoch, seen)),
                Box::new(maker),
                Box::new(Fifo::new("app", epoch, seen)),
            ]
        },
        |chain, epoch| {
            chain.handle_read(packet(epoch)).unwrap();
            chain.handle_read(packet(ms(epoch, 1))).unwrap();
        },
    );
    same_log(
        &old,
        &new,
        &[
            "wire:p0",
            "maker:p0",
            "app:p0",
            "wire:p100",
            "wire:p1",
            "maker:p1",
            "app:p1",
            "wire:p101",
        ],
    );
    assert_eq!(outcome.write, [100, 101]);
}

/// Packets written pass every stage, application-most first, in the order written.
#[test]
fn packets_written_pass_every_stage_in_order() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            vec![
                Box::new(Fifo::new("wire", epoch, seen)),
                Box::new(Silent::default()),
                Box::new(Fifo::new("app", epoch, seen)),
            ]
        },
        |chain, epoch| {
            for n in 0..3 {
                chain.handle_write(packet(ms(epoch, n))).unwrap();
            }
        },
    );
    same_log(
        &old,
        &new,
        &[
            "app:p0", "wire:p0", "app:p1", "wire:p1", "app:p2", "wire:p2",
        ],
    );
    assert_eq!(outcome.write, [0, 1, 2]);
}

/// What timeouts made goes on in the order a 0.6 pass left it: on the write leg the wire-most
/// stage's own first, then what the stages above made, through it.
#[test]
fn what_timeouts_release_on_the_write_leg_keeps_the_belt_order() {
    use std::sync::atomic::AtomicBool;
    let (wire_holds, app_holds) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            let mut wire = Fifo::new("wire", epoch, seen);
            wire.hold = Some(wire_holds.clone());
            let mut app = Fifo::new("app", epoch, seen);
            app.hold = Some(app_holds.clone());
            vec![Box::new(wire), Box::new(app)]
        },
        |chain, epoch| {
            wire_holds.store(true, Ordering::Relaxed);
            app_holds.store(false, Ordering::Relaxed);
            chain.handle_write(packet(ms(epoch, 1))).unwrap();
            wire_holds.store(false, Ordering::Relaxed);
            app_holds.store(true, Ordering::Relaxed);
            chain.handle_write(packet(ms(epoch, 2))).unwrap();
            app_holds.store(false, Ordering::Relaxed);
            chain.handle_timeout(ms(epoch, 3)).unwrap();
        },
    );
    same_log(&old, &new, &["app:p1", "wire:p1", "app:p2", "wire:p2"]);
    assert_eq!(outcome.write, [1, 2]);
}

/// On the read leg, what timeouts made goes on application-most stage's own first: each stage
/// sees what the stages below it made in the order it saw it on the belt. (Here the chain
/// calls the stages in another interleaving than the belt: each stage's log is the same.)
#[test]
fn what_timeouts_make_on_the_read_leg_keeps_the_belt_order_per_stage() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            let mut low = Fifo::new("low", epoch, seen);
            low.timeout_reads = vec![10, 11];
            let mut high = Fifo::new("high", epoch, seen);
            high.timeout_reads = vec![20];
            vec![
                Box::new(low),
                Box::new(high),
                Box::new(Fifo::new("reader", epoch, seen)),
            ]
        },
        |chain, epoch| chain.handle_timeout(epoch).unwrap(),
    );
    assert_eq!(outcome.read, [20, 10, 11]);
    assert_eq!(outcome.seen["high"], ["p10", "p11"]);
    assert_eq!(outcome.seen["reader"], ["p20", "p10", "p11"]);
    assert_eq!(
        old,
        [
            "high:p10",
            "high:p11",
            "reader:p20",
            "reader:p10",
            "reader:p11"
        ]
    );
    assert_eq!(
        new,
        [
            "reader:p20",
            "high:p10",
            "reader:p10",
            "high:p11",
            "reader:p11"
        ]
    );
}

/// Puts a control message `Mark(1)` right ahead of every packet it reads, as the congestion
/// controller puts its target ahead of the feedback packet that moved it.
#[derive(Default)]
struct Announcer {
    reads: crate::control::Outbox,
    writes: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Announcer {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;
    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.reads
            .push_control(ControlMsg::custom(msg.now, Mark(1)));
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

impl LegacyInterceptor for Announcer {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        match leg {
            Leg::Read => self.reads.pop_control(),
            Leg::Write => None,
        }
    }
    fn idle_until_called(&self) -> bool {
        true
    }
}

/// Holds a control message until the packet right behind it and applies it with that packet,
/// as the FEC encoders and the NACK responder hold a target; applied alone when it is asked
/// for its output first.
struct Holder {
    seen: Seen,
    pending: Option<ControlMsg>,
    reads: crate::control::Outbox,
    writes: VecDeque<TaggedPacket>,
}

impl Holder {
    fn flush(&mut self, how: &str) {
        if let Some(msg) = self.pending.take() {
            self.seen.lock().unwrap().push(format!("holder:{how}"));
            self.reads.push_control(msg);
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Holder {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;
    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.flush("with-the-packet");
        self.reads.push_back(msg);
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.flush("alone");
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

impl LegacyInterceptor for Holder {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        match leg {
            Leg::Read => {
                self.pending = Some(msg);
                None
            }
            Leg::Write => Some(msg),
        }
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        match leg {
            Leg::Read => {
                self.flush("alone");
                self.reads.pop_control()
            }
            Leg::Write => None,
        }
    }
    fn idle_until_called(&self) -> bool {
        true
    }
}

/// A 0.6 stage that holds a control message until the packet right behind it gets that packet
/// before it is asked for its output, as on the belt; a message handed in alone is still
/// handed on.
#[test]
fn a_control_message_held_for_the_packet_behind_it_is_applied_with_it() {
    let (outcome, old, new) = equivalent(
        |epoch, seen| {
            vec![
                Box::new(Announcer::default()),
                Box::new(Holder {
                    seen: seen.clone(),
                    pending: None,
                    reads: Default::default(),
                    writes: Default::default(),
                }),
                Box::new(Fifo::new("reader", epoch, seen)),
            ]
        },
        |chain, epoch| {
            chain.handle_read(packet(epoch)).unwrap();
            chain.handle_control(Leg::Read, ControlMsg::custom(epoch, Mark(2)));
        },
    );
    same_log(
        &old,
        &new,
        &[
            "holder:with-the-packet",
            "reader:c1",
            "reader:p0",
            "holder:alone",
            "reader:c2",
        ],
    );
    assert_eq!(outcome.read, [0]);
    assert_eq!(outcome.events, [1, 2]);
}

/// A chain inside a chain passes control messages on as a stage does: what leaves its end
/// goes on through the stages beyond it.
#[test]
fn a_chain_inside_a_chain_hands_control_messages_on() {
    let epoch = Instant::now();
    let check = |seen: &Seen, chain: &mut dyn LegacyInterceptor| {
        chain.handle_control(Leg::Read, ControlMsg::custom(epoch, Mark(5)));
        chain.handle_control(Leg::Write, ControlMsg::custom(epoch, Mark(6)));
        assert_eq!(
            *seen.lock().unwrap(),
            ["inner:c5", "outer:c5", "outer:c6", "inner:c6"]
        );
        assert!(chain.poll_chain_event().is_some());
        assert!(chain.poll_control(Leg::Write).is_some());
    };

    let seen: Seen = Arc::default();
    let inner = Belt::new(vec![Box::new(Fifo::new("inner", epoch, &seen))]);
    let mut belt = Belt::new(vec![
        Box::new(inner),
        Box::new(Fifo::new("outer", epoch, &seen)),
    ]);
    check(&seen, &mut belt);

    let seen: Seen = Arc::default();
    let inner: Chain = Chain::new(vec![Box::new(Legacy::new(Fifo::new(
        "inner", epoch, &seen,
    )))]);
    let mut chain: Chain = Chain::new(vec![
        Box::new(Legacy::new(inner)),
        Box::new(Legacy::new(Fifo::new("outer", epoch, &seen))),
    ]);
    check(&seen, &mut chain);
}

/// Counts what it is called with, and records the order of the calls by name.
#[derive(Default)]
struct Probe {
    name: &'static str,
    interest: Option<Interest>,
    calls: Arc<AtomicUsize>,
    log: Seen,
    /// Emits on the write leg for each RTP packet it reads: a packet, ahead or not.
    emit_write: bool,
    emit_ahead: bool,
    /// Takes every RTP packet written and hands them on at the next timeout.
    holds: bool,
    held: Vec<PacketBox<RtpPacket>>,
    /// Discards every RTP packet written.
    discards: bool,
    external: usize,
}

impl Probe {
    fn named(name: &'static str, log: &Seen) -> Self {
        Self {
            name,
            log: log.clone(),
            ..Self::default()
        }
    }

    fn note(&self, what: &str, now: Instant, epoch: Instant) {
        let n = now.saturating_duration_since(epoch).as_millis();
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{what}{n}", self.name));
    }
}

/// Every probe of a test shares this epoch through the packets' `now`: the epoch is the
/// instant of the first packet, so its offsets read as written.
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

impl Interceptor for Probe {
    fn interest(&self) -> Interest {
        self.interest.unwrap_or(Interest::ALL | Interest::EXTERNAL)
    }

    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.note("r", packet.now, epoch());
        if self.emit_write {
            let made = cx.alloc_rtp(rtp::Packet::default());
            if self.emit_ahead {
                cx.emit_write_rtp_ahead(made);
            } else {
                cx.emit_write_rtp(made);
            }
        }
    }

    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.note("w", packet.now, epoch());
        if self.holds {
            self.held.push(packet.take());
        } else if self.discards {
            packet.discard();
        }
    }

    fn handle_timeout(&mut self, _now: Instant, cx: &mut Context<'_>) {
        for packet in self.held.drain(..) {
            cx.emit_write_rtp(packet);
        }
    }

    fn external_input(&mut self, _cx: &mut Context<'_>) {
        self.external += 1;
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

fn rtp_box(chain: &mut Chain, offset: u64) -> PacketBox<RtpPacket> {
    chain.alloc_rtp(ms(epoch(), offset), rtp::Packet::default())
}

/// A stage is visited only with what it is interested in, and a chain whose stages have no
/// external input asks none of them for it.
#[test]
fn a_stage_is_visited_only_with_what_it_is_interested_in() {
    let log: Seen = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut chain: Chain = Chain::new(vec![
        Box::new(Probe {
            interest: Some(Interest::WRITE_RTP),
            calls: calls.clone(),
            ..Probe::named("writer", &log)
        }),
        Box::new(Probe {
            interest: Some(Interest::READ_RTP),
            calls: calls.clone(),
            ..Probe::named("reader", &log)
        }),
    ]);
    assert!(LegacyInterceptor::idle_until_called(&chain));
    let packet = rtp_box(&mut chain, 0);
    chain.read_rtp(packet);
    let packet = rtp_box(&mut chain, 1);
    chain.write_rtp(packet);
    assert_eq!(*log.lock().unwrap(), ["reader:r0", "writer:w1"]);
    for _ in 0..3 {
        let _ = chain.poll_read_packet();
        let _ = chain.poll_write_packet();
        let _ = chain.poll_event();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2, "no other call");
}

/// A stage with external input is asked for it whenever the chain is asked for output and has
/// none.
#[test]
fn a_stage_with_external_input_is_asked_on_every_poll() {
    let log: Seen = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut chain: Chain = Chain::new(vec![Box::new(Probe {
        calls: calls.clone(),
        ..Probe::named("external", &log)
    })]);
    assert!(!LegacyInterceptor::idle_until_called(&chain));
    let packet = rtp_box(&mut chain, 0);
    chain.read_rtp(packet);
    assert!(chain.poll_read_packet().is_some(), "the packet, no ask");
    let before = calls.load(Ordering::Relaxed);
    assert!(chain.poll_read_packet().is_none());
    assert!(chain.poll_write_packet().is_none());
    assert_eq!(calls.load(Ordering::Relaxed), before + 2);
}

/// The ordering rule: the packet visited finishes its walk before what was emitted during the
/// visit starts; `*_ahead` runs first.
#[test]
fn a_visited_packet_finishes_its_walk_before_its_emissions_start() {
    for ahead in [false, true] {
        let log: Seen = Arc::default();
        let mut chain: Chain = Chain::new(vec![
            Box::new(Probe {
                interest: Some(Interest::RTP),
                ..Probe::named("wire", &log)
            }),
            Box::new(Probe {
                interest: Some(Interest::RTP),
                emit_write: true,
                emit_ahead: ahead,
                ..Probe::named("maker", &log)
            }),
            Box::new(Probe {
                interest: Some(Interest::RTP),
                ..Probe::named("app", &log)
            }),
        ]);
        let packet = rtp_box(&mut chain, 5);
        chain.read_rtp(packet);
        let expected: &[&str] = if ahead {
            &["wire:r5", "maker:r5", "wire:w5", "app:r5"]
        } else {
            &["wire:r5", "maker:r5", "app:r5", "wire:w5"]
        };
        assert_eq!(*log.lock().unwrap(), expected, "ahead: {ahead}");
        assert!(matches!(chain.poll_read_packet(), Some(ChainOut::Rtp(_))));
        assert!(matches!(chain.poll_write_packet(), Some(ChainOut::Rtp(_))));
    }
}

/// A packet taken is held, and handed on later passes the stages still ahead of the holder; a
/// packet discarded ends, and its box is kept for the next.
#[test]
fn a_packet_taken_is_held_and_a_packet_discarded_ends() {
    let log: Seen = Arc::default();
    let mut chain: Chain = Chain::new(vec![
        Box::new(Probe {
            interest: Some(Interest::RTP),
            ..Probe::named("wire", &log)
        }),
        Box::new(Probe {
            interest: Some(Interest::RTP),
            holds: true,
            ..Probe::named("holder", &log)
        }),
    ]);
    let packet = rtp_box(&mut chain, 1);
    chain.write_rtp(packet);
    assert!(chain.poll_write_packet().is_none(), "held");
    chain.handle_timeout(ms(epoch(), 2)).unwrap();
    assert_eq!(*log.lock().unwrap(), ["holder:w1", "wire:w1"]);
    assert!(chain.poll_write_packet().is_some());

    let log: Seen = Arc::default();
    let mut chain: Chain = Chain::new(vec![
        Box::new(Probe {
            interest: Some(Interest::RTP),
            ..Probe::named("wire", &log)
        }),
        Box::new(Probe {
            interest: Some(Interest::RTP),
            discards: true,
            ..Probe::named("dropper", &log)
        }),
    ]);
    let packet = rtp_box(&mut chain, 1);
    chain.write_rtp(packet);
    assert!(chain.poll_write_packet().is_none());
    assert_eq!(*log.lock().unwrap(), ["dropper:w1"]);
    assert_eq!(chain.state.out.rtp_pool_len(), 1, "the box is kept");
}

/// A packet that left and was given back is the next packet's box: a chain in steady state
/// does not allocate boxes.
#[test]
fn a_box_given_back_is_used_again() {
    let mut chain = crate::Registry::new().build();
    let packet = chain.alloc_rtp(epoch(), rtp::Packet::default());
    let address = &*packet as *const RtpPacket;
    chain.read_rtp(packet);
    let out = chain
        .poll_read_packet()
        .expect("RTP reaches the application");
    chain.recycle(out);
    let again = chain.alloc_rtp(epoch(), rtp::Packet::default());
    assert_eq!(&*again as *const RtpPacket, address);

    // Through the 0.6 interface too.
    chain.recycle(ChainOut::Rtp(again));
    chain.handle_read(rtp_at(epoch())).unwrap();
    assert!(chain.poll_read().is_some());
    let again = chain.alloc_rtp(epoch(), rtp::Packet::default());
    assert_eq!(&*again as *const RtpPacket, address);
}

/// `Solo` drives one interceptor through the 0.6 interface.
#[test]
fn solo_drives_one_interceptor() {
    let log: Seen = Arc::default();
    let mut solo = Solo::new(Probe {
        interest: Some(Interest::RTP),
        holds: true,
        ..Probe::named("alone", &log)
    });
    solo.handle_write(rtp_at(ms(epoch(), 4))).unwrap();
    assert!(solo.poll_write().is_none());
    assert_eq!(solo.held.len(), 1, "it dereferences to the interceptor");
    solo.holds = false;
    solo.handle_timeout(ms(epoch(), 5)).unwrap();
    assert_eq!(solo.poll_write().map(|p| p.now), Some(ms(epoch(), 4)));
    solo.handle_control(Leg::Write, ControlMsg::custom(epoch(), Mark(1)));
    assert_eq!(
        solo.poll_control(Leg::Write)
            .and_then(|m| m.get::<Mark>().copied()),
        Some(Mark(1))
    );
}

/// Counts the stream calls it gets, and says goodbye (a packet on the write leg) for a stream
/// unbound and not bound again by the time it is asked for its output, as the RTCP session's
/// sender reports do.
#[derive(Default)]
struct Streams {
    moved: Arc<AtomicUsize>,
    unbound: Arc<AtomicUsize>,
    departing: Vec<u32>,
    writes: VecDeque<TaggedPacket>,
    now: Option<Instant>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Streams {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;
    fn handle_read(&mut self, _msg: TaggedPacket) -> Result<(), Error> {
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        None
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.now = Some(msg.now);
        self.writes.push_back(msg);
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        if let (Some(_), Some(now)) = (self.departing.pop(), self.now) {
            self.writes.push_back(packet(now));
        }
        self.writes.pop_front()
    }
}

impl LegacyInterceptor for Streams {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.departing.retain(|ssrc| *ssrc != info.ssrc);
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.unbound.fetch_add(1, Ordering::Relaxed);
        self.departing.push(info.ssrc);
    }
    fn move_local_stream_out(&mut self, _info: &StreamInfo) {
        self.moved.fetch_add(1, Ordering::Relaxed);
    }
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    fn idle_until_called(&self) -> bool {
        true
    }
}

/// What a stream's binding makes an interceptor queue is taken at the next poll, as the 0.6
/// chain's next pass took it: a stream unbound and bound again before then says no goodbye,
/// one only unbound does.
#[test]
fn a_stream_bound_again_before_the_next_poll_says_no_goodbye() {
    let info = StreamInfo {
        ssrc: 7,
        ..Default::default()
    };
    let mut chain: Chain = Chain::new(vec![Box::new(Legacy::new(Streams::default()))]);
    chain.bind_local_stream(&info);
    chain.handle_write(rtp_at(epoch())).unwrap();
    assert!(chain.poll_write().is_some());
    chain.unbind_local_stream(&info);
    chain.bind_local_stream(&info);
    assert!(chain.poll_write().is_none(), "no goodbye");
    chain.unbind_local_stream(&info);
    assert!(chain.poll_write().is_some(), "the goodbye");
}

/// A stream moving out reaches the interceptor as a move, not as an unbind, through the chain
/// and `Legacy`, through `Solo`, and through a chain in a chain.
#[test]
fn a_move_reaches_the_interceptor_through_every_wrapper() {
    let info = StreamInfo::default();
    let check = |moved: &Arc<AtomicUsize>, unbound: &Arc<AtomicUsize>| {
        assert_eq!(
            (
                moved.load(Ordering::Relaxed),
                unbound.load(Ordering::Relaxed)
            ),
            (1, 0)
        );
    };

    let stage = Streams::default();
    let (moved, unbound) = (stage.moved.clone(), stage.unbound.clone());
    let mut chain: Chain = Chain::new(vec![Box::new(Legacy::new(stage))]);
    chain.move_local_stream_out(&info);
    check(&moved, &unbound);

    let stage = Streams::default();
    let (moved, unbound) = (stage.moved.clone(), stage.unbound.clone());
    let mut solo = Solo::new(Legacy::new(stage));
    LegacyInterceptor::move_local_stream_out(&mut solo, &info);
    check(&moved, &unbound);

    let stage = Streams::default();
    let (moved, unbound) = (stage.moved.clone(), stage.unbound.clone());
    let inner: Chain = Chain::new(vec![Box::new(Legacy::new(stage))]);
    let mut outer: Chain = Chain::new(vec![Box::new(Legacy::new(inner))]);
    outer.move_local_stream_out(&info);
    check(&moved, &unbound);
}
