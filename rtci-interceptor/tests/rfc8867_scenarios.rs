//! RFC 8867 (Test Cases for Evaluating RMCAT Proposals) virtual-time benchmark suite.
//!
//! Covers RFC 8867 section 5 test cases §5.1–§5.8 deterministically in virtual time, comparing
//! rtci's two congestion-control profiles side by side:
//!
//! - `Draft` (`BehaviourProfile::Rfc`): draft-ietf-rmcat-gcc-02 Kalman delay filter + section 6
//!   loss controller (`LossBasedEstimator::Draft`), `ThresholdTimeBase::Arrival`,
//!   `one_decrease_per_round_trip = false`.
//! - `LossBasedBweV2` (`BehaviourProfile::Chrome`): libwebrtc-style `Trendline` delay filter +
//!   `LossBasedBweV2`, `ThresholdTimeBase::ArrivalCapped`, `one_decrease_per_round_trip = true`.
//!
//! Both profiles run the production `Gcc` estimator with `ProbeController` bandwidth probing over
//! a deterministic 1 ms-step discrete-event network simulator (no wall clock except a single
//! origin epoch, seeded SplitMix64 RNG).
//!
//! Run with `--nocapture` to print the structured Markdown summary table.

use rtci_interceptor::{
    BandwidthEstimator, DelayEstimator, Gcc, LossBasedEstimator, PacketReport, ProbeController,
    ThresholdTimeBase, probe_estimate,
};
use rtcp::transport_feedbacks::cc_feedback_report::Ecn;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const PACKET_BYTES: usize = 1_200;
const PACKET_BITS: f64 = (PACKET_BYTES * 8) as f64;
const FEEDBACK_PACKET_BITS: f64 = 120.0 * 8.0;
const STEP: Duration = Duration::from_millis(1);
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(100);
const MIN_BITRATE_BPS: f64 = 50_000.0;
const MAX_BITRATE_BPS: f64 = 5_000_000.0;
const INITIAL_BITRATE_BPS: f64 = 300_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    /// `BehaviourProfile::Rfc` (`Draft` loss controller + `Kalman` delay filter).
    Draft,
    /// `BehaviourProfile::Chrome` (`LossBasedBweV2` + `Trendline` delay filter).
    LossBasedBweV2,
}

impl Profile {
    const ALL: [Self; 2] = [Self::Draft, Self::LossBasedBweV2];

    fn label(self) -> &'static str {
        match self {
            Self::Draft => "Draft (Rfc)",
            Self::LossBasedBweV2 => "LossBasedBweV2+Trendline (Chrome)",
        }
    }

    fn build_gcc(self, initial: f64, min: f64, max: f64) -> Gcc {
        match self {
            Self::Draft => Gcc::new(initial, min, max)
                .with_loss_based_estimator(LossBasedEstimator::Draft)
                .with_delay_estimator(DelayEstimator::Kalman)
                .with_threshold_time_base(ThresholdTimeBase::Arrival)
                .with_one_decrease_per_round_trip(false),
            Self::LossBasedBweV2 => Gcc::new(initial, min, max)
                .with_loss_based_estimator(LossBasedEstimator::LossBasedBweV2)
                .with_delay_estimator(DelayEstimator::Trendline)
                .with_threshold_time_base(ThresholdTimeBase::ArrivalCapped)
                .with_one_decrease_per_round_trip(true),
        }
    }
}

/// Deterministic SplitMix64 RNG.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Two-state Gilbert-Elliott bursty loss model.
#[derive(Clone, Copy)]
struct BurstLoss {
    /// Probability of transitioning from good to bad state per packet.
    to_bad: f64,
    /// Probability of transitioning from bad to good state per packet.
    to_good: f64,
    bad: bool,
}

impl BurstLoss {
    fn new(loss_rate: f64, mean_burst: f64) -> Self {
        let p = loss_rate.clamp(0.0, 0.99);
        if p == 0.0 {
            return Self {
                to_bad: 0.0,
                to_good: 1.0,
                bad: false,
            };
        }
        let to_good = (1.0 / mean_burst.max(1.0)).clamp(0.01, 1.0);
        let to_bad = (to_good * p / (1.0 - p)).clamp(0.0, 1.0);
        Self {
            to_bad,
            to_good,
            bad: false,
        }
    }

    fn lose(&mut self, rng: &mut Rng) -> bool {
        if self.to_bad == 0.0 {
            return false;
        }
        let u = rng.unit();
        self.bad = if self.bad {
            u >= self.to_good
        } else {
            u < self.to_bad
        };
        self.bad
    }
}

/// Time-varying impairment window for wireless/cellular scenarios (§5.8).
#[derive(Clone, Copy)]
struct LossWindow {
    from: Duration,
    until: Duration,
}

/// Shared FIFO tail-drop bottleneck link.
struct Bottleneck {
    /// Piecewise-constant capacity schedule: `(from, bits_per_second)`.
    capacity: Vec<(Duration, f64)>,
    /// Queue depth limit in seconds at the current capacity.
    queue_limit_s: f64,
    /// When the link finishes transmitting all queued packets.
    free_at: Duration,
    /// Maximum scheduling jitter added after queueing (in-order).
    jitter: Duration,
    /// Last arrival timestamp per flow (to keep packets in order under jitter).
    last_arrival_by_flow: BTreeMap<usize, Duration>,
    /// Base Gilbert bursty loss state.
    base_loss: BurstLoss,
    /// Optional elevated loss windows (e.g. cellular fade bursts).
    loss_windows: Vec<(LossWindow, BurstLoss)>,
    rng: Rng,
    /// Recorded queueing delays: `(offered_at, queue_delay)`.
    delays: Vec<(Duration, Duration)>,
}

impl Bottleneck {
    fn new(capacity_bps: f64, queue_limit_s: f64, seed: u64) -> Self {
        Self {
            capacity: vec![(Duration::ZERO, capacity_bps)],
            queue_limit_s,
            free_at: Duration::ZERO,
            jitter: Duration::ZERO,
            last_arrival_by_flow: BTreeMap::new(),
            base_loss: BurstLoss::new(0.0, 1.0),
            loss_windows: Vec::new(),
            rng: Rng(seed),
            delays: Vec::new(),
        }
    }

