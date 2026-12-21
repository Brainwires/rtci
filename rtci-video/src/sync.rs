//! Audio-video lip-sync (`StreamSynchronization`) using RFC 3550 RTCP Sender Report
//! NTP↔RTP timestamp mappings (video pipeline phase 5).
//!
//! Computes smooth bounded playout delay adjustments so audio and video streams sharing the
//! same CNAME render in sync without abrupt jumps (following libwebrtc's
//! `StreamSynchronization`).

use std::collections::VecDeque;
use std::time::Duration;

use crate::VIDEO_CLOCK_RATE;

/// Maximum per-update delay change in milliseconds (prevents audible/visible jumps).
const MAX_DELTA_MS: i64 = 80;
/// Maximum extra synchronization delay added to either stream (1 second).
const MAX_TOTAL_DELAY_MS: i64 = 1_000;
/// Deadband below which no playout adjustment is applied (30 ms is imperceptible).
const SYNC_DEADBAND_MS: i64 = 30;

/// One stream's RTCP Sender Report clock anchor.
#[derive(Debug, Clone, Copy)]
struct SrClock {
    clock_rate: u32,
    /// Last RTCP SR NTP timestamp in seconds (floating point from 64-bit NTP `secs.frac`).
    ntp_secs: f64,
    /// Corresponding RTP timestamp from the same RTCP SR.
    rtp_timestamp: u32,
}

impl SrClock {
    /// Converts a media `rtp_timestamp` into wall-clock NTP seconds relative to the last SR.
    fn rtp_to_ntp_secs(&self, rtp_timestamp: u32) -> f64 {
        let diff_ticks = rtp_timestamp.wrapping_sub(self.rtp_timestamp) as i32;
        self.ntp_secs + f64::from(diff_ticks) / f64::from(self.clock_rate.max(1))
    }
}

/// Default maximum absolute A/V capture skew (in milliseconds) considered aligned for
/// real-time phoneme–viseme lip-sync verification (ITU-R BT.1359).
pub const DEFAULT_LIP_SYNC_WINDOW_MS: i64 = 45;

/// Correlated 64-bit NTP `abs-capture-time` metadata attached to a received video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureTimestamp {
    /// 64-bit unsigned 32.32 fixed-point NTP timestamp (seconds since 1900).
    pub ntp_time: u64,
    /// Optional signed 32.32 fixed-point estimated capture clock offset from the sender clock.
    pub estimated_clock_offset: Option<i64>,
    /// `true` when derived by 90 kHz RTP extrapolation from an earlier `abs-capture-time` anchor
    /// rather than carried directly on this frame's packets.
    pub extrapolated: bool,
}

impl CaptureTimestamp {
    /// Returns the NTP capture timestamp adjusted by `estimated_clock_offset` when present.
    #[must_use]
    pub fn effective_ntp_time(&self) -> u64 {
        match self.estimated_clock_offset {
            Some(offset) => self.ntp_time.wrapping_add(offset as u64),
            None => self.ntp_time,
        }
    }
}

/// Computes the signed millisecond difference `(a - b)` between two 64-bit RFC 3550 NTP
/// timestamps (wrapping-safe within ±68 years, rounded to the nearest millisecond).
#[must_use]
pub fn ntp64_diff_ms(a: u64, b: u64) -> i64 {
    let diff = a.wrapping_sub(b) as i64;
    let scaled = i128::from(diff) * 1_000;
    let half = 1i128 << 31;
    let rounded = if scaled >= 0 {
        scaled + half
    } else {
        scaled - half
    };
    (rounded / (1i128 << 32)) as i64
}

/// Converts a signed 90 kHz video RTP timestamp delta into signed 64-bit NTP 32.32 ticks.
#[must_use]
pub fn video_rtp_delta_to_ntp64(delta_ticks: i32) -> i64 {
    ((i128::from(delta_ticks) << 32) / i128::from(VIDEO_CLOCK_RATE)) as i64
}

/// Result of correlating an audio chunk's capture NTP timestamp with the closest video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvCorrelation {
    /// Decode-order frame ID (or RTP timestamp tag) of the closest matched video frame.
    pub video_frame_id: i64,
    /// Effective 64-bit NTP capture timestamp of the audio chunk.
    pub audio_ntp_time: u64,
    /// Effective 64-bit NTP capture timestamp of the matched video frame.
    pub video_ntp_time: u64,
    /// Signed skew in milliseconds (`audio_ntp_time - video_ntp_time`).
    pub skew_ms: i64,
    /// `true` when `skew_ms.abs() <= lip_sync_window_ms`.
    pub within_lip_sync_window: bool,
}

