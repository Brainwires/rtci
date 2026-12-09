//! The 0.6 interceptor interface, and the adapter that drives a 0.6 interceptor in a 0.7 chain.
//!
//! In 0.6 an interceptor was a [`sansio::Protocol`] over [`TaggedPacket`]: the chain handed it a
//! packet with `handle_read` / `handle_write` and took what it had ready from `poll_read` /
//! `poll_write`. [`LegacyInterceptor`] is that trait, kept so that the built-in interceptors not
//! moved to [`Interceptor`](crate::Interceptor) yet, an application's own and the tests written
//! against 0.6 keep working. `Legacy` makes one an [`Interceptor`](crate::Interceptor), and
//! `Solo` does the opposite: it drives a 0.7 interceptor as a 0.6 one, alone.

use crate::control::{ChainEvent, ControlMsg, Leg};
use crate::packet::{Packet, TaggedPacket};
use crate::stage::{
    Boxed, Context, ControlPass, Interceptor, Interest, Pass, RtcpCompound, RtpPacket,
};
use crate::stream_info::StreamInfo;
use std::time::Instant;

/// An interceptor written against the 0.6 interface: a [`sansio::Protocol`] over
/// [`TaggedPacket`] with the stream calls and the control lane. Drive one in a chain with
/// `Legacy`; a chain is one too (its `TaggedPacket` interface).
///
/// # The contract
///
/// **What `handle_*` takes in, `poll_*` gives back.** The chain hands you a packet, then asks what
/// you have ready; whatever you return is what the next interceptor receives. So an interceptor
/// that passes packets through still needs a queue — take the packet in `handle_read`, hand it
/// back from `poll_read`.
///
/// | To | Do |
/// |---|---|
/// | pass a packet through | queue it in `handle_*`, return it from `poll_*` |
/// | transform it | queue the modified packet |
/// | drop or delay it | queue nothing; a delayed one is queued later, from `handle_timeout` |
/// | generate one | queue it whenever you like; it joins the walk from `poll_*` |
/// | act on a timer | `handle_timeout`, and report the deadline from `poll_timeout` |
/// | read a control message | [`handle_control`](Self::handle_control); it goes on by default |
/// | send a control message | queue it, hand it out from [`poll_control`](Self::poll_control) |
pub trait LegacyInterceptor:
    sansio::Protocol<
        TaggedPacket,
        TaggedPacket,
        (),
        Rout = TaggedPacket,
        Wout = TaggedPacket,
        Eout = (),
        Time = Instant,
        Error = shared::error::Error,
    > + Send
    + Sync
{
    /// Wraps this interceptor in an outer one built by `f`, for nested (`#[next]`-field)
    /// interceptors written with the [`Interceptor`](derive@crate::Interceptor) derive.
    fn with<O, F>(self, f: F) -> O
    where
        Self: Sized,
        F: FnOnce(Self) -> O,
        O: LegacyInterceptor,
    {
        f(self)
    }

    /// A local stream this endpoint now sends.
    fn bind_local_stream(&mut self, info: &StreamInfo);

    /// A local stream this endpoint no longer sends.
    fn unbind_local_stream(&mut self, info: &StreamInfo);

    /// The local stream `info` moves to another RTP session: it leaves this one without
    /// ending (no RTCP BYE). Unbinds it by default.
    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.unbind_local_stream(info);
    }

    /// A remote stream this endpoint now receives.
    fn bind_remote_stream(&mut self, info: &StreamInfo);

    /// A remote stream this endpoint no longer receives.
    fn unbind_remote_stream(&mut self, info: &StreamInfo);

    /// A control message travelling `leg` reaches this interceptor. What it returns goes on
    /// along `leg`: the message as it came (the default), changed, or `None` to keep it here.
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        let _ = leg;
        Some(msg)
    }

    /// A control message this interceptor made for `leg`, if it has one ready; `None` by
    /// default. An interceptor that queues packets and control messages in one queue hands out
    /// a control message only while no packet queued before it waits.
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        let _ = leg;
        None
    }

    /// What a chain hands the application: by default the control messages
    /// [`poll_control`](Self::poll_control) hands out for the read leg.
    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        self.poll_control(Leg::Read).map(ChainEvent::Control)
    }

    /// Whether everything `poll_read`, `poll_write` and `poll_control` hand out was queued by a
    /// call the chain made into this interceptor (or into another of the same chain it shares
    /// state with). `false` by default: an interceptor whose output can appear from outside the
    /// chain is asked for it whenever the chain is asked for output.
    fn idle_until_called(&self) -> bool {
        false
    }

    /// Whether a `poll_read` now would return `None` and change nothing. `false` (the default)
    /// when it cannot tell.
    fn read_quiescent(&self) -> bool {
        false
    }

    /// Whether a `poll_write` now would return `None` and change nothing.
    fn write_quiescent(&self) -> bool {
        false
    }
}

