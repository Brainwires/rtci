# Migrating to `rtci`

Side-by-side migration guides for teams moving from existing WebRTC engines, TURN relays, and SFU
platforms to **`rtci` 1.4+** (`#![forbid(unsafe_code)]` protocol core, sans-I/O architecture,
DTLS 1.3 + post-quantum hybrid `X25519MLKEM768` / `SecP384r1MLKEM1024`, L4S, and full companion
crates for TURN, SFU, video, audio, and C11/C++17 FFI).

## Quick Decision Matrix

| Current Stack | Target `rtci` Crate(s) | Primary Migration Wins | Guide |
|---|---|---|---|
| **Rust `webrtc-rs` 0.17** | `rtci` + `rtci-stream-driver` (`PeerDriver`) | Deterministic sans-I/O testing, 10x lower idle memory (`27.1 KiB/peer`), DTLS 1.3 + PQ ML-KEM-768, GCC + L4S, single concrete `RTCPeerConnection` type | [from-webrtc-rs.md](from-webrtc-rs.md) |
| **Rust `str0m`** | `rtci` (+ `rtci-sfu`, `rtci-turn`, `rtci-moq`) | DTLS 1.3 + PQ hybrid key exchange, SCTP I-DATA (RFC 8260), L4S Prague ECN-CE, FlexFEC/ULPFEC, built-in SFU/TURN/MoQ ecosystem, W3C JSEP + SDP-less `DirectApi` | [from-str0m.md](from-str0m.md) |
| **Go `Pion WebRTC`** | `rtci` (Rust) or `rtci-c` (C11 ABI via cgo) | Zero GC pauses, `#![forbid(unsafe_code)]` core, 4.78 Gbit/s DC throughput, DTLS 1.3 + PQ ML-KEM-768, `rtci-c` drop-in C11/cgo FFI with full RTP + `getStats()` | [from-pion.md](from-pion.md) |
| **C++ `libwebrtc`** | `rtci-c` + `rtci-video` + `rtci-audio` | Eliminates 12+ MiB C++ monolith & GN/depot_tools build, memory-safe Rust core, C11/C++17 CMake & `pkg-config` ABI (`RTCI_ABI_VERSION 1`), PQ DTLS 1.3, RFC 9266 channel binding | [from-libwebrtc.md](from-libwebrtc.md) |
| **`coturn`** | `rtci-turn` (`examples/turn-server`, `deploy/`) | Drop-in `turnserver.conf` + `use-auth-secret` compatibility, +37% userspace throughput (`1,622 Mbit/s`) or `4.82 Gbit/s` Linux eBPF XDP/TC offload, zero-downtime `SIGHUP` TLS reload, `/admin/drain`, `/metrics` | [from-coturn.md](from-coturn.md) |
| **`mediasoup` / `LiveKit`** | `rtci-sfu` + `rtci-whip` + `rtci-stream-driver` | Single-binary pure-Rust SFU (`1.16 ms` p99 / `33.5 MiB` RSS), multi-core `ShardPool` (`UfragMux`), Dynacast, Last-N, Simulcast + VP9/AV1 SVC, zero-SDP `DirectApi` federation, graceful node drain | [from-mediasoup-livekit.md](from-mediasoup-livekit.md) |

## Related References

- **Upgrade from older `rtci` versions**: [migration-0.9-to-1.0.md](../migration-0.9-to-1.0.md)
- **Browser compatibility profiles**: [behaviour-profiles.md](../behaviour-profiles.md) (use `BehaviourProfile::Chrome` whenever talking to browsers)
- **Frame-level media API**: [media.md](../media.md)
- **TURN server operations & hardening**: [turn-server.md](../turn-server.md) and [`deploy/helm/rtci-turn/`](../../deploy/helm/rtci-turn/README.md)
- **SFU architecture & deployment**: [sfu.md](../sfu.md) and [`deploy/helm/rtci-sfu/`](../../deploy/helm/rtci-sfu/README.md)
- **C11 / C++17 ABI reference**: [`rtci-c/README.md`](../../rtci-c/README.md)
