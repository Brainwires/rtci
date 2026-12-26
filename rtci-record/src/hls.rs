//! Sans-I/O Low-Latency HLS (LL-HLS) and CMAF HLS v7 packager and playlist generator.
//!
//! Built directly on top of [`Fmp4Muxer`], [`LlHlsPackager`] converts incoming encoded video and
//! audio frames into:
//!
//! - A CMAF initialization segment (`init.mp4` = `ftyp` + `moov`)
//! - Low-latency partial segments (`part_<n>_<p>.m4s` = `moof` + `mdat`, with `INDEPENDENT=YES`
//!   when a part starts on a keyframe)
//! - Full CMAF media segments (`seg_<n>.m4s`, composed of one or more `moof` + `mdat` fragments)
//! - Standards-compliant RFC 8216 + Apple LL-HLS Master (`#EXT-X-STREAM-INF` with RFC 6381
//!   `CODECS`, `#EXT-X-INDEPENDENT-SEGMENTS`) and Media playlists (`#EXT-X-VERSION:7`,
//!   `#EXT-X-TARGETDURATION`, `#EXT-X-SERVER-CONTROL`, `#EXT-X-PART-INF`, `#EXT-X-MAP`,
//!   `#EXT-X-PART`, `#EXTINF`, `#EXT-X-PRELOAD-HINT`, `#EXT-X-MEDIA-SEQUENCE`, sliding-window
//!   eviction, and `#EXT-X-ENDLIST` on [`LlHlsPackager::finish`])
//! - Blocking playlist reload readiness checks via [`LlHlsPackager::can_serve_msn_part`] for
//!   `_HLS_msn` and `_HLS_part` HTTP query handling.

use std::collections::VecDeque;
use std::fmt::Write as _;

use crate::error::{RecordError, Result};
use crate::fmp4::{Fmp4Config, Fmp4Muxer};
use crate::{AudioCodec, VideoCodec, VideoTrackConfig};

/// Default target full-segment duration in seconds.
pub const DEFAULT_HLS_TARGET_DURATION_SECS: f64 = 4.0;

/// Default LL-HLS partial segment target duration in seconds.
pub const DEFAULT_HLS_PART_TARGET_SECS: f64 = 0.333;

/// Default live sliding window length (number of completed full segments retained).
pub const DEFAULT_HLS_WINDOW_SEGMENTS: usize = 5;

/// Configuration for [`LlHlsPackager`].
#[derive(Debug, Clone, PartialEq)]
pub struct HlsConfig {
    /// Target duration for full media segments (`seg_<n>.m4s`) in seconds.
    pub target_duration_secs: f64,
    /// Target duration for LL-HLS partial segments (`part_<n>_<p>.m4s`) in seconds.
    pub part_target_secs: f64,
    /// Maximum number of completed full segments kept in the live sliding window.
    ///
    /// A value of `0` disables eviction (unbounded VOD / event playlist).
    pub window_segments: usize,
    /// Optional base URL prepended to segment, part, and init URIs in generated playlists
    /// (for example, `""`, `"/hls/"`, or `"https://cdn.example.com/live/"`).
    pub base_url: String,
    /// When `true`, emits Apple LL-HLS partial segments, `#EXT-X-SERVER-CONTROL`,
    /// `#EXT-X-PART-INF`, `#EXT-X-PART`, and `#EXT-X-PRELOAD-HINT`.
    /// When `false`, emits standard CMAF HLS v7 full-segment playlists.
    pub low_latency: bool,
}

impl Default for HlsConfig {
    fn default() -> Self {
        Self {
            target_duration_secs: DEFAULT_HLS_TARGET_DURATION_SECS,
            part_target_secs: DEFAULT_HLS_PART_TARGET_SECS,
            window_segments: DEFAULT_HLS_WINDOW_SEGMENTS,
            base_url: String::new(),
            low_latency: true,
        }
    }
}

impl HlsConfig {
    /// Creates a new [`HlsConfig`] with LL-HLS enabled and default durations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the target full-segment duration in seconds.
    #[must_use]
    pub fn with_target_duration_secs(mut self, secs: f64) -> Self {
        self.target_duration_secs = secs;
        self
    }

    /// Sets the target LL-HLS partial-segment duration in seconds.
    #[must_use]
    pub fn with_part_target_secs(mut self, secs: f64) -> Self {
        self.part_target_secs = secs;
        self
    }

    /// Sets the live sliding-window segment count (`0` = keep all segments).
    #[must_use]
    pub fn with_window_segments(mut self, count: usize) -> Self {
        self.window_segments = count;
        self
    }

    /// Sets the base URL prefix for URIs written into playlists.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Enables or disables Low-Latency HLS partial segment generation.
    #[must_use]
    pub fn with_low_latency(mut self, enabled: bool) -> Self {
        self.low_latency = enabled;
        self
    }

    /// Validates configuration invariants.
    pub fn validate(&self) -> Result<()> {
        if !self.target_duration_secs.is_finite() || self.target_duration_secs <= 0.0 {
            return Err(RecordError::InvalidHlsConfig(
                "target_duration_secs must be a positive finite number",
            ));
        }
        if self.low_latency {
            if !self.part_target_secs.is_finite() || self.part_target_secs <= 0.0 {
                return Err(RecordError::InvalidHlsConfig(
                    "part_target_secs must be a positive finite number when low_latency is enabled",
                ));
            }
            if self.part_target_secs > self.target_duration_secs {
                return Err(RecordError::InvalidHlsConfig(
                    "part_target_secs cannot exceed target_duration_secs",
                ));
            }
        }
        Ok(())
    }
}

