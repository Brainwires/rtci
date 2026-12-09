//! The per-session stage against the 0.6 wrapper it replaces (`PerRtpSession`, kept in
//! `rtp_session::reference`, with a 0.7 instance in `Solo` and the wrapper in `Legacy`): the
//! same instances, handed the same packets and control messages, leave the same output in the
//! same order, and each instance is handed the same things in the same order.
//!
//! What the tests cover, in the order the stage's documentation gives it:
//!
//! - what an instance emits against the packet or message it was handed: ahead, behind, on the
//!   other leg, a packet taken and released later, a message taken and handed on later, an
//!   event for the application;
//! - messages for every session (handed to each instance, on once, replayed to a session made
//!   later) against messages for one session, and the assignment of SSRCs;
//! - the order across sessions: two and three sessions, a stream moving to another session, a
//!   session that loses its last stream;
//! - a 0.6 instance (driven through its own interface) and a 0.7 one; per-session stages beside
//!   single ones in one chain; and the built-in per-transport interceptors of the peer
//!   connection's default chain.

use super::{PerSession, SessionInstance};
use crate::chain::{Chain, Solo, Stage};
use crate::control::{ChainEvent, ControlMsg, Leg, Outbox};
use crate::legacy::{Legacy, LegacyInterceptor};
use crate::rtp_session::reference::PerRtpSession;
use crate::stage::{Context, ControlPass, Interceptor, PacketBox, Pass, RtcpCompound, RtpPacket};
use crate::{
    AttributedPacket, CongestionControlBuilder, Gcc, IntoInterceptor, NackResponderBuilder,
    PacerBuilder, Packet, RTCPFeedback, RTPHeaderExtension, RtcpRandom, RtcpSessionBuilder,
    RtcpSessionControl, RtpSessionAssignment, StreamInfo, TaggedPacket, TwccReceiverBuilder,
    TwccSenderBuilder,
};
use sansio::Protocol;
use shared::TransportContext;
use shared::error::Error;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the instances of one chain were handed, in order, by session.
type Seen = Arc<Mutex<Vec<String>>>;

/// A control message of the tests.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Mark(u64);

fn mark_of(msg: &ControlMsg) -> u64 {
    msg.get::<Mark>().map_or(0, |mark| mark.0)
}

fn other(leg: Leg) -> Leg {
    match leg {
        Leg::Read => Leg::Write,
        Leg::Write => Leg::Read,
    }
}

fn since(epoch: Instant, now: Instant) -> u128 {
    now.saturating_duration_since(epoch).as_micros()
}

fn describe_packet(epoch: Instant, packet: &TaggedPacket) -> String {
    let meta = &packet.message.meta;
    match &packet.message.packet {
        Packet::Rtp(rtp) => format!(
            "rtp {:x}/{} pt{} {}B s{:?} {:?} rtx{:?} twcc{:?} probe{:?} x{} @{}",
            rtp.header.ssrc,
            rtp.header.sequence_number,
            rtp.header.payload_type,
            rtp.payload.len(),
            meta.session(),
            meta.flags,
            meta.rtx_origin,
            meta.twcc_seq,
            meta.probe_cluster,
            meta.extras.len(),
            since(epoch, packet.now),
        ),
        Packet::Rtcp(packets) => format!(
            "rtcp {:?} s{:?} {:?} x{} @{}",
            packets,
            meta.session(),
            meta.flags,
            meta.extras.len(),
            since(epoch, packet.now),
        ),
    }
}

fn describe_control(epoch: Instant, msg: &ControlMsg) -> String {
    format!(
        "{:?} s{:?} mark{} x{} @{}",
        msg.body,
        msg.session,
        mark_of(msg),
        msg.extras.len(),
        since(epoch, msg.now),
    )
}

/// Everything a chain hands out now, in the order a peer connection takes it, under `step`.
fn take_output(chain: &mut Chain, epoch: Instant, step: &str, out: &mut Vec<String>) {
    while let Some(packet) = chain.poll_read() {
        out.push(format!("{step} read {}", describe_packet(epoch, &packet)));
    }
    while let Some(packet) = chain.poll_write() {
        out.push(format!("{step} write {}", describe_packet(epoch, &packet)));
    }
    while let Some(event) = chain.poll_chain_event() {
        out.push(format!(
            "{step} event {}",
            describe_control(epoch, event.control())
        ));
    }
    while let Some(msg) = chain.poll_control(Leg::Write) {
        out.push(format!("{step} written {}", describe_control(epoch, &msg)));
    }
}

