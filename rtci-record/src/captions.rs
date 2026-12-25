//! Closed captions & subtitles: WebVTT, CEA-608/708 SEI (`GA94`), and live DataChannel JSON.
//!
//! Provides three broadcast-grade captioning primitives with zero external dependencies:
//!
//! 1. **WebVTT** ([`WebVttCue`], [`WebVttWriter`], [`parse_webvtt`]) — W3C WebVTT subtitle
//!    encoding and parsing with `HH:MM:SS.mmm` and `MM:SS.mmm` timestamps, cue identifiers,
//!    cue settings, multi-line cues, and `NOTE`/`STYLE`/`REGION` block handling.
//! 2. **CEA-608 / CEA-708 Closed Captions in H.264 & HEVC SEI** ([`CeaCcTriplet`],
//!    [`CeaCcType`], [`build_cea_sei_nalu_h264`], [`build_cea_sei_nalu_hevc`],
//!    [`extract_cea_sei_h264`], [`extract_cea_sei_hevc`], plus Annex-B inject/extract helpers
//!    and odd-parity CEA-608 text helpers) — full ITU-T T.35 (`0xB5 0x00 0x31 "GA94"`)
//!    `user_data_registered_itu_t_t35` SEI packetization and extraction with RBSP/EBSP
//!    emulation prevention.
//! 3. **Live WebRTC DataChannel Caption JSON** ([`CaptionMessage`]) — strict RFC 8259 JSON
//!    codec for low-latency live transcription and multi-speaker closed captions over
//!    DataChannels.

use std::fmt::Write as _;

use crate::error::{RecordError, Result};

/// ITU-T T.35 country code for the United States (`0xB5`).
pub const ITU_T_T35_COUNTRY_CODE_US: u8 = 0xB5;

/// ITU-T T.35 provider code for ATSC (`0x0031`).
pub const ITU_T_T35_PROVIDER_CODE_ATSC: [u8; 2] = [0x00, 0x31];

/// ATSC A/53 user identifier `"GA94"`.
pub const ATSC_USER_IDENTIFIER_GA94: [u8; 4] = *b"GA94";

/// ATSC A/53 user data type code for `cc_data()` (`0x03`).
pub const ATSC_USER_DATA_TYPE_CC_DATA: u8 = 0x03;

/// H.264 / H.265 SEI payloadType for `user_data_registered_itu_t_t35`.
const SEI_TYPE_USER_DATA_REGISTERED_ITU_T_T35: u32 = 4;

// ============================================================================
// 1. WebVTT Encoder & Decoder
// ============================================================================

/// A single WebVTT subtitle cue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebVttCue {
    /// Optional cue identifier line preceding the timing line.
    pub id: Option<String>,
    /// Cue start timestamp in milliseconds.
    pub start_ms: u64,
    /// Cue end timestamp in milliseconds (must be `>= start_ms`).
    pub end_ms: u64,
    /// Optional cue settings following the end timestamp (e.g., `"align:center line:85%"`).
    pub settings: Option<String>,
    /// Cue payload text (may span multiple lines).
    pub text: String,
}

impl WebVttCue {
    /// Creates a new [`WebVttCue`] with no identifier or cue settings.
    #[must_use]
    pub fn new(start_ms: u64, end_ms: u64, text: impl Into<String>) -> Self {
        Self {
            id: None,
            start_ms,
            end_ms,
            settings: None,
            text: text.into(),
        }
    }

    /// Attaches an optional cue identifier.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Attaches optional WebVTT cue settings (e.g., `"align:middle line:90%"`).
    #[must_use]
    pub fn with_settings(mut self, settings: impl Into<String>) -> Self {
        self.settings = Some(settings.into());
        self
    }
}

/// Pure-Rust W3C WebVTT file writer.
#[derive(Debug, Default, Clone)]
pub struct WebVttWriter {
    header_title: Option<String>,
    cues: Vec<WebVttCue>,
}

impl WebVttWriter {
    /// Creates an empty [`WebVttWriter`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets an optional title on the `WEBVTT` header line (e.g., `"WEBVTT - English"`).
    #[must_use]
    pub fn with_header_title(mut self, title: impl Into<String>) -> Self {
        self.header_title = Some(title.into());
        self
    }

    /// Appends a [`WebVttCue`], validating that `end_ms >= start_ms` and that cue identifiers
    /// do not contain the forbidden `"-->"` sequence or newlines.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::InvalidCaptionFormat`] if cue timing or syntax is invalid.
    pub fn push_cue(&mut self, cue: WebVttCue) -> Result<()> {
        if cue.end_ms < cue.start_ms {
            return Err(RecordError::InvalidCaptionFormat(
                "WebVTT cue end_ms must be >= start_ms",
            ));
        }
        if let Some(ref id) = cue.id
            && (id.contains("-->") || id.contains('\n') || id.contains('\r'))
        {
            return Err(RecordError::InvalidCaptionFormat(
                "WebVTT cue id must not contain `-->` or newlines",
            ));
        }
        if let Some(ref s) = cue.settings
            && (s.contains("-->") || s.contains('\n') || s.contains('\r'))
        {
            return Err(RecordError::InvalidCaptionFormat(
                "WebVTT cue settings must not contain `-->` or newlines",
            ));
        }
        self.cues.push(cue);
        Ok(())
    }

    /// Returns all buffered cues.
    #[must_use]
    pub fn cues(&self) -> &[WebVttCue] {
        &self.cues
    }

