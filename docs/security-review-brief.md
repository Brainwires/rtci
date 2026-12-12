# Security review brief

For an external reviewer (a firm or an independent cryptographer) starting from nothing but
this repository. It says what to review, against which threat model, where the attack surface
is, what the project has already checked and how, what it knows is left, and what we most want
answered. Every statement points at a file; where a document disagreed with the code, the
document was corrected (see [Documentation corrected for this brief](#documentation-corrected-for-this-brief)).

Prepared 2026-12-03 at workspace version 0.6.1 (commit `114aa499e`). No external security
review has been done. Every check listed under [What has been done](#what-has-been-done) was
written and judged by the project itself: treat it as a map of claims to verify, not as
assurance.

## The system in one paragraph

rtci is a WebRTC engine in Rust, built sans-I/O: the library opens no socket, reads no clock
and starts no thread. The application hands it datagrams with an address and a time, and takes
datagrams and timer deadlines back (`rtci::sansio::Protocol`, README "Common Use Cases").
The engine does ICE / STUN / TURN, DTLS 1.2 and 1.3, DTLS-SRTP, SRTP / SRTCP, SCTP and data
channels, RTP / RTCP with the interceptor pipeline, SDP offer / answer, mDNS candidates and
SFrame. It is a fork of `webrtc-rs/rtc`; [FORK.md](../FORK.md) lists everything the fork adds,
including its own DTLS 1.3 (`rtci-dtls/src/dtls13/`, about 23,500 lines with tests).

## Scope

### In scope

Every published crate ([README.md](../README.md), the crate table under "Crates"):

| Crate | What it does | First reached by |
|---|---|---|
| `rtci` (root, `src/`) | Peer connection: demultiplexing (RFC 7983), transports, handlers, SDP / JSEP, settings | every datagram, every description |
| `rtci-stun`, `rtci-ice` | STUN messages and integrity; the ICE agent, consent, candidate pairs | anyone who can send a UDP / TCP datagram |
| `rtci-turn` | TURN client (UDP, TCP, TLS allocations) and sans-I/O TURN server (`rtci_turn::server`, feature `server`) | the TURN server or any unauthenticated TURN/STUN sender on the server's listeners |
| `rtci-mdns` | mDNS responder and resolver for `.local` candidates | anyone on the link |
| `rtci-dtls` | DTLS 1.2 and 1.3, cookies, resumption, connection ids, exporter | anyone who can send a datagram (pre-handshake) |
| `rtci-srtp` | SRTP / SRTCP, replay, key derivation, Cryptex | the authenticated peer; on-path attacker (forgeries) |
| `rtci-sctp`, `rtci-datachannel` | SCTP over DTLS, DCEP, data channels | the authenticated peer |
| `rtci-rtp`, `rtci-rtcp`, `rtci-interceptor` | RTP / RTCP parsing, depacketizers, NACK, TWCC, GCC, FEC | the authenticated peer (after SRTP) |
| `rtci-sdp` | SDP parsing and writing | the signalling channel |
| `rtci-sframe` | SFrame (RFC 9605) encryption and decryption | the remote sender's media |
| `rtci-media` | Ogg, IVF, H.264 / H.265 Annex B readers, sample builder | files the application plays |
| `rtci-crypto` | The provider boundary: traits, built-in providers, `SecretVec`, stack scrubbing | everything above |
| `rtci-shared` | Replay detector, RFC 4571 / TURN stream framing, interface enumeration | ICE-TCP and TURN streams |
| `rtci-stream-driver` (`examples/stream-driver/`) | The tokio driver for the stream transports; it does I/O | TCP and TLS peers |

`rtci-stream-driver` is a published crate although its source sits under `examples/`;
SECURITY.md's scope names it.

### Cryptographic providers and features

The engine's cryptography goes through `rtci-crypto` (`RTCCryptoProvider`, `RTCCrypto`,
`RTCRandom` in `rtci-crypto/src/traits.rs`); `scripts/check-crypto-boundary.py` fails CI when
another crate names a crypto implementation. Its allowed exceptions are the certificate crates
(`CERTIFICATE_FORMAT_ALLOWED`: `rcgen`, `rustls`, `webpki` (`rustls-webpki`), `x509-parser`,
`der-parser`, `pem`): rustls does its own TLS for TURN over TLS and `stuns:` servers, on ring or
aws-lc-rs per feature, the key exchange groups set by the engine in one order on both
(`src/peer_connection/turn_tls.rs` `rustls_provider`: `X25519MLKEM768` first; on ring through
the engine's own rustls `CryptoProvider`, `rtci-dtls/src/rustls_provider.rs`: ring's suites and
webpki's ring signature algorithms, with the hybrid from `rtci-crypto`'s ring provider), and rcgen
generates certificates (`docs/key-erasure.md`, "Inside the providers", the paragraph after the
table).

| Feature | What it brings | Where |
|---|---|---|
| `crypto-ring` (default) | `rtci-ring` 0.17.14 from crates.io (rtci's fork of ring 0.17.14 that erases RSA key limbs; library name `ring`), plus RustCrypto `aes`, `ctr`, `ccm`, `sha1`, `sha2`, `md-5`, and `ml-kem` 0.3.4 (pure Rust, FIPS 203) for the ML-KEM-768 half of the hybrid key share `X25519MLKEM768`, which ring lacks (`docs/crypto-provider-decisions.md`, "Key shares", the design change) | `Cargo.toml:87-90`, `rtci-crypto/Cargo.toml:19-31` |
| `crypto-aws-lc-rs` | `aws-lc-rs` (AWS-LC, C); AWS-LC's ML-KEM for `X25519MLKEM768` | same |
| both | Additive: both compile, ring is not silently replaced | `docs/crypto-provider-decisions.md` ("Feature and provider selection invariants") |
| neither + a custom provider | The application implements the traits | `rtci-crypto/tests/custom_provider.rs`, `tests/no_builtin_crypto_provider.rs`, CI job `rtci_crypto_custom_provider` |
| `openssl`, `vendored-openssl` | SRTP AES-CM keystream from OpenSSL only | `rtci-crypto/src/openssl_ctr.rs`, FORK.md (removed upstream, kept here) |
| `ecdsa-rfc6979` | Deterministic ECDSA with RustCrypto `p256` / `p384` | `Cargo.toml:211-216` |
| `turn-tls-webpki-roots` | Mozilla roots for TURN over TLS (rustls) | `Cargo.toml:199-201` |
| `chrome-defaults`, `performance-defaults` | Change protocol defaults for every user in the build | `docs/behaviour-profiles.md` |

The providers' primitives themselves (ring, AWS-LC, RustCrypto, OpenSSL) are out of scope;
how rtci calls them, wraps their key objects and handles their outputs is in scope.

### Out of scope

- `rtci-video` (published from 0.6.12; codec back-ends that parse peer video, with their own risk
  write-up in `docs/video-pipeline.md` sections 4.7 and 4.8, lines 460-640).
- The other example programs (except `examples/turn-server`, documented in [TURN server](#turn-server-rtci-turnserver-and-examplesturn-server) below), the fuzz crates, benchmarks, the test environment and its peers.

### What the application owns

These are outside the engine by design; a finding here is a documentation finding unless the
engine makes the application's job impossible.

- **The signalling channel.** SDP carries the DTLS certificate fingerprints and the ICE
  password; whoever can change it can sit in the middle. Identity assertions and their
  verification (RFC 8827 section 5) are the application's (`docs/conformance/audit/rfc8827.md`).
- **I/O, sockets, time, threads.** Which addresses are bound, how many peer connections exist
  (every bound below is per association or per endpoint, none across peer connections), signal
  handlers and thread-locals (`docs/key-erasure.md:236-241`).
- **Secrets it holds.** Its own credential values (public `String` fields), the bytes of
  `State::marshal_binary` (master secret in the clear, `docs/key-erasure.md:571-575`), the
  PKCS#8 and `rcgen::KeyPair` it supplies, SFrame keys and SFrame counter persistence
  (`rtci-sframe/src/context.rs:331-345`).
- **Opt-outs it turns on**, listed under [Known limitations](#known-limitations-and-residual-risks).

## Threat model

There is no separate threat-model document. What exists: the reporting scope in
[SECURITY.md](../SECURITY.md); the RFC 8826 and RFC 8827 clause tables
([rfc8826.md](conformance/audit/rfc8826.md), [rfc8827.md](conformance/audit/rfc8827.md)), with
the engine-level rows pinned in `tests/security_architecture.rs`; and the hardening list in
FORK.md ("Hardening (fork only)", line 338). The model below is assembled from those.

**Attackers**, from most to least reachable:

1. **Off-path sender.** Sends any datagram to a bound address, spoofing source addresses. Has
   no keys. Goals: crash, exhaust memory or CPU, amplify, disturb ICE / DTLS state.
2. **On-path attacker.** Sees, drops, delays, replays and modifies datagrams; does not control
   signalling. Goals: decrypt, forge, downgrade, desynchronise.
3. **LAN neighbour.** As 1, plus mDNS on the link.
4. **TURN / STUN server, or a sender that passes the TURN client's server-address filter.**
5. **The authenticated remote peer.** Completed ICE and DTLS with the fingerprint in the
   remote description. Goals: exhaust memory or CPU, hit parser bugs in SCTP, DCEP, RTP / RTCP,
   depacketizers, SFrame.
6. **Whoever controls signalling.** Can substitute fingerprints (outside the engine, above),
   and can feed arbitrary SDP to the parser.
7. **Later memory disclosure.** Reads freed heap, dead stack or a core dump after a session.
   Goal: recover keys (RFC 7714 section 13.1).
8. **Untrusted media files** handed to `rtci-media` readers.

**What the engine is meant to guarantee**

- Media and data confidential and authentic under keys from a DTLS handshake whose peer
  certificate matches the remote description's fingerprint.
- No non-STUN packet before ICE consent; consent expires after 30 s without a response
  (`tests/security_architecture.rs::only_stun_is_sent_before_ice_has_verified_consent`, RFC 7675 rows).
- No panic, unbounded memory or unbounded CPU from peer input; bounds per association and per
  DTLS endpoint (next section).
- Secret key material erased before its memory is freed, and not left in dead stack frames on
  the measured platforms (`docs/key-erasure.md`).
- No keying material reachable through the public API
  (`tests/security_architecture.rs::the_api_gives_the_application_no_keying_material`).

**Not claimed by any document here:** protection against traffic analysis and metadata
(packet sizes and timing; RTP header extensions are in the clear unless Cryptex is
negotiated), IP address privacy beyond mDNS host candidates and relay policies, side channels
other than the constant-time comparisons and what the providers guarantee, CPU registers and
signal frames (`docs/key-erasure.md:236-241`, owner
ruling in `docs/conformance/audit/RULES.md`).

## Attack surface, ranked by exposure

### 1. Before any authentication (attackers 1, 3, 4, 6)

| Surface | Entry point | Notes |
|---|---|---|
| Demultiplexing | `src/peer_connection/handler/demuxer.rs` | RFC 7983 first-byte ranges; others dropped before ICE |
| STUN parsing | `rtci-stun/src/message.rs:204` (`unmarshal_binary`), `rtci-stun/src/integrity.rs` | MESSAGE-INTEGRITY compared in constant time (`integrity.rs:149`) |
| ICE agent | `rtci-ice/src/agent/mod.rs:5295` (`handle_inbound`), `:5429` (requests) | Role, PRIORITY, nominations read only from what MESSAGE-INTEGRITY covers (FORK.md:338-370) |
| ICE-TCP / TURN stream framing | `rtci-shared` (`tcp_frame_decoder`, `turn_stream_decoder` fuzz targets) | |
| DTLS admission and cookies | `rtci-dtls/src/endpoint.rs:450` (`admit`), `:544` (`admit_dtls13`), `:969` (`read`); `rtci-dtls/src/cookie.rs`; `rtci-dtls/src/dtls13/hello.rs` | Up to 32 unverified associations for ClientHellos too long for one record (`endpoint.rs:78`) |
| DTLS handshake before Finished | `rtci-dtls/src/flight/`, `rtci-dtls/src/conn/mod.rs`, `rtci-dtls/src/dtls13/{handshake,conn}.rs`, `rtci-dtls/src/fragment_buffer/` | Epoch-0 records are unauthenticated: reassembly bounds below |
| Cookie skip over ICE | CHANGELOG.md:253-267 (`feat/fast-setup-1`) | The peer connection's DTLS server answers the first ClientHello without a cookie exchange, relying on ICE having verified the address |
| mDNS | `rtci-mdns/src/` | Bounds listed in FORK.md "Hardening" |
| TURN responses | `rtci-turn/src/client/mod.rs:672` (`handle_inbound`) | Unsigned 401 / 438 accepted as RFC 8489 requires (FORK.md:372-398) |
| SDP | `rtci-sdp/src/description/session.rs:847`; `src/peer_connection/mod.rs:2039` (`set_remote_description`) | Exposure is whatever the application's signalling lets through |

SCTP's INIT and cookie handling (`rtci-sctp/src/endpoint/mod.rs:279`) is pre-authentication
for SCTP itself, but in a peer connection SCTP runs inside an authenticated DTLS association:
it belongs to tier 2 there, and to tier 1 only for an application that runs `rtci-sctp` over
another transport.

### 2. After the handshake (attackers 2 and 5)

| Surface | Entry point |
|---|---|
| SRTP / SRTCP decryption, replay, ROC, key lifetime, Cryptex | `rtci-srtp/src/context/srtp.rs:130`, `rtci-srtp/src/context/srtcp.rs:18`, `rtci-srtp/src/context/mod.rs:269-288` |
| RTP / RTCP parsing, depacketizers, interceptors | `rtci-rtp/src/`, `rtci-rtcp/src/`, `rtci-interceptor/src/` |
| SCTP association | `rtci-sctp/src/association/mod.rs` |
| DCEP and data channels | `rtci-datachannel/src/message/`, `src/peer_connection/handler/datachannel.rs` |
| SFrame decryption and replay | `rtci-sframe/src/context.rs:516` |
| DTLS 1.3 post-handshake messages (KeyUpdate, NewSessionTicket, ACK, connection ids) | `rtci-dtls/src/dtls13/conn.rs`, `handshake.rs` |

### 3. Resource bounds

| Bound | Value | Where |
|---|---|---|
| DTLS reassembly, one association (1.2 fragments and 1.3 messages) | 896 KiB (7 x 128 KiB) | `rtci-dtls/src/fragment_buffer/mod.rs:30`, `rtci-dtls/src/dtls13/conn.rs:58` |
| DTLS reassembly, all associations of one endpoint | 28 MiB (32 x 896 KiB) | `rtci-dtls/src/endpoint.rs:100` |
| DTLS fragments per message / messages buffered / message length | 256 / 32 / 128 KiB (1.2); 256 KiB (1.3) | `rtci-dtls/src/fragment_buffer/mod.rs:37,42,46`; `rtci-dtls/src/dtls13/conn.rs:47` |
| DTLS unverified associations | 32, 120 s idle lifetime | `rtci-dtls/src/endpoint.rs:78-90` |
| DTLS early encrypted records; pre-handshake application data | 64; 16 packets / 64 KiB | `rtci-dtls/src/conn/mod.rs:90,96,98` |
| SCTP incomplete inbound messages, one association | 64 MiB default, plus a 5 MiB receive buffer | `src/peer_connection/transport/sctp/mod.rs:44,48`; `src/peer_connection/configuration/setting_engine.rs:3525-3542` |
| SCTP receive TSN window; reconfiguration requests | 65535; 64 pending / 64 completed / 64 outstanding | `rtci-sctp/src/queue/payload_queue.rs:12`; `rtci-sctp/src/association/mod.rs:96,100,127` |
| SCTP out-of-the-blue responses queued | 16 | `rtci-sctp/src/endpoint/mod.rs:105` |
| ICE candidate pairs; pending binding requests; local peer-reflexive candidates | 100; 50; 16 | `rtci-ice/src/agent/agent_config.rs:37,100,40` |

Recent fixes in this area, with their tests, are the `### Security` entries of
CHANGELOG.md `[Unreleased]` (from line 10): DTLS 1.2 / 1.3 reassembly bounds, quadratic range
handling, first-fragment lock-out, replay-window pushing, SCTP every-stream reset cost.

### 4. Key handling

[docs/key-erasure.md](key-erasure.md) is the full account: the table of every secret and
where it lives (line 12), ring's key objects (line 45), SRTP and DTLS stack measurements (lines
90, 336), the providers' internals (line 577). Mechanisms: `SecretVec` and `Zeroizing`;
`ErasedOnDrop` around ring's key objects (`rtci-crypto/src/providers/ring.rs:280-335`, `unsafe`);
`AesCtr`'s drop (`rtci-crypto/src/common.rs:379-393`, `unsafe`); `scrub_stack`,
`on_erased_stack` (`rtci-crypto/src/erased_stack.rs:29`) and the per-record overwrite (`rtci-crypto/src/secret.rs:120-200`).

### 5. Randomness, constant time, nonces

- **Randomness.** [docs/randomness-audit.md](randomness-audit.md) lists each random value and
  its source. `RTCRandom::fill` of the built-in providers is `rand`'s thread-local generator
  (`rand` 0.10.1, `rtci-crypto/src/common.rs:123-141`); `fill_secret` draws from the operating
  system (`rtci-crypto/src/traits.rs:20-37`, used for cookie and ticket keys). ECDHE private keys and ECDSA
  nonces come from the provider's `SystemRandom`. DTLS randoms, CBC record IVs, connection ids
  and ICE credentials use `fill`.
- **Constant time.** `rtci_crypto::constant_time_eq` (`rtci-crypto/src/lib.rs:56-62`, `subtle`)
  is used for Finished, binders, cookies, SRTP and STUN tags, SFrame tags. The DTLS 1.2 CBC
  record check equalises MAC work across padding lengths (`rtci-dtls/src/crypto/crypto_cbc.rs:180-217`).
  `rtci-sctp` compares State Cookies and HEARTBEAT nonces with the same function
  (`rtci-sctp/src/util.rs:11`; it had its own comparison loop before this brief).
- **Nonces.** DTLS 1.2 AES-GCM explicit nonce is the record's epoch and sequence number
  (`rtci-dtls/src/crypto/crypto_gcm.rs:84-87`); sequence numbers stop at 2^48 - 1
  (`rtci-dtls/src/record_layer/record_layer_header.rs:95`, `rtci-dtls/src/dtls13/record.rs:289`). SRTP refuses packets past a
  master key's lifetime (2^48 SRTP, 2^31 SRTCP, `rtci-srtp/src/context/mod.rs:269-275`). SFrame
  derives each nonce from the key's own counter (`rtci-sframe/src/context.rs:233`); the
  application must persist it across restarts. DTLS 1.3 session tickets are sealed with
  AES-256-GCM under a random nonce (`rtci-dtls/src/dtls13/psk.rs:514`).

## TURN server (`rtci_turn::server` and `examples/turn-server`)

`rtci-turn` ships a sans-I/O TURN server (`rtci-turn/src/server/`, feature `server`, default on)
paired with a tokio socket driver (`examples/turn-server/turn-server.rs`). Both use
`#![forbid(unsafe_code)]`; `DONT-FRAGMENT` socket options go through
`rtci-stream-driver`'s `set_dont_fragment` helper.

### Attack surface

| Surface | Entry point | Exposure |
|---|---|---|
| UDP / TCP / TLS client listeners | `examples/turn-server/turn-server.rs` (`serve_udp`, `serve_tcp`, `serve_tls`), `Server::handle_client` (`rtci-turn/src/server/mod.rs`) | Any unauthenticated sender on the Internet |
| Stream framing (STUN + padded ChannelData) | `rtci-turn/src/server/framing.rs` (`stream_frame_len`, capped at `MAX_STREAM_FRAME`) | Unauthenticated TCP/TLS byte streams |
| TLS termination | `examples/turn-server/turn-server.rs` (`build_tls_server_config`, `serve_tls_connection`, `feed_tls_ciphertext`) | Unauthenticated TCP clients on `--tls-listening-port`; 10 s handshake deadline |
| Long-term credentials & stateless nonces | `rtci-turn/src/server/mod.rs` (`authenticate`, `verify_nonce`, `Credentials`) | Unauthenticated STUN requests (`MESSAGE-INTEGRITY`, `MESSAGE-INTEGRITY-SHA256`, `PASSWORD-ALGORITHMS`, `USERHASH`, REST HMAC-SHA1) |
| Peer address policy & loop prevention | `rtci-turn/src/server/policy.rs` (`PeerPolicy`, `embedded_ipv4`), `Server::check_peer` | Authenticated clients attempting SSRF into private/metadata networks or self-loops |
| UDP & RFC 6062 TCP relay sockets | `Server::handle_peer`, `peer_connected`, `connect`, `connection_bind`; `examples/turn-server/turn-server.rs` (`serve_relay`, `serve_tcp_relay`, `copy_bidirectional_limited`, `copy_tls_peer_limited`) | External peers sending to allocated relay ports and spliced client↔peer byte streams |

### Hardening invariants

- **SSRF & special-purpose peer denial by default:** `DEFAULT_DENIED_IPV4` and
  `DEFAULT_DENIED_IPV6` reject loopback, RFC 1918 private ranges, CGNAT (`100.64/10`),
  link-local / cloud metadata (`169.254/16`, `fe80::/10`), documentation/benchmarking,
  multicast, and broadcast across `CreatePermission`, `ChannelBind`, `Connect`, `Send`, and
  `Data`. IPv4-mapped (`::ffff:0:0/96`), NAT64 (`64:ff9b::/96`), and 6to4 (`2002::/16`)
  addresses are unwrapped and checked against the IPv4 policy (`embedded_ipv4`). An explicit
  `allowed-peer-ip` allow-list overrides denial only for ranges the operator names.
- **Loop prevention:** `ServerConfig::own_addresses` covers every listening, relay, and
  external IP on the listening and TLS ports; `ChannelBind` and `Connect` targeting them are
  refused with 403, and relayed payloads to them are dropped and counted (`loop_drops`).
- **Cryptographic and credential hygiene:** Passwords, derived MD5/SHA-256 long-term keys, the
  REST shared secret, and the 32-byte random `nonce_key` are held in `SecretVec` (erased on
  drop, redacted in `Debug`). Nonces are stateless (`expiry || HMAC-SHA256(nonce_key, expiry ||
  five_tuple)`) and compared with `constant_time_eq`, preventing both nonce-table memory
  exhaustion and cross-client nonce replay. Every request on an allocation must authenticate as
  the allocation's owner (441).
- **Resource & bandwidth bounds:**
  - `user-quota` (keyed by the REST user id after `rest-api-separator`, so timestamp rotation
    cannot bypass it) and `total-quota` (486 past either); pending allocations expire after 10 s
    and release their quota.
  - Per-allocation, per-direction token buckets (`max-bps`, 1 s burst) enforced on both UDP
    relaying (excess dropped) and RFC 6062 TCP/TLS spliced streams (excess paced independently
    per direction).
  - Caps on permissions per allocation (`max-permissions`, default 1024), RFC 6062 TCP peer
    connections (64 per allocation, 4096 total, 30 s `Connect`/`ConnectionBind` timeout), open
    client TCP/TLS connections (`max-connections`, default 4096), idle timeout (`idle-timeout`,
    default 600 s), and STUN Binding request rate (`PerSourceRateLimiter`: 20 burst, 10/s).
  - Randomized relay port selection (RFC 8656 §7.2) from `min-port..=max-port`.

### Phase 3 security review findings fixed

An internal security review of `examples/turn-server/turn-server.rs` (issue #117 Phase 3) found
and resolved six issues in the driver path:

1. **TLS ciphertext truncation (`serve_tls_connection`):** `rustls::ServerConnection::read_tls`
   was previously called once per TCP read; when multiple TLS records or large fragments arrived
   in one read, trailing ciphertext could be silently dropped. Fixed by looping `read_tls` +
   `process_new_packets` + plaintext drain until the input slice is empty (with a deframer-stall
   guard against infinite loops) in `feed_tls_ciphertext`, plus enforcing the 10 s handshake
   deadline strictly.
2. **RFC 6062 `ConnectionBind` over TLS:** `serve_tls_connection` previously dropped `bind_rx`,
   causing TLS clients attempting `ConnectionBind` to hang. Wired `bind_rx` symmetrically to
   plaintext TCP, flushing the encrypted `ConnectionBind` success response before transitioning
   to bidirectional TLS↔TCP stream relay (`copy_tls_peer_limited`).
3. **Unbounded RFC 6062 TCP data relay:** `Output::BindDataConnection` previously spliced TCP
   streams with `tokio::io::copy_bidirectional`, bypassing `max-bps`. Replaced with
   `copy_bidirectional_limited` (TCP) and `copy_tls_peer_limited` (TLS), enforcing `max-bps`
   independently in each direction without one direction stalling the other.
4. **Silent control-plane drops and map leak on TCP client backpressure:** `Output::ToClient`
   previously ignored `TrySendError::Full` on `entry.tx`, silently dropping framed STUN
   responses on slow/wedged TCP clients, and `Output::BindDataConnection` left bound data
   connections in `Core::connections`. Now `Full`/`Closed` logs, immediately aborts the slow
   connection via `Notify` (including across blocked writes), removes the entry, and calls
   `Server::client_closed`; `BindDataConnection` removes the data-connection entry once handed
   off.
5. **Multi-homed outbound RFC 6062 source IP (`Output::ConnectPeer`):** Outbound peer TCP
   connections previously used `TcpStream::connect(peer)` with the OS default source IP. Now
   bound explicitly to the allocation's configured `relay-ip` (`connect_tcp_from`).
6. **`DONT-FRAGMENT` ignored on relay sockets (`Output::ToPeerDontFragment`):** Previously
   merged with `Output::ToPeer`. Now wired via `stream_driver::runtime::set_dont_fragment`
   (`IP_MTU_DISCOVER` on Linux/Android, `IP_DONTFRAG`/`IPV6_DONTFRAG` on Apple/FreeBSD), lazily
   toggling per send and restoring DF=0 on subsequent normal datagrams.

## What has been done

| Check | Where | How it runs |
|---|---|---|
| Fuzzing: 167 cargo-fuzz targets in 16 fuzz crates (at this writing; `python3 scripts/check-fuzz-registry.py` prints the current count), stateful targets for DTLS, SCTP, ICE, TURN, mDNS, SRTP, SFrame, data channels and a whole peer connection | `fuzz/`, `rtci-*/fuzz/`; inputs table in [conformance/w7.md](conformance/w7.md); seeds and their licences in `fuzz/corpus/README.md` | `.github/workflows/fuzz.yml`: 60 s per target on pull requests that touch the code (`fuzz.yml:62-66`), longer by dispatch |
| Fuzz registry | `scripts/check-fuzz-registry.py` | every target built, run by CI, listed in `oss-fuzz/build.sh`; every crash input in `regressions/` replayed by `cargo test` (`<crate>/src/fuzz_regressions_test.rs`, in the six crates that have committed crash inputs) |
| Clause audit: 7955 rows over the specifications; every MUST and SHOULD that applies is tested, 40 MUST rows as a setting or a conflict | `docs/conformance/audit/` ([RULES.md](conformance/audit/RULES.md), [COUNTS.md](conformance/audit/COUNTS.md), [OPEN-MUST.md](conformance/audit/OPEN-MUST.md)) | `scripts/audit-count.py --check`, `scripts/open-must.py --check`, `scripts/check-test-inventory.py --check` in CI |
| Mutation proofs: a MUST newly marked `tested` records the mutation branch and run that made its test fail | RULES.md "Verdicts"; [mutation-testing.md](mutation-testing.md); `scripts/dev/run-at-commits.sh` | `mut/*` branches with `agent-test.yml` `expect: fail`; `mutants.yml` (cargo-mutants) |
| Published test vectors (RFC appendices, Wycheproof, NIST CAVP) | [conformance/vectors.tsv](conformance/vectors.tsv); `rtci-crypto/tests/wycheproof.rs`, `conformance.rs`, `cross_provider.rs` | `scripts/check-vector-registry.py --check` |
| Key erasure, heap | `tests/dtls_secret_erasure.rs`, `tests/dtls_srtp_keying_material_erasure.rs`, `rtci-srtp/tests/key_erasure.rs`, `key_schedule_erasure.rs`, `rtci-crypto/tests/ring_key_object_erasure.rs`, `aws_lc_heap_erasure.rs`, `rtci-sframe/tests/key_erasure.rs`, `rtci-ice/tests/credential_erasure.rs` | ordinary test jobs |
| Key residue, stack (dead frames on worker threads with test-owned stacks; whole process on Linux) | `rtci-srtp/tests/key_residue.rs`, `rtci-dtls/tests/key_residue.rs`, `scripts/key-residue-report.sh` | `cargo.yml` job `key_residue`, cargo-macos.yml's `key_residue_macos`: the release gate (a push, a dispatch, a `train/` / `rel/` / `release/` pull request) and every pull request that touches `rtci-crypto`, `rtci-dtls`, `rtci-srtp`, `rtci-sframe`, the manifests or the toolchain |
| Key residue on portable code paths (no AES-NI / CLMUL / SHA) | `rtci-crypto/tests/portable_paths.rs`; `docs/key-erasure.md:242-272` | `cargo.yml` job `key_residue_portable` (the release gate and crypto-touching pull requests, as `key_residue`) under qemu-user (`-cpu max` minus extensions, `Nehalem`, `qemu64`) |
| Security architecture rows (RFC 8826 / 8827) | `tests/security_architecture.rs` | ordinary test jobs |
| Dependency advisories, licences, sources | `deny.toml`, `.github/deny-library.toml` (no ignores for the published graph) | `.github/workflows/audit.yml` on every pull request |
| Provider matrix and crypto boundary | `cargo.yml` jobs `rtci_crypto_provider_matrix`, `workspace_provider_matrix` (`aws-lc-rs only`, `ring + aws-lc-rs`; the default graph's suite is `Test (default backend)`), `crypto_dependency_audit`; `scripts/check-provider-versions.py` | every push and pull request |
| API compatibility | [semver.md](semver.md) | `.github/workflows/semver.yml` (cargo-semver-checks against the last tag) |
| Interoperability | [interop.md](interop.md): Chromium, Firefox, WebKit, Pion, str0m, aiortc, webrtc-rs; DTLS 1.3 against OpenSSL (`rtci-dtls/src/dtls13/openssl_kat_test.rs`, `rtci-dtls/examples/dtls_interop.rs`) | `.github/workflows/test-env.yml` (`scripts/test-env/run.sh`) |
| Workflow supply chain | `scripts/check-workflow-pins.py` | actions pinned by SHA; no self-hosted runner for a fork's pull request |
| Every test runs | [test-exclusions.md](test-exclusions.md), `scripts/check-test-inventory.py` | `Test inventory` job |

## Known limitations and residual risks

**Process**

- Everything above is self-assessed. The clause audit, mutation proofs and erasure
  measurements were designed and judged by the project.
- Fuzzing is short: 60 s per stateful target per pull request, and 30 to 60 s for every target
  on the release gate; no continuous campaign. The project is not enrolled in OSS-Fuzz yet
  (`docs/oss-fuzz.md`).
- The stateful DTLS fuzz targets use a deterministic provider whose key exchange always
  derives the same secret and whose signatures are a hash of the message
  (`rtci-crypto/src/fuzzing.rs:1-9`): they reach deep handshake states, not the real
  providers' verification.

**Key erasure** (all from `docs/key-erasure.md`)

- CPU registers, and signal frames or lazily set-up thread-locals that store them, are not
  erased (lines 236-241).
- Stack overwrite depth is fixed (32 KiB optimised, 128 KiB unoptimised); a custom provider
  that uses more stack, or a build profile that turns off `debug_assertions` for `rtci-crypto`
  while `aes` stays unoptimised, leaves residue (lines 223-235, 274-278, 478-491).
- AArch64 without the crypto extensions is not measured (lines 269-272). On Windows the DTLS
  evidence is the heap side only, "a detector, not a proof" (lines 496-500).
- The per-record stack overwrite can be switched off for the whole process
  (`rtci_crypto::set_record_stack_erasure(false)`, `rtci-crypto/src/secret.rs:171-195`).
- ICE and TURN passwords: public `String` fields and every SDP string hold them unerased;
  internal `Url` lists and configuration clones are not yet erased (line 42).
- Outside RFC 7714 keys: rustls session keys of TURN-over-TLS and `stuns:` connections (ring's
  `LessSafeKey` inside rustls), and an application's `rcgen::KeyPair` PKCS#8, are freed
  unerased (lines 603-612). AWS-LC's own stack and the OpenSSL path are covered by reading their
  source, not by measurement, and a system OpenSSL is not claimed (lines 577-601).

**Protocol choices and opt-outs**

- The peer connection skips the DTLS cookie exchange, relying on ICE (CHANGELOG.md:253-267).
- The TURN client accepts unsigned 401 and 438 responses, as RFC 8489 requires: a sender
  passing the server-address filter can end a request, replace the nonce or realm, or make the
  user name go unhashed (FORK.md:372-398).
- Cryptex (RTP header extension encryption) is not required by default
  (`docs/conformance/audit/rfc7941.md`, row RFC7941-6-1); `use_srtp` is offered on every
  association by default (`rfc5764.md`, RFC5764-4.1-1).
- `rtci-dtls` on its own offers AES-256-CBC-SHA after the AEAD suites
  (`rtci-dtls/src/cipher_suite/mod.rs:446-454`); the peer connection offers AEAD suites only
  (`src/peer_connection/transport/dtls/mod.rs:84-99`).
- Opt-outs an application can turn on:
  `SettingEngineBuilder::with_disable_certificate_fingerprint_verification`,
  `with_allow_insecure_verification_algorithm`, `with_turn_unauthenticated_allocations`,
  `with_dtls_new_association_without_ice_restart`
  (`src/peer_connection/configuration/setting_engine.rs:1710,1725,1225,2542`); `rtci-dtls`
  `ConfigBuilder::with_insecure_skip_verify`, `with_insecure_hashes`, `with_insecure_verification`
  (`rtci-dtls/src/config.rs:693-710`; `docs/conformance.md:260-274`).
- Resource bounds are per association and per DTLS endpoint; nothing bounds the total across
  peer connections, which is the application's to limit.
- `unsafe` outside `rtci-video`: `rtci-crypto` (erasure and stack measurement), `rtci-media`
  (`rtci-media/src/audio/buffer.rs`), `rtci-shared` (interface enumeration FFI, `rtci-shared/src/ifaces/ffi/`).

### Documentation corrected for this brief

Found while writing it and corrected in the same branch, so that each document states what the
code does: `docs/crypto-provider-decisions.md` (the `X25519MLKEM768` key share is offered with
aws-lc-rs; the `openssl` features are kept), `docs/conformance.md` and `docs/conformance/w7.md`
(not enrolled in OSS-Fuzz; 35 `rtci-dtls` fuzz targets), FORK.md (the fourth ignored advisory,
RUSTSEC-2026-0620; the hardening list without the clauses a merge had repeated), SECURITY.md
(`rtci-stream-driver` in scope), and the comments on the DTLS 1.2 AES-GCM explicit nonce
(`rtci-crypto/src/common.rs`, `rtci-dtls/benches/README.md`: the epoch and sequence number, not
a random value).

## Questions for the reviewer, ranked

1. **DTLS authentication.** Can a handshake (1.2 or 1.3, either role) complete, or keys be
   exported, without the peer proving possession of the key behind the remote fingerprint? Can
   an attacker force DTLS 1.2 against two engines that both support 1.3? (`rtci-dtls/src/conn/mod.rs`
   `negotiate_version`, `rtci-dtls/src/dtls13/`, `src/peer_connection/transport/dtls/`.)
2. **Cookie skip over ICE.** Does the peer connection's DTLS server take datagrams only from
   the remote candidate of a valid pair on every path (relayed, ICE-TCP, peer-reflexive, data
   before nomination, ICE restart)? Is there an amplification or state-holding path from a
   spoofed address?
3. **Pre-authentication resource use.** Any memory or CPU an off-path sender can make grow
   without bound, or quadratically, in ICE, STUN, TURN, mDNS or DTLS admission and reassembly?
4. **SRTP / SRTCP.** Replay and ROC handling, key lifetime enforcement, Cryptex, and AES-GCM IV
   uniqueness when several streams (RTX, FEC, a changed SSRC) share one key direction.
5. **SCTP and data channels from an authenticated peer.** Memory and CPU bounds
   (reassembly, stream resets, reconfiguration), and the State Cookie.
6. **Erasure mechanisms.** Soundness of `ErasedOnDrop` and `AesCtr::drop` (`unsafe`), of
   `scrub_stack` against the optimiser, and of the measurement method itself
   (`rtci-srtp/tests/key_residue.rs`, `rtci-dtls/tests/key_residue.rs`).
7. **Randomness.** Is a thread-local userspace generator acceptable for DTLS randoms, CBC IVs,
   ICE credentials and SCTP tags, including after `fork()`? Is the `fill` / `fill_secret`
   split drawn in the right place?
8. **Constant time.** The CBC record check (`rtci-dtls/src/crypto/crypto_cbc.rs:180-217`),
   `rtci_crypto::constant_time_eq` and its callers, and the RSA PKCS#1 v1.5 verifier without
   digest parameters (`rtci-crypto/src/rsa_pkcs1.rs`, public values only).
9. **TURN client** handling of unsigned error responses (FORK.md:372-398): acceptable as
   written?
10. **Supply chain.** The `rtci-ring` fork (https://github.com/Brainwires/rtci-ring, tag
    `v0.17.14-rtci.1`) and the dependency policy in `deny.toml`.

## Practical setup

Rust 1.89 or newer (`rust-version`, `Cargo.toml`); nightly and `cargo-fuzz` for fuzzing; Linux
with Docker for the interop environment. Tests bind loopback sockets.

```bash
cargo build --workspace
cargo test --workspace --no-fail-fast                       # default provider (ring)
cargo test --workspace --no-default-features --features crypto-aws-lc-rs
cargo test -p rtci-crypto --no-default-features --features test-support --test custom_provider

# Key residue (Linux / macOS; prints the inventory per step)
scripts/key-residue-report.sh                               # SRTP
scripts/key-residue-report.sh dtls crypto-aws-lc-rs         # DTLS, AWS-LC
PROFILE=release scripts/key-residue-report.sh               # optimised build

# Fuzz one target (each crate's fuzz/ directory; ./fuzz for the root crate)
cd rtci-dtls/fuzz && cargo +nightly fuzz run conn_handle_records

# Repository gates (no build needed)
python3 scripts/check-fuzz-registry.py
python3 scripts/check-crypto-boundary.py
python3 scripts/audit-count.py --check
cargo deny --workspace --config .github/deny-library.toml check advisories

# Interop matrix and real-network tests (Linux, Docker)
scripts/test-env/run.sh                                     # stages: unit env interop
```

The portable-path residue runs need qemu-user: see the `key_residue_portable` job in
`.github/workflows/cargo.yml` and `scripts/dev/qemu-sigill-diagnose.sh`. Reports go to
[SECURITY.md](../SECURITY.md)'s private channel.
