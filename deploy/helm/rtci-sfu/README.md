# `rtci-sfu` Helm Chart

Official Kubernetes Helm chart for [`rtci-sfu`](../../../rtci-sfu/README.md) — a pure-Rust,
`#![forbid(unsafe_code)]`, sans-I/O Selective Forwarding Unit supporting WHIP/WHEP, multi-core
`ShardPool` shared-socket (`UfragMux`) routing, Dynacast, Last-N, Simulcast + SVC rewriting,
zero-SDP cross-node cascading, and multi-region federation.

## Production Highlights

- **Single-port UDP `UfragMux` with `hostNetwork: true`**: routes thousands of concurrent WebRTC
  peers over a single UDP port (`5000`) without kube-proxy NAT overhead.
- **Zero-drop graceful node drain (`preStop` hook)**: calls `/admin/drain` to trigger
  `RoomManager::begin_drain` (migrating subscribers before publishers) and
  `FederationRouter::begin_node_drain` (rerouting cross-region cascade legs cleanly with PLI
  keyframe requests), waiting up to `preStopDrain.maxWaitSeconds` for `rtci_sfu_active_peers == 0`.
- **Multi-region federation config (`sfu.toml` ConfigMap)**: declares local `region`, peer region
  endpoints, health probe intervals, failover timeout, and active-video leg caps.
- **Prometheus `ServiceMonitor` & `PodDisruptionBudget`**: ready for kube-prometheus-stack and
  safe cluster upgrades (`maxUnavailable: 0`).

## Quick Install

```sh
helm upgrade --install rtci-sfu ./deploy/helm/rtci-sfu \
  --namespace webrtc --create-namespace \
  --set federation.region=us-east \
  --set sfu.publicUdpAddr="203.0.113.20:5000"
```
