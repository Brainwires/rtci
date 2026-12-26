//! Keyframe-aligned segmenting recorders, crash-safe streaming disk recording, and
//! atomic file segment sinks.
//!
//! * [`Recorder`] wraps [`crate::sync::TimelineSync`] and either [`crate::webm::WebmMuxer`]
//!   or [`crate::fmp4::Fmp4Muxer`] to emit complete, self-contained [`RecordedSegment`]
//!   buffers in memory (ready for local disk or object-store upload such as S3/GCS without
//!   forcing any I/O model on callers).
//! * [`FileSegmentSink`] persists numbered [`RecordedSegment`] files atomically using a
//!   sibling `.tmp` file, `sync_all()`, and atomic `rename()`.
//! * [`StreamingRecorder`] (also constructible via [`Recorder::with_streaming_sink`]) with
//!   [`CrashSafeFileSink`] streams WebM `Cluster`s and fMP4 `init` + `moof+mdat` GOP
//!   fragments directly to `.inprogress` files on disk with per-fragment flush/sync and
//!   atomic rename on segment seal, ensuring an abrupt crash loses at most the single
//!   in-flight GOP. [`recover_inprogress_segments`] salvages `.inprogress` files after a
//!   crash.
//! * Both [`Recorder`] and [`StreamingRecorder`] support PCI-DSS pause/resume redaction
//!   and maintain a tamper-evident SHA-256 hash-chained [`ComplianceAuditLog`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::compliance::{AuditEventKind, ComplianceAuditLog, Sha256, sha256};
use crate::ebml::{self, VintSize};
use crate::error::{RecordError, Result};
use crate::fmp4::{Fmp4Config, Fmp4Muxer};
use crate::sync::TimelineSync;
use crate::webm::{self, WebmConfig, WebmMuxer};
use crate::{AudioTrackConfig, VideoTrackConfig};

/// Internal timeline track ID for the video track.
const SYNC_VIDEO_TRACK_ID: u32 = 1;
/// Internal timeline track ID for the audio track.
const SYNC_AUDIO_TRACK_ID: u32 = 2;

/// Suffix appended to actively streaming segment files prior to atomic seal.
pub const INPROGRESS_SUFFIX: &str = ".inprogress";

/// Output container format produced by [`Recorder`] and [`StreamingRecorder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContainerFormat {
    /// WebM / Matroska container (`.webm`).
    Webm,
    /// Fragmented MP4 / ISO BMFF CMAF container (`.mp4`).
    Fmp4,
}

impl ContainerFormat {
    /// Returns the conventional lowercase file extension for this container format.
    #[must_use]
    pub const fn file_extension(self) -> &'static str {
        match self {
            Self::Webm => "webm",
            Self::Fmp4 => "mp4",
        }
    }

    /// Infers a [`ContainerFormat`] from a lowercase file extension string.
    #[must_use]
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "webm" | "mkv" => Some(Self::Webm),
            "mp4" | "m4s" | "m4v" | "m4a" => Some(Self::Fmp4),
            _ => None,
        }
    }
}

/// Controls when [`Recorder`] or [`StreamingRecorder`] rotates and seals a segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPolicy {
    /// Maximum segment duration in milliseconds before rotation is triggered.
    pub max_duration_ms: Option<u64>,
    /// Maximum segment byte size before rotation is triggered.
    pub max_bytes: Option<usize>,
    /// When `true` and a video track is configured, rotation waits for the next video
    /// keyframe so segments never split mid-GOP.
    pub align_to_keyframe: bool,
}

impl Default for SegmentPolicy {
    fn default() -> Self {
        Self {
            max_duration_ms: None,
            max_bytes: None,
            align_to_keyframe: true,
        }
    }
}

impl SegmentPolicy {
    /// Creates a policy with no automatic rotation limits (single segment emitted on `finish()`).
    #[must_use]
    pub fn unsegmented() -> Self {
        Self::default()
    }

    /// Sets the maximum segment duration in milliseconds.
    #[must_use]
    pub fn with_max_duration_ms(mut self, max_duration_ms: u64) -> Self {
        self.max_duration_ms = Some(max_duration_ms);
        self
    }

    /// Sets the maximum segment size in bytes.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    /// Configures whether rotation waits for a video keyframe before cutting a segment.
    #[must_use]
    pub fn with_align_to_keyframe(mut self, align_to_keyframe: bool) -> Self {
        self.align_to_keyframe = align_to_keyframe;
        self
    }
}

/// A completed, self-contained recorded media segment ready for disk or object-store upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSegment {
    /// Zero-based monotonically increasing segment sequence number.
    pub sequence: u64,
    /// Unified recording timeline start timestamp of this segment in milliseconds.
    pub start_ms: u64,
    /// Duration covered by this segment in milliseconds.
    pub duration_ms: u64,
    /// Container format of `data`.
    pub format: ContainerFormat,
    /// Complete, self-contained container file bytes (headers/init segment + media data).
    pub data: Vec<u8>,
    /// Total number of video frames contained in this segment.
    pub video_frames: u64,
    /// Total number of audio frames contained in this segment.
    pub audio_frames: u64,
}

/// Metadata describing a segment sealed directly on disk by [`StreamingRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedSegment {
    /// Zero-based monotonically increasing segment sequence number.
    pub sequence: u64,
    /// Unified recording timeline start timestamp of this segment in milliseconds.
    pub start_ms: u64,
    /// Duration covered by this segment in milliseconds.
    pub duration_ms: u64,
    /// Container format of the file at `path`.
    pub format: ContainerFormat,
    /// Final atomically committed file path on disk.
    pub path: PathBuf,
    /// Exact byte size of the sealed file.
    pub bytes: u64,
    /// FIPS 180-4 SHA-256 digest of the complete file bytes.
    pub sha256: [u8; 32],
    /// Total number of video frames written into this segment.
    pub video_frames: u64,
    /// Total number of audio frames written into this segment.
    pub audio_frames: u64,
}

/// Metadata describing an `.inprogress` segment salvaged by [`recover_inprogress_segments`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredSegment {
    /// Final path to which the salvaged segment was atomically renamed.
    pub path: PathBuf,
    /// Original `.inprogress` path prior to recovery.
    pub original_path: PathBuf,
    /// Detected container format.
    pub format: ContainerFormat,
    /// Final valid byte length after truncating any partial trailing bytes.
    pub bytes: u64,
    /// Number of trailing partial/corrupt bytes truncated during salvage (`0` if clean).
    pub truncated_trailing_bytes: u64,
    /// Number of complete media units recovered (WebM `Cluster`s or fMP4 `moof+mdat` fragments).
    pub complete_units: u64,
    /// FIPS 180-4 SHA-256 digest of the salvaged file bytes.
    pub sha256: [u8; 32],
}

/// Configuration for [`Recorder`] and [`StreamingRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderConfig {
    /// Target container format (`Webm` or `Fmp4`).
    pub format: ContainerFormat,
    /// Optional video track configuration.
    pub video: Option<VideoTrackConfig>,
    /// Optional audio track configuration.
    pub audio: Option<AudioTrackConfig>,
    /// Segment rotation policy.
    pub segment_policy: SegmentPolicy,
}

impl RecorderConfig {
    /// Creates a new recorder configuration.
    #[must_use]
    pub fn new(
        format: ContainerFormat,
        video: Option<VideoTrackConfig>,
        audio: Option<AudioTrackConfig>,
    ) -> Self {
        Self {
            format,
            video,
            audio,
            segment_policy: SegmentPolicy::default(),
        }
    }

    /// Sets the [`SegmentPolicy`] for this recorder.
    #[must_use]
    pub fn with_segment_policy(mut self, segment_policy: SegmentPolicy) -> Self {
        self.segment_policy = segment_policy;
        self
    }
}

#[derive(Debug)]
enum ActiveSegmentMuxer {
    Webm(WebmMuxer<Vec<u8>>),
    Fmp4 { muxer: Fmp4Muxer, buffer: Vec<u8> },
}

