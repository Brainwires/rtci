//! The control lane: connection-level messages that travel the chain beside the packets.
//!
//! # Why a lane of its own
//!
//! A bandwidth estimate, a probe request, a pacer flush or an RTCP session setting is not a
//! packet and is often made when no packet is going its way. Up to 0.6 such a message rode in
//! the attributes of an empty RTCP packet, a "carrier", which every interceptor and the peer
//! connection had to recognise and drop. A [`ControlMsg`] travels the same legs in the same
//! order as the packets, so it still passes every interceptor between where it is made and the
//! end of its leg, but it is never a packet: nothing has to tell it from one, and an empty
//! compound RTCP packet means nothing special any more.
//!
//! # How it travels
//!
//! - Into the chain: [`Interceptor::handle_control`](crate::Chain::handle_control) on the
//!   chain, with the [`Leg`] it travels.
//! - Through an interceptor: the chain hands it to `handle_control`, whose default hands it
//!   on unchanged. An interceptor that acts on it reads it there and hands it on (changed, if
//!   it adjusts what it says, as the pacer sets a target to zero while it pauses the source) or
//!   keeps it (`None`), as the RTCP session keeps the settings meant for it.
//! - Made by an interceptor: [`Interceptor::poll_control`](crate::Chain::poll_control),
//!   which the chain asks for each leg right after the interceptor's packets on that leg.
//! - Out of the chain: what passed every interceptor of the write leg is dropped (it was for
//!   the interceptors); what passed every interceptor of the read leg is handed out as a
//!   [`ChainEvent`] ([`Interceptor::poll_chain_event`](crate::Chain::poll_event)).
//!
//! # Order
//!
//! A control message keeps its place among the packets: an interceptor hands on what it had
//! ready when the message arrived before the message itself, and what it hands on from
//! `poll_control` and `poll_read` / `poll_write` is taken in turn, a control message first,
//! until it has nothing on the leg. An interceptor that queues packets and control messages in
//! one queue, handing out a control message only when no packet is queued before it (and a
//! packet whatever is queued before it), therefore hands them on in the order it queued them,
//! as a carrier queued among packets left in order before. See the chain's documentation
//! (`chain.rs`) for the walk.

use crate::packet::{Extra, Extras, TargetBitrateChanged};
use std::any::Any;
use std::sync::Arc;
use std::time::Instant;

/// The RTP session (the transport) a packet or control message belongs to, numbered from zero
/// per peer connection. See [`RtpSession`](crate::RtpSession).
pub type SessionId = usize;

/// The two directions of the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Leg {
    /// From the network to the application.
    Read,
    /// From the application to the network.
    Write,
}