    /// Renders the complete WebVTT document as UTF-8 text.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::from("WEBVTT");
        if let Some(ref title) = self.header_title
            && !title.is_empty()
        {
            out.push_str(" - ");
            out.push_str(title);
        }
        out.push_str("\n\n");

        for cue in &self.cues {
            if let Some(ref id) = cue.id {
                out.push_str(id);
                out.push('\n');
            }
            let _ = write!(
                out,
                "{} --> {}",
                format_vtt_timestamp(cue.start_ms),
                format_vtt_timestamp(cue.end_ms)
            );
            if let Some(ref settings) = cue.settings
                && !settings.is_empty()
            {
                out.push(' ');
                out.push_str(settings);
            }
            out.push('\n');
            // WebVTT cues cannot contain blank lines; collapse any empty lines safely.
            for (idx, line) in cue.text.lines().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                out.push_str(line);
            }
            out.push_str("\n\n");
        }
        out
    }
}

/// Formats a millisecond timestamp as `HH:MM:SS.mmm`.
#[must_use]
pub fn format_vtt_timestamp(ms: u64) -> String {
    let millis = ms % 1000;
    let total_secs = ms / 1000;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;
    format!("{hours:02}:{mins:02}:{secs:02}.{millis:03}")
}

/// Parses a WebVTT timestamp (`HH:MM:SS.mmm` or `MM:SS.mmm`) into milliseconds.
///
/// # Errors
///
/// Returns [`RecordError::InvalidCaptionFormat`] if the timestamp is malformed.
pub fn parse_vtt_timestamp(raw: &str) -> Result<u64> {
    let raw = raw.trim();
    let (hms, ms_str) = raw
        .split_once('.')
        .ok_or(RecordError::InvalidCaptionFormat(
            "WebVTT timestamp missing `.mmm` milliseconds",
        ))?;
    if ms_str.len() != 3 || !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RecordError::InvalidCaptionFormat(
            "WebVTT milliseconds must be exactly 3 ASCII digits",
        ));
    }
    let ms: u64 = ms_str
        .parse()
        .map_err(|_| RecordError::InvalidCaptionFormat("invalid WebVTT milliseconds"))?;

    let parts: Vec<&str> = hms.split(':').collect();
    let (hours, mins, secs) = match parts.as_slice() {
        [mm, ss] => {
            if mm.len() != 2 || ss.len() != 2 {
                return Err(RecordError::InvalidCaptionFormat(
                    "WebVTT MM:SS components must be 2 digits",
                ));
            }
            let m: u64 = mm
                .parse()
                .map_err(|_| RecordError::InvalidCaptionFormat("invalid WebVTT minutes"))?;
            let s: u64 = ss
                .parse()
                .map_err(|_| RecordError::InvalidCaptionFormat("invalid WebVTT seconds"))?;
            (0u64, m, s)
        }
        [hh, mm, ss] => {
            if hh.len() < 2 || mm.len() != 2 || ss.len() != 2 {
                return Err(RecordError::InvalidCaptionFormat(
                    "WebVTT HH:MM:SS components must be >=2, 2, 2 digits",
                ));
            }
            let h: u64 = hh
                .parse()
                .map_err(|_| RecordError::InvalidCaptionFormat("invalid WebVTT hours"))?;
            let m: u64 = mm
                .parse()
                .map_err(|_| RecordError::InvalidCaptionFormat("invalid WebVTT minutes"))?;
            let s: u64 = ss
                .parse()
                .map_err(|_| RecordError::InvalidCaptionFormat("invalid WebVTT seconds"))?;
            (h, m, s)
        }
        _ => {
            return Err(RecordError::InvalidCaptionFormat(
                "WebVTT timestamp must be MM:SS.mmm or HH:MM:SS.mmm",
            ));
        }
    };

    if mins >= 60 || secs >= 60 {
        return Err(RecordError::InvalidCaptionFormat(
            "WebVTT minutes and seconds must be < 60",
        ));
    }

    hours
        .checked_mul(3_600_000)
        .and_then(|v| v.checked_add(mins * 60_000))
        .and_then(|v| v.checked_add(secs * 1_000))
        .and_then(|v| v.checked_add(ms))
        .ok_or(RecordError::TimestampOverflow)
}

