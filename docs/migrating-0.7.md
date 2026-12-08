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
| 3 | a new `Interceptor` trait (visitor), `compat::Legacy` for 0.6 interceptors | to come |
| 4 | `Registry::with_per_session` replaces `PerRtpSession` | to come |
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

`Box`, `&mut`, the chain, `PerRtpSession` and the `Interceptor` derive forward all three. Code
using the derive needs `Leg`, `ControlMsg` and `ChainEvent` in scope, as it already needs
`TaggedPacket` and `StreamInfo`.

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