macro_rules! controls {
    ($( $(#[$doc:meta])* $variant:ident($ty:ty), )*) => {
        /// What a [`ControlMsg`] says: one variant for each control message the crate's
        /// interceptors make or read, and [`Control::Custom`] for anything else.
        ///
        /// Each built-in variant holds the type that was carried in a carrier's attributes
        /// in 0.6, and converts from it ([`From`]), so `ControlMsg::new(now, value)` makes a
        /// message of any of them. Read a value with [`ControlMsg::get`], which finds it
        /// whether it is the message's body or a companion attached on the way.
        #[derive(Debug, Clone)]
        #[non_exhaustive]
        pub enum Control {
            $( $(#[$doc])* $variant($ty), )*
            /// Anything else: an application's own control message, or one of the crate's
            /// that is not public. Read it with [`ControlMsg::get`].
            Custom(Extra),
        }

        $(
            impl From<$ty> for Control {
                fn from(value: $ty) -> Self {
                    Self::$variant(value)
                }
            }
        )*

        impl Control {
            /// The value the message holds, to be read by type.
            pub fn as_any(&self) -> &(dyn Any + Send + Sync) {
                match self {
                    $( Self::$variant(value) => value, )*
                    Self::Custom(value) => value.as_ref(),
                }
            }

            /// The value the message holds, to be changed in place; `None` for a
            /// [`Control::Custom`] value shared with another message.
            pub fn as_any_mut(&mut self) -> Option<&mut (dyn Any + Send + Sync)> {
                match self {
                    $( Self::$variant(value) => Some(value), )*
                    Self::Custom(value) => Arc::get_mut(value),
                }
            }
        }
    };
}

controls! {
    /// The SSRCs of an RTP session ([`RtpSessionAssignment`](crate::RtpSessionAssignment)),
    /// written by the peer connection; every per-session stage
    /// ([`Registry::with_per_session`](crate::Registry::with_per_session)) takes note and hands
    /// it on.
    SessionAssignment(crate::RtpSessionAssignment),
    /// The transport moved to another selected candidate pair
    /// ([`PathChanged`](crate::PathChanged)), read leg.
    PathChanged(crate::PathChanged),
    /// The congestion controller's target, as lowered on the way to the application
    /// ([`TargetBitrateChanged`]), read leg.
    TargetBitrate(TargetBitrateChanged),
    /// The congestion controller's own estimate ([`SendEstimate`](crate::SendEstimate)): a
    /// companion of a [`Control::TargetBitrate`].
    SendEstimate(crate::SendEstimate),
    /// The estimator's floor ([`MinimumTarget`](crate::MinimumTarget)): a companion of a
    /// [`Control::TargetBitrate`].
    MinimumTarget(crate::MinimumTarget),
    /// The NACK responder's retransmission reserve
    /// ([`RetransmissionReserve`](crate::RetransmissionReserve)), write leg.
    RetransmissionReserve(crate::RetransmissionReserve),
    /// The controller's target while the pacer pauses the source
    /// ([`PacerPause`](crate::PacerPause)): a companion of a [`Control::TargetBitrate`] of zero.
    PacerPause(crate::PacerPause),
    /// Media the pacer discarded ([`PacerDiscard`](crate::PacerDiscard)), read leg.
    PacerDiscard(crate::PacerDiscard),
    /// The pacer gave its queue up ([`PacerFlush`](crate::PacerFlush)), read leg.
    PacerFlush(crate::PacerFlush),
    /// The streams' weights in the pacer's share ([`PacerPriorities`](crate::PacerPriorities)),
    /// write leg.
    PacerPriorities(crate::PacerPriorities),
    /// The local streams that may not send ([`StreamsNotSending`](crate::StreamsNotSending)),
    /// write leg.
    StreamsNotSending(crate::StreamsNotSending),
    /// Retransmissions that left the pacer or were dropped there
    /// ([`RetransmissionsLeft`](crate::RetransmissionsLeft)), read leg.
    RetransmissionsLeft(crate::RetransmissionsLeft),
    /// What transport-wide feedback reported on the retransmissions
    /// ([`RetransmissionsReported`](crate::RetransmissionsReported)), read leg.
    RetransmissionsReported(crate::RetransmissionsReported),
    /// A probe cluster the congestion controller asks for
    /// ([`ProbeRequest`](crate::ProbeRequest)), read leg.
    Probe(crate::ProbeRequest),
    /// How much padding a probe cluster needs ([`ProbeFill`](crate::ProbeFill)): a companion
    /// of a [`Control::Probe`].
    ProbeFill(crate::ProbeFill),
    /// A setting of the NACK interceptors ([`NackControl`](crate::NackControl)), write leg.
    Nack(crate::NackControl),
    /// A TMMBR request of the application ([`TmmbrControl`](crate::TmmbrControl)), write leg.
    Tmmbr(crate::TmmbrControl),
    /// The ECN codepoints of the streams sent ([`FlowCodepoints`](crate::FlowCodepoints)),
    /// write leg.
    FlowCodepoints(crate::FlowCodepoints),
    /// A flow the RTP circuit breaker ceased or restarted
    /// ([`CircuitBreakerNotice`](crate::CircuitBreakerNotice)), read leg.
    CircuitBreaker(crate::CircuitBreakerNotice),
    /// A setting of the RTCP session ([`RtcpSessionControl`](crate::RtcpSessionControl)),
    /// write leg.
    RtcpSession(crate::RtcpSessionControl),
    /// What the RTCP session learned ([`RtcpSessionEvent`](crate::RtcpSessionEvent)), read leg.
    RtcpSessionEvent(crate::RtcpSessionEvent),
    /// The RTCP session's reporting interval
    /// ([`RtcpReportingInterval`](crate::RtcpReportingInterval)), read leg.
    RtcpReportingInterval(crate::RtcpReportingInterval),
    /// The RTCP session's bandwidth share
    /// ([`RtcpBandwidthShare`](crate::RtcpBandwidthShare)), read leg.
    RtcpBandwidthShare(crate::RtcpBandwidthShare),
    /// A pause or resume the application asks for
    /// ([`PauseResumeControl`](crate::PauseResumeControl)), write leg.
    PauseResume(crate::PauseResumeControl),
    /// A playout delay for the adaptive jitter buffer
    /// ([`JitterBufferControl`](crate::JitterBufferControl)), write leg.
    JitterBuffer(crate::JitterBufferControl),
    /// The ULPFEC decoder's totals ([`UlpfecReceiveStats`](crate::UlpfecReceiveStats)), read
    /// leg.
    UlpfecReceiveStats(crate::UlpfecReceiveStats),
}

/// A control message on its way through the chain.
///
/// `body` is what it says; `extras` holds companions an interceptor attached on the way (the
/// pacer's [`PacerPause`](crate::PacerPause) beside a target of zero, its
/// [`ProbeFill`](crate::ProbeFill) beside a probe request), in the order attached.
/// [`get`](Self::get) reads a value by type wherever it is.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ControlMsg {
    /// When it was made: what an interceptor acting on it takes as the time.
    pub now: Instant,
    /// The RTP session it is for, or `None` for every session (a per-session stage,
    /// [`Registry::with_per_session`](crate::Registry::with_per_session), gives such a message
    /// to each of its instances and hands it on once).
    pub session: Option<SessionId>,
    /// What it says.
    pub body: Control,
    /// Companions attached on the way, by type.
    pub extras: Extras,
}

impl ControlMsg {
    /// A message for every session, made at `now`.
    pub fn new(now: Instant, body: impl Into<Control>) -> Self {
        Self {
            now,
            session: None,
            body: body.into(),
            extras: Extras::new(),
        }
    }

    /// A message whose body is a value of the application's own ([`Control::Custom`]).
    pub fn custom<T: Any + Send + Sync>(now: Instant, value: T) -> Self {
        Self::new(now, Control::Custom(Arc::new(value)))
    }

    /// The message for RTP session `session` (or for every session), taking ownership.
    pub fn with_session(mut self, session: Option<SessionId>) -> Self {
        self.session = session;
        self
    }

    /// Attaches the companion `value`, taking ownership.
    pub fn with<T: Any + Send + Sync>(mut self, value: T) -> Self {
        self.extras.add(value);
        self
    }

    /// Attaches the companion `value` after what is attached.
    pub fn add<T: Any + Send + Sync>(&mut self, value: T) -> &mut Self {
        self.extras.add(value);
        self
    }

    /// The value of type `T`: the body when it is one, else the first companion of that type.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.body
            .as_any()
            .downcast_ref::<T>()
            .or_else(|| self.extras.get::<T>())
    }

    /// Whether the body or a companion is of type `T`.
    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        self.get::<T>().is_some()
    }

    /// The body as `T`, to be changed in place.
    pub fn body_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        self.body
            .as_any_mut()
            .and_then(|value| value.downcast_mut::<T>())
    }

    /// Changes every value of type `T` in place, the body's and the companions' (a companion
    /// shared with a copy of the message is copied first).
    pub fn update<T: Any + Send + Sync + Clone>(&mut self, mut change: impl FnMut(&mut T)) {
        if let Some(value) = self.body_mut::<T>() {
            change(value);
        }
        self.extras.update::<T>(change);
    }
}