/// Parses a W3C WebVTT document into a list of [`WebVttCue`]s.
///
/// Strips an optional UTF-8 BOM, normalizes CRLF/CR line endings, verifies the `WEBVTT`
/// header signature, skips `NOTE`, `STYLE`, and `REGION` blocks, and decodes all cues.
///
/// # Errors
///
/// Returns [`RecordError::InvalidCaptionFormat`] if the header or any cue timing is malformed.
pub fn parse_webvtt(input: &str) -> Result<Vec<WebVttCue>> {
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let normalized = stripped.replace("\r\n", "\n").replace('\r', "\n");

    let mut lines = normalized.split('\n').peekable();
    let header = lines
        .next()
        .ok_or(RecordError::InvalidCaptionFormat("empty WebVTT document"))?;

    let valid_header =
        header == "WEBVTT" || header.starts_with("WEBVTT ") || header.starts_with("WEBVTT\t");
    if !valid_header {
        return Err(RecordError::InvalidCaptionFormat(
            "WebVTT document must start with `WEBVTT` signature",
        ));
    }

    // Consume any remaining lines of the header block until the first blank line.
    while let Some(&line) = lines.peek() {
        if line.is_empty() {
            lines.next();
            break;
        }
        lines.next();
    }

    let mut cues = Vec::new();
    while lines.peek().is_some() {
        // Skip blank separator lines.
        while let Some(&line) = lines.peek() {
            if line.is_empty() {
                lines.next();
            } else {
                break;
            }
        }
        if lines.peek().is_none() {
            break;
        }

        // Collect all non-empty lines belonging to this block.
        let mut block = Vec::new();
        while let Some(&line) = lines.peek() {
            if line.is_empty() {
                lines.next();
                break;
            }
            block.push(lines.next().unwrap_or_default());
        }
        if block.is_empty() {
            continue;
        }

        // Skip NOTE / STYLE / REGION blocks.
        let first = block[0];
        if first == "NOTE"
            || first.starts_with("NOTE ")
            || first.starts_with("NOTE\t")
            || first == "STYLE"
            || first == "REGION"
        {
            continue;
        }

        let (id, timing_idx) = if first.contains("-->") {
            (None, 0usize)
        } else if block.len() >= 2 && block[1].contains("-->") {
            (Some(first.to_string()), 1usize)
        } else {
            return Err(RecordError::InvalidCaptionFormat(
                "WebVTT cue block missing `-->` timing separator",
            ));
        };

        let timing_line = block[timing_idx];
        let (start_str, rest) =
            timing_line
                .split_once("-->")
                .ok_or(RecordError::InvalidCaptionFormat(
                    "missing `-->` in WebVTT cue timing",
                ))?;
        let start_ms = parse_vtt_timestamp(start_str)?;

        let rest = rest.trim_start();
        let (end_str, settings) = match rest.find([' ', '\t']) {
            Some(pos) => {
                let s = rest[pos..].trim();
                (
                    &rest[..pos],
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    },
                )
            }
            None => (rest, None),
        };
        let end_ms = parse_vtt_timestamp(end_str)?;
        if end_ms < start_ms {
            return Err(RecordError::InvalidCaptionFormat(
                "WebVTT cue end timestamp precedes start timestamp",
            ));
        }

        let text = if timing_idx + 1 < block.len() {
            block[timing_idx + 1..].join("\n")
        } else {
            String::new()
        };

        cues.push(WebVttCue {
            id,
            start_ms,
            end_ms,
            settings,
            text,
        });
    }

    Ok(cues)
}

// ============================================================================
// 2. CEA-608 / CEA-708 SEI (ITU-T T.35 0xB5 0x00 0x31 "GA94")
// ============================================================================

/// CEA-608 / CEA-708 `cc_type` field carried in each 3-byte `cc_data` triplet (ATSC A/53).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CeaCcType {
    /// NTSC line 21 field 1 closed captions (CEA-608 Field 1, `cc_type = 0`).
    NtscField1 = 0,
    /// NTSC line 21 field 2 closed captions (CEA-608 Field 2, `cc_type = 1`).
    NtscField2 = 1,
    /// DTVCC channel packet data (CEA-708, `cc_type = 2`).
    DtvccData = 2,
    /// DTVCC channel packet start (CEA-708, `cc_type = 3`).
    DtvccStart = 3,
}

impl CeaCcType {
    /// Converts a 2-bit wire `cc_type` value into [`CeaCcType`].
    #[must_use]
    pub const fn from_u8(val: u8) -> Self {
        match val & 0x03 {
            0 => Self::NtscField1,
            1 => Self::NtscField2,
            2 => Self::DtvccData,
            _ => Self::DtvccStart,
        }
    }
}

/// A single 3-byte CEA-608/708 `cc_data` triplet inside an ATSC A/53 `GA94` SEI message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CeaCcTriplet {
    /// Whether this triplet carries valid caption data (`cc_valid` bit).
    pub valid: bool,
    /// Caption channel/type (`cc_type`, 2 bits).
    pub cc_type: CeaCcType,
    /// First caption data byte (`cc_data_1`).
    pub data1: u8,
    /// Second caption data byte (`cc_data_2`).
    pub data2: u8,
}

impl CeaCcTriplet {
    /// Creates a valid [`CeaCcTriplet`].
    #[must_use]
    pub const fn new(cc_type: CeaCcType, data1: u8, data2: u8) -> Self {
        Self {
            valid: true,
            cc_type,
            data1,
            data2,
        }
    }
}

/// Applies odd parity to a 7-bit CEA-608 character byte (MSB is set so total 1-bits is odd).
#[must_use]
pub const fn cea608_odd_parity(byte7: u8) -> u8 {
    let v = byte7 & 0x7F;
    if v.count_ones().is_multiple_of(2) {
        v | 0x80
    } else {
        v
    }
}

/// Encodes printable ASCII text into valid CEA-608 Field 1 triplets with odd parity.
///
/// Pads with `0x80` (odd-parity NUL) if the byte count is odd.
#[must_use]
pub fn cea608_encode_text(text: &str) -> Vec<CeaCcTriplet> {
    let bytes: Vec<u8> = text
        .bytes()
        .map(|b| if (0x20..=0x7E).contains(&b) { b } else { b' ' })
        .collect();
    let mut triplets = Vec::with_capacity(bytes.len().div_ceil(2));
    for chunk in bytes.chunks(2) {
        let d1 = cea608_odd_parity(chunk[0]);
        let d2 = if chunk.len() == 2 {
            cea608_odd_parity(chunk[1])
        } else {
            cea608_odd_parity(0x00)
        };
        triplets.push(CeaCcTriplet::new(CeaCcType::NtscField1, d1, d2));
    }
    triplets
}

