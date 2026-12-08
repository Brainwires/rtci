# Migrating to rtci 0.7

rtci 0.7 redesigns how packets travel through the interceptor chain (issue #123): each packet
boxed once and borrowed by each interceptor, typed metadata instead of a list of type-erased
attributes, a control lane instead of empty RTCP "carrier" packets, and RTP sessions routed by
the chain itself. It lands in phases, and this guide grows with them. It is part of the 0.7
API-freeze candidate (issue #110).

| Phase | What changes for a user of `rtci-interceptor` | State |
|---|---|---|
| 1 | `PacketMeta` replaces `Vec<Attribute>` in `AttributedPacket` | in this guide |
| 2 | control messages leave the empty-RTCP carriers for a control lane | to come |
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

```rust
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
| `Attribute::TargetBitrateChanged { bits_per_second }` | `TargetBitrateChanged { bits_per_second }`, a struct carried in `meta.extras` |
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

### Behaviour

- A carrier (an empty RTCP packet) whose control message an interceptor consumed is dropped
  where it was consumed when nothing else rides on it; the session tag does not count
  (`PacketMeta::is_empty`). What leaves the chain is unchanged: such a carrier was dropped at
  the chain's end before.
- What an interceptor attaches to a control message broadcast to every RTP session still
  leaves on a carrier of its own, tagged with the session; this is decided by the order of
  `Extras`, so a value attached by an interceptor goes after what was there.
