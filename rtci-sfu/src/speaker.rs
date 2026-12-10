//! RFC 6464 `AudioLevelExtension` active-speaker detection with EMA smoothing, voice-activity
//! gating, hold-time hysteresis, and top-N dominant-speaker ranking.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rtci::rtp::extension::audio_level_extension::AudioLevelExtension;

/// Configuration for [`ActiveSpeakerDetector`].
#[derive(Debug, Clone, Copy)]
pub struct SpeakerConfig {
    /// Maximum audio level (in dBov, `0..=127`, where `0` is loudest and `127` is digital
    /// silence) considered active speech. Defaults to `55` (-55 dBov).
    pub max_active_level_dbov: u8,
    /// Require the RFC 6464 voice-activity (`V`) bit to be set. Defaults to `false` (accepts
    /// senders that omit VAD and only set level).
    pub require_voice_activity: bool,
    /// Exponential moving average smoothing factor (`0.0..=1.0`, higher responds faster).
    pub ema_alpha: f64,
    /// Minimum margin (in dB) a challenger must beat the current dominant speaker by before
    /// replacing them. Prevents rapid ping-pong between two similarly loud talkers.
    pub switch_margin_db: f64,
    /// Minimum time a dominant speaker holds the floor before a challenger may take over
    /// (unless the current speaker goes silent).
    pub hold_time: Duration,
    /// Time without speech samples after which a participant is treated as silent.
    pub silence_timeout: Duration,
    /// Maximum number of ranked active speakers returned by [`ActiveSpeakerDetector::top_speakers`].
    pub max_top_speakers: usize,
}

impl Default for SpeakerConfig {
    fn default() -> Self {
        Self {
            max_active_level_dbov: 55,
            require_voice_activity: false,
            ema_alpha: 0.35,
            switch_margin_db: 3.0,
            hold_time: Duration::from_millis(600),
            silence_timeout: Duration::from_millis(1200),
            max_top_speakers: 5,
        }
    }
}

/// Event emitted when the active speaker changes.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeakerChange {
    /// New dominant speaker ID, or `None` when everyone is silent.
    pub dominant: Option<String>,
    /// Current ranked active speakers (loudest first, as `(participant_id, smoothed_dbov)`).
    pub active: Vec<(String, f64)>,
}

#[derive(Debug, Clone)]
struct ParticipantLevel {
    smoothed_dbov: f64,
    last_active: Instant,
    last_seen: Instant,
}

/// Tracks per-participant RFC 6464 audio levels and selects the dominant speaker.
#[derive(Debug, Clone)]
pub struct ActiveSpeakerDetector {
    config: SpeakerConfig,
    participants: HashMap<String, ParticipantLevel>,
    dominant: Option<String>,
    dominant_since: Option<Instant>,
}

impl ActiveSpeakerDetector {
    /// Creates a new detector with `config`.
    #[must_use]
    pub fn new(config: SpeakerConfig) -> Self {
        Self {
            config,
            participants: HashMap::new(),
            dominant: None,
            dominant_since: None,
        }
    }

    /// Returns the current dominant speaker ID, if anyone is speaking.
    #[must_use]
    pub fn dominant(&self) -> Option<&str> {
        self.dominant.as_deref()
    }

    /// Removes a participant (e.g., on disconnect). Returns a [`SpeakerChange`] if they were
    /// the dominant speaker.
    pub fn remove(&mut self, participant_id: &str, now: Instant) -> Option<SpeakerChange> {
        self.participants.remove(participant_id);
        if self.dominant.as_deref() == Some(participant_id) {
            self.dominant = None;
            self.dominant_since = None;
            return self.recompute(now, true);
        }
        None
    }

    /// Feeds an RFC 6464 [`AudioLevelExtension`] sample for `participant_id` at `now`.
    /// Returns `Some(SpeakerChange)` if the dominant speaker changed.
    pub fn observe(
        &mut self,
        participant_id: &str,
        ext: AudioLevelExtension,
        now: Instant,
    ) -> Option<SpeakerChange> {
        self.observe_level(participant_id, ext.level, ext.voice, now)
    }

