# API Stability, MSRV, and Path to 1.0 Policy

This document defines the stability guarantees, workspace crate tiers, Minimum Supported Rust Version
(MSRV) policy, public API extensibility rules, and pre-1.0 stabilisation checklist for `rtci` and
its companion workspace crates (roadmap issue
[#110](https://github.com/Brainwires/rtci/issues/110)).

For the per-enum `#[non_exhaustive]` decision rule and workspace inventory, see
[docs/semver.md](semver.md). For release mechanics and publication order, see
[docs/releasing.md](releasing.md). For supported release lines and security fixes, see
[SECURITY.md](../SECURITY.md).

## Semantic Versioning Commitment

This workspace adheres to [Semantic Versioning 2.0.0](https://semver.org/) and follows Cargo's
compatibility rules for `0.x` vs `1.x`.

### Pre-1.0 (`0.x`, current line: `0.8.x`)

- **Patch releases (`0.X.Y`)** are strictly backwards-compatible: bug fixes, performance
  improvements, and additive API changes (new methods, new types, new variants on
  `#[non_exhaustive]` enums, new default-off Cargo features). Breaking changes are prohibited.
- **Minor releases (`0.X.0`)** may contain breaking API changes when required by pre-1.0
  stabilisation work, and every breaking change must be documented under `### Breaking changes` in
  [CHANGELOG.md](../CHANGELOG.md) with a migration note. Additive-only minors (such as `0.8.0`,
  which shipped zero breaking changes relative to `0.7.0`) are preferred as `1.0` approaches.
- **Automated SemVer gate**: every pull request and push to `master` runs
  [`.github/workflows/semver.yml`](../.github/workflows/semver.yml), which executes
  `cargo semver-checks --baseline-rev <latest vX.Y.Z tag> --default-features` across every
  published crate present in the baseline release.
  - On a patch or additive line, any breaking change fails the required `Check SemVer` job.
  - When `master` carries a `-dev` version for a planned breaking minor (for example `0.9.0-dev`),
    a companion report-only step re-runs `cargo semver-checks --release-type minor` and prints every
    breaking item into the workflow summary so each one is tracked in `CHANGELOG.md`.

### Post-1.0 (`1.0.0` and later)

- **Patch releases (`X.Y.Z`)**: backwards-compatible bug fixes and security fixes only; no new
  public API items unless strictly necessary for a security fix.
- **Minor releases (`X.Y.0`)**: backwards-compatible additions and deprecations only.
- **Major releases (`X.0.0`)**: breaking API changes, removal of previously deprecated items, or
  fundamental protocol/architecture shifts.

### Pre-release Suffixes

Pre-release versions follow increasing stability:

- **`-alpha.N`**: early preview; API may still change substantially.
- **`-beta.N`**: feature-complete for the target release; minor API adjustments remain possible.
- **`-rc.N`**: release candidate; no further API changes unless critical issues are found.

### Graduation Bar for `1.0.0`

`rtci` will not cut `1.0.0` immediately after a breaking release. Consistent with roadmap issue
[#110](https://github.com/Brainwires/rtci/issues/110), `1.0.0` requires:

1. Completing the pre-1.0 breaking cleanups listed in the
   [Pre-1.0 Stabilisation Checklist](#pre-10-stabilisation-checklist) (including a migration guide
   and release candidate).
2. Shipping **three consecutive semver-clean minor releases** after `0.7` (verified by
   `cargo-semver-checks` with zero breaking findings) prior to cutting `1.0.0`.
   - `0.8.0` is already semver-clean relative to `0.7.0` (100% additive). Any planned breaking
     minor (e.g. `0.9.0` for typed errors and grouped settings) resets the streak of consecutive
     semver-clean minors, or alternatively breaking API freezes land first and are followed by
     three consecutive semver-clean minor releases before `1.0.0`.

## Workspace Crate Stability Tiers

As of `0.8.0`, the workspace contains **32** packages: **25** published to crates.io (all sharing
the workspace version) and **7** unpublished packages (`publish = false`), alongside standalone
fuzz, benchmark, and interop-peer packages outside the workspace.

### Tier 1 — Core Engine & Re-exported Protocol Crates (18 published crates)

These crates form the core sans-I/O WebRTC stack. Because `rtci` re-exports all 16 workspace
protocol crates wholesale in `src/lib.rs` (alongside the external `sansio` 1.x crate), their public
surface is part of `rtci`'s own SemVer contract and freezes together at `1.0.0`:

| Role | Crates |
| --- | --- |
| Core engine | `rtci` |
| Re-exported protocol subcrates (16) | `rtci-crypto`, `rtci-datachannel`, `rtci-dtls`, `rtci-ice`, `rtci-interceptor`, `rtci-mdns`, `rtci-media`, `rtci-rtcp`, `rtci-rtp`, `rtci-sctp`, `rtci-sdp`, `rtci-sframe`, `rtci-shared`, `rtci-srtp`, `rtci-stun`, `rtci-turn` |
| Derive proc-macro | `rtci-interceptor-derive` |

Guarantees:

- Gated on every PR by `cargo-semver-checks` (`.github/workflows/semver.yml`), `rustdoc` with
  `RUSTDOCFLAGS=-D warnings`, and the full workspace CI matrix.
- `rtci-crypto`'s `Arc<dyn RTCCryptoProvider>` object safety is guarded at compile time by
  `assert_dyn_compatible` across default, `crypto-aws-lc-rs`, and combined feature sets.
- Security fixes follow [SECURITY.md](../SECURITY.md#supported-versions).

### Tier 2 — Companion Media, Driver, Signalling, SFU, Simulation & FFI Crates (7 published crates + planned `rtci-c`)

These published crates build on top of (or alongside) Tier 1 for applications that want batteries
included — async I/O drivers, native media/capture pipelines, HTTP signalling, SFU routing,
deterministic network simulation, or C/C++ bindings:

| Crate | Scope | Notes |
| --- | --- | --- |
| `rtci-stream-driver` | Async runtime / socket driver (`tokio`, `smol`, `mock`, `shard`), `PeerSession`, `ShardPool` | Published from `examples/stream-driver` |
| `rtci-video` | Video jitter buffer, rate allocators, adaptation, lip-sync, opt-in SW/HW codecs | Pure-Rust default; codec backends are opt-in features |
| `rtci-audio` | Sans-I/O PCM pipeline, resampling, jitter buffer, G.711/DTMF, opt-in Opus, AEC3/NS/AGC2, OS audio I/O | Optional `aec3` feature requires Rust 1.91+ (see [MSRV Policy](#msrv-policy)) |
| `rtci-capture` | Camera, cross-platform screen capture, synthetic sources, SIMD scaling & conversion | Pure-Rust default (`synthetic`); OS capture is opt-in |
| `rtci-whip` | Sans-I/O RFC 9725 WHIP/WHEP over `http` types | Zero engine coupling |
| `rtci-sfu` | Sans-I/O multi-room SFU, simulcast/SVC layer routing, BWE allocator, `DirectApi` cascading | `#![forbid(unsafe_code)]` |
| `rtci-simnet` | Deterministic virtual-time network simulator (NATs, AQM, L4S ECN, loss, roaming) | Optional `mock-runtime` feature integrates with `rtci-stream-driver` |
| `rtci-c` *(planned, [#112](https://github.com/Brainwires/rtci/issues/112))* | C / C++ FFI (`staticlib` + `cdylib`, `cbindgen` header, CMake / pkg-config) | Not yet published; will carry its own C ABI policy (see below) |

Guarantees:

- Every published Tier 2 crate is checked by `cargo-semver-checks` on every PR and follows the same
  no-breakage rule within patch releases (`0.X.Y`).
- Tier 2 crates may evolve slightly faster than Tier 1 during `0.x` (for example as hardware codec
  backends or SFU/WHIP ergonomics mature) and may remain on `0.x` or decouple their major version
  at `1.0` if their APIs have not yet completed their own freeze cycle. Any decoupling will be
  announced in `CHANGELOG.md` before `1.0.0-rc.1`.

### Tier 3 — Examples, Benchmarks, Fuzz Targets & Test Infrastructure (unpublished, `publish = false`)

No public API stability guarantees apply to unpublished repository targets:

- Workspace example and interop packages (`publish = false`): `rtci-signal`,
  `rtci-custom-runtime-example`, `rtci-sfu-example`, `rtci-shard-pool-server-example`,
  `rtci-svc-av1-sfu-example`, `rtci-video-frame-browser-example`, `rtci-video-interop`.
- Root crate `[[example]]` binaries (`examples/`) and starter template (`templates/app/`).
- Benchmarks (`benches/peer_connection.rs`, `benchmarks/aead-gcm`, `benchmarks/compare`).
- Fuzz crates (`fuzz/`, `rtci-*/fuzz/`) and real-network test-environment peers
  (`scripts/test-env/peers/`).
- Items behind `#[cfg(fuzzing)]` (such as `rtci::fuzzing`) or `#[doc(hidden)]`.

## MSRV Policy

- **Current workspace MSRV**: **Rust 1.89** (`rust-version = "1.89"`, Rust Edition `2024`),
  declared in the root [`Cargo.toml`](../Cargo.toml) under `[workspace.package]` and inherited by
  all 32 workspace packages.
- **Documented feature exception (`rtci-audio/aec3`)**: enabling the optional `aec3` feature of
  `rtci-audio` pulls `sonora 0.3`, which requires **Rust 1.91 or newer**. Every other crate in the
  workspace and every other feature of `rtci-audio` (`default`, `opus`, `audio-io`, `engine`)
  builds on Rust `1.89`.
- **CI enforcement**:
  - [`.github/workflows/cargo.yml`](../.github/workflows/cargo.yml) runs the required `msrv` job
    (`MSRV (rust-version, all features)`) on every pull request and push using the toolchain read
    directly from `Cargo.toml` (`rust-version = "1.89"`) with
    `CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback`:
    - `cargo check --workspace --exclude rtci-audio --all-features`
    - `cargo check --package rtci-audio --features opus,audio-io,engine`
  - The `key_residue` matrix in `cargo.yml` also runs SRTP and DTLS key-erasure tests on the
    declared `rust-version` (`1.89`) in both unoptimised and optimised builds.
- **How MSRV bumps are handled**:
  - **Patch releases (`0.X.Y`, and `1.Y.Z` after `1.0`)**: MSRV is **never** raised in a patch
    release, unless an upstream security fix leaves no viable alternative (in which case it is
    called out prominently in the advisory and release notes).
  - **Minor releases (`0.X.0`, and `1.Y.0` after `1.0`)**: MSRV may be raised in a minor release
    when required by security/dependency floors or substantial language/std improvements. An MSRV
    bump is **not** considered a SemVer-major breaking change (consistent with Rust ecosystem
    practice), but must:
    1. Update `rust-version` in `[workspace.package]` and the README badge / prerequisites;
    2. Be announced in `CHANGELOG.md` under the release's top-level notes; and
    3. Pass the `msrv` CI job on the new minimum toolchain before release.

## Public API Extensibility Rules

Because `#[non_exhaustive]` and trait sealing are breaking changes to add after `1.0`, these rules
apply to every new public item today and govern the pre-1.0 API audit:

1. **`#[non_exhaustive]` enums** — Mark a `pub enum` as `#[non_exhaustive]` whenever its variant
   set tracks something external or open-ended (IANA registries, W3C WebRTC enums, RFC state
   machines, event streams, error taxonomies, wire sum types). Leave an enum exhaustive only when
   its set is closed by construction (binary roles, fixed-width wire bitfields, complete
   mathematical partitions). See [docs/semver.md](semver.md) for the exact rule and current
   inventory.
2. **`#[non_exhaustive]` structs & builders** — Configuration, options, statistics, and event
   payload structs that may gain fields over time should either:
   - be marked `#[non_exhaustive]` and expose a `Default` / constructor / builder path (currently
     33 `pub struct` items across the published crates are marked `#[non_exhaustive]`, including
     `DefaultInterceptorOptions`, `FecStats`, `RTCKeyFrameRequestEvent`, and `rtci-stream-driver`'s
     config structs), or
   - keep fields private behind a builder or accessor methods (such as `SettingEngine` and
     `RTCConfiguration`).
   Avoid public plain-old-data structs with all-public fields for extensible configs, because adding
   a field to an exhaustive struct with public fields breaks struct-literal construction and
   destructuring.
3. **Sealed traits vs extension traits** —
   - Traits intended to be implemented **only inside this workspace** (marker traits, internal
     buffer layouts, protocol adapters whose method set must remain free to evolve) must be sealed
     via a private `sealed::Sealed` supertrait (for example `rtci_media::audio::BufferLayout`).
   - Traits intended to be implemented **by downstream users** (such as `RTCCryptoProvider`,
     `Interceptor`, `Runtime`, `Packetizer`, `Depacketizer`) must **never** add required methods
     without defaults after `1.0`; any new method on an open trait must provide a default
     implementation or live on an opt-in extension trait. Object-safe (`dyn`-compatible) traits like
     `RTCCryptoProvider` must preserve dyn-compatibility (guarded in CI).
4. **Feature additivity** — All Cargo features across the workspace must be strictly additive (never
   mutually exclusive). Enabling any combination of features — including both `crypto-ring` and
   `crypto-aws-lc-rs`, tested in `cargo.yml` — must compile cleanly.
5. **Deprecation window** —
   - Before removing or replacing any public API item in a breaking minor (`0.X.0`) or major
     (`X.0.0`), mark it with `#[deprecated(since = "0.X.Y", note = "...")]` pointing callers to the
     replacement for **at least one full minor release** whenever feasible.
   - Deprecated no-op options (such as legacy `SettingEngineBuilder` methods that have no effect in
     a sans-I/O engine) are already marked `#[deprecated]` with explanations and will be removed as
     part of the `0.9.0` / `1.0.0-rc` cleanup.
   - Once `1.0.0` is published, deprecated items remain functional for the remainder of the `1.x`
     line and may only be removed in `2.0.0`.

## Pre-1.0 Stabilisation Checklist

The remaining breaking API work tracked under roadmap issue
[#110](https://github.com/Brainwires/rtci/issues/110) (targeted for `0.9.0` / `1.0.0-rc`, before
starting the final semver-clean minor sequence into `1.0.0`):

### 1. Replace `rtci-shared::Error` & `Other*(String)` Catch-Alls with Typed Per-Crate Errors

Current state in `0.8.0` (`rtci-shared/src/error.rs`):

- `rtci_shared::Error` is a single monolithic enum with **749 variants** spanning every protocol
  layer.
- It contains **15 `Other*` catch-all variants** — `Error::Other(String)` plus 14 per-layer
  variants (`OtherRtcpErr`, `OtherRtpErr`, `OtherSrtpErr`, `OtherStunErr`, `OtherTurnErr`,
  `OtherIceErr`, `OtherDtlsErr`, `OtherSctpErr`, `OtherDataChannelErr`, `OtherInterceptorErr`,
  `OtherMediaErr`, `OtherMdnsErr`, `OtherSdpErr`, `OtherPeerConnectionErr`) — and **33
  `String`-carrying variants** in total.
- Outside `rtci-shared/src/error.rs`, `Error::Other*` appears at **388 library (`src/`) sites**
  across 14 crates (`361` `Error::Other`, `24` `Error::OtherSctpErr`, `3` `Error::OtherTurnErr`;
  `395` including tests and examples).

Pre-1.0 target:

- [ ] Give each protocol subcrate its own focused, `#[non_exhaustive]` error enum preserving
      underlying `#[source]` chains (`std::error::Error::source`).
- [ ] Replace `rtci`'s top-level `Error` with a structured enum wrapping subcrate error types via
      `#[from]`, without stringly-typed `Other(String)` / `Other*Err(String)` catch-alls in public
      error enums.
- [ ] Eliminate all 388 library sites constructing or matching `Error::Other*`.

### 2. Group `SettingEngineBuilder` into Typed Sub-Configurations

Current state in `0.8.0` (`src/peer_connection/configuration/setting_engine.rs`, 4,662 lines):

- `SettingEngineBuilder` exposes **163 `with_*` builder methods** (169 `pub fn` methods total,
  backing 114 private fields on `SettingEngine`), mixing ICE/network/mDNS (63 methods),
  TURN/STUN/streams (22), SDP/JSEP/BUNDLE (22), SCTP/data channels (15), DTLS/crypto/post-quantum
  (8), SRTP/Cryptex/SFrame (3), and RTP/RTCP/profile/observability settings (30) on one flat
  builder.
- Legacy no-op methods (`with_receive_mtu`, `with_include_loopback_candidate`,
  `with_disable_media_engine_copy`, and deprecated ICE/STUN buffer-size setters) remain deprecated
  pending removal.

Pre-1.0 target:

- [ ] Group settings into typed, `#[non_exhaustive]` or builder-backed sub-configuration structs
      (e.g. `IceSettings`, `DtlsSettings`, `TurnSettings`, `SctpSettings`, `SrtpSettings`,
      `SdpSettings`, `ObservabilitySettings`), while preserving `BehaviourProfile` one-call
      selection and per-field overrides.
- [ ] Remove deprecated no-op builder methods that have been deprecated for at least one minor
      release.

### 3. Final `#[non_exhaustive]`, Visibility, and Leaked-Internal Audit

Current state in `0.8.0` (full breakdown in [docs/semver.md](semver.md)):

- Across all 25 published crates' `src/`, there are **350 `pub enum` declarations**: **198**
  `#[non_exhaustive]` and **152** exhaustive (**64** in `rtci` `src/` with 13 exhaustive; **218**
  in the 16 re-exported protocol subcrates with 76 exhaustive; **68** in the 7 Tier 2 companion
  crates with 63 exhaustive).
- Several recently added open-ended enums — including W3C/protocol enums and Tier 2 error/event
  enums (such as `rtci::RTCSFrameTransformErrorType`, `rtci_sframe::ErrorKind`,
  `rtci_video::{Error, DecodeError, EncodeError}`, `rtci_audio::MediaError`,
  `rtci_capture::{MediaError, CaptureError}`, `rtci_sfu::{SfuError, RoomEvent}`,
  `rtci_whip::ClientError`, `rtci_stream_driver::SessionError`) — are currently exhaustive.

Pre-1.0 target:

- [ ] Audit all 89 exhaustive `pub enum` declarations in Tier 1 (`rtci` + 16 re-exported protocol
      subcrates) and 63 in Tier 2: mark every open-ended error, event, state, and external-spec
      enum `#[non_exhaustive]`, and record every intentional exhaustive exception in
      [docs/semver.md](semver.md).
- [ ] Audit public structs (including `RTCStatsReport` stats structs such as `RTCTransportStats`)
      for `#[non_exhaustive]` or constructor/accessor patterns so future W3C stats additions do not
      require awkward side-channel accessors.
- [ ] Audit public re-exports and modules for leaked internal types or third-party dependency types
      (e.g. `bytes`, `http`, `sansio`, `rustls`) that should either be intentional public
      dependencies or hidden behind `rtci` wrapper types.
- [ ] Audit public traits to ensure workspace-only traits are sealed and user-implemented traits
      have clean extension points.

### 4. C ABI Stability Policy for `rtci-c` (Planned, [#112](https://github.com/Brainwires/rtci/issues/112))

`rtci-c` is not yet published in `0.8.0` (tracked in
[#112](https://github.com/Brainwires/rtci/issues/112)). When it ships, its C ABI will follow these
rules before reaching `1.0`:

- [ ] **Opaque handles & caller-owned buffers**: expose opaque pointer types (`rtci_pc_t*`, etc.)
      rather than exposing Rust struct layouts across FFI; keep memory ownership and thread-safety
      contracts explicit in the header.
- [ ] **Panic safety**: wrap every `extern "C"` entry point in `std::panic::catch_unwind` and
      translate panics into a documented error code (never unwind across FFI).
- [ ] **ABI versioning & header drift gate**: export an ABI version query function
      (`rtci_abi_version()` / header version macros), generate `rtci.h` with `cbindgen`, and fail
      CI on uncommitted header drift.
- [ ] **Binary compatibility**: once `rtci-c` reaches `1.0`, treat symbol removals, signature
      changes, struct layout changes, or enum discriminant renumbering as ABI-breaking (requiring a
      new major version and SONAME bump); versioned `struct_size` fields or trailing reserved
      fields will be used for extensible C option structs.

### 5. Pre-1.0 Release Candidate & Verification Gate

- [ ] Publish a migration guide covering the error-type, `SettingEngineBuilder`, and
      `#[non_exhaustive]` changes.
- [ ] Cut `1.0.0-rc.1` and validate against downstream consumers (including `ParolNet` and
      `ReachMyDevice`) and the full interop, fuzz, and key-erasure release gates.
- [ ] Confirm **three consecutive semver-clean minor releases** (`cargo-semver-checks` clean) prior
      to tagging `1.0.0`.
