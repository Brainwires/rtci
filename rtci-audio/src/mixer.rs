//! Server-side N-minus-1 audio mixer with top-K loudest speaker selection, soft-clipping
//! limiter, and RFC 6465 CSRC audio-level metadata.
//!
//! Designed for MCU / SFU / voice-AI conference mixing at 16 kHz, 24 kHz, or 48 kHz:
//! - Tracks `N` concurrent participant PCM16 streams keyed by RTP SSRC.
//! - Automatically selects the top-`K` loudest active speakers (`max_mixed_sources`, default 4)
//!   to prevent noise-floor buildup in large rooms.
//! - Computes true **N-minus-1 mixes** via [`AudioMixer::mix_for`], excluding the recipient's
//!   own SSRC so speakers never hear their own echo.
//! - Applies a smooth `tanh`-knee soft-clipping limiter so simultaneous loud speakers compress
//!   cleanly without integer wrap or harsh hard-clipping artifacts.
//! - Emits RFC 6465 CSRC `(ssrc, dbov)` pairs ready to stamp directly onto outbound RTP packets
//!   via [`MixedFrame::stamp_rtp_header`].

use std::collections::BTreeMap;

use crate::vad::audio_level_dbov;
use crate::{FRAME_20MS, SAMPLE_RATE};

/// Default maximum number of simultaneous active speakers mixed into one output frame.
pub const DEFAULT_MAX_MIXED_SOURCES: usize = 4;

/// Default RFC 6464/6465 noise gate threshold in `dBov` (frames quieter than `-70 dBov` are
/// excluded from mixing to avoid summing silent noise floors).
pub const DEFAULT_MIXER_NOISE_GATE_DBOV: u8 = 70;

/// Default normalized soft-clipping knee (`0.85` of full scale); below the knee mixing is
/// strictly linear with zero harmonic distortion.
pub const DEFAULT_SOFT_CLIP_KNEE: f32 = 0.85;

/// Configuration for [`AudioMixer`].
#[derive(Debug, Clone, PartialEq)]
pub struct AudioMixerConfig {
    /// Audio sample rate in Hz (e.g., `48_000` or `16_000`).
    pub sample_rate: u32,
    /// Number of mono PCM16 samples per mixing frame (e.g., `960` for 20 ms at 48 kHz,
    /// `320` for 20 ms at 16 kHz).
    pub frame_samples: usize,
    /// Maximum number of loudest active speakers mixed into any output frame (default `4`).
    pub max_mixed_sources: usize,
    /// Maximum `dBov` (`0..=127`) considered active audio; quieter sources are gated out
    /// (default `70`, i.e. `-70 dBov`).
    pub noise_gate_dbov: u8,
    /// Normalized soft-clipping limiter knee in `(0.0, 1.0)` (default `0.85`).
    pub soft_clip_knee: f32,
}

impl Default for AudioMixerConfig {
    fn default() -> Self {
        Self {
            sample_rate: SAMPLE_RATE,
            frame_samples: FRAME_20MS,
            max_mixed_sources: DEFAULT_MAX_MIXED_SOURCES,
            noise_gate_dbov: DEFAULT_MIXER_NOISE_GATE_DBOV,
            soft_clip_knee: DEFAULT_SOFT_CLIP_KNEE,
        }
    }
}

impl AudioMixerConfig {
    /// Creates a 20 ms mixing configuration for `sample_rate` Hz (e.g., `16_000` or `48_000`).
    #[must_use]
    pub fn for_20ms(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            frame_samples: ((u64::from(sample_rate) * 20) / 1_000) as usize,
            ..Self::default()
        }
    }
}

/// Output of one [`AudioMixer`] mixing operation, containing soft-limited PCM16 samples and
/// RFC 6465 CSRC `(ssrc, dbov)` contributor audio levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MixedFrame {
    /// Mixed mono signed 16-bit PCM samples (`len == config.frame_samples`).
    pub pcm: Vec<i16>,
    /// Contributing sources ordered loudest-first as `(csrc_ssrc, dbov_level)` where
    /// `dbov_level` is in `0..=127` (lower is louder, per RFC 6465 §3).
    pub csrcs: Vec<(u32, u8)>,
}