/// An LL-HLS partial CMAF segment (`part_<msn>_<part_index>.m4s`).
#[derive(Debug, Clone, PartialEq)]
pub struct HlsPart {
    /// Media Sequence Number of the parent segment.
    pub msn: u64,
    /// Zero-based partial segment index within the parent segment.
    pub part_index: u32,
    /// Relative resource filename (`part_<msn>_<part_index>.m4s`).
    pub uri: String,
    /// Duration of this partial segment in seconds.
    pub duration_secs: f64,
    /// `true` if this partial segment starts with a decodable independent keyframe
    /// (`INDEPENDENT=YES` in `#EXT-X-PART`).
    pub independent: bool,
    /// Raw CMAF `moof` + `mdat` bytes for this partial segment.
    pub data: Vec<u8>,
}

/// A completed full CMAF media segment (`seg_<msn>.m4s`).
#[derive(Debug, Clone, PartialEq)]
pub struct HlsSegment {
    /// Media Sequence Number of this segment.
    pub msn: u64,
    /// Relative resource filename (`seg_<msn>.m4s`).
    pub uri: String,
    /// Total duration of this segment in seconds.
    pub duration_secs: f64,
    /// `true` if this segment begins on an independent keyframe.
    pub independent: bool,
    /// Partial segments that make up this full segment (empty if `low_latency == false`).
    pub parts: Vec<HlsPart>,
    /// Raw CMAF bytes (concatenation of all `moof` + `mdat` fragments in this segment).
    pub data: Vec<u8>,
}

/// Output items emitted by [`LlHlsPackager`] as frames are pushed or finalized.
#[derive(Debug, Clone, PartialEq)]
pub enum HlsOutput {
    /// A newly completed LL-HLS partial segment is ready to serve.
    Part(HlsPart),
    /// A newly completed full media segment is ready to serve.
    Segment(HlsSegment),
}

/// Variant stream descriptor for rendering an HLS Master (Multivariant) Playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsVariant {
    /// Peak bitrate in bits per second (`BANDWIDTH`).
    pub bandwidth_bps: u64,
    /// Optional average bitrate in bits per second (`AVERAGE-BANDWIDTH`).
    pub average_bandwidth_bps: Option<u64>,
    /// Optional video dimensions `(width, height)` (`RESOLUTION`).
    pub resolution: Option<(u32, u32)>,
    /// Optional video frame rate in frames per second (`FRAME-RATE`).
    pub frame_rate: Option<f64>,
    /// RFC 6381 `CODECS` attribute string (e.g. `"avc1.64001f,opus"`).
    pub codecs: String,
    /// URI of the variant's media playlist (e.g. `"stream_720p.m3u8"`).
    pub uri: String,
}

impl HlsVariant {
    /// Creates a new [`HlsVariant`] descriptor.
    #[must_use]
    pub fn new(bandwidth_bps: u64, codecs: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            bandwidth_bps,
            average_bandwidth_bps: None,
            resolution: None,
            frame_rate: None,
            codecs: codecs.into(),
            uri: uri.into(),
        }
    }

    /// Sets `AVERAGE-BANDWIDTH`.
    #[must_use]
    pub fn with_average_bandwidth_bps(mut self, bps: u64) -> Self {
        self.average_bandwidth_bps = Some(bps);
        self
    }

    /// Sets `RESOLUTION=<width>x<height>`.
    #[must_use]
    pub fn with_resolution(mut self, width: u32, height: u32) -> Self {
        self.resolution = Some((width, height));
        self
    }

    /// Sets `FRAME-RATE`.
    #[must_use]
    pub fn with_frame_rate(mut self, fps: f64) -> Self {
        self.frame_rate = Some(fps);
        self
    }
}

/// Derives an RFC 6381 `CODECS` attribute value from an [`Fmp4Config`].
///
/// Extracts profile/level parameters from `codec_private` (`avcC`, `hvcC`, `av1C`, `vpcC`)
/// when available and falls back to standards-compliant defaults matching [`Fmp4Muxer`].
#[must_use]
pub fn rfc6381_codecs_string(config: &Fmp4Config) -> String {
    let mut parts = Vec::with_capacity(2);
    if let Some(ref v) = config.video {
        parts.push(video_rfc6381_codec(v));
    }
    if let Some(ref a) = config.audio {
        match a.codec {
            AudioCodec::Opus => parts.push("opus".to_string()),
        }
    }
    parts.join(",")
}