impl ActiveSegmentMuxer {
    fn new(config: &RecorderConfig) -> Result<Self> {
        match config.format {
            ContainerFormat::Webm => {
                let muxer = WebmMuxer::new(
                    Vec::new(),
                    WebmConfig::new(config.video.clone(), config.audio.clone()),
                )?;
                Ok(Self::Webm(muxer))
            }
            ContainerFormat::Fmp4 => {
                let muxer =
                    Fmp4Muxer::new(Fmp4Config::new(config.video.clone(), config.audio.clone()))?;
                let buffer = muxer.init_segment()?;
                Ok(Self::Fmp4 { muxer, buffer })
            }
        }
    }

    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Webm(m) => m.estimated_total_bytes(),
            Self::Fmp4 { muxer, buffer } => {
                let buffered = muxer.buffered_payload_bytes();
                if buffered == 0 {
                    buffer.len()
                } else {
                    // Approximate moof + mdat header overhead for size-threshold checks.
                    buffer.len() + buffered + 128
                }
            }
        }
    }

    fn write_video(
        &mut self,
        rel_pts_ms: u64,
        track_ticks: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<()> {
        match self {
            Self::Webm(m) => m.write_video_frame(rel_pts_ms, is_keyframe, data),
            Self::Fmp4 { muxer, buffer } => {
                if let Some(frag) = muxer.write_video_frame(track_ticks, None, is_keyframe, data)? {
                    buffer.extend_from_slice(&frag);
                }
                Ok(())
            }
        }
    }

    fn write_audio(&mut self, rel_pts_ms: u64, track_ticks: u64, data: &[u8]) -> Result<()> {
        match self {
            Self::Webm(m) => m.write_audio_frame(rel_pts_ms, data),
            Self::Fmp4 { muxer, .. } => muxer.write_audio_frame(track_ticks, None, data),
        }
    }

    fn flush_boundary(&mut self) -> Result<()> {
        match self {
            Self::Webm(m) => m.flush_cluster(),
            Self::Fmp4 { muxer, buffer } => {
                if let Some(frag) = muxer.flush_fragment()? {
                    buffer.extend_from_slice(&frag);
                }
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<Vec<u8>> {
        match self {
            Self::Webm(m) => m.finish(),
            Self::Fmp4 {
                mut muxer,
                mut buffer,
            } => {
                if let Some(frag) = muxer.finish()? {
                    buffer.extend_from_slice(&frag);
                }
                Ok(buffer)
            }
        }
    }
}

#[derive(Debug)]
struct OpenSegment<M> {
    muxer: M,
    start_ms: Option<u64>,
    max_ms: u64,
    video_frames: u64,
    audio_frames: u64,
}

impl<M> OpenSegment<M> {
    fn new(muxer: M) -> Self {
        Self {
            muxer,
            start_ms: None,
            max_ms: 0,
            video_frames: 0,
            audio_frames: 0,
        }
    }

    fn has_frames(&self) -> bool {
        self.video_frames > 0 || self.audio_frames > 0
    }
}

#[derive(Debug)]
enum RecorderPhase<M> {
    /// Actively recording incoming frames into an open segment.
    Active {
        segment: Box<OpenSegment<M>>,
        /// Set after resuming from redaction so the next written frame flushes the prior
        /// cluster/fragment boundary before starting a fresh post-redaction GOP/cluster.
        gap_pending: bool,
    },
    /// Suppressing incoming frames for PCI-DSS / PII redaction while retaining the open
    /// segment for seamless resumption.
    Redacting { segment: Box<OpenSegment<M>> },
    /// Recording has been finalized; no further media or redaction transitions are possible.
    Finalized,
}

impl<M> RecorderPhase<M> {
    fn is_finalized(&self) -> bool {
        matches!(self, Self::Finalized)
    }

    fn is_redacting(&self) -> bool {
        matches!(self, Self::Redacting { .. })
    }
}

/// Server-side A/V synchronized segmenting recorder.
///
/// Accepts encoded video and audio frames (with either raw 32-bit RTP timestamps or
/// pre-normalized millisecond timestamps), synchronizes independent audio/video RTP
/// clocks across wraparounds and late joins, muxes into WebM or fMP4, emits
/// keyframe-aligned self-contained [`RecordedSegment`]s, supports PCI-DSS pause/resume
/// redaction, and maintains a SHA-256 hash-chained [`ComplianceAuditLog`].
#[derive(Debug)]
pub struct Recorder {
    config: RecorderConfig,
    sync: TimelineSync,
    phase: RecorderPhase<ActiveSegmentMuxer>,
    next_sequence: u64,
    last_ts_ms: u64,
    redacted_video_frames: u64,
    redacted_audio_frames: u64,
    audit_log: ComplianceAuditLog,
}

impl Recorder {
    /// Creates a new segmenting recorder from `config`.
    ///
    /// # Errors
    ///
    /// Validates tracks, codecs, and RTP clock rates immediately, returning
    /// [`RecordError::NoTracksConfigured`], [`RecordError::UnsupportedCodec`],
    /// [`RecordError::InvalidCodecConfig`], or [`RecordError::InvalidClockRate`] on invalid
    /// configuration.
    pub fn new(config: RecorderConfig) -> Result<Self> {
        let sync = build_timeline_sync(&config)?;
        let muxer = ActiveSegmentMuxer::new(&config)?;

        let mut audit_log = ComplianceAuditLog::new();
        audit_log.append(
            0,
            AuditEventKind::RecordingStarted,
            format!("format={}", config.format.file_extension()),
        );

        Ok(Self {
            config,
            sync,
            phase: RecorderPhase::Active {
                segment: Box::new(OpenSegment::new(muxer)),
                gap_pending: false,
            },
            next_sequence: 0,
            last_ts_ms: 0,
            redacted_video_frames: 0,
            redacted_audio_frames: 0,
            audit_log,
        })
    }

    /// Creates a crash-safe [`StreamingRecorder`] backed by `sink` that writes completed
    /// WebM `Cluster`s and fMP4 `init` + `moof+mdat` GOP fragments directly to disk.
    ///
    /// # Errors
    ///
    /// Validates tracks, codecs, and RTP clock rates immediately.
    pub fn with_streaming_sink(
        config: RecorderConfig,
        sink: CrashSafeFileSink,
    ) -> Result<StreamingRecorder> {
        StreamingRecorder::new(config, sink)
    }

    /// Returns the active [`RecorderConfig`].
    #[must_use]
    pub fn config(&self) -> &RecorderConfig {
        &self.config
    }

    /// Returns the sequence number that will be assigned to the next emitted segment.
    #[must_use]
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Pauses media recording for PCI-DSS / PII redaction.
    ///
    /// While redacting, incoming audio and video frames are suppressed and never written
    /// to RAM buffers or disk, while RTP timeline synchronization continues smoothly so
    /// recording resumes monotonically without timestamp drift. Calling this after
    /// [`Self::finish`] is a no-op and never appends to the compliance audit log.
    pub fn pause_redaction(&mut self, reason: impl Into<String>, ts_ms: u64) {
        if !matches!(self.phase, RecorderPhase::Active { .. }) {
            return;
        }
        let RecorderPhase::Active { segment, .. } =
            std::mem::replace(&mut self.phase, RecorderPhase::Finalized)
        else {
            unreachable!("checked above");
        };
        self.phase = RecorderPhase::Redacting { segment };
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        self.audit_log.append(
            ts_ms,
            AuditEventKind::RedactionPaused {
                reason: reason.into(),
            },
            "",
        );
    }

    /// Resumes media recording after a PCI-DSS / PII redaction window.
    ///
    /// Calling this when not redacting or after [`Self::finish`] is a no-op.
    pub fn resume_redaction(&mut self, ts_ms: u64) {
        if !matches!(self.phase, RecorderPhase::Redacting { .. }) {
            return;
        }
        let RecorderPhase::Redacting { segment } =
            std::mem::replace(&mut self.phase, RecorderPhase::Finalized)
        else {
            unreachable!("checked above");
        };
        self.phase = RecorderPhase::Active {
            segment,
            gap_pending: true,
        };
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        self.audit_log
            .append(ts_ms, AuditEventKind::RedactionResumed, "");
    }

    /// Returns `true` if the recorder is currently suppressing frames for redaction.
    #[must_use]
    pub fn is_redacting(&self) -> bool {
        self.phase.is_redacting()
    }

    /// Returns the total number of video frames suppressed during redaction windows.
    #[must_use]
    pub fn redacted_video_frames(&self) -> u64 {
        self.redacted_video_frames
    }

    /// Returns the total number of audio frames suppressed during redaction windows.
    #[must_use]
    pub fn redacted_audio_frames(&self) -> u64 {
        self.redacted_audio_frames
    }

    /// Returns a reference to the tamper-evident SHA-256 hash-chained [`ComplianceAuditLog`].
    #[must_use]
    pub fn audit_log(&self) -> &ComplianceAuditLog {
        &self.audit_log
    }

    /// Pushes an encoded video frame using its 32-bit RTP timestamp.
    ///
    /// Returns `Ok(Some(segment))` if this frame triggered rotation of the previous segment.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no video track is configured, `data` is empty (when not
    /// redacting), or muxing fails.
    pub fn push_video_rtp(
        &mut self,
        rtp_timestamp: u32,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.ensure_open()?;
        let synced = self.sync.observe(SYNC_VIDEO_TRACK_ID, rtp_timestamp)?;
        self.push_video_internal(synced.pts_ms, synced.track_ticks, is_keyframe, data)
    }

    /// Pushes an encoded video frame using its 32-bit RTP timestamp and a deterministic
    /// caller-supplied arrival time (for accurate A/V lip-sync with late-joining tracks).
    ///
    /// # Errors
    ///
    /// Fails if finalized, no video track is configured, `data` is empty (when not
    /// redacting), or muxing fails.
    pub fn push_video_rtp_at(
        &mut self,
        rtp_timestamp: u32,
        arrival: Duration,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.ensure_open()?;
        let synced = self
            .sync
            .observe_at(SYNC_VIDEO_TRACK_ID, rtp_timestamp, arrival)?;
        self.push_video_internal(synced.pts_ms, synced.track_ticks, is_keyframe, data)
    }

    /// Pushes an encoded audio frame using its 32-bit RTP timestamp.
    ///
    /// Returns `Ok(Some(segment))` if this frame triggered rotation of the previous segment.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no audio track is configured, `data` is empty (when not
    /// redacting), or muxing fails.
    pub fn push_audio_rtp(
        &mut self,
        rtp_timestamp: u32,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.ensure_open()?;
        let synced = self.sync.observe(SYNC_AUDIO_TRACK_ID, rtp_timestamp)?;
        self.push_audio_internal(synced.pts_ms, synced.track_ticks, data)
    }

    /// Pushes an encoded audio frame using its 32-bit RTP timestamp and a deterministic
    /// caller-supplied arrival time.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no audio track is configured, `data` is empty (when not
    /// redacting), or muxing fails.
    pub fn push_audio_rtp_at(
        &mut self,
        rtp_timestamp: u32,
        arrival: Duration,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.ensure_open()?;
        let synced = self
            .sync
            .observe_at(SYNC_AUDIO_TRACK_ID, rtp_timestamp, arrival)?;
        self.push_audio_internal(synced.pts_ms, synced.track_ticks, data)
    }

    /// Pushes an encoded video frame with a pre-normalized timeline timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no video track is configured, `data` is empty (when not
    /// redacting), or muxing fails.
    pub fn push_video_frame(
        &mut self,
        pts_ms: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.ensure_open()?;
        let clock_rate = self
            .config
            .video
            .as_ref()
            .ok_or(RecordError::UnknownTrack(SYNC_VIDEO_TRACK_ID))?
            .clock_rate;
        let ticks = ms_to_ticks(pts_ms, clock_rate)?;
        self.push_video_internal(pts_ms, ticks, is_keyframe, data)
    }

    /// Pushes an encoded audio frame with a pre-normalized timeline timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no audio track is configured, `data` is empty (when not
    /// redacting), or muxing fails.
    pub fn push_audio_frame(
        &mut self,
        pts_ms: u64,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.ensure_open()?;
        let clock_rate = self
            .config
            .audio
            .as_ref()
            .ok_or(RecordError::UnknownTrack(SYNC_AUDIO_TRACK_ID))?
            .clock_rate;
        let ticks = ms_to_ticks(pts_ms, clock_rate)?;
        self.push_audio_internal(pts_ms, ticks, data)
    }

    /// Finalizes the recorder and flushes the active segment if it contains any frames.
    ///
    /// Returns `Ok(None)` if no frames were recorded in the current segment. Subsequent
    /// calls to push frames or `finish()` return [`RecordError::AlreadyFinalized`].
    /// If redaction is active when `finish()` is called, a `RedactionResumed` audit entry
    /// is recorded prior to `RecordingFinalized` and [`Self::is_redacting`] becomes `false`.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::AlreadyFinalized`] if already finalized, or any muxing error.
    pub fn finish(&mut self) -> Result<Option<RecordedSegment>> {
        let prev = std::mem::replace(&mut self.phase, RecorderPhase::Finalized);
        let (segment, was_redacting) = match prev {
            RecorderPhase::Active { segment, .. } => (segment, false),
            RecorderPhase::Redacting { segment } => (segment, true),
            RecorderPhase::Finalized => return Err(RecordError::AlreadyFinalized),
        };

        let final_ts = self.last_ts_ms.max(segment.max_ms);
        if was_redacting {
            self.audit_log
                .append(final_ts, AuditEventKind::RedactionResumed, "");
        }

        let recorded = if segment.has_frames() {
            let start_ms = segment.start_ms.unwrap_or(0);
            let duration_ms = segment.max_ms.saturating_sub(start_ms);
            Some(self.build_segment(*segment, start_ms, duration_ms)?)
        } else {
            None
        };

        self.audit_log
            .append(final_ts, AuditEventKind::RecordingFinalized, "");
        Ok(recorded)
    }

    fn ensure_open(&self) -> Result<()> {
        if self.phase.is_finalized() {
            Err(RecordError::AlreadyFinalized)
        } else {
            Ok(())
        }
    }

    fn push_video_internal(
        &mut self,
        pts_ms: u64,
        track_ticks: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.last_ts_ms = self.last_ts_ms.max(pts_ms);
        match &mut self.phase {
            RecorderPhase::Finalized => return Err(RecordError::AlreadyFinalized),
            RecorderPhase::Redacting { .. } => {
                self.redacted_video_frames += 1;
                return Ok(None);
            }
            RecorderPhase::Active { .. } => {}
        }
        if data.is_empty() {
            return Err(RecordError::InvalidFramePayload(
                "video frame payload cannot be empty",
            ));
        }

        self.flush_pending_redaction_boundary()?;
        let emitted = self.maybe_rotate(pts_ms, is_keyframe)?;

        let RecorderPhase::Active { segment, .. } = &mut self.phase else {
            return Err(RecordError::AlreadyFinalized);
        };
        let seg_start = *segment.start_ms.get_or_insert(pts_ms);
        if pts_ms > segment.max_ms {
            segment.max_ms = pts_ms;
        }
        let rel_ms = pts_ms.saturating_sub(seg_start);

        segment
            .muxer
            .write_video(rel_ms, track_ticks, is_keyframe, data)?;
        segment.video_frames += 1;

        Ok(emitted)
    }

    fn push_audio_internal(
        &mut self,
        pts_ms: u64,
        track_ticks: u64,
        data: &[u8],
    ) -> Result<Option<RecordedSegment>> {
        self.last_ts_ms = self.last_ts_ms.max(pts_ms);
        match &mut self.phase {
            RecorderPhase::Finalized => return Err(RecordError::AlreadyFinalized),
            RecorderPhase::Redacting { .. } => {
                self.redacted_audio_frames += 1;
                return Ok(None);
            }
            RecorderPhase::Active { .. } => {}
        }
        if data.is_empty() {
            return Err(RecordError::InvalidFramePayload(
                "audio frame payload cannot be empty",
            ));
        }

        self.flush_pending_redaction_boundary()?;
        let emitted = self.maybe_rotate(pts_ms, false)?;

        let RecorderPhase::Active { segment, .. } = &mut self.phase else {
            return Err(RecordError::AlreadyFinalized);
        };
        let seg_start = *segment.start_ms.get_or_insert(pts_ms);
        if pts_ms > segment.max_ms {
            segment.max_ms = pts_ms;
        }
        let rel_ms = pts_ms.saturating_sub(seg_start);

        segment.muxer.write_audio(rel_ms, track_ticks, data)?;
        segment.audio_frames += 1;

        Ok(emitted)
    }

    fn flush_pending_redaction_boundary(&mut self) -> Result<()> {
        if let RecorderPhase::Active {
            segment,
            gap_pending,
        } = &mut self.phase
            && *gap_pending
        {
            *gap_pending = false;
            if segment.has_frames() {
                segment.muxer.flush_boundary()?;
            }
        }
        Ok(())
    }

    fn maybe_rotate(
        &mut self,
        incoming_pts_ms: u64,
        is_video_keyframe: bool,
    ) -> Result<Option<RecordedSegment>> {
        let RecorderPhase::Active { segment, .. } = &mut self.phase else {
            return Err(RecordError::AlreadyFinalized);
        };
        if !segment.has_frames() {
            return Ok(None);
        }

        let seg_start = segment.start_ms.unwrap_or(0);
        let policy = &self.config.segment_policy;

        let duration_reached = policy
            .max_duration_ms
            .is_some_and(|max_dur| incoming_pts_ms.saturating_sub(seg_start) >= max_dur);

        let bytes_reached = policy
            .max_bytes
            .is_some_and(|max_bytes| segment.muxer.estimated_bytes() >= max_bytes);

        if !duration_reached && !bytes_reached {
            return Ok(None);
        }

        // Enforce keyframe alignment when video is configured: never split mid-GOP.
        if policy.align_to_keyframe && self.config.video.is_some() && !is_video_keyframe {
            return Ok(None);
        }

        // Allocate the replacement muxer BEFORE moving the current segment out so an
        // allocation/initialization failure never leaves the recorder without an OpenSegment.
        let next_muxer = ActiveSegmentMuxer::new(&self.config)?;
        let old_segment = std::mem::replace(segment.as_mut(), OpenSegment::new(next_muxer));
        let duration_ms = incoming_pts_ms.saturating_sub(seg_start);
        let completed = self.build_segment(old_segment, seg_start, duration_ms)?;

        Ok(Some(completed))
    }

    fn build_segment(
        &mut self,
        segment: OpenSegment<ActiveSegmentMuxer>,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<RecordedSegment> {
        let data = segment.muxer.finish()?;
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        let digest = sha256(&data);
        let filename = format!(
            "segment_{sequence:06}.{}",
            self.config.format.file_extension()
        );
        self.audit_log.append(
            start_ms.saturating_add(duration_ms),
            AuditEventKind::SegmentSealed {
                index: sequence,
                filename,
                bytes: data.len() as u64,
                sha256: digest,
            },
            format!("format={}", self.config.format.file_extension()),
        );
        Ok(RecordedSegment {
            sequence,
            start_ms,
            duration_ms,
            format: self.config.format,
            data,
            video_frames: segment.video_frames,
            audio_frames: segment.audio_frames,
        })
    }
}

fn build_timeline_sync(config: &RecorderConfig) -> Result<TimelineSync> {
    if config.video.is_none() && config.audio.is_none() {
        return Err(RecordError::NoTracksConfigured);
    }

    let mut sync = TimelineSync::new();
    if let Some(ref v) = config.video {
        sync.add_track(SYNC_VIDEO_TRACK_ID, v.clock_rate)?;
    }
    if let Some(ref a) = config.audio {
        sync.add_track(SYNC_AUDIO_TRACK_ID, a.clock_rate)?;
    }
    Ok(sync)
}

fn validate_muxer_config(config: &RecorderConfig) -> Result<()> {
    match config.format {
        ContainerFormat::Webm => {
            let _ = WebmMuxer::new(
                io::sink(),
                WebmConfig::new(config.video.clone(), config.audio.clone()),
            )?;
        }
        ContainerFormat::Fmp4 => {
            let muxer =
                Fmp4Muxer::new(Fmp4Config::new(config.video.clone(), config.audio.clone()))?;
            let _ = muxer.init_segment()?;
        }
    }
    Ok(())
}

fn ms_to_ticks(ms: u64, clock_rate: u32) -> Result<u64> {
    let ticks = (u128::from(ms) * u128::from(clock_rate)) / 1_000;
    u64::try_from(ticks).map_err(|_| RecordError::TimestampOverflow)
}

/// Helper sink that writes numbered [`RecordedSegment`] files atomically to a local directory.
///
/// Writes go to a sibling `.tmp` file, call [`File::sync_all`], close the handle, and
/// atomically rename onto the target filename (plus parent-directory sync on Unix).
#[derive(Debug, Clone)]
pub struct FileSegmentSink {
    dir: PathBuf,
    prefix: String,
}

impl FileSegmentSink {
    /// Creates a new file sink writing `<dir>/<prefix>_<sequence:06>.<ext>`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, prefix: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            prefix: prefix.into(),
        }
    }

    /// Returns the output directory path.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Computes the output file path for `segment`.
    #[must_use]
    pub fn segment_path(&self, segment: &RecordedSegment) -> PathBuf {
        self.dir.join(format!(
            "{}_{:06}.{}",
            self.prefix,
            segment.sequence,
            segment.format.file_extension()
        ))
    }

    /// Creates the target directory if needed and atomically writes `segment.data` to disk
    /// via a sibling `.tmp` file, `File::sync_all()`, and `fs::rename()`, returning the
    /// final committed path.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::Io`] on filesystem failure (cleaning up any leftover `.tmp`
    /// file on write/sync failure).
    pub fn write_segment(&self, segment: &RecordedSegment) -> Result<PathBuf> {
        fs::create_dir_all(&self.dir)?;
        let path = self.segment_path(segment);
        atomic_write_file(&path, &segment.data)?;
        Ok(path)
    }
}

/// Configuration for [`StreamingRecorder`]'s crash-safe local file sink.
///
/// Each active segment streams directly to `<dir>/<prefix>_<sequence:06>.<ext>.inprogress`
/// with per-cluster / per-GOP flush (and optional `sync_data()`) and is atomically renamed
/// to `<dir>/<prefix>_<sequence:06>.<ext>` upon segment seal.
#[derive(Debug, Clone)]
pub struct CrashSafeFileSink {
    dir: PathBuf,
    prefix: String,
    sync_per_fragment: bool,
}

impl CrashSafeFileSink {
    /// Creates a new crash-safe sink with per-fragment `sync_data()` enabled by default.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, prefix: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            prefix: prefix.into(),
            sync_per_fragment: true,
        }
    }

    /// Configures whether [`File::sync_data`] is called after every flushed WebM `Cluster`
    /// or fMP4 `init`/`moof+mdat` fragment (defaults to `true`).
    #[must_use]
    pub fn with_sync_per_fragment(mut self, sync_per_fragment: bool) -> Self {
        self.sync_per_fragment = sync_per_fragment;
        self
    }

    /// Returns the output directory path.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the segment filename prefix.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Returns `true` if `sync_data()` is issued after every flushed cluster/fragment.
    #[must_use]
    pub fn sync_per_fragment(&self) -> bool {
        self.sync_per_fragment
    }

    /// Computes the final sealed segment path for `(sequence, format)`.
    #[must_use]
    pub fn segment_path(&self, sequence: u64, format: ContainerFormat) -> PathBuf {
        self.dir.join(format!(
            "{}_{:06}.{}",
            self.prefix,
            sequence,
            format.file_extension()
        ))
    }

    /// Computes the `.inprogress` path used while `(sequence, format)` is actively streaming.
    #[must_use]
    pub fn inprogress_path(&self, sequence: u64, format: ContainerFormat) -> PathBuf {
        self.dir.join(format!(
            "{}_{:06}.{}{}",
            self.prefix,
            sequence,
            format.file_extension(),
            INPROGRESS_SUFFIX
        ))
    }
}

