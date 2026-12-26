//! Dual-track and multi-participant legal recording with synchronized wall-clock/NTP
//! origins, per-participant and call-wide PCI-DSS redaction, and tamper-evident session
//! manifests.
//!
//! [`MultiTrackRecorder`] manages `N` independent participant [`Recorder`] instances
//! (such as an agent + caller dual-track contact-center recording or an `N`-party
//! conference) keyed by `participant_id` and/or RTP SSRC, binding all emitted participant
//! segments and compliance audit events into a single verifiable [`SessionManifest`].

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use crate::compliance::{
    AuditError, AuditEventKind, ComplianceAuditLog, Sha256, hex_encode_32, sha256,
    write_json_string,
};
use crate::error::{RecordError, Result};
use crate::recorder::{ContainerFormat, RecordedSegment, Recorder, RecorderConfig};

/// Seconds between the NTP epoch (1900-01-01T00:00:00Z) and Unix epoch (1970-01-01T00:00:00Z).
pub const NTP_UNIX_EPOCH_OFFSET_SECS: u64 = 2_208_988_800;

/// Converts a Unix timestamp in milliseconds to a 64-bit RFC 5905 NTP timestamp
/// (upper 32 bits seconds since 1900-01-01, lower 32 bits fractional seconds).
#[must_use]
pub fn unix_ms_to_ntp(unix_ms: u64) -> u64 {
    let secs = (unix_ms / 1_000).wrapping_add(NTP_UNIX_EPOCH_OFFSET_SECS);
    let rem_ms = unix_ms % 1_000;
    let frac = ((u128::from(rem_ms) << 32) / 1_000) as u64;
    ((secs & 0xFFFF_FFFF) << 32) | (frac & 0xFFFF_FFFF)
}

/// Session-level configuration for [`MultiTrackRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiTrackConfig {
    /// Unique identifier for the recorded call or conference session.
    pub session_id: String,
    /// Shared wall-clock origin in Unix epoch milliseconds.
    pub wall_clock_origin_ms: u64,
    /// Shared 64-bit NTP timestamp corresponding to the recording origin.
    pub ntp_origin: u64,
}

impl MultiTrackConfig {
    /// Creates a new multi-track session configuration from a session ID and Unix epoch
    /// millisecond wall-clock origin, deriving `ntp_origin` automatically via
    /// [`unix_ms_to_ntp`].
    #[must_use]
    pub fn new(session_id: impl Into<String>, wall_clock_origin_ms: u64) -> Self {
        Self {
            session_id: session_id.into(),
            wall_clock_origin_ms,
            ntp_origin: unix_ms_to_ntp(wall_clock_origin_ms),
        }
    }

    /// Overrides the 64-bit NTP timestamp origin explicitly (for example, from an RTCP SR).
    #[must_use]
    pub fn with_ntp_origin(mut self, ntp_origin: u64) -> Self {
        self.ntp_origin = ntp_origin;
        self
    }
}

/// Registration parameters for a single participant inside a [`MultiTrackRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantConfig {
    /// Unique participant identifier within the session (e.g., `"agent"`, `"caller"`).
    pub participant_id: String,
    /// Per-participant container, track, and segmentation configuration.
    pub recorder_config: RecorderConfig,
    /// Optional compliance/legal role label (e.g., `"agent"`, `"caller"`, `"supervisor"`).
    pub role: Option<String>,
    /// Optional video RTP SSRC associated with this participant.
    pub video_ssrc: Option<u32>,
    /// Optional audio RTP SSRC associated with this participant.
    pub audio_ssrc: Option<u32>,
}

impl ParticipantConfig {
    /// Creates a new participant configuration with the given identifier and recorder settings.
    #[must_use]
    pub fn new(participant_id: impl Into<String>, recorder_config: RecorderConfig) -> Self {
        Self {
            participant_id: participant_id.into(),
            recorder_config,
            role: None,
            video_ssrc: None,
            audio_ssrc: None,
        }
    }

    /// Assigns a human-readable compliance role (e.g., `"agent"` or `"caller"`).
    #[must_use]
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    /// Associates a video RTP SSRC with this participant for SSRC-based routing and manifest linking.
    #[must_use]
    pub fn with_video_ssrc(mut self, ssrc: u32) -> Self {
        self.video_ssrc = Some(ssrc);
        self
    }

    /// Associates an audio RTP SSRC with this participant for SSRC-based routing and manifest linking.
    #[must_use]
    pub fn with_audio_ssrc(mut self, ssrc: u32) -> Self {
        self.audio_ssrc = Some(ssrc);
        self
    }

    /// Convenience helper assigning `ssrc` to audio if this participant is audio-only, or
    /// to video otherwise.
    #[must_use]
    pub fn with_ssrc(mut self, ssrc: u32) -> Self {
        if self.recorder_config.video.is_none() && self.recorder_config.audio.is_some() {
            self.audio_ssrc = Some(ssrc);
        } else {
            self.video_ssrc = Some(ssrc);
        }
        self
    }
}

/// A completed segment emitted for a specific participant in a [`MultiTrackRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantSegment {
    /// Participant identifier owning this segment.
    pub participant_id: String,
    /// Underlying self-contained container segment bytes and metadata.
    pub segment: RecordedSegment,
    /// FIPS 180-4 SHA-256 digest of `segment.data`.
    pub sha256: [u8; 32],
    /// Synchronized wall-clock start timestamp in Unix epoch milliseconds.
    pub wall_clock_start_ms: u64,
}