fn video_rfc6381_codec(v: &VideoTrackConfig) -> String {
    match v.codec {
        VideoCodec::H264 => {
            if v.codec_private.len() >= 4 {
                format!(
                    "avc1.{:02x}{:02x}{:02x}",
                    v.codec_private[1], v.codec_private[2], v.codec_private[3]
                )
            } else {
                "avc1.42c01f".to_string()
            }
        }
        VideoCodec::H265 => {
            if v.codec_private.len() >= 13 {
                let profile_space = (v.codec_private[1] >> 6) & 0x03;
                let tier_flag = (v.codec_private[1] >> 5) & 0x01;
                let profile_idc = v.codec_private[1] & 0x1F;
                let compat = u32::from_be_bytes([
                    v.codec_private[2],
                    v.codec_private[3],
                    v.codec_private[4],
                    v.codec_private[5],
                ]);
                let level_idc = v.codec_private[12];
                let space_prefix = match profile_space {
                    1 => "A",
                    2 => "B",
                    3 => "C",
                    _ => "",
                };
                let tier = if tier_flag == 1 { 'H' } else { 'L' };
                format!(
                    "hvc1.{space_prefix}{profile_idc}.{:X}.{tier}{level_idc}.B0",
                    compat.reverse_bits()
                )
            } else {
                "hvc1.1.6.L93.B0".to_string()
            }
        }
        VideoCodec::Av1 => {
            if v.codec_private.len() >= 3 {
                let profile = (v.codec_private[1] >> 5) & 0x07;
                let level = v.codec_private[1] & 0x1F;
                let tier = if (v.codec_private[2] & 0x80) != 0 {
                    'H'
                } else {
                    'M'
                };
                let high_bitdepth = (v.codec_private[2] & 0x40) != 0;
                let twelve_bit = (v.codec_private[2] & 0x20) != 0;
                let bit_depth = if high_bitdepth {
                    if twelve_bit { 12 } else { 10 }
                } else {
                    8
                };
                format!("av01.{profile}.{level:02}{tier}.{bit_depth:02}")
            } else {
                "av01.0.04M.08".to_string()
            }
        }
        VideoCodec::Vp9 => {
            if v.codec_private.len() >= 3 {
                let profile = v.codec_private[0];
                let level = v.codec_private[1];
                let bit_depth = (v.codec_private[2] >> 4) & 0x0F;
                let bd = if bit_depth == 0 { 8 } else { bit_depth };
                format!("vp09.{profile:02}.{level:02}.{bd:02}")
            } else {
                "vp09.00.10.08".to_string()
            }
        }
        VideoCodec::Vp8 => "vp08".to_string(),
    }
}

/// Renders an RFC 8216 + LL-HLS Master (Multivariant) Playlist for one or more [`HlsVariant`]s.
#[must_use]
pub fn render_master_playlist(variants: &[HlsVariant]) -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for v in variants {
        let _ = write!(out, "#EXT-X-STREAM-INF:BANDWIDTH={}", v.bandwidth_bps);
        if let Some(avg) = v.average_bandwidth_bps {
            let _ = write!(out, ",AVERAGE-BANDWIDTH={avg}");
        }
        if !v.codecs.is_empty() {
            let _ = write!(out, ",CODECS=\"{}\"", v.codecs);
        }
        if let Some((w, h)) = v.resolution {
            let _ = write!(out, ",RESOLUTION={w}x{h}");
        }
        if let Some(fps) = v.frame_rate {
            let _ = write!(out, ",FRAME-RATE={fps:.3}");
        }
        out.push('\n');
        out.push_str(&v.uri);
        out.push('\n');
    }
    out
}

#[derive(Debug)]
struct SegmentBuilder {
    muxer: Fmp4Muxer,
    seg_start_ms: Option<u64>,
    seg_independent: bool,
    seg_parts: Vec<HlsPart>,
    seg_data: Vec<u8>,
    seg_duration_secs: f64,
    part_start_ms: Option<u64>,
    part_independent: bool,
    last_video_pts_ms: Option<u64>,
    last_video_frame_dur_ms: u64,
    last_audio_pts_ms: Option<u64>,
    last_audio_frame_dur_ms: u64,
}

impl SegmentBuilder {
    fn new(muxer: Fmp4Muxer) -> Self {
        Self {
            muxer,
            seg_start_ms: None,
            seg_independent: true,
            seg_parts: Vec::new(),
            seg_data: Vec::new(),
            seg_duration_secs: 0.0,
            part_start_ms: None,
            part_independent: true,
            last_video_pts_ms: None,
            last_video_frame_dur_ms: 33,
            last_audio_pts_ms: None,
            last_audio_frame_dur_ms: 20,
        }
    }

    fn record_fragment(
        &mut self,
        msn: u64,
        low_latency: bool,
        frag: Vec<u8>,
        dur_secs: f64,
        outputs: &mut Vec<HlsOutput>,
    ) {
        self.seg_data.extend_from_slice(&frag);
        self.seg_duration_secs += dur_secs;

        if low_latency {
            let part_index = self.seg_parts.len() as u32;
            let part = HlsPart {
                msn,
                part_index,
                uri: format!("part_{msn}_{part_index}.m4s"),
                duration_secs: dur_secs,
                independent: self.part_independent,
                data: frag,
            };
            self.seg_parts.push(part.clone());
            outputs.push(HlsOutput::Part(part));
        }
    }

    fn take_segment(&mut self, msn: u64) -> HlsSegment {
        let parts = std::mem::take(&mut self.seg_parts);
        let data = std::mem::take(&mut self.seg_data);
        let duration_secs = self.seg_duration_secs;
        self.seg_duration_secs = 0.0;

        HlsSegment {
            msn,
            uri: format!("seg_{msn}.m4s"),
            duration_secs,
            independent: self.seg_independent,
            parts,
            data,
        }
    }