/// Incremental file writer that hashes every committed byte with SHA-256 and flushes/syncs
/// per completed container unit (WebM header/cluster or fMP4 init/fragment).
#[derive(Debug)]
struct CrashSafeFileWriter {
    file: File,
    inprogress_path: PathBuf,
    sync_on_write: bool,
    hasher: Sha256,
    bytes_written: u64,
}

impl CrashSafeFileWriter {
    fn create(inprogress_path: PathBuf, sync_on_write: bool) -> Result<Self> {
        if let Some(parent) = inprogress_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&inprogress_path)?;
        Ok(Self {
            file,
            inprogress_path,
            sync_on_write,
            hasher: Sha256::new(),
            bytes_written: 0,
        })
    }

    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.write_all(data)?;
        Ok(())
    }

    fn sync_data_if_enabled(&mut self) -> Result<()> {
        self.file.flush()?;
        if self.sync_on_write {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn seal_into(self, final_path: &Path) -> Result<(u64, [u8; 32])> {
        let Self {
            mut file,
            inprogress_path,
            hasher,
            bytes_written,
            ..
        } = self;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        atomic_rename(&inprogress_path, final_path)?;
        if let Some(parent) = final_path.parent() {
            sync_parent_dir(parent)?;
        }
        Ok((bytes_written, hasher.finalize()))
    }
}

impl Write for CrashSafeFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.bytes_written += n as u64;
        }
        Ok(n)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.file.write_all(buf)?;
        self.hasher.update(buf);
        self.bytes_written += buf.len() as u64;
        self.file.flush()?;
        if self.sync_on_write {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()?;
        if self.sync_on_write {
            self.file.sync_data()?;
        }
        Ok(())
    }
}

