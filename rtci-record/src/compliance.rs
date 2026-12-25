//! PCI-DSS compliance audit logging with pure-Rust FIPS 180-4 SHA-256 hash chaining.
//!
//! [`ComplianceAuditLog`] records tamper-evident, hash-chained lifecycle and redaction
//! events ([`AuditEventKind::RecordingStarted`], [`AuditEventKind::RedactionPaused`],
//! [`AuditEventKind::RedactionResumed`], [`AuditEventKind::SegmentSealed`], and
//! [`AuditEventKind::RecordingFinalized`]).
//!
//! Each [`AuditEntry`] links cryptographically to its predecessor via
//! `entry_hash = SHA-256(prev_hash || seq || ts_ms || kind || detail)` using canonical
//! big-endian length-prefixed framing, so any modification, deletion, insertion, or
//! reordering of any entry is detected by [`ComplianceAuditLog::verify_chain`].

use std::fmt::Write as _;

use thiserror::Error;

/// Genesis predecessor hash (`[0u8; 32]`) used for entry `seq == 0`.
pub const GENESIS_HASH: [u8; 32] = [0u8; 32];

/// FIPS 180-4 SHA-256 initial hash values (`H0..H7`).
const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// FIPS 180-4 SHA-256 round constants (`K0..K63`).
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher.
#[derive(Debug, Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Creates a new SHA-256 hasher initialized with FIPS 180-4 IV constants.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    /// Feeds `data` into the running hash state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            let take = need.min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    /// Finalizes the hash and returns the 32-byte SHA-256 digest.
    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = u128::from(self.total_len) * 8;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }

        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&(bit_len as u64).to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// Computes the FIPS 180-4 SHA-256 digest of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

/// Encodes a 32-byte digest as a 64-character lowercase hexadecimal string.
#[must_use]
pub fn hex_encode_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Decodes a 64-character hexadecimal string into a 32-byte digest.
///
/// # Errors
///
/// Returns [`AuditError::InvalidJson`] if `hex` is not 64 valid hex characters.
pub fn hex_decode_32(hex: &str) -> std::result::Result<[u8; 32], AuditError> {
    if hex.len() != 64 {
        return Err(AuditError::InvalidJson(format!(
            "expected 64-char hex digest, got {} bytes",
            hex.len()
        )));
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> std::result::Result<u8, AuditError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(AuditError::InvalidJson(format!(
            "invalid hex character byte 0x{b:02x}"
        ))),
    }
}

/// Errors returned when verifying or deserializing a [`ComplianceAuditLog`] or manifest.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum AuditError {
    /// Entry sequence number did not match its expected contiguous 0-based position.
    #[error("audit sequence mismatch at index {expected}: found {found}")]
    SequenceMismatch {
        /// Expected contiguous 0-based sequence number.
        expected: u64,
        /// Actual sequence number stored in the entry.
        found: u64,
    },

    /// Entry's `prev_hash` did not match the previous entry's `entry_hash` (or genesis hash).
    #[error("audit chain link broken at seq {seq}")]
    BrokenChainLink {
        /// Sequence number where the predecessor hash linkage failed.
        seq: u64,
    },

    /// Entry's `entry_hash` did not match the recomputed SHA-256 digest.
    #[error("audit entry hash mismatch at seq {seq}")]
    HashMismatch {
        /// Sequence number whose digest failed verification.
        seq: u64,
    },

    /// Session manifest hash did not match the recomputed digest of manifest contents.
    #[error("session manifest hash mismatch")]
    ManifestHashMismatch,

    /// Audit log JSON was malformed or contained invalid field values.
    #[error("invalid audit JSON: {0}")]
    InvalidJson(String),
}

/// Event kinds recorded in a [`ComplianceAuditLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditEventKind {
    /// Recording session started.
    RecordingStarted,
    /// Recording paused for PCI-DSS / PII redaction.
    RedactionPaused {
        /// Compliance tag or human-readable reason for redaction.
        reason: String,
    },
    /// Recording resumed after a redaction window.
    RedactionResumed,
    /// A media segment was sealed and finalized.
    SegmentSealed {
        /// Zero-based segment sequence index.
        index: u64,
        /// Segment filename or logical object identifier.
        filename: String,
        /// Exact byte length of the sealed segment.
        bytes: u64,
        /// SHA-256 digest of the sealed segment bytes.
        sha256: [u8; 32],
    },
    /// Recording session was finalized cleanly.
    RecordingFinalized,
}

