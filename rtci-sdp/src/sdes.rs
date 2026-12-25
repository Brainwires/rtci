//! RFC 4568 Security Descriptions for Media Streams (SDES) `a=crypto:` attribute.
//!
//! Provides parsing, validation, formatting, key/salt extraction, and offer/answer
//! suite negotiation for SRTP-SDES (`a=crypto:`) attributes used by SIP telephony
//! trunks (Twilio, Telnyx, Asterisk, FreeSWITCH) and enterprise SBCs.
//!
//! # Format ([RFC 4568 §9.1](https://datatracker.ietf.org/doc/html/rfc4568#section-9.1))
//!
//! ```text
//! a=crypto:<tag> <crypto-suite> <key-params> [<session-param> ...]
//! key-params = <key-param> *( ";" <key-param> )
//! key-param  = "inline:" <base64-key-salt> [ "|" <lifetime> ] [ "|" <mki> ":" <mki-len> ]
//! ```
//!
//! Extracted [`SdesCryptoAttribute::master_key`] and [`SdesCryptoAttribute::master_salt`]
//! slices match the exact lengths required by each SRTP suite and can be passed directly
//! into `rtci-srtp` keying material.

use std::fmt;
use std::str::FromStr;

use crate::attribute::TypedAttribute;
use crate::error::{Error, Result};
use crate::grammar::{invalid, syntax};

/// SRTP crypto suites supported by RFC 4568 and RFC 7714.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SdesCryptoSuite {
    /// `AES_CM_128_HMAC_SHA1_80` (RFC 4568 §6.2.1): 16-byte master key, 14-byte master salt.
    AesCm128HmacSha1_80,
    /// `AES_CM_128_HMAC_SHA1_32` (RFC 4568 §6.2.2): 16-byte master key, 14-byte master salt.
    AesCm128HmacSha1_32,
    /// `AEAD_AES_128_GCM` (RFC 7714 §14.2): 16-byte master key, 12-byte master salt.
    AeadAes128Gcm,
    /// `AEAD_AES_256_GCM` (RFC 7714 §14.2): 32-byte master key, 12-byte master salt.
    AeadAes256Gcm,
    /// `F8_128_HMAC_SHA1_80` (RFC 4568 §6.2.3): 16-byte master key, 14-byte master salt.
    F8128HmacSha1_80,
}

impl SdesCryptoSuite {
    /// Canonical RFC 4568 / RFC 7714 suite name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AesCm128HmacSha1_80 => "AES_CM_128_HMAC_SHA1_80",
            Self::AesCm128HmacSha1_32 => "AES_CM_128_HMAC_SHA1_32",
            Self::AeadAes128Gcm => "AEAD_AES_128_GCM",
            Self::AeadAes256Gcm => "AEAD_AES_256_GCM",
            Self::F8128HmacSha1_80 => "F8_128_HMAC_SHA1_80",
        }
    }

    /// Parses a crypto-suite token.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "AES_CM_128_HMAC_SHA1_80" => Ok(Self::AesCm128HmacSha1_80),
            "AES_CM_128_HMAC_SHA1_32" => Ok(Self::AesCm128HmacSha1_32),
            "AEAD_AES_128_GCM" => Ok(Self::AeadAes128Gcm),
            "AEAD_AES_256_GCM" => Ok(Self::AeadAes256Gcm),
            "F8_128_HMAC_SHA1_80" => Ok(Self::F8128HmacSha1_80),
            _ => Err(invalid("a=crypto suite", value)),
        }
    }

    /// Required SRTP master key length in bytes.
    #[must_use]
    pub const fn master_key_len(self) -> usize {
        match self {
            Self::AesCm128HmacSha1_80
            | Self::AesCm128HmacSha1_32
            | Self::AeadAes128Gcm
            | Self::F8128HmacSha1_80 => 16,
            Self::AeadAes256Gcm => 32,
        }
    }

    /// Required SRTP master salt length in bytes.
    #[must_use]
    pub const fn master_salt_len(self) -> usize {
        match self {
            Self::AesCm128HmacSha1_80 | Self::AesCm128HmacSha1_32 | Self::F8128HmacSha1_80 => 14,
            Self::AeadAes128Gcm | Self::AeadAes256Gcm => 12,
        }
    }

    /// Total concatenated `master_key || master_salt` byte length carried inside `inline:`.
    #[must_use]
    pub const fn key_salt_len(self) -> usize {
        self.master_key_len() + self.master_salt_len()
    }
}