#[derive(Debug)]
enum ActiveStreamingMuxer {
    Webm {
        muxer: WebmMuxer<CrashSafeFileWriter>,
        inprogress_path: PathBuf,
    },
    Fmp4 {
        muxer: Fmp4Muxer,
        writer: CrashSafeFileWriter,
    },
}

impl ActiveStreamingMuxer {
    fn new(
        config: &RecorderConfig,
        inprogress_path: PathBuf,
        sync_per_fragment: bool,
    ) -> Result<Self> {
        let mut writer = CrashSafeFileWriter::create(inprogress_path.clone(), sync_per_fragment)?;
        match config.format {
            ContainerFormat::Webm => {
                let muxer = WebmMuxer::new(
                    writer,
                    WebmConfig::new(config.video.clone(), config.audio.clone()),
                )?;
                Ok(Self::Webm {
                    muxer,
                    inprogress_path,
                })
            }
            ContainerFormat::Fmp4 => {
                let muxer =
                    Fmp4Muxer::new(Fmp4Config::new(config.video.clone(), config.audio.clone()))?;
                let init = muxer.init_segment()?;
                writer.write_chunk(&init)?;
                Ok(Self::Fmp4 { muxer, writer })
            }
        }
    }

    fn inprogress_path(&self) -> &Path {
        match self {
            Self::Webm {
                inprogress_path, ..
            } => inprogress_path,
            Self::Fmp4 { writer, .. } => &writer.inprogress_path,
        }
    }

    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Webm { muxer, .. } => muxer.estimated_total_bytes(),
            Self::Fmp4 { muxer, writer } => {
                let written = usize::try_from(writer.bytes_written).unwrap_or(usize::MAX);
                let buffered = muxer.buffered_payload_bytes();
                if buffered == 0 {
                    written
                } else {
                    written.saturating_add(buffered).saturating_add(128)
                }
            }
        }
    }

    fn write_video(
        &mut self,
        rel_pts_ms: u64,
        track_ticks: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<()> {
        match self {
            Self::Webm { muxer, .. } => muxer.write_video_frame(rel_pts_ms, is_keyframe, data),
            Self::Fmp4 { muxer, writer } => {
                if let Some(frag) = muxer.write_video_frame(track_ticks, None, is_keyframe, data)? {
                    writer.write_chunk(&frag)?;
                }
                Ok(())
            }
        }
    }

    fn write_audio(&mut self, rel_pts_ms: u64, track_ticks: u64, data: &[u8]) -> Result<()> {
        match self {
            Self::Webm { muxer, .. } => muxer.write_audio_frame(rel_pts_ms, data),
            Self::Fmp4 { muxer, .. } => muxer.write_audio_frame(track_ticks, None, data),
        }
    }

    fn flush_fragment(&mut self) -> Result<()> {
        match self {
            Self::Webm { muxer, .. } => muxer.flush_cluster(),
            Self::Fmp4 { muxer, writer } => {
                if let Some(frag) = muxer.flush_fragment()? {
                    writer.write_chunk(&frag)?;
                } else {
                    writer.sync_data_if_enabled()?;
                }
                Ok(())
            }
        }
    }

    fn seal(self, final_path: &Path) -> Result<(u64, [u8; 32])> {
        match self {
            Self::Webm { muxer, .. } => {
                let writer = muxer.finish()?;
                writer.seal_into(final_path)
            }
            Self::Fmp4 {
                mut muxer,
                mut writer,
            } => {
                if let Some(frag) = muxer.finish()? {
                    writer.write_chunk(&frag)?;
                }
                writer.seal_into(final_path)
            }
        }
    }
}

/// Crash-safe incremental streaming recorder that writes completed WebM `Cluster`s and
/// fMP4 `init` + `moof+mdat` GOP fragments directly to `.inprogress` files on disk.
///
/// Even if the process crashes or is killed (`kill -9`) before [`Self::finish`] is called,
/// all previously flushed headers and GOPs/clusters remain durably on disk inside the
/// `.inprogress` file (losing at most the single in-flight GOP) and can be salvaged with
/// [`recover_inprogress_segments`].
#[derive(Debug)]
pub struct StreamingRecorder {
    config: RecorderConfig,
    sink: CrashSafeFileSink,
    sync: TimelineSync,
    phase: RecorderPhase<Option<ActiveStreamingMuxer>>,
    next_sequence: u64,
    last_ts_ms: u64,
    redacted_video_frames: u64,
    redacted_audio_frames: u64,
    audit_log: ComplianceAuditLog,
}

impl StreamingRecorder {
    /// Creates a new crash-safe streaming recorder writing segments via `sink`.
    ///
    /// # Errors
    ///
    /// Validates tracks, codecs, and RTP clock rates immediately without creating any
    /// empty segment files on disk.
    pub fn new(config: RecorderConfig, sink: CrashSafeFileSink) -> Result<Self> {
        let sync = build_timeline_sync(&config)?;
        validate_muxer_config(&config)?;

        let mut audit_log = ComplianceAuditLog::new();
        audit_log.append(
            0,
            AuditEventKind::RecordingStarted,
            format!("mode=streaming,format={}", config.format.file_extension()),
        );

        Ok(Self {
            config,
            sink,
            sync,
            phase: RecorderPhase::Active {
                segment: Box::new(OpenSegment::new(None)),
                gap_pending: false,
            },
            next_sequence: 0,
            last_ts_ms: 0,
            redacted_video_frames: 0,
            redacted_audio_frames: 0,
            audit_log,
        })
    }

    /// Returns the active [`RecorderConfig`].
    #[must_use]
    pub fn config(&self) -> &RecorderConfig {
        &self.config
    }

    /// Returns the underlying [`CrashSafeFileSink`].
    #[must_use]
    pub fn sink(&self) -> &CrashSafeFileSink {
        &self.sink
    }

    /// Returns the sequence number that will be assigned to the next sealed segment.
    #[must_use]
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Returns the path of the currently open `.inprogress` segment file, if one is active.
    #[must_use]
    pub fn active_inprogress_path(&self) -> Option<&Path> {
        match &self.phase {
            RecorderPhase::Active { segment, .. } | RecorderPhase::Redacting { segment } => segment
                .muxer
                .as_ref()
                .map(ActiveStreamingMuxer::inprogress_path),
            RecorderPhase::Finalized => None,
        }
    }

    /// Pauses media recording for PCI-DSS / PII redaction.
    ///
    /// While redacting, incoming frames are completely suppressed (never written to disk
    /// or buffered in memory), while RTP timeline synchronization continues smoothly.
    /// Calling this after [`Self::finish`] is a no-op and never appends to the compliance
    /// audit log.
    pub fn pause_redaction(&mut self, reason: impl Into<String>, ts_ms: u64) {
        if !matches!(self.phase, RecorderPhase::Active { .. }) {
            return;
        }
        let RecorderPhase::Active { segment, .. } =
            std::mem::replace(&mut self.phase, RecorderPhase::Finalized)
        else {
            unreachable!("checked above");
        };
        self.phase = RecorderPhase::Redacting { segment };
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        self.audit_log.append(
            ts_ms,
            AuditEventKind::RedactionPaused {
                reason: reason.into(),
            },
            "",
        );
    }

    /// Resumes media recording after a PCI-DSS / PII redaction window.
    ///
    /// Calling this when not redacting or after [`Self::finish`] is a no-op.
    pub fn resume_redaction(&mut self, ts_ms: u64) {
        if !matches!(self.phase, RecorderPhase::Redacting { .. }) {
            return;
        }
        let RecorderPhase::Redacting { segment } =
            std::mem::replace(&mut self.phase, RecorderPhase::Finalized)
        else {
            unreachable!("checked above");
        };
        self.phase = RecorderPhase::Active {
            segment,
            gap_pending: true,
        };
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
        self.audit_log
            .append(ts_ms, AuditEventKind::RedactionResumed, "");
    }

    /// Returns `true` if the recorder is currently suppressing frames for redaction.
    #[must_use]
    pub fn is_redacting(&self) -> bool {
        self.phase.is_redacting()
    }

    /// Returns the total number of video frames suppressed during redaction windows.
    #[must_use]
    pub fn redacted_video_frames(&self) -> u64 {
        self.redacted_video_frames
    }

    /// Returns the total number of audio frames suppressed during redaction windows.
    #[must_use]
    pub fn redacted_audio_frames(&self) -> u64 {
        self.redacted_audio_frames
    }

    /// Returns a reference to the tamper-evident SHA-256 hash-chained [`ComplianceAuditLog`].
    #[must_use]
    pub fn audit_log(&self) -> &ComplianceAuditLog {
        &self.audit_log
    }

    /// Immediately flushes the currently buffered WebM `Cluster` or fMP4 `moof+mdat`
    /// fragment directly to the active `.inprogress` file on disk (and calls `sync_data()`
    /// if configured on [`CrashSafeFileSink`]).
    ///
    /// # Errors
    ///
    /// Fails if finalized or on I/O / muxing error.
    pub fn flush_fragment(&mut self) -> Result<()> {
        match &mut self.phase {
            RecorderPhase::Active { segment, .. } | RecorderPhase::Redacting { segment } => {
                if let Some(active) = segment.muxer.as_mut() {
                    active.flush_fragment()?;
                }
                Ok(())
            }
            RecorderPhase::Finalized => Err(RecordError::AlreadyFinalized),
        }
    }

    /// Pushes an encoded video frame using its 32-bit RTP timestamp.
    ///
    /// Returns `Ok(Some(sealed))` if this frame triggered segment rotation and atomic seal.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no video track is configured, `data` is empty (when not
    /// redacting), or on I/O / muxing error.
    pub fn push_video_rtp(
        &mut self,
        rtp_timestamp: u32,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.ensure_open()?;
        let synced = self.sync.observe(SYNC_VIDEO_TRACK_ID, rtp_timestamp)?;
        self.push_video_internal(synced.pts_ms, synced.track_ticks, is_keyframe, data)
    }

    /// Pushes an encoded video frame using its 32-bit RTP timestamp and a deterministic
    /// caller-supplied arrival time.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no video track is configured, `data` is empty (when not
    /// redacting), or on I/O / muxing error.
    pub fn push_video_rtp_at(
        &mut self,
        rtp_timestamp: u32,
        arrival: Duration,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.ensure_open()?;
        let synced = self
            .sync
            .observe_at(SYNC_VIDEO_TRACK_ID, rtp_timestamp, arrival)?;
        self.push_video_internal(synced.pts_ms, synced.track_ticks, is_keyframe, data)
    }

    /// Pushes an encoded audio frame using its 32-bit RTP timestamp.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no audio track is configured, `data` is empty (when not
    /// redacting), or on I/O / muxing error.
    pub fn push_audio_rtp(
        &mut self,
        rtp_timestamp: u32,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.ensure_open()?;
        let synced = self.sync.observe(SYNC_AUDIO_TRACK_ID, rtp_timestamp)?;
        self.push_audio_internal(synced.pts_ms, synced.track_ticks, data)
    }