    fn estimate_tail_part_duration_ms(&self) -> u64 {
        let Some(start) = self.part_start_ms else {
            return self.last_video_frame_dur_ms;
        };
        if let Some(last_v) = self.last_video_pts_ms {
            last_v
                .saturating_sub(start)
                .saturating_add(self.last_video_frame_dur_ms)
        } else if let Some(last_a) = self.last_audio_pts_ms {
            last_a
                .saturating_sub(start)
                .saturating_add(self.last_audio_frame_dur_ms)
        } else {
            self.last_video_frame_dur_ms
        }
    }
}

#[derive(Debug)]
enum StreamState {
    Open(Box<SegmentBuilder>),
    Finished,
}

/// Sans-I/O Low-Latency HLS / CMAF packager built directly on top of [`Fmp4Muxer`].
#[derive(Debug)]
pub struct LlHlsPackager {
    fmp4_config: Fmp4Config,
    hls_config: HlsConfig,
    init_segment: Vec<u8>,
    segments: VecDeque<HlsSegment>,
    current_msn: u64,
    media_sequence: u64,
    state: StreamState,
}

impl LlHlsPackager {
    /// Creates a new [`LlHlsPackager`], validates both [`Fmp4Config`] and [`HlsConfig`],
    /// and pre-builds the CMAF `init.mp4` initialization segment.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::InvalidHlsConfig`] or any [`Fmp4Muxer::new`] validation error.
    pub fn new(fmp4_config: Fmp4Config, hls_config: HlsConfig) -> Result<Self> {
        hls_config.validate()?;
        let muxer = Fmp4Muxer::new(fmp4_config.clone())?;
        let init_segment = muxer.init_segment()?;

        Ok(Self {
            fmp4_config,
            hls_config,
            init_segment,
            segments: VecDeque::new(),
            current_msn: 0,
            media_sequence: 0,
            state: StreamState::Open(Box::new(SegmentBuilder::new(muxer))),
        })
    }

    /// Returns the active [`HlsConfig`].
    #[must_use]
    pub fn config(&self) -> &HlsConfig {
        &self.hls_config
    }

    /// Returns the CMAF initialization segment (`init.mp4` = `ftyp` + `moov`).
    #[must_use]
    pub fn init_segment(&self) -> &[u8] {
        &self.init_segment
    }

    /// Returns the Media Sequence Number of the segment currently being assembled.
    #[must_use]
    pub const fn current_msn(&self) -> u64 {
        self.current_msn
    }

    /// Returns the next partial segment index (`p`) that will be emitted for [`Self::current_msn`].
    #[must_use]
    pub fn next_part_index(&self) -> u32 {
        match &self.state {
            StreamState::Open(b) => b.seg_parts.len() as u32,
            StreamState::Finished => 0,
        }
    }

    /// Returns the `#EXT-X-MEDIA-SEQUENCE` value (MSN of the oldest segment in the window).
    #[must_use]
    pub const fn media_sequence(&self) -> u64 {
        self.media_sequence
    }

