//! Adaptive NetEQ-style jitter delay manager.
//!
//! Uses a sliding-window relative arrival delay tracker feeding an exponentially-forgotten
//! inter-arrival delay histogram with a 97th-percentile quantile estimator (matching WebRTC
//! NetEQ's `RelativeArrivalDelayTracker` + `Histogram` + `DelayManager`), plus reorder/burst
//! tracking, bounded `[min_delay, max_delay]`, W3C `jitterBufferTarget` support, and
//! path-change `rebase()`.

use std::collections::VecDeque;
use std::time::Duration;

/// Width of each histogram bucket in milliseconds.
const BUCKET_WIDTH_MS: u64 = 10;
/// Number of histogram buckets (covers 0..1000 ms in 10 ms increments).
const NUM_BUCKETS: usize = 100;
/// Sliding window for minimum transit-time tracking (matches WebRTC's 2000 ms window).
const RELATIVE_DELAY_WINDOW: Duration = Duration::from_secs(2);
/// Default exponential forgetting factor (matches WebRTC NetEQ `kDefaultForgetFactor ≈ 0.983`).
const DEFAULT_FORGET_FACTOR: f64 = 0.983;
/// Initial fast-convergence weight (matches WebRTC NetEQ `start_forget_weight = 2.0`).
const START_FORGET_WEIGHT: f64 = 2.0;
/// Quantile target for the delay distribution (97th percentile).
const DEFAULT_QUANTILE: f64 = 0.97;

/// Configuration parameters for [`DelayManager`].
#[derive(Debug, Clone)]
pub struct DelayManagerConfig {
    /// Minimum target delay floor (default: 20 ms, one standard audio packet).
    pub min_delay: Duration,
    /// Maximum target delay ceiling (default: 400 ms).
    pub max_delay: Duration,
    /// Initial user/application minimum delay (`jitterBufferTarget`, default: 0 ms).
    pub base_minimum_delay: Duration,
    /// Histogram quantile in `(0.0, 1.0)` (default: `0.97`).
    pub quantile: f64,
    /// Histogram exponential forgetting factor in `(0.5, 1.0)` (default: `0.983`).
    pub forget_factor: f64,
}

impl Default for DelayManagerConfig {
    fn default() -> Self {
        Self {
            min_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(400),
            base_minimum_delay: Duration::ZERO,
            quantile: DEFAULT_QUANTILE,
            forget_factor: DEFAULT_FORGET_FACTOR,
        }
    }
}

/// Exponentially-forgotten probability histogram over non-negative relative arrival delays.
#[derive(Debug, Clone)]
struct DelayHistogram {
    buckets: [f64; NUM_BUCKETS],
    forget_factor: f64,
    add_count: u64,
}

impl DelayHistogram {
    fn new(forget_factor: f64) -> Self {
        let mut h = Self {
            buckets: [0.0; NUM_BUCKETS],
            forget_factor: forget_factor.clamp(0.5, 0.999),
            add_count: 0,
        };
        h.reset();
        h
    }

    fn reset(&mut self) {
        self.buckets.fill(0.0);
        // Seed initial mass at 0 ms so steady-state streams start at low delay.
        self.buckets[0] = 1.0;
        self.add_count = 0;
    }

    fn add(&mut self, relative_delay_ms: u64) {
        self.add_count = self.add_count.saturating_add(1);
        let idx = ((relative_delay_ms / BUCKET_WIDTH_MS) as usize).min(NUM_BUCKETS - 1);

        // Ramp forgetting factor during warmup so the histogram adapts rapidly at stream start
        // and after a path rebase (WebRTC `Histogram::Add` with `start_forget_weight_`).
        let alpha = (1.0 - START_FORGET_WEIGHT / (self.add_count as f64 + 1.0))
            .clamp(0.0, self.forget_factor);

        for b in &mut self.buckets {
            *b *= alpha;
        }
        self.buckets[idx] += 1.0 - alpha;

        // Renormalize to guard against floating-point drift.
        let sum: f64 = self.buckets.iter().sum();
        if sum > 0.0 {
            let inv = 1.0 / sum;
            for b in &mut self.buckets {
                *b *= inv;
            }
        }
    }

