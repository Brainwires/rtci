# `rtci` 0.7 Benchmark Tracker

Reproducible, same-job interleaved A/B benchmark results tracking `rtci`'s 0.7 performance work against the **`v0.6.13`** release (`32c6bfb27`) and pinned reference stacks (**`str0m`**, **`webrtc-rs`**).

Every number in this file comes from an automated GitHub Actions run of [`.github/workflows/ab.yml`](.github/workflows/ab.yml) (`benchmarks/compare/ab.sh` + `benchmarks/compare/ab.py`). Even rounds execute `rtci-base` before `rtci-head` and odd rounds execute `rtci-head` before `rtci-base` on the same VM, alongside reference stacks in every round, so runner hardware and thermal drift fall symmetrically on base and head. Raw JSON and Markdown artifacts are retained on each workflow run.

> **Why cross-run absolute timings differ slightly:** GitHub-hosted `ubuntu-latest` runners land on different CPU SKUs across runs (e.g., Intel Xeon Platinum 8370C, AMD EPYC 9V45, Intel Xeon 6973P-C). Always compare **`head/base`** and **`head/str0m`** ratios within the **same run**; every table below records the exact CPU, kernel, `rustc`, commits, and Actions run URL.

---

## Current Scoreboard (`M2` vs `v0.6.13` and `str0m`)

