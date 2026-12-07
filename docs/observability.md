# Observability

What an operator has to see a call with (issue #111): structured `tracing` spans and events, an
event log for offline analysis, and capture of the call's plaintext for Wireshark. All three keep
the sans-I/O rules ([sans-io-deterministic-time.md](sans-io-deterministic-time.md)): the engine
reads no clock and writes nothing anywhere. Every time in them is an instant the application
passed in, and what they produce waits in the connection until the application takes it.

| | Turned on by | Costs when off | What the application does |
|---|---|---|---|
| `tracing` spans and events | Cargo feature `tracing` of `rtci` | nothing: no code compiled in | installs a `tracing` subscriber |
| Event log | `RTCPeerConnection::enable_event_log(start, capacity)` | a branch per event handed out | drains `poll_event_log`, writes the records |
| Plaintext capture | `RTCPeerConnection::enable_plaintext_capture(capacity)` | a branch per batch of packets at four points of the pipeline | drains `poll_plaintext_capture`, writes pcapng with `rtci_stream_driver::pcapng` |

The engine's other diagnostics stay on the `log` crate (`warn!`, `debug!`); a `tracing`
application bridges them with `tracing-log`.

## `tracing` (feature `tracing`)

```toml
rtci = { version = "0.6", features = ["tracing"] }
```

- A span `rtci.peer_connection` (level `INFO`, target `rtci`, field `id`: the connection's default
  ICE transport id in hex) per connection, created when the connection is built and entered by
  every `sansio::Protocol` call (`handle_read`, `poll_read`, `handle_write`, `poll_write`,
  `poll_event`, `handle_timeout`, `poll_timeout`, `close`) and by `set_local_description` /
  `set_remote_description`. Whatever the engine logs inside those calls through a `tracing`
  subscriber that bridges `log` lands in it.
- A span `rtci.transport` (level `DEBUG`, field `transport`) inside it, entered while the engine
  works on one transport of the connection (with BUNDLE there is one; unbundled sections have one
  each).
- An event (level `DEBUG`, target `rtci::event`, parent the connection's span) for every record
  the event log would hold, whether or not the log is on: fields `kind` (the record's name, below),
  `transport` (hex, for per-transport records) and `state` (for state changes), and the record as
  the message.

The events are built only when a subscriber wants `rtci::event` at `DEBUG`
(`tracing::enabled!`); without the feature nothing of this is compiled.

## Event log

In the spirit of libwebrtc's `RtcEventLog`: a typed, versioned record stream of what happened to
one connection, for offline analysis.

```rust,ignore
use rtci::observability::encode_event_log_header;

let start = Instant::now();
pc.enable_event_log(start, 10_000);           // at most 10 000 records waiting
file.write_all(&encode_event_log_header(Some(unix_micros_of(start))))?;
// After each round of the poll loop (poll_write / poll_event / poll_read):
while let Some(record) = pc.poll_event_log() {
    let mut bytes = Vec::new();
    record.encode(&mut bytes);
    file.write_all(&bytes)?;
}
```

`cargo run --example event-log-dump -- call.rtcievlog` prints a log, one record per line:

```text
# rtci event log, format 1, started 1765100000000000 us after the Unix epoch (...)
     0.000000 description remote offer applied
     0.000000 signaling-state have-remote-offer
     0.000000 description local answer applied
     0.012000 candidate-pair transport=5f0c9e2a417b3c40 selected local=host/udp/ipv4 remote=host/udp/ipv4
     0.012000 ice-transport-state transport=5f0c9e2a417b3c40 connected
     0.031000 dtls-transport-state transport=5f0c9e2a417b3c40 connected
     0.031000 connection-state connected
     0.044000 sctp-transport-state connected
```

**Times.** A record's `at` is measured from the `start` given to `enable_event_log`; it is the
instant the application last passed the connection (the `now` of `handle_read`, `handle_write`,
`handle_timeout`, or of the description call), which is when the engine learnt of what the record
says. Records come in the order the application is told of them.

**Capacity.** Past `capacity` waiting records the log drops what comes and counts it; the next
record that fits is preceded by a `records-dropped` record with the count. `disable_event_log`
discards what is waiting.

**Privacy.** The log holds no address, port, ICE credential, fingerprint, key or payload: a
candidate is its type, protocol and address family. It does hold error texts the peer may have
influenced (a DTLS alert, a TURN or STUN error reason, why a description was refused).

### Records

| Kind | Name | Fields | From |
|---|---|---|---|
| 1 | `signaling-state` | state (string) | `OnSignalingStateChangeEvent` |
| 2 | `ice-gathering-state` | state | `OnIceGatheringStateChangeEvent` |
| 3 | `ice-connection-state` | state | `OnIceConnectionStateChangeEvent` (the aggregate) |
| 4 | `connection-state` | state | `OnConnectionStateChangeEvent` |
| 5 | `ice-transport-state` | transport u64, state | `OnTransportEvent` `IceStateChange` |
| 6 | `ice-gatherer-state` | transport u64, state | `OnTransportEvent` `GatheringStateChange` |
| 7 | `dtls-transport-state` | transport u64, state | `OnTransportEvent` `DtlsStateChange` |
| 8 | `dtls-transport-error` | transport u64, message (string) | `OnTransportEvent` `DtlsError` |
| 9 | `sctp-transport-state` | state | `OnSctpTransportStateChange` |
| 10 | `candidate-pair` | transport u64, change u8 (0 selected, 1 added, 2 nominated, 3 removed), local candidate, remote candidate; a candidate is type (string), protocol (string), family u8 (4, 6, or 0 for a hostname) | `OnTransportEvent` `SelectedCandidatePairChange`, `CandidatePairAdd`, `CandidatePairNominate`, `CandidatePairRemove` |
| 11 | `negotiation-needed` | | `OnNegotiationNeededEvent` as handed out (renegotiation) |
| 12 | `description` | local u8 (1 local, 0 remote), type (string, as given: `unspecified` for an implicit `setLocalDescription`), error (option string) | `set_local_description`, `set_remote_description` |
| 13 | `key-frame-request` | sender varint, rid (option string), origin u8 (0 remote PLI, 1 remote FIR, 2 the engine's own) | `OnKeyFrameRequestOrigin` (RTCP feedback) |
| 14 | `circuit-breaker` | ssrc u32, ceased (option string: the breaker; none for a restart) | `OnCircuitBreaker` (RFC 8083) |
| 15 | `pacer-discard` | frames varint, packets varint, octets varint, target bit rate f64 (IEEE 754 bits, u64) | `OnPacerDiscard` (the congestion controller's target) |
| 16 | `ice-candidate-error` | error code u16, text (string) | `OnIceCandidateErrorEvent` |
| 17 | `records-dropped` | count varint | the log was full |

States are the W3C names (`have-local-offer`, `checking`, `connected`, ...), as the state types'
`Display` prints them. `transport` is the transport's ICE transport id (`RTCTransportId`):
opaque, good for telling a log's transports apart. Per-transport records come from
`OnTransportEvent`, which the engine fires for every transport, the default one included; the
single-transport events that repeat them for the default transport are not recorded twice.

### Format, version 1

All integers are big-endian unless they are a *varint* (unsigned LEB128, at most ten bytes).

```text
log     = header record*
header  = "RTCIELOG" (8 bytes) | version u16 (1) | start u64 (Unix time of the start
          instant in microseconds, from the application; 0 = unknown)
record  = kind u8 | length varint | body (length bytes)
body    = at varint (microseconds since the start instant) | the kind's fields
string  = length varint | UTF-8
option  = 0u8 | 1u8 value
```

For example `connection-state connected` at 300 µs is `04 0c ac 02 09 63 6f 6e 6e 65 63 74 65 64`.

**Compatibility.** A reader skips a record of a kind it does not know (its length says how far)
and ignores the bytes of a body after the fields it knows. A later version adds kinds and appends
fields; it never changes what a field of an existing kind means. A change that has to is a new
version number, which this version's reader refuses (`UnsupportedVersion`).

`rtci::observability::RTCEventLogReader` decodes a log; `RTCEventLogRecord::decode` one record.
The unit tests in `src/observability/event_log.rs` hold the encoding byte for byte.

### Not in version 1

- The congestion controller's estimate and probe results (libwebrtc's `BweUpdate*`,
  `ProbeResult*`): the engine raises no event for them today; they would be new kinds.
- RTCP feedback other than key frame requests (NACK, TWCC, RFC 8888 reports), and RTP / RTCP
  packet headers (libwebrtc's `RtpPacketIncoming` and friends): plaintext capture has the packets.
- A converter to libwebrtc's protobuf format for its `event_log_visualizer`.

## Plaintext capture

> **This exposes the call's plaintext.** With capture on the connection hands the application
> every RTP and RTCP packet in the clear and every SCTP packet (data channel messages, DCEP) as
> DTLS carries it. Whatever it is written to is as sensitive as the call. It is off by default,
> `enable_plaintext_capture` is the only way to turn it on, and no behaviour profile, setting or
> Cargo feature does (a unit test, `no_profile_turns_capture_or_the_log_on`, builds a connection
> with each profile and checks).

| Point | Inbound | Outbound | Kind |
|---|---|---|---|
| SRTP | after SRTP / SRTCP decrypted it | before SRTP / SRTCP encrypts it (after the interceptors: pacing, RTX, FEC, RTCP reports) | `Rtp`, `Rtcp` |
| DTLS | after DTLS decrypted the record | before DTLS encrypts it | `Sctp` |

```rust,ignore
use rtci_stream_driver::pcapng::PcapngWriter;

pc.enable_plaintext_capture(10_000);
let file = BufWriter::new(File::create("call.pcapng")?);
let mut pcap = PcapngWriter::new(file, Instant::now(), SystemTime::now())?;
// After each round of the poll loop:
while let Some(packet) = pc.poll_plaintext_capture() {
    pcap.write_captured(&packet)?;
}
```

A `PeerDriver` application reaches the connection with `driver.pc_mut()`.

- **The packets.** Inbound RTP and RTCP are serialized again from what the engine parsed: the
  same bytes but for header extension padding. Not captured: DTLS handshakes and alerts, STUN,
  TURN framing (none of it is encrypted media or data), and packets SRTP refuses.
- **The 5-tuple.** Inbound: the datagram's own (`local_addr` the local candidate's), also for a
  packet of the DTLS association a new one replaced; unspecified addresses for one the engine
  held and released outside a datagram's read (on a timer or an event). Outbound: the
  transport's selected candidate pair, or unspecified addresses before one is selected.
- **Capacity.** Past `capacity` waiting packets the newest are dropped and counted
  (`plaintext_capture_dropped`). `disable_plaintext_capture` discards what is waiting.

### pcapng and Wireshark

`rtci_stream_driver::pcapng::PcapngWriter` writes a section header, one interface of link type
`RAW` (101: bare IPv4 or IPv6) with microsecond times, and an Enhanced Packet Block per packet: a
synthetic IP header between the 5-tuple's addresses (IPv6, with IPv4 addresses mapped, when the
families differ); RTP and RTCP in UDP with a valid checksum, SCTP directly in IP (protocol 132,
its own ports). `epb_flags` says inbound or outbound, and a comment says what the packet is.
Times are the capture instants placed on the wall clock by the anchor the application gives
(`Instant` and `SystemTime` of one moment); the writer reads no clock.

Wireshark decodes SCTP and the data channel protocol as it is. RTP and RTCP over UDP on
arbitrary ports need its heuristics:

```console
$ wireshark --enable-heuristic rtp_udp --enable-heuristic rtcp_udp call.pcapng
```

(*Analyze > Enabled Protocols*, `rtp_udp` and `rtcp_udp`; or *Decode As... RTP* on the port.)
*Telephony > RTP > RTP Streams* then analyses the streams, and *Statistics > Conversations* shows
the 5-tuples.

## Overhead

- **Off** (the default): the event log costs one `Option` check per event the connection hands
  out and per description call; capture one per batch of packets at each of its four points;
  the `tracing` feature off compiles nothing in. No allocation, no copy.
- **On**: the event log allocates a record per event (a few dozen per connection setup, then one
  per state change or key frame request); capture copies every packet, and serializes inbound RTP
  and RTCP again; `tracing` enters a span per `Protocol` call and builds an event per record when a
  subscriber listens. Not measured yet: a bench row (event log and capture on, against off) is
  still to come (#111).

## Tests

- `src/observability/event_log.rs`: every kind through the encoding and back, the documented
  bytes, unknown kinds and appended fields skipped, damaged logs refused, a full log's count.
- `src/observability/capture.rs`, `src/peer_connection/observability.rs`: the capture queue, the
  capture points' selection, descriptions logged (applied and refused) at the given instants, no
  profile turning anything on.
- `src/observability/mod.rs` (feature `tracing`, CI job *Feature chrome-defaults*): a subscriber
  sees the connection's span and an event per record.
- `tests/observability_rtc2rtc.rs`: a whole call in virtual time; the receiver's capture holds the
  RTP the sender wrote and the data channel message, the wire never does; the event log holds the
  lifecycle in time order and survives its encoding.
- `examples/stream-driver/src/pcapng.rs`: the blocks, the IPv4 and IPv6 headers and checksums,
  the times, the direction flags.