    /// Returns `true` if [`Self::finish`] has been called and `#EXT-X-ENDLIST` is active.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        matches!(self.state, StreamState::Finished)
    }

    /// Returns all completed full segments currently retained in the sliding window.
    #[must_use]
    pub fn segments(&self) -> &VecDeque<HlsSegment> {
        &self.segments
    }

    /// Returns the completed partial segments belonging to the in-progress segment (`current_msn`).
    #[must_use]
    pub fn current_parts(&self) -> &[HlsPart] {
        match &self.state {
            StreamState::Open(b) => &b.seg_parts,
            StreamState::Finished => &[],
        }
    }

    /// Looks up a completed full segment by Media Sequence Number.
    #[must_use]
    pub fn get_segment(&self, msn: u64) -> Option<&HlsSegment> {
        self.segments.iter().find(|s| s.msn == msn)
    }

    /// Looks up a completed partial segment by `(msn, part_index)` across both completed
    /// windowed segments and the currently in-progress segment.
    #[must_use]
    pub fn get_part(&self, msn: u64, part_index: u32) -> Option<&HlsPart> {
        if msn == self.current_msn
            && let StreamState::Open(ref b) = self.state
        {
            return b.seg_parts.iter().find(|p| p.part_index == part_index);
        }
        self.segments
            .iter()
            .find(|s| s.msn == msn)
            .and_then(|s| s.parts.iter().find(|p| p.part_index == part_index))
    }

    /// Evaluates the RFC 8216bis LL-HLS Blocking Playlist Reload condition (`_HLS_msn` & `_HLS_part`).
    ///
    /// Returns `true` when an HTTP server can immediately respond with [`Self::media_playlist`]
    /// because the requested Media Sequence Number (and optional partial segment index) is now
    /// present in the playlist, or because the stream has finished (`#EXT-X-ENDLIST`).
    /// Returns `false` when the HTTP server should hold the request open until more media arrives.
    #[must_use]
    pub fn can_serve_msn_part(&self, requested_msn: u64, requested_part: Option<u32>) -> bool {
        let StreamState::Open(ref builder) = self.state else {
            return true;
        };
        // A full segment with MSN >= requested_msn is already complete.
        if self.current_msn > requested_msn {
            return true;
        }
        match requested_part {
            None => false,
            Some(part_idx) => {
                self.current_msn == requested_msn && (builder.seg_parts.len() as u32) > part_idx
            }
        }
    }

    /// Pushes a video frame at presentation timestamp `pts_ms` (milliseconds).
    ///
    /// Returns any newly completed [`HlsOutput::Part`] and/or [`HlsOutput::Segment`] objects.
    ///
    /// # Errors
    ///
    /// Fails if already finalized, no video track is configured, or `data` is empty.
    pub fn push_video_frame_ms(
        &mut self,
        pts_ms: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<Vec<HlsOutput>> {
        let StreamState::Open(ref mut builder) = self.state else {
            return Err(RecordError::AlreadyFinalized);
        };

        if let Some(prev) = builder.last_video_pts_ms {
            let delta = pts_ms.saturating_sub(prev);
            if delta > 0 {
                builder.last_video_frame_dur_ms = delta;
            }
        }
        builder.last_video_pts_ms = Some(pts_ms);

        let mut outputs = Vec::new();
        let target_ms = secs_to_ms(self.hls_config.target_duration_secs);
        let part_target_ms = secs_to_ms(self.hls_config.part_target_secs);
        let low_latency = self.hls_config.low_latency;

        let seg_elapsed_ms = builder
            .seg_start_ms
            .map_or(0, |start| pts_ms.saturating_sub(start));
        let part_elapsed_ms = builder
            .part_start_ms
            .map_or(0, |start| pts_ms.saturating_sub(start));

        let should_rotate_segment = is_keyframe
            && builder.seg_start_ms.is_some()
            && seg_elapsed_ms >= target_ms
            && (builder.muxer.has_buffered_samples() || !builder.seg_data.is_empty());

        let should_flush_part = !is_keyframe
            && low_latency
            && builder.muxer.has_buffered_samples()
            && part_elapsed_ms >= part_target_ms;

        if should_flush_part {
            if let Some(frag) = builder.muxer.flush_fragment()? {
                let dur_secs = ms_to_secs(part_elapsed_ms.max(1));
                builder.record_fragment(
                    self.current_msn,
                    low_latency,
                    frag,
                    dur_secs,
                    &mut outputs,
                );
            }
            builder.part_start_ms = Some(pts_ms);
            builder.part_independent = false;
        }

        // Write the frame to the underlying Fmp4Muxer. When `is_keyframe` is true and samples
        // were already buffered, Fmp4Muxer flushes the previous fragment with exact sample duration!
        let flushed = builder
            .muxer
            .write_video_frame_ms(pts_ms, is_keyframe, data)?;

        if let Some(frag) = flushed {
            let dur_ms = builder
                .part_start_ms
                .map_or(builder.last_video_frame_dur_ms, |s| {
                    pts_ms.saturating_sub(s)
                })
                .max(1);
            builder.record_fragment(
                self.current_msn,
                low_latency,
                frag,
                ms_to_secs(dur_ms),
                &mut outputs,
            );

            if should_rotate_segment {
                let seg = builder.take_segment(self.current_msn);
                self.push_completed_segment(seg.clone());
                outputs.push(HlsOutput::Segment(seg));
                let StreamState::Open(ref mut b) = self.state else {
                    unreachable!("state is Open");
                };
                b.seg_start_ms = Some(pts_ms);
                b.seg_independent = is_keyframe;
                b.part_start_ms = Some(pts_ms);
                b.part_independent = is_keyframe;
            } else {
                builder.part_start_ms = Some(pts_ms);
                builder.part_independent = is_keyframe;
            }
        } else if should_rotate_segment {
            let seg = builder.take_segment(self.current_msn);
            self.push_completed_segment(seg.clone());
            outputs.push(HlsOutput::Segment(seg));
            let StreamState::Open(ref mut b) = self.state else {
                unreachable!("state is Open");
            };
            b.seg_start_ms = Some(pts_ms);
            b.seg_independent = is_keyframe;
            b.part_start_ms = Some(pts_ms);
            b.part_independent = is_keyframe;
        } else if builder.seg_start_ms.is_none() {
            builder.seg_start_ms = Some(pts_ms);
            builder.seg_independent = is_keyframe;
            builder.part_start_ms = Some(pts_ms);
            builder.part_independent = is_keyframe;
        }

        Ok(outputs)
    }

    /// Pushes an audio frame at presentation timestamp `pts_ms` (milliseconds).
    ///
    /// For audio-only streams, partial and full segments rotate automatically on duration
    /// thresholds. For A/V streams, audio samples are muxed alongside the active video fragment.
    ///
    /// # Errors
    ///
    /// Fails if already finalized, no audio track is configured, or `data` is empty.
    pub fn push_audio_frame_ms(&mut self, pts_ms: u64, data: &[u8]) -> Result<Vec<HlsOutput>> {
        let StreamState::Open(ref mut builder) = self.state else {
            return Err(RecordError::AlreadyFinalized);
        };

        if let Some(prev) = builder.last_audio_pts_ms {
            let delta = pts_ms.saturating_sub(prev);
            if delta > 0 {
                builder.last_audio_frame_dur_ms = delta;
            }
        }
        builder.last_audio_pts_ms = Some(pts_ms);

        let mut outputs = Vec::new();
        let is_audio_only = self.fmp4_config.video.is_none();
        let low_latency = self.hls_config.low_latency;

        if is_audio_only {
            let target_ms = secs_to_ms(self.hls_config.target_duration_secs);
            let part_target_ms = secs_to_ms(self.hls_config.part_target_secs);
            let seg_elapsed = builder.seg_start_ms.map_or(0, |s| pts_ms.saturating_sub(s));
            let part_elapsed = builder
                .part_start_ms
                .map_or(0, |s| pts_ms.saturating_sub(s));

            if builder.seg_start_ms.is_some()
                && seg_elapsed >= target_ms
                && builder.muxer.has_buffered_samples()
            {
                if let Some(frag) = builder.muxer.flush_fragment()? {
                    builder.record_fragment(
                        self.current_msn,
                        low_latency,
                        frag,
                        ms_to_secs(part_elapsed.max(1)),
                        &mut outputs,
                    );
                }
                let seg = builder.take_segment(self.current_msn);
                self.push_completed_segment(seg.clone());
                outputs.push(HlsOutput::Segment(seg));
                let StreamState::Open(ref mut b) = self.state else {
                    unreachable!("state is Open");
                };
                b.seg_start_ms = Some(pts_ms);
                b.seg_independent = true;
                b.part_start_ms = Some(pts_ms);
                b.part_independent = true;
                b.muxer.write_audio_frame_ms(pts_ms, data)?;
                return Ok(outputs);
            } else if low_latency
                && builder.muxer.has_buffered_samples()
                && part_elapsed >= part_target_ms
            {
                if let Some(frag) = builder.muxer.flush_fragment()? {
                    builder.record_fragment(
                        self.current_msn,
                        low_latency,
                        frag,
                        ms_to_secs(part_elapsed.max(1)),
                        &mut outputs,
                    );
                }
                builder.part_start_ms = Some(pts_ms);
                builder.part_independent = true;
            } else if builder.seg_start_ms.is_none() {
                builder.seg_start_ms = Some(pts_ms);
                builder.seg_independent = true;
                builder.part_start_ms = Some(pts_ms);
                builder.part_independent = true;
            }
        }

        builder.muxer.write_audio_frame_ms(pts_ms, data)?;
        Ok(outputs)
    }

    /// Finalizes the stream, flushing any buffered samples as the final partial & full segment
    /// and marking the media playlist with `#EXT-X-ENDLIST`.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::AlreadyFinalized`] if already finished.
    pub fn finish(&mut self) -> Result<Vec<HlsOutput>> {
        let StreamState::Open(mut builder) =
            std::mem::replace(&mut self.state, StreamState::Finished)
        else {
            return Err(RecordError::AlreadyFinalized);
        };

        let mut outputs = Vec::new();
        if let Some(frag) = builder.muxer.finish()? {
            let tail_ms = builder.estimate_tail_part_duration_ms().max(1);
            builder.record_fragment(
                self.current_msn,
                self.hls_config.low_latency,
                frag,
                ms_to_secs(tail_ms),
                &mut outputs,
            );
        }
        if !builder.seg_data.is_empty() {
            let seg = builder.take_segment(self.current_msn);
            self.push_completed_segment(seg.clone());
            outputs.push(HlsOutput::Segment(seg));
        }

        Ok(outputs)
    }

    /// Generates an RFC 8216 + Apple LL-HLS Media Playlist (`.m3u8`).
    #[must_use]
    pub fn media_playlist(&self) -> String {
        let max_seg_dur = self
            .segments
            .iter()
            .map(|s| s.duration_secs)
            .fold(self.hls_config.target_duration_secs, f64::max);
        let target_duration_int = max_seg_dur.ceil().max(1.0) as u64;

        let mut out = String::with_capacity(1024);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:7\n");
        let _ = writeln!(out, "#EXT-X-TARGETDURATION:{target_duration_int}");
        let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", self.media_sequence);

        if self.hls_config.low_latency {
            let part_hold_back = self.hls_config.part_target_secs * 3.0;
            let _ = writeln!(
                out,
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={part_hold_back:.3}"
            );
            let _ = writeln!(
                out,
                "#EXT-X-PART-INF:PART-TARGET={:.3}",
                self.hls_config.part_target_secs
            );
        }

        let _ = writeln!(out, "#EXT-X-MAP:URI=\"{}\"", self.full_uri("init.mp4"));

        for seg in &self.segments {
            if self.hls_config.low_latency {
                for part in &seg.parts {
                    self.write_part_tag(&mut out, part);
                }
            }
            let _ = writeln!(out, "#EXTINF:{:.5},", seg.duration_secs);
            out.push_str(&self.full_uri(&seg.uri));
            out.push('\n');
        }

        match &self.state {
            StreamState::Open(builder) => {
                if self.hls_config.low_latency {
                    for part in &builder.seg_parts {
                        self.write_part_tag(&mut out, part);
                    }
                    let next_part_uri =
                        format!("part_{}_{}.m4s", self.current_msn, builder.seg_parts.len());
                    let _ = writeln!(
                        out,
                        "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"{}\"",
                        self.full_uri(&next_part_uri)
                    );
                }
            }
            StreamState::Finished => {
                out.push_str("#EXT-X-ENDLIST\n");
            }
        }

        out
    }

    /// Generates an RFC 8216 Master Playlist referencing this stream's media playlist URI,
    /// automatically populated with its RFC 6381 `CODECS` and video `RESOLUTION`.
    #[must_use]
    pub fn master_playlist(&self, media_playlist_uri: &str, bandwidth_bps: u64) -> String {
        let mut variant = HlsVariant::new(
            bandwidth_bps,
            rfc6381_codecs_string(&self.fmp4_config),
            self.full_uri(media_playlist_uri),
        );
        if let Some(ref v) = self.fmp4_config.video {
            variant = variant.with_resolution(v.width, v.height);
        }
        render_master_playlist(&[variant])
    }

    fn write_part_tag(&self, out: &mut String, part: &HlsPart) {
        let _ = write!(
            out,
            "#EXT-X-PART:DURATION={:.5},URI=\"{}\"",
            part.duration_secs,
            self.full_uri(&part.uri)
        );
        if part.independent {
            out.push_str(",INDEPENDENT=YES");
        }
        out.push('\n');
    }

    fn full_uri(&self, rel: &str) -> String {
        if self.hls_config.base_url.is_empty() {
            rel.to_string()
        } else {
            format!("{}{}", self.hls_config.base_url, rel)
        }
    }

    fn push_completed_segment(&mut self, seg: HlsSegment) {
        self.segments.push_back(seg);
        if self.hls_config.window_segments > 0 {
            while self.segments.len() > self.hls_config.window_segments {
                self.segments.pop_front();
            }
        }
        if let Some(first) = self.segments.front() {
            self.media_sequence = first.msn;
        }
        self.current_msn += 1;
    }
}

