# The TURN server

rtci ships a TURN server (RFC 8656, RFC 6062) in two parts:

- **`rtci_turn::server`** (crate `rtci-turn`, feature `server`, on by default): the sans-I/O
  core. UDP and RFC 6062 TCP allocations, dual-stack IPv4+IPv6 allocations, permissions, channel
  bindings and their lifetimes, the long-term credential mechanism (MD5 and SHA-256
  `PASSWORD-ALGORITHMS`, `USERHASH`, and coturn-compatible REST credentials), `DONT-FRAGMENT` and
  ICMP forwarding, quotas, a bandwidth limit and a peer address policy. It opens no socket and
  reads no clock.
- **`rtci_turn::server::tls`** (crate `rtci-turn`, optional feature `tls`): pure-Rust
  `tokio-rustls` native TURN-over-TLS (`turns:`, RFC 8656 / RFC 7350) listener set
  (`TurnTlsListeners`, `TurnTlsAcceptor`), zero-downtime PEM certificate hot-reload
  (`ReloadableCertResolver` backed by `ArcSwap`, reloading on mtime changes and/or Unix `SIGHUP`
  without dropping active allocations), multi-port binding (e.g., `5349` and `443` together), and
  reusable generic `AsyncRead + AsyncWrite` TURN stream framing (`drive_turn_stream` /
  `spawn_turn_stream`) shared across TCP and TLS connections.
- **`examples/turn-server`** & **[`deploy/rtci-turn`](../deploy/rtci-turn/README.md)**: a tokio
  driver, prebuilt Linux binaries, and Docker image (`ghcr.io/brainwires/rtci-turn:latest`) around
  it, with UDP, TCP and TLS listeners, UDP and RFC 6062 TCP relay sockets in a port range,
  rate-limited TCP/TLS data relaying, `DONT-FRAGMENT` socket wiring and coturn-style configuration
  ([README](../examples/turn-server/README.md)).

### Free Public Community STUN Servers