/// Participant summary stored in a [`SessionManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestParticipantEntry {
    /// Unique participant identifier.
    pub participant_id: String,
    /// Optional legal/compliance role label.
    pub role: Option<String>,
    /// Optional registered video SSRC.
    pub video_ssrc: Option<u32>,
    /// Optional registered audio SSRC.
    pub audio_ssrc: Option<u32>,
    /// Offset in milliseconds from the session origin when this participant's media began.
    pub joined_offset_ms: u64,
    /// Total number of segments sealed for this participant.
    pub segments_count: u64,
    /// Total video frames suppressed during redaction windows for this participant.
    pub redacted_video_frames: u64,
    /// Total audio frames suppressed during redaction windows for this participant.
    pub redacted_audio_frames: u64,
    /// Head SHA-256 hash of this participant's individual [`ComplianceAuditLog`].
    pub audit_head_hash: [u8; 32],
}

/// Segment record stored in a [`SessionManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSegmentEntry {
    /// Owning participant identifier.
    pub participant_id: String,
    /// Zero-based per-participant segment sequence number.
    pub sequence: u64,
    /// Canonical logical filename (`<participant_id>_<sequence:06>.<ext>`).
    pub filename: String,
    /// Container format of this segment.
    pub format: ContainerFormat,
    /// Segment start timestamp relative to the participant's timeline in milliseconds.
    pub start_ms: u64,
    /// Synchronized session wall-clock start timestamp in Unix epoch milliseconds.
    pub wall_clock_start_ms: u64,
    /// Segment duration in milliseconds.
    pub duration_ms: u64,
    /// Exact byte length of the segment.
    pub bytes: u64,
    /// Video frames contained in this segment.
    pub video_frames: u64,
    /// Audio frames contained in this segment.
    pub audio_frames: u64,
    /// FIPS 180-4 SHA-256 digest of the segment bytes.
    pub sha256: [u8; 32],
}

/// Tamper-evident unified session manifest linking all participant tracks, segments,
/// wall-clock/NTP origin metadata, and the session-level SHA-256 [`ComplianceAuditLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionManifest {
    /// Unique session identifier.
    pub session_id: String,
    /// Shared wall-clock origin in Unix epoch milliseconds.
    pub wall_clock_origin_ms: u64,
    /// Shared 64-bit NTP timestamp origin.
    pub ntp_origin: u64,
    /// All registered participants in deterministic ID order.
    pub participants: Vec<ManifestParticipantEntry>,
    /// All sealed segments across all participants in chronological seal order.
    pub segments: Vec<ManifestSegmentEntry>,
    /// Unified session-level SHA-256 hash-chained compliance audit log.
    pub audit_log: ComplianceAuditLog,
    /// SHA-256 digest binding the entire manifest (origin, participants, segments, audit head).
    pub manifest_hash: [u8; 32],
}

impl SessionManifest {
    /// Computes the canonical SHA-256 hash covering all manifest metadata, participant
    /// summaries, segment digests, and the unified audit log head hash.
    #[must_use]
    pub fn compute_hash(
        session_id: &str,
        wall_clock_origin_ms: u64,
        ntp_origin: u64,
        participants: &[ManifestParticipantEntry],
        segments: &[ManifestSegmentEntry],
        audit_head_hash: &[u8; 32],
    ) -> [u8; 32] {
        let mut hasher = Sha256::new();
        feed_str(&mut hasher, session_id);
        hasher.update(&wall_clock_origin_ms.to_be_bytes());
        hasher.update(&ntp_origin.to_be_bytes());

        hasher.update(&(participants.len() as u64).to_be_bytes());
        for p in participants {
            feed_str(&mut hasher, &p.participant_id);
            feed_opt_str(&mut hasher, p.role.as_deref());
            feed_opt_u32(&mut hasher, p.video_ssrc);
            feed_opt_u32(&mut hasher, p.audio_ssrc);
            hasher.update(&p.joined_offset_ms.to_be_bytes());
            hasher.update(&p.segments_count.to_be_bytes());
            hasher.update(&p.redacted_video_frames.to_be_bytes());
            hasher.update(&p.redacted_audio_frames.to_be_bytes());
            hasher.update(&p.audit_head_hash);
        }

        hasher.update(&(segments.len() as u64).to_be_bytes());
        for s in segments {
            feed_str(&mut hasher, &s.participant_id);
            hasher.update(&s.sequence.to_be_bytes());
            feed_str(&mut hasher, &s.filename);
            feed_str(&mut hasher, s.format.file_extension());
            hasher.update(&s.start_ms.to_be_bytes());
            hasher.update(&s.wall_clock_start_ms.to_be_bytes());
            hasher.update(&s.duration_ms.to_be_bytes());
            hasher.update(&s.bytes.to_be_bytes());
            hasher.update(&s.video_frames.to_be_bytes());
            hasher.update(&s.audio_frames.to_be_bytes());
            hasher.update(&s.sha256);
        }

        hasher.update(audit_head_hash);
        hasher.finalize()
    }

    /// Verifies both the embedded [`ComplianceAuditLog`] hash chain and the overall
    /// [`Self::manifest_hash`] binding all participants and segments.
    ///
    /// # Errors
    ///
    /// Returns [`AuditError`] if any audit log entry or manifest field was tampered with.
    pub fn verify(&self) -> std::result::Result<(), AuditError> {
        self.audit_log.verify_chain()?;
        let expected = Self::compute_hash(
            &self.session_id,
            self.wall_clock_origin_ms,
            self.ntp_origin,
            &self.participants,
            &self.segments,
            &self.audit_log.head_hash(),
        );
        if self.manifest_hash != expected {
            return Err(AuditError::ManifestHashMismatch);
        }
        Ok(())
    }