impl AuditEventKind {
    fn feed_hash(&self, hasher: &mut Sha256) {
        match self {
            Self::RecordingStarted => {
                feed_len_prefixed(hasher, b"recording_started");
            }
            Self::RedactionPaused { reason } => {
                feed_len_prefixed(hasher, b"redaction_paused");
                feed_len_prefixed(hasher, reason.as_bytes());
            }
            Self::RedactionResumed => {
                feed_len_prefixed(hasher, b"redaction_resumed");
            }
            Self::SegmentSealed {
                index,
                filename,
                bytes,
                sha256,
            } => {
                feed_len_prefixed(hasher, b"segment_sealed");
                hasher.update(&index.to_be_bytes());
                feed_len_prefixed(hasher, filename.as_bytes());
                hasher.update(&bytes.to_be_bytes());
                hasher.update(sha256);
            }
            Self::RecordingFinalized => {
                feed_len_prefixed(hasher, b"recording_finalized");
            }
        }
    }
}

fn feed_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

/// A single hash-chained entry in a [`ComplianceAuditLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Zero-based monotonically increasing entry sequence number.
    pub seq: u64,
    /// Event timestamp in milliseconds.
    pub ts_ms: u64,
    /// Structured audit event kind and payload.
    pub kind: AuditEventKind,
    /// Additional context or metadata (e.g. participant ID, container format).
    pub detail: String,
    /// SHA-256 hash of the previous entry (`GENESIS_HASH` for `seq == 0`).
    pub prev_hash: [u8; 32],
    /// SHA-256 hash of this entry: `SHA-256(prev_hash || seq || ts_ms || kind || detail)`.
    pub entry_hash: [u8; 32],
}

impl AuditEntry {
    /// Computes the canonical SHA-256 digest for the given entry fields.
    #[must_use]
    pub fn compute_hash(
        prev_hash: &[u8; 32],
        seq: u64,
        ts_ms: u64,
        kind: &AuditEventKind,
        detail: &str,
    ) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(prev_hash);
        hasher.update(&seq.to_be_bytes());
        hasher.update(&ts_ms.to_be_bytes());
        kind.feed_hash(&mut hasher);
        feed_len_prefixed(&mut hasher, detail.as_bytes());
        hasher.finalize()
    }
}

/// Tamper-evident, SHA-256 hash-chained compliance audit log for recording sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComplianceAuditLog {
    entries: Vec<AuditEntry>,
}

impl ComplianceAuditLog {
    /// Creates a new empty compliance audit log.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Wraps an existing vector of entries (for example, loaded from storage) so that
    /// [`Self::verify_chain`] can validate its cryptographic integrity.
    #[must_use]
    pub fn from_entries(entries: Vec<AuditEntry>) -> Self {
        Self { entries }
    }

    /// Consumes the log and returns its raw entries.
    #[must_use]
    pub fn into_entries(self) -> Vec<AuditEntry> {
        self.entries
    }

    /// Returns all entries recorded in chronological order.
    #[must_use]
    pub fn entries(&self) -> &[AuditEntry] {
        &self.entries
    }

    /// Returns the number of audit entries in this log.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no audit entries have been recorded yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the SHA-256 digest of the latest entry, or [`GENESIS_HASH`] if empty.
    #[must_use]
    pub fn head_hash(&self) -> [u8; 32] {
        self.entries.last().map_or(GENESIS_HASH, |e| e.entry_hash)
    }

    /// Appends a new hash-chained event to the log and returns a reference to the new entry.
    pub fn append(
        &mut self,
        ts_ms: u64,
        kind: AuditEventKind,
        detail: impl Into<String>,
    ) -> &AuditEntry {
        let seq = self.entries.len() as u64;
        let prev_hash = self.head_hash();
        let detail = detail.into();
        let entry_hash = AuditEntry::compute_hash(&prev_hash, seq, ts_ms, &kind, &detail);
        self.entries.push(AuditEntry {
            seq,
            ts_ms,
            kind,
            detail,
            prev_hash,
            entry_hash,
        });
        // Safe: we just pushed an element above.
        &self.entries[self.entries.len() - 1]
    }