    fn with_capacity_from(mut self, from: Duration, capacity_bps: f64) -> Self {
        self.capacity.push((from, capacity_bps));
        self
    }

    fn with_jitter(mut self, jitter: Duration) -> Self {
        self.jitter = jitter;
        self
    }

    fn with_burst_loss(mut self, loss_rate: f64, mean_burst: f64) -> Self {
        self.base_loss = BurstLoss::new(loss_rate, mean_burst);
        self
    }

    fn with_loss_window(
        mut self,
        from: Duration,
        until: Duration,
        loss_rate: f64,
        mean_burst: f64,
    ) -> Self {
        let w = LossWindow { from, until };
        self.loss_windows
            .push((w, BurstLoss::new(loss_rate, mean_burst)));
        self
    }

    fn capacity_at(&self, at: Duration) -> f64 {
        self.capacity
            .iter()
            .rev()
            .find(|(from, _)| *from <= at)
            .map_or(self.capacity[0].1, |(_, c)| *c)
    }

    /// Time-weighted mean capacity over `from..until`.
    fn mean_capacity(&self, from: Duration, until: Duration) -> f64 {
        if until <= from {
            return self.capacity_at(from);
        }
        let mut total_bits = 0.0;
        let mut cursor = from;
        while cursor < until {
            let next_change = self
                .capacity
                .iter()
                .map(|(t, _)| *t)
                .find(|t| *t > cursor && *t < until)
                .unwrap_or(until);
            total_bits += self.capacity_at(cursor) * (next_change - cursor).as_secs_f64();
            cursor = next_change;
        }
        total_bits / (until - from).as_secs_f64()
    }

    /// Offer a packet to the bottleneck; returns arrival time at receiver (including `one_way_prop`)
    /// or `None` if dropped by tail-drop or random/burst loss.
    fn offer(
        &mut self,
        flow_id: usize,
        now: Duration,
        bits: f64,
        one_way_prop: Duration,
        record_delay: bool,
    ) -> Option<Duration> {
        // Check bursty/random channel loss first.
        let mut channel_lost = false;
        let mut matched_window = false;
        for (w, model) in &mut self.loss_windows {
            if (w.from..w.until).contains(&now) {
                matched_window = true;
                channel_lost = model.lose(&mut self.rng);
                break;
            }
        }
        if !matched_window {
            channel_lost = self.base_loss.lose(&mut self.rng);
        }
        if channel_lost {
            return None;
        }

        let capacity = self.capacity_at(now);
        let waiting_s = self.free_at.saturating_sub(now).as_secs_f64();
        let tx_s = bits / capacity;
        if waiting_s + tx_s > self.queue_limit_s {
            return None;
        }
        if record_delay {
            self.delays
                .push((now, Duration::from_secs_f64(waiting_s.max(0.0))));
        }
        self.free_at = self.free_at.max(now) + Duration::from_secs_f64(tx_s);
        let mut arrival = self.free_at + one_way_prop;
        if !self.jitter.is_zero() {
            arrival += self.jitter.mul_f64(self.rng.unit());
        }
        let last = self
            .last_arrival_by_flow
            .entry(flow_id)
            .or_insert(Duration::ZERO);
        *last = (*last).max(arrival);
        Some(*last)
    }

    /// Mean and 95th-percentile queueing delay (ms) of packets offered in `from..until`.
    fn queueing_delay_ms(&self, from: Duration, until: Duration) -> (f64, f64) {
        let mut delays: Vec<f64> = self
            .delays
            .iter()
            .filter(|(at, _)| (from..until).contains(at))
            .map(|(_, d)| d.as_secs_f64() * 1_000.0)
            .collect();
        if delays.is_empty() {
            return (0.0, 0.0);
        }
        delays.sort_by(|a, b| a.total_cmp(b));
        let mean = delays.iter().sum::<f64>() / delays.len() as f64;
        let p95 = delays[(delays.len() * 95 / 100).min(delays.len() - 1)];
        (mean, p95)
    }
}

/// Optional constrained reverse path for congested feedback (§5.3).
struct ReverseLink {
    capacity_bps: f64,
    queue_limit_s: f64,
    free_at: Duration,
    cross_rate_bps: f64,
    next_cross: Duration,
}

impl ReverseLink {
    fn new(capacity_bps: f64, queue_limit_s: f64, cross_rate_bps: f64) -> Self {
        Self {
            capacity_bps,
            queue_limit_s,
            free_at: Duration::ZERO,
            cross_rate_bps,
            next_cross: Duration::ZERO,
        }
    }

    fn step_cross_traffic(&mut self, now: Duration) {
        if self.cross_rate_bps <= 0.0 {
            return;
        }
        const CROSS_BITS: f64 = 400.0 * 8.0;
        while self.next_cross <= now {
            let at = self.next_cross;
            self.next_cross += Duration::from_secs_f64(CROSS_BITS / self.cross_rate_bps);
            let waiting = self.free_at.saturating_sub(at).as_secs_f64();
            let tx = CROSS_BITS / self.capacity_bps;
            if waiting + tx <= self.queue_limit_s {
                self.free_at = self.free_at.max(at) + Duration::from_secs_f64(tx);
            }
        }
    }

    /// Offer a feedback packet at `now`; returns arrival time at sender (including `return_prop`)
    /// or `None` if dropped by the reverse queue.
    fn offer_feedback(&mut self, now: Duration, return_prop: Duration) -> Option<Duration> {
        let waiting = self.free_at.saturating_sub(now).as_secs_f64();
        let tx = FEEDBACK_PACKET_BITS / self.capacity_bps;
        if waiting + tx > self.queue_limit_s {
            return None;
        }
        self.free_at = self.free_at.max(now) + Duration::from_secs_f64(tx);
        Some(self.free_at + return_prop)
    }
}