impl fmt::Display for SdesCryptoSuite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SdesCryptoSuite {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Optional SRTP master-key lifetime inside an `inline:` key parameter (RFC 4568 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SdesLifetime {
    /// Power-of-two notation `2^<exp>` (e.g. `2^20`, `2^31`, `2^48`).
    PowerOfTwo(u8),
    /// Explicit decimal packet count (must be non-zero).
    Exact(u64),
}

impl SdesLifetime {
    /// Parses an RFC 4568 lifetime token (`2^<digits>` or `<digits>`).
    pub fn parse(value: &str) -> Result<Self> {
        if let Some(exp_str) = value.strip_prefix("2^") {
            if exp_str.is_empty() || !exp_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err(syntax("a=crypto lifetime", value));
            }
            let exp: u8 = exp_str
                .parse()
                .map_err(|_| invalid("a=crypto lifetime exponent", value))?;
            if exp == 0 || exp > 48 {
                return Err(invalid("a=crypto lifetime exponent", value));
            }
            Ok(Self::PowerOfTwo(exp))
        } else {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(syntax("a=crypto lifetime", value));
            }
            let exact: u64 = value
                .parse()
                .map_err(|_| invalid("a=crypto lifetime", value))?;
            if exact == 0 {
                return Err(invalid("a=crypto lifetime", value));
            }
            Ok(Self::Exact(exact))
        }
    }
}

impl fmt::Display for SdesLifetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PowerOfTwo(exp) => write!(f, "2^{exp}"),
            Self::Exact(n) => write!(f, "{n}"),
        }
    }
}

/// Optional Master Key Identifier (`<mki>:<mki-len>`) inside an `inline:` key parameter
/// (RFC 4568 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SdesMki {
    /// MKI integer value.
    pub value: u64,
    /// MKI length in bytes (`1..=128` per RFC 4568 §6.1).
    pub length: u8,
}

impl SdesMki {
    /// Parses `<mki-value>:<mki-length>`.
    pub fn parse(raw: &str) -> Result<Self> {
        let Some((val_str, len_str)) = raw.split_once(':') else {
            return Err(syntax("a=crypto mki", raw));
        };
        if val_str.is_empty()
            || len_str.is_empty()
            || !val_str.bytes().all(|b| b.is_ascii_digit())
            || !len_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(syntax("a=crypto mki", raw));
        }
        let value: u64 = val_str
            .parse()
            .map_err(|_| invalid("a=crypto mki value", raw))?;
        let length: u8 = len_str
            .parse()
            .map_err(|_| invalid("a=crypto mki length", raw))?;
        if !(1..=128).contains(&length) {
            return Err(invalid("a=crypto mki length", raw));
        }
        Ok(Self { value, length })
    }
}

impl fmt::Display for SdesMki {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.value, self.length)
    }
}

/// One `inline:` keying parameter of an RFC 4568 `a=crypto:` attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SdesKeyParam {
    /// Decoded SRTP master key bytes.
    pub master_key: Vec<u8>,
    /// Decoded SRTP master salt bytes.
    pub master_salt: Vec<u8>,
    /// Optional master-key lifetime (`|<lifetime>`).
    pub lifetime: Option<SdesLifetime>,
    /// Optional MKI (`|<mki>:<len>`).
    pub mki: Option<SdesMki>,
}

impl SdesKeyParam {
    /// Constructs a validated `inline:` key parameter for `suite`.
    pub fn new(suite: SdesCryptoSuite, master_key: Vec<u8>, master_salt: Vec<u8>) -> Result<Self> {
        if master_key.len() != suite.master_key_len() {
            return Err(Error::SdpInvalidValue(format!(
                "SDES {suite} requires {}-byte master key, got {}",
                suite.master_key_len(),
                master_key.len()
            )));
        }
        if master_salt.len() != suite.master_salt_len() {
            return Err(Error::SdpInvalidValue(format!(
                "SDES {suite} requires {}-byte master salt, got {}",
                suite.master_salt_len(),
                master_salt.len()
            )));
        }
        Ok(Self {
            master_key,
            master_salt,
            lifetime: None,
            mki: None,
        })
    }