/// Fails at the first entry where `old` and `new` differ, with the entries around it.
fn assert_same(what: &str, old: &[String], new: &[String]) {
    let first = old
        .iter()
        .zip(new)
        .position(|(old, new)| old != new)
        .unwrap_or(old.len().min(new.len()));
    if first == old.len() && first == new.len() {
        return;
    }
    let window = |log: &[String]| {
        log[first.saturating_sub(4)..(first + 4).min(log.len())]
            .iter()
            .map(|entry| format!("    {entry}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    panic!(
        "{what}: the 0.6 wrapper and the per-session stage differ at entry {first} \
         ({} and {} entries)\n  0.6 wrapper:\n{}\n  per-session stage:\n{}",
        old.len(),
        new.len(),
        window(old),
        window(new),
    );
}

/// Runs `drive` on the chain `old` builds (the 0.6 wrapper) and on the chain `new` builds (the
/// per-session stage), each with a log of its own, and checks that both handed out the same
/// and that their instances were handed the same; returns the output.
fn equivalent(
    old: impl Fn(&Seen) -> Chain,
    new: impl Fn(&Seen) -> Chain,
    drive: impl Fn(&mut Chain, Instant, &mut Vec<String>),
) -> Vec<String> {
    let epoch = Instant::now();
    let run = |build: &dyn Fn(&Seen) -> Chain| {
        let seen = Seen::default();
        let mut chain = build(&seen);
        let mut out = vec![];
        drive(&mut chain, epoch, &mut out);
        let seen = seen.lock().unwrap().clone();
        (out, seen)
    };
    let (old_out, old_seen) = run(&old);
    let (new_out, new_seen) = run(&new);
    assert_same("what the instances were handed", &old_seen, &new_seen);
    assert_same("what the chain handed out", &old_out, &new_out);
    assert!(!new_seen.is_empty(), "the instances were handed something");
    new_out
}

/// A 0.7 instance that makes something of everything it is handed, in each of the ways an
/// interceptor can: ahead and behind, on either leg, packets and control messages, an event,
/// a packet taken and released later, a control message taken and handed on later.
struct Script {
    session: usize,
    seen: Seen,
    held_writes: VecDeque<PacketBox<RtpPacket>>,
    held_reads: VecDeque<PacketBox<RtpPacket>>,
    made: u64,
}

impl Script {
    fn new(session: usize, seen: &Seen) -> Self {
        Self {
            session,
            seen: seen.clone(),
            held_writes: VecDeque::new(),
            held_reads: VecDeque::new(),
            made: 0,
        }
    }

    fn log(&self, what: String) {
        self.seen
            .lock()
            .unwrap()
            .push(format!("s{}: {what}", self.session));
    }

    /// A control message of its own (its marks are a million apart per session).
    fn mark(&mut self, now: Instant) -> ControlMsg {
        self.made += 1;
        ControlMsg::custom(now, Mark(1_000_000 * (self.session as u64 + 1) + self.made))
    }

    /// An RTP packet of its own.
    fn rtp(&mut self, cx: &mut Context<'_>, ssrc: u32) -> PacketBox<RtpPacket> {
        self.made += 1;
        cx.alloc_rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                ssrc,
                sequence_number: self.made as u16,
                payload_type: 100,
                ..Default::default()
            },
            payload: vec![0u8; 10].into(),
        })
    }

    /// A receiver report of its own.
    fn rtcp(&mut self, cx: &mut Context<'_>) -> PacketBox<RtcpCompound> {
        self.made += 1;
        cx.alloc_rtcp(vec![Box::new(rtcp::receiver_report::ReceiverReport {
            ssrc: 0xAA00 + self.made as u32,
            ..Default::default()
        })])
    }
}