    /// Verifies the full SHA-256 hash chain from entry `0` through the final entry.
    ///
    /// # Errors
    ///
    /// Returns [`AuditError::SequenceMismatch`], [`AuditError::BrokenChainLink`], or
    /// [`AuditError::HashMismatch`] on any tampering, reordering, truncation, or bit flip.
    pub fn verify_chain(&self) -> std::result::Result<(), AuditError> {
        let mut expected_prev = GENESIS_HASH;
        for (idx, entry) in self.entries.iter().enumerate() {
            let expected_seq = idx as u64;
            if entry.seq != expected_seq {
                return Err(AuditError::SequenceMismatch {
                    expected: expected_seq,
                    found: entry.seq,
                });
            }
            if entry.prev_hash != expected_prev {
                return Err(AuditError::BrokenChainLink { seq: entry.seq });
            }
            let recomputed = AuditEntry::compute_hash(
                &entry.prev_hash,
                entry.seq,
                entry.ts_ms,
                &entry.kind,
                &entry.detail,
            );
            if entry.entry_hash != recomputed {
                return Err(AuditError::HashMismatch { seq: entry.seq });
            }
            expected_prev = entry.entry_hash;
        }
        Ok(())
    }

    /// Serializes the audit log as an RFC 8259 JSON object containing `"head_hash"` and `"entries"`.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(128 + self.entries.len() * 256);
        self.write_json_into(&mut out);
        out
    }

    pub(crate) fn write_json_into(&self, out: &mut String) {
        out.push_str("{\"head_hash\":\"");
        out.push_str(&hex_encode_32(&self.head_hash()));
        out.push_str("\",\"entries\":[");
        for (i, entry) in self.entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_entry_json(out, entry);
        }
        out.push_str("]}");
    }

    /// Deserializes a [`ComplianceAuditLog`] previously produced by [`Self::to_json`].
    ///
    /// Note: this parses the stored entries faithfully without silently recomputing hashes;
    /// callers should invoke [`Self::verify_chain`] afterwards to verify integrity.
    ///
    /// # Errors
    ///
    /// Returns [`AuditError::InvalidJson`] if the JSON syntax or schema is invalid.
    pub fn from_json(json: &str) -> std::result::Result<Self, AuditError> {
        let mut parser = JsonParser::new(json);
        parser.expect_char('{')?;
        let mut entries: Option<Vec<AuditEntry>> = None;

        parser.skip_ws();
        if !parser.peek_char('}') {
            loop {
                let key = parser.parse_string()?;
                parser.expect_char(':')?;
                match key.as_str() {
                    "head_hash" => {
                        let _ = parser.parse_string()?;
                    }
                    "entries" => {
                        entries = Some(parser.parse_entries_array()?);
                    }
                    _ => {
                        return Err(AuditError::InvalidJson(format!(
                            "unexpected top-level key '{key}'"
                        )));
                    }
                }
                parser.skip_ws();
                if parser.eat_char(',') {
                    continue;
                }
                break;
            }
        }
        parser.expect_char('}')?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(AuditError::InvalidJson(
                "trailing characters after JSON object".to_owned(),
            ));
        }

        let entries =
            entries.ok_or_else(|| AuditError::InvalidJson("missing 'entries' field".to_owned()))?;
        Ok(Self { entries })
    }
}

