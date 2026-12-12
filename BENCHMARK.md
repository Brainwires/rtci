# `rtci` Benchmark Tracker

Reproducible, same-job comparative benchmark results tracking `rtci` across all six pinned WebRTC stacks (**`rtci`**, **`str0m`**, **`webrtc-rs`**, **`rustrtc`**, **`Pion`**, **`libdatachannel`**) and interleaved A/B release gates (**`0.8.0`** vs **`v0.7.0`**, **`0.7.0`** vs **`v0.6.13`**).

Every number in this file comes from an automated GitHub Actions run of [`.github/workflows/bench-compare.yml`](.github/workflows/bench-compare.yml) or [`.github/workflows/ab.yml`](.github/workflows/ab.yml) (`benchmarks/compare/ab.sh` + `benchmarks/compare/ab.py`). Even rounds execute `rtci-base` before `rtci-head` and odd rounds execute `rtci-head` before `rtci-base` on the same VM, alongside reference stacks in every round, so runner hardware and thermal drift fall symmetrically on base and head. Raw JSON and Markdown artifacts are retained on each workflow run.

> **Why cross-run absolute timings differ slightly:** GitHub-hosted `ubuntu-latest` runners land on different CPU SKUs across runs (e.g., Intel Xeon Platinum 8573C, Intel Xeon Platinum 8370C, AMD EPYC 9V45, AMD EPYC 9V74, Intel Xeon 6973P-C). Always compare ratios within the **same run**; every table below records the exact CPU, kernel, compilers, commits, and Actions run URL.

---

## Full 6-Stack Comparison (`rtci` vs `str0m`, `webrtc-rs`, `rustrtc`, `Pion`, `libdatachannel`)