impl Interceptor for Script {
    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        let (ssrc, seq) = (packet.rtp.header.ssrc, packet.rtp.header.sequence_number);
        self.log(format!(
            "read rtp {ssrc:x}/{seq} s{:?}",
            packet.meta.session()
        ));
        match seq % 4 {
            0 => {
                let ahead = self.mark(cx.now());
                cx.emit_control_ahead(Leg::Read, ahead);
                let behind = self.mark(cx.now());
                cx.emit_control(Leg::Read, behind);
            }
            1 => {
                let report = self.rtcp(cx);
                cx.emit_write_rtcp(report);
                let msg = self.mark(cx.now());
                cx.emit_control(Leg::Write, msg);
            }
            2 => {
                self.held_reads.push_back(packet.take());
                let own = self.rtp(cx, 0xEE);
                cx.emit_read_rtp(own);
            }
            _ => {
                let own = self.rtp(cx, 0xEF);
                cx.emit_read_rtp_ahead(own);
                let event = self.mark(cx.now());
                cx.event(ChainEvent::Control(event));
            }
        }
    }

    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {
        let (ssrc, seq) = (packet.rtp.header.ssrc, packet.rtp.header.sequence_number);
        self.log(format!(
            "write rtp {ssrc:x}/{seq} s{:?}",
            packet.meta.session()
        ));
        match seq % 3 {
            0 => self.held_writes.push_back(packet.take()),
            1 => {
                let msg = self.mark(cx.now());
                cx.emit_control(Leg::Write, msg);
            }
            _ => {
                while let Some(held) = self.held_writes.pop_front() {
                    cx.emit_write_rtp(held);
                }
                let msg = self.mark(cx.now());
                cx.emit_control(Leg::Read, msg);
            }
        }
    }

    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {
        self.log(format!(
            "read rtcp {} s{:?}",
            packet.packets.len(),
            packet.meta.session()
        ));
        let msg = self.mark(cx.now());
        cx.emit_control_ahead(Leg::Read, msg);
    }

    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, _cx: &mut Context<'_>) {
        self.log(format!(
            "write rtcp {} s{:?}",
            packet.packets.len(),
            packet.meta.session()
        ));
        if packet.packets.is_empty() {
            packet.discard();
        }
    }

    fn control(&mut self, leg: Leg, msg: ControlPass<'_>, cx: &mut Context<'_>) {
        let mark = mark_of(&msg);
        self.log(format!(
            "{leg:?} control {mark} s{:?} {:?}",
            msg.session, msg.body
        ));
        if mark == 0 {
            return;
        }
        match mark % 6 {
            0 => {
                // Handed on later, behind what it makes now.
                let msg = msg.take();
                let answer = self.mark(cx.now());
                cx.emit_control(leg, answer);
                cx.emit_control(leg, msg);
            }
            1 => msg.discard(),
            2 => {
                let answer = self.mark(cx.now());
                cx.emit_control(other(leg), answer);
                let own = self.rtp(cx, 0xED);
                cx.emit_write_rtp(own);
            }
            3 => {
                let answer = self.mark(cx.now());
                cx.emit_control_ahead(leg, answer);
            }
            _ => {}
        }
    }

    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {
        self.log("timeout".to_owned());
        if let Some(held) = self.held_writes.pop_front() {
            cx.emit_write_rtp(held);
        }
        if let Some(held) = self.held_reads.pop_front() {
            cx.emit_read_rtp(held);
        }
        let read = self.mark(now);
        cx.emit_control(Leg::Read, read);
        let write = self.mark(now);
        cx.emit_control_ahead(Leg::Write, write);
    }

    fn close(&mut self, cx: &mut Context<'_>) {
        self.log("close".to_owned());
        while let Some(held) = self.held_writes.pop_front() {
            cx.emit_write_rtp(held);
        }
    }

    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.log(format!("bind local {:x}", info.ssrc));
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.log(format!("unbind local {:x}", info.ssrc));
    }

    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.log(format!("move local {:x}", info.ssrc));
    }

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.log(format!("bind remote {:x}", info.ssrc));
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.log(format!("unbind remote {:x}", info.ssrc));
    }
}

/// A 0.6 instance with one queue for its packets and control messages, which makes a control
/// message now and then among its packets and keeps or answers some it is handed.
struct Queue06 {
    name: String,
    seen: Seen,
    read: Outbox,
    write: Outbox,
    made: u64,
    base: u64,
}