    /// Attaches an optional master-key lifetime.
    #[must_use]
    pub fn with_lifetime(mut self, lifetime: SdesLifetime) -> Self {
        self.lifetime = Some(lifetime);
        self
    }

    /// Attaches an optional MKI descriptor.
    #[must_use]
    pub fn with_mki(mut self, mki: SdesMki) -> Self {
        self.mki = Some(mki);
        self
    }

    /// Returns the concatenated `master_key || master_salt` bytes.
    #[must_use]
    pub fn key_salt_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.master_key.len() + self.master_salt.len());
        out.extend_from_slice(&self.master_key);
        out.extend_from_slice(&self.master_salt);
        out
    }

    /// Parses one `inline:<base64>[|<lifetime>][|<mki>:<len>]` token and validates key/salt
    /// lengths against `suite`.
    pub fn parse(raw: &str, suite: SdesCryptoSuite) -> Result<Self> {
        let Some(rest) = raw.strip_prefix("inline:") else {
            return Err(syntax("a=crypto key-param", raw));
        };
        let parts: Vec<&str> = rest.split('|').collect();
        if parts.is_empty() || parts.len() > 3 || parts[0].is_empty() {
            return Err(syntax("a=crypto key-param", raw));
        }

        let decoded =
            base64_decode(parts[0]).ok_or_else(|| syntax("a=crypto base64 key-salt", parts[0]))?;
        if decoded.len() != suite.key_salt_len() {
            return Err(Error::SdpInvalidValue(format!(
                "SDES {suite} expects {} key+salt bytes ({} key + {} salt), got {}",
                suite.key_salt_len(),
                suite.master_key_len(),
                suite.master_salt_len(),
                decoded.len()
            )));
        }

        let (lifetime, mki) = match parts.as_slice() {
            [_] => (None, None),
            [_, second] => {
                if second.contains(':') {
                    (None, Some(SdesMki::parse(second)?))
                } else {
                    (Some(SdesLifetime::parse(second)?), None)
                }
            }
            [_, second, third] => (
                Some(SdesLifetime::parse(second)?),
                Some(SdesMki::parse(third)?),
            ),
            _ => unreachable!(),
        };

        let key_len = suite.master_key_len();
        Ok(Self {
            master_key: decoded[..key_len].to_vec(),
            master_salt: decoded[key_len..].to_vec(),
            lifetime,
            mki,
        })
    }
}

impl fmt::Display for SdesKeyParam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let encoded = base64_encode(&self.key_salt_bytes());
        write!(f, "inline:{encoded}")?;
        if let Some(lifetime) = self.lifetime {
            write!(f, "|{lifetime}")?;
        }
        if let Some(mki) = self.mki {
            write!(f, "|{mki}")?;
        }
        Ok(())
    }
}

/// FEC ordering for RFC 4568 `FEC_ORDER=` session parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SdesFecOrder {
    /// `FEC_SRTP`: FEC is applied before SRTP encryption.
    FecSrtp,
    /// `SRTP_FEC`: SRTP encryption is applied before FEC.
    SrtpFec,
}

impl SdesFecOrder {
    /// Canonical RFC 4568 string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FecSrtp => "FEC_SRTP",
            Self::SrtpFec => "SRTP_FEC",
        }
    }
}

