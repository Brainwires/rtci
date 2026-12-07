# {{project-name}}

A WebRTC application on [rtci](https://github.com/Brainwires/rtci): a signaling server, a native
peer and a browser page that connect over a data channel.

```text
 browser (web/index.html) ──┐                    ┌── native peer (peer/, rtci)
                            │  WebSocket /ws     │
                            └──► signal/ ◄───────┘   offer / answer / candidates
                                    │
                          /ice-servers: STUN, TURN credentials
                                    │
         peer ◄═══════ DTLS / SCTP data channel, direct or through TURN ═══════► peer
```

| Part | What it is |
|------|------------|
| `signal/` | axum server: serves the page, rooms of two peers by id, relays offers, answers and trickled ICE candidates, hands out ICE servers (`/ice-servers`, and in its `welcome` message). The protocol is described at the top of `signal/src/main.rs`. |
| `peer/` | Native peer: rtci's `RTCPeerConnection` driven by rtci-stream-driver's `PeerDriver` on tokio. Joins a room, offers or answers as the server says, opens a data channel, echoes every message. Restarts ICE when the connection drops, joins again when that does not help or the signaling connection breaks, closes in order on Ctrl-C. |
| `web/index.html` | The browser side: plain HTML and JavaScript, no build step. Compiled into the server. |
| `docker-compose.yml` | The server and coturn (STUN + TURN) for a deployment. |
| `scripts/smoke.sh` | Two native peers through the server on loopback. |

## Run it locally

```sh
cargo run                      # the signaling server on http://localhost:8080
```

Open <http://localhost:8080> in a browser, then in a second terminal:

```sh
cargo run --bin peer           # joins room "demo", the page's default
```

The page logs the connection, and every message you send comes back as `echo: ...`. Peers on
one machine or one LAN need no STUN or TURN: their host candidates reach each other.

Options: `cargo run --bin peer -- --room NAME --server ws://HOST:8080 [--address IP]`
(`SIGNAL_URL` and `ROOM` in the environment work too); `RUST_LOG=debug` for more logging.

### Two native peers instead of the browser

Run `cargo run --bin peer` in two terminals with the same room. The second to join makes the
offer, creates the data channel and greets; the first echoes. That is what `scripts/smoke.sh`
does (after `cargo build --bins`), and the native peer's code is the place to start a native
application: replace the echo in `peer/src/session.rs` with your own messages.

## Deploy behind TLS (WSS)

Browsers allow WebRTC only on secure pages (HTTPS, or `localhost`), so a deployed page must be
served over HTTPS and the signaling over `wss://`. The server speaks plain HTTP on
`127.0.0.1:8080`; put a TLS reverse proxy in front of it. With
[Caddy](https://caddyserver.com) (certificates are automatic):

```text
app.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

The page picks `wss://` by itself when it is loaded over HTTPS, and the native peer takes
`--server wss://app.example.com`.

`docker compose up -d` (after `cp .env.example .env` and filling it in) runs the server and
coturn on one host; the compose file says which ports to open.

## Crossing NATs

Two peers behind different NATs need help to find a path:

* **STUN** lets each peer learn its public address (server-reflexive candidates). Enough for
  most home networks. Set `STUN_URIS=stun:turn.example.com:3478`.
* **TURN** relays the traffic when no direct path exists (symmetric NATs, strict firewalls,
  some mobile networks). Set `TURN_URIS` and `TURN_SECRET`; the server then hands each peer
  credentials valid for `TURN_TTL` seconds (default 3600), coturn's `use-auth-secret` scheme:
  username `<expiry>:<room>`, password `base64(HMAC-SHA1(secret, username))`.

Nothing is configured by default, which is right for localhost. coturn's STUN can be replaced
by rtci's own STUN server (`examples/stun-server` in the rtci repository) when TURN is not
needed.

The TURN host in `TURN_URIS` must be reachable directly: not a name behind an HTTP proxy or CDN,
which carry HTTPS only.

## Security notes

* **The data is end-to-end encrypted** (DTLS) between the two peers. The signaling server and a
  TURN relay see addresses and ciphertext, not the messages.
* **Keep `TURN_SECRET` secret.** Whoever has it can mint TURN credentials and relay traffic
  through your server. It lives in `.env` (ignored by git) and the server's environment, never in
  the page or the repository; generate it with `openssl rand -hex 32`. coturn takes it on its
  command line here; on a shared host use a coturn config file readable by coturn only.
* **Never let TURN relay to private ranges.** An open relay into your own network (loopback,
  RFC 1918, link-local, cloud metadata at 169.254.169.254) is the classic TURN
  misconfiguration. `docker-compose.yml` denies those ranges (`--denied-peer-ip`) and sets
  quotas; keep both when you change it.
* **Rooms are not access control.** Anyone who knows a room's name can join it (two at a time)
  and get TURN credentials. Before you open the server to the internet, add authentication to
  `/ws` and `/ice-servers` (a session cookie, a token), and an origin check on `/ws` if you use
  cookies.
* The server limits message size (64 KiB), message rate per socket and the number of rooms;
  tune the constants at the top of `signal/src/main.rs`.

## Where to go next

* rtci's [examples](https://github.com/Brainwires/rtci/tree/master/examples): media tracks,
  simulcast, ICE-TCP, perfect negotiation, statistics.
* The engine is sans-I/O: `PeerDriver` is one way to drive it; the rtci README shows how to drive
  it yourself on another runtime or in a simulator.
