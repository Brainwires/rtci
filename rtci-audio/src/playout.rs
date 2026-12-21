//! Sans-I/O multi-room synchronized TTS/media playout alignment and smooth floor ducking.
//!
//! Coordinates wall-clock NTP playout targets across heterogeneous room terminals (different LAN
//! RTTs and local clock offsets) so whole-home announcements and TTS responses render in phase
//! without cross-room acoustic slapback, while smoothly ducking background media whenever a
//! voice floor locks.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::SAMPLE_RATE;
use crate::gateway::ms_to_ntp64;

/// Configuration for [`MultiRoomPlayoutAligner`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlayoutSyncConfig {
    /// Minimum playout lead time ahead of `now_ntp` to allow all rooms to buffer the first frame.
    pub min_lead_time: Duration,
    /// Extra jitter safety margin added on top of the slowest room's one-way propagation delay.
    pub jitter_margin: Duration,
    /// Gain attenuation in dB applied to ducked rooms (negative, e.g., `-18.0` dB).
    pub duck_gain_db: f32,
    /// Smooth attack ramp duration in milliseconds when entering ducking (prevents clicks).
    pub duck_attack_ms: u32,
    /// Smooth release ramp duration in milliseconds when leaving ducking.
    pub duck_release_ms: u32,
    /// Audio sample rate in Hz used by [`MultiRoomPlayoutAligner::apply_gain_ramp_pcm16`].
    pub sample_rate: u32,
}

impl Default for PlayoutSyncConfig {
    fn default() -> Self {
        Self {
            min_lead_time: Duration::from_millis(80),
            jitter_margin: Duration::from_millis(20),
            duck_gain_db: -18.0,
            duck_attack_ms: 20,
            duck_release_ms: 250,
            sample_rate: SAMPLE_RATE,
        }
    }
}

/// Ducking state of a room terminal's ambient media/TTS playback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoomDuckState {
    /// Full unity gain (`0.0` dB).
    Normal,
    /// Attenuated by `gain_db` (negative dB) while another room holds the voice floor.
    Ducked {
        /// Attenuation in dB (e.g., `-18.0`).
        gain_db: f32,
    },
    /// Temporarily muted (e.g., local background media on the room holding the active mic floor).
    Muted,
}

impl RoomDuckState {
    /// Returns the target linear gain multiplier in `[0.0, 1.0]`.
    #[must_use]
    pub fn target_gain_linear(self) -> f32 {
        match self {
            Self::Normal => 1.0,
            Self::Ducked { gain_db } => db_to_linear(gain_db).clamp(0.0, 1.0),
            Self::Muted => 0.0,
        }
    }
}

/// Synchronized playout instruction produced for one room terminal.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomPlayoutSchedule {
    /// Target room identifier.
    pub room_id: String,
    /// Common mainframe 64-bit NTP wall-clock timestamp when playout must begin in every room.
    pub target_playout_ntp: u64,
    /// Room-local 64-bit NTP playout timestamp (`target_playout_ntp + clock_offset_ntp_ticks`).
    pub local_playout_ntp: u64,
    /// Time from `now_ntp` until `target_playout_ntp` (identical across all rooms in a cohort).
    pub lead_delay: Duration,
    /// Target linear gain multiplier (`0.0..=1.0`) reflecting the room's current ducking state.
    pub gain_linear: f32,
    /// Current ducking state for this room.
    pub duck_state: RoomDuckState,
    /// Monotonically increasing announcement/playout sequence number.
    pub sequence: u64,
}

#[derive(Debug, Clone)]
struct RoomState {
    rtt: Duration,
    clock_offset_ntp_ticks: i64,
    duck_state: RoomDuckState,
    current_gain: f32,
}

