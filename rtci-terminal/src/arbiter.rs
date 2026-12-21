//! Deterministic multi-room microphone floor arbitration and echo-ducking state machine.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::protocol::{RoomId, TerminalId};

/// Tuning parameters for [`MultiRoomMicArbiter`].
#[derive(Debug, Clone, PartialEq)]
pub struct ArbiterConfig {
    /// Minimum smoothed audio level (in signed dBov, `-127..=0`, where `0` is loudest) required
    /// alongside voice activity to claim the floor.
    pub speech_threshold_dbov: i8,
    /// Minimum effective score margin (in dB) a challenger must hold over the current winner to
    /// preempt the floor before `hold_duration` elapses.
    pub switch_margin_db: f32,
    /// Anti-flapping hold window after a terminal claims the floor.
    pub hold_duration: Duration,
    /// Silence window after which an inactive winner releases the floor.
    pub silence_release: Duration,
    /// Window (milliseconds) within which an earlier acoustic `capture_time_ms` (from WebRTC
    /// `abs-capture-time`) receives a proximity tie-break bonus.
    pub capture_proximity_window_ms: u64,
    /// Bonus (in dB) awarded to the acoustically closest microphone within the proximity window.
    pub proximity_tie_break_db: f32,
    /// Bonus (in dB) awarded to a terminal with recent user touch/gaze/remote interaction.
    pub interaction_bonus_db: f32,
    /// Exponential moving average smoothing factor (`0.0..=1.0`) for audio levels.
    pub ema_alpha: f32,
}

impl Default for ArbiterConfig {
    fn default() -> Self {
        Self {
            speech_threshold_dbov: -45,
            switch_margin_db: 4.0,
            hold_duration: Duration::from_millis(1500),
            silence_release: Duration::from_millis(900),
            capture_proximity_window_ms: 40,
            proximity_tie_break_db: 3.0,
            interaction_bonus_db: 6.0,
            ema_alpha: 0.35,
        }
    }
}

/// Instantaneous audio-level sample fed into [`MultiRoomMicArbiter::observe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioLevelObservation {
    /// Terminal reporting the sample.
    pub terminal_id: TerminalId,
    /// Room hosting the terminal.
    pub room_id: RoomId,
    /// Instantaneous audio level in signed dBov (`-127..=0`, where `0` is loudest and `-127` is
    /// digital silence).
    pub level_dbov: i8,
    /// Voice activity flag (e.g., RFC 6464 `V` bit or local VAD).
    pub voice_activity: bool,
    /// Optional absolute capture timestamp in milliseconds derived from WebRTC `abs-capture-time`
    /// (`http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time`) for acoustic time-of-flight
    /// tie-breaking across overlapping rooms.
    pub capture_time_ms: Option<u64>,
    /// Whether the user recently interacted with this terminal (touch, gaze, remote, or unlock).
    pub recent_interaction: bool,
}

/// Floor arbitration decision emitted whenever the active speaking terminal or duck list changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloorDecision {
    /// Winning terminal currently holding the voice floor, or `None` when idle.
    pub winner: Option<TerminalId>,
    /// Room of the winning terminal, or `None` when idle.
    pub room_id: Option<RoomId>,
    /// All other known terminals that should duck local media/TTS to prevent cross-room echo.
    pub duck_terminals: Vec<TerminalId>,
}

#[derive(Debug, Clone)]
struct TerminalAudioState {
    room_id: RoomId,
    ema_dbov: f32,
    voice_activity: bool,
    capture_time_ms: Option<u64>,
    recent_interaction: bool,
    last_observed: Instant,
    last_speech_at: Option<Instant>,
}

/// Sans-I/O multi-room voice floor arbiter.
///
/// Combines smoothed RFC 6464 audio levels, `abs-capture-time` acoustic proximity tie-breaking,
/// recent-interaction preference, hold-time hysteresis, and deterministic silence release so only
/// one terminal owns the conversational floor while peer terminals duck playback.
#[derive(Debug, Clone)]
pub struct MultiRoomMicArbiter {
    config: ArbiterConfig,
    terminals: BTreeMap<TerminalId, TerminalAudioState>,
    winner: Option<TerminalId>,
    winner_since: Option<Instant>,
}

