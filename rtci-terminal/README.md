# rtci-terminal

Pure-Rust, sans-I/O multi-terminal protocol and state machines for the **Brainwires Terminal Fabric** built on [`rtci`](https://github.com/Brainwires/rtci).

## What it provides

- **Declarative Skinnable Semantic UI (`ui`)**: strictly validated, theme-agnostic `Surface` / `SemanticNode` trees and minimal `UiPatch` diffs so AI orchestrators and home-automation backends never emit raw CSS/HTML, while terminals render locally with sandboxed skins (`Futuristic`, `Industrial`, `Minimal`, etc.).
- **Form-Factor Aware Terminals (`protocol`)**: `Phone`, `WallPanel`, `Tv`, `Desktop`, `SpatialXr` (Quest 3 / Vision Pro / Android XR), and `HudGlasses` (glanceable AR smart glasses).
- **Live Screen Handoff (`surface_manager`)**: authoritative mainframe surface registry with `Move` and `Mirror` handoff across terminals without losing live state.
- **Multi-Room Mic Arbitration (`arbiter`)**: EMA-smoothed RFC 6464 dBov level tracking with `abs-capture-time` acoustic proximity tie-breaking, floor lock hysteresis, and room media ducking.
- **DTLS Channel-Bound Step-Up Trust Gate (`trust`)**: Tier 0 (Ambient) / Tier 1 (Continuous Presence with idle decay) / Tier 2 (Hardware Passkey/WebAuthn Step-Up) bound to RFC 9266 `RTCPeerConnection::channel_binding()` (`EXPORTER-Channel-Binding`), invalidating pending challenges automatically on DTLS restart.
- **Unified Sans-I/O Hub (`hub`)**: explicit `Instant` timestamps, `#![forbid(unsafe_code)]`, zero async runtime dependencies, and deterministic testing.