/// Converts a gain in decibels to a linear amplitude factor.
#[must_use]
pub fn db_to_linear(db: f32) -> f32 {
    if db <= -120.0 {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Sans-I/O multi-room playout aligner and smooth gain-ramping ducker.
#[derive(Debug, Clone)]
pub struct MultiRoomPlayoutAligner {
    config: PlayoutSyncConfig,
    rooms: BTreeMap<String, RoomState>,
    sequence: u64,
}

impl MultiRoomPlayoutAligner {
    /// Creates a new aligner with `config`.
    #[must_use]
    pub fn new(config: PlayoutSyncConfig) -> Self {
        Self {
            config,
            rooms: BTreeMap::new(),
            sequence: 0,
        }
    }

    /// Registers or updates a room terminal's RTT and estimated clock offset
    /// (`room_local_ntp - mainframe_ntp`, in signed 32.32 NTP ticks).
    pub fn register_room(
        &mut self,
        room_id: impl Into<String>,
        rtt: Duration,
        clock_offset_ntp_ticks: i64,
    ) {
        let key = room_id.into();
        self.rooms
            .entry(key)
            .and_modify(|st| {
                st.rtt = rtt;
                st.clock_offset_ntp_ticks = clock_offset_ntp_ticks;
            })
            .or_insert(RoomState {
                rtt,
                clock_offset_ntp_ticks,
                duck_state: RoomDuckState::Normal,
                current_gain: 1.0,
            });
    }

    /// Removes a room from the aligner.
    pub fn remove_room(&mut self, room_id: &str) -> bool {
        self.rooms.remove(room_id).is_some()
    }

    /// Returns the current [`RoomDuckState`] of `room_id`, if registered.
    #[must_use]
    pub fn duck_state(&self, room_id: &str) -> Option<RoomDuckState> {
        self.rooms.get(room_id).map(|r| r.duck_state)
    }

    /// Returns the current smoothed linear gain (`0.0..=1.0`) of `room_id`, if registered.
    #[must_use]
    pub fn current_gain_linear(&self, room_id: &str) -> Option<f32> {
        self.rooms.get(room_id).map(|r| r.current_gain)
    }

    /// Applies a multi-room voice floor decision so non-winning rooms duck ambient media and the
    /// active microphone room optionally mutes its own media to prevent acoustic echo loops.
    ///
    /// Pass `active_room = None` when the voice floor releases to restore every room to
    /// [`RoomDuckState::Normal`].
    pub fn apply_floor_ducking(
        &mut self,
        active_room: Option<&str>,
        duck_rooms: &[String],
        mute_active_room_media: bool,
    ) {
        let Some(winner) = active_room else {
            for state in self.rooms.values_mut() {
                state.duck_state = RoomDuckState::Normal;
            }
            return;
        };

        let duck_db = self.config.duck_gain_db;
        for (room_id, state) in &mut self.rooms {
            if room_id == winner {
                state.duck_state = if mute_active_room_media {
                    RoomDuckState::Muted
                } else {
                    RoomDuckState::Normal
                };
            } else if duck_rooms.is_empty() || duck_rooms.iter().any(|r| r == room_id) {
                state.duck_state = RoomDuckState::Ducked { gain_db: duck_db };
            } else {
                state.duck_state = RoomDuckState::Normal;
            }
        }
    }

    /// Schedules synchronized playout across all registered rooms (or the subset in
    /// `target_rooms`) starting from mainframe wall-clock `now_ntp`.
    ///
    /// Every returned [`RoomPlayoutSchedule`] shares the exact same `target_playout_ntp` and
    /// `lead_delay`, sized to exceed the slowest participating room's one-way delay plus
    /// [`PlayoutSyncConfig::jitter_margin`].
    pub fn schedule_synchronized_playout(
        &mut self,
        now_ntp: u64,
        target_rooms: Option<&[&str]>,
    ) -> Vec<RoomPlayoutSchedule> {
        let selected: Vec<(&String, &RoomState)> = self
            .rooms
            .iter()
            .filter(|(id, _)| target_rooms.is_none_or(|subset| subset.contains(&id.as_str())))
            .collect();

        if selected.is_empty() {
            return Vec::new();
        }

        let max_one_way = selected
            .iter()
            .map(|(_, st)| st.rtt / 2)
            .max()
            .unwrap_or(Duration::ZERO);
        let lead_delay = self
            .config
            .min_lead_time
            .max(max_one_way + self.config.jitter_margin);
        let lead_ms = u64::try_from(lead_delay.as_millis()).unwrap_or(u64::MAX);
        let target_playout_ntp = now_ntp.wrapping_add(ms_to_ntp64(lead_ms));

        self.sequence = self.sequence.wrapping_add(1);
        let seq = self.sequence;

        selected
            .into_iter()
            .map(|(room_id, st)| {
                let local_playout_ntp =
                    target_playout_ntp.wrapping_add(st.clock_offset_ntp_ticks as u64);
                RoomPlayoutSchedule {
                    room_id: room_id.clone(),
                    target_playout_ntp,
                    local_playout_ntp,
                    lead_delay,
                    gain_linear: st.duck_state.target_gain_linear(),
                    duck_state: st.duck_state,
                    sequence: seq,
                }
            })
            .collect()
    }

    /// Applies click-free per-sample attack/release gain ramping to `pcm` for `room_id` toward
    /// its active [`RoomDuckState`].
    pub fn apply_gain_ramp_pcm16(&mut self, room_id: &str, pcm: &mut [i16]) {
        let Some(state) = self.rooms.get_mut(room_id) else {
            return;
        };
        let target = state.duck_state.target_gain_linear();
        let sr = f32::from(
            u16::try_from(self.config.sample_rate.min(u32::from(u16::MAX))).unwrap_or(48_000),
        );
        let attack_samples = (sr * (self.config.duck_attack_ms.max(1) as f32) / 1_000.0).max(1.0);
        let release_samples = (sr * (self.config.duck_release_ms.max(1) as f32) / 1_000.0).max(1.0);

        let mut gain = state.current_gain;
        for sample in pcm.iter_mut() {
            if gain > target {
                let step = 1.0 / attack_samples;
                gain = (gain - step).max(target);
            } else if gain < target {
                let step = 1.0 / release_samples;
                gain = (gain + step).min(target);
            }
            let scaled = (f32::from(*sample) * gain).round();
            *sample = scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        }
        state.current_gain = gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::ntp64_diff_ms;

    #[test]
    fn synchronized_playout_aligns_slow_and_fast_rooms_with_clock_offsets() {
        let mut aligner = MultiRoomPlayoutAligner::new(PlayoutSyncConfig {
            min_lead_time: Duration::from_millis(60),
            jitter_margin: Duration::from_millis(20),
            ..PlayoutSyncConfig::default()
        });
        // Kitchen: 8 ms RTT, local clock +15 ms ahead of mainframe.
        aligner.register_room("kitchen", Duration::from_millis(8), ms_to_ntp64(15) as i64);
        // Patio (Wi-Fi): 140 ms RTT (70 ms one-way), local clock -10 ms behind mainframe.
        aligner.register_room(
            "patio",
            Duration::from_millis(140),
            -(ms_to_ntp64(10) as i64),
        );

        let now_ntp = 3_950_000_000u64 << 32;
        let schedules = aligner.schedule_synchronized_playout(now_ntp, None);
        assert_eq!(schedules.len(), 2);

        // Lead delay must accommodate patio's 70 ms one-way + 20 ms jitter margin = 90 ms.
        assert_eq!(schedules[0].lead_delay, Duration::from_millis(90));
        assert_eq!(schedules[1].lead_delay, Duration::from_millis(90));
        assert_eq!(
            schedules[0].target_playout_ntp,
            schedules[1].target_playout_ntp
        );
        assert_eq!(ntp64_diff_ms(schedules[0].target_playout_ntp, now_ntp), 90);

        let kitchen = schedules.iter().find(|s| s.room_id == "kitchen").unwrap();
        let patio = schedules.iter().find(|s| s.room_id == "patio").unwrap();
        assert_eq!(
            ntp64_diff_ms(kitchen.local_playout_ntp, kitchen.target_playout_ntp),
            15
        );
        assert_eq!(
            ntp64_diff_ms(patio.local_playout_ntp, patio.target_playout_ntp),
            -10
        );
    }

    #[test]
    fn floor_ducking_attenuates_peers_mutes_active_room_and_ramps_smoothly() {
        let mut aligner = MultiRoomPlayoutAligner::new(PlayoutSyncConfig {
            duck_gain_db: -18.0,
            duck_attack_ms: 10,
            duck_release_ms: 20,
            ..PlayoutSyncConfig::default()
        });
        aligner.register_room("kitchen", Duration::from_millis(4), 0);
        aligner.register_room("living-room", Duration::from_millis(6), 0);

        aligner.apply_floor_ducking(Some("kitchen"), &["living-room".to_owned()], true);
        assert_eq!(aligner.duck_state("kitchen"), Some(RoomDuckState::Muted));
        assert_eq!(
            aligner.duck_state("living-room"),
            Some(RoomDuckState::Ducked { gain_db: -18.0 })
        );

        // Ramp 20 ms (960 samples @ 48 kHz) on living-room -> reaches ~0.126 (-18 dB).
        let mut buf = vec![20_000i16; 960];
        aligner.apply_gain_ramp_pcm16("living-room", &mut buf);
        // First sample is still near full scale (smooth ramp), last sample is attenuated ~-18 dB.
        assert!(buf[0] > 18_000);
        assert!(buf[959] < 3_000 && buf[959] > 2_000);

        // Floor release restores unity gain smoothly.
        aligner.apply_floor_ducking(None, &[], true);
        assert_eq!(aligner.duck_state("kitchen"), Some(RoomDuckState::Normal));
        assert_eq!(
            aligner.duck_state("living-room"),
            Some(RoomDuckState::Normal)
        );
        let mut release_buf = vec![20_000i16; 1_920];
        aligner.apply_gain_ramp_pcm16("living-room", &mut release_buf);
        assert_eq!(release_buf[1_919], 20_000);
    }
}
