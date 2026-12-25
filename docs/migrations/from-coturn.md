# Migrating from `coturn` to `rtci-turn`

`rtci-turn` is a single-binary, pure-Rust RFC 8656 / RFC 6062 TURN & STUN server that reads
standard `coturn` `turnserver.conf` files and `use-auth-secret` HMAC-SHA1 REST credentials directly.
Existing WebRTC applications (browsers, LiveKit, Pion, mediasoup, Janus, custom clients) switch with
**zero client or credential-minting changes**.

## Performance & Security Upgrade Summary

| Metric / Capability | `coturn` (C + OpenSSL) | `rtci-turn` 1.4+ (Pure Rust + `rustls`) |
|---|---|---|
| Memory safety | C codebase + OpenSSL | `#![forbid(unsafe_code)]` protocol core (`rtci-turn`), zero OpenSSL (`rustls` + PQ hybrid TLS 1.3) |
| Userspace throughput | `1,180 Mbit/s` | **`1,622 Mbit/s` (+37%)** on identical hardware |
| Linux kernel offload | None | **`rtci-turn-ebpf`** (`--offload auto --offload-iface eth0`): **`4.82 Gbit/s` / `0.687 Mpps`** at `0.00` userspace CPU |
| SSRF peer hardening | Requires manual `denied-peer-ip` rules; misses NAT64/6to4 | Blocks loopback, RFC 1918, link-local, CGNAT, multicast, broadcast, IPv4-mapped, **NAT64 (`64:ff9b::/96`)**, and **6to4 (`2002::/16`)** by default |
| TLS cert reload | Requires restart or `SIGUSR2` | Automatic mtime hot-reload (`--cert-reload-interval 300`) + Unix **`SIGHUP`** with zero dropped allocations |
| Zero-drop rolling deploys | Terminates active calls on `SIGTERM` | **`POST /admin/drain`** + `--alternate-server` (`300 Try Alternate`) + `--drain-timeout 2700` + Prometheus **`/metrics`** |

## Flag-by-Flag `turnserver.conf` Compatibility Matrix

Every option below works as `name=value` in `turnserver.conf` or `--name value` on the CLI (CLI
wins over config file):

| `coturn` Option | `rtci-turn` Status | Notes |
|---|---|---|
| `listening-ip`, `listening-port` | Supported | Repeatable `listening-ip`; default port `3478` |
| `tls-listening-port`, `cert`, `pkey`, `no-tls` | Supported | Pure-Rust `rustls` (TLS 1.3 + 1.2, ALPN `stun.turn`, PQ hybrid KX) |
| `no-udp`, `no-tcp`, `no-tcp-relay` | Supported | RFC 6062 TCP relaying enabled by default; `no-tcp-relay` answers `442` |
| `relay-ip`, `external-ip` | Supported | Supports `PUBLIC` and `PUBLIC/PRIVATE` 1:1 NAT mapping |
| `min-port`, `max-port` | Supported | Default `49152`–`65535` (UDP and RFC 6062 TCP relays) |
| `realm` | Supported | Long-term credential realm |
| `use-auth-secret`, `static-auth-secret`, `rest-api-separator` | Supported | Exact `base64(HMAC-SHA1(secret, "<expiry>:<id>"))` compatibility; prefer `static-auth-secret-file` or `RTCI_TURN_STATIC_AUTH_SECRET` env var |
| `user` | Supported | `name:password` or `name:0x<key>` (`turnadmin -k` hex key); supports MD5 + SHA-256 `PASSWORD-ALGORITHMS` & `USERHASH` |
| `user-quota`, `total-quota`, `max-bps` | Supported | Per-user/total allocation caps (`486`); per-direction bandwidth cap on UDP + RFC 6062 TCP/TLS |
| `max-allocate-lifetime`, `permission-lifetime`, `channel-lifetime`, `stale-nonce` | Supported | Stateless HMAC-SHA256 nonces bound to client 5-tuple |
| `denied-peer-ip`, `allowed-peer-ip`, `allow-loopback-peers` | Supported | CIDR, single IP, or coturn `first-last` ranges; `allowed-peer-ip` overrides default deny ranges |
| `no-software-attribute` | Supported | Suppresses `SOFTWARE` attribute |
| `lt-cred-mech`, `fingerprint`, `no-multicast-peers`, `no-loopback-peers`, `no-cli`, `no-dtls`, `no-rfc5780` | Accepted (always-on default) | Ignored silently because `rtci-turn` enforces these behaviors by default |
| *`rtci-turn` additions* | `static-auth-secret-file`, `metrics-addr`, `alternate-server`, `drain-timeout`, `cert-reload-interval`, `--offload auto --offload-iface <nic>`, `max-permissions`, `max-connections`, `idle-timeout` | Cloud-native operations, Prometheus, graceful drain, and Linux XDP/TC eBPF offload |

Not yet supported (logged and ignored if present in an existing `turnserver.conf`): DTLS client
listener (`turns:...?transport=udp`), SQL/Redis database backends, coturn telnet CLI, `EVEN-PORT` /
`RESERVATION-TOKEN`, and RFC 5780.

## Zero-Downtime Operations: TLS Reload, `/admin/drain`, and `/metrics`

Start `rtci-turn` with its loopback admin & Prometheus endpoint enabled:

```sh
rtci-turn \
  --config /etc/rtci-turn/turnserver.conf \
  --metrics-addr 127.0.0.1:9100 \
  --alternate-server 203.0.113.11:3478 \
  --drain-timeout 2700 \
  --cert-reload-interval 300
```

- **Zero-downtime TLS cert rotation**: `systemctl reload rtci-turn.service` sends `SIGHUP` (and
  periodic mtime checks run every `--cert-reload-interval` seconds), swapping certificates via
  `ArcSwap` without interrupting active allocations.
- **Zero-interruption drain before maintenance or pod eviction**:

```sh
# 1. Stop accepting new Allocate requests (returns 300 Try Alternate / 503) while keeping active calls alive
curl -fsS -X POST http://127.0.0.1:9100/admin/drain

# 2. Poll Prometheus metrics until active allocations hit 0
curl -fsS http://127.0.0.1:9100/metrics | grep -E '^(rtci_turn_active_allocations|rtci_turn_draining) '

# (Optional) Cancel drain and resume accepting new allocations
curl -fsS -X POST http://127.0.0.1:9100/admin/undrain
```

## Production Deployment Kits

- **Kubernetes Helm Chart**: [`deploy/helm/rtci-turn/`](../../deploy/helm/rtci-turn/README.md)
  (`hostNetwork: true`, `preStop` drain hook, `PodDisruptionBudget`, TLS secret mount, `ServiceMonitor`)
- **Terraform / OpenTofu Edge Module**: [`deploy/terraform/rtci-turn-edge/`](../../deploy/terraform/rtci-turn-edge/README.md)
  (`nf_conntrack` `NOTRACK`, 32 MiB socket sysctl tuning, firewall rules, auto-drain reboot guard)
- **Systemd & Docker Compose**: [`deploy/rtci-turn/rtci-turn.service`](../../deploy/rtci-turn/rtci-turn.service),
  [`deploy/rtci-turn/rtci-turn-drain-reboot.sh`](../../deploy/rtci-turn/rtci-turn-drain-reboot.sh),
  and [`deploy/rtci-turn/docker-compose.yml`](../../deploy/rtci-turn/docker-compose.yml)
- **Linux eBPF Kernel Offload**: see [docs/turn-server.md](../turn-server.md) and
  [`examples/turn-server/README.md`](../../examples/turn-server/README.md)
