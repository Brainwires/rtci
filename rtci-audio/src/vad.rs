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

/// Configuration for [`TurnTakingDetector`].
#[derive(Debug, Clone, PartialEq)]
pub struct TurnTakingConfig {
    /// Audio sample rate in Hz (e.g. `16_000` or `48_000`).
    pub sample_rate: u32,
    /// Analysis frame duration in milliseconds (typically `20`).
    pub frame_duration_ms: u64,
    /// Minimum SNR margin above the adaptive noise floor in dB required to trigger speech
    /// (default `9.0` dB).
    pub snr_margin_db: f32,
    /// Absolute maximum `dBov` ceiling for silence even in very quiet rooms (default `65.0`,
    /// i.e. `-65 dBov`).
    pub absolute_threshold_dbov: f32,
    /// Maximum normalized zero-crossing rate (`0.0..=1.0`) for voiced/tonal speech
    /// discrimination (default `0.35`; broadband hiss/clicks exceed this).
    pub max_speech_zcr: f32,
    /// Minimum lag-1 normalized autocorrelation (`-1.0..=1.0`, measuring low-frequency spectral
    /// tilt) for speech discrimination (default `0.15`; white noise averages `0.0`).
    pub min_spectral_tilt: f32,
    /// Maximum isolated utterance duration in milliseconds tolerated as a backchannel
    /// (`"uh-huh"`, `"yeah"`) while the assistant is speaking before triggering a full
    /// turn-taking interrupt (default `360` ms).
    pub max_backchannel_ms: u64,
    /// Trailing silence duration in milliseconds corresponding to 1.0 end-of-turn confidence
    /// (default `600` ms).
    pub end_of_turn_silence_ms: u64,
    /// End-of-turn confidence threshold in `(0.0, 1.0]` required to emit
    /// [`TurnEvent::EndOfTurn`] (default `0.75`).
    pub end_of_turn_confidence_threshold: f32,
}

impl Default for TurnTakingConfig {
    fn default() -> Self {
        Self {
            sample_rate: 16_000,
            frame_duration_ms: 20,
            snr_margin_db: 9.0,
            absolute_threshold_dbov: 65.0,
            max_speech_zcr: 0.35,
            min_spectral_tilt: 0.15,
            max_backchannel_ms: 360,
            end_of_turn_silence_ms: 600,
            end_of_turn_confidence_threshold: 0.75,
        }
    }
}

/// Acoustic features measured by [`TurnTakingDetector`] on one audio frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnFrameMetrics {
    /// RFC 6464 audio level in `dBov` (`0..=127`, lower is louder).
    pub level_dbov: u8,
    /// Current adaptive background noise floor estimate in `dBov`.
    pub noise_floor_dbov: f32,
    /// Estimated frame SNR above the adaptive noise floor in dB.
    pub snr_db: f32,
    /// Normalized zero-crossing rate (`0.0..=1.0`).
    pub zero_crossing_rate: f32,
    /// Lag-1 normalized autocorrelation (`-1.0..=1.0`; positive indicates voiced low-frequency tilt).
    pub spectral_tilt: f32,
    /// Whether this frame passed energy + spectral/ZCR speech discrimination.
    pub is_speech: bool,
    /// Current end-of-turn confidence score (`0.0..=1.0`).
    pub end_of_turn_confidence: f32,
}

