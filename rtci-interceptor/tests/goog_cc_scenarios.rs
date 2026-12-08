//! libwebrtc's GoogCC scenario tests, replayed against `Gcc` in virtual time.
//!
//! Each test names the libwebrtc test it replays
//! (`modules/congestion_controller/goog_cc/goog_cc_network_control_unittest.cc` at a222406d,
//! the revision the behaviour profiles cite) and asserts the outcome libwebrtc's test asserts
//! of GoogCC, the reference this compares rtci with (roadmap #102). libwebrtc runs them through
//! its `Scenario` framework: a video sender, a simulated network node per direction (capacity,
//! one-way delay, random loss, a queue without a limit unless the test sets one). Here the
//! network is the small one below, the sender a paced source at exactly the target (never
//! application limited; libwebrtc's encoder is), and feedback goes back per packet every
//! 100 ms over the return delay, as transport-wide feedback does. GoogCC probes; `Gcc` alone
//! does not (the probe controller is the interceptor's), so a ramp-up here is the estimator's
//! own and no faster than libwebrtc's.
//!
//! The estimator runs in both loss-based forms where the test is about the delay-based half
//! (draft-ietf-rmcat-gcc-02 section 6's controller, rtci's default, and `LossBasedBweV2`,
//! libwebrtc's and the `Chrome` profile's), and as `LossBasedBweV2` where the test is about
//! loss, libwebrtc's form; the draft's figure is printed beside it. Nothing here asserts a
//! figure libwebrtc's tests do not: a scenario that rtci does not meet is a finding, recorded
//! in docs/congestion-control.md and docs/performance.md, not a loosened bound.
//!
//! Deterministic: no clock (the epoch is the only `Instant::now()`, and only differences from
//! it are used), loss from a seeded generator.

use rtci_interceptor::{BandwidthEstimator, Gcc, LossBasedEstimator, PacketReport};
use rtcp::transport_feedbacks::cc_feedback_report::Ecn;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const PACKET_BYTES: usize = 1_200;
const PACKET_BITS: f64 = (PACKET_BYTES * 8) as f64;
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(100);
const STEP: Duration = Duration::from_millis(1);
const SSRC: u32 = 0x6cc0_0102;

fn kbps(rate: f64) -> f64 {
    rate * 1000.0
}

/// SplitMix64: a deterministic generator for the loss.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// True with probability `share`.
    fn chance(&mut self, share: f64) -> bool {
        ((self.next_u64() >> 11) as f64 / (1u64 << 53) as f64) < share
    }
}

/// One direction of the network: libwebrtc's `NetworkSimulationConfig` reduced to what the
/// replayed tests set.
#[derive(Clone, Copy, Debug)]
struct Link {
    /// Bits per second; `None` for no limit.
    capacity: Option<f64>,
    /// One-way delay before any queueing.
    delay: Duration,
    /// Share of the packets lost at random, before the queue.
    loss: f64,
    /// The most queueing delay the bottleneck holds before it drops (libwebrtc's default queue
    /// has no limit; a long one stands for it).
    queue_limit: Duration,
}

impl Link {
    fn new(capacity_kbps: Option<f64>, delay_ms: u64) -> Self {
        Self {
            capacity: capacity_kbps.map(kbps),
            delay: Duration::from_millis(delay_ms),
            loss: 0.0,
            queue_limit: Duration::from_secs(60),
        }
    }

    fn with_loss(mut self, loss: f64) -> Self {
        self.loss = loss;
        self
    }
}

#[derive(Clone, Copy)]
enum Fate {
    /// Arrives at this instant.
    Arrives(Instant),
    /// Lost; the receiver can tell once a later packet would have arrived, taken as this instant.
    Lost(Instant),
}

impl Fate {
    fn known_at(&self) -> Instant {
        match *self {
            Fate::Arrives(at) | Fate::Lost(at) => at,
        }
    }
}