impl MultiRoomMicArbiter {
    /// Creates a new arbiter with the supplied configuration.
    #[must_use]
    pub fn new(config: ArbiterConfig) -> Self {
        Self {
            config,
            terminals: BTreeMap::new(),
            winner: None,
            winner_since: None,
        }
    }

    /// Returns the currently active floor winner, if any.
    #[must_use]
    pub fn current_winner(&self) -> Option<&TerminalId> {
        self.winner.as_ref()
    }

    /// Returns the room of the currently active floor winner, if any.
    #[must_use]
    pub fn current_room(&self) -> Option<&RoomId> {
        self.winner
            .as_ref()
            .and_then(|id| self.terminals.get(id))
            .map(|st| &st.room_id)
    }

    /// Returns the list of terminals that should currently duck playback.
    #[must_use]
    pub fn duck_list(&self) -> Vec<TerminalId> {
        match &self.winner {
            Some(winner) => self
                .terminals
                .keys()
                .filter(|id| *id != winner)
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// Registers a terminal with silent baseline state so it participates in ducking notifications
    /// even before it speaks.
    pub fn register_terminal(&mut self, now: Instant, terminal_id: TerminalId, room_id: RoomId) {
        self.terminals
            .entry(terminal_id)
            .or_insert_with(|| TerminalAudioState {
                room_id,
                ema_dbov: -127.0,
                voice_activity: false,
                capture_time_ms: None,
                recent_interaction: false,
                last_observed: now,
                last_speech_at: None,
            });
    }

    /// Ingests an audio-level observation at `now` and returns `Some(FloorDecision)` if the active
    /// floor owner changed.
    pub fn observe(&mut self, now: Instant, obs: AudioLevelObservation) -> Option<FloorDecision> {
        let clamped_dbov = f32::from(obs.level_dbov.clamp(-127, 0));
        let alpha = self.config.ema_alpha.clamp(0.01, 1.0);
        let threshold = f32::from(self.config.speech_threshold_dbov.clamp(-127, 0));

        let entry = self
            .terminals
            .entry(obs.terminal_id.clone())
            .or_insert_with(|| TerminalAudioState {
                room_id: obs.room_id.clone(),
                ema_dbov: clamped_dbov,
                voice_activity: obs.voice_activity,
                capture_time_ms: obs.capture_time_ms,
                recent_interaction: obs.recent_interaction,
                last_observed: now,
                last_speech_at: None,
            });

        entry.room_id = obs.room_id;
        // Fast-attack on first loud speech frame from silence so the floor responds immediately.
        if entry.ema_dbov <= -120.0 && obs.voice_activity && clamped_dbov >= threshold {
            entry.ema_dbov = clamped_dbov;
        } else {
            entry.ema_dbov = alpha * clamped_dbov + (1.0 - alpha) * entry.ema_dbov;
        }
        entry.voice_activity = obs.voice_activity;
        entry.capture_time_ms = obs.capture_time_ms;
        entry.recent_interaction = obs.recent_interaction;
        entry.last_observed = now;

        if obs.voice_activity && entry.ema_dbov >= threshold {
            entry.last_speech_at = Some(now);
        }

        self.reevaluate(now)
    }

    /// Returns the next deterministic deadline when [`Self::handle_timeout`] should be called.
    #[must_use]
    pub fn poll_timeout(&self) -> Option<Instant> {
        let winner_id = self.winner.as_ref()?;
        let state = self.terminals.get(winner_id)?;
        let anchor = state.last_speech_at.unwrap_or(state.last_observed);
        Some(anchor + self.config.silence_release)
    }

    /// Advances time to `now`, releasing or transferring the floor if the current winner has been
    /// silent for at least `silence_release`.
    pub fn handle_timeout(&mut self, now: Instant) -> Option<FloorDecision> {
        self.reevaluate(now)
    }

    /// Removes a disconnected terminal from arbitration, releasing or transferring the floor if it
    /// was the active winner.
    pub fn remove_terminal(
        &mut self,
        now: Instant,
        terminal_id: &TerminalId,
    ) -> Option<FloorDecision> {
        let removed = self.terminals.remove(terminal_id).is_some();
        if !removed {
            return None;
        }
        if self.winner.as_ref() == Some(terminal_id) {
            self.winner = None;
            self.winner_since = None;
            if let Some(decision) = self.reevaluate(now) {
                return Some(decision);
            }
            return Some(self.snapshot());
        }
        None
    }

    fn is_actively_speaking(&self, state: &TerminalAudioState, now: Instant) -> bool {
        let threshold = f32::from(self.config.speech_threshold_dbov.clamp(-127, 0));
        if state.voice_activity && state.ema_dbov >= threshold {
            return now.saturating_duration_since(state.last_observed)
                < self.config.silence_release;
        }
        false
    }

    fn winner_expired(&self, winner_id: &TerminalId, now: Instant) -> bool {
        let Some(state) = self.terminals.get(winner_id) else {
            return true;
        };
        let anchor = state.last_speech_at.unwrap_or(state.last_observed);
        now.saturating_duration_since(anchor) >= self.config.silence_release
    }

    fn effective_score(&self, state: &TerminalAudioState, earliest_capture_ms: Option<u64>) -> f32 {
        let mut score = state.ema_dbov;
        if state.recent_interaction {
            score += self.config.interaction_bonus_db;
        }
        if let (Some(earliest), Some(cap)) = (earliest_capture_ms, state.capture_time_ms)
            && cap == earliest
        {
            score += self.config.proximity_tie_break_db;
        }
        score
    }

    fn reevaluate(&mut self, now: Instant) -> Option<FloorDecision> {
        let prev_winner = self.winner.clone();

        // Find active speaking candidates and the earliest capture timestamp among them (if within
        // the acoustic proximity window of each other).
        let active_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|(_, st)| self.is_actively_speaking(st, now))
            .map(|(id, _)| id.clone())
            .collect();

        let earliest_capture_ms = {
            let mut caps: Vec<u64> = active_ids
                .iter()
                .filter_map(|id| self.terminals.get(id).and_then(|st| st.capture_time_ms))
                .collect();
            caps.sort_unstable();
            if caps.len() >= 2
                && caps[caps.len() - 1].saturating_sub(caps[0])
                    <= self.config.capture_proximity_window_ms
            {
                Some(caps[0])
            } else {
                None
            }
        };

        // Pick best active challenger deterministically (tie-break by TerminalId ordering).
        let mut best_candidate: Option<(TerminalId, f32)> = None;
        for id in &active_ids {
            let Some(st) = self.terminals.get(id) else {
                continue;
            };
            let score = self.effective_score(st, earliest_capture_ms);
            match &best_candidate {
                None => best_candidate = Some((id.clone(), score)),
                Some((_, best_score)) if score > *best_score => {
                    best_candidate = Some((id.clone(), score));
                }
                _ => {}
            }
        }

        match (&self.winner, best_candidate) {
            (None, Some((cand_id, _))) => {
                self.winner = Some(cand_id);
                self.winner_since = Some(now);
            }
            (Some(current_id), Some((cand_id, cand_score))) => {
                if current_id == &cand_id {
                    // Winner still leading; keep floor.
                } else if self.winner_expired(current_id, now) {
                    self.winner = Some(cand_id);
                    self.winner_since = Some(now);
                } else {
                    let current_score = self
                        .terminals
                        .get(current_id)
                        .map(|st| self.effective_score(st, earliest_capture_ms))
                        .unwrap_or(-127.0);
                    let hold_elapsed = self.winner_since.is_none_or(|since| {
                        now.saturating_duration_since(since) >= self.config.hold_duration
                    });
                    let beats_margin = cand_score >= current_score + self.config.switch_margin_db;

                    if beats_margin || (hold_elapsed && cand_score > current_score) {
                        self.winner = Some(cand_id);
                        self.winner_since = Some(now);
                    }
                }
            }
            (Some(current_id), None) => {
                if self.winner_expired(current_id, now) {
                    self.winner = None;
                    self.winner_since = None;
                }
            }
            (None, None) => {}
        }

        if self.winner != prev_winner {
            Some(self.snapshot())
        } else {
            None
        }
    }

    fn snapshot(&self) -> FloorDecision {
        FloorDecision {
            winner: self.winner.clone(),
            room_id: self.current_room().cloned(),
            duck_terminals: self.duck_list(),
        }
    }
}