Source: [Run `48961295535`](https://github.com/Brainwires/rtci/actions/runs/48961295535) · `2026-12-12` · Intel Xeon Platinum 8573C (4 cores, 16 GiB RAM, Linux `7.0.0-1020-azure`, governor `schedutil`, `rustc 1.100.1`, `go 1.25.0`, `gcc 15.2.0`) · profile `full` (**5 runs per cell**, median and min–max range).

**Pinned versions:** `rtci v0.8.0-8-g72dae4b74` · `str0m 0.26.0` · `webrtc-rs 0.21.3` · `rustrtc 0.6.15` · `pion v4.2.29` · `libdatachannel v0.25.0`

### Data channel throughput, Mbit/s (higher is better)

| Scenario | **`rtci`** | `str0m` | `webrtc-rs` | `rustrtc` | `pion` | `libdatachannel` |
|---|---:|---:|---:|---:|---:|---:|
| 1024 B, ordered, N=1 | **3,284.8** *(3,150.3–3,305.6)* | 992.5 *(977.8–999.6)* | 1,809.2 *(1,591.1–1,818.1)* | 1,030.5 *(1,024.0–1,032.3)* | 669.5 *(666.3–672.5)* | 682.1 *(675.0–688.0)* |
| 16384 B, ordered, N=1 | **4,178.4** *(4,148.8–4,184.9)* | 881.7 *(871.5–1,007.9)* | 1,357.8 *(1,194.5–1,401.9)* | 1,203.8 *(1,198.1–1,209.2)* | 696.2 *(686.0–699.2)* | 918.7 *(902.1–930.0)* |
| 65536 B, ordered, N=1 | **4,199.8** *(3,650.6–4,228.2)* | 909.5 *(903.5–919.0)* | 1,461.1 *(1,066.1–1,877.1)* | 1,184.9 *(1,177.1–1,193.5)* | 729.8 *(717.9–736.5)* | 982.5 *(977.8–995.1)* |
| 1024 B, unordered, N=1 | **3,248.6** *(3,206.8–3,288.7)* | 269.2 *(136.6–376.4)* | 1,739.2 *(1,642.9–1,840.8)* | 1,026.8 *(1,024.1–1,032.8)* | 673.5 *(669.0–675.6)* | 677.8 *(666.5–690.5)* |
| 1024 B, ordered, N=10 | **4,701.4** *(4,587.5–4,745.9)* | 1,788.2 *(1,737.2–1,813.3)* | 3,089.5 *(3,021.8–3,120.4)* | 2,405.4 *(2,400.1–2,407.1)* | 1,033.8 *(1,004.8–1,046.3)* | 852.3 *(847.7–862.1)* |
| 200 B, ordered, N=1 | **1,346.1** *(1,311.8–1,362.3)* | 570.6 *(557.2–576.0)* | 396.3 *(341.3–445.2)* | 577.3 *(572.6–578.8)* | 480.0 *(479.1–487.9)* | 293.1 *(293.1–298.7)* |

### Data channel messages/s (higher is better) & CPU/Gbit, core-s (lower is better)

| Scenario | **`rtci`** | `str0m` | `webrtc-rs` | `rustrtc` | `pion` | `libdatachannel` |
|---|---:|---:|---:|---:|---:|---:|
| 200 B, ordered, N=1 (msg/s) | **841,326** | 356,608 | 247,671 | 360,796 | 299,986 | 183,216 |
| 1024 B, ordered, N=1 (msg/s) | **400,976** | 121,156 | 220,844 | 125,793 | 81,724 | 83,267 |
| 1024 B, ordered, N=10 (msg/s) | **573,898** | 218,284 | 377,133 | 293,630 | 126,193 | 104,035 |
| CPU/Gbit, 1024 B ordered N=1 | **0.550** | 1.553 | 0.823 | 3.113 | 4.881 | 3.311 |
| CPU/Gbit, 16384 B ordered N=1 | **0.435** | 1.542 | 1.514 | 2.682 | 4.607 | 2.606 |
| CPU/Gbit, 65536 B ordered N=1 | **0.417** | 1.507 | 0.480 | 2.717 | 4.403 | 2.456 |
| CPU/Gbit, 200 B ordered N=1 | **1.246** | 2.407 | 2.445 | 4.929 | 6.640 | 7.391 |
| Allocs/msg, 1024 B / 200 B | **3.4 / 3.9** | 34.8 / 14.2 | 38.8 / 18.6 | 21.9 / 10.5 | 84.8 / 38.0 | n/a¹ |

### Data channel round-trip latency, µs (lower is better)

| Scenario | **`rtci`** | `str0m` | `webrtc-rs` | `rustrtc` | `pion` | `libdatachannel` |
|---|---:|---:|---:|---:|---:|---:|
| 200 B p50 / p99 | **39** / 72 | 43 / **65** | 83 / 128 | 69 / 91 | 71 / 131 | 109 / 146 |
| 1024 B p50 / p99 | **40** / 73 | 44 / **67** | 84 / 126 | 76 / 98 | 79 / 295 | 119 / 160 |

### SRTP media & SFU forwarding (1,000 pps × 1,200 B, 100% delivery across all stacks)

| Scenario | **`rtci`** | `str0m` | `webrtc-rs` | `rustrtc` | `pion` | `libdatachannel` |
|---|---:|---:|---:|---:|---:|---:|
| Media 1 conn CPU/pkt (µs) | 19.47\* | 13.16 | **12.69** | 18.52 | 28.35 | 26.61 |
| Media 10 conn CPU/pkt (µs) | 14.39\* | **11.12** | 15.84 | 16.84 | 14.91 | 19.62 |
| Media 10 conn pkts/core-s | 69,473\* | **89,909** | 63,144 | 59,402 | 67,088 | 50,970 |
| Media allocs/pkt (both ends) | **0.8** | 2.4 | 16.1 | 19.5 | 5.1 | n/a¹ |
| Forward 1→1 CPU/pkt (µs) | 37.01\* | 26.09 | **22.49** | 43.74 | 46.48 | 42.31 |
| Forward 1→10 CPU/pkt (µs) | 16.73\* | **12.18** | 16.48 | 18.66 | 22.22 | 17.22 |
| Forward 1→100 CPU/pkt (µs) | 13.25\* | **10.44** | 14.82 | 15.90 | 19.55 | 15.20 |
| Forward 1→100 pkts/core-s | 75,463\* | **95,794** | 67,484 | 62,892 | 51,151 | 65,800 |
| Forward 1→10 allocs/pkt | **0.6** | 2.7 | 17.8 | 21.4 | 5.6 | n/a¹ |

### Setup latency, idle footprint & connection scaling (lower is better)

| Scenario | **`rtci`** | `str0m` | `webrtc-rs` | `rustrtc` | `pion` | `libdatachannel` |
|---|---:|---:|---:|---:|---:|---:|
| Setup offer→open p50 / p99 (ms) | **1.92 / 2.39** | 3.00 / 31.52 | 2,203.32 / 2,204.51 | 2.08 / 2.93 | 3.05 / 4.30 | 3.13 / 5.06 |
| Idle RSS/conn, 100 pairs (B) | **72,438** | 72,540 | 280,433 | 136,069 | 299,848 | 316,314 |
| Idle RSS/conn, 1000 pairs (B) | **31,484** *(30.7 KiB)* | 54,235 *(53.0 KiB)* | 264,606 | 113,463 | 274,254 | 300,956 |
| Idle PSS/conn, 1000 pairs (B) | **31,484** *(30.7 KiB)* | 54,213 *(52.9 KiB)* | 264,515 | 113,310 | 274,246 | 300,559 |
| Idle CPU/conn, 1 pair (µs/s) | **52.25** | 736.95 | 110.48 | 165.73 | 850.65 | 466.00 |
| Idle CPU/conn, 100 pairs (µs/s) | **21.62** | 24.24 | 32.03 | 44.46 | 152.66 | 61.40 |
| Idle CPU/conn, 1000 pairs (µs/s) | **11.44** | 18.69 | 33.09 | 50.99 | 90.98 | 314.99 |
| Time to connect 1000 pairs (s) | 1.18 | 2.46 | 44.10 | **0.82** | 1.27 | 23.70 |

¹ `libdatachannel`: no allocator hook in the C driver. \* See the `BehaviourProfile::Rfc` 5 ms RTCP floor note below (at 10 connections / 1→100 forwarding, `rtci` beats `webrtc-rs`, `rustrtc`, `pion`, and `libdatachannel` while running full DTLS 1.3 + ML-KEM-768, GCC, pacer, TWCC, RFC 8888, NACK, RTX, and 5 ms RTCP).

---

## Final `0.8.0` Release-Gate Scoreboard (`v0.8.0` vs `v0.7.0`, `str0m`, and `webrtc-rs`)

Source: [Run `48597582357`](https://github.com/Brainwires/rtci/actions/runs/48597582357) · `2026-12-10` · AMD EPYC 9V74 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`) · profile `ab` (**5 interleaved runs/cell**, **Gate: PASS**, **20 / 20 metrics passed** — 14 better, 6 same, **0 regressions** vs `v0.7.0`; **5 / 5 engine micro-benchmarks same within 10%**). Full capacity release gate: [Run `48597591580`](https://github.com/Brainwires/rtci/actions/runs/48597591580) (`scope=full`, `loss_cells=true`, **`RULE HOLDS: nothing gated is worse`**).

| Metric | `v0.7.0` (`e128f9c53`) | **`rtci 0.8.0` (`fee84074a`)** | `str0m` | `webrtc-rs` | `0.8.0 / v0.7.0` | `0.8.0 / str0m` | Target | Status |
|---|---:|---:|---:|---:|---:|---:|---|---|
| **DC throughput 64 KiB** (Mbit/s) | 4,098.0 | **4,110.5** *(3,913–4,134)* | 929.9 | 1,365.4 | **1.00x** | **4.42x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 16 KiB** (Mbit/s) | 4,107.4 | **4,132.2** *(4,113–4,154)* | 906.9 | 1,069.9 | **1.01x** | **4.56x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 1 KiB** (Mbit/s) | 3,130.6 | **3,166.1** *(2,832–3,224)* | 862.3 | 1,889.2 | **1.01x** | **3.67x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 200 B** (Mbit/s) | 1,503.2 | **1,530.2** *(1,446–1,551)* | 674.0 | 866.6 | **1.02x** | **2.27x** | ≥ 1.10x str0m | ✅ Met |
| **DC CPU/Gbit 64 KiB** (core-s) | 0.426 | **0.425** *(0.420–0.433)* | 1.747 | 0.485 | **1.00x** | **0.24x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 16 KiB** (core-s) | 0.450 | **0.443** *(0.442–0.448)* | 1.778 | 1.995 | **0.98x** | **0.25x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 1 KiB** (core-s) | 0.569 | **0.568** *(0.559–0.574)* | 1.820 | 0.698 | **1.00x** | **0.31x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 200 B** (core-s) | 1.191 | **1.202** *(1.169–1.247)* | 2.443 | 1.989 | **1.01x** | **0.49x** | ≤ 0.90x str0m | ✅ Met |
| **DC allocs/msg 1 KiB** | 3.4 | **3.4** *(3.4–3.4)* | 34.9 | 38.4 | **1.00x** | **0.10x** | ≤ 4.0 | ✅ Met |
| **DC RTT p50** (µs) | 34 | **35** *(35–41)* | 36 | 73 | **1.03x** | **0.98x** | ≤ 1.00x str0m | ✅ Met |
| **DC RTT p99** (µs) | 55 | **58** *(52–62)* | 52 | 100 | **1.07x** | 1.11x | ≤ 1.00x str0m | ℹ️ Same vs 0.7 |
| **SRTP media CPU/pkt** (µs) | 23.99 | **23.85** *(23.07–24.59)* | 18.82 | 19.19 | **0.99x** | 1.27x | ≤ 0.90x str0m | ℹ️ RFC RTCP floor\* |
| **SRTP media allocs/pkt** | 0.8 | **0.8** *(0.8–0.9)* | 2.4 | 16.1 | **1.01x** | **0.34x** | ≤ 1.0 | ✅ Met |
| **Forwarding CPU/pkt** (µs) | 43.57 | **43.26** *(40.87–43.69)* | 34.47 | 32.83 | **0.99x** | 1.26x | ≤ 0.90x str0m | ℹ️ RFC RTCP floor\* |
| **Setup offer→open p50** (ms) | 1.50 | **1.49** *(1.45–1.49)* | 2.60 | 2,202.85 | **0.99x** | **0.57x** | ≤ 1.00x str0m | ✅ Met |
| **Setup offer→open p99** (ms) | 2.28 | **2.22** *(2.18–2.31)* | 34.75 | 2,204.22 | **0.97x** | **0.06x** | ≤ 1.00x str0m | ✅ Met |
| **Idle RSS/conn 100 pairs** (B) | 73,114 | **73,073** *(71.36 KiB)* | 72,540 | 280,515 | **1.00x** | **1.01x** | ≤ 72 KiB | ✅ Met |
| **Idle PSS/conn 100 pairs** (B) | 73,114 | **73,073** *(71.36 KiB)* | 72,356 | 279,388 | **1.00x** | **1.01x** | ≤ 72 KiB | ✅ Met |
| **Idle CPU/conn 1 pair** (µs/s) | 44.40 | **43.20** *(36.25–44.15)* | 854.39 | 126.58 | **0.97x** | **0.05x** | ≤ 1.00x str0m | ✅ Met |
| **Idle CPU/conn 100 pairs** (µs/s) | 27.11 | **26.24** *(26.13–28.46)* | 27.46 | 33.62 | **0.97x** | **0.96x** | ≤ 1.00x str0m | ✅ Met |

**`0.8.0` release-gate summary:** Zero performance cost from adding `DirectApi`, GCC Trendline + L4S Prague ECN-CE, Chrome RTP header extensions, `ShardPool`/`UfragMux`, `PeerSession`, and the 5 new ecosystem crates (`rtci-sfu`, `rtci-whip`, `rtci-simnet`, `rtci-audio`, `rtci-capture`) — **14 better, 6 same, 0 regressions vs `v0.7.0`**, **5 / 5 engine micro-benchmarks unchanged within 10%**, **`capacity-compare` (`scope=full`, `loss_cells=true`) `RULE HOLDS`**, and **0 entries** in `benches/accepted-regressions.toml`.

---

## Final `0.7.0` Release-Gate Scoreboard (`94f57818a` vs `v0.6.13`, `str0m`, and `webrtc-rs`)

Source: [Run `48407346509`](https://github.com/Brainwires/rtci/actions/runs/48407346509) · `2026-12-09` · AMD EPYC 9V45 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`) · profile `ab` (**5 interleaved runs/cell**, `require_beat_base=true`, **Gate: PASS**, **20 / 20 metrics better than `v0.6.13`**, 0 regressions, **18 / 20 targets met**, **5 / 5 engine micro-benchmarks faster**). Full capacity release gate: [Run `48407354538`](https://github.com/Brainwires/rtci/actions/runs/48407354538) (`scope=full`, 1,000 gate seeds + 100 star seeds, **`RULE HOLDS: nothing gated is worse`**, `0.7.0` finished in `11.2 min` vs `v0.6.13` `26.7 min` — `2.39x` faster).

| Metric | `v0.6.13` (`32c6bfb27`) | **`rtci 0.7.0` (`94f57818a`)** | `str0m` | `webrtc-rs` | `0.7.0 / v0.6.13` | `0.7.0 / str0m` | 0.7 Target | Status |
|---|---:|---:|---:|---:|---:|---:|---|---|
| **DC throughput 64 KiB** (Mbit/s) | 1,557.2 | **5,420.7** *(5,273–5,565)* | 1,174.9 | 2,054.0 | **3.48x** | **4.61x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 16 KiB** (Mbit/s) | 1,508.7 | **5,355.9** *(4,740–5,464)* | 1,058.3 | 1,320.5 | **3.55x** | **5.06x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 1 KiB** (Mbit/s) | 1,133.0 | **3,628.7** *(3,361–4,201)* | 989.0 | 2,747.7 | **3.20x** | **3.67x** | ≥ 1.10x str0m | ✅ Met |
| **DC throughput 200 B** (Mbit/s) | 649.2 | **1,738.7** *(1,589–2,027)* | 857.4 | 889.0 | **2.68x** | **2.03x** | ≥ 1.10x str0m | ✅ Met |
| **DC CPU/Gbit 64 KiB** (core-s) | 1.559 | **0.323** *(0.318–0.336)* | 1.456 | 0.360 | **0.21x** | **0.22x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 16 KiB** (core-s) | 1.607 | **0.349** *(0.335–0.355)* | 1.499 | 1.496 | **0.22x** | **0.23x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 1 KiB** (core-s) | 2.112 | **0.449** *(0.430–0.455)* | 1.553 | 0.640 | **0.21x** | **0.29x** | ≤ 0.90x str0m | ✅ Met |
| **DC CPU/Gbit 200 B** (core-s) | 2.741 | **0.962** *(0.907–1.057)* | 1.935 | 1.519 | **0.35x** | **0.50x** | ≤ 0.90x str0m | ✅ Met |
| **DC allocs/msg 1 KiB** | 33.7 | **3.4** *(3.4–3.4)* | 34.7 | 39.4 | **0.10x** | **0.10x** | ≤ 4.0 | ✅ Met |
| **DC RTT p50** (µs) | 66 | **28** *(27–31)* | 31 | 46 | **0.42x** | **0.90x** | ≤ 1.00x str0m | ✅ Met |
| **DC RTT p99** (µs) | 91 | **38** *(37–44)* | 41 | 66 | **0.42x** | **0.94x** | ≤ 1.00x str0m | ✅ Met |
| **SRTP media CPU/pkt** (µs) | 34.95 | **15.45** *(14.74–16.21)* | 13.94 | 12.82 | **0.44x** | 1.11x | ≤ 0.90x str0m | ℹ️ RFC RTCP floor* |
| **SRTP media allocs/pkt** | 54.2 | **0.8** *(0.8–0.8)* | 2.4 | 16.1 | **0.01x** | **0.32x** | ≤ 1.0 | ✅ Met |
| **Forwarding CPU/pkt** (µs) | 79.96 | **30.63** *(28.64–32.19)* | 27.17 | 28.28 | **0.38x** | 1.13x | ≤ 0.90x str0m | ℹ️ RFC RTCP floor* |
| **Setup offer→open p50** (ms) | 4.16 | **1.13** *(1.07–1.91)* | 1.78 | 2,203.22 | **0.27x** | **0.63x** | ≤ 1.00x str0m | ✅ Met |
| **Setup offer→open p99** (ms) | 5.33 | **2.09** *(2.01–4.04)* | 21.44 | 2,204.81 | **0.39x** | **0.10x** | ≤ 1.00x str0m | ✅ Met |
| **Idle RSS/conn 100 pairs** (B) | 299,807 | **73,216** *(71.50 KiB)* | 72,315 | 282,399 | **0.24x** | **1.01x** | ≤ 72 KiB | ✅ Met |
| **Idle PSS/conn 100 pairs** (B) | 298,890 | **73,216** *(71.50 KiB)* | 72,151 | 281,564 | **0.24x** | **1.01x** | ≤ 72 KiB | ✅ Met |
| **Idle CPU/conn 1 pair** (µs/s) | 221.11 | **49.80** *(47.65–55.45)* | 1,020.89 | 122.58 | **0.23x** | **0.05x** | ≤ 1.00x str0m | ✅ Met |
| **Idle CPU/conn 100 pairs** (µs/s) | 38.44 | **16.06** *(14.13–18.39)* | 18.00 | 26.69 | **0.42x** | **0.89x** | ≤ 1.00x str0m | ✅ Met |

**Engine micro-benchmarks (`rtci:peer_connection`, 3 alternating rounds, same runner, `v0.6.13` → `0.7.0`):**
- `RTCI/idle-wake`: `1.54 µs` → **`202 ns`** (**`0.131x` — 7.6× faster**)
- `RTCI/media-1200`: `12.23 µs` → **`3.15 µs`** (**`0.258x` — 3.9× faster**)
- `RTCI/poll-timeout`: `141 ns` → **`45 ns`** (**`0.319x` — 3.1× faster**)
- `RTCI/dc-1024`: `7.04 µs` → **`3.77 µs`** (**`0.535x` — 1.9× faster**)
- `RTCI/dc-16384`: `42.03 µs` → **`27.24 µs`** (**`0.648x` — 1.5× faster**)

**Release-gate summary:** **18 / 20 targets met** (`media` / `forward` at `1.11x` / `1.13x str0m` under strict RFC 4585 5 ms RTCP floor\*), **20 / 20 metrics improved vs `v0.6.13`**, **0 regressions**, **0 entries** in `benches/accepted-regressions.toml`.

> **\*Note on protocol parity & the `Rfc` RTCP floor (`media` / `forward`):** `bench-rtci` runs full default WebRTC (`BehaviourProfile::Rfc`, `crypto-ring`, **DTLS 1.3 + hybrid post-quantum `X25519MLKEM768`**, full GCC congestion control, pacer, TWCC, RFC 8888, NACK, RTX, circuit breaker, RTCP session) while `bench-str0m` runs `aws-lc-rs`, DTLS 1.2 ECDHE, BWE disabled, and ~1–5 s RTCP intervals. Under `BehaviourProfile::Rfc` (`rtcp_t_rr_interval = 0`, RFC 4585 §3.4), a 9.6 Mbit/s stream sends compound RTCP every 5 ms (**~420 RTCP datagrams/s in `media`, ~840/s in `forward`**). Profiling ([Run `48385177832`](https://github.com/Brainwires/rtci/actions/runs/48385177832)) shows **51% of total CPU is Linux loopback kernel time** (`sendto` alone for those 5 ms RTCP packets is `16.9%` in `media` and `19.1%` in `forward` — **2–3× the kernel cost of all 1,000–2,000 RTP packets/s combined**, which ride UDP GSO `sendmsg` at `6.4–8.5%`). Deployments that want 1 s regular RTCP cadence (RFC 4585 §3.4 `T_rr-int`) can select `BehaviourProfile::Performance`.

---

## Milestone Progress

| Milestone | Scope | PR | Status | Key Measured Impact |
|---|---|---|---|---|
| **M0** | Same-job interleaved A/B harness (`ab.sh`/`ab.py`/`ab.yml`) + `tests/alloc_budget.rs` + heap profiling | [#126](https://github.com/Brainwires/rtci/pull/126) | ✅ Merged (`e0bd5d8c8`) | Verified `v0.6.13` baseline (`head/base = 1.00x` across all 20 rows, Gate: PASS) |
| **M1** | Protocol-crate hot paths in place (`rtci-dtls` in-place seal/open, `rtci-srtp` zero-alloc header meta + in-place AEAD/HMAC, `rtci-sctp` `PacketChunk`/`PacketChunks` + zero-copy `into_payload`) | [#127](https://github.com/Brainwires/rtci/pull/127) | ✅ Merged | `-37.2%` DC allocs/msg (`33.9 → 21.3`), `-8.1%` media allocs/pkt, `-24.4%` DTLS 1.3 record, `-15.2%` SRTP 160B encrypt, `-8.2%` `RTCI/dc-16384`, `-8.1%` `RTCI/poll-timeout` |
| **M2** | `rtci-stream-driver` `ShardPool` (`mio` reactor, exact `BinaryHeap` timers, inline `ShardHandler`), `udp_batch` (`RecvSlab`, Linux `recvmmsg`/`sendmmsg`, optional GRO/GSO), `PeerDriver::read_loop` slab, `bench-rtci` on `ShardPool` | [#128](https://github.com/Brainwires/rtci/pull/128) | ✅ Merged (`a63bb5451`) | **4.6 Gbit/s** DC 64 KiB (**4.12x str0m**), **3.96 Gbit/s** 16 KiB (**3.67x str0m**), **2.64 Gbit/s** 1 KiB (**2.16x str0m**), **0.37x str0m** DC CPU/Gbit, **0.16x / 0.81x str0m** idle CPU, DC RTT `-34%/-43%`, Forwarding `-27%`, Idle RSS `-13%` |
| **M3** | Setup & idle footprint diet (boxed `DTLSConn` + drop handshake transcript/v12 cache, lazy `Registry`/`PerRtpSession` default interceptors, `MediaEngine` `Arc` CoW cache, lazy `QueryOnly` mDNS, PC struct & handshake queue diet) | [#129](https://github.com/Brainwires/rtci/pull/129) | ✅ Merged (`075a3d05b`) | **Idle RSS/PSS `-48%`** (`298,936 → 154,768 B`, `0.52x` base), **Setup p50 `-12.5%`** (`7.54 → 6.60 ms`, p99 `0.19x str0m`), **DC CPU/Gbit 200 B `0.84x str0m` ✅**, **20 / 20 metrics better than `v0.6.13`** |
| **M4a** | Media & DC hot-path allocs (sender/NACK/TWCC/REMB/SRTP `send_slab`) + direct pipeline routing (`DC` skips media/SRTP; `RTP` skips DTLS/SCTP/DC) + `LazyChain`/`PerRtpSession` quiescence + 2 MiB `ShardPool` UDP buffers | [#130](https://github.com/Brainwires/rtci/pull/130) | ✅ Merged (`2767e9c90`) | **DC RTT `-51%/-58%`** (`107→52 / 180→77 µs`), **DC 1 KiB `2,144 Mbit/s`** (`2.94x` base, `2.62x str0m`), **DC allocs `15.6`** (`0.50x`), **Media CPU `-21%`**, **Media allocs `40.0`**, **Forwarding `-27%`**, **Idle CPU `-54%`**, `RTCI/idle-wake` **`0.458x`**, `RTCI/poll-timeout` **`0.553x`** |
| **M4b-1** | SCTP/DTLS DC zero-alloc fast paths (`ready_ordered`, `Packetized::One`, `RecentTsns::One`, `AckedPerStream`, wire slabs, `DTLSMessage::RawBytes`), idle RSS diet (deferred queue shrink, boxed `StreamState` & SRTP contexts, lazy `SentDatagrams`, SDP origin fingerprint, zero-alloc `answer_check`), lock-free `CircuitBreaker`/`CC` | [#131](https://github.com/Brainwires/rtci/pull/131) | ✅ Merged (`acb08572e`) | **DC allocs `3.4`** (`0.10x str0m` ✅), **DC 16 KiB `3,171 Mbit/s` (`4.00x str0m`)**, **DC RTT `49/69 µs`** (`-58%/-59%`), **Idle RSS `150.8 KiB` (`0.50x`)** |
| **M4b-2** | Concrete 18-stage `DefaultMediaChain` + `MediaSession` + `LazyDefaultChain`, ring buffers (`twcc`, `rfc8888`, `rtpfb`), cached `mid_bytes` & `FastSsrcMap`, zero-alloc in-place Cryptex SRTP, `verified_hybrid_key_exchange` fast path, geometric idle-shrunk DTLS/SCTP `send_slab`s, `ShardPool` SACK piggybacking + parallel `start_add_peer` + `sendto` fast path + adaptive `recvmmsg`, `TmmbrRequester` & RTCP churn fixes | [#132](https://github.com/Brainwires/rtci/pull/132) | ✅ Merged (`638da1b62`) | **Setup p50 `1.23 ms` (`0.70x str0m` ✅, with PQ ML-KEM-768!)**, **DC 16/64 KiB `4,811 / 4,723 Mbit/s` (`4.58x / 5.05x str0m`)**, **DC RTT `30 / 43 µs` (`1.02x / 1.09x str0m`)**, **Media allocs `17.7` (`0.32x`)**, **Media CPU `21.82 µs` (`0.60x`)**, **Forwarding `39.16 µs` (`0.49x`)**, **Idle RSS `122.4 KiB` (`0.41x`)**, **`RTCI/media-1200` `0.480x`** |
| **M4b-3** | Zero-alloc RTP/RTCP wire path (inline `Header::extensions` cap 3, `Arc<str>` `MediaStreamTrackId`, wire CCFB & RTCP send/recv, in-place SRTCP, `MediaHotCache`, single-transport direct Demuxer→ICE→SRTP/DTLS→SCTP→DC), O(1) `selected_pair_version` + `FastUsizeMap` + `DataChannelRegistry` sorted `Vec`, stream-driver zero-cmsg `recvfrom` + `IP_TOS` cmsg + lazy `RecvSlab`, idle RSS diet (SDP eviction, DTLS 1.3 `HandshakeConfig` drop, lazy-boxed `ReassemblyQueueCore`/`HeldResetData`/`StreamTableInner`, inline session 0 `TransportHandleTable`, geometric `RecentTsns`) | [#133](https://github.com/Brainwires/rtci/pull/133) | ✅ Merged (`9ed32c94b`) | **Media allocs `0.6` (`0.01x` base, `0.24x str0m` ✅)**, **DC RTT p50 `27 µs` (`0.94x str0m` ✅)**, **DC 16/64 KiB `5,375 / 5,385 Mbit/s` (`5.62x / 4.41x str0m`)**, **Setup `1.05 / 1.81 ms` (`0.60x / 0.09x str0m`)**, **Media CPU `14.24 µs` (`0.46x` base, `1.15x str0m`)**, **Forwarding `25.76 µs` (`0.40x` base, `1.09x str0m`)**, **Idle RSS `83.4 KiB` (`0.29x` base)**, **15 / 20 targets ✅** |
| **M4b-4** | Idle RSS/PSS diet (`SrtpActiveState`, `DtlsTransportCold` + `DtlsAlpn`, `Conn13` inline `Alpn` + server `hs` drop, `PendingQueueCold` default-weight skip, boxed pending SDPs, lazy `EngineStreams`), zero-alloc ICE consent STUN builders + cached `MediaPath` + zero-dispatch bad-port policy, `Endpoint::next_timeout` cache + `idle_shrunk_level`, SCTP inline-1 `HeadSet`/`Runs`/`SmallStreamSet`/`SmallHashStreamSet` + sequential `RecentTsns` + `ReassemblyQueue` `.skip(1)` fix + `TimerTable::active_mask`, single-lookup SRTP/SRTCP SSRC state, fused single-transport media write + direct TWCC/CCFB/TargetBitrate delivery + lock-free `CircuitBreaker`, `ShardInner` inline small-shard timer scan | [#134](https://github.com/Brainwires/rtci/pull/134) | ✅ Merged (`94f57818a`) | **Idle RSS/PSS `72,120 B` (`70.43 KiB`, `0.24x` base, beats `≤ 72 KiB` & `str0m` ✅)**, **Idle CPU 100 pairs `0.87x str0m` ✅**, **DC RTT p50 `0.97x str0m` ✅**, **`RTCI/media-1200` `4.45 µs` (`0.203x`)**, **`RTCI/idle-wake` `307 ns` (`0.147x`)**, **`RTCI/poll-timeout` `68 ns` (`0.338x`)**, 90/90 CI checks green |
| **M5** | Full 5-run release-gate A/B (`ab.yml`, `refs=str0m,webrtc-rs`), full `capacity-compare.yml` (`scope=full`, 1,000 gate + 100 star seeds), tightened `tests/alloc_budget.rs`, 0-entry `benches/accepted-regressions.toml`, release docs (`CHANGELOG.md`, `SECURITY.md`, `BENCHMARK.md`, `docs/performance.md`, `README.md`) | [#135](https://github.com/Brainwires/rtci/pull/135) | ✅ Gate passed | **5-run A/B Gate: PASS** (`48407346509`): **20 / 20 beat `v0.6.13`**, **18 / 20 targets met** (incl. **DC RTT `28 / 38 µs` = `0.90x / 0.94x str0m` ✅**, **DC 64 KiB `5,421 Mbit/s` = `4.61x str0m` ✅**, **Setup `1.13 / 2.09 ms` ✅**, **Idle `71.5 KiB` ✅**), **5 / 5 engine micros faster**, **capacity-compare (`48407354538`) `RULE HOLDS`** (`2.39x` faster wall time), **0 accepted regressions** |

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

### M4b-1 — DC Zero-Alloc Fast Paths + Idle RSS Diet + Lock-Free Media
- **PR:** [#131](https://github.com/Brainwires/rtci/pull/131) (merged `acb08572e`)
- **A/B Workflow run:** [Run `48268907592`](https://github.com/Brainwires/rtci/actions/runs/48268907592) (`2026-12-09`)
- **Machine:** Intel Xeon Platinum 8573C (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, **Gate: PASS**)
- **DC allocs/msg 1 KiB dropped from `30.3` → `3.4` (`0.11x` base, `0.10x str0m` ✅)**, **DC throughput 16/64 KiB hit `3,171 / 3,184 Mbit/s` (`4.00x / 3.85x str0m`)**, **DC RTT dropped to `49 / 69 µs` (`0.42x / 0.41x` base)**, **Idle RSS dropped to `150.8 KiB` (`0.50x`)**, and **20 / 20 metrics beat `v0.6.13`**.

---

### M4b-2 — Concrete `DefaultMediaChain` + In-Place Cryptex + Setup/Idle/RTT Breakthroughs
- **PR:** [#132](https://github.com/Brainwires/rtci/pull/132) (merged `638da1b62`)
- **A/B Workflow runs:** [Run `48274274566`](https://github.com/Brainwires/rtci/actions/runs/48274274566) (`89adc69ae`, concrete chain) → [Run `48282610174`](https://github.com/Brainwires/rtci/actions/runs/48282610174) (`9695219ee`, full M4b-2)
- **Profile runs:** [Run `48274280861`](https://github.com/Brainwires/rtci/actions/runs/48274280861) (`media`, `forward`, `rtt`, `setup`, `idle-heap`, `media-heap`) → [Run `48282616939`](https://github.com/Brainwires/rtci/actions/runs/48282616939) (`media`, `forward`, `rtt`)
- **Machine (Run `48282610174`):** AMD EPYC 9V45 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, `micro=true`, **Gate: PASS**)
- **Setup offer→open p50 dropped `4.15 → 1.23 ms` (`0.30x` base, `0.70x str0m` ✅ — beating `str0m` even with PQ ML-KEM-768!)**, **DC throughput 16/64 KiB hit `4,811 / 4,723 Mbit/s` (`4.58x / 5.05x str0m`)**, **DC RTT p50 hit `30 µs` (`0.47x` base, tied with `str0m`)**, **SRTP media allocs dropped `56.0 → 17.7` (`0.32x`)**, **Forwarding CPU/pkt dropped `80.22 → 39.16 µs` (`0.49x`)**, **Idle RSS dropped to `122.4 KiB` (`0.41x`)**, and **`RTCI/media-1200` hit `0.480x`**.

---

### M4b-3 — Zero-Alloc Media/RTCP Wire Path, Direct Pipeline, and Idle Footprint Diet
- **PR:** [#133](https://github.com/Brainwires/rtci/pull/133) (merged `9ed32c94b`)
- **A/B Workflow runs:** [Run `48312511415`](https://github.com/Brainwires/rtci/actions/runs/48312511415) (Round 2) → [Run `48327993098`](https://github.com/Brainwires/rtci/actions/runs/48327993098) (`75080db8a`, full M4b-3)
- **Profile run:** [Run `48316644029`](https://github.com/Brainwires/rtci/actions/runs/48316644029) (`media`, `forward`, `rtt`, `idle-heap`)
- **Machine (Run `48327993098`):** AMD EPYC 9V45 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, **Gate: PASS**)
- **SRTP media allocs/pkt dropped `56.1 → 0.6` (`0.01x` base, `0.24x str0m` ✅ — 4× fewer than `str0m`)**, **DC RTT p50 dropped to `27 µs` (`0.45x` base, `0.94x str0m` ✅ — beating `str0m`!)**, **DC throughput 16/64 KiB hit `5,375 / 5,385 Mbit/s` (`5.62x / 4.41x str0m`)**, **Setup dropped to `1.05 / 1.81 ms` (`0.60x / 0.09x str0m`)**, **SRTP media CPU/pkt dropped to `14.24 µs` (`0.46x` base, `1.15x str0m`)**, **Forwarding CPU/pkt dropped to `25.76 µs` (`0.40x` base, `1.09x str0m`)**, **Idle RSS/PSS dropped to `85,442 B` (`83.4 KiB/peer`, `0.29x` base)**, and **Idle CPU dropped to `20.50 / 11.88 µs/s` (`0.05x / 0.65x str0m`)**.

---

### M4b-4 — Sub-72 KiB Idle Footprint, Zero-Alloc ICE Consent, SCTP Inline-1 Hot Paths, & Fused RTCP/Media/Timer Fast Paths
- **PR:** [#134](https://github.com/Brainwires/rtci/pull/134) (merged `94f57818a`, 90/90 checks green)
- **A/B Workflow runs:** [Run `48367255763`](https://github.com/Brainwires/rtci/actions/runs/48367255763) (Round 2) → [Run `48380227721`](https://github.com/Brainwires/rtci/actions/runs/48380227721) (Round 3) → [Run `48387874321`](https://github.com/Brainwires/rtci/actions/runs/48387874321) (`d0f0ce2db`, Round 3b)
- **Profile runs:** [Run `48371456061`](https://github.com/Brainwires/rtci/actions/runs/48371456061) (Round 2) → [Run `48385177832`](https://github.com/Brainwires/rtci/actions/runs/48385177832) (Round 3)
- **Machine (Run `48387874321`):** AMD EPYC 9V74 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `quick` (2 interleaved runs/cell, `refs=str0m`, `micro=true`, **Gate: PASS**)
- **Idle RSS/PSS crossed the `≤ 72 KiB` goal at `72,120 B` (`70.43 KiB/peer`, `0.24x` base, beating `str0m` ✅)**, **Idle CPU 100 pairs hit `29.75 µs/s` (`0.40x` base, `0.87x str0m` ✅)**, **DC RTT p50 hit `35 µs` (`0.32x` base, `0.97x str0m` ✅; R1 p99 `54 µs` vs `53 µs`)**, and **all 5 engine micro-benchmarks beat `v0.6.13`** (`RTCI/media-1200` `4.45 µs`, `0.203x`; `RTCI/idle-wake` `307 ns`, `0.147x`; `RTCI/poll-timeout` `68 ns`, `0.338x`).

---

### M5 — `0.7.0` Release Gate (`v0.6.13` vs `master @ 94f57818a`)
- **PR:** [#135](https://github.com/Brainwires/rtci/pull/135)
- **A/B Workflow run:** [Run `48407346509`](https://github.com/Brainwires/rtci/actions/runs/48407346509) (`2026-12-09`)
- **Capacity Comparison run:** [Run `48407354538`](https://github.com/Brainwires/rtci/actions/runs/48407354538) (`scope=full`, 1,000 gate seeds + 100 star seeds, **`RULE HOLDS: nothing gated is worse`**, `0.7.0` `671 s` vs `v0.6.13` `1,603 s`)
- **Machine (Run `48407346509`):** AMD EPYC 9V45 (4 cores, Linux `7.0.0-1020-azure`, `rustc 1.100.1`)
- **Profile:** `ab` (5 interleaved runs/cell, `refs=str0m,webrtc-rs`, `check_base=true`, `require_beat_base=true`, `micro=true`) · **Gate: PASS**
- Full 5-run results shown in the **Final `0.7.0` Release-Gate Scoreboard** above. Every metric (`20 / 20`) improved vs `v0.6.13`, `18 / 20` targets met (including **DC RTT `28 / 38 µs` = `0.90x / 0.94x str0m` ✅**), `5 / 5` engine micro-benchmarks faster, `tests/alloc_budget.rs` tightened to `0.7.0` steady state, and `benches/accepted-regressions.toml` cleared to **0 entries**.

---

## How to Reproduce

Run the same-job interleaved harness locally or via GitHub Actions:

```bash
# Local quick check against v0.7.0 and str0m (~10–15 min)
benchmarks/compare/ab.sh --base v0.7.0 --profile quick --refs str0m --check-base

# Full 5-run interleaved A/B against v0.7.0, str0m, webrtc-rs + engine micro-benchmarks
benchmarks/compare/ab.sh --base v0.7.0 --profile ab --refs str0m,webrtc-rs --check-base --micro
```

Or dispatch `.github/workflows/ab.yml` on any branch. See [`benchmarks/compare/README.md`](benchmarks/compare/README.md) for scenario definitions and [`docs/performance.md`](docs/performance.md) for the historical crate-level performance ledger.