/// A sender paced at `Gcc`'s target, one forward link, per-packet feedback every 100 ms over a
/// return delay.
struct Call {
    epoch: Instant,
    now: Instant,
    gcc: Gcc,
    forward: Link,
    return_delay: Duration,
    rng: Rng,
    /// When the bottleneck has served everything given to it so far.
    link_free_at: Instant,
    budget_bits: f64,
    next_id: u64,
    sent: BTreeMap<u64, (Instant, Fate)>,
    next_to_report: u64,
    last_feedback: Instant,
    in_flight_feedback: VecDeque<(Instant, Vec<PacketReport>)>,
    /// The target every 50 ms: (elapsed, bits per second).
    trace: Vec<(Duration, f64)>,
}

impl Call {
    /// libwebrtc's `transport.rates`: start, min, max in kbit/s.
    fn new(
        loss_based: LossBasedEstimator,
        rates_kbps: (f64, f64, f64),
        forward: Link,
        return_delay_ms: u64,
        seed: u64,
    ) -> Self {
        let (start, min, max) = rates_kbps;
        let epoch = Instant::now();
        Self {
            epoch,
            now: epoch,
            gcc: Gcc::new(kbps(start), kbps(min), kbps(max)).with_loss_based_estimator(loss_based),
            forward,
            return_delay: Duration::from_millis(return_delay_ms),
            rng: Rng(seed),
            link_free_at: epoch,
            budget_bits: 0.0,
            next_id: 0,
            sent: BTreeMap::new(),
            next_to_report: 0,
            last_feedback: epoch,
            in_flight_feedback: VecDeque::new(),
            trace: Vec::new(),
        }
    }

    fn elapsed(&self) -> Duration {
        self.now.duration_since(self.epoch)
    }

    fn target(&self) -> f64 {
        self.gcc.target_bitrate()
    }

    /// The mean target over the last `window`.
    fn mean_target(&self, window: Duration) -> f64 {
        let since = self.elapsed().saturating_sub(window);
        let samples: Vec<f64> = self
            .trace
            .iter()
            .filter(|(at, _)| *at > since)
            .map(|(_, rate)| *rate)
            .collect();
        samples.iter().sum::<f64>() / samples.len().max(1) as f64
    }

    /// The lowest target since `since`.
    fn min_target_since(&self, since: Duration) -> f64 {
        self.trace
            .iter()
            .filter(|(at, _)| *at >= since)
            .map(|(_, rate)| *rate)
            .fold(f64::INFINITY, f64::min)
    }

    /// The first instant at or after `since` the target was at least `rate`.
    fn first_at_least(&self, since: Duration, rate: f64) -> Option<Duration> {
        self.trace
            .iter()
            .find(|(at, target)| *at >= since && *target >= rate)
            .map(|(at, _)| *at - since)
    }

    fn send(&mut self) {
        let now = self.now;
        let id = self.next_id;
        self.next_id += 1;
        self.gcc.on_packet_sent(now, PACKET_BYTES);
        let link = self.forward;
        let fate = if self.rng.chance(link.loss) {
            Fate::Lost(now + link.delay)
        } else {
            match link.capacity {
                None => Fate::Arrives(now + link.delay),
                Some(capacity) => {
                    let start = self.link_free_at.max(now);
                    if start.duration_since(now) > link.queue_limit {
                        Fate::Lost(now + link.delay)
                    } else {
                        self.link_free_at = start + Duration::from_secs_f64(PACKET_BITS / capacity);
                        Fate::Arrives(self.link_free_at + link.delay)
                    }
                }
            }
        };
        self.sent.insert(id, (now, fate));
    }