    /// Returns the delay (in milliseconds) corresponding to `quantile` (`0.0..=1.0`).
    fn quantile_ms(&self, quantile: f64) -> u64 {
        let q = quantile.clamp(0.0, 1.0);
        let mut acc = 0.0f64;
        for (i, &w) in self.buckets.iter().enumerate() {
            acc += w;
            if acc >= q {
                return (i as u64) * BUCKET_WIDTH_MS;
            }
        }
        ((NUM_BUCKETS - 1) as u64) * BUCKET_WIDTH_MS
    }
}

/// Adaptive NetEQ jitter buffer delay manager.
#[derive(Debug, Clone)]
pub struct DelayManager {
    sample_rate: u32,
    packet_duration: Duration,
    config: DelayManagerConfig,
    histogram: DelayHistogram,
    /// Recent `(arrival_time, transit_time_sec)` observations for minimum-delay tracking.
    transit_history: VecDeque<(Duration, f64)>,
    /// Highest extended RTP timestamp observed so far (for reorder/burst detection).
    highest_ext_ts: Option<u64>,
    /// Reorder penalty delay (ms), decaying gently when packets arrive in order.
    reorder_margin_ms: f64,
    /// Extra 1-packet lookahead delay activated when FEC packets and loss are both observed.
    fec_lookahead_delay: Duration,
    /// Exponentially filtered buffer level in milliseconds (for hysteresis on time-stretch).
    filtered_buffer_ms: f64,
    /// Cached target delay.
    target_delay: Duration,
    /// Total out-of-order packets detected.
    reordered_packets: u64,
}

impl DelayManager {
    /// Creates a new delay manager for a stream running at `sample_rate` Hz with nominal
    /// `packet_samples` per packet.
    #[must_use]
    pub fn new(sample_rate: u32, packet_samples: usize, config: DelayManagerConfig) -> Self {
        let sr = sample_rate.max(1);
        let packet_duration = Duration::from_secs_f64(packet_samples.max(1) as f64 / f64::from(sr));
        let min_d = config.min_delay.min(config.max_delay);
        let base_min = config.base_minimum_delay.clamp(min_d, config.max_delay);
        let initial_target = base_min.max(min_d);
        Self {
            sample_rate: sr,
            packet_duration,
            histogram: DelayHistogram::new(config.forget_factor),
            config,
            transit_history: VecDeque::new(),
            highest_ext_ts: None,
            reorder_margin_ms: 0.0,
            fec_lookahead_delay: Duration::ZERO,
            filtered_buffer_ms: initial_target.as_secs_f64() * 1000.0,
            target_delay: initial_target,
            reordered_packets: 0,
        }
    }

    /// Records the arrival of a packet with extended timestamp `ext_ts` at monotonic `now`.
    pub fn update(&mut self, now: Duration, ext_ts: u64) {
        let media_time_sec = ext_ts as f64 / f64::from(self.sample_rate);
        let transit_sec = now.as_secs_f64() - media_time_sec;

        self.transit_history.push_back((now, transit_sec));
        while let Some(&(t, _)) = self.transit_history.front() {
            if now.saturating_sub(t) > RELATIVE_DELAY_WINDOW {
                self.transit_history.pop_front();
            } else {
                break;
            }
        }

        let min_transit = self
            .transit_history
            .iter()
            .map(|&(_, tr)| tr)
            .fold(f64::INFINITY, f64::min);

        let relative_delay_sec = (transit_sec - min_transit).max(0.0);
        let relative_delay_ms = (relative_delay_sec * 1000.0).round() as u64;

        // Detect reordering (packet arrived behind a higher timestamp already received).
        if let Some(highest) = self.highest_ext_ts {
            if ext_ts < highest {
                self.reordered_packets = self.reordered_packets.saturating_add(1);
                let gap_ms = (highest - ext_ts) as f64 / f64::from(self.sample_rate) * 1000.0;
                let bounded = gap_ms.min(self.config.max_delay.as_secs_f64() * 1000.0);
                self.reorder_margin_ms = self.reorder_margin_ms.max(bounded * 0.5);
            } else {
                self.highest_ext_ts = Some(ext_ts);
                // Decay reorder margin smoothly on in-order arrivals.
                self.reorder_margin_ms *= 0.98;
                if self.reorder_margin_ms < 1.0 {
                    self.reorder_margin_ms = 0.0;
                }
            }
        } else {
            self.highest_ext_ts = Some(ext_ts);
        }

        self.histogram.add(relative_delay_ms);
        self.recompute_target();
    }