/// Decodes printable 7-bit ASCII text from valid CEA-608 Field 1 triplets.
#[must_use]
pub fn cea608_decode_text(triplets: &[CeaCcTriplet]) -> String {
    let mut out = String::new();
    for t in triplets {
        if !t.valid || t.cc_type != CeaCcType::NtscField1 {
            continue;
        }
        let b1 = t.data1 & 0x7F;
        let b2 = t.data2 & 0x7F;
        // Skip CEA-608 control code pairs (first byte 0x10..=0x1F).
        if (0x10..=0x1F).contains(&b1) {
            continue;
        }
        if (0x20..=0x7E).contains(&b1) {
            out.push(b1 as char);
        }
        if (0x20..=0x7E).contains(&b2) {
            out.push(b2 as char);
        }
    }
    out
}

/// Builds an H.264 SEI NALU (header `0x06`, without Annex-B start code) containing an ATSC A/53
/// `user_data_registered_itu_t_t35` (`0xB5 0x00 0x31 "GA94"`) CEA-608/708 payload.
///
/// # Errors
///
/// Returns [`RecordError::InvalidCaptionFormat`] if `triplets.len() > 31` (ATSC A/53 5-bit `cc_count`).
pub fn build_cea_sei_nalu_h264(triplets: &[CeaCcTriplet]) -> Result<Vec<u8>> {
    let rbsp = build_cea_sei_rbsp(triplets)?;
    let ebsp = rbsp_to_ebsp(&rbsp);
    let mut nalu = Vec::with_capacity(1 + ebsp.len());
    nalu.push(0x06); // H.264 SEI NALU (nal_ref_idc = 0, nal_unit_type = 6)
    nalu.extend_from_slice(&ebsp);
    Ok(nalu)
}

/// Builds an HEVC/H.265 `PREFIX_SEI_NUT` NALU (header `0x4E 0x01`, without Annex-B start code)
/// containing an ATSC A/53 `user_data_registered_itu_t_t35` (`0xB5 0x00 0x31 "GA94"`) payload.
///
/// # Errors
///
/// Returns [`RecordError::InvalidCaptionFormat`] if `triplets.len() > 31`.
pub fn build_cea_sei_nalu_hevc(triplets: &[CeaCcTriplet]) -> Result<Vec<u8>> {
    let rbsp = build_cea_sei_rbsp(triplets)?;
    let ebsp = rbsp_to_ebsp(&rbsp);
    let mut nalu = Vec::with_capacity(2 + ebsp.len());
    nalu.push(0x4E); // HEVC PREFIX_SEI_NUT (nal_unit_type = 39 << 1)
    nalu.push(0x01); // nuh_layer_id = 0, nuh_temporal_id_plus1 = 1
    nalu.extend_from_slice(&ebsp);
    Ok(nalu)
}

/// Extracts all CEA-608/708 `GA94` triplets from a single H.264 SEI NALU (without Annex-B start code).
///
/// Returns an empty `Vec` if the NALU is not an H.264 SEI NALU (`nal_unit_type == 6`) or carries
/// no `GA94` caption messages.
///
/// # Errors
///
/// Returns [`RecordError::InvalidCaptionFormat`] if an SEI payload is truncated or malformed.
pub fn extract_cea_sei_h264(nalu: &[u8]) -> Result<Vec<CeaCcTriplet>> {
    if nalu.is_empty() || (nalu[0] & 0x1F) != 6 {
        return Ok(Vec::new());
    }
    let rbsp = ebsp_to_rbsp(&nalu[1..]);
    parse_cea_from_sei_rbsp(&rbsp)
}

/// Extracts all CEA-608/708 `GA94` triplets from a single HEVC SEI NALU (without Annex-B start code).
///
/// Accepts both `PREFIX_SEI_NUT` (`nal_unit_type == 39`) and `SUFFIX_SEI_NUT` (`nal_unit_type == 40`).
///
/// # Errors
///
/// Returns [`RecordError::InvalidCaptionFormat`] if an SEI payload is truncated or malformed.
pub fn extract_cea_sei_hevc(nalu: &[u8]) -> Result<Vec<CeaCcTriplet>> {
    if nalu.len() < 2 {
        return Ok(Vec::new());
    }
    let nalu_type = (nalu[0] >> 1) & 0x3F;
    if nalu_type != 39 && nalu_type != 40 {
        return Ok(Vec::new());
    }
    let rbsp = ebsp_to_rbsp(&nalu[2..]);
    parse_cea_from_sei_rbsp(&rbsp)
}

/// Extracts all CEA-608/708 `GA94` triplets from every SEI NALU in an H.264 Annex-B access unit.
///
/// # Errors
///
/// Propagates [`extract_cea_sei_h264`] errors.
pub fn extract_cea_from_annex_b_h264(annex_b: &[u8]) -> Result<Vec<CeaCcTriplet>> {
    let mut out = Vec::new();
    for nalu in split_annex_b_nalus(annex_b) {
        out.extend(extract_cea_sei_h264(nalu)?);
    }
    Ok(out)
}

/// Extracts all CEA-608/708 `GA94` triplets from every SEI NALU in an HEVC Annex-B access unit.
///
/// # Errors
///
/// Propagates [`extract_cea_sei_hevc`] errors.
pub fn extract_cea_from_annex_b_hevc(annex_b: &[u8]) -> Result<Vec<CeaCcTriplet>> {
    let mut out = Vec::new();
    for nalu in split_annex_b_nalus(annex_b) {
        out.extend(extract_cea_sei_hevc(nalu)?);
    }
    Ok(out)
}

