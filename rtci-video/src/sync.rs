//! Audio-video lip-sync (`StreamSynchronization`) using RFC 3550 RTCP Sender Report
//! NTP↔RTP timestamp mappings (video pipeline phase 5).
//!
//! Computes smooth bounded playout delay adjustments so audio and video streams sharing the
//! same CNAME render in sync without abrupt jumps (following libwebrtc's
//! `StreamSynchronization`).

use std::time::Duration;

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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
