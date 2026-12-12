# Congestion control: what rtci does, how it maps to libwebrtc's GoogCC, what is measured

rtci's congestion control is Google Congestion Control (draft-ietf-rmcat-gcc-02) driven by
per-packet feedback (transport-wide feedback or RFC 8888), with bandwidth probing, a pacer and
the RTP circuit breaker (RFC 8083) around it. Everything is sans-I/O: every instant is handed
in, nothing reads a clock, the same feedback gives the same trajectory. Roadmap #102 asks how
it holds up against libwebrtc's GoogCC on the same paths; this page says what corresponds to
what, what was added for #102 (a reimplementation of libwebrtc's loss-based estimator
`LossBasedBweV2`), and what is measured where.

## The pieces, and their libwebrtc counterparts

| rtci (`rtci-interceptor/src/`) | what it does | libwebrtc (`modules/congestion_controller/goog_cc/` unless said) |
|---|---|---|
| `gcc/arrival_group.rs`, `gcc/slope.rs`, `gcc/kalman.rs` | group packets into bursts, the delay gradient and its trend | `inter_arrival_delta.cc`, `trendline_estimator.cc` |
| `gcc/overuse.rs`, `gcc/threshold.rs` | over-use detection against an adaptive threshold (draft 5.4); the time step is a setting (`gcc.threshold-time-base`) | `trendline_estimator.cc::UpdateThreshold` |
| `gcc/rate_control.rs` | AIMD on the received rate (draft 5.5); one decrease per round trip is a setting (`gcc.one-decrease-per-round-trip`) | `remote_bitrate_estimator/aimd_rate_control.cc`, `delay_based_bwe.cc` |
| `gcc/queue_limit.rs` | a loss out of a queue at its limit is over-use (the delay gradient of a full tail-drop queue is zero) | none (libwebrtc relies on the loss-based half) |
| `gcc/rate_calc.rs` | the received (acknowledged) rate | `acknowledged_bitrate_estimator.cc` (a Bayesian throughput estimate) |
| `gcc/loss.rs` (`LossController`) | draft section 6: no change between 2 % and 10 % loss, `As(1 - 0.5p)` above, `1.05 As` below | `send_side_bandwidth_estimation.cc::UpdateEstimate`, the "v0" path (the same thresholds, 8 %/s increase) |
| `gcc/loss_based_v2.rs` (`LossBasedBweV2`) | libwebrtc's maximum-likelihood loss-based estimator, reimplemented (below) | `loss_based_bwe_v2.cc`, libwebrtc's default |
| `gcc/estimator.rs` (`Gcc`) | the two halves combined by `min`, feedback timeout, pause and path-change handling | `send_side_bandwidth_estimation.cc`, `goog_cc_network_control.cc` |
| `cc/probe.rs` | start-up probes, probes after a drop and in ALR (`cc.probe-after-drop`) | `probe_controller.cc`, `alr_detector.cc` |
| `pacing/` | the pacer, budget and priorities | `modules/pacing/pacing_controller.cc` |
| `circuit_breaker/` | RFC 8083 | none |

The behaviour profiles (`docs/behaviour-profiles.md`) carry every place where rtci's default (the
specification's form) and libwebrtc's differ as a setting; the `Chrome` profile is libwebrtc's
choice on each. The congestion-control rows are `gcc.threshold-time-base`,
`gcc.one-decrease-per-round-trip`, `gcc.received-rate-bound`, `gcc.loss-based-estimator`,
`cc.probe-after-drop`, `cc.feedback-stretch-when-stable`, `pacer.queue-overflow` and
`pacer.audio-in-share`.

## LossBasedBweV2

`rtci-interceptor/src/gcc/loss_based_v2.rs` is a reimplementation in Rust, from the algorithm,
of libwebrtc's `modules/congestion_controller/goog_cc/loss_based_bwe_v2.cc` at a222406d (the
revision every behaviour-profile row cites; the file is the same on `main` in 2026-12).
libwebrtc is Copyright The WebRTC project authors, BSD 3-clause; the structure of the algorithm
and every default are taken from that file and attributed in the module's documentation. No code
was copied.

### The model

