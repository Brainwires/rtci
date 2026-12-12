//! Pitch-synchronous WSOLA (Waveform Similarity Overlap-Add) time-stretching and smooth
//! concealment-to-speech merging on interleaved `f32` PCM.

use std::f64::consts::PI;

/// Result of an [`accelerate`] or [`preemptive_expand`] time-stretch operation.
#[derive(Debug, Clone)]
pub struct TimeStretchResult {
    /// Stretched interleaved `f32` PCM samples.
    pub output: Vec<f32>,
    /// Number of samples per channel removed (for [`accelerate`]) or inserted (for
    /// [`preemptive_expand`]).
    pub samples_changed: usize,
    /// Pitch period (in samples per channel) chosen by normalized cross-correlation.
    pub pitch_period: usize,
}

/// Finds the best pitch period `L` (in frames per channel) in `[min_lag, max_lag]` maximizing
/// normalized cross-correlation between the trailing window and the window `L` frames earlier.
fn find_pitch_period(
    input: &[f32],
    sample_rate: u32,
    channels: usize,
    max_allowed_lag: usize,
) -> usize {
    let frames = input.len() / channels;
    let min_lag = ((sample_rate as usize) / 500).max(8);
    let max_lag = ((sample_rate as usize) / 50)
        .min(max_allowed_lag)
        .min(frames / 2);

    if max_lag <= min_lag || frames < min_lag * 2 {
        return min_lag.min(frames / 2).max(1);
    }

    // Correlation template length: up to 10 ms or remaining headroom.
    let window = ((sample_rate as usize) / 100)
        .min(frames - max_lag)
        .max(min_lag.min(frames - max_lag));
    let tail_start = frames - window;
    let step = if sample_rate >= 32_000 { 2 } else { 1 };

    let score = |lag: usize| -> f64 {
        let ref_start = tail_start - lag;
        let mut num = 0.0f64;
        let mut e1 = 0.0f64;
        let mut e2 = 0.0f64;
        for i in 0..window {
            // Mix channels lightly (channel 0 for mono, mean for stereo) for pitch correlation.
            let (a, b) = if channels == 1 {
                (
                    f64::from(input[tail_start + i]),
                    f64::from(input[ref_start + i]),
                )
            } else {
                let mut sa = 0.0f64;
                let mut sb = 0.0f64;
                for c in 0..channels {
                    sa += f64::from(input[(tail_start + i) * channels + c]);
                    sb += f64::from(input[(ref_start + i) * channels + c]);
                }
                (sa, sb)
            };
            num += a * b;
            e1 += a * a;
            e2 += b * b;
        }
        let denom = (e1 * e2).sqrt();
        if denom > 1e-9 { num / denom } else { 0.0 }
    };

    let mut best_lag = min_lag;
    let mut best_corr = f64::NEG_INFINITY;

    let mut lag = min_lag;
    while lag <= max_lag {
        let c = score(lag);
        if c > best_corr {
            best_corr = c;
            best_lag = lag;
        }
        lag += step;
    }

    if step > 1 {
        let lo = best_lag.saturating_sub(step).max(min_lag);
        let hi = (best_lag + step).min(max_lag);
        for cand in lo..=hi {
            let c = score(cand);
            if c > best_corr {
                best_corr = c;
                best_lag = cand;
            }
        }
    }

    best_lag.max(1)
}

/// Shortens `input` by removing one pitch period using pitch-synchronous Hanning overlap-add
/// (WSOLA Accelerate).
///
/// Requires at least two minimum pitch periods (`>= 4 ms` of audio). If `input` is shorter than
/// that, returns a copy of `input` with `samples_changed == 0`.
#[must_use]
pub fn accelerate(input: &[f32], sample_rate: u32, channels: u16) -> TimeStretchResult {
    let ch = usize::from(channels.max(1));
    let frames = input.len() / ch;
    let min_lag = ((sample_rate as usize) / 500).max(8);

    if frames < min_lag * 2 {
        return TimeStretchResult {
            output: input.to_vec(),
            samples_changed: 0,
            pitch_period: 0,
        };
    }

    // Cap lag to half the input so both segments `[frames - 2*L .. frames - L]` and
    // `[frames - L .. frames]` fit cleanly inside `input`.
    let lag = find_pitch_period(input, sample_rate, ch, frames / 2);
    let out_frames = frames - lag;
    let mut output = Vec::with_capacity(out_frames * ch);

    let prefix_frames = frames - 2 * lag;
    output.extend_from_slice(&input[..prefix_frames * ch]);

    // Raised-cosine (Hanning) crossfade from `[prefix .. prefix + lag]` into `[prefix + lag .. frames]`.
    let denom = lag as f64;
    for i in 0..lag {
        let w = (0.5 * (1.0 - (PI * (i as f64 + 0.5) / denom).cos())) as f32;
        let inv_w = 1.0 - w;
        let a_base = (prefix_frames + i) * ch;
        let b_base = (prefix_frames + lag + i) * ch;
        for c in 0..ch {
            output.push(inv_w * input[a_base + c] + w * input[b_base + c]);
        }
    }

    TimeStretchResult {
        output,
        samples_changed: lag,
        pitch_period: lag,
    }
}