impl MixedFrame {
    /// Returns the ordered list of contributing SSRC identifiers for `rtp::Header::csrc`.
    #[must_use]
    pub fn csrc_ids(&self) -> Vec<u32> {
        self.csrcs.iter().map(|&(ssrc, _)| ssrc).collect()
    }

    /// Encodes the RFC 6465 §3 mixer-to-client audio-level header extension payload
    /// (`urn:ietf:params:rtp-hdrext:csrc-audio-level`): one byte per CSRC with bit 7 = `0`
    /// and bits 6..0 = `level & 0x7F`, in exact CSRC order (capped at RFC 3550's 15 CSRCs).
    #[must_use]
    pub fn rfc6465_extension_payload(&self) -> Vec<u8> {
        self.csrcs
            .iter()
            .take(15)
            .map(|&(_, level)| level.min(127) & 0x7F)
            .collect()
    }

    /// Stamps this mixed frame's CSRC list and RFC 6465 mixer-to-client audio-level header
    /// extension directly onto `header`.
    pub fn stamp_rtp_header(
        &self,
        header: &mut rtci_rtp::header::Header,
        csrc_audio_level_ext_id: u8,
    ) -> Result<(), rtci_rtp::Error> {
        header.csrc = self.csrcs.iter().take(15).map(|&(ssrc, _)| ssrc).collect();
        let ext = self.rfc6465_extension_payload();
        if !ext.is_empty() {
            header.set_extension(csrc_audio_level_ext_id, ext.into())?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ParticipantFrame {
    /// Normalized mono samples for the current mixing interval.
    samples_f32: Vec<f32>,
    /// Measured RFC 6464/6465 audio level in `dBov` (`0..=127`).
    level_dbov: u8,
}

/// Sans-I/O server-side N-minus-1 audio mixer supporting top-K speaker selection, soft-clipping,
/// and RFC 6465 CSRC audio-level generation.
#[derive(Debug, Clone)]
pub struct AudioMixer {
    config: AudioMixerConfig,
    /// Active participant frames for the current mixing tick, keyed deterministically by SSRC.
    frames: BTreeMap<u32, ParticipantFrame>,
    /// Pre-sorted `(level_dbov, ssrc)` ranking of active non-gated speakers for the current tick.
    ranked_active: Vec<(u8, u32)>,
    ranking_dirty: bool,
}

impl AudioMixer {
    /// Creates a new [`AudioMixer`] from `config`.
    #[must_use]
    pub fn new(config: AudioMixerConfig) -> Self {
        let mut cfg = config;
        cfg.max_mixed_sources = cfg.max_mixed_sources.min(15);
        cfg.noise_gate_dbov = cfg.noise_gate_dbov.min(127);
        cfg.soft_clip_knee = cfg.soft_clip_knee.clamp(0.1, 0.99);
        Self {
            config: cfg,
            frames: BTreeMap::new(),
            ranked_active: Vec::new(),
            ranking_dirty: true,
        }
    }

    /// Borrows the mixer configuration.
    #[must_use]
    pub fn config(&self) -> &AudioMixerConfig {
        &self.config
    }

    /// Submits (or replaces) a participant's PCM16 frame for the current mixing tick.
    ///
    /// Frames shorter than [`AudioMixerConfig::frame_samples`] are zero-padded; longer frames
    /// are truncated to `frame_samples`.
    pub fn push_frame(&mut self, participant_ssrc: u32, pcm: &[i16]) {
        let n = self.config.frame_samples;
        let mut samples_f32 = Vec::with_capacity(n);
        let copy_len = pcm.len().min(n);
        for &s in &pcm[..copy_len] {
            samples_f32.push(f32::from(s) / 32_768.0);
        }
        if copy_len < n {
            samples_f32.resize(n, 0.0);
        }
        let level_dbov = audio_level_dbov(&samples_f32);
        self.frames.insert(
            participant_ssrc,
            ParticipantFrame {
                samples_f32,
                level_dbov,
            },
        );
        self.ranking_dirty = true;
    }

    /// Removes a participant's buffered frame from the current tick.
    pub fn remove_participant(&mut self, participant_ssrc: u32) {
        if self.frames.remove(&participant_ssrc).is_some() {
            self.ranking_dirty = true;
        }
    }

    /// Clears all buffered participant frames to begin the next 20 ms mixing tick.
    pub fn clear_frames(&mut self) {
        self.frames.clear();
        self.ranked_active.clear();
        self.ranking_dirty = false;
    }

    /// Returns the number of participants with frames submitted in the current tick.
    #[must_use]
    pub fn participant_count(&self) -> usize {
        self.frames.len()
    }

    /// Computes a true **N-minus-1** mix for `recipient_ssrc`: selects up to
    /// [`AudioMixerConfig::max_mixed_sources`] loudest active speakers excluding
    /// `recipient_ssrc`, mixes them with soft-clipping limiting, and returns the resulting
    /// [`MixedFrame`] with RFC 6465 CSRC audio levels.
    pub fn mix_for(&mut self, recipient_ssrc: u32) -> MixedFrame {
        self.mix_excluding(Some(recipient_ssrc))
    }

    /// Computes a full top-K mix including all active speakers (suitable for recording,
    /// broadcast egress, or silent listeners).
    pub fn mix_all(&mut self) -> MixedFrame {
        self.mix_excluding(None)
    }

    fn ensure_ranked(&mut self) {
        if !self.ranking_dirty {
            return;
        }
        self.ranked_active.clear();
        let gate = self.config.noise_gate_dbov;
        for (&ssrc, frame) in &self.frames {
            if frame.level_dbov <= gate && frame.level_dbov < 127 {
                self.ranked_active.push((frame.level_dbov, ssrc));
            }
        }
        // Sort loudest first (lowest dBov first), deterministic tie-break by SSRC.
        self.ranked_active.sort_unstable();
        self.ranking_dirty = false;
    }

    fn mix_excluding(&mut self, exclude_ssrc: Option<u32>) -> MixedFrame {
        self.ensure_ranked();

        let max_k = self.config.max_mixed_sources;
        let mut selected: Vec<(u32, u8)> = Vec::with_capacity(max_k);
        for &(level_dbov, ssrc) in &self.ranked_active {
            if Some(ssrc) == exclude_ssrc {
                continue;
            }
            selected.push((ssrc, level_dbov));
            if selected.len() >= max_k {
                break;
            }
        }

        let n = self.config.frame_samples;
        if selected.is_empty() {
            return MixedFrame {
                pcm: vec![0i16; n],
                csrcs: Vec::new(),
            };
        }

        let mut acc = vec![0.0f32; n];
        for &(ssrc, _) in &selected {
            if let Some(frame) = self.frames.get(&ssrc) {
                for (dst, &src) in acc.iter_mut().zip(frame.samples_f32.iter()) {
                    *dst += src;
                }
            }
        }

        let knee = self.config.soft_clip_knee;
        let pcm: Vec<i16> = acc
            .into_iter()
            .map(|sample| {
                let limited = soft_clip_sample(sample, knee);
                (limited.clamp(-1.0, 1.0) * 32_767.0).round() as i16
            })
            .collect();

        MixedFrame {
            pcm,
            csrcs: selected,
        }
    }
}

/// Smooth soft-clipping limiter: strictly linear (`y = x`) for `|x| <= knee`, and smoothly
/// compresses excursions above `knee` via `tanh` asymptotically toward `±1.0` without
/// integer wrap or hard clipping.
#[inline]
#[must_use]
pub fn soft_clip_sample(x: f32, knee: f32) -> f32 {
    let abs_x = x.abs();
    if abs_x <= knee {
        return x;
    }
    let headroom = (1.0 - knee).max(1e-4);
    let excess = (abs_x - knee) / headroom;
    let compressed = knee + headroom * excess.tanh();
    compressed.copysign(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(sample_rate: u32, freq_hz: f64, amplitude: f64, frames: usize) -> Vec<i16> {
        (0..frames)
            .map(|i| {
                let phase = std::f64::consts::TAU * freq_hz * (i as f64) / f64::from(sample_rate);
                (phase.sin() * amplitude * 32_767.0).round() as i16
            })
            .collect()
    }

    fn rms(pcm: &[i16]) -> f64 {
        let sum_sq: f64 = pcm
            .iter()
            .map(|&s| {
                let v = f64::from(s) / 32_768.0;
                v * v
            })
            .sum();
        (sum_sq / pcm.len().max(1) as f64).sqrt()
    }

    #[test]
    fn n_minus_1_excludes_speaker_from_own_mix() {
        let mut mixer = AudioMixer::new(AudioMixerConfig::for_20ms(16_000));
        let alice = tone(16_000, 440.0, 0.3, 320);
        let bob = tone(16_000, 880.0, 0.2, 320);

        mixer.push_frame(0x1001, &alice);
        mixer.push_frame(0x2002, &bob);

        // Alice hears ONLY Bob (never herself).
        let for_alice = mixer.mix_for(0x1001);
        assert_eq!(for_alice.csrc_ids(), vec![0x2002]);
        for (a, b) in for_alice.pcm.iter().zip(bob.iter()) {
            assert!((i32::from(*a) - i32::from(*b)).abs() <= 2);
        }

        // Bob hears ONLY Alice (never himself).
        let for_bob = mixer.mix_for(0x2002);
        assert_eq!(for_bob.csrc_ids(), vec![0x1001]);
        for (a, b) in for_bob.pcm.iter().zip(alice.iter()) {
            assert!((i32::from(*a) - i32::from(*b)).abs() <= 2);
        }

        // Silent listener hears both Alice (louder) and Bob, ordered loudest-first.
        let for_listener = mixer.mix_for(0x9999);
        assert_eq!(for_listener.csrc_ids(), vec![0x1001, 0x2002]);
        assert!(for_listener.csrcs[0].1 < for_listener.csrcs[1].1);
    }

    #[test]
    fn top_k_selection_limits_sources_and_promotes_next_loudest_for_excluded_speaker() {
        let cfg = AudioMixerConfig {
            max_mixed_sources: 3,
            ..AudioMixerConfig::for_20ms(16_000)
        };
        let mut mixer = AudioMixer::new(cfg);

        // 6 speakers with strictly descending loudness + 1 silent participant.
        let amplitudes = [0.60, 0.45, 0.30, 0.20, 0.10, 0.05];
        for (idx, &amp) in amplitudes.iter().enumerate() {
            let ssrc = 100 + idx as u32;
            let pcm = tone(16_000, 300.0 + (idx as f64) * 150.0, amp, 320);
            mixer.push_frame(ssrc, &pcm);
        }
        mixer.push_frame(999, &vec![0i16; 320]);

        // Listener gets top 3 loudest: 100, 101, 102.
        let all = mixer.mix_all();
        assert_eq!(all.csrc_ids(), vec![100, 101, 102]);

        // Speaker 100 (loudest) is excluded from own mix, so 103 is promoted to fill top-3!
        let for_100 = mixer.mix_for(100);
        assert_eq!(for_100.csrc_ids(), vec![101, 102, 103]);
    }

    #[test]
    fn soft_clipping_prevents_wrap_when_multiple_loud_speakers_sum() {
        let mut mixer = AudioMixer::new(AudioMixerConfig::for_20ms(16_000));
        // Four in-phase 0.8-amplitude sine waves sum to 3.2x full scale!
        let loud = tone(16_000, 500.0, 0.8, 320);
        for ssrc in 1..=4 {
            mixer.push_frame(ssrc, &loud);
        }
        let mixed = mixer.mix_all();
        assert_eq!(mixed.csrcs.len(), 4);

        // Check sign consistency with the input wave (no i16 wrap-around!) and smooth ceiling.
        for (&src, &out) in loud.iter().zip(mixed.pcm.iter()) {
            if src > 100 {
                assert!(out > 0, "positive peak wrapped to {out}");
            } else if src < -100 {
                assert!(out < 0, "negative peak wrapped to {out}");
            }
        }
        assert!(rms(&mixed.pcm) > 0.65);

        // Verify RFC 6465 header stamping onto an rtci_rtp::header::Header.
        let mut hdr = rtci_rtp::header::Header {
            version: 2,
            ..Default::default()
        };
        mixed.stamp_rtp_header(&mut hdr, 2).expect("stamp RFC 6465");
        assert_eq!(hdr.csrc, vec![1, 2, 3, 4]);
        let ext = hdr.get_extension(2).expect("RFC 6465 extension present");
        assert_eq!(ext.len(), 4);
        assert_eq!(ext.as_ref(), mixed.rfc6465_extension_payload().as_slice());
        // All levels should be valid RFC 6465 bytes (bit 7 == 0, level < 10 dBov for 0.8 amp).
        for &b in ext.as_ref() {
            assert_eq!(b & 0x80, 0);
            assert!(b <= 10);
        }
    }

    #[test]
    fn memory_churn_soak_10000_frames_with_continuous_speaker_churn() {
        let cfg = AudioMixerConfig {
            max_mixed_sources: 4,
            ..AudioMixerConfig::for_20ms(16_000)
        };
        let mut mixer = AudioMixer::new(cfg);
        let frames_pool: Vec<Vec<i16>> = (0..8)
            .map(|i| {
                tone(
                    16_000,
                    250.0 + (i as f64) * 110.0,
                    0.15 + (i as f64) * 0.08,
                    320,
                )
            })
            .collect();
        let silence = vec![0i16; 320];

        let mut next_ssrc = 1u32;
        let mut active_ssrcs: Vec<u32> = Vec::new();
        let mut peak_ranked_cap = 0usize;

        // 10,000 mixing ticks (~200 seconds of conference audio) with continuous speaker joins,
        // departures, silence gating, and N-minus-1 mixing.
        for tick in 0..10_000usize {
            // Churn speakers every tick: retire oldest when > 8, introduce a fresh SSRC.
            if active_ssrcs.len() >= 8 {
                let departed = active_ssrcs.remove(0);
                mixer.remove_participant(departed);
            }
            let joined = next_ssrc;
            next_ssrc = next_ssrc.wrapping_add(1).max(1);
            active_ssrcs.push(joined);

            // Submit fresh frames for all currently active speakers (mix of loud + silent).
            for (idx, &ssrc) in active_ssrcs.iter().enumerate() {
                if (tick + idx) % 5 == 0 {
                    mixer.push_frame(ssrc, &silence);
                } else {
                    mixer.push_frame(ssrc, &frames_pool[(tick + idx) % frames_pool.len()]);
                }
            }

            assert!(mixer.participant_count() <= 8);
            let all = mixer.mix_all();
            assert_eq!(all.pcm.len(), 320);
            assert!(all.csrcs.len() <= 4);

            // Sample N-minus-1 mix for the first active speaker.
            if let Some(&first) = active_ssrcs.first() {
                let n_minus_1 = mixer.mix_for(first);
                assert_eq!(n_minus_1.pcm.len(), 320);
                assert!(n_minus_1.csrcs.len() <= 4);
                assert!(!n_minus_1.csrc_ids().contains(&first));
            }

            peak_ranked_cap = peak_ranked_cap.max(mixer.ranked_active.capacity());
            assert!(
                mixer.ranked_active.len() <= 8,
                "ranked_active grew unexpectedly: {}",
                mixer.ranked_active.len()
            );

            // Clear frame buffer at end of 20 ms tick (normal MCU cadence).
            mixer.clear_frames();
            assert_eq!(mixer.participant_count(), 0);
            assert!(mixer.frames.is_empty());
            assert!(mixer.ranked_active.is_empty());
        }

        // Internal ranking scratch capacity must stay strictly bounded by peak active speakers
        // rather than growing linearly with the 10,000 unique SSRCs seen.
        assert!(
            peak_ranked_cap <= 32,
            "unbounded ranked_active capacity growth detected: {peak_ranked_cap}"
        );
    }
}
