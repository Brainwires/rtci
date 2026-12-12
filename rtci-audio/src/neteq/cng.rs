//! RFC 3389 Comfort Noise Generator (CNG) with deterministic seeded PRNG and background noise
//! level tracking for DTX/CN periods.

/// Default deterministic seed for [`ComfortNoiseGenerator`] (pure sans-I/O reproducibility).
pub const DEFAULT_CNG_SEED: u64 = 0x5EED_C0FF_EE12_3456;

/// RMS amplitude threshold below which a concealed frame is classified as silent
/// (~`-60 dBov`, used to distinguish `silent_concealed_samples` from active speech PLC).
pub const SILENT_RMS_THRESHOLD: f64 = 1e-3;

/// Deterministic RFC 3389 / DTX Comfort Noise Generator.
///
/// Parses RFC 3389 Silence Insertion Descriptor (SID) packets (noise level in `-dBov` and
/// optional first reflection coefficient for gentle spectral tilt) and tracks the quiet floor
/// of decoded speech so 1-byte Opus DTX packets also produce natural low-level comfort noise.
#[derive(Debug, Clone)]
pub struct ComfortNoiseGenerator {
    /// Deterministic XorShift64 PRNG state.
    rng_state: u64,
    /// Target comfort noise RMS amplitude in linear `0.0..=1.0`.
    target_rms: f32,
    /// Smoothed current RMS gain applied sample-by-sample to prevent step clicks.
    current_rms: f32,
    /// Estimated background noise floor from active speech (used for codec-native DTX).
    background_rms: f32,
    /// First-order AR spectral shaping coefficient (`-0.85..=0.85`).
    filter_coeff: f32,
    /// Previous filter output sample per channel (up to stereo; mono uses index 0).
    prev_out: [f32; 2],
    /// Last RFC 3389 noise level in `-dBov` (`0..=127`, where `127` is digital silence).
    last_sid_level_dbov: u8,
}

impl Default for ComfortNoiseGenerator {
    fn default() -> Self {
        Self::new(DEFAULT_CNG_SEED)
    }
}

impl ComfortNoiseGenerator {
    /// Creates a new comfort noise generator initialized with deterministic `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let state = if seed == 0 { DEFAULT_CNG_SEED } else { seed };
        // Default very quiet -65 dBov comfort noise floor.
        let default_floor = 5.6e-4f32;
        Self {
            rng_state: state,
            target_rms: default_floor,
            current_rms: default_floor,
            background_rms: default_floor,
            filter_coeff: 0.4,
            prev_out: [0.0; 2],
            last_sid_level_dbov: 65,
        }
    }

    /// Updates comfort noise parameters from an RFC 3389 SID payload.
    ///
    /// Byte 0 carries the noise level in `-dBov` (`0..=127`, where `127` is digital silence).
    /// Optional byte 1 carries the first reflection coefficient (`0..=255`, centered at `128`).
    pub fn update_sid(&mut self, sid_payload: &[u8]) {
        let Some(&level_byte) = sid_payload.first() else {
            return;
        };
        let level_dbov = level_byte & 0x7F;
        self.last_sid_level_dbov = level_dbov;
        self.target_rms = if level_dbov >= 127 {
            0.0
        } else {
            // Cap comfort noise at -12 dBov (0.25) to guard against malformed SID bursts.
            (10.0f64.powf(-f64::from(level_dbov) / 20.0).min(0.25)) as f32
        };

        if let Some(&rc0) = sid_payload.get(1) {
            // Map quantized reflection coefficient 0..=255 -> -0.85..=0.85.
            let norm = (f32::from(rc0) - 128.0) / 128.0;
            self.filter_coeff = (norm * 0.85).clamp(-0.85, 0.85);
        }
    }

    /// Selects the tracked background noise level as target for codec-native DTX periods
    /// (such as 1-byte Opus DTX packets that carry no RFC 3389 SID level).
    pub fn use_background_level(&mut self) {
        self.target_rms = self.background_rms;
    }

    /// Observes a decoded audio frame to track the quiet background noise floor.
    pub fn observe_background(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let rms = frame_rms(samples) as f32;
        // Only track quiet frames (< -35 dBov ≈ 0.018) so active speech does not inflate CNG.
        if rms < 0.018 {
            if rms < self.background_rms {
                self.background_rms = 0.8 * self.background_rms + 0.2 * rms;
            } else {
                self.background_rms = 0.98 * self.background_rms + 0.02 * rms;
            }
            self.background_rms = self.background_rms.clamp(1e-5, 0.01);
        }
    }

    /// Returns the last RFC 3389 noise level in `-dBov` (`0..=127`).
    #[must_use]
    pub fn last_sid_level_dbov(&self) -> u8 {
        self.last_sid_level_dbov
    }

    /// Returns the current target comfort noise RMS amplitude (`0.0..=1.0`).
    #[must_use]
    pub fn target_rms(&self) -> f32 {
        self.target_rms
    }

    /// Resets filter memory while keeping the PRNG deterministic.
    pub fn reset_filter(&mut self) {
        self.prev_out = [0.0; 2];
    }

    /// Fills `out` (interleaved `channels`-channel PCM) with spectrally shaped comfort noise.
    ///
    /// Always returns `true` to indicate that generated comfort noise counts as silent
    /// concealment per W3C `RTCInboundRtpStreamStats.silentConcealedSamples`.
    pub fn generate(&mut self, out: &mut [f32], channels: u16) -> bool {
        let ch = usize::from(channels.max(1));
        let frames = out.len() / ch;
        let a = self.filter_coeff;
        // Gain compensation so 1-pole AR(1) filter `y[n] = a*y[n-1] + sqrt(1 - a^2)*x[n]`
        // preserves unit variance of the excitation before scaling by `current_rms`.
        let innov_gain = (1.0 - a * a).max(0.05).sqrt();

        for i in 0..frames {
            // Smooth gain envelope (~2 ms ramp) to avoid amplitude steps.
            self.current_rms = 0.98 * self.current_rms + 0.02 * self.target_rms;
            for c in 0..ch {
                let white = self.next_unit_variance_sample();
                let mem_idx = c.min(1);
                let shaped = a * self.prev_out[mem_idx] + innov_gain * white;
                self.prev_out[mem_idx] = shaped;
                out[i * ch + c] = (shaped * self.current_rms).clamp(-1.0, 1.0);
            }
        }
        true
    }

    /// Generates an approximately Gaussian zero-mean, unit-variance sample (sum of 3 uniform
    /// variates scaled by `sqrt(4) = 2`, variance = 3 * (1/12) * 4 = 1.0) using XorShift64.
    fn next_unit_variance_sample(&mut self) -> f32 {
        let u1 = self.next_uniform_centered();
        let u2 = self.next_uniform_centered();
        let u3 = self.next_uniform_centered();
        2.0 * (u1 + u2 + u3)
    }

    /// Uniform sample in `[-0.5, 0.5)`.
    fn next_uniform_centered(&mut self) -> f32 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        // Use top 24 bits for an exact f32 mantissa in [0.0, 1.0).
        let u = ((x >> 40) as f32) / ((1u32 << 24) as f32);
        u - 0.5
    }
}

/// Computes the RMS amplitude (`0.0..=1.0`) of an `f32` PCM slice.
#[must_use]
pub fn frame_rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = f64::from(s);
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt().clamp(0.0, 1.0)
}

/// Returns `true` if `samples` has RMS amplitude at or below [`SILENT_RMS_THRESHOLD`].
#[must_use]
pub fn is_silent_frame(samples: &[f32]) -> bool {
    frame_rms(samples) <= SILENT_RMS_THRESHOLD
}
