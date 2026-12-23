# `rtci-turn` — Drop-in `coturn` Replacement

Single-binary pure-Rust RFC 8656 / RFC 6062 TURN & STUN server built on [`rtci-turn`](../../rtci-turn/README.md).
Reads standard `coturn` `turnserver.conf` files and `use-auth-secret` HMAC-SHA1 REST credentials,
so existing WebRTC apps (LiveKit, Pion, mediasoup, Janus, custom `RTCPeerConnection` clients) can
switch without changing client code or credential minting.

## Why Switch from `coturn`

- **Memory-safe pure Rust:** `#![forbid(unsafe_code)]` protocol core, zero OpenSSL (`rustls` with
  TLS 1.3 + post-quantum hybrid key exchange and ALPN `stun.turn`).
- **Faster on the same hardware:** **1,622 Mbit/s** userspace vs `coturn` 1,180 Mbit/s (+37%) on
  identical hardware, plus optional Linux XDP/TC eBPF kernel fast-path (`--offload auto`) reaching
  **4.82 Gbit/s** at `0.00` userspace CPU ([BENCHMARK.md](../../BENCHMARK.md)).
- **Hardened SSRF defaults out of the box:** Blocks loopback, RFC 1918, link-local, CGNAT,
  multicast, broadcast, and IPv4-mapped / NAT64 / 6to4 IPv6 peer addresses (`403`) by default —
  including NAT64 and 6to4 rules that `coturn` does not ship by default.
- **Zero-config STUN on port 3478:** Serves rate-limited unauthenticated STUN Binding alongside
  authenticated TURN relaying.

## Option 1: Docker Compose (60 Seconds)

```sh
mkdir -p rtci-turn && cd rtci-turn
curl -fsSLO https://raw.githubusercontent.com/Brainwires/rtci/master/deploy/rtci-turn/docker-compose.yml
curl -fsSLO https://raw.githubusercontent.com/Brainwires/rtci/master/deploy/rtci-turn/turnserver.conf.example
cp turnserver.conf.example turnserver.conf
# Edit `realm=` (and `external-ip=` if behind 1:1 NAT, or `cert=`/`pkey=` for TLS).
export RTCI_TURN_STATIC_AUTH_SECRET="$(openssl rand -hex 32)"
docker compose up -d
```

Open inbound firewall ports:
- `3478/udp` and `3478/tcp` (STUN + TURN UDP/TCP)
- `5349/tcp` (optional `turns:` TLS; `443/tcp` also supported)
- `49152-65535/udp` (and `49152-65535/tcp` for RFC 6062 TCP relaying)

## Option 2: Prebuilt Linux Binary (Bare Metal / systemd / eBPF)

Download the release tarball for your architecture from
[GitHub Releases](https://github.com/Brainwires/rtci/releases):

```sh
VERSION=v1.3.0
ARCH=x86_64 # or aarch64
curl -fsSLO "https://github.com/Brainwires/rtci/releases/download/${VERSION}/rtci-turn-${VERSION}-linux-${ARCH}.tar.gz"
tar -xzf "rtci-turn-${VERSION}-linux-${ARCH}.tar.gz"
sudo install -m 0755 rtci-turn /usr/local/bin/rtci-turn
```

Run directly with an existing `coturn` config file:

```sh
rtci-turn --config /etc/rtci-turn/turnserver.conf
```

On Linux hosts with `CAP_BPF` + `CAP_NET_ADMIN`, enable kernel XDP/TC `ChannelData` offload with
`--offload auto --offload-iface eth0` (see [docs/turn-server.md](../../docs/turn-server.md)).

## Free Public Community STUN Servers

Just need STUN for NAT traversal without deploying a server? Two public community STUN servers
running `rtci-turn` are operated by [reachmy.dev](https://reachmy.dev):

- `stun:turn-us.reachmy.dev:3478` (Kansas City, USA — UDP & TCP)
- `stun:turn-eu.reachmy.dev:3478` (Helsinki, Finland — UDP & TCP)

STUN Binding on port `3478` is free and open to everyone; TURN relaying on those hosts remains
HMAC-authenticated for `reachmy.dev` subscribers.