impl Queue06 {
    fn new(name: String, base: u64, seen: &Seen) -> Self {
        Self {
            name,
            seen: seen.clone(),
            read: Outbox::new(),
            write: Outbox::new(),
            made: 0,
            base,
        }
    }

    fn log(&self, what: String) {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{}: {what}", self.name));
    }

    fn mark(&mut self, now: Instant) -> ControlMsg {
        self.made += 1;
        ControlMsg::custom(now, Mark(self.base + self.made))
    }

    fn outbox(&mut self, leg: Leg) -> &mut Outbox {
        match leg {
            Leg::Read => &mut self.read,
            Leg::Write => &mut self.write,
        }
    }

    fn handle(&mut self, leg: Leg, msg: TaggedPacket) {
        let what = match &msg.message.packet {
            Packet::Rtp(rtp) => format!("rtp {:x}/{}", rtp.header.ssrc, rtp.header.sequence_number),
            Packet::Rtcp(packets) => format!("rtcp {}", packets.len()),
        };
        self.log(format!("{leg:?} {what} s{:?}", msg.message.meta.session()));
        let seq = match &msg.message.packet {
            Packet::Rtp(rtp) => rtp.header.sequence_number,
            Packet::Rtcp(_) => 1,
        };
        let now = msg.now;
        if seq % 5 == 2 {
            let before = self.mark(now);
            self.outbox(leg).push_control(before);
        }
        self.outbox(leg).push_back(msg);
        if seq % 4 == 1 {
            let after = self.mark(now);
            self.outbox(leg).push_control(after);
        }
        if seq % 7 == 3 {
            let other = self.mark(now);
            self.outbox(match leg {
                Leg::Read => Leg::Write,
                Leg::Write => Leg::Read,
            })
            .push_control(other);
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Queue06 {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.handle(Leg::Read, msg);
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.handle(Leg::Write, msg);
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write.pop_front()
    }
    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.log("timeout".to_owned());
        let msg = self.mark(now);
        self.write.push_control(msg);
        self.write.push_back(TaggedPacket {
            now,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(
                rtcp::receiver_report::ReceiverReport {
                    ssrc: 0xBB00 + self.made as u32,
                    ..Default::default()
                },
            )])),
        });
        Ok(())
    }
    fn close(&mut self) -> Result<(), Error> {
        self.log("close".to_owned());
        Ok(())
    }
}

impl LegacyInterceptor for Queue06 {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.log(format!("bind local {:x}", info.ssrc));
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.log(format!("unbind local {:x}", info.ssrc));
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.log(format!("move local {:x}", info.ssrc));
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.log(format!("bind remote {:x}", info.ssrc));
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.log(format!("unbind remote {:x}", info.ssrc));
    }
    /// Keeps some messages, answers others on the other leg, queues others behind what it has.
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        let mark = mark_of(&msg);
        self.log(format!("{leg:?} control {mark} s{:?}", msg.session));
        match mark % 4 {
            _ if mark == 0 => Some(msg),
            0 => {
                let answer = self.mark(msg.now);
                self.outbox(other(leg)).push_control(answer);
                None
            }
            1 => {
                self.outbox(leg).push_control(msg);
                None
            }
            _ => Some(msg),
        }
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        self.outbox(leg).pop_control()
    }
    fn idle_until_called(&self) -> bool {
        true
    }
}

/// A 0.7 single stage that logs what passes it.
struct Tap {
    name: &'static str,
    seen: Seen,
}

impl Tap {
    fn log(&self, what: String) {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{}: {what}", self.name));
    }
}

impl Interceptor for Tap {
    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {
        self.log(format!(
            "read rtp {:x}/{} s{:?}",
            packet.rtp.header.ssrc,
            packet.rtp.header.sequence_number,
            packet.meta.session()
        ));
    }
    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {
        self.log(format!(
            "write rtp {:x}/{} s{:?}",
            packet.rtp.header.ssrc,
            packet.rtp.header.sequence_number,
            packet.meta.session()
        ));
    }
    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, _cx: &mut Context<'_>) {
        self.log(format!("read rtcp s{:?}", packet.meta.session()));
    }
    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, _cx: &mut Context<'_>) {
        self.log(format!("write rtcp s{:?}", packet.meta.session()));
    }
    fn control(&mut self, leg: Leg, msg: ControlPass<'_>, _cx: &mut Context<'_>) {
        self.log(format!(
            "{leg:?} control {} s{:?}",
            mark_of(&msg),
            msg.session
        ));
    }
}

