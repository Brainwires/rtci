//! Multi-room synchronized TTS/media playout alignment and automatic voice-floor ducking for
//! [`rtci-sfu`](crate).
//!
//! Bridges multi-room floor winners (e.g., from `rtci-terminal::MultiRoomMicArbiter` or
//! [`crate::speaker::ActiveSpeakerDetector`]) to SFU audio distribution so:
//! 1. Whole-home announcements and TTS responses receive a single shared 64-bit NTP playout
//!    anchor stamped onto outbound RTP (`abs-capture-time`) adjusted for the slowest room's RTT.
//! 2. When a room locks the voice floor, peer rooms automatically duck ambient media and the
//!    active mic room mutes its own background media to prevent acoustic echo feedback loops.

use std::collections::BTreeMap;
use std::time::Duration;

use rtci::rtp::Packet as RtpPacket;

/// Configuration for [`MultiRoomAudioRouter`].
#[derive(Debug, Clone, PartialEq)]
pub struct FloorDuckingConfig {
    /// Attenuation applied to non-winning peer rooms when a voice floor is active (negative dB).
    pub duck_gain_db: f32,
    /// Whether the room holding the active mic floor mutes its own ambient media playback to
    /// eliminate acoustic echo loops.
    pub mute_winning_room_media: bool,
    /// Minimum announcement/TTS playout lead time ahead of `now_ntp` in milliseconds.
    pub min_lead_ms: u64,
    /// Extra jitter safety margin added above the slowest room's one-way delay in milliseconds.
    pub jitter_margin_ms: u64,
}

impl Default for FloorDuckingConfig {
    fn default() -> Self {
        Self {
            duck_gain_db: -18.0,
            mute_winning_room_media: true,
            min_lead_ms: 80,
            jitter_margin_ms: 20,
        }
    }
}

/// Registered SFU room audio subscriber tracked by [`MultiRoomAudioRouter`].
#[derive(Debug, Clone, PartialEq)]
pub struct RoomAudioEndpoint {
    /// Logical room identifier (e.g., `"kitchen"`, `"living-room"`).
    pub room_id: String,
    /// Terminal identifier inside the room.
    pub terminal_id: String,
    /// Measured network RTT to this terminal.
    pub rtt: Duration,
    /// Estimated clock offset (`terminal_ntp - mainframe_ntp`) in signed 32.32 NTP ticks.
    pub clock_offset_ntp_ticks: i64,
    /// Current applied gain in dB (`0.0` for unity, negative when ducked).
    pub gain_db: f32,
    /// Whether background media is currently muted on this terminal.
    pub media_muted: bool,
}

/// Outbound control/playout directive emitted by [`MultiRoomAudioRouter`].
#[derive(Debug, Clone, PartialEq)]
pub enum MultiRoomAudioDirective {
    /// Update a terminal's local media ducking attenuation and echo-prevention mute flag.
    SetRoomDucking {
        /// Room hosting the terminal.
        room_id: String,
        /// Target terminal identifier.
        terminal_id: String,
        /// Gain in dB (`0.0` = unity, negative = ducked).
        gain_db: f32,
        /// `true` to mute local ambient media while this terminal's mic holds the floor.
        mute_media: bool,
    },
    /// Synchronized playout anchor for whole-home TTS or media announcements.
    SchedulePlayout {
        /// Room hosting the terminal.
        room_id: String,
        /// Target terminal identifier.
        terminal_id: String,
        /// Shared mainframe 64-bit NTP timestamp when playout begins across all rooms.
        target_playout_ntp: u64,
        /// Terminal-local 64-bit NTP playout timestamp adjusted by clock offset.
        local_playout_ntp: u64,
        /// Common lead delay in milliseconds from `now_ntp`.
        lead_delay_ms: u64,
        /// Monotonically increasing playout cohort sequence number.
        sequence: u64,
    },
}

/// Converts milliseconds into 64-bit RFC 3550 NTP 32.32 fixed-point ticks (rounded to the
/// nearest tick).
#[must_use]
pub const fn ms_to_ntp64(ms: u64) -> u64 {
    ((((ms as u128) << 32) + 500) / 1_000) as u64
}

/// Sans-I/O multi-room SFU audio router handling synchronized playout alignment and voice-floor
/// ducking.
#[derive(Debug, Clone)]
pub struct MultiRoomAudioRouter {
    config: FloorDuckingConfig,
    endpoints: BTreeMap<String, RoomAudioEndpoint>,
    active_floor_terminal: Option<String>,
    sequence: u64,
}

