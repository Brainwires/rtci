# API stability policy (`#[non_exhaustive]` & enum inventory)

This document records the `#[non_exhaustive]` rule for public enums across `rtci` and the
workspace crates, along with the current workspace inventory and the deliberate exhaustive
exceptions. It exists because `#[non_exhaustive]` and trait sealing **cannot be introduced after
1.0** — adding either is itself a breaking change, so the window closes when the major version
lands.

For the broader stability commitment — Semantic Versioning for `0.x` vs `1.0`, workspace crate
tiers, MSRV policy, deprecation window, and the pre-1.0 stabilisation checklist (roadmap issue
[#110](https://github.com/Brainwires/rtci/issues/110)) — see
[docs/stability.md](stability.md).

This repository holds the sans-I/O engine and its companion crates (the async wrapper that once
kept its own copy of this policy is not part of it).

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

Because `rtci` re-exports all 16 workspace protocol subcrates wholesale alongside the external
`sansio` crate (`src/lib.rs`) —

```rust
pub use {crypto, datachannel, dtls, ice, interceptor, mdns, media, rtcp, rtp,
         sansio, sctp, sdp, sframe, shared, srtp, stun, turn};
```

— their entire public surface is part of `rtci`'s public API and is frozen at 1.0 alongside it.
The subcrates are in scope for this policy, not an afterthought.

## Inventory (`0.8.x`)

As of the `0.8.0` tree (`src/` library modules of all 25 published workspace crates, excluding
`#[cfg(test)]` modules): **350** `pub enum` declarations (**198** `#[non_exhaustive]`, **152**
exhaustive). The SemVer Check job (`.github/workflows/semver.yml`) compares every published crate
present in the latest `vX.Y.Z` release tag against `HEAD` on every pull request.

| Area | `#[non_exhaustive]` | Exhaustive | Total |
|---|---:|---:|---:|
| `rtci` `src/` | 51 | 13 | 64 |
| Re-exported workspace protocol subcrates (16 crates; `rtci-interceptor-derive` has 0) | 142 | 76\* | 218 |
| **Tier 1 subtotal** | **193** | **89** | **282** |
| Tier 2 companion crates (7 crates: `rtci-stream-driver`, `rtci-video`, `rtci-audio`, `rtci-capture`, `rtci-whip`, `rtci-sfu`, `rtci-simnet`) | 5 | 63 | 68 |
| **All published crates total** | **198** | **152** | **350** |

*\* Includes 1 `#[doc(hidden)]` enum (`rtci_interceptor::WritePoll`).*

Per-crate breakdown across the 16 re-exported protocol subcrates:

| Crate | `#[non_exhaustive]` | Exhaustive | Total |
|---|---:|---:|---:|
| `rtci-crypto` | 12 | 0 | 12 |
| `rtci-datachannel` | 3 | 1 | 4 |
| `rtci-dtls` | 19 | 2 | 21 |
| `rtci-ice` | 17 | 3 | 20 |
| `rtci-interceptor` | 22 | 26 | 48 |
| `rtci-mdns` | 2 | 0 | 2 |
| `rtci-media` | 8 | 2 | 10 |
| `rtci-rtcp` | 3 | 8 | 11 |
| `rtci-rtp` | 8 | 7 | 15 |
| `rtci-sctp` | 12 | 3 | 15 |
| `rtci-sdp` | 0 | 16 | 16 |
| `rtci-sframe` | 2 | 2 | 4 |
| `rtci-shared` | 18 | 1 | 19 |
| `rtci-srtp` | 3 | 1 | 4 |
| `rtci-stun` | 6 | 2 | 8 |
| `rtci-turn` | 7 | 2 | 9 |

### `rtci` `src/` — 51 `#[non_exhaustive]`, 13 exhaustive

Most directly declared enums in the core engine (51 of 64) are `#[non_exhaustive]`: the
W3C-facing state, configuration, transport, statistics, event, and message enums that track
external specifications (W3C WebRTC, IANA registries, RFC state machines).

The 13 currently exhaustive enums in `rtci` `src/` are a mix of closed-by-construction partitions
(`RTCCaptureDirection`, `MediaStreamTrackEventKind`, `Constrain<T>`,
`RTCEncodedFrameMetadataKind`, `RTCSFrameType`, `RTCFecGroupSemantics`,
`RTCRtpHeaderExtensionEncryption`, `RTCRtpHeaderEncryptionPolicy`, `RTCFlowType`,
`RTCConfigurationTargetLatency`) and W3C-defined enums (`RTCSFrameTransformErrorType`,
`RTCEncodedVideoFrameType`, `RTCPriorityType`) that will be reviewed in the pre-1.0 audit
([docs/stability.md#3-final-non_exhaustive-visibility-and-leaked-internal-audit](stability.md#3-final-non_exhaustive-visibility-and-leaked-internal-audit)).

### Protocol subcrates — recorded deliberate exceptions (24)

These are the recorded closed-by-construction exceptions from the initial audit (`DtlsPadding`
from the earlier `0.22.0+brainwires` inventory was removed). Each is closed by construction, and
exhaustive matching is worth more to callers than room for a variant we have no way to add.

| Crate | Enum | Why it cannot grow |
|---|---|---|
| `rtci-dtls` | `ExtendedMasterSecretType` | Request / Require / Disable — a complete policy triple. |
| `rtci-dtls` | `CryptoCcmTagLen` | CCM tag is 8 or 16 bytes. |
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

The remaining 52 exhaustive enums across the protocol subcrates (including 1 `#[doc(hidden)]`,
`rtci_interceptor::WritePoll`, plus enums added for GCC/L4S/FEC/pause-resume in
`rtci-interceptor`, SDP attribute parsers in `rtci-sdp`, `rtci_sframe::ErrorKind`, and `rtci-turn`
server enums) and the 63 exhaustive enums across Tier 2 companion crates (including error and event
enums such as `rtci_video::{Error, DecodeError, EncodeError}`, `rtci_audio::MediaError`,
`rtci_capture::{MediaError, CaptureError}`, `rtci_sfu::{SfuError, RoomEvent}`,
`rtci_whip::ClientError`, and `rtci_stream_driver::SessionError`) are queued for the pre-1.0
`#[non_exhaustive]` audit in [docs/stability.md](stability.md).

### Protocol subcrates — marked `#[non_exhaustive]` (142)

Everything else marked in the 16 re-exported protocol subcrates falls into four families:

- **IANA / protocol registries**, which grow by design: `CipherSuiteId`, `NamedCurve`,
  `SignatureScheme`, `HashAlgorithm`, `SignatureAlgorithm`, `SrtpProtectionProfile`,
  `ExtensionValue`, `HandshakeType`, `ContentType`, `ClientCertificateType`,
  `CompressionMethodId`, `EllipticCurveType`, `PacketType`, `SdesType`, `BlockType`,
  `PayloadProtocolIdentifier`, `MessageType`, `ChannelType`, `ProtectionProfile`,
  `H264NalUnitType`, `H265NalUnitType`, `UnitType`, `CandidateType`, `NetworkType`,
  `TcpType`, `SchemeType`, `ProtoType`, `ScalabilityMode`, …
- **State machines**: `ConnectionState`, `GatheringState`, `CandidatePairState`,
  `RecvSendState`, `ReliabilityType`, …
- **Event streams**: `Event` (ice, turn, sctp), `EndpointEvent`, `DatagramEvent`,
  `StunEvent`, `ClientAgent`, `MdnsEvent`, `StreamEvent`, `ReconfigEvent` (the outcomes of an
  RFC 6525 re-configuration), `TelephoneEventReport`, …
- **Error taxonomies**: `Error` (shared, media), `AssociationError`, `ConnectError`,
  `FlexFecHeaderError`, `FlexFecEncodeError`, `CryptoError`, …

Also marked: wire sum types that gain arms when the protocol does — `Content`,
`HandshakeMessage`, `Extension`, `Message`, `Payload`, `H265Payload`, `HeaderExtension`,
`H26xNAL`, `Packet`, `CryptoPrivateKeyKind`, `NextHop`, `Kind`, `TransportProtocol`,
`IvfCodec`, `OggHeaderType`, `MulticastDnsMode`, `ClientAuthType`, `CipherSuiteHash`,
`FlexFecHeader` (R=1 F=1 is reserved for a future variant), `FlexFecProtection`,
`MarkerRule` (payload formats define their own marker rules), and the
Windows interface-info enums in `rtci-shared::ifaces`.

## When adding a new public item

- **New public enum**: decide exhaustive-or-not *at the point of introduction* and record any
  deliberate exhaustive exception here. After 1.0 the decision is frozen.
- **New variant on a `#[non_exhaustive]` enum**: minor release, no breakage.
- **New variant on an exhaustive enum**: major release. Reconsider the classification first.
- Matching a `#[non_exhaustive]` enum from another crate in this workspace — including from
  `rtci` onto a subcrate enum — requires a `_` arm. Prefer a fallback that degrades safely
  (skip the packet, return `Unspecified`) over `unreachable!()`.
- For structs, traits, MSRV, deprecations, and the full pre-1.0 checklist, follow
  [docs/stability.md](stability.md).