/// Lengthens `input` by inserting one pitch period using pitch-synchronous Hanning overlap-add
/// (WSOLA Preemptive Expand).
///
/// Requires at least two minimum pitch periods (`>= 4 ms` of audio). If `input` is shorter than
/// that, returns a copy of `input` with `samples_changed == 0`.
#[must_use]
pub fn preemptive_expand(input: &[f32], sample_rate: u32, channels: u16) -> TimeStretchResult {
    let ch = usize::from(channels.max(1));
    let frames = input.len() / ch;
    let min_lag = ((sample_rate as usize) / 500).max(8);

    if frames < min_lag * 2 {
        return TimeStretchResult {
            output: input.to_vec(),
            samples_changed: 0,
            pitch_period: 0,
        };
    }

    let lag = find_pitch_period(input, sample_rate, ch, frames / 2);
    let out_frames = frames + lag;
    let mut output = Vec::with_capacity(out_frames * ch);

    // 1. Copy `[0 .. frames - lag]` unchanged.
    let split = frames - lag;
    output.extend_from_slice(&input[..split * ch]);

    // 2. Crossfade `[frames - lag .. frames]` (weight 1 -> 0) into `[frames - 2*lag .. frames - lag]`
    //    (weight 0 -> 1). On a periodic signal of period `lag`, both slices are identical and both
    //    boundaries remain C1-continuous.
    let denom = lag as f64;
    for i in 0..lag {
        let w = (0.5 * (1.0 - (PI * (i as f64 + 0.5) / denom).cos())) as f32;
        let inv_w = 1.0 - w;
        let a_base = (split + i) * ch;
        let b_base = (split - lag + i) * ch;
        for c in 0..ch {
            output.push(inv_w * input[a_base + c] + w * input[b_base + c]);
        }
    }

    // 3. Append the final pitch period `[frames - lag .. frames]`.
    output.extend_from_slice(&input[split * ch..frames * ch]);

    TimeStretchResult {
        output,
        samples_changed: lag,
        pitch_period: lag,
    }
}

/// Extrapolates a short smooth continuation of `extrap_frames` samples per channel from the end of
/// `history` without mutating any codec decoder state, used to supply the fade-out tail for
/// [`merge`].
#[must_use]
pub fn extrapolate_tail(
    history: &[f32],
    extrap_frames: usize,
    sample_rate: u32,
    channels: u16,
) -> Vec<f32> {
    let ch = usize::from(channels.max(1));
    let hist_frames = history.len() / ch;
    let mut out = vec![0.0f32; extrap_frames * ch];
    if hist_frames == 0 || extrap_frames == 0 {
        return out;
    }

    let lag = if hist_frames >= ((sample_rate as usize) / 500).max(8) * 2 {
        find_pitch_period(history, sample_rate, ch, hist_frames / 2).min(hist_frames)
    } else {
        hist_frames
    };
    let start = hist_frames - lag;
    for i in 0..extrap_frames {
        let src = start + (i % lag);
        for c in 0..ch {
            out[i * ch + c] = history[src * ch + c];
        }
    }
    out
}

/// Smoothly transitions from a concealment or comfort-noise continuation (`prev_continuation`)
/// into newly decoded speech (`decoded`) using a raised-cosine (Hanning) crossfade, eliminating
/// clicks at Expand/CNG → Normal boundaries.
///
/// The returned buffer has the same length as `decoded`.
#[must_use]
pub fn merge(
    prev_continuation: &[f32],
    decoded: &[f32],
    sample_rate: u32,
    channels: u16,
) -> Vec<f32> {
    let ch = usize::from(channels.max(1));
    let dec_frames = decoded.len() / ch;
    let prev_frames = prev_continuation.len() / ch;
    if dec_frames == 0 || prev_frames == 0 {
        return decoded.to_vec();
    }

    // 5 ms raised-cosine crossfade (240 samples at 48 kHz, 40 samples at 8 kHz), clamped to
    // available frames.
    let target_fade = ((sample_rate as usize) * 5 / 1000).max(4);
    let fade_frames = target_fade.min(dec_frames).min(prev_frames);

    let mut out = decoded.to_vec();
    let denom = fade_frames as f64;
    for i in 0..fade_frames {
        let w = (0.5 * (1.0 - (PI * (i as f64 + 0.5) / denom).cos())) as f32;
        let inv_w = 1.0 - w;
        for c in 0..ch {
            out[i * ch + c] = inv_w * prev_continuation[i * ch + c] + w * decoded[i * ch + c];
        }
    }
    out
}