The path has a *loss-limited bandwidth* `B` and an *inherent loss* `p0`. A packet sent at rate
`r` is lost with probability `p0` when `r <= B` and `p0 + (1 - p0)(r - B)/r` above it
(`GetLossProbability`, line 57). Feedback is cut into observations of at least 250 ms of send
time (`PushBackObservation`, line 1149); the last 15, weighted by `0.9^age`, give the
log-likelihood of any `(B, p0)` (`GetObjective`, line 1034). On each observation the candidates
for `B` (the estimate times 1.02, 1.0 and 0.95, the acknowledged rate, the delay-based estimate
when higher; `GetCandidates`, line 896) each get one Newton step on `p0` (line 1134), and the
most likely, with a small bias towards higher bandwidth while loss is under 20 % (line 1022),
becomes the estimate (`UpdateBandwidthEstimate`, line 189). The result is bounded:

- above by the **instant upper bound** `100 kbit/s / (loss - 0.05)` once the recent average
  loss is over 5 % (line 1097): 2 Mbit/s at 10 %, 667 kbit/s at 20 %, 222 kbit/s at 50 %;
- above by the **delay-based estimate**: the result never exceeds it;
- below by the **acknowledged rate** (line 1112): what the path delivered is not given up.

While loss-limited an increase is held to 1.3 times per 300 ms window and to 1.5 times the
acknowledged rate (1.2 while a hold is in force); a decrease starts a hold of 300 ms, doubled on
each further decrease up to 60 s.

### Constants (all `LossBasedBweV2Config::default()`, libwebrtc's `CreateConfig`, lines 406-586)

| setting (libwebrtc key) | value | | setting (libwebrtc key) | value |
|---|---|---|---|---|
| `BwRampupUpperBoundFactor` | 1.5 | | `ObservationDurationLowerBound` | 250 ms |
| `BwRampupUpperBoundInHoldFactor` | 1.2 | | `ObservationWindowSize` | 15 |
| `BwRampupUpperBoundHoldThreshold` | 1.3 | | `SendingRateSmoothingFactor` | 0 |
| `BwRampupAccelMaxFactor` | 0 (off) | | `InstantUpperBoundTemporalWeightFactor` | 0.9 |
| `CandidateFactors` | 1.02, 1.0, 0.95 | | `InstantUpperBoundBwBalance` | 100 kbit/s |
| `HigherBwBiasFactor` | 0.0002 | | `InstantUpperBoundLossOffset` | 0.05 |
| `HigherLogBwBiasFactor` | 0.02 | | `TemporalWeightFactor` | 0.9 |
| `InherentLossLowerBound` | 0.001 | | `BwBackoffLowerBoundFactor` | 1.0 |
| `LossThresholdOfHighBandwidthPreference` | 0.2 | | `MaxIncreaseFactor` | 1.3 |
| `BandwidthPreferenceSmoothingFactor` | 0.002 | | `DelayedIncreaseWindow` | 300 ms |
| `InherentLossUpperBoundBwBalance` | 100 kbit/s | | `NotIncreaseIfInherentLossLessThanAverageLoss` | true |
| `InherentLossUpperBoundOffset` | 0.05 | | `NotUseAckedRateInAlr` | true |
| `InitialInherentLossEstimate` | 0.01 | | `UseInStartPhase` | true |
| `NewtonIterations` | 1 | | `MinNumObservations` | 3 |
| `NewtonStepSize` | 0.75 | | `LowerBoundByAckedRateFactor` | 1.0 |
| `AckedRateCandidate` | true | | `HoldDurationFactor` | 2.0 |
| `DelayBasedCandidate` | true | | `UseByteLossRate` | true |
| `UpperBoundCandidateInAlr` | false | | `PaddingDuration` | 2 s |
| `BoundBestCandidate` | true | | `MedianSendingRateFactor` | 2.0 |

Hold: `kInitHoldDuration` 300 ms, `kMaxHoldDuration` 60 s (lines 38-39); the floor of the
delayed-increase window `kCongestionControllerMinBitrate` 5 kbit/s
(`modules/remote_bitrate_estimator/include/bwe_defines.h`).

### Divergences from libwebrtc

- Rates are `f64` bits per second, not the integer `DataRate`: a figure can differ by a fraction
  of a bit per second.
- A packet that arrived marked ECN-CE counts as lost, as it does for the rest of rtci's
  congestion control (RFC 8888 section 7, RFC 6679 section 7.3.3). libwebrtc's estimator reads
  only arrival.