    /// Informs the delay manager that a packet loss occurred on an in-band-FEC-enabled stream,
    /// enabling a one-packet lookahead floor so future single-packet losses have their successor
    /// buffered in time for FEC recovery.
    pub fn on_fec_stream_loss(&mut self) {
        self.fec_lookahead_delay = self.packet_duration;
        self.recompute_target();
    }

    /// Updates the exponentially filtered buffer level estimate (called on each 10 ms pull).
    pub fn update_buffer_level(&mut self, current_buffered: Duration) {
        let cur_ms = current_buffered.as_secs_f64() * 1000.0;
        // 0.85 smoothing factor keeps reaction snappy (~60 ms time constant) while avoiding
        // packet-cadence sawtooth jitter triggering spurious time-stretch.
        self.filtered_buffer_ms = 0.85 * self.filtered_buffer_ms + 0.15 * cur_ms;
    }

    /// Returns the exponentially filtered current buffer level.
    #[must_use]
    pub fn filtered_buffer_level(&self) -> Duration {
        Duration::from_secs_f64((self.filtered_buffer_ms / 1000.0).max(0.0))
    }

    /// Returns the current adaptive target jitter buffer delay.
    #[must_use]
    pub fn target_delay(&self) -> Duration {
        self.target_delay
    }

    /// Returns the effective minimum delay (`base_minimum_delay` clamped to
    /// `[config.min_delay, config.max_delay]`).
    #[must_use]
    pub fn minimum_delay(&self) -> Duration {
        self.config
            .base_minimum_delay
            .clamp(self.config.min_delay, self.config.max_delay)
    }

    /// Sets the W3C `RTCRtpReceiver.jitterBufferTarget` minimum delay floor.
    pub fn set_minimum_delay(&mut self, min_delay: Duration) {
        self.config.base_minimum_delay = min_delay;
        self.recompute_target();
    }

    /// Returns the number of out-of-order packets detected so far.
    #[must_use]
    pub fn reordered_packets(&self) -> u64 {
        self.reordered_packets
    }

    /// Resets transit-time and arrival-delay baselines after an ICE candidate-pair switch
    /// (RFC 8445 §12.2) so a path delay shift is not mistaken for massive jitter.
    pub fn rebase(&mut self) {
        self.transit_history.clear();
        self.histogram.reset();
        self.reorder_margin_ms = 0.0;
        self.highest_ext_ts = None;
        self.recompute_target();
    }

    fn recompute_target(&mut self) {
        let q_ms = self.histogram.quantile_ms(self.config.quantile);
        // Add half a packet margin when jitter is non-zero so the 97th-percentile arrival is
        // cleanly covered, plus any reorder penalty and FEC lookahead floor.
        let jitter_ms = q_ms as f64 + self.reorder_margin_ms;
        let base_floor = self.config.min_delay.max(self.packet_duration);
        let fec_floor = base_floor + self.fec_lookahead_delay;
        let est = if jitter_ms > 0.0 {
            Duration::from_secs_f64((jitter_ms / 1000.0) + self.packet_duration.as_secs_f64())
        } else {
            base_floor
        };
        let min_bound = self.minimum_delay().max(fec_floor);
        self.target_delay = est.clamp(min_bound, self.config.max_delay);
    }
}