/// Per-100ms binned goodput and sent/lost packet counters.
#[derive(Default)]
struct FlowStats {
    goodput_bins: Vec<f64>,
    sent_bins: Vec<u64>,
    lost_bins: Vec<u64>,
}

impl FlowStats {
    fn record_sent(&mut self, at: Duration, lost: bool) {
        let bin = (at.as_millis() / 100) as usize;
        if self.sent_bins.len() <= bin {
            self.sent_bins.resize(bin + 1, 0);
            self.lost_bins.resize(bin + 1, 0);
        }
        self.sent_bins[bin] += 1;
        if lost {
            self.lost_bins[bin] += 1;
        }
    }

    fn record_goodput(&mut self, at: Duration, bits: f64) {
        let bin = (at.as_millis() / 100) as usize;
        if self.goodput_bins.len() <= bin {
            self.goodput_bins.resize(bin + 1, 0.0);
        }
        self.goodput_bins[bin] += bits;
    }

    fn goodput_bps(&self, from: Duration, until: Duration) -> f64 {
        if until <= from {
            return 0.0;
        }
        let a = (from.as_millis() / 100) as usize;
        let b = (until.as_millis() / 100) as usize;
        let bits: f64 = (a..b)
            .filter_map(|i| self.goodput_bins.get(i))
            .copied()
            .sum();
        bits / (until - from).as_secs_f64()
    }

    fn loss_counts(&self, from: Duration, until: Duration) -> (u64, u64) {
        let a = (from.as_millis() / 100) as usize;
        let b = (until.as_millis() / 100) as usize;
        let sent: u64 = (a..b).filter_map(|i| self.sent_bins.get(i)).copied().sum();
        let lost: u64 = (a..b).filter_map(|i| self.lost_bins.get(i)).copied().sum();
        (sent, lost)
    }
}

struct InFlight {
    sent: Duration,
    due: Duration,
    arrived: bool,
}

struct GccFlow {
    id: usize,
    gcc: Gcc,
    start: Duration,
    one_way_prop: Duration,
    pauses: Vec<(Duration, Duration)>,
    next_send: Duration,
    sequence: u64,
    in_flight: BTreeMap<u64, InFlight>,
    next_feedback: Duration,
    returning: VecDeque<(Duration, Vec<PacketReport>)>,
    stats: FlowStats,
    targets: Vec<(Duration, f64)>,
    probing: ProbeController,
    probe_sending: Option<(u32, f64, usize, Duration)>,
    probe_packets: BTreeMap<u64, u32>,
    probe_reports: BTreeMap<u32, (usize, Vec<PacketReport>)>,
    recently_sent: VecDeque<Duration>,
}

impl GccFlow {
    fn new(id: usize, profile: Profile, start: Duration, one_way_prop: Duration) -> Self {
        Self {
            id,
            gcc: profile.build_gcc(INITIAL_BITRATE_BPS, MIN_BITRATE_BPS, MAX_BITRATE_BPS),
            start,
            one_way_prop,
            pauses: Vec::new(),
            next_send: start,
            sequence: 0,
            in_flight: BTreeMap::new(),
            next_feedback: start + FEEDBACK_INTERVAL,
            returning: VecDeque::new(),
            stats: FlowStats::default(),
            targets: Vec::new(),
            probing: ProbeController::new(INITIAL_BITRATE_BPS, MAX_BITRATE_BPS),
            probe_sending: None,
            probe_packets: BTreeMap::new(),
            probe_reports: BTreeMap::new(),
            recently_sent: VecDeque::new(),
        }
    }

    fn with_pause(mut self, from: Duration, until: Duration) -> Self {
        self.pauses.push((from, until));
        self
    }

    fn is_paused(&self, at: Duration) -> bool {
        self.pauses
            .iter()
            .any(|(from, until)| (*from..*until).contains(&at))
    }

    fn offer_packet(
        &mut self,
        epoch: Instant,
        at: Duration,
        path: &mut Bottleneck,
        is_probe: bool,
    ) -> u64 {
        let seq = self.sequence;
        self.sequence += 1;
        self.gcc.on_packet_sent(epoch + at, PACKET_BYTES);
        let (due, arrived) =
            match path.offer(self.id, at, PACKET_BITS, self.one_way_prop, !is_probe) {
                Some(arrival) => (arrival, true),
                None => (at + self.one_way_prop, false),
            };
        if !is_probe {
            self.stats.record_sent(at, !arrived);
        }
        self.in_flight.insert(
            seq,
            InFlight {
                sent: at,
                due,
                arrived,
            },
        );
        seq
    }

    fn step_probing(&mut self, epoch: Instant, now: Duration, path: &mut Bottleneck) {
        while self
            .recently_sent
            .front()
            .is_some_and(|t| now.saturating_sub(*t) > Duration::from_secs(1))
        {
            self.recently_sent.pop_front();
        }
        let sending = self.recently_sent.len() as f64 * PACKET_BITS;
        let target = self.gcc.target_bitrate();
        let media_flowing = !self.recently_sent.is_empty();
        if self.probe_sending.is_none()
            && !self.is_paused(now)
            && let Some(req) = self
                .probing
                .poll(epoch + now, target, sending, media_flowing)
        {
            let packets = req.octets.div_ceil(PACKET_BYTES).max(5);
            self.probe_reports
                .insert(req.cluster, (packets, Vec::new()));
            self.probe_sending = Some((req.cluster, req.bits_per_second, packets, now));
        }
        while let Some((cluster, rate, left, at)) = self.probe_sending
            && at <= now
        {
            let seq = self.offer_packet(epoch, at, path, true);
            self.probe_packets.insert(seq, cluster);
            self.probe_sending = (left > 1).then(|| {
                (
                    cluster,
                    rate,
                    left - 1,
                    at + Duration::from_secs_f64(PACKET_BITS / rate),
                )
            });
        }
    }

