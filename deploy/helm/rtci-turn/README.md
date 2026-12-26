# `rtci-turn` Helm Chart

Official Kubernetes Helm chart for [`rtci-turn`](../../rtci-turn/README.md) — a memory-safe,
pure-Rust RFC 8656 / RFC 6062 TURN & STUN server that drops in for `coturn`.

## Key Production Features

- **`hostNetwork: true` DaemonSet (default)** or **Deployment + HPA**: avoids kube-proxy and
  `nf_conntrack` NAT overhead across the `49152-65535` UDP relay port range.
- **Zero-interruption graceful drain (`preStop` hook)**: calls
  `POST http://127.0.0.1:9100/admin/drain` so new `Allocate` requests receive
  `300 Try Alternate` (when `turn.alternateServer` is configured) or `503`, then polls
  `rtci_turn_active_allocations == 0` on `/metrics` within `terminationGracePeriodSeconds: 3600`
  before exiting so active calls are never dropped during rolling upgrades or node drains.
- **Automatic TLS certificate hot-reload**: mounts a Kubernetes TLS Secret (e.g. cert-manager)
  and reloads PEM changes automatically via `--cert-reload-interval` (and `SIGHUP`) with zero
  dropped allocations.
- **Prometheus `ServiceMonitor`**: scrapes `/metrics` including `rtci_turn_active_allocations`,
  `rtci_turn_draining`, relay packet/byte counters, and quota/refusal counters.
- **Optional Linux XDP/TC eBPF offload**: set `ebpf.enabled=true` and `ebpf.iface=<nic>` on
  Linux 5.15+ edge nodes.

## Quick Install

```sh
kubectl create secret generic rtci-turn-auth \
  --from-literal=static-auth-secret="$(openssl rand -hex 32)"

helm upgrade --install rtci-turn ./deploy/helm/rtci-turn \
  --namespace webrtc --create-namespace \
  --set turn.realm=turn.example.org \
  --set auth.existingSecret=rtci-turn-auth \
  --set tls.enabled=true \
  --set tls.secretName=turn-tls-cert
```

## Notes on `ServiceMonitor` and `metricsAddr`

By default, `preStopDrain.metricsAddr` binds `127.0.0.1:9100` so `/admin/drain` and
`/admin/undrain` are reachable only on loopback inside the pod/node. If Prometheus scrapes from
another node via the Kubernetes `Service`, expose a read-only proxy or bind `0.0.0.0:9100`
protected by a `NetworkPolicy` restricting `/admin/*` to cluster-local maintenance jobs.