    /// What the receiver can report at `now`: the run of packets from the last one reported
    /// whose fate it knows.
    fn feedback(&mut self) -> Vec<PacketReport> {
        let mut reports = Vec::new();
        while let Some(&(departure, fate)) = self.sent.get(&self.next_to_report)
            && fate.known_at() <= self.now
        {
            let id = self.next_to_report;
            self.sent.remove(&id);
            self.next_to_report += 1;
            let arrival = match fate {
                Fate::Arrives(at) => Some(at.duration_since(self.epoch)),
                Fate::Lost(_) => None,
            };
            reports.push(PacketReport {
                ssrc: SSRC,
                id,
                rtp_sequence_number: id as u16,
                is_twcc: true,
                twcc_sequence_number: id as u16,
                size: PACKET_BYTES,
                arrived: arrival.is_some(),
                departure,
                arrival,
                ecn: Ecn::default(),
            });
        }
        reports
    }

    fn step(&mut self) {
        self.now += STEP;
        let now = self.now;

        // A pacer at the target, allowed two packets of burst.
        self.budget_bits =
            (self.budget_bits + self.target() * STEP.as_secs_f64()).min(2.0 * PACKET_BITS);
        while self.budget_bits >= PACKET_BITS {
            self.budget_bits -= PACKET_BITS;
            self.send();
        }

        if now.duration_since(self.last_feedback) >= FEEDBACK_INTERVAL {
            self.last_feedback = now;
            let reports = self.feedback();
            if !reports.is_empty() {
                self.in_flight_feedback
                    .push_back((now + self.return_delay, reports));
            }
        }
        while self
            .in_flight_feedback
            .front()
            .is_some_and(|(at, _)| *at <= now)
        {
            let (_, reports) = self.in_flight_feedback.pop_front().expect("checked");
            if let Some(newest) = reports.last() {
                self.gcc
                    .on_round_trip_time(now, now.duration_since(newest.departure));
            }
            self.gcc.on_reports(now, &reports);
        }
        if self.gcc.poll_timeout().is_some_and(|at| at <= now) {
            self.gcc.handle_timeout(now);
        }
        if self.elapsed().as_millis().is_multiple_of(50) {
            self.trace.push((self.elapsed(), self.target()));
        }
    }

    fn run_for(&mut self, duration: Duration) {
        let until = self.now + duration;
        while self.now < until {
            self.step();
        }
    }
}

fn trace_kbps(call: &Call) -> Vec<u64> {
    call.trace
        .iter()
        .step_by(20)
        .map(|(_, rate)| (*rate / 1000.0).round() as u64)
        .collect()
}

#[track_caller]
fn assert_near(call: &Call, what: &str, actual: f64, expected_kbps: f64, tolerance_kbps: f64) {
    assert!(
        (actual - kbps(expected_kbps)).abs() <= kbps(tolerance_kbps),
        "{what}: {:.0} kbit/s, libwebrtc's test expects {expected_kbps} ± {tolerance_kbps}; \
         target once a second (kbit/s): {:?}",
        actual / 1000.0,
        trace_kbps(call)
    );
}

/// `GoogCcScenario.UpdatesTargetRateBasedOnLinkCapacity` (lines 160-209, 688-690): rates 10 to
/// 1500 kbit/s from 300; 500 kbit/s and 100 ms each way for 25 s, the target 450 ± 100 kbit/s;
/// 800 kbit/s for 20 s, 750 ± 150; 100 kbit/s and 200 ms each way for 50 s, 90 ± 25. libwebrtc
/// reads the target at the end of each phase; here it is the mean of that phase's last second,
/// the same estimate with the sawtooth's phase taken out.
fn updates_target_rate_based_on_link_capacity(loss_based: LossBasedEstimator) {
    let mut call = Call::new(
        loss_based,
        (300.0, 10.0, 1500.0),
        Link::new(Some(500.0), 100),
        100,
        1,
    );
    call.run_for(Duration::from_secs(25));
    let first = call.mean_target(Duration::from_secs(1));
    assert_near(&call, "500 kbit/s link", first, 450.0, 100.0);

    call.forward = Link::new(Some(800.0), 100);
    call.run_for(Duration::from_secs(20));
    let second = call.mean_target(Duration::from_secs(1));
    assert_near(&call, "800 kbit/s link", second, 750.0, 150.0);

    call.forward = Link::new(Some(100.0), 200);
    call.return_delay = Duration::from_millis(200);
    call.run_for(Duration::from_secs(50));
    let third = call.mean_target(Duration::from_secs(1));
    assert_near(&call, "100 kbit/s link, 200 ms", third, 90.0, 25.0);
}