    /// Pushes an encoded audio frame using its 32-bit RTP timestamp and a deterministic
    /// caller-supplied arrival time.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no audio track is configured, `data` is empty (when not
    /// redacting), or on I/O / muxing error.
    pub fn push_audio_rtp_at(
        &mut self,
        rtp_timestamp: u32,
        arrival: Duration,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.ensure_open()?;
        let synced = self
            .sync
            .observe_at(SYNC_AUDIO_TRACK_ID, rtp_timestamp, arrival)?;
        self.push_audio_internal(synced.pts_ms, synced.track_ticks, data)
    }

    /// Pushes an encoded video frame with a pre-normalized timeline timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no video track is configured, `data` is empty (when not
    /// redacting), or on I/O / muxing error.
    pub fn push_video_frame(
        &mut self,
        pts_ms: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.ensure_open()?;
        let clock_rate = self
            .config
            .video
            .as_ref()
            .ok_or(RecordError::UnknownTrack(SYNC_VIDEO_TRACK_ID))?
            .clock_rate;
        let ticks = ms_to_ticks(pts_ms, clock_rate)?;
        self.push_video_internal(pts_ms, ticks, is_keyframe, data)
    }

    /// Pushes an encoded audio frame with a pre-normalized timeline timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Fails if finalized, no audio track is configured, `data` is empty (when not
    /// redacting), or on I/O / muxing error.
    pub fn push_audio_frame(&mut self, pts_ms: u64, data: &[u8]) -> Result<Option<SealedSegment>> {
        self.ensure_open()?;
        let clock_rate = self
            .config
            .audio
            .as_ref()
            .ok_or(RecordError::UnknownTrack(SYNC_AUDIO_TRACK_ID))?
            .clock_rate;
        let ticks = ms_to_ticks(pts_ms, clock_rate)?;
        self.push_audio_internal(pts_ms, ticks, data)
    }

    /// Finalizes the streaming recorder, flushing any buffered final cluster/fragment,
    /// calling `sync_all()`, and atomically renaming the active `.inprogress` segment file
    /// to its final path.
    ///
    /// Returns `Ok(None)` if no frames were recorded in the active segment. If redaction is
    /// active when `finish()` is called, a `RedactionResumed` audit entry is recorded prior
    /// to `RecordingFinalized` and [`Self::is_redacting`] becomes `false`.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::AlreadyFinalized`] if already finalized, or any I/O or
    /// muxing error.
    pub fn finish(&mut self) -> Result<Option<SealedSegment>> {
        let prev = std::mem::replace(&mut self.phase, RecorderPhase::Finalized);
        let (mut segment, was_redacting) = match prev {
            RecorderPhase::Active { segment, .. } => (segment, false),
            RecorderPhase::Redacting { segment } => (segment, true),
            RecorderPhase::Finalized => return Err(RecordError::AlreadyFinalized),
        };

        let final_ts = self.last_ts_ms.max(segment.max_ms);
        if was_redacting {
            self.audit_log
                .append(final_ts, AuditEventKind::RedactionResumed, "");
        }

        let sealed = if let Some(active) = segment.muxer.take() {
            if segment.has_frames() {
                let start_ms = segment.start_ms.unwrap_or(0);
                let duration_ms = segment.max_ms.saturating_sub(start_ms);
                Some(self.seal_active(
                    active,
                    start_ms,
                    duration_ms,
                    segment.video_frames,
                    segment.audio_frames,
                )?)
            } else {
                let stale = active.inprogress_path().to_path_buf();
                drop(active);
                let _ = fs::remove_file(stale);
                None
            }
        } else {
            None
        };

        self.audit_log
            .append(final_ts, AuditEventKind::RecordingFinalized, "");
        Ok(sealed)
    }

    fn ensure_open(&self) -> Result<()> {
        if self.phase.is_finalized() {
            Err(RecordError::AlreadyFinalized)
        } else {
            Ok(())
        }
    }

    fn flush_pending_redaction_boundary(&mut self) -> Result<()> {
        if let RecorderPhase::Active {
            segment,
            gap_pending,
        } = &mut self.phase
            && *gap_pending
        {
            *gap_pending = false;
            if segment.has_frames()
                && let Some(active) = segment.muxer.as_mut()
            {
                active.flush_fragment()?;
            }
        }
        Ok(())
    }

    fn push_video_internal(
        &mut self,
        pts_ms: u64,
        track_ticks: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.last_ts_ms = self.last_ts_ms.max(pts_ms);
        match &mut self.phase {
            RecorderPhase::Finalized => return Err(RecordError::AlreadyFinalized),
            RecorderPhase::Redacting { .. } => {
                self.redacted_video_frames += 1;
                return Ok(None);
            }
            RecorderPhase::Active { .. } => {}
        }
        if data.is_empty() {
            return Err(RecordError::InvalidFramePayload(
                "video frame payload cannot be empty",
            ));
        }

        self.flush_pending_redaction_boundary()?;
        let emitted = self.maybe_rotate(pts_ms, is_keyframe)?;

        let inprogress_path = self
            .sink
            .inprogress_path(self.next_sequence, self.config.format);
        let sync_per_fragment = self.sink.sync_per_fragment;
        let RecorderPhase::Active { segment, .. } = &mut self.phase else {
            return Err(RecordError::AlreadyFinalized);
        };
        if segment.muxer.is_none() {
            segment.muxer = Some(ActiveStreamingMuxer::new(
                &self.config,
                inprogress_path,
                sync_per_fragment,
            )?);
        }
        let seg_start = *segment.start_ms.get_or_insert(pts_ms);
        if pts_ms > segment.max_ms {
            segment.max_ms = pts_ms;
        }
        let rel_ms = pts_ms.saturating_sub(seg_start);

        let active = segment.muxer.as_mut().expect("initialized above");
        active.write_video(rel_ms, track_ticks, is_keyframe, data)?;
        segment.video_frames += 1;

        Ok(emitted)
    }

    fn push_audio_internal(
        &mut self,
        pts_ms: u64,
        track_ticks: u64,
        data: &[u8],
    ) -> Result<Option<SealedSegment>> {
        self.last_ts_ms = self.last_ts_ms.max(pts_ms);
        match &mut self.phase {
            RecorderPhase::Finalized => return Err(RecordError::AlreadyFinalized),
            RecorderPhase::Redacting { .. } => {
                self.redacted_audio_frames += 1;
                return Ok(None);
            }
            RecorderPhase::Active { .. } => {}
        }
        if data.is_empty() {
            return Err(RecordError::InvalidFramePayload(
                "audio frame payload cannot be empty",
            ));
        }

        self.flush_pending_redaction_boundary()?;
        let emitted = self.maybe_rotate(pts_ms, false)?;

        let inprogress_path = self
            .sink
            .inprogress_path(self.next_sequence, self.config.format);
        let sync_per_fragment = self.sink.sync_per_fragment;
        let RecorderPhase::Active { segment, .. } = &mut self.phase else {
            return Err(RecordError::AlreadyFinalized);
        };
        if segment.muxer.is_none() {
            segment.muxer = Some(ActiveStreamingMuxer::new(
                &self.config,
                inprogress_path,
                sync_per_fragment,
            )?);
        }
        let seg_start = *segment.start_ms.get_or_insert(pts_ms);
        if pts_ms > segment.max_ms {
            segment.max_ms = pts_ms;
        }
        let rel_ms = pts_ms.saturating_sub(seg_start);

        let active = segment.muxer.as_mut().expect("initialized above");
        active.write_audio(rel_ms, track_ticks, data)?;
        segment.audio_frames += 1;

        Ok(emitted)
    }

    fn maybe_rotate(
        &mut self,
        incoming_pts_ms: u64,
        is_video_keyframe: bool,
    ) -> Result<Option<SealedSegment>> {
        let RecorderPhase::Active { segment, .. } = &mut self.phase else {
            return Err(RecordError::AlreadyFinalized);
        };
        if !segment.has_frames() {
            return Ok(None);
        }

        let seg_start = segment.start_ms.unwrap_or(0);
        let policy = &self.config.segment_policy;

        let duration_reached = policy
            .max_duration_ms
            .is_some_and(|max_dur| incoming_pts_ms.saturating_sub(seg_start) >= max_dur);

        let bytes_reached = policy.max_bytes.is_some_and(|max_bytes| {
            segment
                .muxer
                .as_ref()
                .is_some_and(|m| m.estimated_bytes() >= max_bytes)
        });

        if !duration_reached && !bytes_reached {
            return Ok(None);
        }

        if policy.align_to_keyframe && self.config.video.is_some() && !is_video_keyframe {
            return Ok(None);
        }

        let mut old_segment = std::mem::replace(segment.as_mut(), OpenSegment::new(None));
        let old_active = old_segment
            .muxer
            .take()
            .ok_or(RecordError::AlreadyFinalized)?;
        let duration_ms = incoming_pts_ms.saturating_sub(seg_start);
        let sealed = self.seal_active(
            old_active,
            seg_start,
            duration_ms,
            old_segment.video_frames,
            old_segment.audio_frames,
        )?;

        Ok(Some(sealed))
    }

    fn seal_active(
        &mut self,
        muxer: ActiveStreamingMuxer,
        start_ms: u64,
        duration_ms: u64,
        video_frames: u64,
        audio_frames: u64,
    ) -> Result<SealedSegment> {
        let sequence = self.next_sequence;
        let final_path = self.sink.segment_path(sequence, self.config.format);
        let (bytes, digest) = muxer.seal(&final_path)?;
        self.next_sequence += 1;

        let filename = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("segment")
            .to_owned();

        self.audit_log.append(
            start_ms.saturating_add(duration_ms),
            AuditEventKind::SegmentSealed {
                index: sequence,
                filename,
                bytes,
                sha256: digest,
            },
            format!("format={}", self.config.format.file_extension()),
        );

        Ok(SealedSegment {
            sequence,
            start_ms,
            duration_ms,
            format: self.config.format,
            path: final_path,
            bytes,
            sha256: digest,
            video_frames,
            audio_frames,
        })
    }
}

/// Scans `dir` for leftover `.inprogress` segment files left behind by an abrupt crash,
/// validates container headers, trims any partial trailing cluster/fragment bytes, and
/// atomically promotes each salvageable recording to its final `.webm` / `.mp4` path.
///
/// Files that do not contain valid container headers (for example, a crash before headers
/// finished flushing) or whose destination path already exists are left untouched.
///
/// # Errors
///
/// Returns [`RecordError::Io`] on directory or filesystem errors.
pub fn recover_inprogress_segments(dir: impl AsRef<Path>) -> Result<Vec<RecoveredSegment>> {
    let dir = dir.as_ref();
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut candidates = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(INPROGRESS_SUFFIX) {
            candidates.push(path);
        }
    }
    candidates.sort();

    let mut recovered = Vec::new();
    for inprogress_path in candidates {
        let Some(name) = inprogress_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stripped_name) = name.strip_suffix(INPROGRESS_SUFFIX) else {
            continue;
        };
        let final_path = dir.join(stripped_name);
        if final_path.exists() {
            continue;
        }
        let Some(ext) = final_path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(format) = ContainerFormat::from_extension(ext) else {
            continue;
        };

        let data = fs::read(&inprogress_path)?;
        let salvaged = match format {
            ContainerFormat::Webm => salvage_webm(&data),
            ContainerFormat::Fmp4 => salvage_fmp4(&data),
        };
        let Some((valid_len, complete_units)) = salvaged else {
            continue;
        };

        let truncated_trailing_bytes = (data.len() - valid_len) as u64;
        {
            let file = OpenOptions::new().write(true).open(&inprogress_path)?;
            if truncated_trailing_bytes > 0 {
                file.set_len(valid_len as u64)?;
            }
            file.sync_all()?;
        }

        atomic_rename(&inprogress_path, &final_path)?;
        sync_parent_dir(dir)?;

        let digest = sha256(&data[..valid_len]);
        recovered.push(RecoveredSegment {
            path: final_path,
            original_path: inprogress_path,
            format,
            bytes: valid_len as u64,
            truncated_trailing_bytes,
            complete_units,
            sha256: digest,
        });
    }

    Ok(recovered)
}

