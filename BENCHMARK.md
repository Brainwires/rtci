# `rtci` 0.7 Benchmark Tracker

Reproducible, same-job interleaved A/B benchmark results tracking `rtci`'s 0.7 performance work against the **`v0.6.13`** release (`32c6bfb27`) and pinned reference stacks (**`str0m`**, **`webrtc-rs`**).

Every number in this file comes from an automated GitHub Actions run of [`.github/workflows/ab.yml`](.github/workflows/ab.yml) (`benchmarks/compare/ab.sh` + `benchmarks/compare/ab.py`). Even rounds execute `rtci-base` before `rtci-head` and odd rounds execute `rtci-head` before `rtci-base` on the same VM, alongside reference stacks in every round, so runner hardware and thermal drift fall symmetrically on base and head. Raw JSON and Markdown artifacts are retained on each workflow run.

> **Why cross-run absolute timings differ slightly:** GitHub-hosted `ubuntu-latest` runners land on different CPU SKUs across runs (e.g., Intel Xeon Platinum 8370C, AMD EPYC 9V45, Intel Xeon 6973P-C). Always compare **`head/base`** and **`head/str0m`** ratios within the **same run**; every table below records the exact CPU, kernel, `rustc`, commits, and Actions run URL.

---

## Current Scoreboard (`M4a` vs `v0.6.13` and `str0m`)