/// What a chain hands the application: see
/// [`Interceptor::poll_chain_event`](crate::Chain::poll_event).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ChainEvent {
    /// A control message that passed every interceptor of the read leg: a target, a discard
    /// or flush of the pacer, a circuit breaker's notice, an event of the RTCP session, the
    /// ULPFEC decoder's totals, or an application's own.
    Control(ControlMsg),
}

impl ChainEvent {
    /// The control message.
    pub fn control(&self) -> &ControlMsg {
        match self {
            Self::Control(msg) => msg,
        }
    }

    /// The control message, taking ownership.
    pub fn into_control(self) -> ControlMsg {
        match self {
            Self::Control(msg) => msg,
        }
    }
}

/// What a stage hands on along one leg, packets and control messages in the order they were
/// queued: a stage that made a carrier among its packets in 0.6 queues a control message there
/// now. The chain takes them in turn, [`pop_control`](Self::pop_control) (the next control
/// message, while no packet is queued before it) then [`pop_front`](Self::pop_front) (the next
/// packet), so they leave in the order queued; a test that drives the stage by hand and takes
/// its packets first still gets every packet.
#[derive(Default)]
pub(crate) struct Outbox {
    items: std::collections::VecDeque<Out>,
}

pub(crate) enum Out {
    Packet(crate::TaggedPacket),
    Control(ControlMsg),
}