    /// Feeds a raw RFC 6464 level (`0..=127` dBov) and `voice` activity flag.
    pub fn observe_level(
        &mut self,
        participant_id: &str,
        level_dbov: u8,
        voice: bool,
        now: Instant,
    ) -> Option<SpeakerChange> {
        let clamped = f64::from(level_dbov.min(127));
        let is_speech = (!self.config.require_voice_activity || voice)
            && level_dbov <= self.config.max_active_level_dbov;
        let alpha = self.config.ema_alpha.clamp(0.01, 1.0);
        let entry = self
            .participants
            .entry(participant_id.to_owned())
            .or_insert(ParticipantLevel {
                smoothed_dbov: clamped,
                last_active: now,
                last_seen: now,
            });
        entry.smoothed_dbov = alpha * clamped + (1.0 - alpha) * entry.smoothed_dbov;
        entry.last_seen = now;
        if is_speech {
            entry.last_active = now;
        }
        self.recompute(now, false)
    }

    /// Expires silent participants at `now` and returns a [`SpeakerChange`] if the dominant
    /// speaker changed.
    pub fn tick(&mut self, now: Instant) -> Option<SpeakerChange> {
        self.recompute(now, false)
    }

    /// Returns the current top-N active speakers sorted loudest first (lowest dBov).
    #[must_use]
    pub fn top_speakers(&self, now: Instant) -> Vec<(String, f64)> {
        let mut active: Vec<(String, f64)> = self
            .participants
            .iter()
            .filter(|(_, p)| {
                now.saturating_duration_since(p.last_active) <= self.config.silence_timeout
                    && p.smoothed_dbov <= f64::from(self.config.max_active_level_dbov) + 6.0
            })
            .map(|(id, p)| (id.clone(), p.smoothed_dbov))
            .collect();
        active.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        active.truncate(self.config.max_top_speakers);
        active
    }

    fn recompute(&mut self, now: Instant, force_emit: bool) -> Option<SpeakerChange> {
        let active = self.top_speakers(now);
        let loudest = active.first();
        let current_still_active = self
            .dominant
            .as_deref()
            .and_then(|d| active.iter().find(|(id, _)| id == d).map(|(_, lvl)| *lvl));

        let next_dominant: Option<String> = match (loudest, current_still_active) {
            (None, _) => None,
            (Some((top_id, _)), None) => Some(top_id.clone()),
            (Some((top_id, top_lvl)), Some(cur_lvl)) => {
                if self.dominant.as_deref() == Some(top_id.as_str()) {
                    self.dominant.clone()
                } else {
                    let held_enough = self.dominant_since.is_none_or(|since| {
                        now.saturating_duration_since(since) >= self.config.hold_time
                    });
                    if held_enough && top_lvl + self.config.switch_margin_db <= cur_lvl {
                        Some(top_id.clone())
                    } else {
                        self.dominant.clone()
                    }
                }
            }
        };

        if next_dominant != self.dominant || force_emit {
            self.dominant = next_dominant.clone();
            self.dominant_since = next_dominant.as_ref().map(|_| now);
            Some(SpeakerChange {
                dominant: next_dominant,
                active,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_speaker_hysteresis_and_silence_expiry() {
        let t0 = Instant::now();
        let mut det = ActiveSpeakerDetector::new(SpeakerConfig::default());

        // Alice speaks at -20 dBov -> becomes dominant immediately.
        let ch = det.observe_level("alice", 20, true, t0).unwrap();
        assert_eq!(ch.dominant.as_deref(), Some("alice"));

        // Bob speaks slightly louder (-18 dBov) within hold_time -> Alice keeps floor.
        assert!(
            det.observe_level("bob", 18, true, t0 + Duration::from_millis(200))
                .is_none()
        );
        assert_eq!(det.dominant(), Some("alice"));

        // After hold_time, Bob speaks significantly louder (-10 dBov) -> Bob takes floor.
        let ch = det
            .observe_level("bob", 10, true, t0 + Duration::from_millis(700))
            .unwrap();
        assert_eq!(ch.dominant.as_deref(), Some("bob"));

        // After silence_timeout with no speech -> nobody is dominant.
        let ch = det.tick(t0 + Duration::from_secs(3)).unwrap();
        assert_eq!(ch.dominant, None);
    }
}