    /// Serializes the complete session manifest as RFC 8259 JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(512 + self.segments.len() * 256);
        out.push_str("{\"session_id\":");
        write_json_string(&mut out, &self.session_id);
        out.push_str(",\"wall_clock_origin_ms\":");
        let _ = write!(&mut out, "{}", self.wall_clock_origin_ms);
        out.push_str(",\"ntp_origin\":");
        let _ = write!(&mut out, "{}", self.ntp_origin);
        out.push_str(",\"manifest_hash\":\"");
        out.push_str(&hex_encode_32(&self.manifest_hash));
        out.push_str("\",\"participants\":[");
        for (i, p) in self.participants.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"participant_id\":");
            write_json_string(&mut out, &p.participant_id);
            out.push_str(",\"role\":");
            match &p.role {
                Some(r) => write_json_string(&mut out, r),
                None => out.push_str("null"),
            }
            out.push_str(",\"video_ssrc\":");
            match p.video_ssrc {
                Some(s) => {
                    let _ = write!(&mut out, "{s}");
                }
                None => out.push_str("null"),
            }
            out.push_str(",\"audio_ssrc\":");
            match p.audio_ssrc {
                Some(s) => {
                    let _ = write!(&mut out, "{s}");
                }
                None => out.push_str("null"),
            }
            out.push_str(",\"joined_offset_ms\":");
            let _ = write!(&mut out, "{}", p.joined_offset_ms);
            out.push_str(",\"segments_count\":");
            let _ = write!(&mut out, "{}", p.segments_count);
            out.push_str(",\"redacted_video_frames\":");
            let _ = write!(&mut out, "{}", p.redacted_video_frames);
            out.push_str(",\"redacted_audio_frames\":");
            let _ = write!(&mut out, "{}", p.redacted_audio_frames);
            out.push_str(",\"audit_head_hash\":\"");
            out.push_str(&hex_encode_32(&p.audit_head_hash));
            out.push_str("\"}");
        }
        out.push_str("],\"segments\":[");
        for (i, s) in self.segments.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"participant_id\":");
            write_json_string(&mut out, &s.participant_id);
            out.push_str(",\"sequence\":");
            let _ = write!(&mut out, "{}", s.sequence);
            out.push_str(",\"filename\":");
            write_json_string(&mut out, &s.filename);
            out.push_str(",\"format\":");
            write_json_string(&mut out, s.format.file_extension());
            out.push_str(",\"start_ms\":");
            let _ = write!(&mut out, "{}", s.start_ms);
            out.push_str(",\"wall_clock_start_ms\":");
            let _ = write!(&mut out, "{}", s.wall_clock_start_ms);
            out.push_str(",\"duration_ms\":");
            let _ = write!(&mut out, "{}", s.duration_ms);
            out.push_str(",\"bytes\":");
            let _ = write!(&mut out, "{}", s.bytes);
            out.push_str(",\"video_frames\":");
            let _ = write!(&mut out, "{}", s.video_frames);
            out.push_str(",\"audio_frames\":");
            let _ = write!(&mut out, "{}", s.audio_frames);
            out.push_str(",\"sha256\":\"");
            out.push_str(&hex_encode_32(&s.sha256));
            out.push_str("\"}");
        }
        out.push_str("],\"audit_log\":");
        self.audit_log.write_json_into(&mut out);
        out.push('}');
        out
    }
}

fn feed_str(hasher: &mut Sha256, s: &str) {
    hasher.update(&(s.len() as u64).to_be_bytes());
    hasher.update(s.as_bytes());
}

fn feed_opt_str(hasher: &mut Sha256, opt: Option<&str>) {
    match opt {
        Some(s) => {
            hasher.update(&[1]);
            feed_str(hasher, s);
        }
        None => hasher.update(&[0]),
    }
}

fn feed_opt_u32(hasher: &mut Sha256, opt: Option<u32>) {
    match opt {
        Some(v) => {
            hasher.update(&[1]);
            hasher.update(&v.to_be_bytes());
        }
        None => hasher.update(&[0]),
    }
}

#[derive(Debug)]
struct ParticipantState {
    recorder: Recorder,
    role: Option<String>,
    video_ssrc: Option<u32>,
    audio_ssrc: Option<u32>,
    joined_offset_ms: Option<u64>,
    segments_count: u64,
    individually_redacting: bool,
}

#[derive(Debug)]
enum MultiTrackPhase {
    Active {
        session_epoch_arrival: Option<Duration>,
        call_redaction: Option<String>,
    },
    Finalized,
}

/// Multi-participant legal recorder managing `N` independent per-participant [`Recorder`]
/// tracks under a shared synchronized wall-clock/NTP origin and unified PCI-DSS compliance
/// audit chain.
#[derive(Debug)]
pub struct MultiTrackRecorder {
    config: MultiTrackConfig,
    participants: BTreeMap<String, ParticipantState>,
    ssrc_index: BTreeMap<u32, String>,
    phase: MultiTrackPhase,
    sealed_segments: Vec<ManifestSegmentEntry>,
    audit_log: ComplianceAuditLog,
}

impl MultiTrackRecorder {
    /// Creates a new multi-track recording session from `config`.
    #[must_use]
    pub fn new(config: MultiTrackConfig) -> Self {
        let mut audit_log = ComplianceAuditLog::new();
        audit_log.append(
            0,
            AuditEventKind::RecordingStarted,
            format!(
                "session_id={},wall_clock_origin_ms={},ntp_origin={}",
                config.session_id, config.wall_clock_origin_ms, config.ntp_origin
            ),
        );
        Self {
            config,
            participants: BTreeMap::new(),
            ssrc_index: BTreeMap::new(),
            phase: MultiTrackPhase::Active {
                session_epoch_arrival: None,
                call_redaction: None,
            },
            sealed_segments: Vec::new(),
            audit_log,
        }
    }

    /// Returns the session-level [`MultiTrackConfig`].
    #[must_use]
    pub fn config(&self) -> &MultiTrackConfig {
        &self.config
    }

    /// Returns the unified session-level [`ComplianceAuditLog`].
    #[must_use]
    pub fn audit_log(&self) -> &ComplianceAuditLog {
        &self.audit_log
    }

    /// Returns the registered participant identifiers in deterministic sorted order.
    #[must_use]
    pub fn participant_ids(&self) -> Vec<&str> {
        self.participants.keys().map(String::as_str).collect()
    }