/// Sans-I/O cross-modal A/V capture-time correlator for phoneme–viseme lip-sync and 3D face +
/// voiceprint liveness verification using `abs-capture-time` 64-bit NTP timestamps.
#[derive(Debug, Clone)]
pub struct CrossModalAvSync {
    lip_sync_window_ms: i64,
    max_history: usize,
    video_frames: VecDeque<(i64, CaptureTimestamp)>,
}

impl Default for CrossModalAvSync {
    fn default() -> Self {
        Self::new(DEFAULT_LIP_SYNC_WINDOW_MS)
    }
}

impl CrossModalAvSync {
    /// Creates a correlator accepting audio/video pairs within `±lip_sync_window_ms` milliseconds.
    #[must_use]
    pub fn new(lip_sync_window_ms: i64) -> Self {
        Self {
            lip_sync_window_ms: lip_sync_window_ms.abs(),
            max_history: 256,
            video_frames: VecDeque::new(),
        }
    }

    /// Returns the configured symmetric lip-sync acceptance window in milliseconds.
    #[must_use]
    pub fn lip_sync_window_ms(&self) -> i64 {
        self.lip_sync_window_ms
    }

    /// Records a received video frame's `abs-capture-time` metadata.
    pub fn record_video_frame(&mut self, frame_id: i64, capture: CaptureTimestamp) {
        if let Some(existing) = self.video_frames.iter_mut().find(|(id, _)| *id == frame_id) {
            existing.1 = capture;
            return;
        }
        if self.video_frames.len() >= self.max_history {
            self.video_frames.pop_front();
        }
        self.video_frames.push_back((frame_id, capture));
    }

    /// Correlates an audio chunk's `abs-capture-time` against the buffered video frames,
    /// returning the closest video frame in capture time even across network jitter, reordering,
    /// and packet loss.
    #[must_use]
    pub fn correlate_audio_chunk(
        &self,
        audio_capture_ntp: u64,
        audio_clock_offset: Option<i64>,
    ) -> Option<AvCorrelation> {
        let audio_eff = match audio_clock_offset {
            Some(off) => audio_capture_ntp.wrapping_add(off as u64),
            None => audio_capture_ntp,
        };
        let mut best: Option<AvCorrelation> = None;
        for &(video_frame_id, cap) in &self.video_frames {
            let video_eff = cap.effective_ntp_time();
            let skew_ms = ntp64_diff_ms(audio_eff, video_eff);
            let better = best
                .as_ref()
                .is_none_or(|b| skew_ms.abs() < b.skew_ms.abs());
            if better {
                best = Some(AvCorrelation {
                    video_frame_id,
                    audio_ntp_time: audio_eff,
                    video_ntp_time: video_eff,
                    skew_ms,
                    within_lip_sync_window: skew_ms.abs() <= self.lip_sync_window_ms,
                });
            }
        }
        best
    }
}

/// Output of [`StreamSynchronization::compute_delays`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncDelays {
    /// Recommended extra playout delay to apply to the audio stream.
    pub extra_audio_delay: Duration,
    /// Recommended extra playout delay to apply to the video stream.
    pub extra_video_delay: Duration,
    /// Signed A/V skew in milliseconds (`video_ntp - audio_ntp` adjusted by current delays).
    pub relative_skew_ms: i64,
}

/// Synchronizes one audio stream and one video stream using their RTCP Sender Reports.
#[derive(Debug, Clone)]
pub struct StreamSynchronization {
    audio_clock_rate: u32,
    video_clock_rate: u32,
    audio_sr: Option<SrClock>,
    video_sr: Option<SrClock>,
    extra_audio_delay_ms: i64,
    extra_video_delay_ms: i64,
}

impl StreamSynchronization {
    /// Creates a synchronizer for an audio stream (typically `48_000` Hz) and a video stream
    /// (`90_000` Hz).
    #[must_use]
    pub fn new(audio_clock_rate: u32, video_clock_rate: u32) -> Self {
        Self {
            audio_clock_rate: audio_clock_rate.max(1),
            video_clock_rate: video_clock_rate.max(1),
            audio_sr: None,
            video_sr: None,
            extra_audio_delay_ms: 0,
            extra_video_delay_ms: 0,
        }
    }