impl Outbox {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Queues a packet (with the first push reserving room for one only, as `enqueue` does).
    pub(crate) fn push_back(&mut self, packet: crate::TaggedPacket) {
        crate::enqueue(&mut self.items, Out::Packet(packet));
    }

    /// Queues a control message behind what is queued.
    pub(crate) fn push_control(&mut self, msg: ControlMsg) {
        crate::enqueue(&mut self.items, Out::Control(msg));
    }

    /// The next packet, whatever control messages are queued before it.
    pub(crate) fn pop_front(&mut self) -> Option<crate::TaggedPacket> {
        let index = match self.items.front() {
            None => return None,
            Some(Out::Packet(_)) => 0,
            Some(Out::Control(_)) => self
                .items
                .iter()
                .position(|item| matches!(item, Out::Packet(_)))?,
        };
        match self.items.remove(index) {
            Some(Out::Packet(packet)) => Some(packet),
            _ => None,
        }
    }

    /// The next control message, unless a packet is queued before it.
    pub(crate) fn pop_control(&mut self) -> Option<ControlMsg> {
        if !matches!(self.items.front(), Some(Out::Control(_))) {
            return None;
        }
        match self.items.pop_front() {
            Some(Out::Control(msg)) => Some(msg),
            _ => None,
        }
    }

    /// The first item queued, packet or control message.
    pub(crate) fn pop(&mut self) -> Option<Out> {
        self.items.pop_front()
    }

    /// Whether nothing is queued.
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many places the queue has room for.
    pub(crate) fn capacity(&self) -> usize {
        self.items.capacity()
    }

    /// How many packets and control messages are queued.
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    /// The packets queued, in order.
    pub(crate) fn packets(&self) -> impl Iterator<Item = &crate::TaggedPacket> {
        self.items.iter().filter_map(|item| match item {
            Out::Packet(packet) => Some(packet),
            Out::Control(_) => None,
        })
    }
}