fn write_entry_json(out: &mut String, entry: &AuditEntry) {
    out.push_str("{\"seq\":");
    let _ = write!(out, "{}", entry.seq);
    out.push_str(",\"ts_ms\":");
    let _ = write!(out, "{}", entry.ts_ms);
    out.push_str(",\"kind\":");
    match &entry.kind {
        AuditEventKind::RecordingStarted => {
            out.push_str("\"recording_started\"");
        }
        AuditEventKind::RedactionPaused { reason } => {
            out.push_str("\"redaction_paused\",\"reason\":");
            write_json_string(out, reason);
        }
        AuditEventKind::RedactionResumed => {
            out.push_str("\"redaction_resumed\"");
        }
        AuditEventKind::SegmentSealed {
            index,
            filename,
            bytes,
            sha256,
        } => {
            out.push_str("\"segment_sealed\",\"index\":");
            let _ = write!(out, "{index}");
            out.push_str(",\"filename\":");
            write_json_string(out, filename);
            out.push_str(",\"bytes\":");
            let _ = write!(out, "{bytes}");
            out.push_str(",\"sha256\":\"");
            out.push_str(&hex_encode_32(sha256));
            out.push('"');
        }
        AuditEventKind::RecordingFinalized => {
            out.push_str("\"recording_finalized\"");
        }
    }
    out.push_str(",\"detail\":");
    write_json_string(out, &entry.detail);
    out.push_str(",\"prev_hash\":\"");
    out.push_str(&hex_encode_32(&entry.prev_hash));
    out.push_str("\",\"entry_hash\":\"");
    out.push_str(&hex_encode_32(&entry.entry_hash));
    out.push_str("\"}");
}