/// Turn-taking events emitted by [`TurnTakingDetector::process_frame`].
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    /// User started a full conversational turn (or exceeded backchannel duration while
    /// assistant was speaking).
    UserTurnStart {
        /// Start timestamp in milliseconds.
        timestamp_ms: u64,
    },
    /// User uttered a brief backchannel (`"uh-huh"`, `"mhm"`) shorter than
    /// [`TurnTakingConfig::max_backchannel_ms`] while the assistant held the floor;
    /// assistant playback does not need to be aborted.
    Backchannel {
        /// Utterance start timestamp in milliseconds.
        start_ms: u64,
        /// Duration of the brief backchannel in milliseconds.
        duration_ms: u64,
    },
    /// User finished their turn with confidence exceeding
    /// [`TurnTakingConfig::end_of_turn_confidence_threshold`].
    EndOfTurn {
        /// Timestamp in milliseconds when end-of-turn was finalized.
        timestamp_ms: u64,
        /// Total user turn duration in milliseconds.
        duration_ms: u64,
        /// End-of-turn confidence score in `0.0..=1.0`.
        confidence: f32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnState {
    Idle,
    /// Short burst while assistant is speaking; may resolve to Backchannel or escalate to ActiveTurn.
    CandidateBackchannel {
        start_ms: u64,
        speech_ms: u64,
        silence_ms: u64,
    },
    ActiveTurn {
        start_ms: u64,
        speech_ms: u64,
        silence_ms: u64,
    },
}

/// Adaptive spectral-tilt + zero-crossing + energy turn-taking detector with noise-floor
/// tracking, backchannel tolerance, and configurable end-of-turn confidence.
#[derive(Debug, Clone)]
pub struct TurnTakingDetector {
    config: TurnTakingConfig,
    noise_floor_dbov: f32,
    noise_initialized: bool,
    assistant_speaking: bool,
    state: TurnState,
}

impl TurnTakingDetector {
    /// Creates a new [`TurnTakingDetector`] from `config`.
    #[must_use]
    pub fn new(config: TurnTakingConfig) -> Self {
        Self {
            noise_floor_dbov: config.absolute_threshold_dbov.max(70.0),
            config,
            noise_initialized: false,
            assistant_speaking: false,
            state: TurnState::Idle,
        }
    }

    /// Borrows the detector configuration.
    #[must_use]
    pub fn config(&self) -> &TurnTakingConfig {
        &self.config
    }

    /// Updates whether the AI assistant is currently speaking (enables backchannel tolerance for
    /// short user affirmations like `"uh-huh"` without false barge-in).
    pub fn set_assistant_speaking(&mut self, speaking: bool) {
        self.assistant_speaking = speaking;
    }

    /// Returns the current adaptive noise floor estimate in `dBov`.
    #[must_use]
    pub fn noise_floor_dbov(&self) -> f32 {
        self.noise_floor_dbov
    }

    /// Resets the detector state and noise-floor tracker.
    pub fn reset(&mut self) {
        self.noise_floor_dbov = self.config.absolute_threshold_dbov.max(70.0);
        self.noise_initialized = false;
        self.state = TurnState::Idle;
    }

    /// Processes one mono `f32` frame (`-1.0..=1.0`) starting at caller-supplied `timestamp_ms`
    /// and returns acoustic metrics plus any emitted [`TurnEvent`].
    pub fn process_frame(
        &mut self,
        samples: &[f32],
        timestamp_ms: u64,
    ) -> (TurnFrameMetrics, Option<TurnEvent>) {
        let level_dbov = audio_level_dbov(samples);
        let level_f = f32::from(level_dbov);
        let zcr = compute_zcr(samples);
        let tilt = compute_spectral_tilt(samples);

        if !self.noise_initialized {
            self.noise_floor_dbov = level_f.clamp(35.0, 95.0);
            self.noise_initialized = true;
        }

        // Higher SNR means frame level_dbov is numerically lower (louder) than noise_floor_dbov.
        let snr_db = self.noise_floor_dbov - level_f;
        let energy_ok =
            level_f <= self.config.absolute_threshold_dbov && snr_db >= self.config.snr_margin_db;
        let spectral_ok =
            zcr <= self.config.max_speech_zcr && tilt >= self.config.min_spectral_tilt;
        let is_speech = energy_ok && spectral_ok;

        // Asymmetric adaptive noise-floor tracking: adapt quickly toward quieter levels, slowly
        // upward only on non-speech frames so sustained speech never drags the floor up.
        if !is_speech {
            if level_f > self.noise_floor_dbov {
                // Quieter than current estimate -> track down quickly (larger dBov = quieter).
                self.noise_floor_dbov = (self.noise_floor_dbov * 0.85 + level_f * 0.15).min(95.0);
            } else {
                // Louder steady background noise (failed spectral speech check) -> adapt slowly.
                self.noise_floor_dbov = (self.noise_floor_dbov * 0.96 + level_f * 0.04).max(25.0);
            }
        }

        let dt = self.config.frame_duration_ms.max(1);
        let mut emitted = None;
        let mut confidence = 0.0f32;

        match self.state {
            TurnState::Idle => {
                if is_speech {
                    if self.assistant_speaking && self.config.max_backchannel_ms > 0 {
                        self.state = TurnState::CandidateBackchannel {
                            start_ms: timestamp_ms,
                            speech_ms: dt,
                            silence_ms: 0,
                        };
                    } else {
                        self.state = TurnState::ActiveTurn {
                            start_ms: timestamp_ms,
                            speech_ms: dt,
                            silence_ms: 0,
                        };
                        emitted = Some(TurnEvent::UserTurnStart { timestamp_ms });
                    }
                }
            }
            TurnState::CandidateBackchannel {
                start_ms,
                mut speech_ms,
                mut silence_ms,
            } => {
                if is_speech {
                    speech_ms = speech_ms.saturating_add(dt);
                    silence_ms = 0;
                    if speech_ms >= self.config.max_backchannel_ms || !self.assistant_speaking {
                        self.state = TurnState::ActiveTurn {
                            start_ms,
                            speech_ms,
                            silence_ms: 0,
                        };
                        emitted = Some(TurnEvent::UserTurnStart {
                            timestamp_ms: start_ms,
                        });
                    } else {
                        self.state = TurnState::CandidateBackchannel {
                            start_ms,
                            speech_ms,
                            silence_ms,
                        };
                    }
                } else {
                    silence_ms = silence_ms.saturating_add(dt);
                    if silence_ms >= dt.saturating_mul(4) {
                        let duration_ms = timestamp_ms.saturating_sub(start_ms);
                        self.state = TurnState::Idle;
                        emitted = Some(TurnEvent::Backchannel {
                            start_ms,
                            duration_ms,
                        });
                    } else {
                        self.state = TurnState::CandidateBackchannel {
                            start_ms,
                            speech_ms,
                            silence_ms,
                        };
                    }
                }
            }
            TurnState::ActiveTurn {
                start_ms,
                mut speech_ms,
                mut silence_ms,
            } => {
                if is_speech {
                    speech_ms = speech_ms.saturating_add(dt);
                    silence_ms = 0;
                    self.state = TurnState::ActiveTurn {
                        start_ms,
                        speech_ms,
                        silence_ms,
                    };
                } else {
                    silence_ms = silence_ms.saturating_add(dt);
                    let target_silence = self.config.end_of_turn_silence_ms.max(dt) as f32;
                    let silence_ratio = (silence_ms as f32 / target_silence).clamp(0.0, 1.0);
                    // Factor in clean energy drop below threshold for smoother EOT scoring.
                    let quiet_bonus =
                        ((level_f - self.config.absolute_threshold_dbov) / 30.0).clamp(0.0, 0.15);
                    confidence = (silence_ratio * 0.9 + quiet_bonus).clamp(0.0, 1.0);
                    if confidence >= self.config.end_of_turn_confidence_threshold {
                        let end_ts = timestamp_ms.saturating_add(dt);
                        let duration_ms = end_ts.saturating_sub(start_ms);
                        self.state = TurnState::Idle;
                        emitted = Some(TurnEvent::EndOfTurn {
                            timestamp_ms: end_ts,
                            duration_ms,
                            confidence,
                        });
                    } else {
                        self.state = TurnState::ActiveTurn {
                            start_ms,
                            speech_ms,
                            silence_ms,
                        };
                    }
                }
            }
        }

        let metrics = TurnFrameMetrics {
            level_dbov,
            noise_floor_dbov: self.noise_floor_dbov,
            snr_db,
            zero_crossing_rate: zcr,
            spectral_tilt: tilt,
            is_speech,
            end_of_turn_confidence: confidence,
        };
        (metrics, emitted)
    }

    /// Convenience wrapper accepting mono signed 16-bit PCM samples.
    pub fn process_pcm16(
        &mut self,
        pcm: &[i16],
        timestamp_ms: u64,
    ) -> (TurnFrameMetrics, Option<TurnEvent>) {
        let f32_samples: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32_768.0).collect();
        self.process_frame(&f32_samples, timestamp_ms)
    }
}