    /// Looks up the participant identifier bound to `ssrc`, if registered.
    #[must_use]
    pub fn participant_by_ssrc(&self, ssrc: u32) -> Option<&str> {
        self.ssrc_index.get(&ssrc).map(String::as_str)
    }

    /// Returns a read-only reference to a participant's underlying [`Recorder`].
    #[must_use]
    pub fn participant_recorder(&self, participant_id: &str) -> Option<&Recorder> {
        self.participants.get(participant_id).map(|p| &p.recorder)
    }

    /// Registers a new independent participant track in the session.
    ///
    /// If call-wide PCI-DSS redaction is currently active, the newly added participant
    /// immediately inherits the active redaction state so no sensitive media leaks.
    ///
    /// # Errors
    ///
    /// Returns:
    /// - [`RecordError::AlreadyFinalized`] if the session has already been finalized
    /// - [`RecordError::DuplicateParticipant`] if `participant_id` is already registered
    /// - [`RecordError::DuplicateSsrc`] if a configured SSRC is already bound to another track
    /// - Any [`Recorder::new`] validation error for `recorder_config`
    pub fn add_participant(&mut self, participant: ParticipantConfig) -> Result<()> {
        self.ensure_open()?;
        if self.participants.contains_key(&participant.participant_id) {
            return Err(RecordError::DuplicateParticipant(
                participant.participant_id,
            ));
        }

        // Validate SSRCs before mutating state.
        if let Some(v_ssrc) = participant.video_ssrc
            && self.ssrc_index.contains_key(&v_ssrc)
        {
            return Err(RecordError::DuplicateSsrc(v_ssrc));
        }
        if let Some(a_ssrc) = participant.audio_ssrc
            && (Some(a_ssrc) == participant.video_ssrc || self.ssrc_index.contains_key(&a_ssrc))
        {
            return Err(RecordError::DuplicateSsrc(a_ssrc));
        }

        let mut recorder = Recorder::new(participant.recorder_config)?;
        if let MultiTrackPhase::Active {
            call_redaction: Some(ref reason),
            ..
        } = self.phase
        {
            recorder.pause_redaction(reason.clone(), 0);
        }

        if let Some(v_ssrc) = participant.video_ssrc {
            self.ssrc_index
                .insert(v_ssrc, participant.participant_id.clone());
        }
        if let Some(a_ssrc) = participant.audio_ssrc {
            self.ssrc_index
                .insert(a_ssrc, participant.participant_id.clone());
        }

        self.participants.insert(
            participant.participant_id,
            ParticipantState {
                recorder,
                role: participant.role,
                video_ssrc: participant.video_ssrc,
                audio_ssrc: participant.audio_ssrc,
                joined_offset_ms: None,
                segments_count: 0,
                individually_redacting: false,
            },
        );
        Ok(())
    }

    /// Pauses recording for a single participant (for example, muting only the caller's
    /// track while they read a credit card number while keeping the agent's track live).
    ///
    /// # Errors
    ///
    /// Fails with [`RecordError::AlreadyFinalized`] or [`RecordError::UnknownParticipant`].
    pub fn pause_participant_redaction(
        &mut self,
        participant_id: &str,
        reason: impl Into<String>,
        ts_ms: u64,
    ) -> Result<()> {
        self.ensure_open()?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        if state.individually_redacting {
            return Ok(());
        }
        let reason = reason.into();
        state.individually_redacting = true;
        state.recorder.pause_redaction(reason.clone(), ts_ms);
        self.audit_log.append(
            ts_ms,
            AuditEventKind::RedactionPaused { reason },
            format!("scope=participant,participant_id={participant_id}"),
        );
        Ok(())
    }

    /// Resumes recording for a single participant.
    ///
    /// If call-wide redaction is still active, the participant remains suppressed until
    /// [`Self::resume_all_redaction`] is also called.
    ///
    /// # Errors
    ///
    /// Fails with [`RecordError::AlreadyFinalized`] or [`RecordError::UnknownParticipant`].
    pub fn resume_participant_redaction(&mut self, participant_id: &str, ts_ms: u64) -> Result<()> {
        self.ensure_open()?;
        let call_wide = self.is_call_wide_redacting();
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        if !state.individually_redacting {
            return Ok(());
        }
        state.individually_redacting = false;
        if !call_wide {
            state.recorder.resume_redaction(ts_ms);
        }
        self.audit_log.append(
            ts_ms,
            AuditEventKind::RedactionResumed,
            format!("scope=participant,participant_id={participant_id}"),
        );
        Ok(())
    }