    fn deliver_probe_results(&mut self, epoch: Instant, now: Duration) {
        let complete: Vec<u32> = self
            .probe_reports
            .iter()
            .filter(|(_, (packets, reports))| reports.len() >= *packets)
            .map(|(cluster, _)| *cluster)
            .collect();
        for cluster in complete {
            let (_, reports) = self.probe_reports.remove(&cluster).expect("complete");
            if let Some(estimate) = probe_estimate(&reports)
                && let Some(estimate) = self.probing.on_result(cluster, estimate)
            {
                self.gcc.on_probe_result(epoch + now, estimate);
            }
        }
    }

    fn step(
        &mut self,
        epoch: Instant,
        now: Duration,
        path: &mut Bottleneck,
        reverse: Option<&mut ReverseLink>,
    ) {
        if now.as_millis().is_multiple_of(100) {
            let rate = if now >= self.start && !self.is_paused(now) {
                self.gcc.target_bitrate()
            } else {
                0.0
            };
            self.targets.push((now, rate));
        }
        if now < self.start {
            return;
        }

        while self.next_send <= now {
            if self.is_paused(self.next_send) {
                self.next_send = now + STEP;
                break;
            }
            let at = self.next_send;
            self.offer_packet(epoch, at, path, false);
            self.recently_sent.push_back(at);
            self.next_send += Duration::from_secs_f64(PACKET_BITS / self.gcc.target_bitrate());
        }
        self.step_probing(epoch, now, path);

        // Receiver generates TWCC feedback every FEEDBACK_INTERVAL.
        if now >= self.next_feedback {
            self.next_feedback += FEEDBACK_INTERVAL;
            let seen: Vec<u64> = self
                .in_flight
                .iter()
                .filter(|(_, p)| p.due <= now)
                .map(|(seq, _)| *seq)
                .collect();
            let mut reports = Vec::with_capacity(seen.len());
            for seq in seen {
                let pkt = self.in_flight.remove(&seq).expect("seen");
                let cluster = self.probe_packets.remove(&seq);
                if pkt.arrived && cluster.is_none() {
                    self.stats.record_goodput(pkt.due, PACKET_BITS);
                }
                let report = PacketReport {
                    ssrc: (self.id as u32) + 1,
                    id: seq,
                    rtp_sequence_number: seq as u16,
                    is_twcc: true,
                    twcc_sequence_number: seq as u16,
                    size: PACKET_BYTES,
                    arrived: pkt.arrived,
                    departure: epoch + pkt.sent,
                    arrival: pkt.arrived.then_some(pkt.due),
                    ecn: Ecn::default(),
                };
                if let Some(cluster) = cluster
                    && let Some((_, cluster_reports)) = self.probe_reports.get_mut(&cluster)
                {
                    cluster_reports.push(report.clone());
                }
                reports.push(report);
            }
            if !reports.is_empty() {
                let deliver_at = match reverse {
                    Some(rev) => rev.offer_feedback(now, self.one_way_prop),
                    None => Some(now + self.one_way_prop),
                };
                if let Some(at) = deliver_at {
                    self.returning.push_back((at, reports));
                }
            }
        }

        // Sender consumes feedback arriving by `now`.
        while self.returning.front().is_some_and(|(at, _)| *at <= now) {
            let (_, reports) = self.returning.pop_front().expect("front");
            if let Some(newest) = reports.last() {
                let rtt = (epoch + now).saturating_duration_since(newest.departure);
                self.gcc.on_round_trip_time(epoch + now, rtt);
            }
            self.gcc.on_reports(epoch + now, &reports);
            self.deliver_probe_results(epoch, now);
        }
        if self
            .gcc
            .poll_timeout()
            .is_some_and(|deadline| deadline <= epoch + now)
        {
            self.gcc.handle_timeout(epoch + now);
        }
    }
}

/// Long-lived greedy TCP-like competing flow (AIMD / Cubic-style queue-filling flow for §5.6).
struct TcpFlow {
    id: usize,
    start: Duration,
    one_way_prop: Duration,
    cwnd: f64,
    ssthresh: f64,
    w_max: f64,
    last_cut: Option<Duration>,
    rtt: Duration,
    seq: u64,
    outstanding: BTreeMap<u64, (Duration, bool, Duration)>,
    stats: FlowStats,
}

impl TcpFlow {
    fn new(id: usize, start: Duration, one_way_prop: Duration) -> Self {
        Self {
            id,
            start,
            one_way_prop,
            cwnd: 10.0,
            ssthresh: f64::INFINITY,
            w_max: 10.0,
            last_cut: None,
            rtt: one_way_prop * 2,
            seq: 0,
            outstanding: BTreeMap::new(),
            stats: FlowStats::default(),
        }
    }

    fn step(&mut self, now: Duration, path: &mut Bottleneck) {
        if now < self.start {
            return;
        }
        let heard: Vec<u64> = self
            .outstanding
            .iter()
            .filter(|(_, (at, _, _))| *at <= now)
            .map(|(seq, _)| *seq)
            .collect();
        for seq in heard {
            let (heard_at, delivered, sent) = self.outstanding.remove(&seq).expect("heard");
            if delivered {
                let sample = heard_at.saturating_sub(sent);
                self.rtt = self.rtt.mul_f64(0.875) + sample.mul_f64(0.125);
                if self.cwnd < self.ssthresh {
                    self.cwnd += 1.0;
                } else {
                    // Cubic-inspired convex growth after recovery, bounded by Reno-friendly floor.
                    let t = self
                        .last_cut
                        .map_or(0.0, |c| now.saturating_sub(c).as_secs_f64());
                    let k = (self.w_max * 0.3 / 0.4).cbrt();
                    let w_cubic = 0.4 * (t - k).powi(3) + self.w_max;
                    let inc = if w_cubic > self.cwnd {
                        ((w_cubic - self.cwnd) / self.cwnd).max(1.0 / self.cwnd)
                    } else {
                        1.0 / self.cwnd
                    };
                    self.cwnd += inc;
                }
            } else if self
                .last_cut
                .is_none_or(|cut| now.saturating_sub(cut) >= self.rtt)
            {
                self.w_max = self.cwnd;
                // Cubic multiplicative decrease factor (beta = 0.7).
                self.cwnd = (self.cwnd * 0.7).max(2.0);
                self.ssthresh = self.cwnd;
                self.last_cut = Some(now);
            }
        }
        while (self.outstanding.len() as f64) < self.cwnd.floor() {
            let seq = self.seq;
            self.seq += 1;
            let heard = match path.offer(self.id, now, PACKET_BITS, self.one_way_prop, false) {
                Some(arrival) => {
                    self.stats.record_sent(now, false);
                    self.stats.record_goodput(arrival, PACKET_BITS);
                    (arrival + self.one_way_prop, true, now)
                }
                None => {
                    self.stats.record_sent(now, true);
                    (now + self.rtt, false, now)
                }
            };
            self.outstanding.insert(seq, heard);
        }
    }
}

