//! RFC 6464 client-to-mixer audio level (`dBov`) calculation and energy-based voice activity
//! detection (VAD).

use rtci_rtp::extension::audio_level_extension::AudioLevelExtension;

/// Computes the RFC 6464 audio level in `dBov` (`0..=127`, where `0` is full-scale digital
/// `1.0` RMS and `127` is digital silence) for `samples` in `-1.0..=1.0`.
#[must_use]
pub fn audio_level_dbov(samples: &[f32]) -> u8 {
    if samples.is_empty() {
        return 127;
    }
    let mean_sq = samples
        .iter()
        .map(|&s| {
            let v = f64::from(s);
            v * v
        })
        .sum::<f64>()
        / samples.len() as f64;
    if mean_sq <= 1e-13 {
        return 127;
    }
    let rms = mean_sq.sqrt();
    let dbov = (-20.0 * rms.log10()).round();
    dbov.clamp(0.0, 127.0) as u8
}

/// Simple energy-threshold VAD with hangover frames, producing RFC 6464
/// [`AudioLevelExtension`] values for outbound RTP packets.
#[derive(Debug, Clone)]
pub struct AudioLevelMeter {
    /// Maximum `dBov` treated as active speech (default `50`, i.e., -50 dBov).
    pub threshold_dbov: u8,
    /// Number of frames to keep `voice = true` after level drops below threshold.
    pub hangover_frames: u32,
    hangover_left: u32,
}

impl Default for AudioLevelMeter {
    fn default() -> Self {
        Self {
            threshold_dbov: 50,
            hangover_frames: 10,
            hangover_left: 0,
        }
    }
}

impl AudioLevelMeter {
    /// Creates a meter with `threshold_dbov` and `hangover_frames`.
    #[must_use]
    pub fn new(threshold_dbov: u8, hangover_frames: u32) -> Self {
        Self {
            threshold_dbov,
            hangover_frames,
            hangover_left: 0,
        }
    }

    /// Evaluates `samples` and returns an RFC 6464 [`AudioLevelExtension`].
    pub fn measure(&mut self, samples: &[f32]) -> AudioLevelExtension {
        let level = audio_level_dbov(samples);
        let voice = if level <= self.threshold_dbov {
            self.hangover_left = self.hangover_frames;
            true
        } else if self.hangover_left > 0 {
            self.hangover_left -= 1;
            true
        } else {
            false
        };
        AudioLevelExtension { level, voice }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_127_and_full_scale_sine_is_near_3dbov() {
        assert_eq!(audio_level_dbov(&[0.0; 480]), 127);
        let sine: Vec<f32> = (0..480)
            .map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / 48_000.0).sin() as f32)
            .collect();
        let lvl = audio_level_dbov(&sine);
        assert!((2..=4).contains(&lvl), "expected ~3 dBov, got {lvl}");
    }

    #[test]
    fn meter_hangover_holds_voice_flag() {
        let mut meter = AudioLevelMeter::new(50, 2);
        let loud = vec![0.25f32; 480];
        let silent = vec![0.0f32; 480];
        assert!(meter.measure(&loud).voice);
        assert!(meter.measure(&silent).voice);
        assert!(meter.measure(&silent).voice);
        assert!(!meter.measure(&silent).voice);
    }
}
