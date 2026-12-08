# The TURN server

rtci ships a TURN server (RFC 8656) in two parts:

- **`rtci_turn::server`** (crate `rtci-turn`, feature `server`, on by default): the sans-I/O
  core. Allocations, permissions, channel bindings and their lifetimes, the long-term credential
  mechanism with coturn-compatible REST credentials, quotas, a bandwidth limit and a peer address
  policy. It opens no socket and reads no clock.
- **`examples/turn-server`**: a tokio driver and binary around it, with UDP and TCP listeners, a
  relay port range and coturn-style configuration ([README](../examples/turn-server/README.md)).

It is meant to replace coturn for applications built on rtci (ReachMyDevice, ParolNet's
self-hosting guide). This page is the deployment and hardening reference; the crate
documentation of `rtci_turn::server` has the API.

## Status

Phases 1 and 2 of [#117](https://github.com/Brainwires/rtci/issues/117): UDP relaying over UDP
and TCP client connections, long-term and REST credentials, coturn's hardening defaults. Not
yet: TLS and DTLS listeners, RFC 6062 TCP relaying, dual-stack allocations, EVEN-PORT /
RESERVATION-TOKEN, USERHASH and the SHA-256 password algorithm. Phase 3 (interop with browsers
in the test environment, a security review of the relay path, a soak carrying ReachMyDevice
traffic) comes before anything depends on it in production.

## The core's boundary

```text
            handle_client(now, five-tuple, bytes)       handle_peer(now, relay, peer, bytes)
 clients ─────────────────────────────────────▶  Server  ◀──────────────────────────── relay sockets
         ◀──── Output::ToClient                          Output::ToPeer ────────────▶
                                                 │  ▲
             Output::OpenRelay / CloseRelay ─────┘  └──── relay_opened(now, relay, Some(addr) | None)
             Output::Event (metrics)                       handle_timeout(now), client_closed(tuple)
```

The driver owns every socket. For each `Output::OpenRelay` it binds a UDP socket of the asked
family in its port range and answers `relay_opened` with the address peers reach it at (the
public one behind a NAT), or `None` (the client gets 508). It feeds what each relay socket
receives to `handle_peer`, sends `ToClient` and `ToPeer`, closes the socket on `CloseRelay`, and
calls `handle_timeout` when `poll_timeout` says. A TCP connection's bytes are split with
`stream_frame_len` (STUN messages and padded ChannelData, RFC 8656 section 12.5) and its close
reported with `client_closed`, which deletes its allocation. Every input takes the time; the REST
expiry check uses a wall clock the driver keeps current with `set_unix_time`.

## Deploying

1. A host with a public address, UDP and TCP 3478 and the relay range (UDP 49152-65535 by default)
   open inbound. Behind a 1:1 NAT (a cloud instance), give `external-ip=PUBLIC/PRIVATE`.
2. Credentials. For a rendezvous service that hands out short-lived credentials (what browsers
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
   Static users (`user=name:password` or `user=name:0x<key>`) work as well.
3. Run it under a service manager with the secret file readable by its user only. Logs go to
   standard error (`RUST_LOG=info` by default); a metrics line every `metrics-interval` seconds
   counts allocations, relayed packets and bytes, refusals and drops.

## Hardening defaults

| What | Default | coturn equivalent |
|---|---|---|
| Peers in special-purpose ranges refused (403) | 0.0.0.0/8, 10/8, 100.64/10, 127/8, 169.254/16, 172.16/12, 192.0.0/24, 192.0.2/24, 192.88.99/24, 192.168/16, 198.18/15, 198.51.100/24, 203.0.113/24, 224/4, 240/4, 255.255.255.255; ::/96 (unspecified, loopback, IPv4-compatible), ::1, 64:ff9b:1::/48, 100::/64, 2001::/23, 2001:db8::/32, 3fff::/20, fc00::/7, fe80::/10, fec0::/10, ff00::/8 | `denied-peer-ip` for each, `no-multicast-peers`, `no-loopback-peers` |
| IPv6 forms of IPv4 addresses | IPv4-mapped (`::ffff:a.b.c.d`), NAT64 (`64:ff9b::/96`) and 6to4 (`2002::/16`) are judged by the IPv4 address they carry | `denied-peer-ip=::ffff:0.0.0.0-::ffff:255.255.255.255` (coturn has no NAT64 or 6to4 rule) |
| Allow-list | an allowed range wins over a denied one | `allowed-peer-ip` |
| Loop prevention | nothing relayed to the server's own listening addresses (listen, relay and external IPs on the listening port); ChannelBind to one is 403 | (implicit) |
| Allocation quotas | per user (`user-quota`) and in all (`total-quota`); 486 past either. A REST user is the part after the timestamp, so fresh credentials do not reset it | `user-quota`, `total-quota` |
| Bandwidth | `max-bps` bytes a second per allocation, each direction, one second of burst; excess dropped | `max-bps` |
| Permissions | at most 1024 per allocation (508 past it) | none |
| Nonces | stateless: expiry and an HMAC-SHA256 over it and the client's 5-tuple under a key drawn at start; stale or forged nonces get 438 with a fresh one; 600 s | `stale-nonce=600` |
| Credentials | long-term (RFC 8489 section 9.2), MESSAGE-INTEGRITY and MESSAGE-INTEGRITY-SHA256 accepted and answered in kind, FINGERPRINT on every message; each request on an allocation must use its user (441) | `lt-cred-mech`, `fingerprint` |
| TCP relaying | not implemented (442) | `no-tcp-relay` |
| Binding requests | answered on the TURN port, rate limited per source (20 at once, 10 a second) | (none) |
| SOFTWARE | `rtci`, no version; `no-software-attribute` sends none | `no-software-attribute` |

Everything the core cannot use (malformed input, indications and ChannelData that match no
allocation, permission or channel, responses, unknown methods) is dropped without an answer and
counted.

## coturn options

The binary reads coturn's option names. Supported: `listening-ip`, `listening-port`, `relay-ip`,
`external-ip`, `min-port`, `max-port`, `realm`, `user`, `use-auth-secret`,
`static-auth-secret`, `rest-api-separator`, `user-quota`, `total-quota`, `max-bps`,
`max-allocate-lifetime`, `channel-lifetime`, `permission-lifetime`, `stale-nonce`,
`denied-peer-ip` and `allowed-peer-ip` (CIDR, an address, or `first-last` turned into CIDR
blocks), `allow-loopback-peers`, `no-software-attribute`, `no-udp`, `no-tcp`. Added:
`static-auth-secret-file` (and the `RTCI_TURN_STATIC_AUTH_SECRET` environment variable),
`max-permissions`, `max-connections`, `idle-timeout`, `metrics-interval`. Accepted and ignored,
being what this server always does: `lt-cred-mech`, `fingerprint`, `no-multicast-peers`,
`no-loopback-peers`, `no-tcp-relay`, `no-cli`, `no-tls`, `no-dtls`, `no-rfc5780`, logging
options. Anything else (TLS certificates, the database back ends, the CLI, RFC 5780) is
logged and ignored.

A typical coturn file for a REST deployment therefore loads unchanged, except that the TLS
listener is not started (TURNS needs a TLS terminator in front, or coturn, until the TLS
listener lands).

## What is tested

`rtci-turn/src/server/*_test.rs`, without sockets: the full Allocate, CreatePermission,
Send / Data round trip; ChannelBind and ChannelData both ways, padded over TCP; Refresh,
lifetimes and expiry; 401, 438 (stale, forged, another client's nonce), wrong credentials, 400,
420, 437, 440, 441, 442, 443, 486, 508; REST credential expiry against the passed-in wall clock;
the bandwidth limit; every denied range (IPv4, mapped IPv4, NAT64, 6to4, IPv6) through
CreatePermission, ChannelBind, Send and Data; the allow-list; loop refusal; malformed input;
coturn's `turnadmin -k` key and a REST password computed independently. rtci-turn's own client
runs against the core in memory over UDP and TCP, including twenty minutes of refreshes. The fuzz
target `server_handle_inputs` (rtci-turn) drives the core with raw and harness-signed requests
and checks that nothing is ever relayed to a denied peer or to the server itself.