impl<P: LegacyInterceptor + ?Sized> LegacyInterceptor for Box<P> {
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
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        (**self).handle_control(leg, msg)
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        (**self).poll_control(leg)
    }
    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        (**self).poll_chain_event()
    }
    fn idle_until_called(&self) -> bool {
        (**self).idle_until_called()
    }
    fn read_quiescent(&self) -> bool {
        (**self).read_quiescent()
    }
    fn write_quiescent(&self) -> bool {
        (**self).write_quiescent()
    }
}

/// A borrowed 0.6 interceptor is one too, as `sansio::Protocol` does for `&mut P`.
impl<P: LegacyInterceptor + ?Sized> LegacyInterceptor for &mut P {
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
    fn handle_control(&mut self, leg: Leg, msg: ControlMsg) -> Option<ControlMsg> {
        (**self).handle_control(leg, msg)
    }
    fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
        (**self).poll_control(leg)
    }
    fn poll_chain_event(&mut self) -> Option<ChainEvent> {
        (**self).poll_chain_event()
    }
    fn idle_until_called(&self) -> bool {
        (**self).idle_until_called()
    }
    fn read_quiescent(&self) -> bool {
        (**self).read_quiescent()
    }
    fn write_quiescent(&self) -> bool {
        (**self).write_quiescent()
    }
}

/// What a 0.6 interceptor handed out on one leg, in the order handed.
enum Out {
    Packet(TaggedPacket),
    Control(ControlMsg),
}

/// A 0.6 interceptor ([`LegacyInterceptor`]) driven as a 0.7 [`Interceptor`].
///
/// For each packet it is visited with, the adapter unboxes the packet into a `TaggedPacket`,
/// hands it to `handle_read` / `handle_write`, and takes everything the interceptor hands out:
/// the first packet of the same kind goes on in the visited packet's box, what came before it
/// goes on ahead of it, what came after it and what the interceptor made for the other leg is
/// emitted behind it. A control message goes on when `handle_control` hands it back. Each
/// stage this way costs a conversion per packet in and out, and no allocation once the chain
/// has boxes to reuse.
///
/// An interceptor that is not [`idle_until_called`](LegacyInterceptor::idle_until_called) is
/// interested in external input ([`Interest::EXTERNAL`]): the chain asks it for what it has
/// whenever the chain is asked for output and has none, as a 0.6 chain polled every
/// interceptor on every pass.
pub struct Legacy<P> {
    inner: P,
    /// Not idle until called: anything may be ready before a call.
    external: bool,
    /// A stream was bound or unbound since it was last drained.
    pending: bool,
    /// A control message was handed to it since it was last drained.
    deferred: bool,
    /// What it handed out on the leg being visited, kept between calls for its buffer.
    scratch: Vec<Out>,
}

impl<P: LegacyInterceptor> Legacy<P> {
    /// Drives `inner` as an [`Interceptor`].
    pub fn new(inner: P) -> Self {
        let external = !inner.idle_until_called();
        Self {
            inner,
            external,
            pending: false,
            deferred: false,
            scratch: Vec::new(),
        }
    }
}

impl<P> Legacy<P> {
    /// The 0.6 interceptor.
    pub fn inner(&self) -> &P {
        &self.inner
    }

    /// The 0.6 interceptor.
    pub fn inner_mut(&mut self) -> &mut P {
        &mut self.inner
    }

    /// The 0.6 interceptor, taking ownership.
    pub fn into_inner(self) -> P {
        self.inner
    }
}

fn poll_packet<P: LegacyInterceptor>(inner: &mut P, leg: Leg) -> Option<TaggedPacket> {
    match leg {
        Leg::Read => inner.poll_read(),
        Leg::Write => inner.poll_write(),
    }
}

fn other(leg: Leg) -> Leg {
    match leg {
        Leg::Read => Leg::Write,
        Leg::Write => Leg::Read,
    }
}

impl<P: LegacyInterceptor> Legacy<P> {
    /// Takes what `inner` hands out on `leg` into `scratch`, control messages and packets in
    /// turn, as a 0.6 chain collected it.
    fn collect(&mut self, leg: Leg) {
        loop {
            if let Some(msg) = self.inner.poll_control(leg) {
                self.scratch.push(Out::Control(msg));
            } else if let Some(packet) = poll_packet(&mut self.inner, leg) {
                self.scratch.push(Out::Packet(packet));
            } else {
                return;
            }
        }
    }

    /// Emits what `inner` hands out on `leg`, in order; `ahead` of the item visited or behind it.
    fn drain(&mut self, leg: Leg, ahead: bool, cx: &mut Context<'_>) {
        self.collect(leg);
        for out in self.scratch.drain(..) {
            match (out, ahead) {
                (Out::Packet(packet), ahead) => cx.emit_tagged(leg, packet, ahead),
                (Out::Control(msg), true) => cx.emit_control_ahead(leg, msg),
                (Out::Control(msg), false) => cx.emit_control(leg, msg),
            }
        }
    }

    /// Both legs, behind the item visited (if any).
    fn drain_both(&mut self, cx: &mut Context<'_>) {
        self.pending = false;
        self.deferred = false;
        self.drain(Leg::Write, false, cx);
        self.drain(Leg::Read, false, cx);
    }