Two free public STUN servers powered by `rtci-turn` are operated by
[reachmy.dev](https://reachmy.dev):

- `stun:turn-us.reachmy.dev:3478` (Kansas City, USA)
- `stun:turn-eu.reachmy.dev:3478` (Helsinki, Finland)

STUN Binding is open and free for everyone; TURN relaying on those hosts stays HMAC-authenticated
for [reachmy.dev](https://reachmy.dev) subscribers.

It is meant to replace coturn for applications built on rtci (ReachMyDevice, ParolNet's
self-hosting guide). This page is the deployment and hardening reference; the crate
documentation of `rtci_turn::server` has the API.

## Status

Phases 1–3 of [#117](https://github.com/Brainwires/rtci/issues/117) are implemented:

- **Transport & listeners:** UDP, TCP and TLS (`rustls` with BCP 195 + PQ hybrid key exchange,
  ALPN `stun.turn`) client listeners.
- **Relaying:** RFC 8656 UDP relaying (Send/Data indications, ChannelData padded over stream
  transports, `DONT-FRAGMENT`, ICMP `Data` indications), dual-stack IPv4+IPv6 allocations
  (`ADDITIONAL-ADDRESS-FAMILY` / `ADDRESS-ERROR-CODE`), and RFC 6062 TCP relaying (`Connect`,
  `ConnectionAttempt`, `ConnectionBind` over both TCP and TLS, outbound peer connections bound to
  the configured `relay-ip`, and per-direction `max-bps` rate limiting on spliced data streams).
- **Authentication:** RFC 8489 long-term credentials (`MESSAGE-INTEGRITY` and
  `MESSAGE-INTEGRITY-SHA256`), `PASSWORD-ALGORITHMS` (SHA-256 + MD5), `USERHASH` static user
  lookup, and coturn-compatible `use-auth-secret` REST credentials.
- **Verification:** unit and in-memory client/server tests, deterministic virtual-time soak and
  loopback integration tests (`rtci-turn/tests/server_soak.rs`), fuzzing
  (`server_handle_inputs`), Phase 3 security review fixes (see
  [docs/security-review-brief.md](security-review-brief.md#turn-server-rtci-turnserver-and-examplesturn-server)),
  and real-network + browser interop in `scripts/test-env/` (`tests/testenv_turn_server.rs` and
  Chromium/Firefox/WebKit relay cells in `scripts/test-env/interop/scenarios.spec.mjs`).

Not yet implemented: DTLS listener (`turns:...?transport=udp`), `EVEN-PORT` /
`RESERVATION-TOKEN` (answered 420), database back ends, coturn CLI, and RFC 5780.

## The core's boundary

```text
            handle_client(now, five-tuple, bytes)       handle_peer(now, relay, peer, bytes)
 clients ─────────────────────────────────────▶  Server  ◀──────────────────────────── relay sockets
         ◀──── Output::ToClient                          Output::ToPeer[DontFragment] ──▶
                                                 │  ▲
         Output::Open[Tcp]Relay / CloseRelay ────┘  └──── relay_opened(now, relay, Some(addr) | None)
         Output::ConnectPeer / BindDataConnection         peer_connected / peer_connect_result /
         Output::ClosePeerConnection / Event              peer_connection_closed / handle_timeout /
                                                          client_closed(tuple)
```

The driver owns every socket. For each `Output::OpenRelay` or `Output::OpenTcpRelay` it binds a
UDP socket or TCP listener of the asked family in its port range and answers `relay_opened` with
the address peers reach it at (the public one behind a NAT), or `None` (the client gets 508, or
`ADDRESS-ERROR-CODE` when the other family of a dual-stack allocation succeeded). It feeds what
each UDP relay socket receives to `handle_peer`, sends `ToClient`, `ToPeer` and
`ToPeerDontFragment` (toggling `IP_MTU_DISCOVER` / `IP_DONTFRAG` / `IPV6_DONTFRAG` on the relay
socket), closes sockets on `CloseRelay`, and calls `handle_timeout` when `poll_timeout` says.
For RFC 6062 TCP allocations it binds outbound `ConnectPeer` sockets to the configured `relay-ip`,
reports inbound/outbound peer connections (`peer_connected`, `peer_connect_result`), splices
client TCP or TLS data connections on `BindDataConnection` under `max-bps` pacing, and reports
closures via `peer_connection_closed`.

A TCP or TLS connection's bytes are split with `stream_frame_len` (STUN messages and padded
ChannelData, RFC 8656 section 12.5) and its close reported with `client_closed`, which deletes
its allocation. If a TCP/TLS client falls behind and fills its bounded outbound queue, the driver
evicts and closes the slow connection immediately rather than silently dropping framed control
responses. Every input takes the time; the REST expiry check uses a wall clock the driver keeps
current with `set_unix_time`.

## Deploying

1. A host with a public address, UDP and TCP 3478 (and TCP 5349 when TLS is enabled) and the
   relay range (UDP and TCP 49152-65535 by default) open inbound. Behind a 1:1 NAT (a cloud
   instance), give `external-ip=PUBLIC/PRIVATE`.
2. TLS (optional, recommended for `turns:`): pass `cert=/path/to/fullchain.pem` and
   `pkey=/path/to/privkey.pem` (port `tls-listening-port=5349` by default). The listener serves
   TLS 1.3 and TLS 1.2 with `ALPN: stun.turn`.
3. Credentials. For a rendezvous service that hands out short-lived credentials (what browsers
   and rtci's `RTCIceServer` take), REST:

   ```text
   realm=example.org
   use-auth-secret
   static-auth-secret-file=/etc/rtci-turn/secret
   ```

   The service computes, for a credential valid until `expiry` (Unix seconds) for user `id`:

   ```text
   username   = "<expiry>:<id>"
   credential = base64(HMAC-SHA1(secret, username))
   ```

   exactly as for coturn (`rtci_turn::rest::rest_password` computes it in Rust). The server
   refuses the username once the expiry has passed, on every request, so an allocation ends at
   its first refresh after that; rotate credentials before (`rotate_ice_servers` in `rtci`).
   Static users (`user=name:password` or `user=name:0x<key>`) work as well; password-based static
   users support both MD5 and SHA-256 `PASSWORD-ALGORITHMS` and `USERHASH`.
4. Run it under a service manager with the secret and private-key files readable by its user
   only. Logs go to standard error (`RUST_LOG=info` by default); a metrics line every
   `metrics-interval` seconds counts allocations, relayed packets and bytes, TCP connections,
   ICMP indications, refusals and drops.

## Hardening defaults

| What | Default | coturn equivalent |
|---|---|---|
| Peers in special-purpose ranges refused (403) | 0.0.0.0/8, 10/8, 100.64/10, 127/8, 169.254/16, 172.16/12, 192.0.0/24, 192.0.2/24, 192.88.99/24, 192.168/16, 198.18/15, 198.51.100/24, 203.0.113/24, 224/4, 240/4, 255.255.255.255; ::/96 (unspecified, loopback, IPv4-compatible), ::1, 64:ff9b:1::/48, 100::/64, 2001::/23, 2001:db8::/32, 3fff::/20, fc00::/7, fe80::/10, fec0::/10, ff00::/8 | `denied-peer-ip` for each, `no-multicast-peers`, `no-loopback-peers` |
| IPv6 forms of IPv4 addresses | IPv4-mapped (`::ffff:a.b.c.d`), NAT64 (`64:ff9b::/96`) and 6to4 (`2002::/16`) are judged by the IPv4 address they carry | `denied-peer-ip=::ffff:0.0.0.0-::ffff:255.255.255.255` (coturn has no NAT64 or 6to4 rule) |
| Allow-list | an allowed range wins over a denied one | `allowed-peer-ip` |
| Loop prevention | nothing relayed to the server's own listening addresses (listen, relay and external IPs on the listening and TLS ports); ChannelBind and Connect to one are 403 | (implicit) |
| Allocation quotas | per user (`user-quota`) and in all (`total-quota`); 486 past either. A REST user is the part after the timestamp, so fresh credentials do not reset it | `user-quota`, `total-quota` |
| Bandwidth | `max-bps` bytes a second per allocation, each direction, one second of burst; excess UDP dropped, RFC 6062 TCP/TLS data streams paced per direction | `max-bps` |
| Permissions & TCP connections | at most 1024 permissions per allocation, 64 RFC 6062 TCP peer connections per allocation, 4096 total (508 past each); 30 s `Connect`/`ConnectionBind` timeout | none |
| Nonces | stateless: expiry and an HMAC-SHA256 over it and the client's 5-tuple under a key drawn at start; stale or forged nonces get 438 with a fresh one; 600 s | `stale-nonce=600` |
| Credentials | long-term (RFC 8489 section 9.2), `PASSWORD-ALGORITHMS` (SHA-256 + MD5), `USERHASH`, `MESSAGE-INTEGRITY` and `MESSAGE-INTEGRITY-SHA256` accepted and answered in kind, `FINGERPRINT` on every message; each request on an allocation must use its user (441) | `lt-cred-mech`, `fingerprint` |
| TCP relaying (RFC 6062) | enabled by default in `examples/turn-server` (`no-tcp-relay` disables, answering 442); disabled by default in `rtci_turn::server::Server` (`with_tcp_relay(true)` opts in) | `no-tcp-relay` |
| TLS listener | started when both `cert` and `pkey` are set (`no-tls` disables); 10 s handshake deadline, ALPN `stun.turn` | `cert`, `pkey`, `tls-listening-port`, `no-tls` |
| Slow TCP/TLS clients | bounded 256-message outbound queue; full queue or idle timeout closes the connection immediately and deletes its allocation | (none) |
| Binding requests | answered on the TURN port, rate limited per source (20 at once, 10 a second) | (none) |
| SOFTWARE | `rtci`, no version; `no-software-attribute` sends none | `no-software-attribute` |

Everything the core cannot use (malformed input, indications and ChannelData that match no
allocation, permission or channel, responses, unknown methods) is dropped without an answer and
counted.

## coturn options

The binary reads coturn's option names. Supported: `listening-ip`, `listening-port`,
`tls-listening-port`, `cert`, `pkey`, `no-tls`, `no-tcp-relay`, `relay-ip`, `external-ip`,
`min-port`, `max-port`, `realm`, `user`, `use-auth-secret`, `static-auth-secret`,
`rest-api-separator`, `user-quota`, `total-quota`, `max-bps`, `max-allocate-lifetime`,
`channel-lifetime`, `permission-lifetime`, `stale-nonce`, `denied-peer-ip` and
`allowed-peer-ip` (CIDR, an address, or `first-last` turned into CIDR blocks),
`allow-loopback-peers`, `no-software-attribute`, `no-udp`, `no-tcp`. Added:
`static-auth-secret-file` (and the `RTCI_TURN_STATIC_AUTH_SECRET` environment variable),
`max-permissions`, `max-connections`, `idle-timeout`, `metrics-interval`. Accepted and ignored,
being what this server always does: `lt-cred-mech`, `fingerprint`, `no-multicast-peers`,
`no-loopback-peers`, `no-cli`, `no-dtls`, `no-rfc5780`, logging options. Anything else (database
back ends, the CLI, DTLS, RFC 5780) is logged and ignored.

## What is tested

- **Unit and protocol tests** (`rtci-turn/src/server/*_test.rs`, without sockets): Allocate
  (single- and dual-stack, UDP and RFC 6062 TCP), CreatePermission, Send / Data round trip;
  ChannelBind and ChannelData both ways, padded over TCP; `DONT-FRAGMENT` and ICMP `Data`
  indications; Refresh, lifetimes and expiry; 401, 438 (stale, forged, another client's nonce),
  wrong credentials, SHA-256 `PASSWORD-ALGORITHMS` and `USERHASH`, 400, 420, 437, 440, 441, 442,
  443, 446, 447, 486, 508; REST credential expiry against the passed-in wall clock; the bandwidth
  limit; every denied range (IPv4, mapped IPv4, NAT64, 6to4, IPv6) through CreatePermission,
  ChannelBind, Connect, Send and Data; the allow-list; loop refusal; malformed input; coturn's
  `turnadmin -k` key and a REST password computed independently.
- **Soak and loopback integration tests** (`rtci-turn/tests/server_soak.rs`): 60-allocation
  virtual-time churn over 2 simulated hours with refresh cycles, 438 stale-nonce rotations,
  permission/channel refreshes, and bidirectional traffic; `user_quota`, `total_quota` (including
  REST user-key tracking) and `max_bps` burst enforcement with explicit zero-leak verification
  (`allocation_count() == 0`, all relays closed, `poll_timeout().is_none()`); plus real loopback
  UDP, TCP, and RFC 6062 TCP-relay end-to-end tests.
- **Driver unit tests** (`examples/turn-server/turn-server.rs`): CIDR range parsing, hex keys,
  multi-record TLS ciphertext consumption without truncation, rate-limited TCP and TLS-to-peer
  bidirectional relay, and outbound TCP relay-IP binding.
- **Real-network and browser interop** (`scripts/test-env/`): `scripts/test-env/rtci-turn/start.sh`
  runs `examples/turn-server` alongside coturn in the `turn` network namespace (`:3482` UDP/TCP,
  `:5351` TLS). `tests/testenv_turn_server.rs` verifies `rtci` peers behind symmetric NATs over
  UDP, TCP, and TLS; `scripts/test-env/interop/scenarios.spec.mjs` verifies Chromium, Firefox and
  WebKit reaching Rust in relay-only mode (UDP with data channel + Opus audio, and TCP) through
  `rtci-turn`.
- **Fuzzing:** `server_handle_inputs` (`rtci-turn/fuzz/`) drives the core with raw and
  harness-signed requests and checks that nothing is ever relayed to a denied peer or to the
  server itself.