impl MultiRoomAudioRouter {
    /// Creates a new router with `config`.
    #[must_use]
    pub fn new(config: FloorDuckingConfig) -> Self {
        Self {
            config,
            endpoints: BTreeMap::new(),
            active_floor_terminal: None,
            sequence: 0,
        }
    }

    /// Registers or updates a terminal endpoint's room, RTT, and clock offset.
    pub fn register_endpoint(
        &mut self,
        room_id: impl Into<String>,
        terminal_id: impl Into<String>,
        rtt: Duration,
        clock_offset_ntp_ticks: i64,
    ) {
        let tid = terminal_id.into();
        let rid = room_id.into();
        self.endpoints
            .entry(tid.clone())
            .and_modify(|ep| {
                ep.room_id = rid.clone();
                ep.rtt = rtt;
                ep.clock_offset_ntp_ticks = clock_offset_ntp_ticks;
            })
            .or_insert(RoomAudioEndpoint {
                room_id: rid,
                terminal_id: tid,
                rtt,
                clock_offset_ntp_ticks,
                gain_db: 0.0,
                media_muted: false,
            });
    }

    /// Removes a terminal endpoint from the router.
    pub fn remove_terminal(&mut self, terminal_id: &str) -> bool {
        if self.active_floor_terminal.as_deref() == Some(terminal_id) {
            self.active_floor_terminal = None;
        }
        self.endpoints.remove(terminal_id).is_some()
    }

    /// Returns a read-only view of a registered terminal endpoint.
    #[must_use]
    pub fn endpoint(&self, terminal_id: &str) -> Option<&RoomAudioEndpoint> {
        self.endpoints.get(terminal_id)
    }

    /// Returns the terminal currently holding the voice floor, if any.
    #[must_use]
    pub fn active_floor_terminal(&self) -> Option<&str> {
        self.active_floor_terminal.as_deref()
    }

    /// Applies a voice-floor lock or release (for example from `MultiRoomMicArbiter` or
    /// [`crate::speaker::ActiveSpeakerDetector`]) and returns only the delta
    /// [`MultiRoomAudioDirective::SetRoomDucking`] directives whose state changed.
    pub fn on_floor_change(
        &mut self,
        winner_terminal: Option<&str>,
        duck_terminals: &[String],
    ) -> Vec<MultiRoomAudioDirective> {
        self.active_floor_terminal = winner_terminal.map(ToOwned::to_owned);
        let mut directives = Vec::new();

        for ep in self.endpoints.values_mut() {
            let (next_gain_db, next_muted) = match winner_terminal {
                None => (0.0, false),
                Some(winner) if ep.terminal_id == winner => {
                    (0.0, self.config.mute_winning_room_media)
                }
                Some(_) => {
                    let should_duck = duck_terminals.is_empty()
                        || duck_terminals.iter().any(|t| t == &ep.terminal_id);
                    if should_duck {
                        (self.config.duck_gain_db, false)
                    } else {
                        (0.0, false)
                    }
                }
            };

            if (ep.gain_db - next_gain_db).abs() > f32::EPSILON || ep.media_muted != next_muted {
                ep.gain_db = next_gain_db;
                ep.media_muted = next_muted;
                directives.push(MultiRoomAudioDirective::SetRoomDucking {
                    room_id: ep.room_id.clone(),
                    terminal_id: ep.terminal_id.clone(),
                    gain_db: next_gain_db,
                    mute_media: next_muted,
                });
            }
        }
        directives
    }

    /// Schedules a synchronized multi-room announcement or TTS playout cohort starting at
    /// `now_ntp` across all registered rooms (or only rooms listed in `target_rooms`).
    pub fn schedule_announcement(
        &mut self,
        now_ntp: u64,
        target_rooms: Option<&[&str]>,
    ) -> Vec<MultiRoomAudioDirective> {
        let selected: Vec<&RoomAudioEndpoint> = self
            .endpoints
            .values()
            .filter(|ep| target_rooms.is_none_or(|rooms| rooms.contains(&ep.room_id.as_str())))
            .collect();
        if selected.is_empty() {
            return Vec::new();
        }

        let max_one_way_ms = selected
            .iter()
            .map(|ep| u64::try_from((ep.rtt / 2).as_millis()).unwrap_or(u64::MAX))
            .max()
            .unwrap_or(0);
        let lead_delay_ms = self
            .config
            .min_lead_ms
            .max(max_one_way_ms.saturating_add(self.config.jitter_margin_ms));
        let target_playout_ntp = now_ntp.wrapping_add(ms_to_ntp64(lead_delay_ms));

        self.sequence = self.sequence.wrapping_add(1);
        let seq = self.sequence;

        selected
            .into_iter()
            .map(|ep| MultiRoomAudioDirective::SchedulePlayout {
                room_id: ep.room_id.clone(),
                terminal_id: ep.terminal_id.clone(),
                target_playout_ntp,
                local_playout_ntp: target_playout_ntp
                    .wrapping_add(ep.clock_offset_ntp_ticks as u64),
                lead_delay_ms,
                sequence: seq,
            })
            .collect()
    }