/// Injects an H.264 `GA94` CEA-608/708 SEI NALU before the first VCL slice NALU in an Annex-B
/// access unit (or appends it if no VCL slice is present).
///
/// # Errors
///
/// Propagates [`build_cea_sei_nalu_h264`] errors.
pub fn inject_cea_into_annex_b_h264(annex_b: &[u8], triplets: &[CeaCcTriplet]) -> Result<Vec<u8>> {
    let sei = build_cea_sei_nalu_h264(triplets)?;
    Ok(inject_sei_into_annex_b(annex_b, &sei, |nalu| {
        !nalu.is_empty() && matches!(nalu[0] & 0x1F, 1..=5)
    }))
}

/// Injects an HEVC `GA94` CEA-608/708 `PREFIX_SEI_NUT` NALU before the first VCL slice NALU in
/// an Annex-B access unit (or appends it if no VCL slice is present).
///
/// # Errors
///
/// Propagates [`build_cea_sei_nalu_hevc`] errors.
pub fn inject_cea_into_annex_b_hevc(annex_b: &[u8], triplets: &[CeaCcTriplet]) -> Result<Vec<u8>> {
    let sei = build_cea_sei_nalu_hevc(triplets)?;
    Ok(inject_sei_into_annex_b(annex_b, &sei, |nalu| {
        nalu.len() >= 2 && ((nalu[0] >> 1) & 0x3F) < 32
    }))
}

fn inject_sei_into_annex_b<F>(annex_b: &[u8], sei_nalu: &[u8], is_vcl: F) -> Vec<u8>
where
    F: Fn(&[u8]) -> bool,
{
    let nalus = split_annex_b_nalus(annex_b);
    let mut out = Vec::with_capacity(annex_b.len() + 4 + sei_nalu.len());
    let mut inserted = false;
    for nalu in nalus {
        if !inserted && is_vcl(nalu) {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(sei_nalu);
            inserted = true;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nalu);
    }
    if !inserted {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(sei_nalu);
    }
    out
}

fn build_cea_sei_rbsp(triplets: &[CeaCcTriplet]) -> Result<Vec<u8>> {
    if triplets.len() > 31 {
        return Err(RecordError::InvalidCaptionFormat(
            "ATSC A/53 GA94 cc_data supports at most 31 triplets per SEI message",
        ));
    }

    // T.35 payload: country(1) + provider(2) + "GA94"(4) + type_code(1) + flags/count(1) + em_data(1) + 3*N + marker(1)
    let mut payload = Vec::with_capacity(11 + triplets.len() * 3);
    payload.push(ITU_T_T35_COUNTRY_CODE_US);
    payload.extend_from_slice(&ITU_T_T35_PROVIDER_CODE_ATSC);
    payload.extend_from_slice(&ATSC_USER_IDENTIFIER_GA94);
    payload.push(ATSC_USER_DATA_TYPE_CC_DATA);
    payload.push(0x40 | (triplets.len() as u8)); // process_cc_data_flag = 1 | cc_count
    payload.push(0xFF); // em_data
    for t in triplets {
        let header = 0xF8 | (u8::from(t.valid) << 2) | (t.cc_type as u8 & 0x03);
        payload.push(header);
        payload.push(t.data1);
        payload.push(t.data2);
    }
    payload.push(0xFF); // marker_bits

    let mut rbsp = Vec::with_capacity(4 + payload.len());
    write_sei_ff_uint(&mut rbsp, SEI_TYPE_USER_DATA_REGISTERED_ITU_T_T35);
    write_sei_ff_uint(&mut rbsp, payload.len() as u32);
    rbsp.extend_from_slice(&payload);
    rbsp.push(0x80); // rbsp_trailing_bits
    Ok(rbsp)
}

fn parse_cea_from_sei_rbsp(rbsp: &[u8]) -> Result<Vec<CeaCcTriplet>> {
    let mut pos = 0usize;
    let mut triplets = Vec::new();

    while pos < rbsp.len() {
        // Stop at RBSP trailing stop bit (0x80 followed only by optional zero padding).
        if rbsp[pos] == 0x80 && rbsp[pos + 1..].iter().all(|&b| b == 0) {
            break;
        }
        let payload_type = read_sei_ff_uint(rbsp, &mut pos)?;
        let payload_size = read_sei_ff_uint(rbsp, &mut pos)? as usize;
        if pos + payload_size > rbsp.len() {
            return Err(RecordError::InvalidCaptionFormat(
                "SEI payloadSize exceeds NALU RBSP length",
            ));
        }
        let payload = &rbsp[pos..pos + payload_size];
        pos += payload_size;

        if payload_type == SEI_TYPE_USER_DATA_REGISTERED_ITU_T_T35
            && payload.len() >= 10
            && payload[0] == ITU_T_T35_COUNTRY_CODE_US
            && payload[1..3] == ITU_T_T35_PROVIDER_CODE_ATSC
            && payload[3..7] == ATSC_USER_IDENTIFIER_GA94
            && payload[7] == ATSC_USER_DATA_TYPE_CC_DATA
        {
            let flags_and_count = payload[8];
            let process_cc_data = (flags_and_count & 0x40) != 0;
            let cc_count = usize::from(flags_and_count & 0x1F);
            if !process_cc_data {
                continue;
            }
            let needed = 10 + cc_count * 3;
            if payload.len() < needed {
                return Err(RecordError::InvalidCaptionFormat(
                    "GA94 cc_data payload shorter than declared cc_count triplets",
                ));
            }
            for i in 0..cc_count {
                let base = 10 + i * 3;
                let hdr = payload[base];
                let valid = (hdr & 0x04) != 0;
                let cc_type = CeaCcType::from_u8(hdr & 0x03);
                triplets.push(CeaCcTriplet {
                    valid,
                    cc_type,
                    data1: payload[base + 1],
                    data2: payload[base + 2],
                });
            }
        }
    }

    Ok(triplets)
}