impl fmt::Display for SdesFecOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// SRTP session parameters defined by RFC 4568 §6.3.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SdesSessionParam {
    /// `KDR=<n>` where `n` is `0..=24` (`0` disables key derivation; `1..=24` sets rate `2^n`).
    Kdr(u8),
    /// `UNENCRYPTED_SRTP`: SRTP payloads are not encrypted.
    UnencryptedSrtp,
    /// `UNENCRYPTED_SRTCP`: SRTCP payloads are not encrypted.
    UnencryptedSrtcp,
    /// `UNAUTHENTICATED_SRTP`: SRTP packets are not authenticated.
    UnauthenticatedSrtp,
    /// `FEC_ORDER=FEC_SRTP` or `FEC_ORDER=SRTP_FEC`.
    FecOrder(SdesFecOrder),
    /// `WSH=<n>`: replay window size hint (minimum `64` per RFC 4568 §6.3).
    Wsh(u32),
    /// `FEC_KEY=<key-param>`: separate FEC stream keying material.
    FecKey(SdesKeyParam),
}

impl SdesSessionParam {
    /// Parses one RFC 4568 SRTP session parameter token.
    pub fn parse(raw: &str, suite: SdesCryptoSuite) -> Result<Self> {
        if raw == "UNENCRYPTED_SRTP" {
            return Ok(Self::UnencryptedSrtp);
        }
        if raw == "UNENCRYPTED_SRTCP" {
            return Ok(Self::UnencryptedSrtcp);
        }
        if raw == "UNAUTHENTICATED_SRTP" {
            return Ok(Self::UnauthenticatedSrtp);
        }
        if let Some(val) = raw.strip_prefix("KDR=") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(syntax("a=crypto KDR", raw));
            }
            let n: u8 = val.parse().map_err(|_| invalid("a=crypto KDR", raw))?;
            if n > 24 {
                return Err(invalid("a=crypto KDR", raw));
            }
            return Ok(Self::Kdr(n));
        }
        if let Some(val) = raw.strip_prefix("FEC_ORDER=") {
            return match val {
                "FEC_SRTP" => Ok(Self::FecOrder(SdesFecOrder::FecSrtp)),
                "SRTP_FEC" => Ok(Self::FecOrder(SdesFecOrder::SrtpFec)),
                _ => Err(invalid("a=crypto FEC_ORDER", raw)),
            };
        }
        if let Some(val) = raw.strip_prefix("WSH=") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(syntax("a=crypto WSH", raw));
            }
            let wsh: u32 = val.parse().map_err(|_| invalid("a=crypto WSH", raw))?;
            if wsh < 64 {
                return Err(invalid("a=crypto WSH (must be >= 64)", raw));
            }
            return Ok(Self::Wsh(wsh));
        }
        if let Some(val) = raw.strip_prefix("FEC_KEY=") {
            return Ok(Self::FecKey(SdesKeyParam::parse(val, suite)?));
        }
        Err(invalid("a=crypto session-param", raw))
    }
}

impl fmt::Display for SdesSessionParam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kdr(n) => write!(f, "KDR={n}"),
            Self::UnencryptedSrtp => f.write_str("UNENCRYPTED_SRTP"),
            Self::UnencryptedSrtcp => f.write_str("UNENCRYPTED_SRTCP"),
            Self::UnauthenticatedSrtp => f.write_str("UNAUTHENTICATED_SRTP"),
            Self::FecOrder(order) => write!(f, "FEC_ORDER={order}"),
            Self::Wsh(n) => write!(f, "WSH={n}"),
            Self::FecKey(kp) => write!(f, "FEC_KEY={kp}"),
        }
    }
}

/// Parsed RFC 4568 `a=crypto:` attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SdesCryptoAttribute {
    /// Positive decimal tag identifying this crypto offer (`1..=999_999_999`, or `0` if sent
    /// by a peer adhering strictly to `1*9DIGIT`).
    pub tag: u32,
    /// Negotiated or offered SRTP crypto suite.
    pub suite: SdesCryptoSuite,
    /// One or more `inline:` key parameters (at least one is always present).
    pub key_params: Vec<SdesKeyParam>,
    /// Optional SRTP session parameters (`KDR=`, `UNENCRYPTED_SRTP`, `WSH=`, etc.).
    pub session_params: Vec<SdesSessionParam>,
}