    /// Converts a 64-bit RFC 3550 NTP timestamp (`(secs << 32) | frac`) to seconds.
    #[must_use]
    pub fn ntp64_to_secs(ntp_time: u64) -> f64 {
        let secs = (ntp_time >> 32) as f64;
        let frac = (ntp_time & 0xFFFF_FFFF) as f64 / 4_294_967_296.0;
        secs + frac
    }

    /// Records an audio RTCP Sender Report `(ntp_time, rtp_timestamp)`.
    pub fn update_audio_sr(&mut self, ntp_time: u64, rtp_timestamp: u32) {
        self.audio_sr = Some(SrClock {
            clock_rate: self.audio_clock_rate,
            ntp_secs: Self::ntp64_to_secs(ntp_time),
            rtp_timestamp,
        });
    }

    /// Records a video RTCP Sender Report `(ntp_time, rtp_timestamp)`.
    pub fn update_video_sr(&mut self, ntp_time: u64, rtp_timestamp: u32) {
        self.video_sr = Some(SrClock {
            clock_rate: self.video_clock_rate,
            ntp_secs: Self::ntp64_to_secs(ntp_time),
            rtp_timestamp,
        });
    }

    /// Computes updated lip-sync playout delays given the latest received `(audio_rtp, audio_delay)`
    /// and `(video_rtp, video_delay)` where each delay is that stream's current jitter/render
    /// buffering delay. Returns `None` until both streams have received at least one RTCP SR.
    pub fn compute_delays(
        &mut self,
        audio_rtp: u32,
        audio_delay: Duration,
        video_rtp: u32,
        video_delay: Duration,
    ) -> Option<SyncDelays> {
        let audio = self.audio_sr?;
        let video = self.video_sr?;

        let audio_ntp = audio.rtp_to_ntp_secs(audio_rtp);
        let video_ntp = video.rtp_to_ntp_secs(video_rtp);

        // Positive skew means audio is ahead of video (video takes longer to arrive/decode),
        // so audio needs extra delay; negative skew means video is ahead, so video needs delay.
        let capture_diff_ms = ((audio_ntp - video_ntp) * 1000.0).round() as i64;
        let current_diff_ms = (video_delay.as_millis() as i64) - (audio_delay.as_millis() as i64);
        let relative_skew_ms = capture_diff_ms + current_diff_ms;

        if relative_skew_ms.abs() > SYNC_DEADBAND_MS {
            let step = (relative_skew_ms / 2).clamp(-MAX_DELTA_MS, MAX_DELTA_MS);
            if step > 0 {
                // Delay audio, shrink video extra delay first if any.
                let reduce_v = step.min(self.extra_video_delay_ms);
                self.extra_video_delay_ms -= reduce_v;
                self.extra_audio_delay_ms =
                    (self.extra_audio_delay_ms + (step - reduce_v)).min(MAX_TOTAL_DELAY_MS);
            } else {
                let need_v = -step;
                let reduce_a = need_v.min(self.extra_audio_delay_ms);
                self.extra_audio_delay_ms -= reduce_a;
                self.extra_video_delay_ms =
                    (self.extra_video_delay_ms + (need_v - reduce_a)).min(MAX_TOTAL_DELAY_MS);
            }
        }

        Some(SyncDelays {
            extra_audio_delay: Duration::from_millis(self.extra_audio_delay_ms as u64),
            extra_video_delay: Duration::from_millis(self.extra_video_delay_ms as u64),
            relative_skew_ms,
        })
    }

