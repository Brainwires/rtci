# Comparison harness: rtci against other WebRTC stacks

The same scenarios, on the same machine, over the same loopback, for rtci and five other
stacks, each pinned to a release: data-channel throughput and round trips, SRTP media cost,
forwarding and fan-out, connection setup, and memory and CPU per idle connection (issues
[#100](https://github.com/Brainwires/rtci/issues/100) and
[#101](https://github.com/Brainwires/rtci/issues/101)). The method, and the table its results
go into, are in [`docs/performance.md`](../../docs/performance.md#comparison-with-other-stacks).

```console
$ benchmarks/compare/run.sh all --profile full          # build all six drivers, run, report
$ benchmarks/compare/run.sh build rtci pion             # build some
$ benchmarks/compare/run.sh run --profile quick --stacks rtci,pion --scenarios throughput
```

Results go to `results/<UTC stamp>/`: `results.json` (every run, with the machine) and
`results.md` (the tables, from `report.py`). On GitHub: the `bench-compare` workflow
(`workflow_dispatch` only), whose summary is `results.md` and whose artifact is both files.

## What is here

| path | what |
|---|---|
| `run.sh` | builds the drivers into `build/bin`, runs `harness.py`, then `report.py` |
| `harness.py` | the matrix (profiles `quick`, `full`, `scale`), one driver invocation per run, never two at once |
| `report.py` | `results.json` to Markdown: a row per cell, a column per stack, median (min-max) |
| `profile.sh` | the rtci driver under `perf record`, one scenario a run: folded stacks, flame graphs, perf's self-time report ("Profiling rtci" below) |
| `profile_summary.py` | the folded stacks to Markdown: samples by component (stream driver, engine crates, tokio, channels, allocator, kernel), the driver / engine paths, the hottest functions |
| `common/` | what the Rust drivers share: command line, CPU / RSS / PSS, counting allocator, pacing, metrics, the JSON line |
| `rtci/` | rtci: the tree this directory sits in (path dependency), through `rtci-stream-driver` |
| `str0m/` | str0m `=0.26.0` (aws-lc-rs crypto), driven by its own mio event loop |
| `webrtc-rs/` | webrtc-rs, the `webrtc` crate `=0.21.3` (tokio, ring) |
| `rustrtc/` | rustrtc `=0.6.15` (default features) |
| `pion/` | Pion `github.com/pion/webrtc/v4 v4.2.29` (Go module, `go.sum`) |
| `libdatachannel/` | libdatachannel `v0.25.0` (commit `af4d275e`), C API, fetched by CMake with its submodules |

Every Rust driver is its own Cargo workspace, so the stacks' dependency trees never meet. The
competitors' `Cargo.lock` files are committed and built with `--locked`; the rtci driver resolves
like the workspace (it builds whatever tree it sits in). The Rust drivers share one release
profile: `opt-level = 3`, fat LTO, one codegen unit.

## The driver contract

Each driver is one program: `bench-<stack> <scenario> [options]`, with both peers (and for
`forward` the forwarder and its subscribers) in its own process, host candidates on 127.0.0.1
only, UDP. It prints one JSON object as the last line of its standard output:

```json
{"stack": "rtci", "version": "...", "scenario": "throughput", "params": {...},
 "status": "ok" | "na" | "error", "reason": null | "...", "metrics": {...},
 "process": {"wall_s", "cpu_s", "rss_kib", "pss_kib", "peak_rss_kib", "threads"}}
```

Exit status 0 measured, 3 not applicable (the reason goes into the table), 1 error. Options:

| option | default | read by |
|---|---|---|
| `--size BYTES` | 1024 | message size (throughput, rtt), RTP payload size (media, forward); at least 8 |
| `--conns N` | 1 | pairs of peer connections (throughput, media, idle) |
| `--unordered` | ordered | data channels (always reliable) |
| `--seconds S`, `--warmup S` | 10, 2 | the measurement window and the time before it (throughput, media, forward, idle) |
| `--count N` | 1000 (setup: 20) | round trips kept (rtt), pairs set up (setup) |
| `--pps N` | 1000 | RTP packets a second per sending connection (media, forward) |
| `--receivers N` | 1 | the forwarder's subscribers (forward) |
| `--timeout S` | 60 | connecting longer than this is an error |
| `--count-allocs` | off | count allocations in the window (Rust: a counting global allocator; Go: `runtime.MemStats`; C: n/a) |

## Scenarios

All of them run every pair's two ends in one process; CPU is the whole process's
(`getrusage`, user + system, every thread), so it covers **both ends** (and, for `forward`, the
publisher and the subscribers as well as the forwarder). Memory is read from
`/proc/self/status` (RSS) and `/proc/self/smaps_rollup` (PSS): Linux only, `null` elsewhere.

| scenario | what runs | figures |
|---|---|---|
| `throughput` | `conns` pairs, one data channel each (offerer to answerer). The sender sends `size`-byte messages until its `bufferedAmount` reaches 1 MiB and starts again at the buffered-amount-low event (threshold 512 KiB), the watermarks of Pion's and webrtc-rs's flow-control examples. The receiver counts. | Mbit/s and messages a second over the window, core-seconds per gigabit, allocations per message |
| `rtt` | one pair, one ordered channel: the offerer sends a `size`-byte message carrying a sequence number, the answerer sends it back, the next leaves when the echo arrives; the first 100 are discarded | p50, p90, p99, min, max, mean, microseconds |
| `media` | `conns` pairs, a send-only VP8 video m= section each: the offerer writes RTP packets of `size` payload bytes at `pps` a second, in bursts every 10 ms (each burst what is due since the start); the answerer counts what it reads | packets a second delivered, share delivered, CPU microseconds per packet, packets per core-second, allocations per packet |
| `forward` | a publisher sends to a forwarder at `pps`; the forwarder holds one more connection per subscriber and writes every packet it reads to each of them (SSRC and payload type set to the subscriber stream's, sequence number and timestamp kept) | as `media`, per delivered packet (`receivers` times what the publisher sent is expected) |
| `setup` | `count` pairs one after the other: from creating both peer connections to the data channel open at both ends, then both closed | p50, p90, p99, min, max, mean, milliseconds; failures |
| `idle` | `conns` pairs, each with an open data channel (so ICE consent freshness, DTLS and SCTP are all live), connected 50 at a time; then `warmup`, then the idle window | RSS and PSS growth per peer connection (two per pair) from before the first one was made, idle CPU microseconds per connection per second, time to connect them all |

The 200-byte throughput cell is the message-rate figure; the `scale` profile's `idle` and
`media` cells (100 to 5000 pairs, audio-like 50 packets a second of 160 bytes) and its `forward`
cells (1 to 1000 subscribers) are issue #101's per-connection cost, connections per core and
fan-out.

### Profiles

| profile | runs a cell | window | cells |
|---|---|---|---|
| `quick` | 1 | 1 s + 5 s | each scenario once at its main size, `idle` at 1 and 100, two allocation cells |
| `full` | 5 | 2 s + 10 s | throughput 1 KiB / 16 KiB / 64 KiB / 200 B, 1 KiB unordered and N=10; rtt 200 B and 1 KiB; media N=1 and 10; forward 1, 10, 100; setup 50; idle 1, 100, 1000; allocation cells |
| `scale` | 1 | 5 s + 20 s | idle 100, 1000, 5000 pairs; media 100 and 1000 pairs at 50 x 160 B; forward 10, 100, 1000 subscribers |

`harness.py --help` and `--runs`, `--stacks`, `--scenarios` narrow any of them.

## Configuration per stack

Each driver uses its stack the way that stack's own examples do, with its default media engine
and default interceptors or equivalent; only what the scenarios need is changed. Allocation
figures come from separate runs (`--count-allocs`): the counting itself costs, so those runs'
other figures are not shown.

| stack | concurrency | signalling | flow control (throughput) | media | changed from the defaults |
|---|---|---|---|---|---|
| rtci | tokio, multi-threaded; each connection a `rtci_stream_driver::task` (`PeerHandle::call` / `PeerEvents`) | trickled candidates | fill to 1 MiB on open and on `OnBufferedAmountLow` | `RTCRtpSender::write_rtp`, packets of a 10 ms burst in one `call`; the forwarder queues each packet to a task per subscriber that writes in batches | no mDNS sockets; for `media` and `forward` the congestion controller's start and floor are twice the offered rate, so the pacer releases media as written (the figure is the packet path, not the controller's ramp) |
| str0m | one thread per core, mio readiness and a timer heap per thread; the two ends of a pair on different threads, a forwarder's connections on one | in-process `sdp_api`, host candidates in the offer | fill on `ChannelOpen` and `ChannelBufferedAmountLow` | RTP mode (`StreamTx::write_rtp`, nackable; `Event::RtpPacket`) | SCTP send buffer 4 MiB (the default 128 KiB is under the watermark); bandwidth estimation off (its default) |
| webrtc-rs | tokio, multi-threaded (its built-in runtime) | gathering complete, then the description | `data-channels-flow-control`: send until `OnBufferedAmountHigh` (1 MiB), wait for `OnBufferedAmountLow` (512 KiB) | `TrackLocalStaticRTP::write_rtp`; the forwarder writes to every subscriber's track in the reading task | none |
| rustrtc | tokio, multi-threaded | `wait_for_gathering_complete` | fill on `Open` and `BufferedAmountLow` | sample tracks: one `VideoFrame` is one RTP packet; the forwarder sends each sample to every subscriber's source (`rustrtc_sfu`) | `bind_ips` 127.0.0.1, IPv6 off |
| Pion | goroutines, `GOMAXPROCS` = cores | `GatheringCompletePromise` | `data-channels-flow-control` | `TrackLocalStaticRTP.WriteRTP`; `TrackRemote.Read`; the forwarder `Write`s raw packets (`broadcast`) | UDP4 loopback candidates only, mDNS off |
| libdatachannel | its thread pool | negotiation by hand, gathering complete | fill on open and on the buffered-amount-low callback | raw RTP with `rtcSendMessage` on a send-only track with the RTCP SR reporter and NACK responder; the receiver chains the RTCP receiving session (its media examples) | bound to 127.0.0.1; no allocation counting (n/a) |

Known differences the figures carry, and so the table's notes must say: the stacks do not count
`bufferedAmount` alike (rtci's falls as SCTP sends, the W3C meaning; rustrtc's per-channel
figure falls when the peer acknowledges), so the same watermarks can hold different amounts in
flight; congestion control runs in rtci (floored, see above) and rustrtc (estimate only), not in
str0m, Pion or libdatachannel by default; the throughput figures are payload bytes.

## Profiling rtci

`profile.sh` runs the rtci driver under `perf record` for the scenarios named (`throughput` 16
KiB, `throughput-1k`, `rtt` 200 B, `media` 1 x 1000 pps x 1200 B, `forward` 1 -> 1, `idle` 100
pairs, `setup`; all but `throughput-1k` by default), recording from the end of the warm-up
(from the start for `rtt` and `setup`, which have none), and writes for each
`<scenario>.folded`, `<scenario>.svg` (inferno), `<scenario>.self.txt` (`perf report
--no-children`) and the driver's JSON line, then `summary.md` (`profile_summary.py`). On GitHub:
the `bench-profile` workflow (`workflow_dispatch` only), which builds the driver with frame
pointers and line tables, profiles, then on the same runner runs the harness's `quick` profile
for rtci unprofiled and the engine's own benchmarks without the driver
(`benches/peer_connection.rs`: `RTCI/media-1200`, `RTCI/dc-1024`, `RTCI/dc-16384`,
`RTCI/idle-wake`, `RTCI/poll-timeout`: two peer connections in memory on a virtual clock). An
engine benchmark next to the harness's figure for the same unit says how much of the cost is
the driver's (tasks, channels, sockets) and how much the engine's. With its `heap` input (on by
default) it also runs `idle --conns 100` under heaptrack and lists the allocation sites of the
peak heap (`idle-heap.txt`, `idle-heap.svg`): what an idle connection holds, by owner. With
its `media_heap` input (on by default) it runs `media` under heaptrack (`profile.sh --heap`)
and lists the allocation sites by number of calls, each with its calls per packet sent
(`media-heap/media-heap.md`, `media-heap-allocations.svg`): where each media packet's
allocations are made (the 0.7 packet-path work, issue #123). The symbols are demangled with
rustfilt, and `heap_sites.py` adds the measured window's calls per packet by the deepest rtci
frame of each stack: the full run less a run of the same scenario with a window of zero seconds.

```console
$ benchmarks/compare/run.sh build rtci     # RUSTFLAGS="-C force-frame-pointers=yes" for --call-graph fp
$ benchmarks/compare/profile.sh --scenarios media,idle --seconds 10 --out /tmp/prof
```

## A/B comparison (same-job base vs head)

`ab.sh` and `ab.py` compare a base git revision (default `v0.6.13`) against the checked-out head
in one job, in alternating rounds (even rounds run base before head; odd rounds run head before
base), alongside pinned reference stacks (`str0m`, `webrtc-rs`). It writes `ab-results.json` and
`ab-report.md` (medians, ranges, `head/base`, `head/str0m`, target rows, and gate verdicts), and
with `--micro` appends same-job `rtci:peer_connection` criterion micro-benchmarks. On GitHub:
the `ab` workflow (`workflow_dispatch`).

```console
$ benchmarks/compare/ab.sh --base v0.6.13 --profile ab --micro
$ python3 benchmarks/compare/test_ab.py
```

## Adding a stack or moving a pin

A new stack is a directory with a program that keeps the contract above, a `build_one` case in
`run.sh`, its name in `harness.py`'s `STACKS` and `report.py`'s `STACK_ORDER`, and a row in the
table above. To move a pin, change the exact version (Cargo.toml `=x.y.z`, `go.mod`,
`CMakeLists.txt`'s tag commit), regenerate the lock (`cargo update -p <crate>`,
`go mod tidy`), and say so in the CHANGELOG: results across pins are not comparable.
