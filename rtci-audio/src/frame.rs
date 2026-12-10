//! Raw PCM audio frames and channel downmixing.

/// A block of PCM audio: interleaved `f32` samples in `-1.0..=1.0`.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioFrame {
    /// Sample rate in Hz (e.g., `48_000`).
    pub sample_rate: u32,
    /// Number of interleaved channels (`1` for mono, `2` for stereo).
    pub channels: u16,
    /// `channels` samples per sample time, interleaved.
    pub samples: Vec<f32>,
}

impl AudioFrame {
    /// Creates a mono frame at `sample_rate`.
    #[must_use]
    pub fn mono(sample_rate: u32, samples: Vec<f32>) -> Self {
        Self {
            sample_rate,
            channels: 1,
            samples,
        }
    }

    /// Creates a mono frame from signed 16-bit PCM samples (`i16`).
    #[must_use]
    pub fn from_i16_mono(sample_rate: u32, pcm: &[i16]) -> Self {
        Self {
            sample_rate,
            channels: 1,
            samples: pcm.iter().map(|&s| f32::from(s) / 32_768.0).collect(),
        }
    }

    /// Converts interleaved `f32` samples to clamped signed 16-bit PCM (`i16`).
    #[must_use]
    pub fn to_i16(&self) -> Vec<i16> {
        self.samples
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            .collect()
    }

    /// Sample times in the frame (samples per channel).
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }

    /// The frame's length in time.
    #[must_use]
    pub fn duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(
            self.frames() as f64 / f64::from(self.sample_rate.max(1)),
        )
    }

    /// Mix the channels down to one (their mean), appending to `out`.
    pub fn downmix_into(&self, out: &mut Vec<f32>) {
        downmix(&self.samples, usize::from(self.channels), out);
    }
}

/// Mix interleaved `channels`-channel audio down to mono (the channels' mean), appending.
pub fn downmix(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        0 | 1 => out.extend_from_slice(interleaved),
        n => out.extend(
            interleaved
                .chunks_exact(n)
                .map(|c| c.iter().sum::<f32>() / n as f32),
        ),
    }
}