fn stream(ssrc: u32) -> StreamInfo {
    StreamInfo {
        ssrc,
        clock_rate: 90_000,
        mime_type: "video/VP8".to_owned(),
        payload_type: 96,
        ..Default::default()
    }
}

fn rtp_at(now: Instant, ssrc: u32, sequence_number: u16, session: Option<usize>) -> TaggedPacket {
    let mut message = AttributedPacket::new(Packet::Rtp(rtp::Packet {
        header: rtp::header::Header {
            version: 2,
            ssrc,
            sequence_number,
            timestamp: u32::from(sequence_number) * 3_000,
            payload_type: 96,
            ..Default::default()
        },
        payload: vec![0xAB; 200].into(),
    }));
    message.meta.set_session(session);
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message,
    }
}

fn receiver_report(now: Instant, sender: u32, session: Option<usize>) -> TaggedPacket {
    let mut message = AttributedPacket::new(Packet::Rtcp(vec![Box::new(
        rtcp::receiver_report::ReceiverReport {
            ssrc: sender,
            ..Default::default()
        },
    )]));
    message.meta.set_session(session);
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message,
    }
}

fn assignment(now: Instant, session: usize, ssrcs: &[u32]) -> ControlMsg {
    RtpSessionAssignment {
        session,
        ssrcs: ssrcs.to_vec(),
    }
    .into_control(now)
}

/// Local streams 0xA (session 0) and 0xB (session 1), remote 0x1A and 0x1B; packets on both,
/// control messages for one session and for every session on both legs, timeouts; then a third
/// session made later (given the messages it missed), a stream moving to another session, a
/// session that loses its last stream, and the close.
fn two_sessions_and_more(chain: &mut Chain, epoch: Instant, out: &mut Vec<String>) {
    let ms = |n: u64| epoch + Duration::from_millis(n);
    chain.handle_control(Leg::Write, assignment(ms(0), 0, &[0xA, 0x1A]));
    chain.handle_control(Leg::Write, assignment(ms(0), 1, &[0xB, 0x1B]));
    take_output(chain, epoch, "assign", out);
    chain.bind_local_stream(&stream(0xA));
    chain.bind_local_stream(&stream(0xB));
    chain.bind_remote_stream(&stream(0x1A));
    chain.bind_remote_stream(&stream(0x1B));
    take_output(chain, epoch, "bind", out);
    // For every session, on both legs; then for one.
    chain.handle_control(Leg::Write, ControlMsg::custom(ms(1), Mark(100)));
    chain.handle_control(Leg::Read, ControlMsg::custom(ms(1), Mark(102)));
    chain.handle_control(
        Leg::Write,
        ControlMsg::custom(ms(1), Mark(101)).with_session(Some(1)),
    );
    chain.handle_control(
        Leg::Read,
        ControlMsg::custom(ms(1), Mark(105)).with_session(Some(0)),
    );
    take_output(chain, epoch, "controls", out);
    for step in 0..48u16 {
        let now = ms(10 + 10 * u64::from(step));
        let label = format!("step {step}");
        chain.handle_write(rtp_at(now, 0xA, step, None)).unwrap();
        chain.handle_write(rtp_at(now, 0xB, step, None)).unwrap();
        take_output(chain, epoch, &label, out);
        chain.handle_read(rtp_at(now, 0x1A, step, Some(0))).unwrap();
        chain.handle_read(rtp_at(now, 0x1B, step, Some(1))).unwrap();
        if step % 5 == 0 {
            // Untagged: routed by its sender.
            chain.handle_read(receiver_report(now, 0x1B, None)).unwrap();
        }
        take_output(chain, epoch, &label, out);
        if step % 7 == 0 {
            chain.handle_control(
                Leg::Write,
                ControlMsg::custom(now, Mark(200 + u64::from(step))),
            );
            chain.handle_control(
                Leg::Read,
                ControlMsg::custom(now, Mark(300 + u64::from(step))),
            );
        }
        if step % 11 == 4 {
            chain.handle_control(
                Leg::Write,
                ControlMsg::custom(now, Mark(400 + u64::from(step)))
                    .with_session(Some(usize::from(step % 2))),
            );
        }
        take_output(chain, epoch, &label, out);
        if step % 3 == 0 {
            chain.handle_timeout(now).unwrap();
            take_output(chain, epoch, &format!("{label} timeout"), out);
        }
    }
    // A third session, made when its stream is bound: it is given the messages it missed.
    chain.handle_control(Leg::Write, assignment(ms(600), 2, &[0xC]));
    chain.bind_local_stream(&stream(0xC));
    take_output(chain, epoch, "third", out);
    for step in 0..6u16 {
        let now = ms(610 + 10 * u64::from(step));
        chain.handle_write(rtp_at(now, 0xC, step, None)).unwrap();
        chain
            .handle_write(rtp_at(now, 0xA, 100 + step, None))
            .unwrap();
        take_output(chain, epoch, "third", out);
    }
    // 0xB moves to the first session; the second keeps 0x1B.
    chain.handle_control(Leg::Write, assignment(ms(700), 0, &[0xA, 0x1A, 0xB]));
    take_output(chain, epoch, "move", out);
    chain.handle_write(rtp_at(ms(710), 0xB, 200, None)).unwrap();
    chain.handle_timeout(ms(710)).unwrap();
    take_output(chain, epoch, "moved", out);
    // The second session loses its last stream: it goes, and what it had goes on.
    chain.unbind_remote_stream(&stream(0x1B));
    take_output(chain, epoch, "unbind", out);
    chain.handle_write(rtp_at(ms(720), 0xA, 300, None)).unwrap();
    chain
        .handle_read(rtp_at(ms(720), 0x1A, 300, Some(0)))
        .unwrap();
    take_output(chain, epoch, "after", out);
    chain.close().unwrap();
    take_output(chain, epoch, "close", out);
}

