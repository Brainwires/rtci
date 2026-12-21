# rtci-turn

A TURN client: allocations for UDP relayed addresses of either family or both,
permissions, channels, refreshes, the long-term credential mechanism, and TCP allocations
(`Connect`, `ConnectionAttempt`, a data connection per peer); and a TURN server
(`server`, feature `server`, on by default): allocations, permissions, channels, long-term
and coturn-style REST credentials, quotas, a bandwidth limit and a peer address policy that
keeps the relay out of private and special-purpose networks
([docs/turn-server.md](../docs/turn-server.md)).

## Specifications

- RFC 8656, Traversal Using Relays around NAT (TURN)
- RFC 6062, TURN extensions for TCP allocations
- RFC 8489, STUN, as TURN uses it

Clause-by-clause status, with the test that proves each clause: [rfc8656](../docs/conformance/audit/rfc8656.md), [rfc6062](../docs/conformance/audit/rfc6062.md).

## Use

`client::Client` runs allocations against a server; the root crate (`rtci`) uses it to
gather relayed candidates over UDP, TCP, TLS and DTLS, so most applications only configure a
`turn:` / `turns:` URL on the peer connection.

`server::Server` is the other side: the repository's `examples/turn-server` runs it on tokio
sockets. Enabling the optional **`tls`** feature adds [`server::tls`] (`TurnTlsListeners`,
`TurnTlsAcceptor`, `ReloadableCertResolver`, `drive_turn_stream` / `spawn_turn_stream`): a native
pure-Rust `tokio-rustls` TURN-over-TLS (`turns:`, RFC 8656 / RFC 7350) listener supporting multiple
TLS ports (e.g. `5349` and `443`), zero-downtime certificate hot-reload via PEM mtime polling
and/or Unix `SIGHUP`, and reusable async stream framing over any `AsyncRead + AsyncWrite`.

## Public Community STUN Servers

Two free public STUN servers powered by `rtci-turn` are operated by
[reachmy.dev](https://reachmy.dev) for the WebRTC community:

- `stun:turn-us.reachmy.dev:3478` — Kansas City, USA
- `stun:turn-eu.reachmy.dev:3478` — Helsinki, Finland

STUN Binding on port `3478` is open and free for everyone; TURN relaying on those hosts remains
HMAC-authenticated for [reachmy.dev](https://reachmy.dev) subscribers.

## Sans-I/O

Datagrams in, datagrams out, deadlines polled: the transport to the server (UDP socket, TCP or TLS connection) belongs to the caller. The crate does no I/O and reads no clock: every call that depends on time takes an `Instant` from the caller.

## Licence

Licensed under either of the [MIT licence](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.

This crate is part of the [`rtci`](../README.md) workspace, which descends from
[webrtc-rs/rtc](https://github.com/webrtc-rs/rtc) and is developed independently;
[FORK.md](../FORK.md) lists what it carries over upstream. Upstream's licence and copyright
notices are retained.
