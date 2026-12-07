# API stability policy

This document records how `rtci` and the protocol subcrates keep their public API extensible,
and the specific decisions taken before 1.0. It exists because `#[non_exhaustive]` and trait
sealing **cannot be introduced after 1.0** — adding either is itself a breaking change, so
the window closes when the major version lands.

This repository holds the sans-I/O engine alone (the async wrapper that once kept its own copy of
this policy is not part of it).

## The rule

> Mark a public enum `#[non_exhaustive]` when the set of variants is defined by something
> outside this codebase and can grow — an IANA registry, a protocol state machine, an error
> taxonomy, an event stream. Leave it exhaustive when the set is closed by construction — a
> fixed-width wire field, a binary role, a mathematically complete set — and where losing
> exhaustiveness checking would cost callers more than a future variant would.

`#[non_exhaustive]` does **not** affect matches inside the defining crate, but it does affect
that crate's examples, integration tests, and benchmarks, which are separate compilation
units. It also blocks downstream struct-literal construction of a non-exhaustive variant, and
makes an irrefutable `let` destructure of a single-variant enum illegal.

Because `rtci` re-exports all 17 protocol subcrates wholesale (`src/lib.rs`) —

```rust
pub use {crypto, datachannel, dtls, ice, interceptor, mdns, media, rtcp, rtp,
         sansio, sctp, sdp, sframe, shared, srtp, stun, turn};
```

— their entire public surface is part of `rtci`'s public API and is frozen at 1.0 alongside it.
The subcrates are in scope for this policy, not an afterthought.

## Inventory

As of the policy's writing (the `0.22.0+brainwires` line, 2026-11-23): 142 public enums, all with an
explicit decision. The core has grown since (at v0.6.8 `src/` declares 58 `pub enum`, every one
`#[non_exhaustive]`, and the `crypto` and `sframe` subcrates were added); the rule above governs
each new one, and the SemVer Check job (`.github/workflows/semver.yml`) compares every published
crate with the last release tag.

| Area | `#[non_exhaustive]` | Kept exhaustive |
|---|---:|---:|
| `rtci` `src/` | 34 | 0 |
| protocol subcrates | 83 | 25 |
| **total** | **117** | **25** |

### `rtci` `src/` — all 34 marked

Every directly declared enum in the core is `#[non_exhaustive]`: the W3C-facing state,
configuration, transport, statistics, event, and message enums. All of these track external
specifications (W3C WebRTC, IANA registries, RFC state machines) that add values over time.

### Protocol subcrates — kept exhaustive (25)

These are the deliberate exceptions. Each is closed by construction, and exhaustive matching
is worth more to callers than room for a variant we have no way to add.

| Crate | Enum | Why it cannot grow |
|---|---|---|
| `rtci-dtls` | `ExtendedMasterSecretType` | Request / Require / Disable — a complete policy triple. |
| `rtci-dtls` | `CryptoCcmTagLen` | CCM tag is 8 or 16 bytes. |
| `rtci-dtls` | `DtlsPadding` | Padding scheme marker. |
| `rtci-ice` | `Role` | Controlling / Controlled (RFC 8445). |
| `rtci-shared` | `EcnCodepoint` | Exactly four values in a two-bit field (RFC 3168). |
| `rtci-rtcp` | `ChunkType` | One-bit RLE discriminator. |
| `rtci-rtcp` | `TTLorHopLimitType` | Two-bit field. |
| `rtci-rtcp` | `StatusChunkTypeTcc` | One-bit field. |
| `rtci-rtcp` | `SymbolTypeTcc` | Two-bit field. |
| `rtci-rtcp` | `SymbolSizeTypeTcc` | One-bit field. |
| `rtci-rtcp` | `PacketStatusChunk` | Closed by its one-bit discriminator. |
| `rtci-media` | `Deinterleaved`, `Interleaved` | Buffer-layout markers. |
| `rtci-sctp` | `Side` | Client / Server. |
| `rtci-datachannel` | `DataChannelThreshold` | Low / High. |
| `rtci-rtp` | `CameraDirection` | Front / Back. |
| `rtci-rtp` | `VideoRotation` | 0° / 90° / 180° / 270°. |
| `rtci-rtp` | `DecodeTargetIndication` | The four values of the Dependency Descriptor's two-bit DTI field. |
| `rtci-rtp` | `ExtensionForm` | One-byte / two-byte / anything else: a partition of the 16-bit "defined by profile" field (RFC 8285). |
| `rtci-rtp` | `MtapKind` | MTAP16 / MTAP24: the two NAL types RFC 6184 defines. |
| `rtci-rtp` | `SsrcForClockRate` | Keep / new / new after BYE: the three outcomes of RFC 7160 section 4.1. |
| `rtci-sdp` | `Direction` | sendrecv / sendonly / recvonly / inactive (RFC 4566). |
| `rtci-sdp` | `ConnectionRole` | active / passive / actpass / holdconn (RFC 4145). |
| `rtci-interceptor` | `FlexFecProtected`, `FlexFecLayout` | Flexible mask or fixed L/D: the one F bit of the RFC 8627 FEC header. |