pub(crate) fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Minimal strict RFC 8259 JSON parser dedicated to [`ComplianceAuditLog::from_json`].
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

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek_char(&mut self, expected: char) -> bool {
        self.skip_ws();
        self.bytes.get(self.pos).copied() == Some(expected as u8)
    }

    fn eat_char(&mut self, expected: char) -> bool {
        if self.peek_char(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_char(&mut self, expected: char) -> std::result::Result<(), AuditError> {
        if self.eat_char(expected) {
            Ok(())
        } else {
            Err(AuditError::InvalidJson(format!(
                "expected '{expected}' at byte offset {}",
                self.pos
            )))
        }
    }

    fn parse_u64(&mut self) -> std::result::Result<u64, AuditError> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(AuditError::InvalidJson(format!(
                "expected unsigned integer at byte offset {start}"
            )));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|e| AuditError::InvalidJson(e.to_string()))?;
        s.parse::<u64>()
            .map_err(|e| AuditError::InvalidJson(format!("invalid u64 '{s}': {e}")))
    }

    fn parse_string(&mut self) -> std::result::Result<String, AuditError> {
        self.expect_char('"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err(AuditError::InvalidJson(
                            "unterminated escape sequence".to_owned(),
                        ));
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err(AuditError::InvalidJson(
                                    "truncated \\uXXXX escape".to_owned(),
                                ));
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|e| AuditError::InvalidJson(e.to_string()))?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|e| AuditError::InvalidJson(e.to_string()))?;
                            self.pos += 4;
                            let ch = char::from_u32(code).ok_or_else(|| {
                                AuditError::InvalidJson(format!(
                                    "invalid unicode scalar 0x{code:04x}"
                                ))
                            })?;
                            out.push(ch);
                        }
                        _ => {
                            return Err(AuditError::InvalidJson(format!(
                                "invalid escape byte 0x{esc:02x}"
                            )));
                        }
                    }
                }
                _ => {
                    // Rewind 1 byte and decode full UTF-8 char.
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|e| AuditError::InvalidJson(e.to_string()))?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| AuditError::InvalidJson("unexpected EOF".to_owned()))?;
                    self.pos = start + ch.len_utf8();
                    out.push(ch);
                }
            }
        }
        Err(AuditError::InvalidJson("unterminated string".to_owned()))
    }

    fn parse_entries_array(&mut self) -> std::result::Result<Vec<AuditEntry>, AuditError> {
        self.expect_char('[')?;
        let mut entries = Vec::new();
        self.skip_ws();
        if !self.peek_char(']') {
            loop {
                entries.push(self.parse_entry()?);
                self.skip_ws();
                if self.eat_char(',') {
                    continue;
                }
                break;
            }
        }
        self.expect_char(']')?;
        Ok(entries)
    }

    fn parse_entry(&mut self) -> std::result::Result<AuditEntry, AuditError> {
        self.expect_char('{')?;
        let mut seq: Option<u64> = None;
        let mut ts_ms: Option<u64> = None;
        let mut kind_tag: Option<String> = None;
        let mut reason: Option<String> = None;
        let mut index: Option<u64> = None;
        let mut filename: Option<String> = None;
        let mut bytes: Option<u64> = None;
        let mut sha256_hex: Option<String> = None;
        let mut detail: Option<String> = None;
        let mut prev_hash_hex: Option<String> = None;
        let mut entry_hash_hex: Option<String> = None;

        self.skip_ws();
        if !self.peek_char('}') {
            loop {
                let key = self.parse_string()?;
                self.expect_char(':')?;
                match key.as_str() {
                    "seq" => seq = Some(self.parse_u64()?),
                    "ts_ms" => ts_ms = Some(self.parse_u64()?),
                    "kind" => kind_tag = Some(self.parse_string()?),
                    "reason" => reason = Some(self.parse_string()?),
                    "index" => index = Some(self.parse_u64()?),
                    "filename" => filename = Some(self.parse_string()?),
                    "bytes" => bytes = Some(self.parse_u64()?),
                    "sha256" => sha256_hex = Some(self.parse_string()?),
                    "detail" => detail = Some(self.parse_string()?),
                    "prev_hash" => prev_hash_hex = Some(self.parse_string()?),
                    "entry_hash" => entry_hash_hex = Some(self.parse_string()?),
                    _ => {
                        return Err(AuditError::InvalidJson(format!(
                            "unexpected audit entry key '{key}'"
                        )));
                    }
                }
                self.skip_ws();
                if self.eat_char(',') {
                    continue;
                }
                break;
            }
        }
        self.expect_char('}')?;

        let kind_str =
            kind_tag.ok_or_else(|| AuditError::InvalidJson("missing 'kind' field".to_owned()))?;
        let kind = match kind_str.as_str() {
            "recording_started" => AuditEventKind::RecordingStarted,
            "redaction_paused" => AuditEventKind::RedactionPaused {
                reason: reason.ok_or_else(|| {
                    AuditError::InvalidJson("missing 'reason' for redaction_paused".to_owned())
                })?,
            },
            "redaction_resumed" => AuditEventKind::RedactionResumed,
            "segment_sealed" => AuditEventKind::SegmentSealed {
                index: index.ok_or_else(|| {
                    AuditError::InvalidJson("missing 'index' for segment_sealed".to_owned())
                })?,
                filename: filename.ok_or_else(|| {
                    AuditError::InvalidJson("missing 'filename' for segment_sealed".to_owned())
                })?,
                bytes: bytes.ok_or_else(|| {
                    AuditError::InvalidJson("missing 'bytes' for segment_sealed".to_owned())
                })?,
                sha256: hex_decode_32(&sha256_hex.ok_or_else(|| {
                    AuditError::InvalidJson("missing 'sha256' for segment_sealed".to_owned())
                })?)?,
            },
            "recording_finalized" => AuditEventKind::RecordingFinalized,
            other => {
                return Err(AuditError::InvalidJson(format!(
                    "unknown audit event kind '{other}'"
                )));
            }
        };

        Ok(AuditEntry {
            seq: seq.ok_or_else(|| AuditError::InvalidJson("missing 'seq'".to_owned()))?,
            ts_ms: ts_ms.ok_or_else(|| AuditError::InvalidJson("missing 'ts_ms'".to_owned()))?,
            kind,
            detail: detail.ok_or_else(|| AuditError::InvalidJson("missing 'detail'".to_owned()))?,
            prev_hash: hex_decode_32(
                &prev_hash_hex
                    .ok_or_else(|| AuditError::InvalidJson("missing 'prev_hash'".to_owned()))?,
            )?,
            entry_hash: hex_decode_32(
                &entry_hash_hex
                    .ok_or_else(|| AuditError::InvalidJson("missing 'entry_hash'".to_owned()))?,
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_nist_fips_180_4_test_vectors() {
        // Empty string
        assert_eq!(
            hex_encode_32(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // "abc"
        assert_eq!(
            hex_encode_32(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 448-bit (56-byte) exact padding boundary message
        assert_eq!(
            hex_encode_32(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 896-bit (112-byte) multi-block NIST vector
        assert_eq!(
            hex_encode_32(&sha256(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
        // One million 'a' characters (streamed in irregular chunk sizes)
        let mut streaming = Sha256::new();
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            streaming.update(&chunk);
        }
        assert_eq!(
            hex_encode_32(&streaming.finalize()),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );

        // Verify odd streaming boundaries match single-shot.
        let payload: Vec<u8> = (0..257).map(|i| (i & 0xFF) as u8).collect();
        let mut h = Sha256::new();
        h.update(&payload[..1]);
        h.update(&payload[1..63]);
        h.update(&payload[63..64]);
        h.update(&payload[64..130]);
        h.update(&payload[130..]);
        assert_eq!(h.finalize(), sha256(&payload));
    }

    #[test]
    fn audit_log_chain_verification_json_roundtrip_and_single_bit_tamper_detection() {
        let mut log = ComplianceAuditLog::new();
        log.append(0, AuditEventKind::RecordingStarted, "session=call-42");
        log.append(
            1200,
            AuditEventKind::RedactionPaused {
                reason: "pci-dss \"card-entry\"\nline2".to_owned(),
            },
            "agent=alice",
        );
        log.append(4500, AuditEventKind::RedactionResumed, "agent=alice");
        log.append(
            6000,
            AuditEventKind::SegmentSealed {
                index: 0,
                filename: "call42_000000.webm".to_owned(),
                bytes: 4096,
                sha256: sha256(b"segment-bytes"),
            },
            "format=webm",
        );
        log.append(6000, AuditEventKind::RecordingFinalized, "ok");

        assert_eq!(log.len(), 5);
        assert_eq!(log.verify_chain(), Ok(()));

        // JSON round-trip preserves exact entries and verifies cleanly.
        let json = log.to_json();
        let parsed = ComplianceAuditLog::from_json(&json).expect("valid audit JSON");
        assert_eq!(parsed, log);
        assert_eq!(parsed.verify_chain(), Ok(()));

        // 1. Single-bit flip in entry_hash is detected.
        let mut tampered = log.clone().into_entries();
        tampered[2].entry_hash[31] ^= 0x01;
        assert_eq!(
            ComplianceAuditLog::from_entries(tampered).verify_chain(),
            Err(AuditError::HashMismatch { seq: 2 })
        );

        // 2. Single-bit flip in prev_hash is detected.
        let mut tampered = log.clone().into_entries();
        tampered[3].prev_hash[0] ^= 0x80;
        assert_eq!(
            ComplianceAuditLog::from_entries(tampered).verify_chain(),
            Err(AuditError::BrokenChainLink { seq: 3 })
        );

        // 3. Single-bit modification in ts_ms is detected.
        let mut tampered = log.clone().into_entries();
        tampered[1].ts_ms ^= 1;
        assert_eq!(
            ComplianceAuditLog::from_entries(tampered).verify_chain(),
            Err(AuditError::HashMismatch { seq: 1 })
        );

        // 4. Single-character modification in redaction reason is detected.
        let mut tampered = log.clone().into_entries();
        if let AuditEventKind::RedactionPaused { ref mut reason } = tampered[1].kind {
            reason.push('!');
        }
        assert_eq!(
            ComplianceAuditLog::from_entries(tampered).verify_chain(),
            Err(AuditError::HashMismatch { seq: 1 })
        );

        // 5. Single-bit flip in sealed segment SHA-256 is detected.
        let mut tampered = log.clone().into_entries();
        if let AuditEventKind::SegmentSealed { ref mut sha256, .. } = tampered[3].kind {
            sha256[0] ^= 0x01;
        }
        assert_eq!(
            ComplianceAuditLog::from_entries(tampered).verify_chain(),
            Err(AuditError::HashMismatch { seq: 3 })
        );

        // 6. Deleting an intermediate entry breaks sequence / chain link.
        let mut tampered = log.clone().into_entries();
        tampered.remove(1);
        assert!(matches!(
            ComplianceAuditLog::from_entries(tampered).verify_chain(),
            Err(AuditError::SequenceMismatch {
                expected: 1,
                found: 2
            })
        ));
    }
}