/// [`Script`] per session, in the 0.6 wrapper.
fn old_script(seen: &Seen) -> Box<dyn Interceptor> {
    let seen_first = seen.clone();
    let seen = seen.clone();
    Box::new(Legacy::new(PerRtpSession::with_first_for_sessions(
        Solo::new(Script::new(0, &seen_first)),
        move |session| Solo::new(Script::new(session, &seen)),
    )))
}

/// [`Script`] per session, in a per-session stage.
fn new_script(seen: &Seen) -> Stage<Box<dyn Interceptor>> {
    let seen = seen.clone();
    Stage::PerSession(Box::new(PerSession::new(move |session| {
        Script::new(session, &seen).into_session_instance()
    })))
}

/// [`Queue06`] per session, in the 0.6 wrapper.
fn old_queue(seen: &Seen) -> Box<dyn Interceptor> {
    let seen_first = seen.clone();
    let seen = seen.clone();
    Box::new(Legacy::new(PerRtpSession::with_first_for_sessions(
        Queue06::new("q0".to_owned(), 5_000_000, &seen_first),
        move |session| {
            Queue06::new(
                format!("q{session}"),
                5_000_000 + 100_000 * session as u64,
                &seen,
            )
        },
    )))
}

/// [`Queue06`] per session, in a per-session stage.
fn new_queue(seen: &Seen) -> Stage<Box<dyn Interceptor>> {
    let seen = seen.clone();
    Stage::PerSession(Box::new(PerSession::new(move |session| {
        SessionInstance::legacy(Box::new(Queue06::new(
            format!("q{session}"),
            5_000_000 + 100_000 * session as u64,
            &seen,
        )))
    })))
}

/// A 0.7 instance: what it emits, against the packet or message it was handed, and across
/// sessions.
#[test]
fn a_native_instance_hands_on_what_it_makes_as_the_wrapper_did() {
    let out = equivalent(
        |seen| Chain::new(vec![old_script(seen)]),
        |seen| Chain::from_stages(vec![new_script(seen)]),
        two_sessions_and_more,
    );
    assert!(
        out.iter().any(|entry| entry.contains("sSome(2)")),
        "the third session's packets leave tagged with it"
    );
}