    /// Computes updated lip-sync playout delays directly from correlated 64-bit NTP
    /// `abs-capture-time` timestamps, without waiting for RTCP Sender Reports.
    pub fn compute_delays_from_abs_capture_time(
        &mut self,
        audio_capture_ntp: u64,
        audio_delay: Duration,
        video_capture_ntp: u64,
        video_delay: Duration,
    ) -> SyncDelays {
        let capture_diff_ms = ntp64_diff_ms(audio_capture_ntp, video_capture_ntp);
        let current_diff_ms = (video_delay.as_millis() as i64) - (audio_delay.as_millis() as i64);
        let relative_skew_ms = capture_diff_ms + current_diff_ms;

        if relative_skew_ms.abs() > SYNC_DEADBAND_MS {
            let step = (relative_skew_ms / 2).clamp(-MAX_DELTA_MS, MAX_DELTA_MS);
            if step > 0 {
                let reduce_v = step.min(self.extra_video_delay_ms);
                self.extra_video_delay_ms -= reduce_v;
                self.extra_audio_delay_ms =
                    (self.extra_audio_delay_ms + (step - reduce_v)).min(MAX_TOTAL_DELAY_MS);
            } else {
                let need_v = -step;
                let reduce_a = need_v.min(self.extra_audio_delay_ms);
                self.extra_audio_delay_ms -= reduce_a;
                self.extra_video_delay_ms =
                    (self.extra_video_delay_ms + (need_v - reduce_a)).min(MAX_TOTAL_DELAY_MS);
            }
        }

        SyncDelays {
            extra_audio_delay: Duration::from_millis(self.extra_audio_delay_ms as u64),
            extra_video_delay: Duration::from_millis(self.extra_video_delay_ms as u64),
            relative_skew_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms_ntp(ms: u64) -> u64 {
        ((((ms as u128) << 32) + 500) / 1_000) as u64
    }

    #[test]
    fn lip_sync_delays_audio_when_video_lags_and_stays_bounded() {
        let mut sync = StreamSynchronization::new(48_000, 90_000);
        let ntp0: u64 = 1000u64 << 32;
        sync.update_audio_sr(ntp0, 48_000);
        sync.update_video_sr(ntp0, 90_000);

        // Video has 120 ms buffering delay while audio has 20 ms -> audio should be delayed smoothly.
        let mut res = None;
        for _ in 0..5 {
            res = sync.compute_delays(
                48_000,
                Duration::from_millis(20),
                90_000,
                Duration::from_millis(120),
            );
        }
        let res = res.unwrap();
        assert!(res.extra_audio_delay >= Duration::from_millis(50));
        assert_eq!(res.extra_video_delay, Duration::ZERO);
    }

    #[test]
    fn cross_modal_av_sync_correlates_across_jitter_reordering_and_packet_loss() {
        let mut av = CrossModalAvSync::default();
        let base_ntp: u64 = 3_950_000_000u64 << 32;

        // 30 fps video (~33.3 ms spacing), delivered out of order with frame 2 dropped by loss.
        let frames = [(0i64, 0u64), (3, 100), (1, 33), (4, 133)];
        for (id, offset_ms) in frames {
            av.record_video_frame(
                id,
                CaptureTimestamp {
                    ntp_time: base_ntp.wrapping_add(ms_ntp(offset_ms)),
                    estimated_clock_offset: None,
                    extrapolated: false,
                },
            );
        }

        // Audio chunk captured at +38 ms correlates cleanly to frame 1 (+33 ms, skew +5 ms).
        let corr = av
            .correlate_audio_chunk(base_ntp.wrapping_add(ms_ntp(38)), None)
            .expect("correlation");
        assert_eq!(corr.video_frame_id, 1);
        assert_eq!(corr.skew_ms, 5);
        assert!(corr.within_lip_sync_window);

        // Audio chunk at +66 ms (where frame 2 was lost) still snaps to nearest frame (+33 ms or
        // +100 ms) within ±45 ms window.
        let lost_corr = av
            .correlate_audio_chunk(base_ntp.wrapping_add(ms_ntp(66)), None)
            .expect("correlation across loss");
        assert!(lost_corr.within_lip_sync_window);
        assert!(lost_corr.skew_ms.abs() <= 35);

        // Spoofed/desynchronized audio 250 ms away fails the lip-sync liveness window.
        let spoof = av
            .correlate_audio_chunk(base_ntp.wrapping_add(ms_ntp(380)), None)
            .expect("out-of-window correlation");
        assert!(!spoof.within_lip_sync_window);
    }

    #[test]
    fn abs_capture_time_direct_lip_sync_works_without_rtcp_sr() {
        let mut sync = StreamSynchronization::new(48_000, 90_000);
        let ntp0: u64 = 3_950_000_000u64 << 32;
        let res = sync.compute_delays_from_abs_capture_time(
            ntp0,
            Duration::from_millis(15),
            ntp0,
            Duration::from_millis(115),
        );
        assert_eq!(res.relative_skew_ms, 100);
        assert_eq!(res.extra_audio_delay, Duration::from_millis(50));
        assert_eq!(res.extra_video_delay, Duration::ZERO);
    }
}