struct World {
    epoch: Instant,
    path: Bottleneck,
    reverse: Option<ReverseLink>,
    gcc: Vec<GccFlow>,
    tcp: Vec<TcpFlow>,
}

impl World {
    fn new(path: Bottleneck) -> Self {
        Self {
            epoch: Instant::now(),
            path,
            reverse: None,
            gcc: Vec::new(),
            tcp: Vec::new(),
        }
    }

    fn with_reverse(mut self, reverse: ReverseLink) -> Self {
        self.reverse = Some(reverse);
        self
    }

    fn run(&mut self, duration: Duration) {
        let mut now = Duration::ZERO;
        while now < duration {
            if let Some(rev) = self.reverse.as_mut() {
                rev.step_cross_traffic(now);
            }
            let flip = now.as_millis() % 2 == 1;
            let count = self.gcc.len();
            for n in 0..count {
                let idx = if flip { count - 1 - n } else { n };
                self.gcc[idx].step(self.epoch, now, &mut self.path, self.reverse.as_mut());
            }
            for tcp in &mut self.tcp {
                tcp.step(now, &mut self.path);
            }
            now += STEP;
        }
    }
}

/// Jain's fairness index: `(sum x_i)^2 / (n * sum x_i^2)` in `[1/n, 1]`.
fn jains_fairness(rates: &[f64]) -> f64 {
    if rates.len() <= 1 {
        return 1.0;
    }
    let sum: f64 = rates.iter().sum();
    let sum_sq: f64 = rates.iter().map(|x| x * x).sum();
    if sum_sq <= 0.0 {
        return 0.0;
    }
    (sum * sum) / (rates.len() as f64 * sum_sq)
}

#[derive(Clone, Debug)]
struct CaseMetrics {
    case: &'static str,
    profile: Profile,
    goodput_kbps: f64,
    utilization_pct: f64,
    p95_queue_ms: f64,
    loss_pct: f64,
    jains: Option<f64>,
    per_flow_kbps: Vec<f64>,
}

impl CaseMetrics {
    fn from_world(
        case: &'static str,
        profile: Profile,
        world: &World,
        from: Duration,
        until: Duration,
        include_tcp_in_fairness: bool,
    ) -> Self {
        let mut per_flow_bps: Vec<f64> = world
            .gcc
            .iter()
            .map(|f| f.stats.goodput_bps(from, until))
            .collect();
        let media_goodput_bps: f64 = per_flow_bps.iter().sum();
        let tcp_goodput_bps: f64 = world
            .tcp
            .iter()
            .map(|t| t.stats.goodput_bps(from, until))
            .sum();
        if include_tcp_in_fairness {
            for t in &world.tcp {
                per_flow_bps.push(t.stats.goodput_bps(from, until));
            }
        }
        let total_bps = media_goodput_bps + tcp_goodput_bps;
        let mean_cap = world.path.mean_capacity(from, until);
        let (_, p95_queue_ms) = world.path.queueing_delay_ms(from, until);
        let (sent, lost) = world
            .gcc
            .iter()
            .map(|f| f.stats.loss_counts(from, until))
            .fold((0u64, 0u64), |(s, l), (fs, fl)| (s + fs, l + fl));
        let loss_pct = if sent > 0 {
            100.0 * lost as f64 / sent as f64
        } else {
            0.0
        };
        let jains = (per_flow_bps.len() > 1).then(|| jains_fairness(&per_flow_bps));
        Self {
            case,
            profile,
            goodput_kbps: media_goodput_bps / 1_000.0,
            utilization_pct: 100.0 * total_bps / mean_cap.max(1.0),
            p95_queue_ms,
            loss_pct,
            jains,
            per_flow_kbps: per_flow_bps.into_iter().map(|r| r / 1_000.0).collect(),
        }
    }

    fn markdown_row(&self) -> String {
        let fairness = match self.jains {
            Some(j) => format!("{j:.3}"),
            None => "-".to_owned(),
        };
        format!(
            "| {} | {} | {:.0} | {:.1}% | {:.1} | {:.2}% | {} |",
            self.case,
            self.profile.label(),
            self.goodput_kbps,
            self.utilization_pct,
            self.p95_queue_ms,
            self.loss_pct,
            fairness,
        )
    }
}

// ---------------------------------------------------------------------------
// RFC 8867 §5.1–§5.8 scenario runners
// ---------------------------------------------------------------------------