/// A 0.6 instance, driven through its own interface.
#[test]
fn a_legacy_instance_hands_on_what_it_makes_as_the_wrapper_did() {
    equivalent(
        |seen| Chain::new(vec![old_queue(seen)]),
        |seen| Chain::from_stages(vec![new_queue(seen)]),
        two_sessions_and_more,
    );
}

/// Per-session stages beside single ones: what one stage holds back until the chain's work is
/// done, and what it hands on ahead of a packet, reaches the stages beyond it in the same
/// order.
#[test]
fn per_session_stages_among_single_ones_keep_the_wrappers_order() {
    let single = |seen: &Seen| -> Box<dyn Interceptor> {
        Box::new(Legacy::new(Queue06::new(
            "relay".to_owned(),
            9_000_000,
            seen,
        )))
    };
    let tap = |seen: &Seen| -> Box<dyn Interceptor> {
        Box::new(Tap {
            name: "tap",
            seen: seen.clone(),
        })
    };
    equivalent(
        |seen| {
            Chain::new(vec![
                old_script(seen),
                single(seen),
                old_queue(seen),
                tap(seen),
            ])
        },
        |seen| {
            Chain::from_stages(vec![
                new_script(seen),
                Stage::Single(single(seen)),
                new_queue(seen),
                Stage::Single(tap(seen)),
            ])
        },
        two_sessions_and_more,
    );
}

/// The same numbers every run, for the RTCP session.
struct Steps(u32);

impl RtcpRandom for Steps {
    fn next_u32(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }
}

const TRANSPORT_CC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

