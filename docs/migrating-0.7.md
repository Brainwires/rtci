# Migrating to rtci 0.7

rtci 0.7 redesigns how packets travel through the interceptor chain (issue #123): each packet
boxed once and borrowed by each interceptor, typed metadata instead of a list of type-erased
attributes, a control lane instead of empty RTCP "carrier" packets, and RTP sessions routed by
the chain itself. It lands in phases, and this guide grows with them. It is part of the 0.7
API-freeze candidate (issue #110).

| Phase | What changes for a user of `rtci-interceptor` | State |
|---|---|---|
| 1 | `PacketMeta` replaces `Vec<Attribute>` in `AttributedPacket` | in this guide |
| 2 | control messages leave the empty-RTCP carriers for a control lane | in this guide |
| 3 | a new `Interceptor` trait (visitor), `compat::Legacy` for 0.6 interceptors | in this guide |
| 4 | `Registry::with_per_session` replaces `PerRtpSession` | in this guide |
| 5 | `rtp::Header` extensions inline or borrowed | to come |
| 6 | `RtcpPacket` enum, `rtcp::Reader` / `Writer` | to come |

An application that only uses `RTCPeerConnection` and the default interceptors needs no change.
What follows is for code that writes its own interceptor, drives a chain itself, or reads what
rides on the packets a chain hands out.

## Phase 1: packet metadata

`AttributedPacket` keeps its name and its `packet` field. Its `attributes: Vec<Attribute>`
field is now `meta: PacketMeta`, and the `Attribute` enum is gone.

```rust,ignore
#[non_exhaustive]
pub struct PacketMeta {
    // private: the RTP session, read with `session()`, set with `set_session()`
    pub flags: PacketFlags,               // yes-or-no facts
    pub rtx_origin: Option<Retransmitted>, // an inbound packet that arrived as RTX
    pub twcc_seq: Option<u16>,            // stamped by the TWCC sender (new)
    pub probe_cluster: Option<u32>,       // released by the pacer as part of a probe cluster
    pub extras: Extras,                   // anything else, by type, in the order attached
}
```

`PacketMeta` is `#[non_exhaustive]`: build one with `PacketMeta::new()` (or
`Default::default()`) and assign its fields.

### Attributes

| 0.6 | 0.7 |
|---|---|
| `Attribute::RecoveredByFec` | `PacketFlags::RECOVERED_BY_FEC` |
| `Attribute::Retransmission` | `PacketFlags::RETRANSMISSION` |
| `Attribute::DeliverToApplication` | `PacketFlags::DELIVER_TO_APPLICATION` |
| `Attribute::Retransmitted { ssrc, sequence_number }` | `meta.rtx_origin = Some(Retransmitted { ssrc, sequence_number })` |
| `Attribute::TargetBitrateChanged { bits_per_second }` | `TargetBitrateChanged { bits_per_second }`, a struct; since phase 2 a control message (`Control::TargetBitrate`), not on packets |
| `Attribute::Custom(Arc::new(value))` | `meta.extras.add(value)` (or `add_arc` with an `Arc` already made) |
| `RtpSession(n).attribute()` | `meta.set_session(Some(n))` |
| `ProbePacket { cluster }` | `meta.probe_cluster = Some(cluster)` |
| `UlpfecRepair` | `PacketFlags::FEC_REPAIR` |
| `FecSent::one(..)` returned an `Attribute` | it returns the `FecSent`: attach it with `with_custom` |

### Methods

| 0.6 | 0.7 |
|---|---|
| `packet.with(Attribute::Retransmission)` | `packet.with_flags(PacketFlags::RETRANSMISSION)` |
| `packet.add(Attribute::DeliverToApplication)` | `packet.meta.flags.insert(PacketFlags::DELIVER_TO_APPLICATION)` |
| `packet.has(&Attribute::RecoveredByFec)` | `packet.has_flags(PacketFlags::RECOVERED_BY_FEC)` |
| `packet.with(Attribute::Custom(Arc::new(x)))` | `packet.with_custom(x)` |
| `packet.add(Attribute::Custom(Arc::new(x)))` | `packet.add_custom(x)` |
| `packet.get(&Attribute::TargetBitrateChanged { .. })` | `packet.custom::<TargetBitrateChanged>()` |
| `packet.custom::<T>()` | unchanged |
| `RtpSession::of(&packet)` | unchanged (reads `meta.session()`) |
| `packet.attributes.is_empty()` | `packet.meta.is_empty()`: nothing but (at most) the session |
| `packet.attributes.retain(..)` on a `Custom` type | `packet.meta.extras.remove::<T>()` or `retain` |
| changing an attribute in place (`for a in &mut attributes`) | `packet.meta.extras.update::<T>(\|v\| ..)` |

`Extras` keeps what is attached in order and allows several values of one type; `get` finds
the first and `all` iterates over every one, as reading `Attribute::Custom` values did. An
empty `Extras` allocates nothing, and a packet whose metadata is only fields allocates nothing
for it: the RTP session tag that every packet leaving a `PerRtpSession` carries is no longer an
`Arc` in a `Vec`.

### Example

(A control message riding on an empty RTCP packet, as here, is phase 1 only: phase 2 below
replaces the carrier with a `ControlMsg`.)

0.6:

```rust,ignore
use rtci_interceptor::{Attribute, AttributedPacket, Packet, RtpSession};
use std::sync::Arc;

let mut message = AttributedPacket::new(Packet::Rtcp(vec![]))
    .with(Attribute::Custom(Arc::new(MyControl)));
message.add(RtpSession(1).attribute());
if message.has(&Attribute::DeliverToApplication) { /* .. */ }
```

0.7:

```rust,ignore
use rtci_interceptor::{AttributedPacket, Packet, PacketFlags};

let message = AttributedPacket::new(Packet::Rtcp(vec![]))
    .with_custom(MyControl)
    .with_session(1);
if message.has_flags(PacketFlags::DELIVER_TO_APPLICATION) { /* .. */ }
```

### Behaviour (phase 1; phase 2 removes the carriers)

- A carrier (an empty RTCP packet) whose control message an interceptor consumed is dropped
  where it was consumed when nothing else rides on it; the session tag does not count
  (`PacketMeta::is_empty`). What leaves the chain is unchanged: such a carrier was dropped at
  the chain's end before.
- What an interceptor attaches to a control message broadcast to every RTP session still
  leaves on a carrier of its own, tagged with the session; this is decided by the order of
  `Extras`, so a value attached by an interceptor goes after what was there.

## Phase 2: the control lane

Control messages no longer ride on empty RTCP packets ("carriers"). A connection-level message
(a target bit rate, a probe request, a setting for the RTCP session, a pacer's discard notice)
is a `ControlMsg` that travels the chain beside the packets, on the leg it is for. An empty
compound RTCP packet (`Packet::Rtcp(vec![])`) is no longer reserved for anything.

```rust,ignore
#[non_exhaustive]
pub struct ControlMsg {
    pub now: Instant,                // when it was made: the time an interceptor acts at
    pub session: Option<SessionId>,  // the RTP session it is for, `None` for every session
    pub body: Control,               // what it says
    pub extras: Extras,              // companions attached on the way, by type
}

#[non_exhaustive]
pub enum Control {
    SessionAssignment(RtpSessionAssignment), PathChanged(PathChanged),
    TargetBitrate(TargetBitrateChanged), SendEstimate(SendEstimate), MinimumTarget(MinimumTarget),
    PacerPause(PacerPause), PacerDiscard(PacerDiscard), PacerFlush(PacerFlush),
    Probe(ProbeRequest), ProbeFill(ProbeFill), RtcpSession(RtcpSessionControl),
    RtcpSessionEvent(RtcpSessionEvent), Nack(NackControl), /* ... one per built-in type */
    Custom(Arc<dyn Any + Send + Sync>),
}

pub enum Leg { Read, Write }
pub enum ChainEvent { Control(ControlMsg) }  // #[non_exhaustive]
```

`ControlMsg::new(now, value)` takes any built-in control type (each converts into `Control`);
`ControlMsg::custom(now, value)` takes an application's own. `msg.get::<T>()` finds a value by
type whether it is the body or a companion, `with` / `add` attach a companion, `update::<T>`
changes values in place, `with_session` names the session.

### The trait

Three provided methods, each with a default that keeps an interceptor that knows nothing of
control messages working:

| Method | Default | For |
|---|---|---|
| `handle_control(&mut self, leg, msg) -> Option<ControlMsg>` | hands `msg` on (`Some(msg)`) | reading a message on its way past; return it changed, or `None` to keep it |
| `poll_control(&mut self, leg) -> Option<ControlMsg>` | `None` | handing on a message the interceptor made (on a timeout, in answer to a packet) |
| `poll_chain_event(&mut self) -> Option<ChainEvent>` | `poll_control(Leg::Read)` as an event | what a chain hands the application |

`Box`, `&mut`, the chain and the `Interceptor` derive forward all three (and, until phase 4,
`PerRtpSession`). Code using the derive needs `Leg`, `ControlMsg` and `ChainEvent` in scope,
as it already needs `TaggedPacket` and `StreamInfo`.

### Driving a chain

| 0.6 / phase 1 | Phase 2 |
|---|---|
| `chain.handle_write(RtcpSessionControl::Start.into_packet(now))` | `chain.handle_control(Leg::Write, RtcpSessionControl::Start.into_control(now))` |
| `chain.handle_read(PathChanged.into_packet(now, session))` | `chain.handle_control(Leg::Read, PathChanged.into_control(now, session))` |
| a carrier with `TargetBitrateChanged` read from `poll_read` | `chain.poll_chain_event()`, `event.control().get::<TargetBitrateChanged>()` |
| an empty RTCP packet out of `poll_write` (dropped) | `chain.poll_control(Leg::Write)` (drop it: it was for the interceptors) |
| `packet.message.custom::<PacerDiscard>()` | `event.control().get::<PacerDiscard>()` |

`into_packet` is `into_control` on `RtcpSessionControl`, `NackControl`, `TmmbrControl`,
`FlowCodepoints`, `ProbeRequest`, `PacerPriorities`, `StreamsNotSending`, `PauseResumeControl`,
`JitterBufferControl`, `RtpSessionAssignment` and `PathChanged`; in `rtci`,
`RemoteBitrateLimit`. `handle_control` on a chain walks the message at once and returns `None`.

A driver reads the events after `poll_read` returned `None`, as the peer connection does: the
walk that `poll_read` made leaves the events it found, and `poll_chain_event` takes them
without walking again. Called first, it walks.

### Writing an interceptor

| 0.6 / phase 1 | Phase 2 |
|---|---|
| look for `msg.message.custom::<T>()` in `handle_read` / `handle_write` of an empty RTCP packet | match `msg.body` (or `msg.get::<T>()`) in `handle_control` |
| push `AttributedPacket::new(Packet::Rtcp(vec![])).with_custom(x)` to the read queue | queue `ControlMsg::new(now, x)` and hand it out from `poll_control(Leg::Read)` |
| attach a value to a passing carrier | change the message in `handle_control` (`msg.update::<T>`, `msg.add(companion)`) |
| drop a carrier you consumed | return `None` from `handle_control` |

What was learned about one packet stays in its `PacketMeta` (flags, `extras`): a local
key-frame request's reason (`LocalKeyFrameRequest`), the FEC an encoder put in a packet
(`FecSent`), `RepeatInRegularReports` and `RegularTiming` on RTCP written for the session.

### Order

A control message keeps its place among the packets. The chain hands it to an interceptor after
taking what the interceptor had ready on that leg, and takes what the interceptor hands on in
turn: `poll_control`, then `poll_read` / `poll_write`, until both have nothing. An interceptor
that keeps packets and control messages in one queue hands a control message out only while no
packet queued before it waits (and a packet whatever waits before it), so they leave in the
order queued; one that hands a message straight back from `handle_control` hands it on after
what it had ready, and before what it makes in answer. A control message that passes every
interceptor of the read leg leaves the chain as an event; one that passes the write leg leaves
from `poll_control(Leg::Write)`.

The built-in interceptors keep the order a carrier had where it mattered: the congestion
controller sends a target right ahead of the feedback packet that moved it, and the NACK
responder and the FEC encoders apply a target with the packet right behind it (as when the
target rode on that packet: the NACK in the feedback is answered under the new target, the
FEC's loss is read before the target is lowered); the RTCP session sends its reporting interval
ahead of the RTCP packet the circuit breaker reads it with. The peer connection takes the
chain's packets first and then its events, so within one walk an application hears of a
key-frame request before the pacer discard that asked for it.

### Behaviour

- The chain's terminus ends every inbound RTCP packet not marked `DELIVER_TO_APPLICATION`; it
  no longer turns an annotated report into an empty carrier. Something for the application is
  a control message.
- `PerRtpSession` hands a message for one session to that session's instance, and a message
  for every session to every instance, handed on once, as the first session's instance hands
  it on; what an instance makes in answer is tagged with its session. A message of the write
  leg for every session is replayed to a session made later.

## Phase 3: the visitor `Interceptor`

An interceptor no longer queues packets for the chain to poll. The chain boxes a packet once
when it enters, and calls each interceptor interested in it with a `&mut` borrow of the box: the
interceptor reads or changes the packet and returns, and the packet goes on. What it makes (a
retransmission, a report, a control message) it hands to the `Context` it is called with.

```rust,ignore
pub trait Interceptor: Send + Sync {
    fn interest(&self) -> Interest { Interest::ALL }  // asked once, when the chain is built
    fn read_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {}
    fn write_rtp(&mut self, packet: Pass<'_, RtpPacket>, cx: &mut Context<'_>) {}
    fn read_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {}
    fn write_rtcp(&mut self, packet: Pass<'_, RtcpCompound>, cx: &mut Context<'_>) {}
    fn control(&mut self, leg: Leg, msg: ControlPass<'_>, cx: &mut Context<'_>) {}
    fn handle_timeout(&mut self, now: Instant, cx: &mut Context<'_>) {}
    fn poll_timeout(&mut self) -> Option<Instant> { None }
    fn external_input(&mut self, cx: &mut Context<'_>) {}  // with Interest::EXTERNAL
    fn bind_local_stream(&mut self, info: &StreamInfo) {}
    // unbind_local_stream, move_local_stream_out, bind_remote_stream, unbind_remote_stream
    fn close(&mut self, cx: &mut Context<'_>) {}
}
```

Every method has a default, so an interceptor implements what it needs. A counter of outgoing
RTP:

```rust,ignore
use rtci_interceptor::{Context, Interceptor, Interest, Pass, RtpPacket};

#[derive(Default)]
struct Counter { sent: u64 }

impl Interceptor for Counter {
    fn interest(&self) -> Interest { Interest::WRITE_RTP }
    fn write_rtp(&mut self, _packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {
        self.sent += 1;
    }
}
```

An `RtpPacket` holds `now`, `transport`, `rtp` (the `rtp::Packet`) and `meta`; an
`RtcpCompound` holds `now`, `transport`, `packets` and `meta`. Both are `#[non_exhaustive]`:
make one with `RtpPacket::new(now, rtp)` / `RtcpCompound::new(now, packets)`, or, inside a
call, with `cx.alloc_rtp(rtp)` / `cx.alloc_rtcp(packets)`, which reuse the chain's boxes.

### Writing an interceptor

| 0.6 | 0.7 |
|---|---|
| `impl sansio::Protocol<TaggedPacket, ..>` and `impl Interceptor` | `impl Interceptor` only |
| queue in `handle_read`, hand back from `poll_read` (pass through) | nothing: the packet goes on |
| change the packet before queueing it | change it through the `Pass` (`DerefMut`) |
| queue nothing (drop) | `packet.discard()` |
| keep it, queue it later (delay) | `let held = packet.take();` then `cx.emit_write_rtp(held)` later |
| queue a packet of your own | `cx.emit_write_rtp(cx.alloc_rtp(rtp))` (and `emit_read_*`, the RTCP variants) |
| `handle_control` returning `Some` / `None` | `control`: change it through the `ControlPass`, or `take` / `discard` it |
| `poll_control(leg)` | `cx.emit_control(leg, msg)` |
| `handle_timeout(now) -> Result` | `handle_timeout(now, cx)`; emit what is due |
| `poll_timeout(&mut self)` | the same |
| `idle_until_called` returning `false` | `interest()` with `Interest::EXTERNAL`, and `external_input(cx)` |

What an interceptor emits starts at its own place and passes every interceptor between it and
the wire (write leg) or the application (read leg), as before.

### Order

The chain works from a queue. The packet being visited finishes its walk before anything emitted
during that visit starts, and emitted items run in the order emitted. Each interceptor sees the
packets in the order they reached it, as before; what changed is the interleaving across
interceptors (the 0.6 chain carried every packet of a pass one interceptor further before any
went on; now one packet goes to the end first). An interceptor that has to hand something on
ahead of the packet that caused it (the congestion controller's target ahead of the feedback
packet that moved it) uses `cx.emit_control_ahead` (or `emit_*_ahead` for a packet): that item
runs first, then the visited packet goes on.

After a timeout the chain runs what the interceptors emitted in the order a 0.6 pass left it:
the write leg's first, the wire-most interceptor's first, then the read leg's, the
application-most interceptor's first.

### Driving a chain

`Registry::build` returns `Chain`. Its own methods take and hand out boxed packets:

| 0.6 | 0.7 |
|---|---|
| `chain.handle_read(tagged)` | `chain.read_rtp(chain.alloc_rtp(now, rtp))` (or `read_rtcp`) |
| `chain.handle_write(tagged)` | `chain.write_rtp(..)` / `write_rtcp(..)` |
| `chain.poll_read()` / `poll_write()` | `chain.poll_read_packet()` / `poll_write_packet()` (`ChainOut`), then `chain.recycle(out)` |
| `chain.poll_chain_event()` | `chain.poll_event()` |

`handle_control`, `poll_control`, `handle_timeout`, `poll_timeout`, `close` and the stream calls
are methods of the chain. The 0.6 `TaggedPacket` interface is still there (`sansio::Protocol`, and
`compat::LegacyInterceptor` with the `compat-0_6` feature): a `TaggedPacket` is boxed into a kept
box on the way in and unboxed on the way out, at no allocation.

### Keeping a 0.6 interceptor (`compat-0_6`)

With the `compat-0_6` feature (deprecated, removed at 1.0):

| 0.6 | 0.7 |
|---|---|
| `impl Interceptor for Mine` (the 0.6 trait) | `impl compat::LegacyInterceptor for Mine` (same methods) |
| `registry.with(slot, mine)` | `registry.with(slot, compat::Legacy::new(mine))` |
| driving a built-in interceptor by hand (`pacer.handle_write(..)`) | `let mut pacer = compat::Solo::new(pacer)`, the same calls |
| `PerRtpSession::new(\|\| built_in())` | `registry.with_per_session(slot, \|_\| built_in())`: see phase 4 |
| `Box<dyn Interceptor>` driven with `TaggedPacket`s | `Box<dyn compat::LegacyInterceptor>` (a `Chain` is one) |
| the `Interceptor` derive (`#[next]` nesting) | the same, for `LegacyInterceptor`s: name the trait `Interceptor` in scope (`use rtci_interceptor::compat::LegacyInterceptor as Interceptor;`) |

`Legacy` hands the 0.6 interceptor each packet as a `TaggedPacket` and puts the first packet of
the same kind it hands back in the visited packet's box: what it handed out before that packet
goes on ahead of it, the rest behind. A control message is handed to `handle_control`, and what
the interceptor then has ready is taken with the next packet visiting it or once the chain's
work is done, as the 0.6 chain asked it after handing it everything of a pass. An interceptor
that is not `idle_until_called` is asked for output whenever the chain is asked and has none.

`Solo` is a chain of one: what the interceptor lets through or makes comes out of its ends, and
a control message handed in comes out with `poll_control` (`handle_control` returns `None`). It
dereferences to the interceptor.

### Built-in interceptors

The congestion controller, the FEC wire-image tap, the TWCC sender, the pacer, the NACK
responder and the terminus (`NoopInterceptor`) are 0.7 interceptors; in `rtci`, so is
`RemoteBitrateLimitInterceptor`. Each is visited only with what it is interested in: outbound
RTCP no longer passes the pacer, the NACK responder or the congestion controller, and inbound
RTP no longer passes the pacer or the TWCC sender. The others are 0.6 interceptors the chain
runs through the adapter, until they are moved; `Registry::with` takes either
(`IntoInterceptor`).

### Behaviour

- A chain is walked at once: by the time a call returns, everything it caused waits to be
  taken. `poll_timeout` reports a packet the read leg made for the write leg as due at once, as
  before.
- The FEC send interceptors with a wire tap are asked for their repair packets whenever the
  chain is asked for output and has none (they read what they protect from the tap below
  them), so the repair packets for what just left come out in the same round of polls as before.

## Phase 4: interceptors per RTP session

`PerRtpSession` is gone. An interceptor kept once per RTP session (one per transport when the
m= sections are not all bundled: the RTCP session, the transport-wide sequence numbers, a
congestion controller, a pacer) is added to the registry with `Registry::with_per_session`, and
the chain keeps the instances and routes to them itself.

```rust,ignore
pub fn with_per_session<T, F>(self, slot: Slot, factory: F) -> Registry
where
    T: IntoInterceptor + 'static,                     // what `Registry::with` takes
    F: FnMut(SessionId) -> T + Send + Sync + 'static; // the instance for a session number
```

`factory` is called for session 0 when the interceptor is added, and for another session when
a packet, a control message or a stream of that session first reaches the interceptor's place.
It is given the session's number, so an instance can be handed something of its own (a handle
for that transport, say).

| 0.6 / phases 1 to 3 | Phase 4 |
|---|---|
| `registry.with(slot, PerRtpSession::new(\|\| make()))` | `registry.with_per_session(slot, \|_\| make())` |
| `PerRtpSession::new(\|\| compat::Solo::new(make()))` (a 0.7 interceptor) | `registry.with_per_session(slot, \|_\| make())`: no `Solo` |
| `PerRtpSession::with_first(first, \|\| make())` | `registry.with_per_session(slot, \|_\| make())`: session 0's instance is made at once |
| `PerRtpSession::with_first_for_sessions(first, \|session\| make(session))` | `registry.with_per_session(slot, \|session\| make(session))` |
| `registry.with_per_rtp_session(slot, wrapper)` | `registry.with_per_session(slot, factory)` |
| `RtcpSessionBuilder::build_per_rtp_session()` | `RtcpSessionBuilder::build_per_session()`, the factory: `registry.with_per_session(Slot::RtcpSession, builder.build_per_session())` |
| `wrapper.sessions()`, `wrapper.instance(n)`, `wrapper.first()` | no equivalent: keep what an instance should share (a handle) where the factory puts it |

A 0.6 interceptor of your own goes in as `compat::Legacy::new(it)` from the factory, as with
`Registry::with`, and is then driven as a 0.7 one.

Session 0's instance used to be made by your code before the wrapper (`with_first`); it is now
made by the registry, from the factory, before `with_per_session` returns. Code that kept a
handle of the first instance takes it from wherever the factory put it:

```rust,ignore
let handles = Handles::default();                 // shared: an Arc<Mutex<..>> inside
let registry = registry.with_per_session(Slot::CongestionControl, {
    let handles = handles.clone();
    move |session| {
        let (controller, handle) = make_controller(session).build_with_handle();
        handles.insert(session, handle);
        controller
    }
});
let first = handles.get(0);                       // made already
```

### Behaviour

Unchanged from `PerRtpSession`, for the interceptors in it and for the rest of the chain:

- A packet goes to the session its metadata names (`PacketMeta::session`, as the peer
  connection tags what it reads); one that names none to the session of its SSRC (from an
  `RtpSessionAssignment` or the streams bound), or of the first SSRC an RTCP packet names, or of
  the sender of a report; otherwise to the first session. A packet read with a session moves its
  SSRC to that session.
- A stream goes to the session of its SSRCs; a stream whose SSRCs move to another session is
  bound there and moves out of the old one (no RTCP BYE); a session left with no stream goes,
  unless it is the only one.
- A control message for one session (`ControlMsg::session`) goes to that session's instance. One
  for every session (`None`) goes to every instance and leaves once, as the first session's
  instance hands it on; one of the write leg is replayed to a session made later. An
  `RtpSessionAssignment` is read by every per-session place on the way and goes on as it came.
- What an instance hands on is tagged with its session unless it names one already.
- The order: after each call into an instance, what every instance has ready is taken session by
  session, control messages first on each leg; of what is taken on the leg of a packet visiting
  the place, the first packet of the same kind goes on in its place, what came before it ahead of
  it and the rest behind it; a control message handed to an instance comes out with the next
  packet visiting the place, or once the chain's work is done.