- `IncreaseUsingPadding` is reported (`Gcc::loss_based_state`) but generates no padding: rtci's
  probe controller ramps the path up.
- "In ALR" is the sender sending under 0.65 of the target over the last 500 ms
  (`GCC_APPLICATION_LIMITED_SHARE`, libwebrtc's `AlrDetectorConfig::bandwidth_usage_ratio`,
  `alr_detector.h:60`); libwebrtc's detector is a budget with start and stop levels (0.8 / 0.5).
- The acknowledged rate is `Gcc`'s received rate over 500 ms (`RateCalculator`), not
  libwebrtc's Bayesian `AcknowledgedBitrateEstimator`.

### How it is wired, and the default

`Gcc::with_loss_based_estimator(LossBasedEstimator)` (or `with_loss_based_bwe_v2` with a
configuration of the caller's), and in a peer connection
`DefaultInterceptorOptions::gcc_loss_based_estimator`, governed row `gcc.loss-based-estimator`.
With `LossBasedBweV2` the target follows libwebrtc's `SendSideBandwidthEstimation::UpdateEstimate`
(`send_side_bandwidth_estimation.cc:450-456`): until the estimator has its three observations the
draft's controller is the loss-based half; from then on the target is
`min(delay-based, LossBasedBweV2)` (its estimate is itself held at or under the delay-based one,
and it is no bound while it is not loss-limited). Per feedback the acknowledged rate is given
first, then the feedback with the delay-based estimate of the same instant, libwebrtc's order
(`goog_cc_network_control.cc:466, 519`). Receiver reports without per-packet feedback and ECN
counts run the draft's controller either way; it is kept at the target, so a fallback to it starts
from where `LossBasedBweV2` left off. A new path starts the estimator over, as libwebrtc's
`OnRouteChange` does (`send_side_bandwidth_estimation.cc:209-236`).

**Default: `Draft` (draft-ietf-rmcat-gcc-02 section 6); `LossBasedBweV2` in the `Chrome`
profile.** rtci's defaults take the specification's form and carry the browser's as a profile
setting (`docs/behaviour-profiles.md`); section 6 is the specification of GCC's loss-based half,
and `LossBasedBweV2` is libwebrtc's, enabled by default there (`Enabled` defaults to true,
`loss_based_bwe_v2.cc:408`). `StrictRfc` and `Performance` keep `Draft`. The issue's plan makes
`LossBasedBweV2` the default "if it wins": that is decided on the measurements below, and moves
with a ledger row.

## What is measured

### Replays of libwebrtc's own tests (every `cargo test`)

- `rtci-interceptor/src/gcc/loss_based_v2_test.rs`: libwebrtc's
  `loss_based_bwe_v2_test.cc`, replayed with the same configurations and feedback, asserting the
  same outcomes (exact figures to within one bit per second): for instance the TCP-fair cap of
  100 kbit/s at 100 % loss (90 kbit/s / (1 - 0.1)), 660 kbit/s from 600 on a clean observation
  (candidate factor 1.1), the first increase after a back-off being 1.2 times where it fell to,
  the acknowledged rate as the lower bound, 200 kbit/s from the instant upper bound at 10 % loss,
  padding that finds nothing ending after exactly 1 s, a loss spike left out of the average and a
  loss on a send burst counted.