### Protocol subcrates — marked (82)

Everything else, falling into four families:

- **IANA / protocol registries**, which grow by design: `CipherSuiteId`, `NamedCurve`,
  `SignatureScheme`, `HashAlgorithm`, `SignatureAlgorithm`, `SrtpProtectionProfile`,
  `ExtensionValue`, `HandshakeType`, `ContentType`, `ClientCertificateType`,
  `CompressionMethodId`, `EllipticCurveType`, `PacketType`, `SdesType`, `BlockType`,
  `PayloadProtocolIdentifier`, `MessageType`, `ChannelType`, `ProtectionProfile`,
  `H264NalUnitType`, `H265NalUnitType`, `UnitType`, `CandidateType`, `NetworkType`,
  `TcpType`, `SchemeType`, `ProtoType`, …
- **State machines**: `ConnectionState`, `GatheringState`, `CandidatePairState`,
  `RecvSendState`, `ReliabilityType`, …
- **Event streams**: `Event` (ice, turn, sctp), `EndpointEvent`, `DatagramEvent`,
  `StunEvent`, `ClientAgent`, `MdnsEvent`, `StreamEvent`, `ReconfigEvent` (the outcomes of an
  RFC 6525 re-configuration), `TelephoneEventReport`, …
- **Error taxonomies**: `Error` (shared, media), `AssociationError`, `ConnectError`,
  `FlexFecHeaderError`, `FlexFecEncodeError`.

Also marked: wire sum types that gain arms when the protocol does — `Content`,
`HandshakeMessage`, `Extension`, `Message`, `Payload`, `H265Payload`, `HeaderExtension`,
`H26xNAL`, `Packet`, `CryptoPrivateKeyKind`, `NextHop`, `Kind`, `TransportProtocol`,
`IvfCodec`, `OggHeaderType`, `MulticastDnsMode`, `ClientAuthType`, `CipherSuiteHash`,
`FlexFecHeader` (R=1 F=1 is reserved for a future variant), `FlexFecProtection`,
`MarkerRule` (payload formats define their own marker rules), and the
Windows interface-info enums in `rtci-shared::ifaces`.

## When adding a new public item

- **New public enum**: decide exhaustive-or-not *at the point of introduction* and record it
  here. After 1.0 the decision is frozen.
- **New variant on a `#[non_exhaustive]` enum**: minor release, no breakage.
- **New variant on an exhaustive enum**: major release. Reconsider the classification first.
- Matching a `#[non_exhaustive]` enum from another crate in this workspace — including from
  `rtci` onto a subcrate enum — requires a `_` arm. Prefer a fallback that degrades safely
  (skip the packet, return `Unspecified`) over `unreachable!()`.