#[test]
fn updates_target_rate_based_on_link_capacity_draft() {
    updates_target_rate_based_on_link_capacity(LossBasedEstimator::Draft);
}

#[test]
fn updates_target_rate_based_on_link_capacity_loss_based_bwe_v2() {
    updates_target_rate_based_on_link_capacity(LossBasedEstimator::LossBasedBweV2);
}

/// `GoogCcScenario.LossBasedControlDoesModestBackoffToHighLoss` (lines 692-710): a 2 Mbit/s link
/// losing 10 % of the packets at random, 200 ms each way, rates 10 to 1500 kbit/s from 300; after
/// 120 s the target is above 100 kbit/s. Random loss with no queue: the delay-based half sees
/// nothing, the loss-based half decides alone.
#[test]
fn loss_based_control_does_modest_backoff_to_high_loss() {
    let run = |loss_based| {
        let mut call = Call::new(
            loss_based,
            (300.0, 10.0, 1500.0),
            Link::new(Some(2000.0), 200).with_loss(0.10),
            200,
            2,
        );
        call.run_for(Duration::from_secs(120));
        let target = call.target();
        (target, call)
    };
    let (draft, _) = run(LossBasedEstimator::Draft);
    let (v2, call) = run(LossBasedEstimator::LossBasedBweV2);
    eprintln!(
        "10 % random loss, 120 s: LossBasedBweV2 {:.0} kbit/s, draft {:.0} kbit/s",
        v2 / 1000.0,
        draft / 1000.0
    );
    assert!(
        v2 > kbps(100.0),
        "LossBasedBweV2 at {:.0} kbit/s after 120 s of 10 % loss (draft: {:.0}); \
         target once a second (kbit/s): {:?}",
        v2 / 1000.0,
        draft / 1000.0,
        trace_kbps(&call)
    );
}

/// `GoogCcScenario.NoBandwidthTogglingInLossControlTrial` (lines 917-949): a 2 Mbit/s link losing
/// 20 % at random, 10 ms one way, no return delay, from 300 kbit/s; after 250 ms, sampled every
/// 50 ms for 2 s, no 500 ms window holds two dips of more than 100 kbit/s below its first sample
/// (`CountBandwidthDips`). libwebrtc's test runs its loss-based control trial; the loss-based
/// estimator here is the one libwebrtc runs by default.
#[test]
fn no_bandwidth_toggling_under_high_random_loss() {
    let mut call = Call::new(
        LossBasedEstimator::LossBasedBweV2,
        (300.0, 30.0, 2500.0),
        Link::new(Some(2000.0), 10).with_loss(0.20),
        0,
        3,
    );
    call.run_for(Duration::from_millis(250));
    let mut history: VecDeque<f64> = VecDeque::new();
    let step = Duration::from_millis(50);
    let window = 10;
    for _ in 0..40 {
        call.run_for(step);
        if history.len() >= window {
            history.pop_front();
        }
        history.push_back(call.target());
        let dips = count_bandwidth_dips(&history, kbps(100.0));
        assert!(
            dips < 2,
            "{dips} dips in 500 ms at {:?}: {:?} kbit/s",
            call.elapsed(),
            history.iter().map(|rate| rate / 1000.0).collect::<Vec<_>>()
        );
    }
}

/// libwebrtc's `CountBandwidthDips` (lines 51-73).
fn count_bandwidth_dips(history: &VecDeque<f64>, threshold: f64) -> usize {
    let mut rates = history.iter().copied();
    match rates.next() {
        Some(first) => dips_after(first, rates, threshold),
        None => 0,
    }
}