/// RFC 8867 §5.1: Variable available capacity with a single flow.
/// 1 Mbps (0–30 s) -> 2.5 Mbps (30–50 s) -> 600 kbps (50–70 s) -> 1 Mbps (70–90 s), 50 ms RTT.
fn run_5_1(profile: Profile) -> (CaseMetrics, [f64; 4]) {
    let path = Bottleneck::new(1_000_000.0, 0.3, 5101)
        .with_capacity_from(Duration::from_secs(30), 2_500_000.0)
        .with_capacity_from(Duration::from_secs(50), 600_000.0)
        .with_capacity_from(Duration::from_secs(70), 1_000_000.0);
    let mut world = World::new(path);
    world.gcc.push(GccFlow::new(
        0,
        profile,
        Duration::ZERO,
        Duration::from_millis(25),
    ));
    world.run(Duration::from_secs(90));

    let p1 = world.gcc[0]
        .stats
        .goodput_bps(Duration::from_secs(15), Duration::from_secs(30))
        / 1_000.0;
    let p2 = world.gcc[0]
        .stats
        .goodput_bps(Duration::from_secs(40), Duration::from_secs(50))
        / 1_000.0;
    let p3 = world.gcc[0]
        .stats
        .goodput_bps(Duration::from_secs(58), Duration::from_secs(70))
        / 1_000.0;
    let p4 = world.gcc[0]
        .stats
        .goodput_bps(Duration::from_secs(80), Duration::from_secs(90))
        / 1_000.0;
    let metrics = CaseMetrics::from_world(
        "§5.1 Variable capacity (single flow)",
        profile,
        &world,
        Duration::from_secs(5),
        Duration::from_secs(90),
        false,
    );
    (metrics, [p1, p2, p3, p4])
}

/// RFC 8867 §5.2: Variable available capacity with multiple competing RTP flows.
/// 2 flows sharing 3.5 Mbps (0–25 s) -> 1.5 Mbps (25–50 s) -> 3.5 Mbps (50–75 s), 50 ms RTT.
fn run_5_2(profile: Profile) -> (CaseMetrics, [f64; 3]) {
    let path = Bottleneck::new(3_500_000.0, 0.3, 5201)
        .with_capacity_from(Duration::from_secs(25), 1_500_000.0)
        .with_capacity_from(Duration::from_secs(50), 3_500_000.0);
    let mut world = World::new(path);
    world.gcc.push(GccFlow::new(
        0,
        profile,
        Duration::ZERO,
        Duration::from_millis(25),
    ));
    world.gcc.push(GccFlow::new(
        1,
        profile,
        Duration::from_millis(50),
        Duration::from_millis(25),
    ));
    world.run(Duration::from_secs(75));

    let phase_total = |from: u64, until: u64| {
        world
            .gcc
            .iter()
            .map(|f| {
                f.stats
                    .goodput_bps(Duration::from_secs(from), Duration::from_secs(until))
            })
            .sum::<f64>()
            / 1_000.0
    };
    let phases = [
        phase_total(12, 25),
        phase_total(35, 50),
        phase_total(60, 75),
    ];
    let metrics = CaseMetrics::from_world(
        "§5.2 Variable capacity (2 flows)",
        profile,
        &world,
        Duration::from_secs(10),
        Duration::from_secs(75),
        false,
    );
    (metrics, phases)
}

/// RFC 8867 §5.3: Congested feedback link.
/// 2 Mbps forward path, 24 kbps reverse path with 18 kbps competing traffic delaying/dropping TWCC.
fn run_5_3(profile: Profile) -> CaseMetrics {
    let path = Bottleneck::new(2_000_000.0, 0.3, 5301);
    let reverse = ReverseLink::new(24_000.0, 0.5, 18_000.0);
    let mut world = World::new(path).with_reverse(reverse);
    world.gcc.push(GccFlow::new(
        0,
        profile,
        Duration::ZERO,
        Duration::from_millis(25),
    ));
    world.run(Duration::from_secs(60));

    CaseMetrics::from_world(
        "§5.3 Congested feedback link",
        profile,
        &world,
        Duration::from_secs(10),
        Duration::from_secs(60),
        false,
    )
}

/// RFC 8867 §5.4: Competing media flows with the same RTT.
/// 3 flows sharing 3.5 Mbps, 50 ms RTT, 60 s.
fn run_5_4(profile: Profile) -> CaseMetrics {
    let path = Bottleneck::new(3_500_000.0, 0.3, 5401);
    let mut world = World::new(path);
    for i in 0..3 {
        world.gcc.push(GccFlow::new(
            i,
            profile,
            Duration::from_millis((i as u64) * 40),
            Duration::from_millis(25),
        ));
    }
    world.run(Duration::from_secs(60));

    CaseMetrics::from_world(
        "§5.4 Competing flows (same RTT)",
        profile,
        &world,
        Duration::from_secs(20),
        Duration::from_secs(60),
        false,
    )
}

/// RFC 8867 §5.5: Round-trip time fairness.
/// 2 flows sharing 2.0 Mbps: Flow 0 at 20 ms RTT, Flow 1 at 100 ms RTT, 60 s.
fn run_5_5(profile: Profile) -> CaseMetrics {
    let path = Bottleneck::new(2_000_000.0, 0.3, 5501);
    let mut world = World::new(path);
    world.gcc.push(GccFlow::new(
        0,
        profile,
        Duration::ZERO,
        Duration::from_millis(10),
    ));
    world.gcc.push(GccFlow::new(
        1,
        profile,
        Duration::from_millis(50),
        Duration::from_millis(50),
    ));
    world.run(Duration::from_secs(60));

    CaseMetrics::from_world(
        "§5.5 RTT fairness (20 vs 100 ms)",
        profile,
        &world,
        Duration::from_secs(20),
        Duration::from_secs(60),
        false,
    )
}

/// RFC 8867 §5.6: Media flow competing with a long-lived TCP-like greedy flow.
/// 2.0 Mbps bottleneck, 50 ms RTT, 300 ms tail-drop queue; TCP starts at t = 5 s.
fn run_5_6(profile: Profile) -> CaseMetrics {
    let path = Bottleneck::new(2_000_000.0, 0.3, 5601);
    let mut world = World::new(path);
    world.gcc.push(GccFlow::new(
        0,
        profile,
        Duration::ZERO,
        Duration::from_millis(25),
    ));
    world.tcp.push(TcpFlow::new(
        1,
        Duration::from_secs(5),
        Duration::from_millis(25),
    ));
    world.run(Duration::from_secs(60));

    CaseMetrics::from_world(
        "§5.6 Media vs long-lived TCP",
        profile,
        &world,
        Duration::from_secs(20),
        Duration::from_secs(60),
        true,
    )
}

