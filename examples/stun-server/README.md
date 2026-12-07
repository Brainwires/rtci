# stun-server

A STUN Binding server (RFC 8489) on UDP and TCP, built on `rtci_stun::server::BindingServer`.
It answers a Binding request with the address it came from, which is what a WebRTC client
needs from a `stun:` URL to learn its server-reflexive (public) address. It does not relay
media: that is TURN, which rtci does not ship yet
([#117](https://github.com/Brainwires/rtci/issues/117)).

## Run it

```sh
cargo run --release --example stun-server
```

listens on UDP and TCP `0.0.0.0:3478` (STUN's port) and logs:

```text
[INFO  stun_server] STUN over UDP on 0.0.0.0:3478
[INFO  stun_server] STUN over TCP on 0.0.0.0:3478
```

For IPv6 as well, name every listener (IPv6 listeners are IPv6-only, so both families share
the port):

```sh
cargo run --release --example stun-server -- \
    --udp 0.0.0.0:3478 --udp [::]:3478 --tcp 0.0.0.0:3478 --tcp [::]:3478
```

Then give clients `stun:<your host>:3478`. A `stun:` URL names no transport (RFC 7064):
browsers and rtci's engine use it over UDP; the TCP listener is for STUN clients that speak
RFC 8489 over TCP. In a browser:

```js
new RTCPeerConnection({ iceServers: [{ urls: "stun:stun.example.org:3478" }] });
```

and in rtci, `RTCIceServer { urls: vec!["stun:stun.example.org:3478".to_owned()], ..Default::default() }`
in the configuration's ICE servers. The host needs UDP and TCP 3478 open inbound.

## Options

| Option | Default | Meaning |
|---|---|---|
| `--udp ADDR` | `0.0.0.0:3478` | a UDP listener; repeat for more |
| `--tcp ADDR` | `0.0.0.0:3478` | a TCP listener; repeat for more |
| `--udp-only` | | no TCP listener unless `--tcp` is given |
| `--software TEXT` / `--no-software` | `rtci` | the SOFTWARE attribute of the responses, or none |
| `--burst N`, `--rate N` | 20, 10 | each source (an IPv4 address, an IPv6 /64) is answered N times at once, then `--rate` a second |
| `--max-sources N` | 65536 | sources the rate limiter tracks; past it new sources wait until quiet ones are forgotten |
| `--max-connections N` | 1024 | open TCP connections |
| `--idle-timeout S` | 60 | seconds a TCP connection may stay idle |

`RUST_LOG=debug` logs every request (answered or dropped).

## What it answers

Binding requests only: a success response with SOFTWARE, XOR-MAPPED-ADDRESS and FINGERPRINT;
420 (Unknown Attribute) for a request with a comprehension-required attribute it does not know
(RFC 5780's CHANGE-REQUEST among them: no NAT behaviour discovery). Anything else is dropped
without an answer: input that is not STUN, indications, responses, other methods (TURN's
Allocate), RFC 3489 requests without the magic cookie. Over TCP the connection is closed on
input that is not STUN. Short-term credentials are supported by the library
(`BindingServer::with_short_term_credentials`) but not exposed here: public STUN servers use
none.

A STUN server answers addresses it cannot verify, so a spoofed request can aim its answer at
someone else. The answer copies nothing from the request and is at most 60 bytes, and the
per-source rate limit bounds how much one address can be sent.
