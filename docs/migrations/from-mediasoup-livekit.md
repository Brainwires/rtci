# Migrating from `mediasoup` or `LiveKit` to `rtci-sfu`

`rtci-sfu` is a pure-Rust (`#![forbid(unsafe_code)]`), sans-I/O Selective Forwarding Unit library
built directly on `rtci`. Instead of managing Node.js-to-C++ worker IPC (`mediasoup`) or a
Go/Pion GC media server (`LiveKit`), you compile a single Rust binary (or embed `rtci-sfu` directly
into your existing Rust backend) with predictable sub-millisecond tail latency (`1.16 ms` p99 /
`33.5 MiB` RSS in live SFU benchmarks).

## Feature Mapping

| Capability | `mediasoup` (Node.js + C++) | `LiveKit` (Go / Pion) | `rtci-sfu` 1.4+ (Pure Rust) |
|---|---|---|---|
| Architecture | JS signaling + C++ worker subprocesses over pipes | Go server + Redis/LiveKit protocol | Sans-I/O Rust library (`RoomManager`, `Room`, `Sfu`) + optional `ShardPool` (`SO_REUSEPORT` + `UfragMux`) |
| Ingress / Egress | Custom WebSocket JSON signaling | LiveKit SDK / WHIP | Native RFC 9725 **WHIP / WHEP** (`rtci-whip`) + custom signaling + `rtci-ingest` (RTMP/SRT) + `rtci-record` (WebM/fMP4/LL-HLS) |
| Multi-core scaling | 1 C++ worker per CPU core (explicit `PipeTransport` between rooms) | Go goroutines + GC | `ShardSfuHost` over `rtci_stream_driver::shard::ShardPool` sharing one UDP port via `UfragMux` |
| Simulcast & SVC | Simulcast RID + VP9/AV1 SVC | Simulcast + Dynacast + VP9/AV1 SVC | `SubscriberLayers` (RID) + `SvcLayerRouter` (VP8/VP9/AV1 Dependency Descriptor) + `StreamRewriter` |
| Bandwidth Optimization | `Consumer.setPreferredLayers` | Dynacast + adaptive stream | Built-in **Dynacast** hold-down layer pause/resume + **Last-N** video cap + priority-weighted `bwe` allocator |
| Active Speaker | `AudioLevelObserver` | Dominant speaker detection | RFC 6464 `ActiveSpeakerDetector` (`rtci_sfu::speaker`) with EMA smoothing, VAD gating & hold-time hysteresis |
| Multi-region Cascading | Manual `PipeTransport` mesh | Multi-region mesh | Zero-SDP `DirectApi` encrypted cascade (`rtci_sfu::cascade`) + health-weighted Dijkstra `FederationRouter` (`rtci_sfu::federation`) |
| Graceful Node Drain | Custom room migration | Node drain | `RoomManager::begin_drain` (subscribers ordered before publishers, `RoomError::NodeDraining`) + `FederationRouter::begin_node_drain` |

## Replacing `mediasoup` Worker/Router/Consumer Concepts

| `mediasoup` Concept | `rtci-sfu` Equivalent |
|---|---|
| `Worker` (per CPU core) | `rtci_sfu::shard::ShardSfuHost` over `ShardPool` |
| `Router` (per room) | `rtci_sfu::room::Room` managed by `RoomManager` |
| `WebRtcTransport` | `RTCPeerConnection` multiplexed on a single UDP port via `UfragMux` |
| `Producer` | Publisher track in `Room` (with RID / SVC layer tracking) |
| `Consumer` | Subscriber leg with `StreamRewriter`, `SubscriberLayers` / `SvcLayerRouter`, and Last-N state |
| `PipeTransport` | `rtci_sfu::cascade` (zero-SDP encrypted DTLS/SRTP/SCTP trunk) |
| `AudioLevelObserver` | `rtci_sfu::speaker::ActiveSpeakerDetector` |

## Enabling Dynacast, Last-N, Multi-Region Federation, and Graceful Drain

```rust,ignore
use std::time::Duration;
use rtci_sfu::federation::{FederationConfig, FederationRouter, NodeId};
use rtci_sfu::room::{Room, RoomConfig, RoomManager};

// 1. Multi-room manager with Dynacast hold-down & Last-N video cap
let mut manager = RoomManager::new();
let room = Room::new("standup-room", RoomConfig::default())
    .with_dynacast_pause_delay(Duration::from_secs(3));
// Every tick, poll Dynacast directives to send RTCP pause/resume to publishers:
// let directives = room.poll_dynacast(now);

// 2. Multi-region federation router (health-weighted Dijkstra + active-speaker pinning)
let mut fed = FederationRouter::new("us-east".into(), FederationConfig::default());

// 3. Zero-drop graceful node drain (e.g., from Kubernetes preStop /admin/drain):
//    - Rejects new joins with RoomError::NodeDraining { target_node }
//    - Emits migration directives ordering subscribers BEFORE publishers
//    - Reroutes cross-region cascade legs around the draining node with automatic PLI
let directives = manager.begin_drain(Some("sfu-us-east-2".into()), now, None);
let fed_actions = fed.begin_node_drain(&NodeId::from("us-east"));
```

## Deploying `rtci-sfu` on Kubernetes

Use the official Helm chart in [`deploy/helm/rtci-sfu/`](../../deploy/helm/rtci-sfu/README.md),
which ships with `hostNetwork: true`, `PodDisruptionBudget`, Prometheus `ServiceMonitor`,
multi-region `sfu.toml` federation config, and a `preStop` graceful-drain hook:

```sh
helm upgrade --install rtci-sfu ./deploy/helm/rtci-sfu \
  --namespace webrtc --create-namespace \
  --set federation.region=us-east \
  --set sfu.publicUdpAddr="203.0.113.20:5000"
```

See also:
- [docs/sfu.md](../sfu.md) — deep dive into single-port `UfragMux`, layer switching, and `StreamRewriter`
- [`examples/sfu/`](../../examples/sfu/README.md) — runnable WHIP/WHEP simulcast & SVC SFU
- [`examples/sfu-federation/`](../../examples/sfu-federation/README.md) — 3-region federation simulation with failover and hysteresis recovery
- [`examples/shard-pool-server/`](../../examples/shard-pool-server/README.md) — multi-core `ShardPool` server