/// One interceptor driven alone, as a chain drives it, for the unit tests (the integration
/// tests have the same in `tests/alone`): a control message an interceptor hands on is kept in
/// its place after what the interceptor had ready, and packets and control messages are taken
/// in turn.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod alone {
    use crate::legacy::LegacyInterceptor as Interceptor;
    use crate::{ControlMsg, Leg, StreamInfo, TaggedPacket};
    use sansio::Protocol;
    use shared::error::Error;
    use std::collections::VecDeque;
    use std::time::Instant;

    enum Item {
        Packet(TaggedPacket),
        Control(ControlMsg),
    }

    /// `inner`, with what it handed on queued in order while a control message went through it.
    pub(crate) struct Alone<I: Interceptor> {
        pub(crate) inner: I,
        read: VecDeque<Item>,
        write: VecDeque<Item>,
    }

    impl<I: Interceptor> Alone<I> {
        pub(crate) fn new(inner: I) -> Self {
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

        /// Takes what `inner` has ready on `leg` onto the queue, control messages and packets
        /// in turn, as a chain collects it.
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
        pub(crate) fn drain(&mut self, leg: Leg) -> (Vec<TaggedPacket>, Vec<ControlMsg>) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PacerPause, ProbeFill, ProbeRequest, TaggedPacket};

    #[derive(Debug, PartialEq)]
    struct Mine(u8);

    #[test]
    fn a_value_is_found_as_the_body_or_as_a_companion() {
        let now = Instant::now();
        let msg = ControlMsg::new(
            now,
            ProbeRequest {
                cluster: 1,
                bits_per_second: 1e6,
                octets: 1000,
            },
        )
        .with(ProbeFill {
            cluster: 1,
            octets: 400,
        });
        assert!(matches!(msg.body, Control::Probe(_)));
        assert_eq!(msg.get::<ProbeRequest>().map(|r| r.cluster), Some(1));
        assert_eq!(msg.get::<ProbeFill>().map(|f| f.octets), Some(400));
        assert!(!msg.contains::<PacerPause>());

        let custom = ControlMsg::custom(now, Mine(3)).with_session(Some(2));
        assert_eq!(custom.get::<Mine>(), Some(&Mine(3)));
        assert_eq!(custom.session, Some(2));
    }

    #[test]
    fn an_update_changes_the_body_and_the_companions() {
        let mut msg = ControlMsg::new(
            Instant::now(),
            TargetBitrateChanged {
                bits_per_second: 1_000.0,
            },
        );
        msg.update::<TargetBitrateChanged>(|target| target.bits_per_second = 0.0);
        assert_eq!(
            msg.get::<TargetBitrateChanged>().map(|t| t.bits_per_second),
            Some(0.0)
        );
        msg.add(PacerPause {
            target_bits_per_second: 5.0,
        });
        msg.update::<PacerPause>(|pause| pause.target_bits_per_second = 6.0);
        assert_eq!(
            msg.get::<PacerPause>().map(|p| p.target_bits_per_second),
            Some(6.0)
        );
    }

    #[test]
    fn an_outbox_hands_packets_and_controls_on_in_the_order_queued() {
        let now = Instant::now();
        let packet = || TaggedPacket {
            now,
            transport: Default::default(),
            message: crate::AttributedPacket::new(crate::Packet::Rtp(Default::default())),
        };
        let mut outbox = Outbox::new();
        outbox.push_back(packet());
        outbox.push_control(ControlMsg::custom(now, Mine(1)));
        outbox.push_back(packet());
        assert_eq!(outbox.len(), 3);
        assert_eq!(outbox.packets().count(), 2);
        // Taken as the chain takes them, a control message first: in the order queued.
        assert!(outbox.pop_control().is_none(), "a packet is first");
        assert!(outbox.pop_front().is_some());
        assert!(
            outbox.pop_control().is_some(),
            "the control message is next"
        );
        assert!(outbox.pop_control().is_none());
        assert!(outbox.pop_front().is_some());
        assert!(outbox.is_empty());

        // Packets taken alone are every packet, the control message left for later.
        outbox.push_back(packet());
        outbox.push_control(ControlMsg::custom(now, Mine(2)));
        outbox.push_back(packet());
        assert!(outbox.pop_front().is_some());
        assert!(outbox.pop_front().is_some(), "past the control message");
        assert!(outbox.pop_front().is_none());
        assert!(outbox.pop_control().is_some());
        assert!(outbox.is_empty());
    }
}