/// RFC 8867 §5.7: Media pause and resume.
/// 2 flows on 2.5 Mbps; Flow 0 pauses 10 s (t=25..35 s) while Flow 1 ramps up, then resumes.
fn run_5_7(profile: Profile) -> (CaseMetrics, f64, f64, f64) {
    let path = Bottleneck::new(2_500_000.0, 0.3, 5701);
    let mut world = World::new(path);
    world.gcc.push(
        GccFlow::new(0, profile, Duration::ZERO, Duration::from_millis(25))
            .with_pause(Duration::from_secs(25), Duration::from_secs(35)),
    );
    world.gcc.push(GccFlow::new(
        1,
        profile,
        Duration::from_millis(50),
        Duration::from_millis(25),
    ));
    world.run(Duration::from_secs(70));

    let f1_before_pause = world.gcc[1]
        .stats
        .goodput_bps(Duration::from_secs(15), Duration::from_secs(25))
        / 1_000.0;
    let f1_during_pause = world.gcc[1]
        .stats
        .goodput_bps(Duration::from_secs(28), Duration::from_secs(35))
        / 1_000.0;
    let f0_after_resume = world.gcc[0]
        .stats
        .goodput_bps(Duration::from_secs(50), Duration::from_secs(70))
        / 1_000.0;
    let metrics = CaseMetrics::from_world(
        "§5.7 Media pause & resume",
        profile,
        &world,
        Duration::from_secs(50),
        Duration::from_secs(70),
        false,
    );
    (metrics, f1_before_pause, f1_during_pause, f0_after_resume)
}

/// RFC 8867 §5.8: Wireless / cellular bursty delay & random loss.
/// 2.0 Mbps bottleneck, 25 ms one-way prop + up to 25 ms scheduling jitter + 2% baseline
/// Gilbert bursty loss (mean burst 3) rising to 5% during t = 25..40 s.
fn run_5_8(profile: Profile) -> CaseMetrics {
    let path = Bottleneck::new(2_000_000.0, 0.3, 5801)
        .with_jitter(Duration::from_millis(25))
        .with_burst_loss(0.02, 3.0)
        .with_loss_window(Duration::from_secs(25), Duration::from_secs(40), 0.05, 3.0);
    let mut world = World::new(path);
    world.gcc.push(GccFlow::new(
        0,
        profile,
        Duration::ZERO,
        Duration::from_millis(25),
    ));
    world.run(Duration::from_secs(60));

    CaseMetrics::from_world(
        "§5.8 Wireless jitter + 2-5% burst loss",
        profile,
        &world,
        Duration::from_secs(10),
        Duration::from_secs(60),
        false,
    )
}

// ---------------------------------------------------------------------------
// Individual RFC 8867 tests
// ---------------------------------------------------------------------------

#[test]
fn rfc8867_5_1_variable_capacity_single_flow() {
    for profile in Profile::ALL {
        let (m, [p1, p2, p3, p4]) = run_5_1(profile);
        println!(
            "{} | phases={p1:.0}/{p2:.0}/{p3:.0}/{p4:.0} kbps",
            m.markdown_row()
        );
        assert!(
            (600.0..=1_100.0).contains(&p1),
            "{}: phase 1 (1 Mbps) goodput {p1:.0} kbps out of range",
            profile.label()
        );
        assert!(
            (1_200.0..=2_600.0).contains(&p2),
            "{}: phase 2 (2.5 Mbps) goodput {p2:.0} kbps did not ramp up",
            profile.label()
        );
        assert!(
            (350.0..=700.0).contains(&p3),
            "{}: phase 3 (600 kbps) goodput {p3:.0} kbps did not adapt down",
            profile.label()
        );
        assert!(
            (550.0..=1_100.0).contains(&p4),
            "{}: phase 4 (1 Mbps) goodput {p4:.0} kbps did not recover",
            profile.label()
        );
        assert!(
            m.utilization_pct >= 60.0,
            "{}: utilization {:.1}% too low",
            profile.label(),
            m.utilization_pct
        );
    }
}

#[test]
fn rfc8867_5_2_variable_capacity_multiple_flows() {
    for profile in Profile::ALL {
        let (m, [p1, p2, p3]) = run_5_2(profile);
        println!(
            "{} | phases={p1:.0}/{p2:.0}/{p3:.0} kbps flows={:?}",
            m.markdown_row(),
            m.per_flow_kbps
                .iter()
                .map(|r| r.round() as u64)
                .collect::<Vec<_>>()
        );
        assert!(
            p1 >= 2_000.0,
            "{}: phase 1 (3.5 Mbps) total goodput {p1:.0} kbps too low",
            profile.label()
        );
        assert!(
            (900.0..=1_600.0).contains(&p2),
            "{}: phase 2 (1.5 Mbps) total goodput {p2:.0} kbps out of range",
            profile.label()
        );
        assert!(
            p3 >= 1_800.0,
            "{}: phase 3 (3.5 Mbps) total goodput {p3:.0} kbps did not recover",
            profile.label()
        );
        assert!(
            m.jains.unwrap_or(0.0) >= 0.70,
            "{}: Jain's fairness {:.3} too low (flows: {:?})",
            profile.label(),
            m.jains.unwrap_or(0.0),
            m.per_flow_kbps
        );
    }
}

#[test]
fn rfc8867_5_3_congested_feedback_link() {
    for profile in Profile::ALL {
        let m = run_5_3(profile);
        println!("{}", m.markdown_row());
        assert!(
            m.goodput_kbps >= 400.0,
            "{}: collapsed under congested feedback ({:.0} kbps)",
            profile.label(),
            m.goodput_kbps
        );
        assert!(
            m.p95_queue_ms < 300.0,
            "{}: excessive forward queue delay {:.1} ms under congested feedback",
            profile.label(),
            m.p95_queue_ms
        );
    }
}