- `rtci-interceptor/tests/goog_cc_scenarios.rs`: libwebrtc's
  `goog_cc_network_control_unittest.cc` scenarios in virtual time, with the bounds that file
  asserts of GoogCC:

  | test | path | libwebrtc's expectation | rtci estimators |
  |---|---|---|---|
  | `updates_target_rate_based_on_link_capacity_*` | 500 kbit/s 25 s, 800 kbit/s 20 s, 100 kbit/s 50 s, 100 then 200 ms each way | 450 ± 100, 750 ± 150, 90 ± 25 kbit/s | `Draft`, `LossBasedBweV2` |
  | `loss_based_control_does_modest_backoff_to_high_loss` | 2 Mbit/s, 10 % random loss, 200 ms, 120 s | above 100 kbit/s | `LossBasedBweV2` (the draft's figure printed) |
  | `no_bandwidth_toggling_under_high_random_loss` | 2 Mbit/s, 20 % random loss, 10 ms | under two dips of 100 kbit/s in any 500 ms | `LossBasedBweV2` |
  | `a_loss_burst_backs_off_and_recovers` | no queue, 50 % loss for 2 s | (no libwebrtc scenario; its unit tests' hold and increase bounds) back off under 0.75, back at 0.9 within 15 s | both back off; `LossBasedBweV2` recovers |

  The sender is paced at the target and never application limited, and `Gcc` alone does not
  probe, so these compare the estimators, not the whole send side.

### The capacity instrument (dispatched)

`capacity-compare.yml` with `loss_cells: true` adds eight cells at the star seeds:
`fl2`, `fl5`, `fl10` (2, 5, 10 % of the caller's datagrams lost at random for 20 s on the open
path: no queue, so no delay signal) and `bl5` (5 % in bursts of 5 datagrams on average, a Gilbert
model), each for the default chain (`paced`: the draft's controller) and the `Chrome` profile
(`chrome`: `LossBasedBweV2`). Read `under` (the target at the end of the loss), `low` and `mean10`
against the 2.5 Mbit/s the path carries: loss that is not congestion should cost little rate, and
the draft's controller holds anywhere between 2 % and 10 % and falls above it. A head with this
change against a base without it compares, on the `chrome` cells, `LossBasedBweV2` with the
draft's controller under otherwise the same profile; the `paced` cells must not move (the default
is unchanged). The cells use only the instrument (`tests/capacity_common`), so a base without
`LossBasedBweV2` builds them.

### RFC 8867 virtual-time suite (`rtci-interceptor/tests/rfc8867_scenarios.rs`, every `cargo test`)

`rtci-interceptor/tests/rfc8867_scenarios.rs` runs all eight core RFC 8867 section 5 scenarios
(§5.1–§5.8) deterministically in virtual time with `Gcc` + `ProbeController`, comparing the
`Rfc` profile (`Draft` loss controller + `Kalman` delay filter) against the `Chrome` profile
(`LossBasedBweV2` + `Trendline` delay filter). Run with:

    cargo test -p rtci-interceptor --test rfc8867_scenarios -- --nocapture

Measured locally (deterministic, bit-identical across runs):

| RFC 8867 Case | Profile | Goodput (kbps) | Utilization | p95 Queue (ms) | Loss | Jain's Fairness |
|---|---|---:|---:|---:|---:|---:|
| §5.1 Variable capacity (single flow) | Draft (Rfc) | 1018 | 80.9% | 86.9 | 0.46% | - |
| §5.1 Variable capacity (single flow) | LossBasedBweV2+Trendline (Chrome) | 998 | 79.3% | 18.7 | 0.45% | - |
| §5.2 Variable capacity (2 flows) | Draft (Rfc) | 2446 | 89.6% | 163.8 | 0.13% | 1.000 |
| §5.2 Variable capacity (2 flows) | LossBasedBweV2+Trendline (Chrome) | 2268 | 83.0% | 38.6 | 0.08% | 0.999 |
| §5.3 Congested feedback link | Draft (Rfc) | 1686 | 84.3% | 0.0 | 0.00% | - |
| §5.3 Congested feedback link | LossBasedBweV2+Trendline (Chrome) | 1801 | 90.0% | 0.0 | 0.00% | - |
| §5.4 Competing flows (same RTT) | Draft (Rfc) | 3410 | 97.4% | 252.9 | 0.04% | 0.966 |
| §5.4 Competing flows (same RTT) | LossBasedBweV2+Trendline (Chrome) | 3355 | 95.8% | 16.4 | 0.00% | 1.000 |
| §5.5 RTT fairness (20 vs 100 ms) | Draft (Rfc) | 1960 | 98.0% | 24.8 | 0.00% | 0.999 |
| §5.5 RTT fairness (20 vs 100 ms) | LossBasedBweV2+Trendline (Chrome) | 1915 | 95.7% | 16.9 | 0.00% | 0.997 |
| §5.6 Media vs long-lived TCP | Draft (Rfc) | 812 | 99.9% | 291.1 | 0.18% | 0.966 |
| §5.6 Media vs long-lived TCP | LossBasedBweV2+Trendline (Chrome) | 282 | 100.0% | 290.0 | 0.00% | 0.660 |
| §5.7 Media pause & resume | Draft (Rfc) | 2446 | 97.8% | 244.3 | 0.00% | 0.950 |
| §5.7 Media pause & resume | LossBasedBweV2+Trendline (Chrome) | 2346 | 93.8% | 16.3 | 0.00% | 0.971 |
| §5.8 Wireless jitter + 2-5% burst loss | Draft (Rfc) | 1715 | 85.8% | 33.3 | 2.76% | - |
| §5.8 Wireless jitter + 2-5% burst loss | LossBasedBweV2+Trendline (Chrome) | 1784 | 89.2% | 3.3 | 3.07% | - |

Key takeaways from the virtual-time comparison:

- **Queueing delay**: `LossBasedBweV2+Trendline` cuts p95 bottleneck queueing delay by 4–15× across
  variable-capacity (§5.1: 18.7 vs 86.9 ms; §5.2: 38.6 vs 163.8 ms), multi-flow (§5.4: 16.4 vs
  252.9 ms), pause/resume (§5.7: 16.3 vs 244.3 ms), and wireless jitter/loss (§5.8: 3.3 vs
  33.3 ms) scenarios while maintaining comparable utilization and near-ideal Jain's fairness.
- **Wireless & congested feedback**: `LossBasedBweV2+Trendline` sustains higher goodput under
  2–5% Gilbert bursty loss with 25 ms jitter (§5.8: 1784 vs 1715 kbps) and under a congested
  reverse feedback path (§5.3: 1801 vs 1686 kbps).
- **Long-lived TCP Cubic (§5.6)**: against a queue-filling Cubic flow (`beta = 0.7`) on a 300 ms
  tail-drop buffer, `Trendline` yields more politely to the standing queue than `Kalman` (282 vs
  812 kbps media share, still well above the 50 kbps floor without starvation).

### Real-network Chromium vs rtci head-to-head (`scripts/test-env/cc-eval/`, dispatched)

`scripts/test-env/cc-eval/run.sh` and `scripts/test-env/cc-eval/eval.mjs` drive real headless
Chromium (libwebrtc GoogCC) against `examples/interop-peer` (`cc-send` scenario, pacing synthetic
VP8 frames to GCC's `target_bitrate()`) across the `open-a` ↔ `open-b` Linux network namespaces
in the cached `rtc-testenv` image (`tc htb` + `netem`, with a built-in Node.js TCP bulk generator
for §5.6). Each of RFC 8867 §5.1, §5.2, §5.3, §5.6, §5.7 and §5.8 runs three symmetric sender
legs (`chromium` → `rtci`, `rtci` `Rfc`/`Draft` → `chromium`, `rtci` `Chrome`/`LossBasedBweV2` →
`chromium`) and writes goodput, utilization, p95 delay, loss, and Jain's fairness to
`results.json` and `results.md`.

Run locally with Docker:

    scripts/test-env/cc-eval/run.sh
    # Optional subset / smoke run:
    CC_EVAL_CASES=5.1,5.8 CC_EVAL_SCALE=0.5 scripts/test-env/cc-eval/run.sh

Or dispatch `.github/workflows/cc-eval.yml` (`workflow_dispatch`) to run on `ubuntu-latest` with
the cached `ghcr.io/brainwires/rtc-testenv` image, publish the Markdown table to
`$GITHUB_STEP_SUMMARY`, and upload the `cc-eval-results` artifact.

Measured on `ubuntu-latest` (CI run `48968085998`, `ghcr.io/brainwires/rtc-testenv:40fcb80b585b`,
duration scale `1x`, full RFC 8867 windows):

| RFC 8867 Case | Sender | Media Goodput (kbps) | Utilization | p95 Delay (ms) | Loss | Jain's Fairness | Notes |
|---|---|---:|---:|---:|---:|---:|---|
| §5.1 Variable capacity (single flow) | Chromium (libwebrtc GoogCC) | 550 | 42.1% | 425.4 | 0.00% | - | |
| §5.1 Variable capacity (single flow) | rtci Draft (Rfc) | 826 | 63.3% | 40.3 | 0.58% | - | |
| §5.1 Variable capacity (single flow) | rtci LossBasedBweV2+Trendline (Chrome) | 820 | 62.8% | 329.9 | 0.71% | - | |
| §5.2 Variable capacity (2 flows) | Chromium (libwebrtc GoogCC) | 1182 | 43.5% | 394.0 | 0.00% | 0.936 | flows 745/437 |
| §5.2 Variable capacity (2 flows) | rtci Draft (Rfc) | 2094 | 77.0% | 213.4 | 0.68% | 0.981 | flows 1191/903 |
| §5.2 Variable capacity (2 flows) | rtci LossBasedBweV2+Trendline (Chrome) | 1998 | 73.5% | 41.8 | 0.21% | 1.000 | flows 1004/994 |
| §5.3 Congested feedback link | Chromium (libwebrtc GoogCC) | 1404 | 70.2% | 389.0 | 0.00% | - | |
| §5.3 Congested feedback link | rtci Draft (Rfc) | 1611 | 80.6% | 16.6 | 0.00% | - | |
| §5.3 Congested feedback link | rtci LossBasedBweV2+Trendline (Chrome) | 1586 | 79.3% | 16.7 | 0.00% | - | |
| §5.6 Media vs long-lived TCP | Chromium (libwebrtc GoogCC) | 167 | 95.4% | 1069.7 | 0.00% | 0.595 | TCP 1741 kbps |
| §5.6 Media vs long-lived TCP | rtci Draft (Rfc) | 855 | 92.8% | 398.7 | 2.53% | 0.994 | TCP 1002 kbps |
| §5.6 Media vs long-lived TCP | rtci LossBasedBweV2+Trendline (Chrome) | 234 | 95.0% | 604.7 | 0.37% | 0.638 | TCP 1665 kbps |
| §5.7 Media pause & resume | Chromium (libwebrtc GoogCC) | 1899 | 76.0% | 1081.4 | 0.00% | 0.638 | flows 1665/234 |
| §5.7 Media pause & resume | rtci Draft (Rfc) | 2218 | 88.7% | 231.1 | 0.44% | 0.979 | flows 945/1273 |
| §5.7 Media pause & resume | rtci LossBasedBweV2+Trendline (Chrome) | 2115 | 84.6% | 12.0 | 0.00% | 1.000 | flows 1056/1059 |
| §5.8 Wireless jitter + 3% burst loss | Chromium (libwebrtc GoogCC) | 1437 | 71.9% | 274.1 | 0.00% | - | |
| §5.8 Wireless jitter + 3% burst loss | rtci Draft (Rfc) | 1474 | 73.7% | 36.0 | 0.04% | - | |
| §5.8 Wireless jitter + 3% burst loss | rtci LossBasedBweV2+Trendline (Chrome) | 934 | 46.7% | 7.9 | 0.03% | - | |

Key findings from the real-network head-to-head run:

- **Variable capacity (§5.1, §5.2) and pause/resume (§5.7)**: both `rtci` profiles track
  stepped bottlenecks faster and more fairly than Chromium's VP8+GoogCC leg (`rtci` Draft: 826 vs
  550 kbps in §5.1, 2094 vs 1182 kbps in §5.2, 2218 vs 1899 kbps in §5.7; `rtci` Chrome
  `LossBasedBweV2+Trendline` achieves 1.000 Jain's fairness in both §5.2 and §5.7 with 12–42 ms
  p95 delay vs 394–1081 ms for Chromium). Note that Chromium's leg encodes real VP8 frames whose
  encoder ramp-up is naturally more conservative than `cc-send`'s immediate synthetic pacing, so
  utilization differences partly reflect encoder-loop vs synthetic-pacer responsiveness.
- **Congested reverse feedback (§5.3)**: both `rtci` profiles sustain ~1.6 Mbps (79–81%
  utilization) with 16.6 ms p95 delay and 0.00% loss, vs 1404 kbps / 389.0 ms p95 for Chromium.
- **TCP coexistence (§5.6)**: `rtci` Draft holds an almost exact 50/50 split against a long-lived
  Linux Cubic bulk flow (855 kbps media / 1002 kbps TCP, Jain's fairness 0.994), whereas
  `LossBasedBweV2+Trendline` mirrors Chromium's polite yield to standing TCP queues (234 kbps vs
  167 kbps for Chromium, both without starvation).
- **Wireless jitter + 3% burst loss (§5.8)**: `rtci` Draft matches/exceeds Chromium (1474 vs
  1437 kbps at 36.0 vs 274.1 ms p95 delay). `LossBasedBweV2+Trendline` is noticeably more
  conservative under 3% non-congestion burst loss (934 kbps, 46.7% utilization, 7.9 ms p95 delay)
  because its loss-based model backs off when sustained burst loss combines with random jitter —
  a concrete tuning opportunity recorded here for future `LossBasedBweV2` parameter work.