/// Validates a streaming WebM file and returns `(valid_len, complete_cluster_count)`.
///
/// Requires a complete EBML header plus a streaming `Segment` containing complete `Info`
/// and `Tracks` elements. Any partial/corrupt trailing `Cluster` is trimmed cleanly.
fn salvage_webm(data: &[u8]) -> Option<(usize, u64)> {
    // 1. Complete EBML header
    let (ebml_id, id_len) = ebml::decode_element_id(data).ok()?;
    if ebml_id != webm::ids::EBML {
        return None;
    }
    let (ebml_sz, sz_len) = ebml::decode_vint_size(&data[id_len..]).ok()?;
    let VintSize::Known(ebml_body_len) = ebml_sz else {
        return None;
    };
    let ebml_end = id_len
        .checked_add(sz_len)?
        .checked_add(usize::try_from(ebml_body_len).ok()?)?;
    if ebml_end > data.len() {
        return None;
    }

    // 2. Segment element (typically unknown streaming size, or known size)
    let seg_slice = &data[ebml_end..];
    let (seg_id, seg_id_len) = ebml::decode_element_id(seg_slice).ok()?;
    if seg_id != webm::ids::SEGMENT {
        return None;
    }
    let (seg_sz, seg_sz_len) = ebml::decode_vint_size(&seg_slice[seg_id_len..]).ok()?;
    let mut pos = ebml_end.checked_add(seg_id_len)?.checked_add(seg_sz_len)?;
    let seg_limit = match seg_sz {
        VintSize::Unknown => data.len(),
        VintSize::Known(n) => {
            let end = pos.checked_add(usize::try_from(n).ok()?)?;
            end.min(data.len())
        }
    };

    // 3. Walk Segment children: require Info + Tracks, count complete Clusters.
    let mut saw_info = false;
    let mut saw_tracks = false;
    let mut clusters = 0u64;
    let mut valid_end = pos;

    while pos < seg_limit {
        let rest = &data[pos..seg_limit];
        let Ok((child_id, child_id_len)) = ebml::decode_element_id(rest) else {
            break;
        };
        let Ok((child_sz, child_sz_len)) = ebml::decode_vint_size(&rest[child_id_len..]) else {
            break;
        };
        let VintSize::Known(body_len) = child_sz else {
            break;
        };
        let Ok(body_len_usize) = usize::try_from(body_len) else {
            break;
        };
        let Some(elem_end) = pos
            .checked_add(child_id_len)
            .and_then(|v| v.checked_add(child_sz_len))
            .and_then(|v| v.checked_add(body_len_usize))
        else {
            break;
        };
        if elem_end > seg_limit {
            break;
        }
        match child_id {
            webm::ids::INFO => saw_info = true,
            webm::ids::TRACKS => saw_tracks = true,
            webm::ids::CLUSTER => clusters += 1,
            _ => {}
        }
        pos = elem_end;
        valid_end = elem_end;
    }

    if saw_info && saw_tracks {
        Some((valid_end, clusters))
    } else {
        None
    }
}

/// Validates a fragmented MP4 file and returns `(valid_len, complete_fragment_count)`.
///
/// Requires complete `ftyp` and `moov` boxes, and only keeps complete `moof` + `mdat` pairs
/// (never leaving a dangling `moof` without its matching `mdat`).
fn salvage_fmp4(data: &[u8]) -> Option<(usize, u64)> {
    let mut pos = 0usize;
    let mut saw_ftyp = false;
    let mut saw_moov = false;
    let mut pending_moof = false;
    let mut valid_end = 0usize;
    let mut fragments = 0u64;

    while pos + 8 <= data.len() {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let box_type = &data[pos + 4..pos + 8];
        let box_len: usize = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let size64 = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
            if size64 < 16 {
                break;
            }
            usize::try_from(size64).ok()?
        } else {
            if size32 < 8 {
                break;
            }
            size32 as usize
        };

        let Some(box_end) = pos.checked_add(box_len) else {
            break;
        };
        if box_end > data.len() {
            break;
        }

        match box_type {
            b"ftyp" => {
                saw_ftyp = true;
                if saw_moov {
                    valid_end = box_end;
                }
            }
            b"moov" => {
                saw_moov = true;
                if saw_ftyp {
                    valid_end = box_end;
                }
            }
            b"moof" => {
                pending_moof = true;
            }
            b"mdat" => {
                if pending_moof && saw_ftyp && saw_moov {
                    pending_moof = false;
                    fragments += 1;
                    valid_end = box_end;
                } else {
                    break;
                }
            }
            _ => {
                if !pending_moof && saw_ftyp && saw_moov {
                    valid_end = box_end;
                }
            }
        }

        pos = box_end;
    }

    if saw_ftyp && saw_moov && valid_end > 0 {
        Some((valid_end, fragments))
    } else {
        None
    }
}

/// Atomically writes `data` to `final_path` via `<final_path>.tmp`, `sync_all()`, and
/// `rename()` (plus parent directory sync on Unix).
pub(crate) fn atomic_write_file(final_path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp_os = final_path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        atomic_rename(&tmp_path, final_path)?;
        if let Some(parent) = final_path.parent() {
            sync_parent_dir(parent)?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RecordError::Io(err));
    }
    Ok(())
}

fn atomic_rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        if to.exists() {
            fs::remove_file(to)?;
        }
    }
    fs::rename(from, to)
}