fn dips_after(first: f64, rest: impl Iterator<Item = f64>, threshold: f64) -> usize {
    let mut dips = 0;
    let mut high = true;
    for rate in rest {
        if rate + threshold < first && high {
            dips += 1;
            high = false;
        } else if rate == first {
            high = true;
        } else if rate > first {
            high = false;
        }
    }
    dips
}

/// A burst of loss on a path without a queue: half of the packets lost for 2 s, then none.
/// Both loss-based halves back off below three quarters of the rate before the burst within
/// the burst; `LossBasedBweV2` is back at 0.9 of it within 15 s of the burst's end (its hold,
/// 300 ms doubling, and its increase of at most 1.3 times per 300 ms and 1.5 times the
/// acknowledged rate: `loss_based_bwe_v2_test.cc` `IncreaseByHoldFactorAfterLossBasedBweBacksOff`,
/// `KeepIncreasingEstimateAfterDelayedIncreaseWindow`). libwebrtc's scenario tests have no
/// burst case; the bounds are the ones its unit tests imply, the draft's recovery is printed.
#[test]
fn a_loss_burst_backs_off_and_recovers() {
    let run = |loss_based| {
        let mut call = Call::new(
            loss_based,
            (1000.0, 30.0, 1500.0),
            Link::new(None, 20),
            20,
            4,
        );
        call.run_for(Duration::from_secs(15));
        let before = call.target();
        let burst_at = call.elapsed();
        call.forward = Link::new(None, 20).with_loss(0.5);
        call.run_for(Duration::from_secs(2));
        let during = call.min_target_since(burst_at);
        let clean_at = call.elapsed();
        call.forward = Link::new(None, 20);
        call.run_for(Duration::from_secs(20));
        let recovered = call.first_at_least(clean_at, 0.9 * before);
        (before, during, recovered, call)
    };
    let (draft_before, draft_during, draft_recovered, draft) = run(LossBasedEstimator::Draft);
    let (before, during, recovered, v2) = run(LossBasedEstimator::LossBasedBweV2);
    eprintln!(
        "50 % loss for 2 s: LossBasedBweV2 {:.0} -> {:.0} kbit/s, back in {recovered:?}; \
         draft {:.0} -> {:.0}, back in {draft_recovered:?}",
        before / 1000.0,
        during / 1000.0,
        draft_before / 1000.0,
        draft_during / 1000.0,
    );
    assert!(
        before >= kbps(1400.0) && draft_before >= kbps(1400.0),
        "both reach the 1500 kbit/s ceiling on a clean path first: {before} {draft_before}"
    );
    assert!(
        draft_during < 0.75 * draft_before,
        "the draft's controller backs off in the burst: {:?}",
        trace_kbps(&draft)
    );
    assert!(
        during < 0.75 * before,
        "LossBasedBweV2 backs off in the burst: {:?}",
        trace_kbps(&v2)
    );
    assert!(
        recovered.is_some_and(|after| after <= Duration::from_secs(15)),
        "LossBasedBweV2 back at 0.9 of {:.0} kbit/s in {recovered:?}: {:?}",
        before / 1000.0,
        trace_kbps(&v2)
    );
}

/// The same scenario twice gives the same trajectory.
#[test]
fn a_scenario_is_deterministic() {
    let run = || {
        let mut call = Call::new(
            LossBasedEstimator::LossBasedBweV2,
            (300.0, 10.0, 1500.0),
            Link::new(Some(1000.0), 50).with_loss(0.05),
            50,
            5,
        );
        call.run_for(Duration::from_secs(20));
        call.trace
            .iter()
            .map(|(at, rate)| (*at, rate.to_bits()))
            .collect::<Vec<_>>()
    };
    assert_eq!(run(), run());
}