fn write_sei_ff_uint(out: &mut Vec<u8>, mut val: u32) {
    while val >= 255 {
        out.push(0xFF);
        val -= 255;
    }
    out.push(val as u8);
}

fn read_sei_ff_uint(buf: &[u8], pos: &mut usize) -> Result<u32> {
    let mut sum = 0u32;
    loop {
        if *pos >= buf.len() {
            return Err(RecordError::InvalidCaptionFormat(
                "truncated SEI payloadType/payloadSize",
            ));
        }
        let b = buf[*pos];
        *pos += 1;
        sum = sum
            .checked_add(u32::from(b))
            .ok_or(RecordError::InvalidCaptionFormat(
                "SEI payloadType/payloadSize overflow",
            ))?;
        if b != 0xFF {
            return Ok(sum);
        }
    }
}

/// Inserts H.264/HEVC emulation prevention bytes (`0x00 0x00 0x03`) into an RBSP payload.
fn rbsp_to_ebsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0x00 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

/// Strips H.264/HEVC emulation prevention bytes (`0x00 0x00 0x03`) back to RBSP.
fn ebsp_to_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut i = 0usize;
    while i < ebsp.len() {
        if i + 2 < ebsp.len() && ebsp[i] == 0x00 && ebsp[i + 1] == 0x00 && ebsp[i + 2] == 0x03 {
            out.push(0x00);
            out.push(0x00);
            i += 3;
        } else {
            out.push(ebsp[i]);
            i += 1;
        }
    }
    out
}

/// Splits an Annex-B byte stream (`00 00 01` or `00 00 00 01`) into raw NALU slices.
fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let nalu_start = starts[idx].1;
        let nalu_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if nalu_start < nalu_end {
            nalus.push(&data[nalu_start..nalu_end]);
        }
    }
    nalus
}

// ============================================================================
// 3. Live DataChannel Caption JSON Codec
// ============================================================================

/// Live caption frame exchanged over WebRTC DataChannels as UTF-8 JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionMessage {
    /// Monotonically increasing caption sequence number.
    pub seq: u64,
    /// Presentation start time in milliseconds.
    pub start_ms: u64,
    /// Presentation end time in milliseconds.
    pub end_ms: u64,
    /// BCP-47 language tag (e.g., `"en-US"`, `"es"`).
    pub lang: String,
    /// Caption text payload.
    pub text: String,
    /// Optional speaker label or participant ID.
    pub speaker: Option<String>,
    /// `true` when this caption segment is finalized (vs. interim live ASR hypothesis).
    pub is_final: bool,
}