fn compute_zcr(samples: &[f32]) -> f32 {
    if samples.len() < 2 {
        return 0.0;
    }
    let crossings = samples
        .windows(2)
        .filter(|w| (w[0] >= 0.0 && w[1] < 0.0) || (w[0] < 0.0 && w[1] >= 0.0))
        .count();
    crossings as f32 / (samples.len() - 1) as f32
}

/// Computes lag-1 normalized autocorrelation `sum(x[n] * x[n-1]) / sum(x[n]^2)`.
fn compute_spectral_tilt(samples: &[f32]) -> f32 {
    if samples.len() < 2 {
        return 0.0;
    }
    let mut r0 = 0.0f64;
    let mut r1 = 0.0f64;
    for w in samples.windows(2) {
        let a = f64::from(w[0]);
        let b = f64::from(w[1]);
        r0 += a * a;
        r1 += a * b;
    }
    let last = f64::from(*samples.last().unwrap_or(&0.0));
    r0 += last * last;
    if r0 <= 1e-12 {
        return 0.0;
    }
    (r1 / r0).clamp(-1.0, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech_like_frame(sample_rate: u32, frames: usize, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| {
                let t = i as f64 / f64::from(sample_rate);
                let s = (std::f64::consts::TAU * 220.0 * t).sin() * 0.7
                    + (std::f64::consts::TAU * 440.0 * t).sin() * 0.3;
                (s as f32) * amp
            })
            .collect()
    }

    /// Deterministic pseudo-white noise (high ZCR, near-zero lag-1 autocorrelation).
    fn white_noise_frame(frames: usize, amp: f32) -> Vec<f32> {
        let mut x = 0x1234_5678u32;
        (0..frames)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let norm = (x as f32 / u32::MAX as f32) * 2.0 - 1.0;
                norm * amp
            })
            .collect()
    }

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

    #[test]
    fn turn_taking_rejects_broadband_noise_and_detects_voiced_turn_and_eot() {
        let mut det = TurnTakingDetector::new(TurnTakingConfig {
            sample_rate: 16_000,
            frame_duration_ms: 20,
            end_of_turn_silence_ms: 200,
            end_of_turn_confidence_threshold: 0.75,
            ..TurnTakingConfig::default()
        });
        let noise = white_noise_frame(320, 0.08);
        let speech = speech_like_frame(16_000, 320, 0.35);
        let silence = vec![0.0f32; 320];

        // 15 frames of broadband noise must NOT trigger UserTurnStart.
        for i in 0..15u64 {
            let (m, ev) = det.process_frame(&noise, i * 20);
            assert!(!m.is_speech, "broadband noise falsely flagged as speech");
            assert!(ev.is_none());
        }

        // Voiced speech triggers UserTurnStart immediately.
        let (m_sp, ev_start) = det.process_frame(&speech, 300);
        assert!(m_sp.is_speech);
        assert!(m_sp.spectral_tilt > 0.7);
        assert_eq!(
            ev_start,
            Some(TurnEvent::UserTurnStart { timestamp_ms: 300 })
        );

        // Continue speech for 100 ms.
        for i in 1..=5u64 {
            let (_, ev) = det.process_frame(&speech, 300 + i * 20);
            assert!(ev.is_none());
        }

        // Trailing silence eventually crosses end-of-turn confidence threshold.
        let mut eot = None;
        for i in 0..15u64 {
            let (_, ev) = det.process_frame(&silence, 420 + i * 20);
            if ev.is_some() {
                eot = ev;
                break;
            }
        }
        match eot {
            Some(TurnEvent::EndOfTurn { confidence, .. }) => {
                assert!(confidence >= 0.75);
            }
            other => panic!("expected EndOfTurn, got {other:?}"),
        }
    }

    #[test]
    fn turn_taking_backchannel_tolerance_vs_sustained_barge_in() {
        let mut det = TurnTakingDetector::new(TurnTakingConfig {
            sample_rate: 16_000,
            frame_duration_ms: 20,
            max_backchannel_ms: 200,
            ..TurnTakingConfig::default()
        });
        det.set_assistant_speaking(true);
        let silence = vec![0.0f32; 320];
        let speech = speech_like_frame(16_000, 320, 0.35);

        // Seed quiet noise floor.
        for i in 0..5u64 {
            det.process_frame(&silence, i * 20);
        }

        // Short 100 ms "uh-huh" (5 frames < 200 ms) followed by silence -> Backchannel (NOT UserTurnStart).
        for i in 0..5u64 {
            let (_, ev) = det.process_frame(&speech, 100 + i * 20);
            assert!(ev.is_none());
        }
        let mut got_backchannel = false;
        for i in 0..6u64 {
            if let (_, Some(TurnEvent::Backchannel { .. })) =
                det.process_frame(&silence, 200 + i * 20)
            {
                got_backchannel = true;
            }
        }
        assert!(
            got_backchannel,
            "short utterance should classify as Backchannel"
        );

        // Sustained 240 ms interruption (>= 200 ms) -> escalates to UserTurnStart!
        let mut escalated = false;
        for i in 0..12u64 {
            if let (_, Some(TurnEvent::UserTurnStart { .. })) =
                det.process_frame(&speech, 500 + i * 20)
            {
                escalated = true;
                break;
            }
        }
        assert!(
            escalated,
            "sustained speech during TTS should escalate to UserTurnStart"
        );
    }
}