fn secs_to_ms(secs: f64) -> u64 {
    (secs * 1000.0).round().max(1.0) as u64
}

fn ms_to_secs(ms: u64) -> f64 {
    (ms as f64) / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioTrackConfig;

    fn sample_fmp4_config() -> Fmp4Config {
        let avcc = vec![0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE0, 0x00];
        let video = VideoTrackConfig::new(VideoCodec::H264, 1280, 720).with_codec_private(avcc);
        let audio = AudioTrackConfig::opus(48_000, 2);
        Fmp4Config::new(Some(video), Some(audio))
    }

    #[test]
    fn ll_hls_packager_emits_init_parts_segments_playlists_and_sliding_window() {
        let hls_cfg = HlsConfig::new()
            .with_target_duration_secs(1.0)
            .with_part_target_secs(0.25)
            .with_window_segments(2)
            .with_base_url("https://cdn.example.com/live/")
            .with_low_latency(true);

        let mut pkg = LlHlsPackager::new(sample_fmp4_config(), hls_cfg).unwrap();

        // init.mp4 starts with ftyp + moov.
        assert_eq!(&pkg.init_segment()[4..8], b"ftyp");
        assert!(pkg.init_segment().windows(4).any(|w| w == b"moov"));

        // Master playlist includes RFC 6381 codecs and resolution.
        let master = pkg.master_playlist("live.m3u8", 2_500_000);
        assert!(master.contains("#EXTM3U\n"));
        assert!(master.contains("#EXT-X-INDEPENDENT-SEGMENTS\n"));
        assert!(master.contains("BANDWIDTH=2500000"));
        assert!(master.contains("CODECS=\"avc1.64001f,opus\""));
        assert!(master.contains("RESOLUTION=1280x720"));
        assert!(master.contains("https://cdn.example.com/live/live.m3u8"));

        // Blocking reload before any parts are ready: MSN 0 Part 0 must block.
        assert!(!pkg.can_serve_msn_part(0, Some(0)));
        assert!(!pkg.can_serve_msn_part(0, None));

        // Feed 3 seconds of 10 fps video (exact 1.0s GOPs -> 3 full segments, 4 parts/segment) + Opus audio.
        let mut all_parts = Vec::new();
        let mut all_segs = Vec::new();
        for frame_idx in 0u64..30 {
            let pts_ms = frame_idx * 100;
            let is_kf = frame_idx % 10 == 0;
            let outs = pkg
                .push_video_frame_ms(pts_ms, is_kf, format!("VID-{frame_idx}").as_bytes())
                .unwrap();
            for o in outs {
                match o {
                    HlsOutput::Part(p) => all_parts.push(p),
                    HlsOutput::Segment(s) => all_segs.push(s),
                }
            }
            let _ = pkg.push_audio_frame_ms(pts_ms, b"OPUS").unwrap();
        }

        // First 2 full segments completed (MSN 0 and MSN 1); MSN 2 is in progress.
        assert!(all_segs.len() >= 2);
        assert!(all_parts.len() >= 8);
        assert!(
            all_parts[0].independent,
            "first part of GOP must be independent"
        );
        assert_eq!(&all_parts[0].data[4..8], b"moof");
        assert!(all_parts[0].data.windows(4).any(|w| w == b"mdat"));
        assert_eq!(&all_segs[0].data[4..8], b"moof");

        // Blocking reload helper reflects live state accurately.
        assert!(pkg.can_serve_msn_part(0, None));
        assert!(pkg.can_serve_msn_part(1, None));
        assert!(pkg.can_serve_msn_part(2, Some(0)));
        assert!(!pkg.can_serve_msn_part(2, Some(pkg.next_part_index())));
        assert!(!pkg.can_serve_msn_part(2, None));
        assert!(!pkg.can_serve_msn_part(3, Some(0)));

        // Inspect live LL-HLS media playlist before finish().
        let live_m3u8 = pkg.media_playlist();
        assert!(live_m3u8.contains("#EXTM3U\n"));
        assert!(live_m3u8.contains("#EXT-X-VERSION:7\n"));
        assert!(live_m3u8.contains("#EXT-X-TARGETDURATION:"));
        assert!(
            live_m3u8.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.750\n")
        );
        assert!(live_m3u8.contains("#EXT-X-PART-INF:PART-TARGET=0.250\n"));
        assert!(live_m3u8.contains("#EXT-X-MAP:URI=\"https://cdn.example.com/live/init.mp4\"\n"));
        assert!(live_m3u8.contains("#EXT-X-PART:DURATION="));
        assert!(live_m3u8.contains(",INDEPENDENT=YES\n"));
        assert!(
            live_m3u8.contains(
                "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"https://cdn.example.com/live/part_2_"
            )
        );
        assert!(!live_m3u8.contains("#EXT-X-ENDLIST"));

        // Finish flushes segment 2 -> sliding window of 2 evicts segment 0!
        let end_outs = pkg.finish().unwrap();
        assert!(
            end_outs
                .iter()
                .any(|o| matches!(o, HlsOutput::Segment(s) if s.msn == 2))
        );
        assert!(pkg.is_finished());
        assert_eq!(pkg.segments().len(), 2);
        assert_eq!(pkg.media_sequence(), 1);
        assert!(pkg.get_segment(0).is_none());
        assert!(pkg.get_segment(1).is_some());
        assert!(pkg.get_segment(2).is_some());
        assert!(pkg.can_serve_msn_part(99, Some(5)));

        let final_m3u8 = pkg.media_playlist();
        assert!(final_m3u8.contains("#EXT-X-MEDIA-SEQUENCE:1\n"));
        assert!(final_m3u8.contains("https://cdn.example.com/live/seg_1.m4s\n"));
        assert!(final_m3u8.contains("https://cdn.example.com/live/seg_2.m4s\n"));
        assert!(!final_m3u8.contains("seg_0.m4s"));
        assert!(!final_m3u8.contains("#EXT-X-PRELOAD-HINT"));
        assert!(final_m3u8.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn standard_hls_mode_and_audio_only_and_validation() {
        // Invalid config checks.
        assert!(matches!(
            HlsConfig::new().with_target_duration_secs(0.0).validate(),
            Err(RecordError::InvalidHlsConfig(_))
        ));
        assert!(matches!(
            HlsConfig::new()
                .with_target_duration_secs(1.0)
                .with_part_target_secs(2.0)
                .validate(),
            Err(RecordError::InvalidHlsConfig(_))
        ));

        // Audio-only standard (non-LL) HLS playlist.
        let fmp4 = Fmp4Config::new(None, Some(AudioTrackConfig::opus(48_000, 2)));
        let hls = HlsConfig::new()
            .with_target_duration_secs(0.1)
            .with_low_latency(false)
            .with_window_segments(0);
        let mut pkg = LlHlsPackager::new(fmp4, hls).unwrap();
        for i in 0..10u64 {
            pkg.push_audio_frame_ms(i * 20, b"opus-pkt").unwrap();
        }
        pkg.finish().unwrap();

        let m3u8 = pkg.media_playlist();
        assert!(!m3u8.contains("#EXT-X-PART"));
        assert!(!m3u8.contains("#EXT-X-PRELOAD-HINT"));
        assert!(!m3u8.contains("#EXT-X-SERVER-CONTROL"));
        assert!(m3u8.contains("#EXT-X-MAP:URI=\"init.mp4\"\n"));
        assert!(m3u8.contains("seg_0.m4s\n"));
        assert!(m3u8.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn rfc6381_codecs_derivation_for_all_cmaf_codecs() {
        let hevc = VideoTrackConfig::new(VideoCodec::H265, 1920, 1080);
        assert!(rfc6381_codecs_string(&Fmp4Config::new(Some(hevc), None)).starts_with("hvc1."));

        let av1 = VideoTrackConfig::new(VideoCodec::Av1, 1920, 1080)
            .with_codec_private(vec![0x81, 0x08, 0x0C, 0x00]);
        assert_eq!(
            rfc6381_codecs_string(&Fmp4Config::new(Some(av1), None)),
            "av01.0.08M.08"
        );

        let vp9 = VideoTrackConfig::new(VideoCodec::Vp9, 1280, 720)
            .with_codec_private(vec![0x00, 0x1F, 0x82, 1, 1, 1, 0, 0]);
        assert_eq!(
            rfc6381_codecs_string(&Fmp4Config::new(Some(vp9), None)),
            "vp09.00.31.08"
        );
    }

    #[test]
    fn b1_hls_finished_holds_no_inprogress_parts_and_rejects_subsequent_pushes() {
        let mut pkg = LlHlsPackager::new(
            sample_fmp4_config(),
            HlsConfig::new()
                .with_target_duration_secs(1.0)
                .with_part_target_secs(0.25),
        )
        .unwrap();
        pkg.push_video_frame_ms(0, true, b"KF0").unwrap();
        pkg.push_video_frame_ms(300, false, b"P1").unwrap();
        assert!(!pkg.is_finished());

        let _ = pkg.finish().unwrap();
        assert!(pkg.is_finished());
        assert!(pkg.current_parts().is_empty());
        assert_eq!(pkg.next_part_index(), 0);
        assert!(pkg.can_serve_msn_part(0, Some(0)));
        assert!(matches!(
            pkg.push_video_frame_ms(400, true, b"LATE"),
            Err(RecordError::AlreadyFinalized)
        ));
        assert!(matches!(
            pkg.push_audio_frame_ms(400, b"LATE"),
            Err(RecordError::AlreadyFinalized)
        ));
        assert!(matches!(pkg.finish(), Err(RecordError::AlreadyFinalized)));
    }
}
