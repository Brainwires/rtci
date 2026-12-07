# Test environment

One command runs every test this workspace has, including the ones that need a real network,
real media or a real browser:

```sh
scripts/test-env/run.sh                 # all stages: unit env interop
scripts/test-env/run.sh env             # only the real-network tests
scripts/test-env/run.sh interop         # only the browser matrix
```

It needs Linux with Docker (no `--privileged`: the container gets `NET_ADMIN` and `SYS_ADMIN`
for its own network namespaces; the host's network is never changed and nothing is published
on it). Results go to `target/test-env/`: `report.md` (the summary, also the CI job summary),
one log per stage, the NAT matrix, the interop matrix and Playwright's JSON report.

| Variable | Meaning |
|---|---|
| `RTC_TESTENV_CPUS` | CPUs for the container (default 4) |
| `RTC_TESTENV_LOCK` | a lock file to hold while running (on a shared build host, e.g. `~/.fork-cargo.lock`) |
| `RTC_TESTENV_IMAGE` | an already-built image instead of building `Dockerfile` |
| `RTC_TESTENV_COPY` | `1` copies the checkout into an image instead of bind-mounting it (automatic when `DOCKER_HOST` is `tcp://`, such as CI's docker pool) |
| `RTC_TESTENV_UNIT_SHARD` | `k/n` (n at least 2): the unit stage runs only its k-th of n parts (see [CI](#ci)); unset, the whole stage |
| `RTC_INTEROP_SHARD` | comma-separated parts of the interop matrix to run: `chromium`, `firefox`, `webkit` (each with its `-mdns` project), `peers` (every non-browser peer); default all four |

## What is inside

`Dockerfile`: Playwright's image (Node, Chromium, Firefox, WebKit), Rust, iproute2 / iptables /
ipset / tc, coturn and GStreamer. coturn is built from its release tag 4.6.3
(`https://github.com/coturn/coturn/archive/refs/tags/4.6.3.tar.gz`, SHA-256
`dc3a529fd9956dc8771752a7169c5ad4c18b9deef3ec96049de30fabf1637704`, BSD-3-Clause), not the base's
package: Ubuntu 24.04's coturn is 4.6.1, whose TLS listener refuses a ClientHello offering TLS
1.3 alone and settles on 1.2 when both are offered (it picks its SSL context by the ClientHello's
`legacy_version`, 0x0303 for TLS 1.3 too), fixed in 4.6.2
(https://github.com/coturn/coturn/pull/989). Later lines (4.18 on) drop the `no-cli` and
`no-dtls` options the configurations use and move the session id in the log lines the tests
read.

`topology.sh` builds, inside the container:

- **a WAN** (`br-wan`, 203.0.113.0/24): `turn` (.10, coturn), `open-a` (.50) and `open-b` (.51),
  public hosts for the impairment tests and the browser matrix;
- **eight NAT routers**, two of each RFC 4787 type, each with one host behind it
  (`h-<type>-a`, `h-<type>-b`): `fullcone` (endpoint-independent mapping and filtering),
  `restricted` (address-dependent filtering, an ipset of the addresses the host sent to),
  `portrestricted` (address-and-port-dependent filtering) and `symmetric` (a new external port
  per destination, `MASQUERADE --random-fully`);
- **an mDNS LAN** (`br-mdns`, 10.99.0.0/24) with `m-a` and `m-b` (.2, .3; the Rust mDNS tests)
  and `lan-a` and `lan-b` (.50, .51; the browser and Rust peer of the `-mdns` interop projects),
  where multicast works. mDNS resolves names on a link, and an mDNS answer is believed only from
  an on-link sender (private, link-local or loopback, naming its own address), so the hosts that
  resolve each other's names sit on this private LAN, as on a real one.

`coturn/` runs STUN and TURN on 203.0.113.10: UDP and TCP on 3478, TLS on 5349 with a CA made
for the run (user `test`, password `test`, realm `rtc.test`). Two more servers run beside it: one on
3479 whose nonces go stale after 10 s (`turnserver-stale.conf`), and one on 3480 for the TURN
client's own tests (`turnserver-client.conf`), which relays on an IPv6 address as well
(`fd00:203:113::10`, on the namespace's loopback) and knows a second user (`other`). A fourth,
on 3481 with TLS on 5350 (`turnserver-tls12.conf`), stops at TLS 1.2: coturn has no option for a
highest version, so `start.sh` runs it with `OPENSSL_CONF=openssl-tls12.cnf` (`MaxProtocol =
TLSv1.2`). The main server speaks TLS 1.3 and 1.2.

`entry.sh` also makes the media fixtures with GStreamer (`videotestsrc` / `audiotestsrc`
encoded to VP8 and VP9 IVF, H.264 Annex B and Opus Ogg) and exports the `RTC_TESTENV_*`
variables the tests read.

## The stages

- **unit**: `cargo test --workspace`, everything that needs no environment, and the layer
  crate `peers/layers` (rtci-dtls against dimpl, rtci-ice against rice-proto).
- **env**: the tests in `tests/testenv_*.rs`, which are `#[ignore]`d with their reason outside
  the environment and run here with `--ignored`. `tests/testenv/mod.rs` drives sans-I/O peers
  over sockets created inside the namespaces (`setns(2)`), gathering host, server-reflexive (STUN)
  and relayed (TURN over UDP, TCP or TLS) candidates the way an application does.
  - `testenv_ice`: relay-only connections over each TURN transport, server-reflexive-only,
    host-only, and every pairing of NAT types with and without TURN (a pair without a direct
    path must fail without TURN and connect through the relay with it; a pair with one must not
    use the relay).
  - `testenv_mdns`: mDNS host candidates resolved over real multicast (both sides hiding their
    addresses; one hiding, one only querying).
  - `testenv_impairment`: netem loss, delay, jitter, reordering and a rate limit: reliable and
    unreliable data channels (the unreliable one must deliver 800 to 960 of 1000 messages over
    10% loss and drain its queue in under 90 s, paced by T3-rtx at RTO.Min 1 s), NACK
    recovering every packet, the GStreamer VP8 stream through NACK and the jitter buffer into an IVF file that GStreamer then decodes, and
    GCC settling between 300 and 660 kbit/s on a 600 kbit/s link.
  - `testenv_turn`: a relayed call that must keep carrying messages for 50 s through a second
    coturn (port 3479, `coturn/turnserver-stale.conf`) whose nonces go stale after 10 s and whose
    allocations last 30 s, so the allocation survives only if a 438 Stale Nonce is retried.
  - `testenv_turn_client`: the TURN client alone against coturn (port 3480): Allocate with
    LIFETIME, DONT-FRAGMENT and EVEN-PORT, the reserved port taken with its RESERVATION-TOKEN, a
    Send indication with DONT-FRAGMENT relayed to a peer, an IPv6 and a dual (IPv4 + IPv6)
    allocation request (coturn 4.6 ignores ADDITIONAL-ADDRESS-FAMILY, 4.6.1 and 4.6.3 alike, and gives the IPv4
    address alone), 440 from the IPv4-only server and an IPv4 address from it afterwards, a
    Refresh under another username that is not accepted, a 401 for a wrong password that is not answered again, and the
    500 ms initial RTO kept after the server's round-trip time was measured; and a TCP allocation (RFC 6062) over a TCP control connection: a
    Connect to a listener in `open-b`, a connection from `open-b` to the relayed address
    accepted from its ConnectionAttempt, bytes both ways over each data connection.
  - `testenv_dtls`: a wrong `a=fingerprint` in the offer or the answer must end the checking
    side's connection as `failed`.
  - `testenv_ice_tcp`: ICE over TCP from an active candidate behind a symmetric NAT to a passive
    listener on the WAN, both agents TCP-only, each as the offerer.
  - `testenv_turn_streams`: the engine's own TURN client, both peers behind symmetric NATs with
    the relay policy, a data channel through coturn: over TCP and TLS (`examples/stream-driver`
    serving the stream interface) and over DTLS (`turns:...?transport=udp`, RFC 7350: coturn's
    DTLS listener on 5349/udp, the engine's DTLS association on each application's UDP socket;
    DTLS 1.2, the highest coturn's OpenSSL DTLS speaks). TLS 1.3 and 1.2 each on purpose: the
    engine offering TLS 1.3 alone to the main server, and its default offer (1.3 and 1.2) to the
    TLS 1.2-only server, each server checked first for the version it settles on.
    And the engine's relayed TCP candidates (RFC 6062): an offerer behind a symmetric NAT with
    only relayed TCP candidates and an answerer in `open-b` with only its ICE-TCP candidates,
    connected through coturn's TCP allocation.
  - `examples/stream-driver-loopback`: two peer connections over loopback TCP through the
    reference driver, a data channel, 50 messages in order (the env stage runs the example).
  - `testenv_media_fixtures`: a multi-packet-per-page Ogg file and a four-slices-per-picture
    H.264 file sent over a real connection, checked byte for byte and for the RTP marker, and
    decoded by GStreamer after the trip.
- **interop**: `examples/interop-peer` (the Rust side; WebSocket signalling) in `open-b`, and
  Playwright with headless Chromium, Firefox and WebKit in `open-a`: data channels (ordered,
  unordered, unreliable, negotiated, 64 KiB and 256 KiB messages, both sides' max-message-size),
  a gap filled through a closed SCTP receive window (both forms of RFC 9260 6.2: taken with
  nothing dropped, the default, and with the largest TSN held reneged on,
  `with_sctp_zero_window_renege(true)`, n/a by observation on every browser here, all of them
  dcSCTP), renegotiation from
  either side, ICE restart, DTLS / SRTP state, media reflected per codec (VP8,
  VP9, H.264, H.265, AV1, Opus), the GStreamer fixtures sent from Rust and decoded by the browser
  (multi-slice H.264 and multi-packet Ogg included), three-layer simulcast (RIDs) with and
  without loss repaired by RTX, an encoded transform, Cryptex, NACK + RTX under netem, relay-only
  through coturn, ICE-TCP, the browser as answerer for media, transceiver stop and m-line reuse,
  direction changes, rollback and glare, `max-bundle` with audio, video and a data channel
  either side offering, a wrong fingerprint either way, `getStats()` against the
  Rust side's counters, and (in the `-mdns` projects, each browser's defaults) mDNS-hidden
  candidates, which run apart on the mDNS LAN: a second interop-peer in `lan-b` and the
  browsers in `lan-a`. The loss tests add a `tc` filter for their own session to a netem band that
  `interop/run.sh` sets up, so they run beside the others.

  Each cell is a pass, a failure, or one of two kinds of "not applicable", always with the
  reason and a citation written in the test (`interop/na.mjs`): **na-browser** (the browser
  lacks the feature, by its own capability API at run time or a release note) and **na-env**
  (the headless build in this image lacks it). `interop/matrix.mjs` writes the matrix and
  `interop-summary.json`; `interop/gate.mjs` fails the stage on a failure, a missing cell, a
  browser that ran nothing, or an uncited skip. An na-env cell is not tested, and the gate lists
  it as such.

## Limits of this environment

- **Real Safari cannot run here.** Playwright's WebKit is the Linux port with its own media and
  WebRTC stack; a WebKit cell says nothing about Safari on macOS or iOS.
- **Firefox has no H.264.** Firefox does H.264 through Cisco's OpenH264 plugin, which it
  downloads after install; the offline image never fetches it, so those cells are na-env (not
  tested), not passes.
- **Linux only**: network namespaces.

## CI

`.github/workflows/test-env.yml` runs it on push, pull request and dispatch, on GitHub's
`ubuntu-latest` (the topology mounts sysfs inside network namespaces of a nested container, which
a rootless Docker daemon cannot allow). The stages run as parallel jobs of one workflow run, each
job pulling the image and running `run.sh` with its own stage, so each has the whole environment
(topology, coturn, fixtures) to itself:

| Job | Runs | Expected time |
|---|---|---|
| `unit (1/4)` (release gate: a push, a dispatch, a `train/`, `rel/` or `release/` pull request) | `RTC_TESTENV_UNIT_SHARD=1/4`: builds what `cargo test --workspace` builds (`--no-run`), then the library and binary unit tests (`--lib --bins`), the doc tests and the layer crate | 12-15 min |
| `unit (2/4)` to `unit (4/4)` | the same build, then a third each of the integration test targets that build listed (`--workspace --test <name> ...`): the three that take minutes (`circuit_breaker_reordering_rtc2rtc`, `capacity_cap_video_rtc2rtc`, `capacity_instrument`, `UNIT_HEAVY` in `entry.sh`) one to a job, the rest round robin in name order | 9-12 min |
| `layers (dimpl, rice-proto)` (pull requests off the release gate) | the `layers` stage: the layer crate `peers/layers` alone, rtci-dtls against dimpl and rtci-ice against rice-proto; what the `unit` shards hold that cargo.yml's suite jobs do not | about 5 min |
| `env` | the `env` stage | 7-9 min |
| `interop (chromium)`, `(firefox)`, `(webkit)` | `RTC_INTEROP_SHARD=<browser>`: the interop peer's build, then that browser's WAN and `-mdns` projects; its own gate over that browser | 7-9 min |
| `interop (peers)` | `RTC_INTEROP_SHARD=peers`: the interop peer, aiortc, pion and str0m built, then their projects | 7-10 min |
| `interop gate` | downloads every interop part's `interop-results.json` (the latest attempt of each), merges them (`interop/merge.mjs`), and runs `matrix.mjs` and `gate.mjs` over the whole matrix, every browser and peer required: the same "interop gate: N pass, ... 0 failing" line as the single-job stage, in its log and job summary | under 1 min |

Every part builds the full test set, so its tests run with the features and target set of
`cargo test --workspace`; a test target behind `required-features` runs where it ran before (only
targets the build produced are named). Each job's `report.md` is its job summary and its logs are
the artifact `test-env-<job part>-<attempt>` (`test-env-unit-2-1`, `test-env-interop-webkit-1`,
...); `interop gate` uploads the merged matrix as `test-env-gate-<attempt>`. A wall clock for the
whole run is about the slowest job (15 min) plus the queue for nine GitHub-hosted runners at once.

A dispatch's `stages` input (default `unit env interop`) picks the jobs: `stages: "interop"` runs
the four interop parts and the gate. A word other than `unit`, `layers`, `env` or `interop` fails the run
(an input that names no known stage starts the `env` job so that its check can fail). A push or a
pull request cancels the earlier run on its ref; a dispatch cancels only an earlier dispatch of
the same `stages` on its ref, so one ref can run `stages: "unit"` and `stages: "interop"` side by
side. A pull request from a fork runs every stage in one job (`test_env_fork`, two hours at most).

The image is cached in GHCR by the hash of `Dockerfile`, `interop/package.json` and
`interop/package-lock.json`. Only the workflow's `image` job, on a push to `master`, publishes it;
the jobs that run the environment have a read-only package token and build the image locally
when the registry lacks it. The base image is pinned by digest, `rustup-init`, Go and coturn by version and
SHA-256, and aiortc by commit and SHA-256 (`peers/aiortc`). After changing
`interop/package.json`, refresh the lockfile with `npm install --package-lock-only` in
`interop/`.

`scripts/dev/video-gate.sh` is the rtci-video gate for a branch: `cargo test -p rtci-video
--all-features` with the system libraries (libvpx, libdav1d) and Cisco's OpenH264 binary that the
cargo workflow's job "rtci-video, every feature" installs, so an `agent-test` dispatch on
`ubuntu-latest` runs every feature's tests (`command="scripts/dev/video-gate.sh"`).