    /// Returns `true` if `participant_id` is currently redacting (either individually or via
    /// call-wide redaction).
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownParticipant`] if `participant_id` is not registered.
    pub fn is_participant_redacting(&self, participant_id: &str) -> Result<bool> {
        let state = self
            .participants
            .get(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        Ok(state.recorder.is_redacting())
    }

    /// Pauses recording across all participants simultaneously (call-wide PCI-DSS redaction).
    pub fn pause_all_redaction(&mut self, reason: impl Into<String>, ts_ms: u64) {
        let MultiTrackPhase::Active { call_redaction, .. } = &mut self.phase else {
            return;
        };
        if call_redaction.is_some() {
            return;
        }
        let reason = reason.into();
        *call_redaction = Some(reason.clone());
        for state in self.participants.values_mut() {
            state.recorder.pause_redaction(reason.clone(), ts_ms);
        }
        self.audit_log.append(
            ts_ms,
            AuditEventKind::RedactionPaused { reason },
            "scope=call_wide",
        );
    }

    /// Resumes call-wide recording across all participants not individually redacted.
    pub fn resume_all_redaction(&mut self, ts_ms: u64) {
        let MultiTrackPhase::Active { call_redaction, .. } = &mut self.phase else {
            return;
        };
        if call_redaction.take().is_none() {
            return;
        }
        for state in self.participants.values_mut() {
            if !state.individually_redacting {
                state.recorder.resume_redaction(ts_ms);
            }
        }
        self.audit_log
            .append(ts_ms, AuditEventKind::RedactionResumed, "scope=call_wide");
    }

    /// Returns `true` if call-wide redaction is currently active.
    #[must_use]
    pub fn is_call_wide_redacting(&self) -> bool {
        matches!(
            self.phase,
            MultiTrackPhase::Active {
                call_redaction: Some(_),
                ..
            }
        )
    }

    /// Pushes a video frame for `participant_id` using a raw 32-bit RTP timestamp.
    ///
    /// # Errors
    ///
    /// Propagates unknown participant, finalized, or underlying recorder errors.
    pub fn push_video_rtp(
        &mut self,
        participant_id: &str,
        rtp_timestamp: u32,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        self.ensure_open()?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        state.joined_offset_ms.get_or_insert(0);
        let seg = state
            .recorder
            .push_video_rtp(rtp_timestamp, is_keyframe, data)?;
        Ok(seg.map(|s| self.record_sealed_segment(participant_id, s)))
    }

    /// Pushes a video frame for `participant_id` using a 32-bit RTP timestamp and a
    /// synchronized session arrival clock.
    ///
    /// # Errors
    ///
    /// Propagates unknown participant, finalized, or underlying recorder errors.
    pub fn push_video_rtp_at(
        &mut self,
        participant_id: &str,
        rtp_timestamp: u32,
        arrival: Duration,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        let MultiTrackPhase::Active {
            session_epoch_arrival,
            ..
        } = &mut self.phase
        else {
            return Err(RecordError::AlreadyFinalized);
        };
        let session_epoch = *session_epoch_arrival.get_or_insert(arrival);
        let offset_ms = u64::try_from(arrival.saturating_sub(session_epoch).as_millis())
            .map_err(|_| RecordError::TimestampOverflow)?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        state.joined_offset_ms.get_or_insert(offset_ms);
        let seg = state
            .recorder
            .push_video_rtp_at(rtp_timestamp, arrival, is_keyframe, data)?;
        Ok(seg.map(|s| self.record_sealed_segment(participant_id, s)))
    }

    /// Pushes an audio frame for `participant_id` using a raw 32-bit RTP timestamp.
    ///
    /// # Errors
    ///
    /// Propagates unknown participant, finalized, or underlying recorder errors.
    pub fn push_audio_rtp(
        &mut self,
        participant_id: &str,
        rtp_timestamp: u32,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        self.ensure_open()?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        state.joined_offset_ms.get_or_insert(0);
        let seg = state.recorder.push_audio_rtp(rtp_timestamp, data)?;
        Ok(seg.map(|s| self.record_sealed_segment(participant_id, s)))
    }

    /// Pushes an audio frame for `participant_id` using a 32-bit RTP timestamp and a
    /// synchronized session arrival clock.
    ///
    /// # Errors
    ///
    /// Propagates unknown participant, finalized, or underlying recorder errors.
    pub fn push_audio_rtp_at(
        &mut self,
        participant_id: &str,
        rtp_timestamp: u32,
        arrival: Duration,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        let MultiTrackPhase::Active {
            session_epoch_arrival,
            ..
        } = &mut self.phase
        else {
            return Err(RecordError::AlreadyFinalized);
        };
        let session_epoch = *session_epoch_arrival.get_or_insert(arrival);
        let offset_ms = u64::try_from(arrival.saturating_sub(session_epoch).as_millis())
            .map_err(|_| RecordError::TimestampOverflow)?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        state.joined_offset_ms.get_or_insert(offset_ms);
        let seg = state
            .recorder
            .push_audio_rtp_at(rtp_timestamp, arrival, data)?;
        Ok(seg.map(|s| self.record_sealed_segment(participant_id, s)))
    }

    /// Routes a video RTP frame directly by its registered SSRC.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownSsrc`] if `ssrc` is not bound to any participant.
    pub fn push_video_rtp_by_ssrc(
        &mut self,
        ssrc: u32,
        rtp_timestamp: u32,
        arrival: Duration,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        let participant_id = self
            .ssrc_index
            .get(&ssrc)
            .cloned()
            .ok_or(RecordError::UnknownSsrc(ssrc))?;
        self.push_video_rtp_at(&participant_id, rtp_timestamp, arrival, is_keyframe, data)
    }

    /// Routes an audio RTP frame directly by its registered SSRC.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownSsrc`] if `ssrc` is not bound to any participant.
    pub fn push_audio_rtp_by_ssrc(
        &mut self,
        ssrc: u32,
        rtp_timestamp: u32,
        arrival: Duration,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        let participant_id = self
            .ssrc_index
            .get(&ssrc)
            .cloned()
            .ok_or(RecordError::UnknownSsrc(ssrc))?;
        self.push_audio_rtp_at(&participant_id, rtp_timestamp, arrival, data)
    }

    /// Pushes a video frame for `participant_id` using a pre-normalized session timeline
    /// timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Propagates unknown participant, finalized, or underlying recorder errors.
    pub fn push_video_frame(
        &mut self,
        participant_id: &str,
        pts_ms: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        self.ensure_open()?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        state.joined_offset_ms.get_or_insert(0);
        let seg = state.recorder.push_video_frame(pts_ms, is_keyframe, data)?;
        Ok(seg.map(|s| self.record_sealed_segment(participant_id, s)))
    }

    /// Pushes an audio frame for `participant_id` using a pre-normalized session timeline
    /// timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Propagates unknown participant, finalized, or underlying recorder errors.
    pub fn push_audio_frame(
        &mut self,
        participant_id: &str,
        pts_ms: u64,
        data: &[u8],
    ) -> Result<Option<ParticipantSegment>> {
        self.ensure_open()?;
        let state = self
            .participants
            .get_mut(participant_id)
            .ok_or_else(|| RecordError::UnknownParticipant(participant_id.to_owned()))?;
        state.joined_offset_ms.get_or_insert(0);
        let seg = state.recorder.push_audio_frame(pts_ms, data)?;
        Ok(seg.map(|s| self.record_sealed_segment(participant_id, s)))
    }

    /// Finalizes all participant recorders, seals any trailing segments into the unified
    /// audit log, and returns `(trailing_segments, manifest)`.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::AlreadyFinalized`] if already finalized, or any underlying
    /// muxing error.
    pub fn finish(&mut self, ts_ms: u64) -> Result<(Vec<ParticipantSegment>, SessionManifest)> {
        let MultiTrackPhase::Active { call_redaction, .. } =
            std::mem::replace(&mut self.phase, MultiTrackPhase::Finalized)
        else {
            return Err(RecordError::AlreadyFinalized);
        };

        let ids: Vec<String> = self.participants.keys().cloned().collect();
        let mut final_segments = Vec::new();
        for id in &ids {
            let state = self
                .participants
                .get_mut(id)
                .ok_or_else(|| RecordError::UnknownParticipant(id.clone()))?;
            state.individually_redacting = false;
            let seg_opt = state.recorder.finish()?;
            if let Some(seg) = seg_opt {
                final_segments.push(self.record_sealed_segment(id, seg));
            }
        }

        if call_redaction.is_some() {
            self.audit_log
                .append(ts_ms, AuditEventKind::RedactionResumed, "scope=call_wide");
        }

        self.audit_log.append(
            ts_ms,
            AuditEventKind::RecordingFinalized,
            format!("session_id={}", self.config.session_id),
        );

        let participants: Vec<ManifestParticipantEntry> = self
            .participants
            .iter()
            .map(|(id, state)| ManifestParticipantEntry {
                participant_id: id.clone(),
                role: state.role.clone(),
                video_ssrc: state.video_ssrc,
                audio_ssrc: state.audio_ssrc,
                joined_offset_ms: state.joined_offset_ms.unwrap_or(0),
                segments_count: state.segments_count,
                redacted_video_frames: state.recorder.redacted_video_frames(),
                redacted_audio_frames: state.recorder.redacted_audio_frames(),
                audit_head_hash: state.recorder.audit_log().head_hash(),
            })
            .collect();

        let manifest_hash = SessionManifest::compute_hash(
            &self.config.session_id,
            self.config.wall_clock_origin_ms,
            self.config.ntp_origin,
            &participants,
            &self.sealed_segments,
            &self.audit_log.head_hash(),
        );

        let manifest = SessionManifest {
            session_id: self.config.session_id.clone(),
            wall_clock_origin_ms: self.config.wall_clock_origin_ms,
            ntp_origin: self.config.ntp_origin,
            participants,
            segments: self.sealed_segments.clone(),
            audit_log: self.audit_log.clone(),
            manifest_hash,
        };

        Ok((final_segments, manifest))
    }

    fn ensure_open(&self) -> Result<()> {
        match self.phase {
            MultiTrackPhase::Active { .. } => Ok(()),
            MultiTrackPhase::Finalized => Err(RecordError::AlreadyFinalized),
        }
    }

    fn record_sealed_segment(
        &mut self,
        participant_id: &str,
        segment: RecordedSegment,
    ) -> ParticipantSegment {
        let joined_offset_ms = self
            .participants
            .get_mut(participant_id)
            .map(|state| {
                state.segments_count += 1;
                state.joined_offset_ms.unwrap_or(0)
            })
            .unwrap_or(0);

        let digest = sha256(&segment.data);
        let wall_clock_start_ms = self
            .config
            .wall_clock_origin_ms
            .saturating_add(joined_offset_ms)
            .saturating_add(segment.start_ms);
        let filename = format!(
            "{}_{:06}.{}",
            participant_id,
            segment.sequence,
            segment.format.file_extension()
        );
        let bytes = segment.data.len() as u64;

        self.audit_log.append(
            joined_offset_ms
                .saturating_add(segment.start_ms)
                .saturating_add(segment.duration_ms),
            AuditEventKind::SegmentSealed {
                index: segment.sequence,
                filename: filename.clone(),
                bytes,
                sha256: digest,
            },
            format!("participant_id={participant_id},wall_clock_start_ms={wall_clock_start_ms}"),
        );

        self.sealed_segments.push(ManifestSegmentEntry {
            participant_id: participant_id.to_owned(),
            sequence: segment.sequence,
            filename,
            format: segment.format,
            start_ms: segment.start_ms,
            wall_clock_start_ms,
            duration_ms: segment.duration_ms,
            bytes,
            video_frames: segment.video_frames,
            audio_frames: segment.audio_frames,
            sha256: digest,
        });

        ParticipantSegment {
            participant_id: participant_id.to_owned(),
            segment,
            sha256: digest,
            wall_clock_start_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioTrackConfig, SegmentPolicy, VideoCodec, VideoTrackConfig};

    #[test]
    fn dual_track_agent_caller_legal_recording_with_per_participant_and_call_wide_redaction() {
        let origin_ms = 1_750_000_000_000u64;
        let mut session =
            MultiTrackRecorder::new(MultiTrackConfig::new("call-legal-001", origin_ms));

        let audio_only_cfg = || {
            RecorderConfig::new(
                ContainerFormat::Webm,
                None,
                Some(AudioTrackConfig::opus(48_000, 1)),
            )
            .with_segment_policy(SegmentPolicy::unsegmented())
        };

        session
            .add_participant(
                ParticipantConfig::new("agent", audio_only_cfg())
                    .with_role("agent")
                    .with_audio_ssrc(0x1111_0001),
            )
            .unwrap();
        session
            .add_participant(
                ParticipantConfig::new("caller", audio_only_cfg())
                    .with_role("caller")
                    .with_audio_ssrc(0x2222_0002),
            )
            .unwrap();

        assert_eq!(session.participant_by_ssrc(0x1111_0001), Some("agent"));
        assert_eq!(session.participant_by_ssrc(0x2222_0002), Some("caller"));

        // t=0: Both agent and caller speak (routed by SSRC)
        session
            .push_audio_rtp_by_ssrc(
                0x1111_0001,
                10_000,
                Duration::from_millis(0),
                b"AGENT-HELLO",
            )
            .unwrap();
        session
            .push_audio_rtp_by_ssrc(
                0x2222_0002,
                50_000,
                Duration::from_millis(200),
                b"CALLER-HELLO",
            )
            .unwrap();

        // t=500ms: Caller-only PCI-DSS redaction (caller reads card number while agent still recorded!)
        session
            .pause_participant_redaction("caller", "pci-dss-caller-pan", 500)
            .unwrap();
        assert!(session.is_participant_redacting("caller").unwrap());
        assert!(!session.is_participant_redacting("agent").unwrap());

        session
            .push_audio_rtp_by_ssrc(
                0x1111_0001,
                10_000 + 24_000,
                Duration::from_millis(500),
                b"AGENT-PROMPT",
            )
            .unwrap();
        session
            .push_audio_rtp_by_ssrc(
                0x2222_0002,
                50_000 + 24_000,
                Duration::from_millis(700),
                b"CALLER-SECRET-4111",
            )
            .unwrap();

        // t=1000ms: Call-wide redaction overlaps caller's individual redaction
        session.pause_all_redaction("pci-dss-ivr-handover", 1000);
        assert!(session.is_call_wide_redacting());
        assert!(session.is_participant_redacting("agent").unwrap());
        assert!(session.is_participant_redacting("caller").unwrap());

        session
            .push_audio_rtp_by_ssrc(
                0x1111_0001,
                10_000 + 48_000,
                Duration::from_millis(1000),
                b"AGENT-SECRET-PIN",
            )
            .unwrap();
        session
            .push_audio_rtp_by_ssrc(
                0x2222_0002,
                50_000 + 48_000,
                Duration::from_millis(1200),
                b"CALLER-SECRET-CVV",
            )
            .unwrap();

        // t=1500ms: Call-wide resumes -> agent resumes, caller MUST stay redacted until caller resumes!
        session.resume_all_redaction(1500);
        assert!(!session.is_call_wide_redacting());
        assert!(!session.is_participant_redacting("agent").unwrap());
        assert!(session.is_participant_redacting("caller").unwrap());

        session
            .push_audio_rtp_by_ssrc(
                0x1111_0001,
                10_000 + 72_000,
                Duration::from_millis(1500),
                b"AGENT-THANKS",
            )
            .unwrap();
        session
            .push_audio_rtp_by_ssrc(
                0x2222_0002,
                50_000 + 72_000,
                Duration::from_millis(1700),
                b"CALLER-STILL-SECRET",
            )
            .unwrap();

        // t=2000ms: Caller resumes
        session
            .resume_participant_redaction("caller", 2000)
            .unwrap();
        assert!(!session.is_participant_redacting("caller").unwrap());
        session
            .push_audio_rtp_by_ssrc(
                0x2222_0002,
                50_000 + 96_000,
                Duration::from_millis(2200),
                b"CALLER-BYE",
            )
            .unwrap();

        let (segments, manifest) = session.finish(2500).unwrap();
        assert_eq!(segments.len(), 2);

        let agent_seg = segments
            .iter()
            .find(|s| s.participant_id == "agent")
            .unwrap();
        let caller_seg = segments
            .iter()
            .find(|s| s.participant_id == "caller")
            .unwrap();

        // Agent: 3 public frames recorded, 1 redacted during call-wide window.
        assert_eq!(agent_seg.segment.audio_frames, 3);
        assert_eq!(agent_seg.wall_clock_start_ms, origin_ms);
        assert!(
            agent_seg
                .segment
                .data
                .windows(11)
                .any(|w| w == b"AGENT-HELLO")
        );
        assert!(
            agent_seg
                .segment
                .data
                .windows(12)
                .any(|w| w == b"AGENT-PROMPT")
        );
        assert!(
            agent_seg
                .segment
                .data
                .windows(12)
                .any(|w| w == b"AGENT-THANKS")
        );
        assert!(!agent_seg.segment.data.windows(6).any(|w| w == b"SECRET"));

        // Caller: joined at +200ms offset; 2 public frames recorded, 3 redacted!
        assert_eq!(caller_seg.segment.audio_frames, 2);
        assert_eq!(caller_seg.wall_clock_start_ms, origin_ms + 200);
        assert!(
            caller_seg
                .segment
                .data
                .windows(12)
                .any(|w| w == b"CALLER-HELLO")
        );
        assert!(
            caller_seg
                .segment
                .data
                .windows(10)
                .any(|w| w == b"CALLER-BYE")
        );
        assert!(!caller_seg.segment.data.windows(6).any(|w| w == b"SECRET"));

        // Manifest verification, NTP origin, JSON serialization, and tamper detection
        assert_eq!(manifest.verify(), Ok(()));
        assert_eq!(manifest.ntp_origin, unix_ms_to_ntp(origin_ms));
        assert_eq!(manifest.participants.len(), 2);
        assert_eq!(manifest.segments.len(), 2);
        assert_eq!(manifest.participants[0].redacted_audio_frames, 1); // agent
        assert_eq!(manifest.participants[1].redacted_audio_frames, 3); // caller

        let json = manifest.to_json();
        assert!(json.contains("\"session_id\":\"call-legal-001\""));
        assert!(json.contains("\"manifest_hash\":\""));
        assert!(json.contains("\"participant_id\":\"agent\""));
        assert!(json.contains("\"participant_id\":\"caller\""));

        // Single-bit tamper in manifest segment digest must fail verify()!
        let mut tampered_manifest = manifest.clone();
        tampered_manifest.segments[0].sha256[0] ^= 0x01;
        assert_eq!(
            tampered_manifest.verify(),
            Err(AuditError::ManifestHashMismatch)
        );
    }

    #[test]
    fn three_party_conference_multitrack_with_late_join_and_rotation() {
        let origin_ms = 1_760_000_000_000u64;
        let mut conf = MultiTrackRecorder::new(MultiTrackConfig::new("conf-3p", origin_ms));

        let av_cfg = || {
            RecorderConfig::new(
                ContainerFormat::Fmp4,
                Some(VideoTrackConfig::new(VideoCodec::H264, 1280, 720)),
                Some(AudioTrackConfig::opus(48_000, 2)),
            )
            .with_segment_policy(
                SegmentPolicy::default()
                    .with_max_duration_ms(1000)
                    .with_align_to_keyframe(true),
            )
        };

        for (id, v_ssrc, a_ssrc) in [
            ("alice", 1001, 2001),
            ("bob", 1002, 2002),
            ("carol", 1003, 2003),
        ] {
            conf.add_participant(
                ParticipantConfig::new(id, av_cfg())
                    .with_video_ssrc(v_ssrc)
                    .with_audio_ssrc(a_ssrc),
            )
            .unwrap();
        }

        // Reject duplicate participant or duplicate SSRC
        assert!(matches!(
            conf.add_participant(ParticipantConfig::new("alice", av_cfg())),
            Err(RecordError::DuplicateParticipant(_))
        ));
        assert!(matches!(
            conf.add_participant(ParticipantConfig::new("dave", av_cfg()).with_video_ssrc(1001)),
            Err(RecordError::DuplicateSsrc(1001))
        ));

        // Alice and Bob start at t=0, Carol joins at t=500ms; Alice rotates at t=1000ms.
        let mut emitted = Vec::new();
        assert!(
            conf.push_video_frame("alice", 0, true, b"ALICE-K0")
                .unwrap()
                .is_none()
        );
        assert!(
            conf.push_audio_frame("alice", 20, b"ALICE-A0")
                .unwrap()
                .is_none()
        );
        assert!(
            conf.push_video_frame("bob", 0, true, b"BOB-K0")
                .unwrap()
                .is_none()
        );
        assert!(
            conf.push_video_frame("carol", 500, true, b"CAROL-K0")
                .unwrap()
                .is_none()
        );

        // Keyframe at t=1000ms triggers Alice segment 0 rotation.
        let alice_seg0 = conf
            .push_video_frame("alice", 1000, true, b"ALICE-K1")
            .unwrap()
            .expect("alice segment 0 rotation");
        assert_eq!(alice_seg0.participant_id, "alice");
        assert_eq!(alice_seg0.segment.sequence, 0);
        emitted.push(alice_seg0);

        // Call-wide pause then add late participant "dave" who must inherit redaction immediately!
        conf.pause_all_redaction("board-executive-session", 1100);
        conf.add_participant(ParticipantConfig::new("dave", av_cfg()))
            .unwrap();
        assert!(conf.is_participant_redacting("dave").unwrap());
        conf.push_video_frame("dave", 1200, true, b"DAVE-SECRET")
            .unwrap();
        conf.resume_all_redaction(1500);
        assert!(!conf.is_participant_redacting("dave").unwrap());
        conf.push_video_frame("dave", 1600, true, b"DAVE-PUBLIC")
            .unwrap();

        let (trailing, manifest) = conf.finish(2000).unwrap();
        emitted.extend(trailing);

        // Total segments: alice(2) + bob(1) + carol(1) + dave(1) = 5 segments
        assert_eq!(emitted.len(), 5);
        assert_eq!(manifest.segments.len(), 5);
        assert_eq!(manifest.participants.len(), 4);
        assert_eq!(manifest.verify(), Ok(()));

        let dave_seg = emitted.iter().find(|s| s.participant_id == "dave").unwrap();
        assert_eq!(dave_seg.segment.video_frames, 1);
        assert!(
            dave_seg
                .segment
                .data
                .windows(11)
                .any(|w| w == b"DAVE-PUBLIC")
        );
        assert!(
            !dave_seg
                .segment
                .data
                .windows(11)
                .any(|w| w == b"DAVE-SECRET")
        );
    }

    #[test]
    fn b1_multitrack_finish_while_redacting_clears_call_wide_and_blocks_post_finish_ops() {
        let mut session =
            MultiTrackRecorder::new(MultiTrackConfig::new("call-b1", 1_750_000_000_000));
        let cfg = RecorderConfig::new(
            ContainerFormat::Webm,
            None,
            Some(AudioTrackConfig::opus(48_000, 1)),
        );
        session
            .add_participant(ParticipantConfig::new("p1", cfg))
            .unwrap();
        session.push_audio_frame("p1", 0, b"HELLO").unwrap();
        session.pause_all_redaction("pci-call-wide", 100);
        session
            .pause_participant_redaction("p1", "pci-single", 120)
            .unwrap();
        assert!(session.is_call_wide_redacting());
        assert!(session.is_participant_redacting("p1").unwrap());

        let (_segs, manifest) = session.finish(200).unwrap();
        assert_eq!(manifest.verify(), Ok(()));
        assert!(!session.is_call_wide_redacting());
        assert!(!session.is_participant_redacting("p1").unwrap());
        let log_len = session.audit_log().len();

        // Post-finish redaction calls must not flip state or append to audit log.
        session.pause_all_redaction("post-finish", 300);
        session.resume_all_redaction(400);
        assert!(!session.is_call_wide_redacting());
        assert_eq!(session.audit_log().len(), log_len);
        assert!(matches!(
            session.pause_participant_redaction("p1", "post", 500),
            Err(RecordError::AlreadyFinalized)
        ));
        assert!(matches!(
            session.resume_participant_redaction("p1", 600),
            Err(RecordError::AlreadyFinalized)
        ));
    }
}