Source: [Run `48245076913`](https://github.com/Brainwires/rtci/actions/runs/48245076913) · `2026-12-09` · Intel Xeon 6973P-C (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`) · profile `quick` (2 interleaved runs/cell, **Gate: PASS**, 0 regressions).

| Metric | `v0.6.13` (`32c6bfb27`) | **Current (`M2`, `a056f3a6c`)** | `str0m` | `M2 / v0.6.13` | `M2 / str0m` | 0.7 Target | Status |
|---|---:|---:|---:|---:|---:|---|---|
| **DC throughput 64 KiB** (Mbit/s) | 1,257.3 | **4,599.8** | 1,117.4 | **3.66x** | **4.12x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 16 KiB** (Mbit/s) | 956.5 | **3,961.4** | 1,080.9 | **4.14x** | **3.67x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 1 KiB** (Mbit/s) | 1,246.4 | **2,639.3** | 1,222.2 | **2.12x** | **2.16x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 200 B** (Mbit/s) | 573.6 | **926.1** | 748.9 | **1.61x** | **1.24x** | ≥ 1.10x str0m | ✅ Met |
| **DC CPU/Gbit 64 KiB** (core-s) | 0.761 | **0.421** | 1.134 | **0.55x** | **0.37x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 16 KiB** (core-s) | 0.775 | **0.454** | 1.158 | **0.59x** | **0.39x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 1 KiB** (core-s) | 1.321 | **0.718** | 1.213 | **0.54x** | **0.59x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 200 B** (core-s) | 2.521 | **1.834** | 1.822 | **0.73x** | 1.01x | ≤ 0.90x str0m | 🚧 M4 |
| **DC allocs/msg 1 KiB** | 30.2 | **17.6** | 34.7 | **0.58x** | **0.51x** | ≤ 4.0 | 🚧 M4 |
| **DC RTT p50** (µs) | 89 | **59** | 41 | **0.66x** | 1.43x | ≤ 1.00x str0m | 🚧 M4 |
| **DC RTT p99** (µs) | 131 | **75** | 59 | **0.58x** | 1.28x | ≤ 1.00x str0m | 🚧 M4 |
| **SRTP media CPU/pkt** (µs) | 42.47 | **40.42** | 10.17 | **0.95x** | 3.97x | ≤ 0.90x str0m | 🚧 M4 |
| **SRTP media allocs/pkt** | 55.8 | **46.8** | 2.4 | **0.84x** | 19.60x | ≤ 1.0 | 🚧 M4 |
| **Forwarding CPU/pkt** (µs) | 89.35 | **65.44** | 17.71 | **0.73x** | 3.70x | ≤ 0.90x str0m | 🚧 M4 |
| **Setup offer→open p50** (ms) | 4.84 | **4.94** | 2.29 | 1.02x | 2.16x | ≤ 1.00x str0m | 🚧 M3 |
| **Setup offer→open p99** (ms) | 5.52 | **5.42** | 23.01 | **0.98x** | **0.24x** | ≤ 1.00x str0m | ✅ Met |
| **Idle RSS/conn 100 pairs** (B) | 300,083 | **262,451** | 72,745 | **0.87x** | 3.61x | ≤ 72 KiB | 🚧 M3 |
| **Idle PSS/conn 100 pairs** (B) | 299,190 | **261,243** | 72,592 | **0.87x** | 3.60x | ≤ 72 KiB | 🚧 M3 |
| **Idle CPU/conn 1 pair** (µs/s) | 185.11 | **79.85** | 501.79 | **0.43x** | **0.16x** | ≤ 1.00x str0m | ✅ Met |
| **Idle CPU/conn 100 pairs** (µs/s) | 40.86 | **18.83** | 23.29 | **0.46x** | **0.81x** | ≤ 1.00x str0m | ✅ Met |

**Targets met so far:** **10 / 20** (0 regressions vs `v0.6.13`).

> **Note on protocol parity:** `bench-rtci` runs full default WebRTC (`crypto-ring`, **DTLS 1.3 + hybrid post-quantum `X25519MLKEM768`**, full GCC congestion control, pacer, TWCC, RFC 8888, NACK, RTX, circuit breaker, RTCP session) while `bench-str0m` runs `aws-lc-rs`, DTLS 1.2 ECDHE, and BWE disabled.

---

## Milestone Progress

| Milestone | Scope | PR | Status | Key Measured Impact |
|---|---|---|---|---|
| **M0** | Same-job interleaved A/B harness (`ab.sh`/`ab.py`/`ab.yml`) + `tests/alloc_budget.rs` + heap profiling | [#126](https://github.com/Brainwires/rtci/pull/126) | ✅ Merged (`e0bd5d8c8`) | Verified `v0.6.13` baseline (`head/base = 1.00x` across all 20 rows, Gate: PASS) |
| **M1** | Protocol-crate hot paths in place (`rtci-dtls` in-place seal/open, `rtci-srtp` zero-alloc header meta + in-place AEAD/HMAC, `rtci-sctp` `PacketChunk`/`PacketChunks` + zero-copy `into_payload`) | [#127](https://github.com/Brainwires/rtci/pull/127) | ✅ Merged | `-37.2%` DC allocs/msg (`33.9 → 21.3`), `-8.1%` media allocs/pkt, `-24.4%` DTLS 1.3 record, `-15.2%` SRTP 160B encrypt, `-8.2%` `RTCI/dc-16384`, `-8.1%` `RTCI/poll-timeout` |
| **M2** | `rtci-stream-driver` `ShardPool` (`mio` reactor, exact `BinaryHeap` timers, inline `ShardHandler`), `udp_batch` (`RecvSlab`, Linux `recvmmsg`/`sendmmsg`, optional GRO/GSO), `PeerDriver::read_loop` slab, `bench-rtci` on `ShardPool` | [#128](https://github.com/Brainwires/rtci/pull/128) | ✅ Merged (`a63bb5451`) | **4.6 Gbit/s** DC 64 KiB (**4.12x str0m**), **3.96 Gbit/s** 16 KiB (**3.67x str0m**), **2.64 Gbit/s** 1 KiB (**2.16x str0m**), **0.37x str0m** DC CPU/Gbit, **0.16x / 0.81x str0m** idle CPU, DC RTT `-34%/-43%`, Forwarding `-27%`, Idle RSS `-13%` |
| **M3** | Setup & idle footprint diet (boxed `DTLSConn` + drop handshake transcript/v12 cache, lazy `Registry`/`PerRtpSession` default interceptors, `MediaEngine` `Arc` CoW cache, lazy `QueryOnly` mDNS, PC struct & handshake queue diet) | _this PR_ | 🚧 CI & A/B running | Targets: Idle RSS/PSS `≤ 72 KiB/pc`, Setup p50 `≤ 1.00x str0m` |
| **M4** | Zero-copy RTP/RTCP hot path + collapse 8-layer handler pipeline & 17-layer interceptor chain into concrete `MediaSession` + optional `PacketHook` | _pending_ | ⏳ Planned | Targets: Media CPU `≤ 0.90x str0m`, Media allocs `≤ 1.0`, Forwarding `≤ 0.90x str0m`, DC RTT `≤ 1.00x str0m`, DC allocs `≤ 4.0` |
| **M5** | Remove superseded interceptor-chain plumbing, full release gates (ensemble, capacity-compare, full 5-run A/B all targets, fuzz, Miri/ASan/TSan, wasm32), release `0.7.0`, migrate `ParolNet` & `reachmydevice` | _pending_ | ⏳ Planned | 20 / 20 targets met, 0 regressions |

---

## Milestone Run Log

### M0 — Baseline (`v0.6.13` vs `master @ e0bd5d8c8`)
- **Workflow run:** [Run `48231786690`](https://github.com/Brainwires/rtci/actions/runs/48231786690) (`2026-12-09`)
- **Machine:** Intel Xeon Platinum 8370C @ 2.80 GHz (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `ab` (5 interleaved runs/cell, `refs=str0m,webrtc-rs`, `micro=true`) · **Gate: PASS**

| Metric | `v0.6.13` | `master` (M0) | `str0m` | `webrtc-rs` | `head/base` | `head/str0m` |
|---|---:|---:|---:|---:|---:|---:|
| SRTP media CPU/pkt (µs) | 79.07 | 79.43 | 22.72 | 18.18 | 1.00x | 3.50x |
| SRTP media allocs/pkt | 54.1 | 54.1 | 2.4 | 16.1 | 1.00x | 22.64x |
| Forwarding CPU/pkt (µs) | 162.81 | 162.57 | 38.63 | 33.13 | 1.00x | 4.21x |
| DC RTT p50 / p99 (µs) | 126 / 183 | 128 / 181 | 46 / 68 | 79 / 121 | 1.02x / 0.99x | 2.81x / 2.67x |
| DC throughput 200 B (Mbit/s) | 366.3 | 369.6 | 654.5 | 624.2 | 1.01x | 0.56x |
| DC throughput 1 KiB (Mbit/s) | 756.2 | 776.6 | 928.0 | 1,290.5 | 1.03x | 0.84x |
| DC throughput 16 KiB (Mbit/s) | 1,098.2 | 1,099.6 | 970.6 | 1,202.2 | 1.00x | 1.13x |
| DC throughput 64 KiB (Mbit/s) | 1,103.2 | 1,102.2 | 963.9 | 873.2 | 1.00x | 1.14x |
| DC CPU/Gbit 200 B / 1 KiB / 16 KiB / 64 KiB | 4.12 / 2.23 / 1.61 / 1.56 | 4.10 / 2.22 / 1.61 / 1.56 | 2.56 / 1.68 / 1.67 / 1.62 | 2.76 / 0.93 / 1.72 / 0.53 | 1.00x | 1.60x / 1.32x / 0.97x / 0.96x |
| DC allocs/msg 1 KiB | 30.4 | 30.4 | 34.9 | 38.8 | 1.00x | 0.87x |
| Setup offer→open p50 / p99 (ms) | 7.38 / 8.28 | 7.40 / 9.07 | 3.14 / 39.97 | 2,203.5 / 2,204.8 | 1.00x / 1.10x | 2.36x / 0.23x |
| Idle RSS / PSS 100 pairs (B) | 299,889 / 298,588 | 299,192 / 298,220 | 72,438 / 72,110 | 279,716 / 278,845 | 1.00x | 4.13x / 4.14x |
| Idle CPU 1 pair / 100 pairs (µs/s) | 175.03 / 64.75 | 178.58 / 64.96 | 1,128.29 / 40.11 | 96.59 / 43.74 | 1.02x / 1.00x | 0.16x / 1.62x |

**Engine micro-benchmarks (`rtci:peer_connection`, 3 alternating rounds, Xeon 8370C):**
- `RTCI/media-1200`: `31,415 ns` vs `31,663 ns` (`1.008x`)
- `RTCI/dc-1024`: `13,870 ns` vs `13,818 ns` (`0.996x`)
- `RTCI/dc-16384`: `71,198 ns` vs `71,125 ns` (`0.999x`)
- `RTCI/idle-wake`: `2,922 ns` vs `2,930 ns` (`1.003x`)
- `RTCI/poll-timeout`: `256 ns` vs `256 ns` (`1.000x`)

---

### M1 — Protocol-Crate Hot Paths (`rtci-dtls`, `rtci-srtp`, `rtci-sctp`)
- **PR:** [#127](https://github.com/Brainwires/rtci/pull/127) (merged into `master`)
- **A/B Workflow run:** [Run `48235032937`](https://github.com/Brainwires/rtci/actions/runs/48235032937) (`2026-12-09`)
- **Machine:** AMD EPYC 9V45 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `ab` (5 interleaved runs/cell, `refs=str0m,webrtc-rs`, `micro=true`)

**Key deltas vs `v0.6.13` (same runner):**
- **DC allocs/msg 1 KiB:** `33.9` → **`21.3`** (**`-37.2%`**, `0.63x` base, `0.61x str0m`)
- **SRTP media allocs/pkt:** `54.5` → **`50.1`** (**`-8.1%`**, `-4.4` allocs/pkt)
- **`RTCI/dc-16384` (engine micro):** `41.50 µs` → **`38.09 µs`** (**`-8.2%`**, `0.918x`)
- **`RTCI/poll-timeout` (engine micro):** `148 ns` → **`136 ns`** (**`-8.1%`**, `0.919x`)
- **`RTCI/dc-1024` (engine micro):** `6.92 µs` → **`6.66 µs`** (**`-3.8%`**, `0.962x`)
- **Criterion crate benchmarks** ([PR #127 `Benchmarks` run `48237146416`](https://github.com/Brainwires/rtci/actions/runs/48237146416), all 5 suites PASS, 0 regressions):
  - `DTLS/Record/DTLS-1.3/AES-128-GCM/ring`: `1.13 µs` → **`854 ns`** (**`-24.4%`**)
  - `DTLS/Record/DTLS-1.3/CHACHA20-POLY1305/ring`: `2.67 µs` → **`2.38 µs`** (**`-10.9%`**)
  - `SRTP/Encrypt/RTP-160B/AEAD-AES-128-GCM/ring`: `254 ns` → **`216 ns`** (**`-15.2%`**)
  - `SRTP/Encrypt/RTP-160B/AEAD-AES-256-GCM/ring`: `258 ns` → **`222 ns`** (**`-14.3%`**)
  - `SRTP/Decrypt/RTP-160B/AEAD-AES-128-GCM/ring`: `204 ns` → **`178 ns`** (**`-12.5%`**)
  - `SRTP/Encrypt/RTP/AEAD-AES-128-GCM/ring`: `390 ns` → **`344 ns`** (**`-11.6%`**)
  - `SCTP/part-candidate-run/ordered-4096`: `643.0 µs` → **`600.5 µs`** (**`-6.6%`**)

---

### M2 — `rtci-stream-driver` `ShardPool` Reactor + `recvmmsg`/`sendmmsg`/GSO + `RecvSlab`
- **PR:** [#128](https://github.com/Brainwires/rtci/pull/128)
- **A/B Workflow run:** [Run `48245076913`](https://github.com/Brainwires/rtci/actions/runs/48245076913) (`2026-12-09`)
- **Machine:** Intel Xeon 6973P-C (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, **Gate: PASS**)
- Full results shown in the **Current Scoreboard** above. A full 5-run `ab` + `webrtc-rs` + `micro` gate will be recorded alongside M3/M4/M5 milestones.

---

## How to Reproduce

Run the same-job interleaved harness locally or via GitHub Actions:

```bash
# Local quick check against v0.6.13 and str0m (~10–15 min)
benchmarks/compare/ab.sh --base v0.6.13 --profile quick --refs str0m --check-base

# Full 5-run interleaved A/B against v0.6.13, str0m, webrtc-rs + engine micro-benchmarks
benchmarks/compare/ab.sh --base v0.6.13 --profile ab --refs str0m,webrtc-rs --check-base --micro
```

Or dispatch `.github/workflows/ab.yml` on any branch. See [`benchmarks/compare/README.md`](benchmarks/compare/README.md) for scenario definitions and [`docs/performance.md`](docs/performance.md) for the historical crate-level performance ledger.