Source: [Run `48264448995`](https://github.com/Brainwires/rtci/actions/runs/48264448995) · `2026-12-09` · AMD EPYC 9V74 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`) · profile `quick` (2 interleaved runs/cell, **Gate: PASS**, **20 / 20 metrics better than `v0.6.13`**, 0 regressions).

| Metric | `v0.6.13` (`32c6bfb27`) | **Current (`M4a`, `2767e9c90`)** | `str0m` | `M4a / v0.6.13` | `M4a / str0m` | 0.7 Target | Status |
|---|---:|---:|---:|---:|---:|---|---|
| **DC throughput 64 KiB** (Mbit/s) | 1,252.1 | **3,090.8** | 893.0 | **2.47x** | **3.46x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 16 KiB** (Mbit/s) | 1,288.1 | **2,668.6** | 782.8 | **2.07x** | **3.41x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 1 KiB** (Mbit/s) | 728.8 | **2,143.9** | 819.0 | **2.94x** | **2.62x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 200 B** (Mbit/s) | 478.0 | **797.8** | 574.6 | **1.67x** | **1.39x** | ≥ 1.10x str0m | ✅ Met |
| **DC CPU/Gbit 64 KiB** (core-s) | 1.740 | **0.561** | 1.762 | **0.32x** | **0.32x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 16 KiB** (core-s) | 1.758 | **0.609** | 1.826 | **0.35x** | **0.33x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 1 KiB** (core-s) | 2.364 | **0.803** | 1.867 | **0.34x** | **0.43x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 200 B** (core-s) | 3.563 | **2.118** | 2.571 | **0.59x** | **0.82x** | ≤ 0.90x str0m | ✅ Met |
| **DC allocs/msg 1 KiB** | 31.2 | **15.6** | 34.9 | **0.50x** | **0.45x** | ≤ 4.0 | 🚧 M4b-1 |
| **DC RTT p50** (µs) | 107 | **52** | 36 | **0.49x** | 1.45x | ≤ 1.00x str0m | 🚧 M4b-1 |
| **DC RTT p99** (µs) | 180 | **77** | 54 | **0.42x** | 1.43x | ≤ 1.00x str0m | 🚧 M4b-1 |
| **SRTP media CPU/pkt** (µs) | 62.95 | **49.78** | 21.41 | **0.79x** | 2.33x | ≤ 0.90x str0m | 🚧 M4b-2 |
| **SRTP media allocs/pkt** | 55.8 | **40.0** | 2.4 | **0.72x** | 16.72x | ≤ 1.0 | 🚧 M4b-2 |
| **Forwarding CPU/pkt** (µs) | 131.77 | **96.59** | 36.54 | **0.73x** | 2.64x | ≤ 0.90x str0m | 🚧 M4b-2 |
| **Setup offer→open p50** (ms) | 6.04 | **5.42** | 2.77 | **0.90x** | 1.95x | ≤ 1.00x str0m | 🚧 M4b |
| **Setup offer→open p99** (ms) | 6.96 | **6.41** | 38.59 | **0.92x** | **0.17x** | ≤ 1.00x str0m | ✅ Met |
| **Idle RSS/conn 100 pairs** (B) | 298,670 | **155,526** | 72,202 | **0.52x** | 2.15x | ≤ 72 KiB | 🚧 M4b-1 |
| **Idle PSS/conn 100 pairs** (B) | 297,802 | **154,460** | 71,977 | **0.52x** | 2.15x | ≤ 72 KiB | 🚧 M4b-1 |
| **Idle CPU/conn 1 pair** (µs/s) | 200.85 | **53.00** | 891.43 | **0.26x** | **0.06x** | ≤ 1.00x str0m | ✅ Met |
| **Idle CPU/conn 100 pairs** (µs/s) | 66.00 | **30.47** | 32.45 | **0.46x** | **0.94x** | ≤ 1.00x str0m | ✅ Met |

**Targets met so far:** **11 / 20** on EPYC (**13 / 20** on Xeon 6975P-C where DC RTT p50/p99 hit `35/53 µs = 0.89x/0.98x str0m`), **20 / 20** improved vs `v0.6.13`, 0 regressions.

> **Note on protocol parity:** `bench-rtci` runs full default WebRTC (`crypto-ring`, **DTLS 1.3 + hybrid post-quantum `X25519MLKEM768`**, full GCC congestion control, pacer, TWCC, RFC 8888, NACK, RTX, circuit breaker, RTCP session) while `bench-str0m` runs `aws-lc-rs`, DTLS 1.2 ECDHE, and BWE disabled.

---

## Milestone Progress

| Milestone | Scope | PR | Status | Key Measured Impact |
|---|---|---|---|---|
| **M0** | Same-job interleaved A/B harness (`ab.sh`/`ab.py`/`ab.yml`) + `tests/alloc_budget.rs` + heap profiling | [#126](https://github.com/Brainwires/rtci/pull/126) | ✅ Merged (`e0bd5d8c8`) | Verified `v0.6.13` baseline (`head/base = 1.00x` across all 20 rows, Gate: PASS) |
| **M1** | Protocol-crate hot paths in place (`rtci-dtls` in-place seal/open, `rtci-srtp` zero-alloc header meta + in-place AEAD/HMAC, `rtci-sctp` `PacketChunk`/`PacketChunks` + zero-copy `into_payload`) | [#127](https://github.com/Brainwires/rtci/pull/127) | ✅ Merged | `-37.2%` DC allocs/msg (`33.9 → 21.3`), `-8.1%` media allocs/pkt, `-24.4%` DTLS 1.3 record, `-15.2%` SRTP 160B encrypt, `-8.2%` `RTCI/dc-16384`, `-8.1%` `RTCI/poll-timeout` |
| **M2** | `rtci-stream-driver` `ShardPool` (`mio` reactor, exact `BinaryHeap` timers, inline `ShardHandler`), `udp_batch` (`RecvSlab`, Linux `recvmmsg`/`sendmmsg`, optional GRO/GSO), `PeerDriver::read_loop` slab, `bench-rtci` on `ShardPool` | [#128](https://github.com/Brainwires/rtci/pull/128) | ✅ Merged (`a63bb5451`) | **4.6 Gbit/s** DC 64 KiB (**4.12x str0m**), **3.96 Gbit/s** 16 KiB (**3.67x str0m**), **2.64 Gbit/s** 1 KiB (**2.16x str0m**), **0.37x str0m** DC CPU/Gbit, **0.16x / 0.81x str0m** idle CPU, DC RTT `-34%/-43%`, Forwarding `-27%`, Idle RSS `-13%` |
| **M3** | Setup & idle footprint diet (boxed `DTLSConn` + drop handshake transcript/v12 cache, lazy `Registry`/`PerRtpSession` default interceptors, `MediaEngine` `Arc` CoW cache, lazy `QueryOnly` mDNS, PC struct & handshake queue diet) | [#129](https://github.com/Brainwires/rtci/pull/129) | ✅ Merged (`075a3d05b`) | **Idle RSS/PSS `-48%`** (`298,936 → 154,768 B`, `0.52x` base), **Setup p50 `-12.5%`** (`7.54 → 6.60 ms`, p99 `0.19x str0m`), **DC CPU/Gbit 200 B `0.84x str0m` ✅**, **20 / 20 metrics better than `v0.6.13`** |
| **M4a** | Media & DC hot-path allocs (sender/NACK/TWCC/REMB/SRTP `send_slab`) + direct pipeline routing (`DC` skips media/SRTP; `RTP` skips DTLS/SCTP/DC) + `LazyChain`/`PerRtpSession` quiescence + 2 MiB `ShardPool` UDP buffers | [#130](https://github.com/Brainwires/rtci/pull/130) | ✅ Merged (`2767e9c90`) | **DC RTT `-51%/-58%`** (`107→52 / 180→77 µs`), **DC 1 KiB `2,144 Mbit/s`** (`2.94x` base, `2.62x str0m`), **DC allocs `15.6`** (`0.50x`), **Media CPU `-21%`**, **Media allocs `40.0`**, **Forwarding `-27%`**, **Idle CPU `-54%`**, `RTCI/idle-wake` **`0.458x`**, `RTCI/poll-timeout` **`0.553x`** |
| **M4b-1** | SCTP/DTLS DC zero-alloc fast paths (`ready_ordered`, `Packetized::One`, `RecentTsns::One`, `AckedPerStream`, wire slabs, `DTLSMessage::RawBytes`), idle RSS diet (deferred queue shrink, boxed `StreamState` & SRTP contexts, lazy `SentDatagrams`, SDP origin fingerprint, zero-alloc `answer_check`), lock-free `CircuitBreaker`/`CC` | _in progress_ | 🚧 In Progress | Targets: DC allocs `≤ 4.0`, Idle RSS/PSS `≤ 72 KiB`, Setup p50 & DC RTT |
| **M4b-2** | Concrete `DefaultMediaChain` + `MediaSession` + `LazyDefaultChain` (eliminate 18-layer vtable/VecDeque/PerRtpSession overhead & remaining media allocs) | _pending_ | ⏳ Planned | Targets: Media CPU `≤ 0.90x str0m`, Media allocs `≤ 1.0`, Forwarding `≤ 0.90x str0m` |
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
- **PR:** [#128](https://github.com/Brainwires/rtci/pull/128) (merged `a63bb5451`)
- **A/B Workflow run:** [Run `48245076913`](https://github.com/Brainwires/rtci/actions/runs/48245076913) (`2026-12-09`)
- **Machine:** Intel Xeon 6973P-C (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, **Gate: PASS**)
- **Key deltas vs `v0.6.13`:** DC 64 KiB `4,599.8 Mbit/s` (`3.66x` base, `4.12x str0m`), DC 16 KiB `3,961.4 Mbit/s` (`4.14x` base, `3.67x str0m`), DC 1 KiB `2,639.3 Mbit/s` (`2.12x` base, `2.16x str0m`), DC CPU/Gbit 64/16/1 KiB `0.37x/0.39x/0.59x str0m`, Idle CPU 1/100 pairs `0.16x/0.81x str0m`, DC RTT p50/p99 `-34%/-42%`, Forwarding `-27%`, Idle RSS `-13%` (`300,083 → 262,451 B`).

---

### M3 — Setup & Idle Footprint Diet
- **PR:** [#129](https://github.com/Brainwires/rtci/pull/129) (merged `075a3d05b`)
- **A/B Workflow run:** [Run `48252976791`](https://github.com/Brainwires/rtci/actions/runs/48252976791) (`2026-12-09`)
- **Machine:** AMD EPYC 7763 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, **Gate: PASS**)
- **Idle RSS/PSS dropped from `298,936 B` → `154,768 B` (`0.52x` base, `-144 KiB/pc`)**, **Setup p50 dropped `7.54 → 6.60 ms` (`0.88x` base)**, **DC CPU/Gbit 200 B crossed the 0.7 target (`0.84x str0m`)**, and **20 / 20 metrics beat `v0.6.13`** with zero regressions.

---

### M4a — Media & DC Hot-Path Allocs + Direct Pipeline Routing + Chain Quiescence
- **PR:** [#130](https://github.com/Brainwires/rtci/pull/130) (merged `2767e9c90`)
- **A/B Workflow run:** [Run `48264448995`](https://github.com/Brainwires/rtci/actions/runs/48264448995) (`2026-12-09`)
- **Machine:** AMD EPYC 9V74 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, **Gate: PASS**)
- Full results shown in the **Current Scoreboard** above. **DC RTT dropped `-51%/-58%`** (`107→52 / 180→77 µs`), **DC throughput 1 KiB hit `2,143.9 Mbit/s`** (`2.94x` base, `2.62x str0m`), **DC allocs/msg dropped to `15.6`** (`0.50x` base), **Media CPU/pkt dropped `-21%`** (`62.95→49.78 µs`), **Media allocs/pkt dropped to `40.0`** (`0.72x` base), **Forwarding CPU/pkt dropped `-27%`** (`131.77→96.59 µs`), and all 5 engine micro-benchmarks improved (`RTCI/idle-wake 0.458x`, `RTCI/poll-timeout 0.553x`, `RTCI/dc-1024 0.845x`, `RTCI/media-1200 0.877x`, `RTCI/dc-16384 0.885x`).
- **Profile run:** [Run `48264425816`](https://github.com/Brainwires/rtci/actions/runs/48264425816) (`perf` + `heaptrack` on `media`, `forward`, `idle`) pinpointed the remaining `30.5 KiB/pc` handshake `VecDeque` retention, `4.4 KiB/pc` inline `StreamState`, `13,090` `answer_check.rs` setup allocs, and `39–45%` CPU in the 18-layer interceptor chain (directly feeding M4b-1 & M4b-2).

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