    /// Before a control message reaches `inner`: what it had ready on `leg` goes on ahead of it
    /// (as a 0.6 chain took it off the interceptor first), what it had for the other leg
    /// behind.
    fn before_control(&mut self, leg: Leg, cx: &mut Context<'_>) {
        if self.external || self.pending || self.deferred {
            self.pending = false;
            self.deferred = false;
            self.drain(leg, true, cx);
            self.drain(other(leg), false, cx);
        }
    }

    /// A packet: handed in, and what `inner` then hands out taken, as a 0.6 chain did at the
    /// end of its pass (what it had ready before the packet comes out first, as it was queued
    /// first). Nothing is taken before the packet: a 0.6 chain did not either, and an
    /// interceptor that holds a control message until the packet right behind it (the FEC
    /// encoders' target) relies on it.
    fn visit<T: Boxed>(&mut self, leg: Leg, mut pass: Pass<'_, T>, cx: &mut Context<'_>) {
        self.pending = false;
        self.deferred = false;
        // The packet as a 0.6 `TaggedPacket`; its box stays, blank, in the slot.
        let tagged = Boxed::take_tagged(&mut *pass);
        let handled = match leg {
            Leg::Read => self.inner.handle_read(tagged),
            Leg::Write => self.inner.handle_write(tagged),
        };
        if let Err(err) = handled {
            log::warn!("interceptor handle failed: {err}");
        }
        self.collect(leg);
        // The first packet of the visited kind goes on in the visited packet's box; what came
        // before it goes ahead of it, what came after behind it.
        let first = self.scratch.iter().position(|out| match out {
            Out::Packet(packet) => matches!(
                (&packet.message.packet, T::KIND),
                (Packet::Rtp(_), 0) | (Packet::Rtcp(_), 1)
            ),
            Out::Control(_) => false,
        });
        let slot = pass.slot();
        if first.is_none()
            && let Some(blank) = slot.packet.take()
        {
            slot.spent = Some(blank);
        }
        for (index, out) in self.scratch.drain(..).enumerate() {
            let ahead = first.is_some_and(|first| index < first);
            match out {
                Out::Packet(packet) if Some(index) == first => {
                    if let Some(boxed) = slot.packet.as_mut()
                        && let Some(packet) = boxed.fill(packet)
                    {
                        cx.emit_tagged(leg, packet, false);
                    }
                }
                Out::Packet(packet) => cx.emit_tagged(leg, packet, ahead),
                Out::Control(msg) if ahead => cx.emit_control_ahead(leg, msg),
                Out::Control(msg) => cx.emit_control(leg, msg),
            }
        }
        self.drain(other(leg), false, cx);
    }
}

impl<P: LegacyInterceptor> Interceptor for Legacy<P> {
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

    /// What `inner` had ready on `leg` goes on first; then the message goes on if
    /// `handle_control` hands it back. What `inner` made in answer, or queued the message in, is
    /// taken with what the next packet makes it hand out, or once the chain's work is done
    /// (`Context::defer`): a 0.6 chain asked an interceptor for its output after handing it
    /// what followed the message in the same pass, and an interceptor that holds a message
    /// until the packet right behind it relies on that.
    fn control(&mut self, leg: Leg, mut msg: ControlPass<'_>, cx: &mut Context<'_>) {
        self.before_control(leg, cx);
        let slot = msg.slot();
        if let Some(taken) = slot.take() {
            *slot = self.inner.handle_control(leg, taken);
        }
        self.deferred = true;
        cx.defer();
    }

    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {
        if let Err(err) = self.inner.handle_timeout(now) {
            log::warn!("interceptor handle_timeout failed: {err}");
        }
        self.drain_both(cx);
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.inner.poll_timeout()
    }

    fn external_input(&mut self, cx: &mut Context<'_>) {
        self.drain_both(cx);
    }

    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.inner.bind_local_stream(info);
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.inner.unbind_local_stream(info);
    }

    fn move_local_stream_out(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.inner.move_local_stream_out(info);
    }

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.inner.bind_remote_stream(info);
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.pending = true;
        self.inner.unbind_remote_stream(info);
    }

    fn close(&mut self, cx: &mut Context<'_>) {
        if let Err(err) = self.inner.close() {
            log::warn!("interceptor close failed: {err}");
        }
        self.drain_both(cx);
    }
}

/// Lets [`Registry::with`](crate::Registry::with) take built-in interceptors that are still
/// 0.6 interceptors: each is driven through `Legacy` (and, as one session's instance of a
/// per-session stage, through its 0.6 interface).
macro_rules! legacy_stage {
    ($($ty:ty),* $(,)?) => {
        $(
            impl $crate::IntoInterceptor for $ty {
                fn into_interceptor(self) -> Box<dyn $crate::Interceptor> {
                    Box::new($crate::legacy::Legacy::new(self))
                }
                fn into_session_instance(
                    self,
                ) -> $crate::chain::per_session::SessionInstance {
                    $crate::chain::per_session::SessionInstance::legacy(Box::new(self))
                }
            }
        )*
    };
}
pub(crate) use legacy_stage;