    /// Stamps a synchronized 64-bit NTP playout timestamp onto an outbound SFU RTP packet using
    /// the WebRTC `abs-capture-time` header extension slot (`abs_capture_time_ext_id`).
    ///
    /// # Errors
    ///
    /// Returns [`rtci::rtp::Error`] if the header extension ID is out of range.
    pub fn stamp_playout_rtp_extension(
        packet: &mut RtpPacket,
        abs_capture_time_ext_id: u8,
        playout_ntp: u64,
        estimated_clock_offset: Option<i64>,
    ) -> Result<(), rtci::rtp::Error> {
        let mut raw = Vec::with_capacity(if estimated_clock_offset.is_some() {
            16
        } else {
            8
        });
        raw.extend_from_slice(&playout_ntp.to_be_bytes());
        if let Some(offset) = estimated_clock_offset {
            raw.extend_from_slice(&offset.to_be_bytes());
        }
        packet
            .header
            .set_extension(abs_capture_time_ext_id, raw.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_lock_ducks_peers_mutes_winner_and_restores_on_release() {
        let mut router = MultiRoomAudioRouter::new(FloorDuckingConfig::default());
        router.register_endpoint("kitchen", "kitchen-panel", Duration::from_millis(6), 0);
        router.register_endpoint("living-room", "living-tv", Duration::from_millis(12), 0);
        router.register_endpoint("office", "office-desk", Duration::from_millis(4), 0);

        // Kitchen wins floor: kitchen mutes its own background media; living-room & office duck.
        let dirs = router.on_floor_change(
            Some("kitchen-panel"),
            &["living-tv".to_owned(), "office-desk".to_owned()],
        );
        assert_eq!(dirs.len(), 3);
        assert!(router.endpoint("kitchen-panel").unwrap().media_muted);
        assert_eq!(router.endpoint("living-tv").unwrap().gain_db, -18.0);
        assert_eq!(router.endpoint("office-desk").unwrap().gain_db, -18.0);

        // Idempotent re-application emits no duplicate directives.
        let dup = router.on_floor_change(
            Some("kitchen-panel"),
            &["living-tv".to_owned(), "office-desk".to_owned()],
        );
        assert!(dup.is_empty());

        // Floor releases: all rooms return to unity gain and unmuted.
        let release = router.on_floor_change(None, &[]);
        assert_eq!(release.len(), 3);
        for tid in ["kitchen-panel", "living-tv", "office-desk"] {
            let ep = router.endpoint(tid).unwrap();
            assert_eq!(ep.gain_db, 0.0);
            assert!(!ep.media_muted);
        }
    }

    #[test]
    fn synchronized_announcement_aligns_playout_and_stamps_rtp_extension() {
        let mut router = MultiRoomAudioRouter::new(FloorDuckingConfig::default());
        router.register_endpoint(
            "kitchen",
            "kitchen-panel",
            Duration::from_millis(10),
            ms_to_ntp64(8) as i64,
        );
        router.register_endpoint(
            "garage",
            "garage-pi",
            Duration::from_millis(180),
            -(ms_to_ntp64(5) as i64),
        );

        let now_ntp = 3_950_000_000u64 << 32;
        let schedules = router.schedule_announcement(now_ntp, None);
        assert_eq!(schedules.len(), 2);

        // Garage one-way is 90 ms + 20 ms jitter margin = 110 ms (> 80 ms min_lead_ms).
        let mut targets = Vec::new();
        for dir in &schedules {
            match dir {
                MultiRoomAudioDirective::SchedulePlayout {
                    target_playout_ntp,
                    lead_delay_ms,
                    ..
                } => {
                    assert_eq!(*lead_delay_ms, 110);
                    targets.push(*target_playout_ntp);
                }
                other => panic!("unexpected directive: {other:?}"),
            }
        }
        assert_eq!(targets[0], targets[1]);

        let mut pkt = RtpPacket::default();
        MultiRoomAudioRouter::stamp_playout_rtp_extension(
            &mut pkt,
            9,
            targets[0],
            Some(ms_to_ntp64(8) as i64),
        )
        .expect("stamp abs-capture-time");
        let raw = pkt.header.get_extension(9).expect("extension present");
        assert_eq!(raw.len(), 16);
        assert_eq!(
            u64::from_be_bytes(raw[0..8].try_into().unwrap()),
            targets[0]
        );
    }
}
