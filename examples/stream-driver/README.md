# rtci-stream-driver

The socket driver for the [`rtci`](https://docs.rs/rtci) WebRTC engine. The engine does no I/O;
this crate does it for you on tokio, smol or a runtime of your own.

**Most applications want `peer::PeerDriver`:** give it an `RTCPeerConnection` and it binds the
UDP and TCP sockets, gathers the local candidates, carries STUN, TURN and mDNS, and steps the
connection, so the application only signals and reads events. The repository's
[quick start](https://github.com/Brainwires/rtci#quick-start-a-data-channel-with-a-browser)
(`examples/browser-data-channel.rs`) is a complete `PeerDriver` program that talks to a browser:

```text
let mut driver = PeerDriver::new(pc, PeerDriverConfig::on_interfaces(AddressSelection::new()));
// signal: set the remote description, create and set the answer, then
loop {
    driver.step(Duration::from_millis(20)).await?;
    while let Some(event) = driver.poll_event() { /* connection state, data channel open, ... */ }
    while let Some(read) = driver.pc_mut().poll_read() { /* data channel messages, media */ }
}
```

Below it is the stream driver (`StreamDriver`), the TCP half of the engine's interface, for an
application that runs its own UDP loop and only wants the engine's TCP (ICE-TCP, TURN over TCP
and TLS) carried; and `sockets`, what a server decides and the engine does not (port ranges,
which local addresses get candidates, one port shared by many peer connections), with an
opt-in PCP / NAT-PMP client for NAT-assisted candidates (`nat_mapping`, RFC 6887, RFC 6886).

## A whole peer connection

`peer::PeerDriver` (feature `peer`, on by default, which depends on `rtci`) drives an `rtci`
peer connection over sockets it owns, its UDP host sockets included: it gathers when a
transport begins gathering, and again by itself when the engine says a transport needs new
local candidates (`OnLocalCandidatesNeeded`: a new DTLS association runs on a new 3-tuple,
RFC 8842 section 5.1), binding new ports in its range and closing the previous sockets once a
pair on the new ones is selected. The application only signals.

Its addresses are the ones given (`PeerDriverConfig::on`), or chosen from the host's
interfaces at every gathering (`PeerDriverConfig::on_interfaces` with a
`sockets::AddressSelection`): by default the default route's interface only (RFC 8828 Mode 2;
Mode 1, every interface, for an application with the user's consent), RFC 8445 section
5.1.1.1's rules (no loopback, no deprecated
IPv6 forms, a temporary IPv6 address hides the trackable ones of its prefix and every
link-local one), one IPv6 address per interface and prefix, the default route's addresses
first, IPv6 before IPv4. An ICE restart then gathers on the addresses the host has at that
moment.

STUN and TURN over UDP are the engine's own (`ReflexiveGathering::Engine`,
`RelayGathering::Engine`, the defaults): it sends from the driver's host sockets and the
driver hands back the answers, so the application runs no STUN or TURN client.
`PeerDriver::shutdown` keeps the closed connection running, within its `linger`, until the
engine's TURN allocations are deleted (a Refresh of LIFETIME 0, RFC 8656 section 8.1), so a
server holds nothing for a process that has gone; call it from a SIGTERM / SIGINT handler.

With an address selection the driver also watches the interfaces (every 2 s by default): when
the host's addresses change it closes the sockets of those that went and restarts ICE, and on a
wake from sleep it tells the connection (mDNS starts over, asking QU first, RFC 6762 section
5.4). A lite connection gets one address per family; Mode 2 takes the route to the connection's
TURN server when it has one (RFC 8828 section 5.2).

`task::task` runs a `PeerDriver` as a task driven through channels (`PeerHandle::call` /
`call_blocking`, `PeerEvents::recv` / `recv_blocking`): from tokio, smol, or a plain OS thread.
`negotiation::PerfectNegotiation` is W3C perfect negotiation (polite / impolite, rollback on
glare) for applications that renegotiate in both directions.

A connection with mDNS on gets its mDNS carried too: at its first mDNS datagram the driver
binds the host's mDNS sockets (port 5353, the IPv4 and, where available, IPv6 groups), and
every driver of the process sends its mDNS within one message budget
(`peer::process_mdns_rate_limit`), the implementation-wide rate limit of
draft-ietf-mmusic-mdns-ice-candidates section 7.1.

## The stream half

The stream driver owns the TCP sockets and carries out what the engine asks (listen, connect,
close, reset, resolve a name or SRV / NAPTR records), and reports back what happened. The
engine decides everything else: which ICE-TCP candidates exist (RFC 6544), RFC 4571 framing,
TURN over TCP and TLS, the Happy Eyeballs race (RFC 8305).

