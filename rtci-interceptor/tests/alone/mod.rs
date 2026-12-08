//! One interceptor driven alone, as a chain drives it (shared by the integration tests).
//!
//! A chain hands a control message to an interceptor after it took what the interceptor had
//! ready on that leg, and keeps what the interceptor hands on in that place; it takes packets
//! and control messages in turn. A test that drives one interceptor by hand wraps it in
//! [`Alone`] to see the same order, and reads control messages with `poll_control` beside the
//! packets of `poll_read` / `poll_write`.

#![allow(dead_code)]

use rtci_interceptor::compat::LegacyInterceptor as Interceptor;
use rtci_interceptor::{ControlMsg, Leg, StreamInfo, TaggedPacket};
use sansio::Protocol;
use shared::error::Error;
use std::collections::VecDeque;
use std::time::Instant;

enum Item {
    Packet(TaggedPacket),
    Control(ControlMsg),
}

/// `inner`, with what it handed on queued in order while a control message went through it.
pub struct Alone<I: Interceptor> {
    pub inner: I,
    read: VecDeque<Item>,
    write: VecDeque<Item>,
}

impl<I: Interceptor> Alone<I> {
    pub fn new(inner: I) -> Self {
        Self {
            inner,
            read: VecDeque::new(),
            write: VecDeque::new(),
        }
    }

    fn queue(&mut self, leg: Leg) -> &mut VecDeque<Item> {
        match leg {
            Leg::Read => &mut self.read,
            Leg::Write => &mut self.write,
        }
    }

    /// Takes what `inner` has ready on `leg` onto the queue, control messages and packets in
    /// turn, as a chain collects it.
    fn collect(&mut self, leg: Leg) {
        loop {
            if let Some(msg) = self.inner.poll_control(leg) {
                self.queue(leg).push_back(Item::Control(msg));
                continue;
            }
            let packet = match leg {
                Leg::Read => self.inner.poll_read(),
                Leg::Write => self.inner.poll_write(),
            };
            match packet {
                Some(packet) => self.queue(leg).push_back(Item::Packet(packet)),
                None => return,
            }
        }
    }

    /// The next packet: the first queued, whatever control messages are queued before it,
    /// else `inner`'s.
    fn pop_packet(&mut self, leg: Leg) -> Option<TaggedPacket> {
        let queue = self.queue(leg);
        if let Some(index) = queue
            .iter()
            .position(|item| matches!(item, Item::Packet(_)))
        {
            return match queue.remove(index) {
                Some(Item::Packet(packet)) => Some(packet),
                _ => None,
            };
        }
        match leg {
            Leg::Read => self.inner.poll_read(),
            Leg::Write => self.inner.poll_write(),
        }
    }

    /// Everything handed on along `leg` now, control messages and packets in turn.
    pub fn drain(&mut self, leg: Leg) -> (Vec<TaggedPacket>, Vec<ControlMsg>) {
        let (mut packets, mut controls) = (vec![], vec![]);
        loop {
            if let Some(msg) = self.poll_control(leg) {
                controls.push(msg);
            } else if let Some(packet) = self.pop_packet(leg) {
                packets.push(packet);
            } else {
                return (packets, controls);
            }
        }
    }
}

impl<I: Interceptor> Protocol<TaggedPacket, TaggedPacket, ()> for Alone<I> {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.inner.handle_read(msg)
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.pop_packet(Leg::Read)
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.inner.handle_write(msg)
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.pop_packet(Leg::Write)
    }
    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.inner.handle_timeout(now)
    }
    fn poll_timeout(&mut self) -> Option<Instant> {
        self.inner.poll_timeout()
    }
    fn close(&mut self) -> Result<(), Error> {
        self.inner.close()
    }
}

impl<I: Interceptor> Interceptor for Alone<I> {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.inner.bind_local_stream(info);
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.inner.unbind_local_stream(info);
    }
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.inner.move_local_stream_out(info);
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.inner.bind_remote_stream(info);
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.inner.unbind_remote_stream(info);
    }
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        self.collect(leg);
        if let Some(msg) = self.inner.handle_control(leg, msg) {
            self.queue(leg).push_back(Item::Control(msg));
        }
        None
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        if self.queue(leg).is_empty() {
            return self.inner.poll_control(leg);
        }
        match self.queue(leg).front() {
            Some(Item::Control(_)) => match self.queue(leg).pop_front() {
                Some(Item::Control(msg)) => Some(msg),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Marks an inbound packet for [`Announcer`]: the target (and minimum) the congestion
/// controller announces with it.
#[derive(Debug, Clone, Copy)]
pub struct Announce {
    pub bits_per_second: f64,
    pub minimum: Option<f64>,
}

/// Put wire-most, does with an inbound packet marked [`Announce`] what the congestion
/// controller does with the feedback that moved its estimate: hands the target on right ahead
/// of the packet, in the same walk, so an interceptor that reads both takes them together.
#[derive(Default)]
pub struct Announcer {
    read: VecDeque<Item>,
    write: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Announcer {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Error> {
        if let Some(announce) = msg.message.custom::<Announce>().copied() {
            msg.message.meta.extras.remove::<Announce>();
            let mut target = ControlMsg::new(
                msg.now,
                rtci_interceptor::TargetBitrateChanged {
                    bits_per_second: announce.bits_per_second,
                },
            );
            if let Some(bits_per_second) = announce.minimum {
                target.add(rtci_interceptor::MinimumTarget { bits_per_second });
            }
            self.read.push_back(Item::Control(target));
        }
        self.read.push_back(Item::Packet(msg));
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        let index = self
            .read
            .iter()
            .position(|item| matches!(item, Item::Packet(_)))?;
        match self.read.remove(index) {
            Some(Item::Packet(packet)) => Some(packet),
            _ => None,
        }
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.write.push_back(msg);
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write.pop_front()
    }
}

impl Interceptor for Announcer {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        if leg == Leg::Write || !matches!(self.read.front(), Some(Item::Control(_))) {
            return None;
        }
        match self.read.pop_front() {
            Some(Item::Control(msg)) => Some(msg),
            _ => None,
        }
    }
}
