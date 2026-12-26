# Migrating from `str0m` to `rtci` 1.4+

Both `str0m` and `rtci` are pure-Rust sans-I/O WebRTC engines where the caller owns all sockets,
threads, and clocks. Teams typically migrate from `str0m` to `rtci` when they need **DTLS 1.3 +
post-quantum hybrid key exchange**, **SCTP I-DATA message interleaving**, **L4S Prague ECN-CE**,
**FlexFEC/ULPFEC**, **W3C JSEP + `getStats()` conformance**, or an integrated **SFU / TURN / MoQ /
C11 ABI** ecosystem.

## Capability Comparison

| Capability | `str0m` | `rtci` 1.4+ |
|---|---|---|
| Architecture | Sans-I/O (`handle_input` / `poll_output`) | Sans-I/O (`handle_read` / `poll_write` / `poll_event` / `poll_read` / `poll_timeout`) |
| DTLS & Post-Quantum | DTLS 1.2 (OpenSSL / dimpl) | **DTLS 1.3 + 1.2**, pure-Rust `rtci-dtls`, **`X25519MLKEM768` & `SecP384r1MLKEM1024`** (RFC 10024), optional FIPS 140-3 (`crypto-aws-lc-fips`), `ML-DSA-87` |
| Secret Key Erasure | Relies on TLS backend | Explicit volatile heap + dead-stack erasure verified by CI tests ([key-erasure.md](../key-erasure.md)) |
| SCTP DataChannels | Basic SCTP | RFC 9260 + **RFC 8260 I-DATA** interleaving + RFC 3758 PR-SCTP (`4.78 Gbit/s` 64 KiB, `35 µs` p50 RTT) |
| Congestion Control | GCC (TWCC) | GCC Trendline + **L4S Prague ECN-CE** (RFC 9330/9331/9332) + RFC 8888 & TWCC + RTP Circuit Breaker (RFC 8083) |
| Forward Error Correction | RTX/NACK | RTX/NACK + **FlexFEC** (RFC 8627 / `flexfec-03`) + **ULPFEC** + Opus RED (RFC 2198) |
| E2EE & Header Encryption | — | RFC 9605 **SFrame** (`rtci-sframe`) + RFC 9335 **Cryptex** + RFC 9266 DTLS `channel_binding()` |
| SDP-less & JSEP Modes | Direct API + SDP API | Full W3C JSEP (`RTCPeerConnection`) **and** SDP-less `RTCPeerConnection::direct_api()` |
| Companion Ecosystem | Bring your own | Official `rtci-sfu`, `rtci-turn` (+ `rtci-turn-ebpf`), `rtci-whip`, `rtci-moq`, `rtci-record`, `rtci-ingest`, `rtci-video`, `rtci-audio`, `rtci-c` |
| Formal Verification | Unit/integration tests | 12 Lean 4 modules (141 theorems, 0 `sorry`) + 17 Kani harnesses + 170 fuzz targets |

## Event Loop Mapping

| `str0m` Call | `rtci` Equivalent (`rtci::sansio::Protocol`) |
|---|---|
| `Rtc::new(now)` / `Rtc::builder()` | `RTCPeerConnectionBuilder::new().with_media_engine(me).build(now)?` |
| `rtc.handle_input(Input::Receive(now, Receive { source, destination, contents }))` | `pc.handle_read(TaggedBytesMut { now, transport: TransportContext { local_addr, peer_addr, ecn, transport_protocol: TransportProtocol::UDP }, message })?` |
| `rtc.handle_input(Input::Timeout(now))` | `pc.handle_timeout(now)?` |
| `Output::Transmit(t)` from `rtc.poll_output()` | `while let Some(tx) = pc.poll_write() { ... }` |
| `Output::Timeout(instant)` from `rtc.poll_output()` | `pc.poll_timeout()` |
| `Output::Event(Event::ChannelData(d))` | `pc.poll_read()` -> `RTCMessage::DataChannelMessage(id, msg)` |
| `Output::Event(Event::MediaData(m))` | `pc.poll_read()` -> `RTCMessage::RtpPacket(track_id, pkt)` (or `rtci::frame::FrameReceiver`) |
| `rtc.direct_api().declare_media(...)` | `pc.direct_api()` (see [`examples/direct-cascade`](../../examples/direct-cascade/)) |
| `rtc.sdp_api().apply_offer(offer)` | `pc.set_remote_description(now, offer)?; let ans = pc.create_answer(None)?; pc.set_local_description(now, ans)?;` |

## Side-by-Side Loop Snippet

### `str0m`

```rust,ignore
loop {
    match rtc.poll_output()? {
        Output::Timeout(v) => { /* sleep until v */ break; }
        Output::Transmit(t) => { socket.send_to(&t.contents, t.destination)?; }
        Output::Event(ev) => handle_event(ev),
    }
}
```

### `rtci`

```rust,ignore
use rtci::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtci::sansio::Protocol;

// 1. Drain all outbound packets
while let Some(tx) = pc.poll_write() {
    socket.send_to(&tx.message, tx.transport.peer_addr)?;
}
// 2. Drain lifecycle / ICE / track / key-frame events
while let Some(ev) = pc.poll_event() {
    handle_event(ev);
}
// 3. Drain inbound RTP, RTCP, and DataChannel messages
while let Some(TaggedRTCMessage { message, .. }) = pc.poll_read() {
    match message {
        RTCMessage::DataChannelMessage(id, msg) => handle_dc(id, msg),
        RTCMessage::RtpPacket(track_id, pkt) => handle_rtp(track_id, pkt),
        _ => {}
    }
}
// 4. Next wakeup deadline
let next_deadline = pc.poll_timeout();
```

## Notes on `DirectApi` & SFU Migrations

If you used `str0m`'s `direct_api()` for SFU-to-SFU links or custom signaling, `rtci` exposes
`RTCPeerConnection::direct_api()` directly on the same engine — and `rtci-sfu::cascade` already
implements encrypted zero-SDP cross-node cascading with RTP/PLI forwarding and control DataChannels
on top of it ([sfu.md](../sfu.md)).