impl SdesCryptoAttribute {
    /// Constructs a new `a=crypto:` attribute with a single `inline:` key parameter.
    pub fn new(
        tag: u32,
        suite: SdesCryptoSuite,
        master_key: Vec<u8>,
        master_salt: Vec<u8>,
    ) -> Result<Self> {
        if tag > 999_999_999 {
            return Err(Error::SdpInvalidValue(format!(
                "SDES crypto tag {tag} exceeds 9 digits"
            )));
        }
        let key_param = SdesKeyParam::new(suite, master_key, master_salt)?;
        Ok(Self {
            tag,
            suite,
            key_params: vec![key_param],
            session_params: Vec::new(),
        })
    }

    /// Appends a session parameter to this attribute.
    #[must_use]
    pub fn with_session_param(mut self, param: SdesSessionParam) -> Self {
        self.session_params.push(param);
        self
    }

    /// Builds a matching SDES answer attribute preserving `self.tag`, `self.suite`, and
    /// `self.session_params`, substituting the answerer's own local SRTP master key and salt.
    pub fn answer_with_key(
        &self,
        local_master_key: Vec<u8>,
        local_master_salt: Vec<u8>,
    ) -> Result<Self> {
        let mut kp = SdesKeyParam::new(self.suite, local_master_key, local_master_salt)?;
        if let Some(first) = self.key_params.first() {
            kp.lifetime = first.lifetime;
            kp.mki = first.mki;
        }
        Ok(Self {
            tag: self.tag,
            suite: self.suite,
            key_params: vec![kp],
            session_params: self.session_params.clone(),
        })
    }

    /// Returns the primary `inline:` master key bytes.
    #[must_use]
    pub fn master_key(&self) -> &[u8] {
        self.key_params
            .first()
            .map_or(&[], |kp| kp.master_key.as_slice())
    }

    /// Returns the primary `inline:` master salt bytes.
    #[must_use]
    pub fn master_salt(&self) -> &[u8] {
        self.key_params
            .first()
            .map_or(&[], |kp| kp.master_salt.as_slice())
    }

    /// Parses either a bare `a=crypto:` value or a full `a=crypto:<value>` line.
    pub fn parse_line(input: &str) -> Result<Self> {
        let value = input.strip_prefix("a=crypto:").unwrap_or(input);
        <Self as TypedAttribute>::parse(value)
    }

    /// Formats as a complete SDP attribute line (`a=crypto:...`).
    #[must_use]
    pub fn to_sdp_line(&self) -> String {
        format!("a=crypto:{self}")
    }
}

impl crate::attribute::sealed::Sealed for SdesCryptoAttribute {}

impl TypedAttribute for SdesCryptoAttribute {
    const NAME: &'static str = "crypto";

    fn parse(value: &str) -> Result<Self> {
        let tokens: Vec<&str> = value.split(' ').collect();
        if tokens.len() < 3 || tokens.iter().any(|t| t.is_empty()) {
            return Err(syntax("a=crypto", value));
        }

        let tag_str = tokens[0];
        if tag_str.len() > 9 || !tag_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(syntax("a=crypto tag", tag_str));
        }
        let tag: u32 = tag_str
            .parse()
            .map_err(|_| invalid("a=crypto tag", tag_str))?;

        let suite = SdesCryptoSuite::parse(tokens[1])?;

        let mut key_params = Vec::new();
        for kp_raw in tokens[2].split(';') {
            key_params.push(SdesKeyParam::parse(kp_raw, suite)?);
        }
        if key_params.is_empty() {
            return Err(syntax("a=crypto key-params", value));
        }

        let mut session_params = Vec::with_capacity(tokens.len().saturating_sub(3));
        for &sp_raw in &tokens[3..] {
            session_params.push(SdesSessionParam::parse(sp_raw, suite)?);
        }

        Ok(Self {
            tag,
            suite,
            key_params,
            session_params,
        })
    }
}

impl fmt::Display for SdesCryptoAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} ", self.tag, self.suite)?;
        for (i, kp) in self.key_params.iter().enumerate() {
            if i > 0 {
                f.write_str(";")?;
            }
            write!(f, "{kp}")?;
        }
        for sp in &self.session_params {
            write!(f, " {sp}")?;
        }
        Ok(())
    }
}

impl FromStr for SdesCryptoAttribute {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse_line(s)
    }
}