/// A video stream that negotiated transport-wide congestion control and NACK.
fn video(ssrc: u32) -> StreamInfo {
    StreamInfo {
        ssrc,
        clock_rate: 90_000,
        mime_type: "video/VP8".to_owned(),
        payload_type: 96,
        rtcp_feedback: vec![
            RTCPFeedback {
                typ: "transport-cc".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
        ],
        rtp_header_extensions: vec![RTPHeaderExtension {
            uri: TRANSPORT_CC_URI.to_owned(),
            id: 5,
        }],
        ..Default::default()
    }
}

/// The per-transport interceptors of the peer connection's default chain (the RTCP session,
/// the congestion controller, the TWCC sender, the pacer and the TWCC receiver), with the NACK
/// responder between them, as the 0.6 wrappers (`old`) or as per-session stages.
fn default_like(seen: &Seen, old: bool) -> Chain {
    let tap = || Tap {
        name: "application",
        seen: seen.clone(),
    };
    let rtcp = || {
        RtcpSessionBuilder::new()
            .with_cname("equivalence")
            .with_random(Steps(7))
            .with_t_rr_interval(Duration::from_millis(100))
            .build_per_session()
    };
    let cc = |_: usize| {
        CongestionControlBuilder::new(Gcc::new(600_000.0, 50_000.0, 3_000_000.0)).build()
    };
    let pacer = |_: usize| PacerBuilder::new().with_target_bitrate(600_000.0).build();
    if old {
        let mut rtcp = rtcp();
        let first = rtcp(0);
        Chain::new(vec![
            Box::new(Legacy::new(PerRtpSession::with_first_for_sessions(
                first, rtcp,
            ))) as Box<dyn Interceptor>,
            Box::new(Legacy::new(PerRtpSession::with_first_for_sessions(
                Solo::new(cc(0)),
                move |session| Solo::new(cc(session)),
            ))),
            Box::new(Legacy::new(PerRtpSession::new(|| {
                Solo::new(TwccSenderBuilder::new().build())
            }))),
            Box::new(Legacy::new(PerRtpSession::with_first_for_sessions(
                Solo::new(pacer(0)),
                move |session| Solo::new(pacer(session)),
            ))),
            Box::new(NackResponderBuilder::new().build()),
            Box::new(Legacy::new(PerRtpSession::new(|| {
                TwccReceiverBuilder::new().build()
            }))),
            Box::new(tap()),
        ])
    } else {
        let per_session = |stage: PerSession| Stage::PerSession(Box::new(stage));
        let mut rtcp = rtcp();
        Chain::from_stages(vec![
            per_session(PerSession::new(move |session| {
                rtcp(session).into_session_instance()
            })),
            per_session(PerSession::new(move |session| {
                cc(session).into_session_instance()
            })),
            per_session(PerSession::new(|_| {
                TwccSenderBuilder::new().build().into_session_instance()
            })),
            per_session(PerSession::new(move |session| {
                pacer(session).into_session_instance()
            })),
            Stage::Single(Box::new(NackResponderBuilder::new().build())),
            per_session(PerSession::new(|_| {
                TwccReceiverBuilder::new().build().into_session_instance()
            })),
            Stage::Single(Box::new(tap())),
        ])
    }
}

/// Two transports looped back on themselves: what one writes it reads again, 5 ms later, as the
/// remote's (media under the remote's SSRC, one packet in 40 lost; the transport-wide feedback
/// as it is), so each congestion controller hears about its own packets.
fn looped_back(chain: &mut Chain, epoch: Instant, out: &mut Vec<String>) {
    let ms = |n: u64| epoch + Duration::from_millis(n);
    let sessions = [(0usize, 0x10u32, 0x20u32), (1, 0x11, 0x21)];
    for (session, local, remote) in sessions {
        chain.handle_control(Leg::Write, assignment(ms(0), session, &[local, remote]));
        chain.bind_local_stream(&video(local));
        chain.bind_remote_stream(&video(remote));
    }
    chain.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(ms(0)));
    take_output(chain, epoch, "start", out);
    let mut in_flight: VecDeque<TaggedPacket> = VecDeque::new();
    let mut media = 0u32;
    for step in 0..300u16 {
        let now = ms(5 + 5 * u64::from(step));
        let label = format!("step {step}");
        if step % 2 == 0 {
            for (_, local, _) in sessions {
                let mut packet = rtp_at(now, local, step / 2, None);
                if let Packet::Rtp(rtp) = &mut packet.message.packet {
                    rtp.payload = vec![0x5A; 1_000].into();
                }
                chain.handle_write(packet).unwrap();
            }
        }
        // What left last step arrives now.
        while let Some(mut packet) = in_flight.pop_front() {
            packet.now = now;
            chain.handle_read(packet).unwrap();
        }
        chain.handle_timeout(now).unwrap();
        // The wire: each packet that leaves is described, and looped back as the remote's.
        while let Some(packet) = chain.poll_write() {
            out.push(format!("{label} write {}", describe_packet(epoch, &packet)));
            let session = packet.message.meta.session();
            match packet.message.packet {
                Packet::Rtp(mut rtp) => {
                    media += 1;
                    if media.is_multiple_of(40) {
                        continue;
                    }
                    rtp.header.ssrc += 0x10;
                    let mut message = AttributedPacket::new(Packet::Rtp(rtp));
                    message.meta.set_session(session);
                    in_flight.push_back(TaggedPacket {
                        now,
                        transport: TransportContext::default(),
                        message,
                    });
                }
                Packet::Rtcp(packets) => {
                    // Only the transport-wide feedback: the reports name this endpoint's own
                    // SSRCs as senders.
                    let feedback: Vec<Box<dyn rtcp::Packet>> = packets
                        .into_iter()
                        .filter(|p| {
                            p.as_any()
                                .downcast_ref::<rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc>()
                                .is_some()
                        })
                        .collect();
                    if !feedback.is_empty() {
                        let mut message = AttributedPacket::new(Packet::Rtcp(feedback));
                        message.meta.set_session(session);
                        in_flight.push_back(TaggedPacket {
                            now,
                            transport: TransportContext::default(),
                            message,
                        });
                    }
                }
            }
        }
        take_output(chain, epoch, &label, out);
    }
    chain.close().unwrap();
    take_output(chain, epoch, "close", out);
}

/// The built-in per-transport interceptors of the default chain, two transports looped back on
/// themselves (each congestion controller reads the feedback on its own packets): the same
/// packets leave in the same order, with the same transport-wide numbers, and the same targets,
/// reports and events reach the application.
#[test]
fn the_default_chains_per_transport_interceptors_keep_the_wrappers_order() {
    let out = equivalent(
        |seen| default_like(seen, true),
        |seen| default_like(seen, false),
        looped_back,
    );
    assert!(
        out.iter().any(|entry| entry.contains("TransportLayerCc")),
        "feedback was sent"
    );
    assert!(
        out.iter().any(|entry| entry.contains("TargetBitrate")),
        "a target reached the application"
    );
}