```text
while let Some(command) = pc.poll_stream_command() { driver.execute(command) }
while let Some(transmit) = pc.poll_stream_transmit() { driver.write(transmit) }
match driver.next().await {
    DriverInput::Event(event) => pc.handle_stream_event(now, event)?,
    DriverInput::Read { id, data } => pc.handle_stream_read(now, id, &data)?,
    DriverInput::Accepted(accepted) => { /* pc.handle_stream_accepted, then driver.adopt */ }
}
```

The crate documentation has the command table and the complete loop; the root crate's
`stream-driver-loopback` example runs two peer connections over loopback TCP through it.
Feature `dns-records` adds SRV / NAPTR lookups and per-family answers to `TokioRuntime`
through hickory-resolver (0.26.2 or later, which has no open RustSec advisory; the lookups are
those of a stub resolver asking the system's name servers, without DNSSEC validation);
without it, records are answered as none and names through the system resolver.

## I/O, and bringing your own runtime

Unlike the other crates of the workspace this one does I/O. The engine itself still never
touches a socket or a clock; the driver does, through the async runtime it is given.

Everything that touches a reactor or a clock goes through one object-safe trait,
`runtime::Runtime`, given to each driver as an `Arc<dyn Runtime>`:

| Injected (`Runtime`) | Not injected |
| --- | --- |
| `spawn` (a `JoinHandle` trait object; dropping it detaches) | channels and wake-ups between the driver's tasks (`async-channel`, executor-agnostic) |
| `now`, `sleep_until`: the clock every time given to the engine comes from | `runtime::sleep`, `timeout`, `timeout_at`, `yield_now`: free functions on top |
| `bind_udp`, `bind_udp_multicast` (`AsyncUdpSocket`: poll form, batched receive, per-datagram traffic class) | |
| `listen_tcp`, `connect_tcp` (`AsyncTcpListener`, `AsyncTcpStream`) | |
| `resolve_host`, and the optional `resolve_family` / `resolve_records` | |
| `block_on` (a future that need not be `Send`) | |

There is no global or default runtime, and none can be set: `StreamDriver::with_runtime` and
`PeerDriver::with_runtime` take one. With the default feature `runtime-tokio`,
`StreamDriver::new`, `StreamDriver::default` and `PeerDriver::new` use `TokioRuntime::new()`
(the tokio runtime of the calling code, as `tokio::spawn` does). The one process-wide state
the crate keeps is the mDNS budget above: the mDNS draft requires an implementation-wide rate
limit, and it is a budget, not a runtime.

| Feature | Gives |
| --- | --- |
| `runtime-tokio` (default) | `TokioRuntime`, and `StreamDriver::new` / `default`, `PeerDriver::new` |
| `runtime-smol` | `SmolRuntime` |
| `runtime-mock` | `MockRuntime`: virtual time and an in-memory network |
| `peer` (default) | `peer::PeerDriver` (depends on `rtci`) |
| `dns-records` | hickory lookups in `TokioRuntime` (turns `runtime-tokio` on) |

Features only decide which runtime types exist; several can be on at once, and with
`default-features = false` and none of them the crate builds without any async runtime in its
dependency tree (CI checks it). Your own runtime implements `Runtime`; the workspace's
`examples/custom-runtime` does it over `async-executor` and `async-io` in about 300 lines, with
the helpers `runtime::{std_udp, std_multicast, std_tcp_listener, std_tcp_connect_start,
TrafficClassMarker, ...}` for runtimes whose sockets are real ones.

`MockRuntime` runs drivers on virtual time: its clock moves when told (`MockClock::advance`)
or, inside `MockRuntime::run`, to the next timer whenever nothing can run; its network
(`MockNet`) carries UDP, multicast and TCP between mock sockets with per-link delay, seeded
loss, jitter (with or without reordering), a rate cap with a drop-tail queue and blocking, a
datagram filter and a log, and gives the mock host interfaces for address selection
(`MockNet::set_interfaces`, changed mid-run for a host that moves). Two `PeerDriver`s connect on it with no
socket, and a 30-second ICE consent expiry takes no wall time (`tests/virtual_time.rs`).

The design follows the upstream project's "Bring Your Own Async Runtime" (webrtc.rs,
2026-07-30, <https://webrtc.rs/blog/2026/07/30/pluggable-async-runtime.html>); where it
differs (the clock is injected, sockets are bound by address, the socket types are the
crate's own), the crate documentation of `runtime` says why.

## Licence

Licensed under either of the [MIT licence](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.

This crate is part of the [`rtci`](../../README.md) workspace, which descends from
[webrtc-rs/rtc](https://github.com/webrtc-rs/rtc) and is developed independently;
[FORK.md](../../FORK.md) lists what it carries over upstream. Upstream's licence and copyright
notices are retained.