#[test]
fn rfc8867_5_4_competing_flows_same_rtt() {
    for profile in Profile::ALL {
        let m = run_5_4(profile);
        println!(
            "{} | flows={:?}",
            m.markdown_row(),
            m.per_flow_kbps
                .iter()
                .map(|r| r.round() as u64)
                .collect::<Vec<_>>()
        );
        assert!(
            m.jains.unwrap_or(0.0) >= 0.75,
            "{}: Jain's fairness {:.3} too low (flows: {:?})",
            profile.label(),
            m.jains.unwrap_or(0.0),
            m.per_flow_kbps
        );
        assert!(
            m.utilization_pct >= 65.0,
            "{}: utilization {:.1}% too low",
            profile.label(),
            m.utilization_pct
        );
        assert!(
            m.p95_queue_ms < 260.0,
            "{}: p95 queue delay {:.1} ms too high",
            profile.label(),
            m.p95_queue_ms
        );
    }
}

#[test]
fn rfc8867_5_5_rtt_fairness() {
    for profile in Profile::ALL {
        let m = run_5_5(profile);
        println!(
            "{} | flows(20ms/100ms)={:.0}/{:.0} kbps",
            m.markdown_row(),
            m.per_flow_kbps[0],
            m.per_flow_kbps[1]
        );
        assert!(
            m.per_flow_kbps[0] >= 250.0 && m.per_flow_kbps[1] >= 250.0,
            "{}: flow starved under RTT asymmetry (20ms={:.0}, 100ms={:.0} kbps)",
            profile.label(),
            m.per_flow_kbps[0],
            m.per_flow_kbps[1]
        );
        assert!(
            m.utilization_pct >= 60.0,
            "{}: utilization {:.1}% too low",
            profile.label(),
            m.utilization_pct
        );
    }
}

#[test]
fn rfc8867_5_6_media_vs_long_lived_tcp() {
    for profile in Profile::ALL {
        let m = run_5_6(profile);
        let media_kbps = m.per_flow_kbps[0];
        let tcp_kbps = m.per_flow_kbps[1];
        println!(
            "{} | media={media_kbps:.0} kbps, tcp={tcp_kbps:.0} kbps",
            m.markdown_row()
        );
        // Against a queue-filling TCP Cubic flow (beta = 0.7) on a 300 ms tail-drop buffer,
        // delay-based Trendline yields more aggressively to the standing queue than Kalman,
        // while still maintaining >= 10% of the 2 Mbps bottleneck (well above the 50 kbps floor).
        assert!(
            media_kbps >= 200.0,
            "{}: media flow starved against TCP ({media_kbps:.0} vs {tcp_kbps:.0} kbps)",
            profile.label()
        );
        assert!(
            tcp_kbps >= 300.0,
            "{}: TCP flow starved against media ({tcp_kbps:.0} vs {media_kbps:.0} kbps)",
            profile.label()
        );
        assert!(
            m.utilization_pct >= 70.0,
            "{}: combined utilization {:.1}% too low",
            profile.label(),
            m.utilization_pct
        );
    }
}

#[test]
fn rfc8867_5_7_media_pause_and_resume() {
    for profile in Profile::ALL {
        let (m, f1_before, f1_during, f0_after) = run_5_7(profile);
        println!(
            "{} | f1 before={f1_before:.0} during={f1_during:.0} kbps, f0 resumed={f0_after:.0} kbps",
            m.markdown_row()
        );
        assert!(
            f1_during > f1_before * 1.15,
            "{}: active flow did not ramp up during 10 s pause ({f1_before:.0} -> {f1_during:.0} kbps)",
            profile.label()
        );
        assert!(
            f0_after >= 500.0,
            "{}: paused flow did not reclaim share after resume ({f0_after:.0} kbps)",
            profile.label()
        );
        assert!(
            m.jains.unwrap_or(0.0) >= 0.70,
            "{}: post-resume Jain's fairness {:.3} too low (flows: {:?})",
            profile.label(),
            m.jains.unwrap_or(0.0),
            m.per_flow_kbps
        );
    }
}

#[test]
fn rfc8867_5_8_wireless_bursty_delay_and_loss() {
    let draft = run_5_8(Profile::Draft);
    let v2 = run_5_8(Profile::LossBasedBweV2);
    println!("{}", draft.markdown_row());
    println!("{}", v2.markdown_row());

    assert!(
        draft.goodput_kbps >= 300.0,
        "Draft collapsed completely under wireless loss/jitter ({:.0} kbps)",
        draft.goodput_kbps
    );
    assert!(
        v2.goodput_kbps >= 600.0,
        "LossBasedBweV2+Trendline goodput {:.0} kbps too low under wireless 2-5% bursty loss",
        v2.goodput_kbps
    );
}

#[test]
fn rfc8867_summary_table_and_determinism() {
    let mut rows = Vec::new();
    for profile in Profile::ALL {
        rows.push(run_5_1(profile).0);
    }
    for profile in Profile::ALL {
        rows.push(run_5_2(profile).0);
    }
    for profile in Profile::ALL {
        rows.push(run_5_3(profile));
    }
    for profile in Profile::ALL {
        rows.push(run_5_4(profile));
    }
    for profile in Profile::ALL {
        rows.push(run_5_5(profile));
    }
    for profile in Profile::ALL {
        rows.push(run_5_6(profile));
    }
    for profile in Profile::ALL {
        rows.push(run_5_7(profile).0);
    }
    for profile in Profile::ALL {
        rows.push(run_5_8(profile));
    }

    println!();
    println!(
        "| RFC 8867 Case | Profile | Goodput (kbps) | Utilization | p95 Queue (ms) | Loss | Jain's Fairness |"
    );
    println!("|---|---|---:|---:|---:|---:|---:|");
    for row in &rows {
        println!("{}", row.markdown_row());
    }

    // Determinism check: repeating §5.8 produces bit-identical metrics.
    let repeat = run_5_8(Profile::LossBasedBweV2);
    let first = rows.last().expect("5.8 row");
    assert_eq!(first.goodput_kbps.to_bits(), repeat.goodput_kbps.to_bits());
    assert_eq!(first.p95_queue_ms.to_bits(), repeat.p95_queue_ms.to_bits());
    assert_eq!(first.loss_pct.to_bits(), repeat.loss_pct.to_bits());
}