impl CaptionMessage {
    /// Encodes this [`CaptionMessage`] into a compact RFC 8259 JSON object string.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(128 + self.text.len());
        let _ = write!(
            out,
            "{{\"seq\":{},\"start_ms\":{},\"end_ms\":{},\"lang\":",
            self.seq, self.start_ms, self.end_ms
        );
        write_json_string(&mut out, &self.lang);
        out.push_str(",\"text\":");
        write_json_string(&mut out, &self.text);
        out.push_str(",\"speaker\":");
        match &self.speaker {
            Some(s) => write_json_string(&mut out, s),
            None => out.push_str("null"),
        }
        let _ = write!(out, ",\"is_final\":{}}}", self.is_final);
        out
    }

    /// Encodes this [`CaptionMessage`] directly to UTF-8 JSON bytes for DataChannel transmission.
    #[must_use]
    pub fn to_json_bytes(&self) -> Vec<u8> {
        self.to_json().into_bytes()
    }

    /// Parses a [`CaptionMessage`] from an RFC 8259 JSON object string.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::InvalidCaptionFormat`] if the JSON is malformed or missing
    /// required fields (`seq`, `start_ms`, `end_ms`, `lang`, `text`, `is_final`).
    pub fn from_json(input: &str) -> Result<Self> {
        let mut p = JsonParser::new(input);
        p.skip_ws();
        p.expect_byte(b'{')?;

        let mut seq: Option<u64> = None;
        let mut start_ms: Option<u64> = None;
        let mut end_ms: Option<u64> = None;
        let mut lang: Option<String> = None;
        let mut text: Option<String> = None;
        let mut speaker: Option<String> = None;
        let mut is_final: Option<bool> = None;

        p.skip_ws();
        if p.peek() != Some(b'}') {
            loop {
                p.skip_ws();
                let key = p.parse_string()?;
                p.skip_ws();
                p.expect_byte(b':')?;
                p.skip_ws();

                match key.as_str() {
                    "seq" => seq = Some(p.parse_u64()?),
                    "start_ms" => start_ms = Some(p.parse_u64()?),
                    "end_ms" => end_ms = Some(p.parse_u64()?),
                    "lang" => lang = Some(p.parse_string()?),
                    "text" => text = Some(p.parse_string()?),
                    "speaker" => {
                        if p.peek() == Some(b'n') {
                            p.expect_literal(b"null")?;
                            speaker = None;
                        } else {
                            speaker = Some(p.parse_string()?);
                        }
                    }
                    "is_final" => is_final = Some(p.parse_bool()?),
                    _ => p.skip_value()?,
                }

                p.skip_ws();
                match p.peek() {
                    Some(b',') => {
                        p.pos += 1;
                    }
                    Some(b'}') => break,
                    _ => {
                        return Err(RecordError::InvalidCaptionFormat(
                            "expected `,` or `}` in CaptionMessage JSON",
                        ));
                    }
                }
            }
        }
        p.expect_byte(b'}')?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(RecordError::InvalidCaptionFormat(
                "trailing bytes after CaptionMessage JSON",
            ));
        }

        let start_ms = start_ms.ok_or(RecordError::InvalidCaptionFormat(
            "CaptionMessage JSON missing `start_ms`",
        ))?;
        let end_ms = end_ms.ok_or(RecordError::InvalidCaptionFormat(
            "CaptionMessage JSON missing `end_ms`",
        ))?;
        if end_ms < start_ms {
            return Err(RecordError::InvalidCaptionFormat(
                "CaptionMessage `end_ms` must be >= `start_ms`",
            ));
        }

        Ok(Self {
            seq: seq.ok_or(RecordError::InvalidCaptionFormat(
                "CaptionMessage JSON missing `seq`",
            ))?,
            start_ms,
            end_ms,
            lang: lang.ok_or(RecordError::InvalidCaptionFormat(
                "CaptionMessage JSON missing `lang`",
            ))?,
            text: text.ok_or(RecordError::InvalidCaptionFormat(
                "CaptionMessage JSON missing `text`",
            ))?,
            speaker,
            is_final: is_final.ok_or(RecordError::InvalidCaptionFormat(
                "CaptionMessage JSON missing `is_final`",
            ))?,
        })
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(RecordError::InvalidCaptionFormat(
                "unexpected JSON token in CaptionMessage",
            ))
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<()> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(RecordError::InvalidCaptionFormat(
                "unexpected JSON literal in CaptionMessage",
            ))
        }
    }

    fn parse_bool(&mut self) -> Result<bool> {
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(true)
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err(RecordError::InvalidCaptionFormat(
                "expected boolean in CaptionMessage JSON",
            ))
        }
    }

    fn parse_u64(&mut self) -> Result<u64> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(RecordError::InvalidCaptionFormat(
                "expected unsigned integer in CaptionMessage JSON",
            ));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| RecordError::InvalidCaptionFormat("invalid UTF-8 integer"))?;
        s.parse::<u64>()
            .map_err(|_| RecordError::InvalidCaptionFormat("integer overflow in CaptionMessage"))
    }

    fn parse_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self.peek().ok_or(RecordError::InvalidCaptionFormat(
                    "unterminated escape in JSON string",
                ))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return Err(RecordError::InvalidCaptionFormat(
                                    "unpaired UTF-16 high surrogate in JSON string",
                                ));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(RecordError::InvalidCaptionFormat(
                                    "invalid UTF-16 low surrogate in JSON string",
                                ));
                            }
                            let cp = 0x1_0000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            let ch = char::from_u32(cp).ok_or(
                                RecordError::InvalidCaptionFormat("invalid unicode scalar"),
                            )?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(u32::from(code)).ok_or(
                                RecordError::InvalidCaptionFormat("invalid unicode escape"),
                            )?;
                            out.push(ch);
                        }
                    }
                    _ => {
                        return Err(RecordError::InvalidCaptionFormat(
                            "unsupported escape sequence in JSON string",
                        ));
                    }
                }
            } else {
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| RecordError::InvalidCaptionFormat("invalid UTF-8 in JSON"))?;
                let ch = rest
                    .chars()
                    .next()
                    .ok_or(RecordError::InvalidCaptionFormat(
                        "unexpected EOF in JSON string",
                    ))?;
                if (ch as u32) < 0x20 {
                    return Err(RecordError::InvalidCaptionFormat(
                        "unescaped control character in JSON string",
                    ));
                }
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(RecordError::InvalidCaptionFormat(
            "unterminated JSON string",
        ))
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        if self.pos + 4 > self.bytes.len() {
            return Err(RecordError::InvalidCaptionFormat(
                "truncated \\uXXXX escape in JSON string",
            ));
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| RecordError::InvalidCaptionFormat("invalid hex escape"))?;
        self.pos += 4;
        u16::from_str_radix(hex, 16)
            .map_err(|_| RecordError::InvalidCaptionFormat("invalid hex digits in \\uXXXX"))
    }

    fn skip_value(&mut self) -> Result<()> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(RecordError::InvalidCaptionFormat(
                                "malformed nested JSON object",
                            ));
                        }
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(RecordError::InvalidCaptionFormat(
                                "malformed nested JSON array",
                            ));
                        }
                    }
                }
            }
            Some(b't') => self.expect_literal(b"true"),
            Some(b'f') => self.expect_literal(b"false"),
            Some(b'n') => self.expect_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => {
                while let Some(b) = self.peek() {
                    if matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok(())
            }
            _ => Err(RecordError::InvalidCaptionFormat(
                "unexpected JSON value token",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webvtt_write_and_parse_roundtrip_with_notes_and_mm_ss() {
        let mut writer = WebVttWriter::new().with_header_title("Live Broadcast");
        writer
            .push_cue(
                WebVttCue::new(1_250, 4_500, "Hello, world!\nSecond line.")
                    .with_id("cue-1")
                    .with_settings("align:center line:85%"),
            )
            .unwrap();
        writer
            .push_cue(WebVttCue::new(3_661_005, 3_665_999, "One hour in."))
            .unwrap();

        let rendered = writer.render();
        assert!(rendered.starts_with("WEBVTT - Live Broadcast\n\n"));
        assert!(rendered.contains("00:00:01.250 --> 00:00:04.500 align:center line:85%\n"));
        assert!(rendered.contains("01:01:01.005 --> 01:01:05.999\n"));

        let parsed = parse_webvtt(&rendered).unwrap();
        assert_eq!(parsed, writer.cues());

        // Also verify BOM + CRLF + NOTE block + MM:SS.mmm timestamps.
        let vtt_with_note = "\u{FEFF}WEBVTT\r\n\r\nNOTE This is a comment\r\nspanning lines\r\n\r\n01:02.345 --> 01:05.678\r\nShort timestamp\r\n";
        let cues = parse_webvtt(vtt_with_note).unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start_ms, 62_345);
        assert_eq!(cues[0].end_ms, 65_678);
        assert_eq!(cues[0].text, "Short timestamp");
    }

    #[test]
    fn h264_and_hevc_ga94_cea608_708_sei_roundtrip_and_emulation_prevention() {
        // Include bytes that trigger RBSP->EBSP emulation prevention (0x00 0x00 0x00..0x03).
        let mut triplets = cea608_encode_text("LIVE CAPTION!");
        triplets.push(CeaCcTriplet::new(CeaCcType::DtvccStart, 0x00, 0x00));
        triplets.push(CeaCcTriplet::new(CeaCcType::DtvccData, 0x00, 0x01));

        // 1. Standalone H.264 SEI NALU round-trip.
        let h264_sei = build_cea_sei_nalu_h264(&triplets).unwrap();
        assert_eq!(h264_sei[0], 0x06);
        // Must not contain raw unescaped start code prefix 0x00 0x00 0x01.
        assert!(!h264_sei.windows(3).any(|w| w == [0x00, 0x00, 0x01]));
        let extracted_h264 = extract_cea_sei_h264(&h264_sei).unwrap();
        assert_eq!(extracted_h264, triplets);
        assert_eq!(cea608_decode_text(&extracted_h264), "LIVE CAPTION!");

        // 2. Standalone HEVC PREFIX_SEI_NUT NALU round-trip.
        let hevc_sei = build_cea_sei_nalu_hevc(&triplets).unwrap();
        assert_eq!(&hevc_sei[..2], &[0x4E, 0x01]);
        assert!(!hevc_sei.windows(3).any(|w| w == [0x00, 0x00, 0x01]));
        let extracted_hevc = extract_cea_sei_hevc(&hevc_sei).unwrap();
        assert_eq!(extracted_hevc, triplets);

        // 3. Annex-B injection & extraction for H.264 access unit (SPS + PPS + IDR).
        let h264_au = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1F, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, // IDR
        ];
        let injected_h264 = inject_cea_into_annex_b_h264(&h264_au, &triplets).unwrap();
        let nalus_h264 = split_annex_b_nalus(&injected_h264);
        assert_eq!(nalus_h264.len(), 4);
        assert_eq!(nalus_h264[2][0] & 0x1F, 6); // SEI placed right before IDR!
        assert_eq!(nalus_h264[3][0] & 0x1F, 5); // IDR
        assert_eq!(
            extract_cea_from_annex_b_h264(&injected_h264).unwrap(),
            triplets
        );

        // 4. Annex-B injection & extraction for HEVC access unit (VPS + SPS + IDR_W_RADL).
        let hevc_au = [
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, // VPS (type 32)
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, // SPS (type 33)
            0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, // IDR_W_RADL (type 19)
        ];
        let injected_hevc = inject_cea_into_annex_b_hevc(&hevc_au, &triplets).unwrap();
        let nalus_hevc = split_annex_b_nalus(&injected_hevc);
        assert_eq!(nalus_hevc.len(), 4);
        assert_eq!((nalus_hevc[2][0] >> 1) & 0x3F, 39); // PREFIX_SEI_NUT before IDR!
        assert_eq!((nalus_hevc[3][0] >> 1) & 0x3F, 19); // IDR_W_RADL
        assert_eq!(
            extract_cea_from_annex_b_hevc(&injected_hevc).unwrap(),
            triplets
        );
    }

    #[test]
    fn caption_message_json_roundtrip_and_escaping() {
        let msg = CaptionMessage {
            seq: 42,
            start_ms: 12_340,
            end_ms: 15_678,
            lang: "en-US".into(),
            text: "She said \"hello\"\nLine 2 \\ café 🎙️".into(),
            speaker: Some("Host #1".into()),
            is_final: true,
        };
        let json = msg.to_json();
        let parsed = CaptionMessage::from_json(&json).unwrap();
        assert_eq!(parsed, msg);

        let interim = CaptionMessage {
            seq: 43,
            start_ms: 16_000,
            end_ms: 16_500,
            lang: "es".into(),
            text: "Hola".into(),
            speaker: None,
            is_final: false,
        };
        assert_eq!(
            CaptionMessage::from_json(&interim.to_json()).unwrap(),
            interim
        );
    }
}