/// Selects the highest-priority compatible [`SdesCryptoAttribute`] from `offered` according
/// to the local preference order in `preferred` (RFC 4568 §5.1.2).
///
/// Returns a clone of the selected remote offer (preserving its `tag`, `suite`, remote key/salt,
/// and session parameters). The answerer uses the returned attribute's `master_key()` and
/// `master_salt()` to decrypt inbound SRTP, and calls [`SdesCryptoAttribute::answer_with_key`]
/// to construct the matching outbound SDP answer line with its own fresh local key/salt.
#[must_use]
pub fn negotiate_sdes(
    offered: &[SdesCryptoAttribute],
    preferred: &[SdesCryptoSuite],
) -> Option<SdesCryptoAttribute> {
    for &wanted in preferred {
        if let Some(matched) = offered.iter().find(|attr| attr.suite == wanted) {
            return Some(matched.clone());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Pure-Rust RFC 4648 Base64 codec (zero external dependencies)
// ---------------------------------------------------------------------------

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `bytes` into standard RFC 4648 base64 with `=` padding.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decodes standard RFC 4648 base64 (accepting optional trailing `=` padding, as RFC 4568
/// implementations may omit or include `=`). Rejects invalid characters or trailing garbage.
pub(crate) fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let raw = input.as_bytes();
    if raw.is_empty() {
        return None;
    }

    // Count trailing '=' padding (at most 2) and ensure '=' never appears earlier.
    let stripped = match raw.iter().position(|&b| b == b'=') {
        Some(pad_pos) => {
            if !raw.len().is_multiple_of(4) {
                return None;
            }
            let pad_len = raw.len() - pad_pos;
            if pad_len > 2 || !raw[pad_pos..].iter().all(|&b| b == b'=') {
                return None;
            }
            &raw[..pad_pos]
        }
        None => raw,
    };

    if stripped.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity((stripped.len() * 3) / 4);
    let (chunks, rem) = stripped.as_chunks::<4>();
    for chunk in chunks {
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        let v2 = b64_val(chunk[2])?;
        let v3 = b64_val(chunk[3])?;
        let triple =
            (u32::from(v0) << 18) | (u32::from(v1) << 12) | (u32::from(v2) << 6) | u32::from(v3);
        out.push(((triple >> 16) & 0xFF) as u8);
        out.push(((triple >> 8) & 0xFF) as u8);
        out.push((triple & 0xFF) as u8);
    }

    match rem.len() {
        0 => {}
        2 => {
            let v0 = b64_val(rem[0])?;
            let v1 = b64_val(rem[1])?;
            if (v1 & 0x0F) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
        }
        3 => {
            let v0 = b64_val(rem[0])?;
            let v1 = b64_val(rem[1])?;
            let v2 = b64_val(rem[2])?;
            if (v2 & 0x03) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        }
        _ => return None,
    }

    Some(out)
}

#[inline]
const fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::description::media::MediaDescription;
    use crate::description::session::SessionDescription;

    #[test]
    fn parse_and_format_all_suites_and_session_params() {
        let suites = [
            SdesCryptoSuite::AesCm128HmacSha1_80,
            SdesCryptoSuite::AesCm128HmacSha1_32,
            SdesCryptoSuite::AeadAes128Gcm,
            SdesCryptoSuite::AeadAes256Gcm,
            SdesCryptoSuite::F8128HmacSha1_80,
        ];

        for (idx, suite) in suites.into_iter().enumerate() {
            let key: Vec<u8> = (0..suite.master_key_len())
                .map(|i| ((idx * 31 + i * 7 + 1) & 0xFF) as u8)
                .collect();
            let salt: Vec<u8> = (0..suite.master_salt_len())
                .map(|i| ((idx * 17 + i * 13 + 3) & 0xFF) as u8)
                .collect();

            let mut attr =
                SdesCryptoAttribute::new((idx + 1) as u32, suite, key.clone(), salt.clone())
                    .expect("valid SDES crypto");
            attr.key_params[0] = attr.key_params[0]
                .clone()
                .with_lifetime(SdesLifetime::PowerOfTwo(31))
                .with_mki(SdesMki {
                    value: 1,
                    length: 4,
                });
            attr = attr
                .with_session_param(SdesSessionParam::Kdr(16))
                .with_session_param(SdesSessionParam::UnencryptedSrtcp)
                .with_session_param(SdesSessionParam::FecOrder(SdesFecOrder::FecSrtp))
                .with_session_param(SdesSessionParam::Wsh(128));

            let formatted = attr.to_string();
            let parsed = SdesCryptoAttribute::parse(&formatted).expect("round-trip parse");
            assert_eq!(parsed, attr);
            assert_eq!(parsed.master_key(), key.as_slice());
            assert_eq!(parsed.master_salt(), salt.as_slice());

            let line = attr.to_sdp_line();
            assert!(line.starts_with("a=crypto:"));
            assert_eq!(SdesCryptoAttribute::parse_line(&line).unwrap(), attr);
        }
    }

    #[test]
    fn parse_rfc4568_example_vectors() {
        // RFC 4568 Section 6.5 canonical example (30 bytes = 40 base64 chars).
        let line = "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:WVNfX19zZW1jdGwgKCkgewkyMjA7fQp9CnVubGVz|2^20|1:4";
        let attr = SdesCryptoAttribute::parse_line(line).expect("RFC 4568 example");
        assert_eq!(attr.tag, 1);
        assert_eq!(attr.suite, SdesCryptoSuite::AesCm128HmacSha1_80);
        assert_eq!(attr.master_key().len(), 16);
        assert_eq!(attr.master_salt().len(), 14);
        assert_eq!(
            attr.key_params[0].lifetime,
            Some(SdesLifetime::PowerOfTwo(20))
        );
        assert_eq!(
            attr.key_params[0].mki,
            Some(SdesMki {
                value: 1,
                length: 4
            })
        );

        // Unpadded base64 for 28-byte AEAD_AES_128_GCM key+salt (38 chars without '==').
        let gcm_bytes = [0x42u8; 28];
        let unpadded = base64_encode(&gcm_bytes).trim_end_matches('=').to_owned();
        let gcm_line = format!(
            "2 AEAD_AES_128_GCM inline:{unpadded}|1:2 UNENCRYPTED_SRTP UNAUTHENTICATED_SRTP FEC_ORDER=SRTP_FEC"
        );
        let gcm = SdesCryptoAttribute::parse(&gcm_line).expect("unpadded GCM");
        assert_eq!(gcm.suite, SdesCryptoSuite::AeadAes128Gcm);
        assert_eq!(gcm.master_key(), &[0x42u8; 16]);
        assert_eq!(gcm.master_salt(), &[0x42u8; 12]);
        assert_eq!(gcm.key_params[0].lifetime, None);
        assert_eq!(
            gcm.key_params[0].mki,
            Some(SdesMki {
                value: 1,
                length: 2
            })
        );
        assert_eq!(
            gcm.session_params,
            vec![
                SdesSessionParam::UnencryptedSrtp,
                SdesSessionParam::UnauthenticatedSrtp,
                SdesSessionParam::FecOrder(SdesFecOrder::SrtpFec),
            ]
        );
    }

    #[test]
    fn rejects_invalid_key_lengths_and_malformed_params() {
        // 28 bytes passed to AES_CM_128_HMAC_SHA1_80 (which needs 30 bytes).
        let short_b64 = base64_encode(&[1u8; 28]);
        assert!(
            SdesCryptoAttribute::parse(&format!("1 AES_CM_128_HMAC_SHA1_80 inline:{short_b64}"))
                .is_err()
        );

        // 30 bytes passed to AEAD_AES_256_GCM (which needs 44 bytes).
        let wrong_gcm = base64_encode(&[2u8; 30]);
        assert!(
            SdesCryptoAttribute::parse(&format!("1 AEAD_AES_256_GCM inline:{wrong_gcm}")).is_err()
        );

        // WSH < 64 is invalid per RFC 4568 §6.3.
        let valid_b64 = base64_encode(&[3u8; 30]);
        assert!(
            SdesCryptoAttribute::parse(&format!(
                "1 AES_CM_128_HMAC_SHA1_80 inline:{valid_b64} WSH=32"
            ))
            .is_err()
        );

        // KDR > 24 is invalid.
        assert!(
            SdesCryptoAttribute::parse(&format!(
                "1 AES_CM_128_HMAC_SHA1_80 inline:{valid_b64} KDR=25"
            ))
            .is_err()
        );

        // MKI length 0 or > 128 is invalid.
        assert!(
            SdesCryptoAttribute::parse(&format!(
                "1 AES_CM_128_HMAC_SHA1_80 inline:{valid_b64}|1:0"
            ))
            .is_err()
        );
        assert!(
            SdesCryptoAttribute::parse(&format!(
                "1 AES_CM_128_HMAC_SHA1_80 inline:{valid_b64}|1:129"
            ))
            .is_err()
        );

        // Unknown suite.
        assert!(
            SdesCryptoAttribute::parse(&format!("1 AES_UNKNOWN_SUITE inline:{valid_b64}")).is_err()
        );
    }

    #[test]
    fn negotiate_sdes_and_media_description_helpers() {
        let offer_sha80 = SdesCryptoAttribute::new(
            1,
            SdesCryptoSuite::AesCm128HmacSha1_80,
            vec![0x11; 16],
            vec![0x22; 14],
        )
        .unwrap();
        let offer_gcm256 = SdesCryptoAttribute::new(
            2,
            SdesCryptoSuite::AeadAes256Gcm,
            vec![0x33; 32],
            vec![0x44; 12],
        )
        .unwrap();
        let offer_sha32 = SdesCryptoAttribute::new(
            3,
            SdesCryptoSuite::AesCm128HmacSha1_32,
            vec![0x55; 16],
            vec![0x66; 14],
        )
        .unwrap();

        let media = MediaDescription::new_jsep_media_description("audio".to_owned(), vec![])
            .with_codec(0, "PCMU".to_owned(), 8_000, 0, String::new())
            .with_sdes_crypto(&offer_sha80)
            .with_sdes_crypto(&offer_gcm256)
            .with_sdes_crypto(&offer_sha32);

        let parsed_attrs = media.sdes_crypto_attributes().expect("parse sdes attrs");
        assert_eq!(parsed_attrs.len(), 3);

        // Prefer AEAD_AES_256_GCM over AES_CM_128_HMAC_SHA1_80.
        let selected = negotiate_sdes(
            &parsed_attrs,
            &[
                SdesCryptoSuite::AeadAes256Gcm,
                SdesCryptoSuite::AeadAes128Gcm,
                SdesCryptoSuite::AesCm128HmacSha1_80,
            ],
        )
        .expect("should select AEAD_AES_256_GCM");
        assert_eq!(selected.tag, 2);
        assert_eq!(selected.suite, SdesCryptoSuite::AeadAes256Gcm);
        assert_eq!(selected.master_key(), &[0x33; 32]);
        assert_eq!(selected.master_salt(), &[0x44; 12]);

        let answer = selected
            .answer_with_key(vec![0xAA; 32], vec![0xBB; 12])
            .expect("answer key");
        assert_eq!(answer.tag, 2);
        assert_eq!(answer.suite, SdesCryptoSuite::AeadAes256Gcm);
        assert_eq!(answer.master_key(), &[0xAA; 32]);

        // No overlap returns None.
        assert_eq!(
            negotiate_sdes(&parsed_attrs, &[SdesCryptoSuite::F8128HmacSha1_80]),
            None
        );

        // Validate full SDP document containing `a=crypto:` passes `SessionDescription::validate()`.
        let mut sdp: SessionDescription = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n"
            .parse()
            .expect("base SDP");
        sdp.media_descriptions.push(media);
        let raw = sdp.marshal();
        let reparsed: SessionDescription = raw.parse().expect("reparse SDP");
        reparsed.validate().expect("SDP with a=crypto validates");
        assert_eq!(
            reparsed.media_descriptions[0]
                .sdes_crypto_attributes()
                .unwrap(),
            parsed_attrs
        );
    }
}