fn sync_parent_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        if !dir.as_os_str().is_empty() {
            let d = File::open(dir)?;
            d.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compliance::AuditError;
    use crate::{AudioTrackConfig, VideoCodec, VideoTrackConfig};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut dir = std::env::temp_dir();
        dir.push(format!("rtci_record_{tag}_{}_{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keyframe_aligned_rotation_never_splits_mid_gop_webm_and_fmp4() {
        for (format, codec) in [
            (ContainerFormat::Webm, VideoCodec::Vp9),
            (ContainerFormat::Fmp4, VideoCodec::H264),
        ] {
            let config = RecorderConfig::new(
                format,
                Some(VideoTrackConfig::new(codec, 1280, 720)),
                Some(AudioTrackConfig::opus(48_000, 2)),
            )
            .with_segment_policy(
                SegmentPolicy::default()
                    .with_max_duration_ms(1000)
                    .with_align_to_keyframe(true),
            );

            let mut rec = Recorder::new(config).unwrap();
            let mut segments = Vec::new();

            // GOP 0: keyframe at 0 ms, delta frames up to 1500 ms (past 1000 ms limit!).
            // Must NOT rotate on delta frames or audio frames!
            assert!(rec.push_video_frame(0, true, b"KEY-0").unwrap().is_none());
            assert!(rec.push_audio_frame(0, b"AUD-0").unwrap().is_none());
            assert!(
                rec.push_video_frame(500, false, b"P-500")
                    .unwrap()
                    .is_none()
            );
            assert!(rec.push_audio_frame(500, b"AUD-500").unwrap().is_none());
            // At 1000 ms and 1400 ms, duration >= max_duration_ms, but NOT a keyframe!
            assert!(
                rec.push_video_frame(1000, false, b"P-1000")
                    .unwrap()
                    .is_none()
            );
            assert!(rec.push_audio_frame(1200, b"AUD-1200").unwrap().is_none());
            assert!(
                rec.push_video_frame(1400, false, b"P-1400")
                    .unwrap()
                    .is_none()
            );

            // Keyframe at 1500 ms MUST trigger rotation of segment 0!
            let seg0 = rec
                .push_video_frame(1500, true, b"KEY-1")
                .unwrap()
                .expect("keyframe past max_duration_ms must emit segment 0");
            assert_eq!(seg0.sequence, 0);
            assert_eq!(seg0.start_ms, 0);
            assert_eq!(seg0.duration_ms, 1500);
            assert_eq!(seg0.video_frames, 4); // KEY-0, P-500, P-1000, P-1400
            assert_eq!(seg0.audio_frames, 3); // AUD-0, AUD-500, AUD-1200
            assert_eq!(seg0.format, format);
            segments.push(seg0);

            // GOP 1 frames in segment 1
            assert!(rec.push_audio_frame(1520, b"AUD-1520").unwrap().is_none());
            assert!(
                rec.push_video_frame(2000, false, b"P-2000")
                    .unwrap()
                    .is_none()
            );

            // Finish flushes segment 1 cleanly
            let seg1 = rec
                .finish()
                .unwrap()
                .expect("finish must flush trailing segment 1");
            assert_eq!(seg1.sequence, 1);
            assert_eq!(seg1.start_ms, 1500);
            assert_eq!(seg1.duration_ms, 500);
            assert_eq!(seg1.video_frames, 2); // KEY-1, P-2000
            assert_eq!(seg1.audio_frames, 1); // AUD-1520
            segments.push(seg1);

            // Subsequent push or finish must fail with AlreadyFinalized.
            assert!(matches!(
                rec.push_video_frame(2500, true, b"late"),
                Err(RecordError::AlreadyFinalized)
            ));
            assert!(matches!(rec.finish(), Err(RecordError::AlreadyFinalized)));

            // Audit log verifies cleanly and records Started + 2 SegmentSealed + Finalized.
            assert_eq!(rec.audit_log().verify_chain(), Ok(()));
            assert_eq!(rec.audit_log().len(), 4);

            // Verify every emitted segment is a complete self-contained container.
            for seg in &segments {
                match format {
                    ContainerFormat::Webm => {
                        assert_eq!(&seg.data[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
                    }
                    ContainerFormat::Fmp4 => {
                        assert_eq!(&seg.data[4..8], b"ftyp");
                        assert!(seg.data.windows(4).any(|w| w == b"moov"));
                        assert!(seg.data.windows(4).any(|w| w == b"moof"));
                        assert!(seg.data.windows(4).any(|w| w == b"mdat"));
                    }
                }
            }
        }
    }

    #[test]
    fn recorder_rtp_wraparound_and_max_bytes_rotation() {
        let config = RecorderConfig::new(
            ContainerFormat::Webm,
            Some(VideoTrackConfig::new(VideoCodec::Av1, 640, 360)),
            Some(AudioTrackConfig::opus(48_000, 1)),
        )
        .with_segment_policy(
            SegmentPolicy::default()
                .with_max_bytes(256)
                .with_align_to_keyframe(true),
        );

        let mut rec = Recorder::new(config).unwrap();

        // Start right before 32-bit RTP wraparound.
        let v_rtp_0 = 0xFFFF_F000u32;
        let a_rtp_0 = 0xFFFF_FE00u32;
        assert!(
            rec.push_video_rtp_at(v_rtp_0, Duration::from_millis(0), true, &[0xAB; 200])
                .unwrap()
                .is_none()
        );
        assert!(
            rec.push_audio_rtp_at(a_rtp_0, Duration::from_millis(20), &[0xCD; 64])
                .unwrap()
                .is_none()
        );

        // Next video keyframe crosses 32-bit wraparound (+45_000 ticks = 500 ms) and triggers byte rotation.
        let v_rtp_1 = v_rtp_0.wrapping_add(45_000);
        let seg0 = rec
            .push_video_rtp_at(v_rtp_1, Duration::from_millis(500), true, &[0xEF; 100])
            .unwrap()
            .expect("max_bytes should trigger rotation on keyframe");
        assert_eq!(seg0.sequence, 0);
        assert_eq!(seg0.start_ms, 0);
        assert_eq!(seg0.duration_ms, 500);

        let seg1 = rec.finish().unwrap().expect("segment 1");
        assert_eq!(seg1.sequence, 1);
        assert_eq!(seg1.start_ms, 500);
    }

    #[test]
    fn file_segment_sink_writes_atomically_without_leftover_tmp() {
        let dir = unique_temp_dir("atomic_sink");

        let sink = FileSegmentSink::new(&dir, "session");
        let seg = RecordedSegment {
            sequence: 3,
            start_ms: 6000,
            duration_ms: 2000,
            format: ContainerFormat::Fmp4,
            data: b"example-fmp4-bytes-atomic".to_vec(),
            video_frames: 60,
            audio_frames: 100,
        };

        let path = sink.write_segment(&seg).unwrap();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("session_000003.mp4")
        );
        assert_eq!(fs::read(&path).unwrap(), b"example-fmp4-bytes-atomic");

        // Overwrite with updated bytes: must succeed cleanly with zero leftover .tmp files.
        let seg2 = RecordedSegment {
            data: b"updated-atomic-payload-v2".to_vec(),
            ..seg
        };
        let path2 = sink.write_segment(&seg2).unwrap();
        assert_eq!(path2, path);
        assert_eq!(fs::read(&path2).unwrap(), b"updated-atomic-payload-v2");

        let files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec!["session_000003.mp4"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_only_segmentation_and_empty_finish() {
        // Empty recorder returns Ok(None) on finish().
        let empty_cfg = RecorderConfig::new(
            ContainerFormat::Webm,
            None,
            Some(AudioTrackConfig::opus(48_000, 2)),
        );
        let mut empty_rec = Recorder::new(empty_cfg).unwrap();
        assert!(empty_rec.finish().unwrap().is_none());

        // Audio-only recorder rotates strictly on max_duration_ms.
        let cfg = RecorderConfig::new(
            ContainerFormat::Fmp4,
            None,
            Some(AudioTrackConfig::opus(48_000, 2)),
        )
        .with_segment_policy(SegmentPolicy::default().with_max_duration_ms(1000));

        let mut rec = Recorder::new(cfg).unwrap();
        assert!(rec.push_audio_frame(0, b"a0").unwrap().is_none());
        assert!(rec.push_audio_frame(500, b"a1").unwrap().is_none());
        let seg0 = rec
            .push_audio_frame(1000, b"a2")
            .unwrap()
            .expect("audio-only rotation at 1000 ms");
        assert_eq!(seg0.sequence, 0);
        assert_eq!(seg0.duration_ms, 1000);
        assert_eq!(seg0.audio_frames, 2);
        assert_eq!(seg0.video_frames, 0);

        let seg1 = rec.finish().unwrap().expect("trailing audio segment");
        assert_eq!(seg1.sequence, 1);
        assert_eq!(seg1.start_ms, 1000);
        assert_eq!(seg1.audio_frames, 1);
    }

    #[test]
    fn streaming_recorder_crash_recovery_preserves_flushed_gops_webm_and_fmp4() {
        for (format, codec) in [
            (ContainerFormat::Webm, VideoCodec::Vp9),
            (ContainerFormat::Fmp4, VideoCodec::H264),
        ] {
            let dir = unique_temp_dir(&format!("crash_{}", format.file_extension()));
            let config = RecorderConfig::new(
                format,
                Some(VideoTrackConfig::new(codec, 1280, 720)),
                Some(AudioTrackConfig::opus(48_000, 2)),
            )
            .with_segment_policy(SegmentPolicy::unsegmented());

            let sink = CrashSafeFileSink::new(&dir, "call").with_sync_per_fragment(true);
            {
                let mut rec = Recorder::with_streaming_sink(config, sink).unwrap();

                // Write 3 complete GOPs (GOP 0, GOP 1, GOP 2) plus a 4th in-flight GOP 3.
                // Each new keyframe flushes the prior completed Cluster / moof+mdat directly
                // to the .inprogress file on disk!
                rec.push_video_frame(0, true, b"GOP0-KEY").unwrap();
                rec.push_audio_frame(20, b"GOP0-AUD").unwrap();
                rec.push_video_frame(33, false, b"GOP0-DELTA").unwrap();

                rec.push_video_frame(1000, true, b"GOP1-KEY").unwrap();
                rec.push_audio_frame(1020, b"GOP1-AUD").unwrap();
                rec.push_video_frame(1033, false, b"GOP1-DELTA").unwrap();

                rec.push_video_frame(2000, true, b"GOP2-KEY").unwrap();
                rec.push_audio_frame(2020, b"GOP2-AUD").unwrap();
                rec.push_video_frame(2033, false, b"GOP2-DELTA").unwrap();

                // Starting GOP 3 flushes GOP 2 cleanly to disk; GOP 3 remains in-flight.
                rec.push_video_frame(3000, true, b"GOP3-INFLIGHT").unwrap();

                assert!(rec.active_inprogress_path().is_some());
                // Simulate abrupt process crash / `kill -9` by dropping without `finish()`!
            }

            // Verify `.inprogress` exists on disk before recovery.
            let inprog = dir.join(format!(
                "call_000000.{}.inprogress",
                format.file_extension()
            ));
            assert!(inprog.exists(), "expected .inprogress file on disk");

            // Also append simulated partial/corrupt trailing bytes (mid-write crash) to
            // prove recovery truncates partial writes cleanly!
            {
                let mut f = OpenOptions::new().append(true).open(&inprog).unwrap();
                f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42]).unwrap();
            }

            let recovered = recover_inprogress_segments(&dir).unwrap();
            assert_eq!(recovered.len(), 1);
            let seg = &recovered[0];
            assert_eq!(seg.format, format);
            assert_eq!(
                seg.complete_units, 3,
                "all 3 flushed GOPs must be recovered"
            );
            assert_eq!(seg.truncated_trailing_bytes, 5);
            assert!(!inprog.exists(), ".inprogress must be renamed on recovery");
            assert!(seg.path.exists());

            let bytes = fs::read(&seg.path).unwrap();
            assert_eq!(bytes.len() as u64, seg.bytes);
            assert_eq!(sha256(&bytes), seg.sha256);

            // Verify valid headers and all 3 flushed GOPs present (and in-flight GOP 3 absent).
            match format {
                ContainerFormat::Webm => {
                    assert_eq!(&bytes[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
                    assert_eq!(salvage_webm(&bytes), Some((bytes.len(), 3)));
                }
                ContainerFormat::Fmp4 => {
                    assert_eq!(&bytes[4..8], b"ftyp");
                    assert_eq!(salvage_fmp4(&bytes), Some((bytes.len(), 3)));
                }
            }
            for needle in [
                &b"GOP0-KEY"[..],
                &b"GOP0-AUD"[..],
                &b"GOP1-KEY"[..],
                &b"GOP1-AUD"[..],
                &b"GOP2-KEY"[..],
                &b"GOP2-AUD"[..],
            ] {
                assert!(
                    bytes.windows(needle.len()).any(|w| w == needle),
                    "recovered file missing expected payload {:?}",
                    std::str::from_utf8(needle)
                );
            }
            assert!(
                !bytes.windows(13).any(|w| w == b"GOP3-INFLIGHT"),
                "unflushed in-flight GOP should not be present"
            );

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn streaming_recorder_normal_rotation_and_seal_matches_audit_sha256() {
        let dir = unique_temp_dir("streaming_seal");
        let config = RecorderConfig::new(
            ContainerFormat::Fmp4,
            Some(VideoTrackConfig::new(VideoCodec::H264, 1280, 720)),
            Some(AudioTrackConfig::opus(48_000, 2)),
        )
        .with_segment_policy(
            SegmentPolicy::default()
                .with_max_duration_ms(1000)
                .with_align_to_keyframe(true),
        );

        let sink = CrashSafeFileSink::new(&dir, "stream");
        let mut rec = StreamingRecorder::new(config, sink).unwrap();

        assert!(rec.push_video_frame(0, true, b"SEG0-K").unwrap().is_none());
        assert!(rec.push_audio_frame(20, b"SEG0-A").unwrap().is_none());
        let seg0 = rec
            .push_video_frame(1000, true, b"SEG1-K")
            .unwrap()
            .expect("segment 0 sealed on rotation");
        assert_eq!(seg0.sequence, 0);
        assert_eq!(seg0.bytes, fs::metadata(&seg0.path).unwrap().len());
        assert_eq!(sha256(&fs::read(&seg0.path).unwrap()), seg0.sha256);

        let seg1 = rec.finish().unwrap().expect("segment 1 sealed on finish");
        assert_eq!(seg1.sequence, 1);
        assert_eq!(seg1.bytes, fs::metadata(&seg1.path).unwrap().len());
        assert_eq!(sha256(&fs::read(&seg1.path).unwrap()), seg1.sha256);

        // No leftover .inprogress files
        for entry in fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(INPROGRESS_SUFFIX));
        }

        // Audit chain must verify and match both sealed segment digests.
        assert_eq!(rec.audit_log().verify_chain(), Ok(()));
        let sealed_events: Vec<_> = rec
            .audit_log()
            .entries()
            .iter()
            .filter_map(|e| match &e.kind {
                AuditEventKind::SegmentSealed {
                    index,
                    bytes,
                    sha256,
                    ..
                } => Some((*index, *bytes, *sha256)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sealed_events,
            vec![(0, seg0.bytes, seg0.sha256), (1, seg1.bytes, seg1.sha256),]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pci_dss_redaction_suppresses_frames_preserves_monotonicity_and_audit_chain() {
        for (format, codec) in [
            (ContainerFormat::Webm, VideoCodec::Vp9),
            (ContainerFormat::Fmp4, VideoCodec::H264),
        ] {
            let config = RecorderConfig::new(
                format,
                Some(VideoTrackConfig::new(codec, 1280, 720)),
                Some(AudioTrackConfig::opus(48_000, 2)),
            );
            let mut rec = Recorder::new(config).unwrap();

            // Pre-redaction media (RTP timestamps near wraparound to prove sync stays intact!)
            let v_rtp_0 = 0xFFFF_F000u32;
            let a_rtp_0 = 0xFFFF_FE00u32;
            rec.push_video_rtp_at(v_rtp_0, Duration::from_millis(0), true, b"PUBLIC-V0")
                .unwrap();
            rec.push_audio_rtp_at(a_rtp_0, Duration::from_millis(20), b"PUBLIC-A0")
                .unwrap();

            // Pause recording for credit card / PII collection
            assert!(!rec.is_redacting());
            rec.pause_redaction("pci-dss-credit-card", 100);
            assert!(rec.is_redacting());

            // Sensitive frames arrive across a 32-bit RTP wraparound while redacting!
            let v_rtp_mid = v_rtp_0.wrapping_add(90_000); // +1000 ms (wrapped!)
            let a_rtp_mid = a_rtp_0.wrapping_add(48_000); // +1000 ms (wrapped!)
            assert!(
                rec.push_video_rtp_at(
                    v_rtp_mid,
                    Duration::from_millis(1000),
                    true,
                    b"SECRET-PAN-4111111111111111"
                )
                .unwrap()
                .is_none()
            );
            assert!(
                rec.push_audio_rtp_at(a_rtp_mid, Duration::from_millis(1020), b"SECRET-CVV-999")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(rec.redacted_video_frames(), 1);
            assert_eq!(rec.redacted_audio_frames(), 1);

            // Resume recording at t=2000 ms
            rec.resume_redaction(2000);
            assert!(!rec.is_redacting());

            let v_rtp_post = v_rtp_mid.wrapping_add(90_000); // +2000 ms total
            let a_rtp_post = a_rtp_mid.wrapping_add(48_000); // +2020 ms total
            rec.push_video_rtp_at(v_rtp_post, Duration::from_millis(2000), true, b"PUBLIC-V2")
                .unwrap();
            rec.push_audio_rtp_at(a_rtp_post, Duration::from_millis(2020), b"PUBLIC-A2")
                .unwrap();

            let seg = rec.finish().unwrap().expect("final segment");
            // Only the 2 public video frames and 2 public audio frames are recorded!
            assert_eq!(seg.video_frames, 2);
            assert_eq!(seg.audio_frames, 2);
            assert_eq!(seg.start_ms, 0);
            assert_eq!(seg.duration_ms, 2020);

            // Zero redacted bytes may appear anywhere in the output container!
            assert!(
                !seg.data.windows(6).any(|w| w == b"SECRET"),
                "redacted PII leaked into recorded segment!"
            );
            assert!(seg.data.windows(9).any(|w| w == b"PUBLIC-V0"));
            assert!(seg.data.windows(9).any(|w| w == b"PUBLIC-A0"));
            assert!(seg.data.windows(9).any(|w| w == b"PUBLIC-V2"));
            assert!(seg.data.windows(9).any(|w| w == b"PUBLIC-A2"));

            // Verify audit chain integrity & tamper detection
            assert_eq!(rec.audit_log().verify_chain(), Ok(()));
            let mut tampered = rec.audit_log().clone().into_entries();
            tampered[1].ts_ms ^= 1; // Flip 1 bit in RedactionPaused timestamp
            assert_eq!(
                ComplianceAuditLog::from_entries(tampered).verify_chain(),
                Err(AuditError::HashMismatch { seq: 1 })
            );
        }
    }

    #[test]
    fn b1_regression_redaction_cannot_mutate_finalized_recorder_or_audit_log() {
        for (format, codec) in [
            (ContainerFormat::Webm, VideoCodec::Vp9),
            (ContainerFormat::Fmp4, VideoCodec::H264),
        ] {
            // 1. Recorder finished while redacting -> is_redacting() MUST be false,
            //    and post-finish pause/resume MUST be no-ops that never touch audit_log.
            let config = RecorderConfig::new(
                format,
                Some(VideoTrackConfig::new(codec, 640, 360)),
                Some(AudioTrackConfig::opus(48_000, 1)),
            );
            let mut rec = Recorder::new(config.clone()).unwrap();
            rec.push_video_frame(0, true, b"KEY0").unwrap();
            rec.pause_redaction("pci-window", 50);
            assert!(rec.is_redacting());
            rec.push_video_frame(100, false, b"SECRET").unwrap();
            assert_eq!(rec.redacted_video_frames(), 1);

            let seg = rec.finish().unwrap().expect("segment");
            assert_eq!(seg.video_frames, 1);
            assert!(
                !rec.is_redacting(),
                "is_redacting must be false after finish"
            );
            let log_len_after_finish = rec.audit_log().len();
            assert!(matches!(
                rec.audit_log().entries().last().map(|e| &e.kind),
                Some(AuditEventKind::RecordingFinalized)
            ));

            rec.pause_redaction("post-finish-attempt", 500);
            assert!(!rec.is_redacting());
            assert_eq!(rec.audit_log().len(), log_len_after_finish);

            rec.resume_redaction(600);
            assert!(!rec.is_redacting());
            assert_eq!(rec.audit_log().len(), log_len_after_finish);
            assert_eq!(rec.audit_log().verify_chain(), Ok(()));

            // 2. Same check for StreamingRecorder.
            let dir = unique_temp_dir(&format!("b1_stream_{}", format.file_extension()));
            let sink = CrashSafeFileSink::new(&dir, "rec").with_sync_per_fragment(false);
            let mut srec = StreamingRecorder::new(config, sink).unwrap();
            srec.push_video_frame(0, true, b"KEY0").unwrap();
            srec.pause_redaction("pci-stream", 50);
            assert!(srec.is_redacting());
            srec.push_audio_frame(80, b"SECRET-AUD").unwrap();
            assert_eq!(srec.redacted_audio_frames(), 1);

            let sealed = srec.finish().unwrap().expect("sealed");
            assert_eq!(sealed.video_frames, 1);
            assert!(!srec.is_redacting());
            assert!(srec.active_inprogress_path().is_none());
            let slog_len = srec.audit_log().len();
            assert!(matches!(
                srec.audit_log().entries().last().map(|e| &e.kind),
                Some(AuditEventKind::RecordingFinalized)
            ));

            srec.pause_redaction("post-finish", 900);
            srec.resume_redaction(950);
            assert!(!srec.is_redacting());
            assert_eq!(srec.audit_log().len(), slog_len);
            assert_eq!(srec.audit_log().verify_chain(), Ok(()));

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn b1_randomized_recorder_and_streaming_state_machine_invariants() {
        let mut seed: u64 = 0xB1_5EED_1234_5678;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        // Run 5,000+ randomized operations across multiple fresh Recorder & StreamingRecorder sessions.
        let mut total_steps = 0usize;
        let dir = unique_temp_dir("b1_fuzz");

        for session_idx in 0..40usize {
            let format = if session_idx % 2 == 0 {
                ContainerFormat::Webm
            } else {
                ContainerFormat::Fmp4
            };
            let codec = if format == ContainerFormat::Webm {
                VideoCodec::Vp9
            } else {
                VideoCodec::H264
            };
            let cfg = RecorderConfig::new(
                format,
                Some(VideoTrackConfig::new(codec, 640, 360)),
                Some(AudioTrackConfig::opus(48_000, 1)),
            )
            .with_segment_policy(
                SegmentPolicy::default()
                    .with_max_duration_ms(200)
                    .with_align_to_keyframe(session_idx % 3 != 0),
            );

            let mut rec = Recorder::new(cfg.clone()).unwrap();
            let sink = CrashSafeFileSink::new(&dir, format!("s{session_idx}"))
                .with_sync_per_fragment(false);
            let mut srec = StreamingRecorder::new(cfg, sink).unwrap();

            let mut pts_ms = 0u64;
            let mut finalized = false;
            let mut finalized_rec_log_len = 0usize;
            let mut finalized_srec_log_len = 0usize;

            for _ in 0..140 {
                total_steps += 1;
                let op = next_u64() % 10;
                pts_ms += (next_u64() % 45) + 1;

                match op {
                    0..=3 => {
                        let kf = (next_u64() % 3) == 0;
                        let payload: &[u8] = if (next_u64() % 16) == 0 {
                            b""
                        } else {
                            b"VIDEO-FRAME"
                        };
                        let r1 = rec.push_video_frame(pts_ms, kf, payload);
                        let r2 = srec.push_video_frame(pts_ms, kf, payload);
                        if finalized {
                            assert!(matches!(r1, Err(RecordError::AlreadyFinalized)));
                            assert!(matches!(r2, Err(RecordError::AlreadyFinalized)));
                        }
                    }
                    4..=5 => {
                        let payload: &[u8] = if (next_u64() % 16) == 0 {
                            b""
                        } else {
                            b"AUDIO-FRAME"
                        };
                        let r1 = rec.push_audio_frame(pts_ms, payload);
                        let r2 = srec.push_audio_frame(pts_ms, payload);
                        if finalized {
                            assert!(matches!(r1, Err(RecordError::AlreadyFinalized)));
                            assert!(matches!(r2, Err(RecordError::AlreadyFinalized)));
                        }
                    }
                    6 => {
                        rec.pause_redaction("fuzz-redact", pts_ms);
                        srec.pause_redaction("fuzz-redact", pts_ms);
                    }
                    7 => {
                        rec.resume_redaction(pts_ms);
                        srec.resume_redaction(pts_ms);
                    }
                    8 => {
                        let r = srec.flush_fragment();
                        if finalized {
                            assert!(matches!(r, Err(RecordError::AlreadyFinalized)));
                        } else {
                            assert!(r.is_ok());
                        }
                    }
                    _ => {
                        let r1 = rec.finish();
                        let r2 = srec.finish();
                        if finalized {
                            assert!(matches!(r1, Err(RecordError::AlreadyFinalized)));
                            assert!(matches!(r2, Err(RecordError::AlreadyFinalized)));
                        } else {
                            assert!(r1.is_ok());
                            assert!(r2.is_ok());
                            finalized = true;
                            finalized_rec_log_len = rec.audit_log().len();
                            finalized_srec_log_len = srec.audit_log().len();
                        }
                    }
                }

                // Invariants verified after EVERY step:
                assert_eq!(rec.is_redacting(), srec.is_redacting());
                assert_eq!(rec.next_sequence(), srec.next_sequence());
                assert_eq!(rec.redacted_video_frames(), srec.redacted_video_frames());
                assert_eq!(rec.redacted_audio_frames(), srec.redacted_audio_frames());
                assert_eq!(rec.audit_log().verify_chain(), Ok(()));
                assert_eq!(srec.audit_log().verify_chain(), Ok(()));

                if finalized {
                    assert!(!rec.is_redacting());
                    assert!(!srec.is_redacting());
                    assert!(srec.active_inprogress_path().is_none());
                    assert_eq!(rec.audit_log().len(), finalized_rec_log_len);
                    assert_eq!(srec.audit_log().len(), finalized_srec_log_len);
                    assert!(matches!(
                        rec.audit_log().entries().last().map(|e| &e.kind),
                        Some(AuditEventKind::RecordingFinalized)
                    ));
                    assert!(matches!(
                        srec.audit_log().entries().last().map(|e| &e.kind),
                        Some(AuditEventKind::RecordingFinalized)
                    ));
                }
            }
        }

        assert!(total_steps >= 5_000);
        let _ = fs::remove_dir_all(&dir);
    }
}
