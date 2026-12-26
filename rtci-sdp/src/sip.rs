//! Sans-I/O RFC 3261 SIP/2.0 telephony signaling codec, Digest auth, and transaction state
//! machines.
//!
//! Designed for zero-dependency SIP trunking (Twilio, Telnyx, Asterisk, FreeSWITCH) bridged
//! directly with [`SessionDescription`] and RFC 4568 [`crate::sdes::SdesCryptoAttribute`]:
//!
//! - **Message codec**: [`SipMessage`], [`SipRequest`], [`SipResponse`], [`SipMethod`],
//!   [`SipUri`], [`SipVia`], [`SipCSeq`], [`SipCallId`], [`SipNameAddr`] with compact header
//!   normalization and `application/sdp` body helpers.
//! - **Digest authentication (RFC 2617 / RFC 7616)**: [`SipDigestChallenge`] and
//!   [`SipDigestAuth`] with pure-Rust MD5 and SHA-256 (zero external crypto crates).
//! - **Call session state machine**: [`SipCallSession`] managing UAC outbound and UAS inbound
//!   `INVITE` → `100 Trying` → `180 Ringing` → `200 OK` (with SDP/SRTP-SDES) → `ACK` → `BYE`,
//!   automatic `401`/`407` Digest retries, and `REFER` blind transfer.
//! - **Registration client**: [`SipRegisterClient`] driving deterministic-time `REGISTER`
//!   challenges, refreshes, and de-registration without ambient clock reads.

use std::fmt;
use std::io::Cursor;
use std::str::FromStr;

use thiserror::Error;

use crate::description::session::SessionDescription;

/// Errors returned by SIP message parsing, Digest authentication, and call/register state
/// machines.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SipError {
    /// Wire bytes are not valid UTF-8 in the SIP header section.
    #[error("SIP headers are not valid UTF-8")]
    InvalidUtf8,
    /// Malformed SIP start-line, header, URI, or parameter syntax.
    #[error("malformed SIP syntax ({context}): {detail}")]
    Syntax {
        /// Grammar element being parsed.
        context: &'static str,
        /// Explanation or offending slice.
        detail: String,
    },
    /// Required SIP header was absent from a message.
    #[error("missing required SIP header `{0}`")]
    MissingHeader(&'static str),
    /// Unknown or unsupported SIP method token.
    #[error("unsupported SIP method `{0}`")]
    UnsupportedMethod(String),
    /// Operation is invalid in the current SIP session state.
    #[error("invalid SIP state transition: {0}")]
    InvalidState(String),
    /// Embedded `application/sdp` body failed to parse.
    #[error("invalid SDP body: {0}")]
    InvalidSdp(String),
}

/// Supported RFC 3261 / RFC 3515 / RFC 2976 / RFC 3311 / RFC 6665 SIP request methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SipMethod {
    /// `INVITE` (RFC 3261): initiate or modify a media session.
    Invite,
    /// `ACK` (RFC 3261): confirm receipt of a final response to `INVITE`.
    Ack,
    /// `BYE` (RFC 3261): terminate an established dialog.
    Bye,
    /// `CANCEL` (RFC 3261): cancel a pending `INVITE` transaction.
    Cancel,
    /// `REGISTER` (RFC 3261): bind an address-of-record to a contact URI.
    Register,
    /// `OPTIONS` (RFC 3261): query capabilities or keep-alive ping.
    Options,
    /// `REFER` (RFC 3515): request blind or attended call transfer.
    Refer,
    /// `INFO` (RFC 6086): carry mid-dialog application signaling (e.g. DTMF).
    Info,
    /// `UPDATE` (RFC 3311): update session parameters before final response.
    Update,
    /// `NOTIFY` (RFC 6665): deliver event-package notifications (e.g. `refer` sipfrag).
    Notify,
}

impl SipMethod {
    /// Canonical uppercase SIP method token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invite => "INVITE",
            Self::Ack => "ACK",
            Self::Bye => "BYE",
            Self::Cancel => "CANCEL",
            Self::Register => "REGISTER",
            Self::Options => "OPTIONS",
            Self::Refer => "REFER",
            Self::Info => "INFO",
            Self::Update => "UPDATE",
            Self::Notify => "NOTIFY",
        }
    }

    /// Parses an uppercase SIP method token.
    pub fn parse(token: &str) -> Result<Self, SipError> {
        match token {
            "INVITE" => Ok(Self::Invite),
            "ACK" => Ok(Self::Ack),
            "BYE" => Ok(Self::Bye),
            "CANCEL" => Ok(Self::Cancel),
            "REGISTER" => Ok(Self::Register),
            "OPTIONS" => Ok(Self::Options),
            "REFER" => Ok(Self::Refer),
            "INFO" => Ok(Self::Info),
            "UPDATE" => Ok(Self::Update),
            "NOTIFY" => Ok(Self::Notify),
            other => Err(SipError::UnsupportedMethod(other.to_owned())),
        }
    }
}

impl fmt::Display for SipMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SipMethod {
    type Err = SipError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Parsed RFC 3261 §19.1 `sip:` or `sips:` URI.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SipUri {
    /// Scheme (`"sip"` or `"sips"`).
    pub scheme: String,
    /// Optional userinfo part before `@`.
    pub user: Option<String>,
    /// Hostname, IPv4 literal, or bracketed IPv6 literal.
    pub host: String,
    /// Optional explicit port number.
    pub port: Option<u16>,
    /// Semicolon-delimited URI parameters (`;transport=tls`, `;lr`, etc.).
    pub params: Vec<(String, Option<String>)>,
    /// Optional `?`-prefixed URI headers (`?Replaces=...`).
    pub headers: Vec<(String, String)>,
}

impl SipUri {
    /// Creates a `sip:` URI with optional user, host, and optional port.
    #[must_use]
    pub fn new(
        user: Option<impl Into<String>>,
        host: impl Into<String>,
        port: Option<u16>,
    ) -> Self {
        Self {
            scheme: "sip".to_owned(),
            user: user.map(Into::into),
            host: host.into(),
            port,
            params: Vec::new(),
            headers: Vec::new(),
        }
    }

    /// Creates a `sips:` URI with optional user, host, and optional port.
    #[must_use]
    pub fn new_sips(
        user: Option<impl Into<String>>,
        host: impl Into<String>,
        port: Option<u16>,
    ) -> Self {
        Self {
            scheme: "sips".to_owned(),
            user: user.map(Into::into),
            host: host.into(),
            port,
            params: Vec::new(),
            headers: Vec::new(),
        }
    }

    /// Appends a URI parameter (`;key=value` or `;key`).
    #[must_use]
    pub fn with_param(mut self, key: impl Into<String>, value: Option<impl Into<String>>) -> Self {
        self.params.push((key.into(), value.map(Into::into)));
        self
    }

    /// Parses a `sip:` or `sips:` URI.
    pub fn parse(raw: &str) -> Result<Self, SipError> {
        let s = raw.trim();
        let (scheme, rest) = if let Some(r) = s.strip_prefix("sips:") {
            ("sips", r)
        } else if let Some(r) = s.strip_prefix("sip:") {
            ("sip", r)
        } else {
            return Err(SipError::Syntax {
                context: "SipUri",
                detail: format!("expected sip: or sips: scheme in `{raw}`"),
            });
        };

        let (before_hdrs, hdrs_part) = match rest.split_once('?') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        };

        let mut semi_parts = before_hdrs.split(';');
        let authority = semi_parts.next().unwrap_or("");
        if authority.is_empty() {
            return Err(SipError::Syntax {
                context: "SipUri",
                detail: format!("missing host in `{raw}`"),
            });
        }

        let (user, hostport) = match authority.split_once('@') {
            Some((u, hp)) => {
                if u.is_empty() || hp.is_empty() {
                    return Err(SipError::Syntax {
                        context: "SipUri",
                        detail: format!("empty user or host in `{raw}`"),
                    });
                }
                (Some(u.to_owned()), hp)
            }
            None => (None, authority),
        };

        let (host, port) = parse_host_port(hostport, "SipUri")?;

        let mut params = Vec::new();
        for p in semi_parts {
            if p.is_empty() {
                continue;
            }
            match p.split_once('=') {
                Some((k, v)) => params.push((k.trim().to_owned(), Some(v.trim().to_owned()))),
                None => params.push((p.trim().to_owned(), None)),
            }
        }

        let mut headers = Vec::new();
        if let Some(hp) = hdrs_part {
            for h in hp.split('&') {
                if let Some((k, v)) = h.split_once('=') {
                    headers.push((k.to_owned(), v.to_owned()));
                }
            }
        }

        Ok(Self {
            scheme: scheme.to_owned(),
            user,
            host,
            port,
            params,
            headers,
        })
    }
}

impl fmt::Display for SipUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if let Some(ref user) = self.user {
            write!(f, "{user}@")?;
        }
        f.write_str(&self.host)?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        for (k, v) in &self.params {
            write!(f, ";{k}")?;
            if let Some(val) = v {
                write!(f, "={val}")?;
            }
        }
        for (i, (k, v)) in self.headers.iter().enumerate() {
            write!(f, "{}{k}={v}", if i == 0 { '?' } else { '&' })?;
        }
        Ok(())
    }
}

impl FromStr for SipUri {
    type Err = SipError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn parse_host_port(
    hostport: &str,
    context: &'static str,
) -> Result<(String, Option<u16>), SipError> {
    if hostport.starts_with('[') {
        let Some(end) = hostport.find(']') else {
            return Err(SipError::Syntax {
                context,
                detail: format!("unclosed IPv6 bracket in `{hostport}`"),
            });
        };
        let host = hostport[..=end].to_owned();
        let tail = &hostport[end + 1..];
        if tail.is_empty() {
            Ok((host, None))
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let port = port_str.parse::<u16>().map_err(|_| SipError::Syntax {
                context,
                detail: format!("invalid port `{port_str}`"),
            })?;
            Ok((host, Some(port)))
        } else {
            Err(SipError::Syntax {
                context,
                detail: format!("unexpected trailing hostport `{tail}`"),
            })
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        if h.is_empty() {
            return Err(SipError::Syntax {
                context,
                detail: format!("empty host in `{hostport}`"),
            });
        }
        let port = p.parse::<u16>().map_err(|_| SipError::Syntax {
            context,
            detail: format!("invalid port `{p}`"),
        })?;
        Ok((h.to_owned(), Some(port)))
    } else {
        if hostport.is_empty() {
            return Err(SipError::Syntax {
                context,
                detail: "empty host".to_owned(),
            });
        }
        Ok((hostport.to_owned(), None))
    }
}

/// Parsed RFC 3261 `Via` header value (`SIP/2.0/<transport> <host>[:<port>];branch=...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SipVia {
    /// Transport token (e.g. `"UDP"`, `"TCP"`, `"TLS"`, `"WSS"`).
    pub transport: String,
    /// Sent-by host.
    pub host: String,
    /// Optional sent-by port.
    pub port: Option<u16>,
    /// Transaction branch parameter (RFC 3261 magic cookie `z9hG4bK...`).
    pub branch: Option<String>,
    /// Additional Via parameters (`rport`, `received=...`, `maddr=...`).
    pub params: Vec<(String, Option<String>)>,
}

impl SipVia {
    /// Constructs a `Via` header value with an RFC 3261 branch parameter.
    #[must_use]
    pub fn new(
        transport: impl Into<String>,
        host: impl Into<String>,
        port: Option<u16>,
        branch: impl Into<String>,
    ) -> Self {
        Self {
            transport: transport.into(),
            host: host.into(),
            port,
            branch: Some(branch.into()),
            params: Vec::new(),
        }
    }

    /// Parses a `Via` header value.
    pub fn parse(raw: &str) -> Result<Self, SipError> {
        let s = raw.trim();
        let Some((proto, rest)) = s.split_once(char::is_whitespace) else {
            return Err(SipError::Syntax {
                context: "Via",
                detail: format!("missing sent-by in `{raw}`"),
            });
        };
        let proto_parts: Vec<&str> = proto.split('/').collect();
        if proto_parts.len() != 3 || !proto_parts[0].eq_ignore_ascii_case("SIP") {
            return Err(SipError::Syntax {
                context: "Via",
                detail: format!("invalid sent-protocol `{proto}`"),
            });
        }
        let transport = proto_parts[2].to_ascii_uppercase();
        let mut semi_parts = rest.trim().split(';');
        let sent_by = semi_parts.next().unwrap_or("").trim();
        let (host, port) = parse_host_port(sent_by, "Via")?;

        let mut branch = None;
        let mut params = Vec::new();
        for p in semi_parts {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            match p.split_once('=') {
                Some((k, v)) if k.trim().eq_ignore_ascii_case("branch") => {
                    branch = Some(v.trim().to_owned());
                }
                Some((k, v)) => params.push((k.trim().to_owned(), Some(v.trim().to_owned()))),
                None => params.push((p.to_owned(), None)),
            }
        }

        Ok(Self {
            transport,
            host,
            port,
            branch,
            params,
        })
    }
}

impl fmt::Display for SipVia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SIP/2.0/{} {}", self.transport, self.host)?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        if let Some(ref branch) = self.branch {
            write!(f, ";branch={branch}")?;
        }
        for (k, v) in &self.params {
            write!(f, ";{k}")?;
            if let Some(val) = v {
                write!(f, "={val}")?;
            }
        }
        Ok(())
    }
}

/// Parsed RFC 3261 `CSeq` header value (`<seq> <method>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SipCSeq {
    /// 32-bit unsigned command sequence number.
    pub seq: u32,
    /// SIP method associated with this sequence number.
    pub method: SipMethod,
}

impl SipCSeq {
    /// Parses a `CSeq` header value.
    pub fn parse(raw: &str) -> Result<Self, SipError> {
        let mut parts = raw.split_whitespace();
        let seq_str = parts.next().ok_or_else(|| SipError::Syntax {
            context: "CSeq",
            detail: "missing sequence number".to_owned(),
        })?;
        let method_str = parts.next().ok_or_else(|| SipError::Syntax {
            context: "CSeq",
            detail: "missing method".to_owned(),
        })?;
        if parts.next().is_some() {
            return Err(SipError::Syntax {
                context: "CSeq",
                detail: format!("unexpected trailing tokens in `{raw}`"),
            });
        }
        let seq = seq_str.parse::<u32>().map_err(|_| SipError::Syntax {
            context: "CSeq",
            detail: format!("invalid sequence number `{seq_str}`"),
        })?;
        let method = SipMethod::parse(method_str)?;
        Ok(Self { seq, method })
    }
}

impl fmt::Display for SipCSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.seq, self.method)
    }
}

/// RFC 3261 `Call-ID` header value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SipCallId(pub String);

impl SipCallId {
    /// Returns the Call-ID string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SipCallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Parsed `From`, `To`, `Contact`, or `Refer-To` name-addr / addr-spec with header parameters
/// (such as `;tag=...` or `;expires=...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SipNameAddr {
    /// Optional display name (unquoted).
    pub display_name: Option<String>,
    /// Enclosed [`SipUri`].
    pub uri: SipUri,
    /// Header parameters following `>` (e.g. `("tag", Some("abc123"))`).
    pub params: Vec<(String, Option<String>)>,
}

impl SipNameAddr {
    /// Creates a `SipNameAddr` wrapping `uri`.
    #[must_use]
    pub fn new(uri: SipUri) -> Self {
        Self {
            display_name: None,
            uri,
            params: Vec::new(),
        }
    }

    /// Sets the optional display name.
    #[must_use]
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Sets or replaces the `;tag=` parameter.
    #[must_use]
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        let tag_str = tag.into();
        if let Some((_, v)) = self
            .params
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case("tag"))
        {
            *v = Some(tag_str);
        } else {
            self.params.push(("tag".to_owned(), Some(tag_str)));
        }
        self
    }

    /// Returns the value of the `;tag=` parameter, if present.
    #[must_use]
    pub fn tag(&self) -> Option<&str> {
        self.param("tag")
    }

    /// Returns the value of a case-insensitive header parameter, if present.
    #[must_use]
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .and_then(|(_, v)| v.as_deref())
    }

    /// Parses a `From`, `To`, `Contact`, or `Refer-To` header value.
    pub fn parse(raw: &str) -> Result<Self, SipError> {
        let s = raw.trim();
        let (display_name, uri_str, params_str) = if let Some(lt) = s.find('<') {
            let Some(gt) = s[lt + 1..].find('>') else {
                return Err(SipError::Syntax {
                    context: "SipNameAddr",
                    detail: format!("unclosed '<' in `{raw}`"),
                });
            };
            let gt_abs = lt + 1 + gt;
            let disp = s[..lt].trim();
            let display_name = if disp.is_empty() {
                None
            } else {
                Some(unquote_sip_string(disp))
            };
            (display_name, s[lt + 1..gt_abs].trim(), &s[gt_abs + 1..])
        } else {
            match s.split_once(';') {
                Some((u, p)) => (None, u.trim(), p),
                None => (None, s, ""),
            }
        };

        let uri = SipUri::parse(uri_str)?;
        let mut params = Vec::new();
        for p in params_str.split(';') {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            match p.split_once('=') {
                Some((k, v)) => params.push((k.trim().to_owned(), Some(v.trim().to_owned()))),
                None => params.push((p.to_owned(), None)),
            }
        }

        Ok(Self {
            display_name,
            uri,
            params,
        })
    }
}

impl fmt::Display for SipNameAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref name) = self.display_name {
            write!(f, "\"{}\" ", escape_quoted(name))?;
        }
        write!(f, "<{}>", self.uri)?;
        for (k, v) in &self.params {
            write!(f, ";{k}")?;
            if let Some(val) = v {
                write!(f, "={val}")?;
            }
        }
        Ok(())
    }
}

/// One raw SIP header (`Name: Value`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SipHeader {
    /// Header field name (normalized from compact forms on parse).
    pub name: String,
    /// Header field value (trimmed).
    pub value: String,
}

impl SipHeader {
    /// Creates a new SIP header.
    #[must_use]
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// An RFC 3261 SIP/2.0 request message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipRequest {
    /// SIP method (`INVITE`, `ACK`, `BYE`, `REGISTER`, etc.).
    pub method: SipMethod,
    /// Request-URI.
    pub uri: SipUri,
    /// Protocol version string (normally `"SIP/2.0"`).
    pub version: String,
    /// Ordered SIP headers.
    pub headers: Vec<SipHeader>,
    /// Message body bytes (e.g. SDP payload).
    pub body: Vec<u8>,
}

impl SipRequest {
    /// Constructs a new `SIP/2.0` request with empty headers and body.
    #[must_use]
    pub fn new(method: SipMethod, uri: SipUri) -> Self {
        Self {
            method,
            uri,
            version: "SIP/2.0".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Appends a header to the request.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push(SipHeader::new(name, value));
        self
    }

    /// Sets an `application/sdp` body from a [`SessionDescription`].
    #[must_use]
    pub fn with_sdp(mut self, sdp: &SessionDescription) -> Self {
        set_sdp_headers_and_body(&mut self.headers, &mut self.body, sdp);
        self
    }
}

/// An RFC 3261 SIP/2.0 response message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipResponse {
    /// Protocol version string (normally `"SIP/2.0"`).
    pub version: String,
    /// Three-digit status code (`100..=699`).
    pub status_code: u16,
    /// Human-readable reason phrase (`"Trying"`, `"Ringing"`, `"OK"`, etc.).
    pub reason_phrase: String,
    /// Ordered SIP headers.
    pub headers: Vec<SipHeader>,
    /// Message body bytes (e.g. SDP answer).
    pub body: Vec<u8>,
}

impl SipResponse {
    /// Constructs a new `SIP/2.0` response with empty headers and body.
    #[must_use]
    pub fn new(status_code: u16, reason_phrase: impl Into<String>) -> Self {
        Self {
            version: "SIP/2.0".to_owned(),
            status_code,
            reason_phrase: reason_phrase.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Appends a header to the response.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push(SipHeader::new(name, value));
        self
    }

    /// Sets an `application/sdp` body from a [`SessionDescription`].
    #[must_use]
    pub fn with_sdp(mut self, sdp: &SessionDescription) -> Self {
        set_sdp_headers_and_body(&mut self.headers, &mut self.body, sdp);
        self
    }
}

/// A parsed or constructed RFC 3261 SIP/2.0 message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SipMessage {
    /// Outbound or inbound SIP request.
    Request(SipRequest),
    /// Outbound or inbound SIP response.
    Response(SipResponse),
}

impl SipMessage {
    /// Parses a SIP/2.0 request or response from wire bytes.
    pub fn parse(input: &[u8]) -> Result<Self, SipError> {
        let (header_bytes, body_slice) = split_sip_head_body(input)?;
        let header_text = std::str::from_utf8(header_bytes).map_err(|_| SipError::InvalidUtf8)?;
        let mut lines = header_text.split('\n').map(|l| l.trim_end_matches('\r'));

        let start_line = lines.next().ok_or_else(|| SipError::Syntax {
            context: "start-line",
            detail: "empty SIP message".to_owned(),
        })?;

        let mut headers: Vec<SipHeader> = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                // RFC 3261 §7.3.1 folded header continuation.
                if let Some(last) = headers.last_mut() {
                    last.value.push(' ');
                    last.value.push_str(line.trim());
                } else {
                    return Err(SipError::Syntax {
                        context: "header",
                        detail: "leading whitespace before first header".to_owned(),
                    });
                }
                continue;
            }
            let Some((raw_name, raw_val)) = line.split_once(':') else {
                return Err(SipError::Syntax {
                    context: "header",
                    detail: format!("missing ':' in `{line}`"),
                });
            };
            let name = expand_compact_header(raw_name.trim()).to_owned();
            if name.is_empty() {
                return Err(SipError::Syntax {
                    context: "header",
                    detail: "empty header name".to_owned(),
                });
            }
            headers.push(SipHeader {
                name,
                value: raw_val.trim().to_owned(),
            });
        }

        // Respect Content-Length when present (slice body to exact length, reject truncation).
        let body = if let Some(cl_hdr) = headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("Content-Length"))
        {
            let expected: usize = cl_hdr.value.parse().map_err(|_| SipError::Syntax {
                context: "Content-Length",
                detail: cl_hdr.value.clone(),
            })?;
            if body_slice.len() < expected {
                return Err(SipError::Syntax {
                    context: "Content-Length",
                    detail: format!(
                        "body truncated: expected {expected} bytes, got {}",
                        body_slice.len()
                    ),
                });
            }
            body_slice[..expected].to_vec()
        } else {
            body_slice.to_vec()
        };

        if start_line.starts_with("SIP/") {
            let mut parts = start_line.splitn(3, ' ');
            let version = parts.next().unwrap_or("").to_owned();
            let code_str = parts.next().ok_or_else(|| SipError::Syntax {
                context: "status-line",
                detail: start_line.to_owned(),
            })?;
            let reason_phrase = parts.next().unwrap_or("").to_owned();
            if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SipError::Syntax {
                    context: "status-line",
                    detail: format!("invalid status code `{code_str}`"),
                });
            }
            let status_code: u16 = code_str.parse().map_err(|_| SipError::Syntax {
                context: "status-line",
                detail: format!("invalid status code `{code_str}`"),
            })?;
            if !(100..=699).contains(&status_code) {
                return Err(SipError::Syntax {
                    context: "status-line",
                    detail: format!("status code out of range: {status_code}"),
                });
            }
            Ok(Self::Response(SipResponse {
                version,
                status_code,
                reason_phrase,
                headers,
                body,
            }))
        } else {
            let mut parts = start_line.split_whitespace();
            let method_str = parts.next().ok_or_else(|| SipError::Syntax {
                context: "request-line",
                detail: start_line.to_owned(),
            })?;
            let uri_str = parts.next().ok_or_else(|| SipError::Syntax {
                context: "request-line",
                detail: start_line.to_owned(),
            })?;
            let version = parts
                .next()
                .ok_or_else(|| SipError::Syntax {
                    context: "request-line",
                    detail: start_line.to_owned(),
                })?
                .to_owned();
            if !version.starts_with("SIP/") {
                return Err(SipError::Syntax {
                    context: "request-line",
                    detail: format!("invalid SIP version `{version}`"),
                });
            }
            let method = SipMethod::parse(method_str)?;
            let uri = SipUri::parse(uri_str)?;
            Ok(Self::Request(SipRequest {
                method,
                uri,
                version,
                headers,
                body,
            }))
        }
    }

    /// Serializes this SIP message into wire-format bytes with CRLF framing and an accurate
    /// `Content-Length` header.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        match self {
            Self::Request(req) => {
                out.extend_from_slice(
                    format!("{} {} {}\r\n", req.method, req.uri, req.version).as_bytes(),
                );
                write_headers_and_body(&req.headers, &req.body, &mut out);
            }
            Self::Response(resp) => {
                out.extend_from_slice(
                    format!(
                        "{} {} {}\r\n",
                        resp.version, resp.status_code, resp.reason_phrase
                    )
                    .as_bytes(),
                );
                write_headers_and_body(&resp.headers, &resp.body, &mut out);
            }
        }
        out
    }

    /// Serializes this SIP message as a UTF-8 string (assuming UTF-8 body).
    #[must_use]
    pub fn to_wire_string(&self) -> String {
        String::from_utf8_lossy(&self.to_bytes()).into_owned()
    }

    /// Returns a slice of all headers on this message.
    #[must_use]
    pub fn headers(&self) -> &[SipHeader] {
        match self {
            Self::Request(r) => &r.headers,
            Self::Response(r) => &r.headers,
        }
    }

    /// Returns the raw message body bytes.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        match self {
            Self::Request(r) => &r.body,
            Self::Response(r) => &r.body,
        }
    }

    /// Returns the first header value matching `name` (case-insensitive).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers()
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    /// Returns all header values matching `name` (case-insensitive).
    #[must_use]
    pub fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers()
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
            .collect()
    }

    /// Parses the top-most `Via` header.
    pub fn via(&self) -> Result<SipVia, SipError> {
        let raw = self.header("Via").ok_or(SipError::MissingHeader("Via"))?;
        SipVia::parse(raw)
    }

    /// Parses all `Via` headers in order.
    pub fn vias(&self) -> Result<Vec<SipVia>, SipError> {
        self.headers_named("Via")
            .into_iter()
            .map(SipVia::parse)
            .collect()
    }

    /// Parses the `From` header.
    pub fn from(&self) -> Result<SipNameAddr, SipError> {
        let raw = self.header("From").ok_or(SipError::MissingHeader("From"))?;
        SipNameAddr::parse(raw)
    }

    /// Parses the `To` header.
    pub fn to(&self) -> Result<SipNameAddr, SipError> {
        let raw = self.header("To").ok_or(SipError::MissingHeader("To"))?;
        SipNameAddr::parse(raw)
    }

    /// Returns the `Call-ID` header.
    pub fn call_id(&self) -> Result<SipCallId, SipError> {
        let raw = self
            .header("Call-ID")
            .ok_or(SipError::MissingHeader("Call-ID"))?;
        Ok(SipCallId(raw.to_owned()))
    }

    /// Parses the `CSeq` header.
    pub fn cseq(&self) -> Result<SipCSeq, SipError> {
        let raw = self.header("CSeq").ok_or(SipError::MissingHeader("CSeq"))?;
        SipCSeq::parse(raw)
    }

    /// Parses the `Contact` header, if present.
    pub fn contact(&self) -> Result<Option<SipNameAddr>, SipError> {
        self.header("Contact").map(SipNameAddr::parse).transpose()
    }

    /// Parses the `Refer-To` header, if present.
    pub fn refer_to(&self) -> Result<Option<SipNameAddr>, SipError> {
        self.header("Refer-To").map(SipNameAddr::parse).transpose()
    }

    /// Returns the `Content-Type` header value, if present.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.header("Content-Type")
    }

    /// Parses an `application/sdp` body into a [`SessionDescription`], returning `Ok(None)` if
    /// the message has no body or a non-SDP content type.
    pub fn sdp_body(&self) -> Result<Option<SessionDescription>, SipError> {
        let body = self.body();
        if body.is_empty() {
            return Ok(None);
        }
        let is_sdp = self.content_type().is_some_and(|ct| {
            ct.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/sdp"))
        });
        if !is_sdp {
            return Ok(None);
        }
        let mut cursor = Cursor::new(body);
        let desc = SessionDescription::unmarshal(&mut cursor)
            .map_err(|e| SipError::InvalidSdp(e.to_string()))?;
        Ok(Some(desc))
    }
}

fn split_sip_head_body(input: &[u8]) -> Result<(&[u8], &[u8]), SipError> {
    if let Some(pos) = input.windows(4).position(|w| w == b"\r\n\r\n") {
        return Ok((&input[..pos], &input[pos + 4..]));
    }
    if let Some(pos) = input.windows(2).position(|w| w == b"\n\n") {
        return Ok((&input[..pos], &input[pos + 2..]));
    }
    Err(SipError::Syntax {
        context: "message",
        detail: "missing blank line terminating SIP headers".to_owned(),
    })
}

fn expand_compact_header(name: &str) -> &str {
    match name {
        "v" | "V" => "Via",
        "f" | "F" => "From",
        "t" | "T" => "To",
        "i" | "I" => "Call-ID",
        "m" | "M" => "Contact",
        "l" | "L" => "Content-Length",
        "c" | "C" => "Content-Type",
        "s" | "S" => "Subject",
        "k" | "K" => "Supported",
        "r" | "R" => "Refer-To",
        "o" | "O" => "Event",
        other => other,
    }
}

fn write_headers_and_body(headers: &[SipHeader], body: &[u8], out: &mut Vec<u8>) {
    for h in headers {
        if h.name.eq_ignore_ascii_case("Content-Length") {
            continue;
        }
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(h.value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    out.extend_from_slice(body);
}

fn set_sdp_headers_and_body(
    headers: &mut Vec<SipHeader>,
    body: &mut Vec<u8>,
    sdp: &SessionDescription,
) {
    headers.retain(|h| !h.name.eq_ignore_ascii_case("Content-Type"));
    headers.push(SipHeader::new("Content-Type", "application/sdp"));
    *body = sdp.marshal().into_bytes();
}

fn unquote_sip_string(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(esc) = chars.next() {
                    out.push(esc);
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_owned()
    }
}

fn escape_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

// ===========================================================================
// RFC 3261 / RFC 2617 / RFC 7616 SIP Digest Authentication
// ===========================================================================

/// Supported SIP Digest hash algorithms (RFC 2617 / RFC 7616).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SipDigestAlgorithm {
    /// `MD5` (RFC 2617 / RFC 3261 default).
    Md5,
    /// `MD5-sess`.
    Md5Sess,
    /// `SHA-256` (RFC 7616).
    Sha256,
    /// `SHA-256-sess` (RFC 7616).
    Sha256Sess,
}

impl SipDigestAlgorithm {
    /// Canonical header parameter token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    /// Parses an algorithm token (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, SipError> {
        let clean = unquote_sip_string(raw);
        if clean.eq_ignore_ascii_case("MD5") {
            Ok(Self::Md5)
        } else if clean.eq_ignore_ascii_case("MD5-sess") {
            Ok(Self::Md5Sess)
        } else if clean.eq_ignore_ascii_case("SHA-256") {
            Ok(Self::Sha256)
        } else if clean.eq_ignore_ascii_case("SHA-256-sess") {
            Ok(Self::Sha256Sess)
        } else {
            Err(SipError::Syntax {
                context: "Digest algorithm",
                detail: clean,
            })
        }
    }

    fn hash_hex(self, data: &[u8]) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => hex_lower(&md5_digest(data)),
            Self::Sha256 | Self::Sha256Sess => hex_lower(&sha256_digest(data)),
        }
    }

    const fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }
}

impl fmt::Display for SipDigestAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Credentials used by UAC or REGISTER clients when answering `401`/`407` challenges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipCredentials {
    /// SIP authentication username.
    pub username: String,
    /// SIP authentication password.
    pub password: String,
}

/// Parsed `WWW-Authenticate` or `Proxy-Authenticate` Digest challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipDigestChallenge {
    /// Server authentication realm.
    pub realm: String,
    /// Server-generated challenge nonce.
    pub nonce: String,
    /// Optional server opaque token echoed verbatim in the response.
    pub opaque: Option<String>,
    /// Offered `qop` options (e.g. `["auth"]`).
    pub qop: Vec<String>,
    /// Hash algorithm (`MD5` by default per RFC 3261 §22.4).
    pub algorithm: SipDigestAlgorithm,
    /// Whether the server flagged the previous nonce as stale.
    pub stale: bool,
}

impl SipDigestChallenge {
    /// Parses a `Digest ...` challenge header value.
    pub fn parse(header_value: &str) -> Result<Self, SipError> {
        let trimmed = header_value.trim();
        let rest = trimmed
            .strip_prefix("Digest")
            .or_else(|| trimmed.strip_prefix("digest"))
            .ok_or_else(|| SipError::Syntax {
                context: "Digest challenge",
                detail: "expected `Digest` scheme".to_owned(),
            })?
            .trim();

        let params = parse_auth_params(rest)?;
        let mut realm = None;
        let mut nonce = None;
        let mut opaque = None;
        let mut qop = Vec::new();
        let mut algorithm = SipDigestAlgorithm::Md5;
        let mut stale = false;

        for (k, v) in params {
            if k.eq_ignore_ascii_case("realm") {
                realm = Some(v);
            } else if k.eq_ignore_ascii_case("nonce") {
                nonce = Some(v);
            } else if k.eq_ignore_ascii_case("opaque") {
                opaque = Some(v);
            } else if k.eq_ignore_ascii_case("qop") {
                qop = v
                    .split(',')
                    .map(|item| item.trim().to_owned())
                    .filter(|item| !item.is_empty())
                    .collect();
            } else if k.eq_ignore_ascii_case("algorithm") {
                algorithm = SipDigestAlgorithm::parse(&v)?;
            } else if k.eq_ignore_ascii_case("stale") {
                stale = v.eq_ignore_ascii_case("true");
            }
        }

        Ok(Self {
            realm: realm.ok_or_else(|| SipError::Syntax {
                context: "Digest challenge",
                detail: "missing `realm`".to_owned(),
            })?,
            nonce: nonce.ok_or_else(|| SipError::Syntax {
                context: "Digest challenge",
                detail: "missing `nonce`".to_owned(),
            })?,
            opaque,
            qop,
            algorithm,
            stale,
        })
    }

    /// Formats this challenge as a `WWW-Authenticate` / `Proxy-Authenticate` header value.
    #[must_use]
    pub fn to_header_value(&self) -> String {
        let mut out = format!(
            "Digest realm=\"{}\", nonce=\"{}\", algorithm={}",
            escape_quoted(&self.realm),
            escape_quoted(&self.nonce),
            self.algorithm
        );
        if !self.qop.is_empty() {
            out.push_str(&format!(", qop=\"{}\"", self.qop.join(",")));
        }
        if let Some(ref opaque) = self.opaque {
            out.push_str(&format!(", opaque=\"{}\"", escape_quoted(opaque)));
        }
        if self.stale {
            out.push_str(", stale=true");
        }
        out
    }
}

/// Computed RFC 2617 / RFC 7616 SIP Digest `Authorization` / `Proxy-Authorization` credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipDigestAuth {
    /// Authenticated username.
    pub username: String,
    /// Server realm.
    pub realm: String,
    /// Server nonce.
    pub nonce: String,
    /// Digest Request-URI.
    pub uri: String,
    /// Computed hexadecimal digest response.
    pub response: String,
    /// Digest algorithm used.
    pub algorithm: SipDigestAlgorithm,
    /// Optional `qop` mode (`"auth"`).
    pub qop: Option<String>,
    /// Client nonce when `qop` or `-sess` is used.
    pub cnonce: Option<String>,
    /// 8-hex-digit nonce count (e.g. `"00000001"`).
    pub nc: Option<String>,
    /// Echoed opaque string from challenge, if any.
    pub opaque: Option<String>,
}

impl SipDigestAuth {
    /// Computes a Digest response for `challenge` using pure-Rust MD5 or SHA-256.
    #[must_use]
    pub fn respond(
        challenge: &SipDigestChallenge,
        username: &str,
        password: &str,
        method: SipMethod,
        digest_uri: &str,
        cnonce: &str,
        nc: u32,
    ) -> Self {
        let use_qop_auth = challenge.qop.iter().any(|q| q.eq_ignore_ascii_case("auth"));
        let alg = challenge.algorithm;

        let ha1_base =
            alg.hash_hex(format!("{username}:{}:{password}", challenge.realm).as_bytes());
        let ha1 = if alg.is_sess() {
            alg.hash_hex(format!("{ha1_base}:{}:{cnonce}", challenge.nonce).as_bytes())
        } else {
            ha1_base
        };

        let ha2 = alg.hash_hex(format!("{}:{digest_uri}", method.as_str()).as_bytes());

        let (response, qop, out_cnonce, out_nc) = if use_qop_auth {
            let nc_hex = format!("{nc:08x}");
            let resp = alg.hash_hex(
                format!("{ha1}:{}:{nc_hex}:{cnonce}:auth:{ha2}", challenge.nonce).as_bytes(),
            );
            (
                resp,
                Some("auth".to_owned()),
                Some(cnonce.to_owned()),
                Some(nc_hex),
            )
        } else {
            let resp = alg.hash_hex(format!("{ha1}:{}:{ha2}", challenge.nonce).as_bytes());
            let out_cnonce = if alg.is_sess() {
                Some(cnonce.to_owned())
            } else {
                None
            };
            (resp, None, out_cnonce, None)
        };

        Self {
            username: username.to_owned(),
            realm: challenge.realm.clone(),
            nonce: challenge.nonce.clone(),
            uri: digest_uri.to_owned(),
            response,
            algorithm: alg,
            qop,
            cnonce: out_cnonce,
            nc: out_nc,
            opaque: challenge.opaque.clone(),
        }
    }

    /// Parses an inbound `Authorization` or `Proxy-Authorization` `Digest ...` header value.
    pub fn parse(header_value: &str) -> Result<Self, SipError> {
        let trimmed = header_value.trim();
        let rest = trimmed
            .strip_prefix("Digest")
            .or_else(|| trimmed.strip_prefix("digest"))
            .ok_or_else(|| SipError::Syntax {
                context: "Digest authorization",
                detail: "expected `Digest` scheme".to_owned(),
            })?
            .trim();
        let params = parse_auth_params(rest)?;
        let mut username = None;
        let mut realm = None;
        let mut nonce = None;
        let mut uri = None;
        let mut response = None;
        let mut algorithm = SipDigestAlgorithm::Md5;
        let mut qop = None;
        let mut cnonce = None;
        let mut nc = None;
        let mut opaque = None;

        for (k, v) in params {
            if k.eq_ignore_ascii_case("username") {
                username = Some(v);
            } else if k.eq_ignore_ascii_case("realm") {
                realm = Some(v);
            } else if k.eq_ignore_ascii_case("nonce") {
                nonce = Some(v);
            } else if k.eq_ignore_ascii_case("uri") {
                uri = Some(v);
            } else if k.eq_ignore_ascii_case("response") {
                response = Some(v);
            } else if k.eq_ignore_ascii_case("algorithm") {
                algorithm = SipDigestAlgorithm::parse(&v)?;
            } else if k.eq_ignore_ascii_case("qop") {
                qop = Some(v);
            } else if k.eq_ignore_ascii_case("cnonce") {
                cnonce = Some(v);
            } else if k.eq_ignore_ascii_case("nc") {
                nc = Some(v);
            } else if k.eq_ignore_ascii_case("opaque") {
                opaque = Some(v);
            }
        }

        Ok(Self {
            username: username.ok_or_else(|| SipError::Syntax {
                context: "Digest authorization",
                detail: "missing `username`".to_owned(),
            })?,
            realm: realm.ok_or_else(|| SipError::Syntax {
                context: "Digest authorization",
                detail: "missing `realm`".to_owned(),
            })?,
            nonce: nonce.ok_or_else(|| SipError::Syntax {
                context: "Digest authorization",
                detail: "missing `nonce`".to_owned(),
            })?,
            uri: uri.ok_or_else(|| SipError::Syntax {
                context: "Digest authorization",
                detail: "missing `uri`".to_owned(),
            })?,
            response: response.ok_or_else(|| SipError::Syntax {
                context: "Digest authorization",
                detail: "missing `response`".to_owned(),
            })?,
            algorithm,
            qop,
            cnonce,
            nc,
            opaque,
        })
    }

    /// Verifies that this `Authorization` payload matches the expected password and method
    /// for `challenge`.
    #[must_use]
    pub fn verify(
        &self,
        challenge: &SipDigestChallenge,
        password: &str,
        method: SipMethod,
    ) -> bool {
        if self.realm != challenge.realm
            || self.nonce != challenge.nonce
            || self.algorithm != challenge.algorithm
        {
            return false;
        }
        let nc_val = self
            .nc
            .as_deref()
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .unwrap_or(1);
        let cnonce = self.cnonce.as_deref().unwrap_or("");
        let expected = Self::respond(
            challenge,
            &self.username,
            password,
            method,
            &self.uri,
            cnonce,
            nc_val,
        );
        constant_time_eq(
            self.response.to_ascii_lowercase().as_bytes(),
            expected.response.as_bytes(),
        )
    }

    /// Formats as an `Authorization` / `Proxy-Authorization` header value.
    #[must_use]
    pub fn to_header_value(&self) -> String {
        let mut out = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\", algorithm={}",
            escape_quoted(&self.username),
            escape_quoted(&self.realm),
            escape_quoted(&self.nonce),
            escape_quoted(&self.uri),
            escape_quoted(&self.response),
            self.algorithm
        );
        if let Some(ref qop) = self.qop {
            out.push_str(&format!(", qop={qop}"));
        }
        if let Some(ref nc) = self.nc {
            out.push_str(&format!(", nc={nc}"));
        }
        if let Some(ref cnonce) = self.cnonce {
            out.push_str(&format!(", cnonce=\"{}\"", escape_quoted(cnonce)));
        }
        if let Some(ref opaque) = self.opaque {
            out.push_str(&format!(", opaque=\"{}\"", escape_quoted(opaque)));
        }
        out
    }
}

fn parse_auth_params(input: &str) -> Result<Vec<(String, String)>, SipError> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(SipError::Syntax {
                context: "Digest params",
                detail: format!("expected '=' in `{input}`"),
            });
        }
        let key = input[key_start..i].trim().to_owned();
        i += 1; // skip '='
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    s.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    s.push(bytes[i] as char);
                    i += 1;
                }
            }
            if !closed {
                return Err(SipError::Syntax {
                    context: "Digest params",
                    detail: "unterminated quoted string".to_owned(),
                });
            }
            s
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_owned()
        };
        out.push((key, val));
    }
    Ok(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ===========================================================================
// Sans-I/O SIP Call Session State Machine (RFC 3261 + RFC 3515 REFER)
// ===========================================================================

/// Call signaling role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SipCallRole {
    /// Outbound User Agent Client (initiates `INVITE`).
    Uac,
    /// Inbound User Agent Server (receives `INVITE`).
    Uas,
}

/// Lifecycle state of a [`SipCallSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SipCallState {
    /// No dialog started yet.
    Idle,
    /// UAC has sent `INVITE` and is awaiting provisional/final response.
    Inviting,
    /// Provisional alerting (`180 Ringing` / `183 Session Progress`) or UAS awaiting local accept.
    Ringing,
    /// `200 OK` and `ACK` completed; media dialog is active.
    Established,
    /// `BYE` or `CANCEL` sent; awaiting final `200 OK`.
    Terminating,
    /// Dialog cleanly closed or rejected.
    Terminated,
}

/// Configuration for a [`SipCallSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipCallConfig {
    /// Local address-of-record URI (`From` on UAC, `To` on UAS).
    pub local_uri: SipUri,
    /// Local `Contact` URI advertised in signaling.
    pub local_contact: SipUri,
    /// Local host placed in `Via` headers.
    pub via_host: String,
    /// Optional local port placed in `Via` headers.
    pub via_port: Option<u16>,
    /// SIP transport placed in `Via` (`"UDP"`, `"TCP"`, `"TLS"`).
    pub transport: String,
    /// Deterministic local dialog tag (`;tag=...`).
    pub local_tag: String,
    /// Deterministic `Call-ID` (used by UAC; overridden by incoming `INVITE` on UAS).
    pub call_id: String,
    /// Deterministic prefix used to construct RFC 3261 `z9hG4bK...` branch tokens.
    pub branch_prefix: String,
    /// Optional Digest credentials for automatic `401`/`407` authentication retries.
    pub credentials: Option<SipCredentials>,
}

/// Events emitted by [`SipCallSession::handle_message`].
#[derive(Debug, Clone)]
pub enum SipCallEvent {
    /// Received `100 Trying`.
    Trying,
    /// Received `180 Ringing` or `183 Session Progress` (with optional early-media SDP).
    Ringing {
        /// Optional early-media SDP description.
        sdp: Option<SessionDescription>,
    },
    /// UAS received an inbound `INVITE` request.
    IncomingInvite {
        /// Caller `From` header.
        from: SipNameAddr,
        /// Optional SDP offer carried in the `INVITE`.
        sdp: Option<SessionDescription>,
    },
    /// UAC received a `401`/`407` Digest challenge and emitted an authenticated retry.
    AuthChallenge {
        /// HTTP/SIP auth status code (`401` or `407`).
        status_code: u16,
        /// Server authentication realm.
        realm: String,
    },
    /// Dialog reached [`SipCallState::Established`].
    Established {
        /// Remote SDP offer (UAS) or SDP answer (UAC), if present.
        remote_sdp: Option<SessionDescription>,
    },
    /// Peer sent an RFC 3515 `REFER` blind-transfer request.
    ReferRequested {
        /// Target URI from `Refer-To`.
        refer_to: SipUri,
        /// Sequence number of the `REFER` request.
        cseq: u32,
    },
    /// Call was rejected by a non-auth `3xx..=6xx` final response.
    Rejected {
        /// SIP error status code.
        status_code: u16,
        /// SIP reason phrase.
        reason_phrase: String,
    },
    /// Call terminated (`BYE`, `CANCEL`, or `200 OK` to `BYE`).
    Terminated {
        /// Human-readable termination reason.
        reason: String,
    },
}

/// Output of one sans-I/O step on [`SipCallSession`].
#[derive(Debug, Clone, Default)]
pub struct SipCallStep {
    /// Outbound SIP messages the transport should send immediately.
    pub outbound: Vec<SipMessage>,
    /// High-level call events for the application.
    pub events: Vec<SipCallEvent>,
}

/// Confirmed RFC 3261 dialog parameters. Constructed ONLY once both local and remote
/// dialog tags are established, making an `Established` session with `remote_tag == None`
/// unrepresentable at compile time.
#[derive(Debug, Clone)]
struct ConfirmedDialog {
    call_id: String,
    remote_uri: SipUri,
    remote_contact: Option<SipUri>,
    remote_tag: String,
    remote_sdp: Option<SessionDescription>,
}

/// Pending inbound `INVITE` transaction state owned exclusively by a UAS session.
#[derive(Debug, Clone)]
struct PendingUasInvite {
    call_id: String,
    remote_uri: SipUri,
    remote_contact: Option<SipUri>,
    remote_tag: String,
    remote_sdp: Option<SessionDescription>,
    vias: Vec<SipVia>,
    cseq: SipCSeq,
    from: SipNameAddr,
}

impl PendingUasInvite {
    fn into_confirmed_dialog(self) -> ConfirmedDialog {
        ConfirmedDialog {
            call_id: self.call_id,
            remote_uri: self.remote_uri,
            remote_contact: self.remote_contact,
            remote_tag: self.remote_tag,
            remote_sdp: self.remote_sdp,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingUacInvite {
    call_id: String,
    remote_uri: SipUri,
    remote_contact: Option<SipUri>,
    remote_tag: Option<String>,
    last_offer_sdp: Option<SessionDescription>,
    auth_retries: u8,
}

#[derive(Debug, Clone)]
enum UacPhase {
    Idle {
        call_id: String,
        remote_uri: Box<SipUri>,
    },
    Inviting(Box<PendingUacInvite>),
    Ringing(Box<PendingUacInvite>),
    Established(Box<ConfirmedDialog>),
    Terminating(Box<ConfirmedDialog>),
    Terminated {
        call_id: String,
    },
}

#[derive(Debug, Clone)]
enum UasPhase {
    Idle {
        call_id: String,
    },
    /// Inbound `INVITE` received and `100 Trying` sent; awaiting local `accept_invite()`.
    Ringing(Box<PendingUasInvite>),
    /// Local `accept_invite()` emitted `200 OK`; awaiting `ACK` from remote UAC.
    AcceptedAwaitingAck(Box<PendingUasInvite>),
    Established(Box<ConfirmedDialog>),
    Terminating(Box<ConfirmedDialog>),
    Terminated {
        call_id: String,
    },
}

#[derive(Debug, Clone)]
enum CallPhase {
    Uac(UacPhase),
    Uas(UasPhase),
}

impl CallPhase {
    const fn role(&self) -> SipCallRole {
        match self {
            Self::Uac(_) => SipCallRole::Uac,
            Self::Uas(_) => SipCallRole::Uas,
        }
    }

    const fn state(&self) -> SipCallState {
        match self {
            Self::Uac(uac) => match uac {
                UacPhase::Idle { .. } => SipCallState::Idle,
                UacPhase::Inviting { .. } => SipCallState::Inviting,
                UacPhase::Ringing { .. } => SipCallState::Ringing,
                UacPhase::Established(_) => SipCallState::Established,
                UacPhase::Terminating(_) => SipCallState::Terminating,
                UacPhase::Terminated { .. } => SipCallState::Terminated,
            },
            Self::Uas(uas) => match uas {
                UasPhase::Idle { .. } => SipCallState::Idle,
                UasPhase::Ringing(_) | UasPhase::AcceptedAwaitingAck(_) => SipCallState::Ringing,
                UasPhase::Established(_) => SipCallState::Established,
                UasPhase::Terminating(_) => SipCallState::Terminating,
                UasPhase::Terminated { .. } => SipCallState::Terminated,
            },
        }
    }

    fn call_id(&self) -> &str {
        match self {
            Self::Uac(uac) => match uac {
                UacPhase::Idle { call_id, .. } | UacPhase::Terminated { call_id } => call_id,
                UacPhase::Inviting(p) | UacPhase::Ringing(p) => &p.call_id,
                UacPhase::Established(d) | UacPhase::Terminating(d) => &d.call_id,
            },
            Self::Uas(uas) => match uas {
                UasPhase::Idle { call_id } | UasPhase::Terminated { call_id } => call_id,
                UasPhase::Ringing(p) | UasPhase::AcceptedAwaitingAck(p) => &p.call_id,
                UasPhase::Established(d) | UasPhase::Terminating(d) => &d.call_id,
            },
        }
    }

    fn into_terminated(self) -> Self {
        match self {
            Self::Uac(_) => {
                let call_id = self.call_id().to_owned();
                Self::Uac(UacPhase::Terminated { call_id })
            }
            Self::Uas(_) => {
                let call_id = self.call_id().to_owned();
                Self::Uas(UasPhase::Terminated { call_id })
            }
        }
    }
}

/// Pure sans-I/O RFC 3261 SIP call signaling state machine.
#[derive(Debug, Clone)]
pub struct SipCallSession {
    config: SipCallConfig,
    phase: CallPhase,
    local_cseq: u32,
    branch_counter: u32,
}

impl SipCallSession {
    /// Creates an outbound UAC call session targeting `remote_uri`.
    #[must_use]
    pub fn new_uac(config: SipCallConfig, remote_uri: SipUri) -> Self {
        let call_id = config.call_id.clone();
        Self {
            config,
            phase: CallPhase::Uac(UacPhase::Idle {
                call_id,
                remote_uri: Box::new(remote_uri),
            }),
            local_cseq: 0,
            branch_counter: 0,
        }
    }

    /// Creates an inbound UAS call session ready to accept an incoming `INVITE`.
    #[must_use]
    pub fn new_uas(config: SipCallConfig) -> Self {
        let call_id = config.call_id.clone();
        Self {
            config,
            phase: CallPhase::Uas(UasPhase::Idle { call_id }),
            local_cseq: 0,
            branch_counter: 0,
        }
    }

    /// Returns the session role (`Uac` or `Uas`).
    #[must_use]
    pub const fn role(&self) -> SipCallRole {
        self.phase.role()
    }

    /// Returns the current [`SipCallState`].
    #[must_use]
    pub const fn state(&self) -> SipCallState {
        self.phase.state()
    }

    /// Returns the active dialog `Call-ID`.
    #[must_use]
    pub fn call_id(&self) -> &str {
        self.phase.call_id()
    }

    /// Initiates an outbound `INVITE` (UAC only, from [`SipCallState::Idle`]).
    pub fn start_invite(
        &mut self,
        offer_sdp: Option<&SessionDescription>,
    ) -> Result<SipMessage, SipError> {
        let (call_id, remote_uri) = match &self.phase {
            CallPhase::Uas(_) => {
                return Err(SipError::InvalidState(
                    "only UAC sessions can start INVITE".to_owned(),
                ));
            }
            CallPhase::Uac(UacPhase::Idle {
                call_id,
                remote_uri,
            }) => (call_id.clone(), (**remote_uri).clone()),
            CallPhase::Uac(_) => {
                return Err(SipError::InvalidState(format!(
                    "cannot start INVITE from {:?}",
                    self.state()
                )));
            }
        };

        let last_offer_sdp = offer_sdp.cloned();
        let req = self.build_invite_request(&call_id, &remote_uri, last_offer_sdp.as_ref(), None);
        self.phase = CallPhase::Uac(UacPhase::Inviting(Box::new(PendingUacInvite {
            call_id,
            remote_uri,
            remote_contact: None,
            remote_tag: None,
            last_offer_sdp,
            auth_retries: 0,
        })));
        Ok(req)
    }

    /// Sends a `180 Ringing` provisional response (UAS only, from [`SipCallState::Ringing`]
    /// prior to [`Self::accept_invite`]).
    pub fn send_ringing(
        &mut self,
        early_sdp: Option<&SessionDescription>,
    ) -> Result<SipMessage, SipError> {
        let pending = match &self.phase {
            CallPhase::Uac(_) => {
                return Err(SipError::InvalidState(
                    "only UAS sessions send 180 Ringing".to_owned(),
                ));
            }
            CallPhase::Uas(UasPhase::Ringing(pending)) => pending,
            CallPhase::Uas(_) => {
                return Err(SipError::InvalidState(format!(
                    "cannot send 180 Ringing from {:?}",
                    self.state()
                )));
            }
        };
        let mut resp = self.build_invite_response(pending, 180, "Ringing", true);
        if let Some(sdp) = early_sdp {
            resp = resp.with_sdp(sdp);
        }
        Ok(SipMessage::Response(resp))
    }

    /// Accepts an inbound `INVITE` by emitting `200 OK` with optional answer SDP (UAS only).
    ///
    /// Transitions the UAS from awaiting accept to awaiting the peer's `ACK`.
    pub fn accept_invite(
        &mut self,
        answer_sdp: Option<&SessionDescription>,
    ) -> Result<SipMessage, SipError> {
        let CallPhase::Uas(ref uas) = self.phase else {
            return Err(SipError::InvalidState(
                "only UAS sessions accept INVITE".to_owned(),
            ));
        };
        if !matches!(uas, UasPhase::Ringing(_)) {
            return Err(SipError::InvalidState(format!(
                "cannot accept INVITE from {:?}",
                self.state()
            )));
        }

        let placeholder = CallPhase::Uas(UasPhase::Terminated {
            call_id: String::new(),
        });
        let CallPhase::Uas(UasPhase::Ringing(pending)) =
            std::mem::replace(&mut self.phase, placeholder)
        else {
            unreachable!("checked above");
        };

        let mut resp = self.build_invite_response(&pending, 200, "OK", true);
        if let Some(sdp) = answer_sdp {
            resp = resp.with_sdp(sdp);
        }
        self.phase = CallPhase::Uas(UasPhase::AcceptedAwaitingAck(pending));
        Ok(SipMessage::Response(resp))
    }

    /// Sends an in-dialog `BYE` to terminate an established call.
    pub fn send_bye(&mut self) -> Result<SipMessage, SipError> {
        let dialog = match &self.phase {
            CallPhase::Uac(UacPhase::Established(d)) | CallPhase::Uas(UasPhase::Established(d)) => {
                d.clone()
            }
            _ => {
                return Err(SipError::InvalidState(format!(
                    "cannot send BYE from {:?}",
                    self.state()
                )));
            }
        };
        let req = self.build_in_dialog_request(&dialog, SipMethod::Bye);
        self.phase = match &self.phase {
            CallPhase::Uac(_) => CallPhase::Uac(UacPhase::Terminating(dialog)),
            CallPhase::Uas(_) => CallPhase::Uas(UasPhase::Terminating(dialog)),
        };
        Ok(SipMessage::Request(req))
    }

    /// Sends an RFC 3515 `REFER` blind transfer request to transfer the peer to `refer_to`.
    pub fn send_refer(&mut self, refer_to: SipUri) -> Result<SipMessage, SipError> {
        let dialog = match &self.phase {
            CallPhase::Uac(UacPhase::Established(d)) | CallPhase::Uas(UasPhase::Established(d)) => {
                d.clone()
            }
            _ => {
                return Err(SipError::InvalidState(format!(
                    "cannot send REFER from {:?}",
                    self.state()
                )));
            }
        };
        let req = self
            .build_in_dialog_request(&dialog, SipMethod::Refer)
            .with_header("Refer-To", SipNameAddr::new(refer_to).to_string())
            .with_header(
                "Referred-By",
                SipNameAddr::new(self.config.local_uri.clone()).to_string(),
            );
        Ok(SipMessage::Request(req))
    }

    /// Feeds an inbound [`SipMessage`] into the state machine and returns any outbound responses
    /// and application events.
    pub fn handle_message(&mut self, msg: &SipMessage) -> Result<SipCallStep, SipError> {
        match msg {
            SipMessage::Request(req) => self.handle_request(req, msg),
            SipMessage::Response(resp) => self.handle_response(resp, msg),
        }
    }

    fn handle_request(
        &mut self,
        req: &SipRequest,
        msg: &SipMessage,
    ) -> Result<SipCallStep, SipError> {
        if self.state() == SipCallState::Terminated {
            return Err(SipError::InvalidState(format!(
                "session is Terminated; rejecting inbound {}",
                req.method
            )));
        }

        let mut step = SipCallStep::default();
        match req.method {
            SipMethod::Invite => {
                if !matches!(self.phase, CallPhase::Uas(UasPhase::Idle { .. })) {
                    return Err(SipError::InvalidState(format!(
                        "unexpected INVITE in role {:?} state {:?}",
                        self.role(),
                        self.state()
                    )));
                }
                let from = msg.from()?;
                let remote_tag = from
                    .tag()
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| SipError::Syntax {
                        context: "From",
                        detail: "INVITE missing required From tag parameter".to_owned(),
                    })?
                    .to_owned();
                let cseq = msg.cseq()?;
                let call_id = msg.call_id()?;
                let vias = msg.vias()?;
                if vias.is_empty() {
                    return Err(SipError::MissingHeader("Via"));
                }
                let contact = msg.contact()?;
                let sdp = msg.sdp_body()?;

                let pending = Box::new(PendingUasInvite {
                    call_id: call_id.0,
                    remote_uri: from.uri.clone(),
                    remote_contact: contact.map(|c| c.uri),
                    remote_tag,
                    remote_sdp: sdp.clone(),
                    vias,
                    cseq,
                    from: from.clone(),
                });
                let trying = self.build_invite_response(&pending, 100, "Trying", false);
                self.phase = CallPhase::Uas(UasPhase::Ringing(pending));
                step.outbound.push(SipMessage::Response(trying));
                step.events.push(SipCallEvent::IncomingInvite { from, sdp });
            }
            SipMethod::Ack => {
                if !matches!(self.phase, CallPhase::Uas(UasPhase::AcceptedAwaitingAck(_))) {
                    return Err(SipError::InvalidState(format!(
                        "unexpected ACK in role {:?} state {:?} (UAS must send 200 OK via accept_invite first)",
                        self.role(),
                        self.state()
                    )));
                }
                let placeholder = CallPhase::Uas(UasPhase::Terminated {
                    call_id: String::new(),
                });
                let CallPhase::Uas(UasPhase::AcceptedAwaitingAck(pending)) =
                    std::mem::replace(&mut self.phase, placeholder)
                else {
                    unreachable!("checked above");
                };
                let dialog = Box::new(pending.into_confirmed_dialog());
                let remote_sdp = dialog.remote_sdp.clone();
                self.phase = CallPhase::Uas(UasPhase::Established(dialog));
                step.events.push(SipCallEvent::Established { remote_sdp });
            }
            SipMethod::Bye => {
                let can_bye = matches!(
                    self.phase,
                    CallPhase::Uac(UacPhase::Established(_) | UacPhase::Terminating(_))
                        | CallPhase::Uas(
                            UasPhase::AcceptedAwaitingAck(_)
                                | UasPhase::Established(_)
                                | UasPhase::Terminating(_)
                        )
                );
                if !can_bye {
                    return Err(SipError::InvalidState(format!(
                        "unexpected BYE in role {:?} state {:?}",
                        self.role(),
                        self.state()
                    )));
                }
                let ok = build_response_for_request(
                    msg,
                    200,
                    "OK",
                    Some(&self.config.local_tag),
                    Some(&self.config.local_contact),
                )?;
                let placeholder = CallPhase::Uac(UacPhase::Terminated {
                    call_id: String::new(),
                });
                let prev = std::mem::replace(&mut self.phase, placeholder);
                self.phase = prev.into_terminated();
                step.outbound.push(SipMessage::Response(ok));
                step.events.push(SipCallEvent::Terminated {
                    reason: "peer sent BYE".to_owned(),
                });
            }
            SipMethod::Cancel => {
                if !matches!(self.phase, CallPhase::Uas(UasPhase::Ringing(_))) {
                    return Err(SipError::InvalidState(format!(
                        "unexpected CANCEL in role {:?} state {:?}",
                        self.role(),
                        self.state()
                    )));
                }
                let ok =
                    build_response_for_request(msg, 200, "OK", Some(&self.config.local_tag), None)?;
                let placeholder = CallPhase::Uas(UasPhase::Terminated {
                    call_id: String::new(),
                });
                let CallPhase::Uas(UasPhase::Ringing(pending)) =
                    std::mem::replace(&mut self.phase, placeholder)
                else {
                    unreachable!("checked above");
                };
                let terminated =
                    self.build_invite_response(&pending, 487, "Request Terminated", true);
                self.phase = CallPhase::Uas(UasPhase::Terminated {
                    call_id: pending.call_id,
                });
                step.outbound.push(SipMessage::Response(ok));
                step.outbound.push(SipMessage::Response(terminated));
                step.events.push(SipCallEvent::Terminated {
                    reason: "peer sent CANCEL".to_owned(),
                });
            }
            SipMethod::Refer => {
                if self.state() != SipCallState::Established {
                    return Err(SipError::InvalidState(format!(
                        "unexpected REFER in role {:?} state {:?}",
                        self.role(),
                        self.state()
                    )));
                }
                let cseq = msg.cseq()?;
                let refer_to = msg.refer_to()?.ok_or(SipError::MissingHeader("Refer-To"))?;
                let accepted = build_response_for_request(
                    msg,
                    202,
                    "Accepted",
                    Some(&self.config.local_tag),
                    Some(&self.config.local_contact),
                )?;
                step.outbound.push(SipMessage::Response(accepted));
                step.events.push(SipCallEvent::ReferRequested {
                    refer_to: refer_to.uri,
                    cseq: cseq.seq,
                });
            }
            SipMethod::Options => {
                let ok = build_response_for_request(
                    msg,
                    200,
                    "OK",
                    Some(&self.config.local_tag),
                    Some(&self.config.local_contact),
                )?;
                step.outbound.push(SipMessage::Response(ok));
            }
            SipMethod::Update => {
                if !matches!(
                    self.state(),
                    SipCallState::Ringing | SipCallState::Established
                ) {
                    return Err(SipError::InvalidState(format!(
                        "unexpected UPDATE in role {:?} state {:?}",
                        self.role(),
                        self.state()
                    )));
                }
                let ok = build_response_for_request(
                    msg,
                    200,
                    "OK",
                    Some(&self.config.local_tag),
                    Some(&self.config.local_contact),
                )?;
                step.outbound.push(SipMessage::Response(ok));
            }
            _ => {
                if self.state() != SipCallState::Established {
                    return Err(SipError::InvalidState(format!(
                        "unexpected {} in role {:?} state {:?}",
                        req.method,
                        self.role(),
                        self.state()
                    )));
                }
                let ok = build_response_for_request(
                    msg,
                    200,
                    "OK",
                    Some(&self.config.local_tag),
                    Some(&self.config.local_contact),
                )?;
                step.outbound.push(SipMessage::Response(ok));
            }
        }
        Ok(step)
    }

    fn handle_response(
        &mut self,
        resp: &SipResponse,
        msg: &SipMessage,
    ) -> Result<SipCallStep, SipError> {
        if self.state() == SipCallState::Terminated {
            return Err(SipError::InvalidState(format!(
                "session is Terminated; rejecting inbound {} response",
                resp.status_code
            )));
        }

        let mut step = SipCallStep::default();
        let cseq = msg.cseq()?;

        if cseq.method == SipMethod::Bye {
            if self.state() != SipCallState::Terminating {
                return Err(SipError::InvalidState(format!(
                    "unexpected BYE response ({}) in state {:?}",
                    resp.status_code,
                    self.state()
                )));
            }
            if resp.status_code >= 200 {
                let placeholder = CallPhase::Uac(UacPhase::Terminated {
                    call_id: String::new(),
                });
                let prev = std::mem::replace(&mut self.phase, placeholder);
                self.phase = prev.into_terminated();
                step.events.push(SipCallEvent::Terminated {
                    reason: format!("BYE completed ({})", resp.status_code),
                });
            }
            return Ok(step);
        }

        if cseq.method == SipMethod::Refer {
            if self.state() != SipCallState::Established {
                return Err(SipError::InvalidState(format!(
                    "unexpected REFER response ({}) in state {:?}",
                    resp.status_code,
                    self.state()
                )));
            }
            return Ok(step);
        }

        if cseq.method != SipMethod::Invite {
            return Err(SipError::InvalidState(format!(
                "unexpected {} response ({}) in role {:?} state {:?}",
                cseq.method,
                resp.status_code,
                self.role(),
                self.state()
            )));
        }

        // Only a UAC in Inviting or Ringing may process INVITE responses.
        if !matches!(
            self.phase,
            CallPhase::Uac(UacPhase::Inviting(_) | UacPhase::Ringing(_))
        ) {
            return Err(SipError::InvalidState(format!(
                "unexpected INVITE response ({}) in role {:?} state {:?}",
                resp.status_code,
                self.role(),
                self.state()
            )));
        }

        let placeholder = CallPhase::Uac(UacPhase::Terminated {
            call_id: String::new(),
        });
        let (mut pending, was_ringing) = match std::mem::replace(&mut self.phase, placeholder) {
            CallPhase::Uac(UacPhase::Inviting(p)) => (p, false),
            CallPhase::Uac(UacPhase::Ringing(p)) => (p, true),
            _ => unreachable!("checked above"),
        };

        let to_tag_opt = msg
            .to()
            .ok()
            .and_then(|to_hdr| to_hdr.tag().filter(|t| !t.is_empty()).map(str::to_owned));
        if let Some(ref tag) = to_tag_opt {
            pending.remote_tag = Some(tag.clone());
        }
        if let Ok(Some(contact)) = msg.contact() {
            pending.remote_contact = Some(contact.uri);
        }

        let restore_pending = |was_ringing: bool, p: Box<PendingUacInvite>| {
            if was_ringing {
                CallPhase::Uac(UacPhase::Ringing(p))
            } else {
                CallPhase::Uac(UacPhase::Inviting(p))
            }
        };

        match resp.status_code {
            100 => {
                self.phase = restore_pending(was_ringing, pending);
                step.events.push(SipCallEvent::Trying);
            }
            101..=199 => {
                let sdp = match msg.sdp_body() {
                    Ok(sdp) => sdp,
                    Err(err) => {
                        self.phase = restore_pending(was_ringing, pending);
                        return Err(err);
                    }
                };
                self.phase = CallPhase::Uac(UacPhase::Ringing(pending));
                step.events.push(SipCallEvent::Ringing { sdp });
            }
            200..=299 => {
                // RFC 3261 §12.1.1: 2xx INVITE responses MUST carry a non-empty To tag to
                // establish a confirmed dialog.
                let Some(confirmed_tag) = to_tag_opt else {
                    self.phase = restore_pending(was_ringing, pending);
                    return Err(SipError::Syntax {
                        context: "To",
                        detail: "2xx INVITE response missing required To tag parameter".to_owned(),
                    });
                };
                let sdp = match msg.sdp_body() {
                    Ok(sdp) => sdp,
                    Err(err) => {
                        self.phase = restore_pending(was_ringing, pending);
                        return Err(err);
                    }
                };
                let ack = self.build_ack_for_invite(
                    &pending.call_id,
                    &pending.remote_uri,
                    pending.remote_contact.as_ref(),
                    Some(confirmed_tag.as_str()),
                    cseq.seq,
                );
                let dialog = Box::new(ConfirmedDialog {
                    call_id: pending.call_id,
                    remote_uri: pending.remote_uri,
                    remote_contact: pending.remote_contact,
                    remote_tag: confirmed_tag,
                    remote_sdp: sdp.clone(),
                });
                self.phase = CallPhase::Uac(UacPhase::Established(dialog));
                step.outbound.push(SipMessage::Request(ack));
                step.events
                    .push(SipCallEvent::Established { remote_sdp: sdp });
            }
            401 | 407 => {
                // ACK the 401/407 response first (RFC 3261 §17.1.1.3).
                let ack = self.build_ack_for_invite(
                    &pending.call_id,
                    &pending.remote_uri,
                    pending.remote_contact.as_ref(),
                    pending.remote_tag.as_deref(),
                    cseq.seq,
                );
                step.outbound.push(SipMessage::Request(ack));

                let challenge_hdr = if resp.status_code == 401 {
                    msg.header("WWW-Authenticate")
                } else {
                    msg.header("Proxy-Authenticate")
                };

                if let (Some(raw_challenge), Some(creds)) =
                    (challenge_hdr, &self.config.credentials)
                    && pending.auth_retries < 2
                {
                    let challenge = match SipDigestChallenge::parse(raw_challenge) {
                        Ok(c) => c,
                        Err(err) => {
                            self.phase = CallPhase::Uac(UacPhase::Terminated {
                                call_id: pending.call_id,
                            });
                            return Err(err);
                        }
                    };
                    let target_uri = pending.remote_uri.to_string();
                    pending.auth_retries += 1;
                    let cnonce = format!("cnonce-{}", pending.auth_retries);
                    let auth = SipDigestAuth::respond(
                        &challenge,
                        &creds.username,
                        &creds.password,
                        SipMethod::Invite,
                        &target_uri,
                        &cnonce,
                        u32::from(pending.auth_retries),
                    );
                    let auth_hdr_name = if resp.status_code == 401 {
                        "Authorization"
                    } else {
                        "Proxy-Authorization"
                    };
                    let retry = self.build_invite_request(
                        &pending.call_id,
                        &pending.remote_uri,
                        pending.last_offer_sdp.as_ref(),
                        Some((auth_hdr_name, auth.to_header_value())),
                    );
                    pending.remote_contact = None;
                    pending.remote_tag = None;
                    self.phase = CallPhase::Uac(UacPhase::Inviting(pending));
                    step.outbound.push(retry);
                    step.events.push(SipCallEvent::AuthChallenge {
                        status_code: resp.status_code,
                        realm: challenge.realm,
                    });
                } else {
                    self.phase = CallPhase::Uac(UacPhase::Terminated {
                        call_id: pending.call_id,
                    });
                    step.events.push(SipCallEvent::Rejected {
                        status_code: resp.status_code,
                        reason_phrase: resp.reason_phrase.clone(),
                    });
                }
            }
            300..=699 => {
                let ack = self.build_ack_for_invite(
                    &pending.call_id,
                    &pending.remote_uri,
                    pending.remote_contact.as_ref(),
                    pending.remote_tag.as_deref(),
                    cseq.seq,
                );
                self.phase = CallPhase::Uac(UacPhase::Terminated {
                    call_id: pending.call_id,
                });
                step.outbound.push(SipMessage::Request(ack));
                step.events.push(SipCallEvent::Rejected {
                    status_code: resp.status_code,
                    reason_phrase: resp.reason_phrase.clone(),
                });
            }
            _ => {
                self.phase = restore_pending(was_ringing, pending);
            }
        }

        Ok(step)
    }

    fn next_branch(&mut self) -> String {
        self.branch_counter += 1;
        format!(
            "z9hG4bK-{}-{}",
            self.config.branch_prefix, self.branch_counter
        )
    }

    fn build_invite_request(
        &mut self,
        call_id: &str,
        target: &SipUri,
        offer_sdp: Option<&SessionDescription>,
        auth_header: Option<(&str, String)>,
    ) -> SipMessage {
        self.local_cseq += 1;
        let branch = self.next_branch();
        let via = SipVia::new(
            &self.config.transport,
            &self.config.via_host,
            self.config.via_port,
            branch,
        );
        let from = SipNameAddr::new(self.config.local_uri.clone()).with_tag(&self.config.local_tag);
        let to = SipNameAddr::new(target.clone());
        let cseq = SipCSeq {
            seq: self.local_cseq,
            method: SipMethod::Invite,
        };
        let mut req = SipRequest::new(SipMethod::Invite, target.clone())
            .with_header("Via", via.to_string())
            .with_header("Max-Forwards", "70")
            .with_header("From", from.to_string())
            .with_header("To", to.to_string())
            .with_header("Call-ID", call_id)
            .with_header("CSeq", cseq.to_string())
            .with_header(
                "Contact",
                SipNameAddr::new(self.config.local_contact.clone()).to_string(),
            );
        if let Some((hdr_name, hdr_val)) = auth_header {
            req = req.with_header(hdr_name, hdr_val);
        }
        if let Some(sdp) = offer_sdp {
            req = req.with_sdp(sdp);
        }
        SipMessage::Request(req)
    }

    fn build_ack_for_invite(
        &mut self,
        call_id: &str,
        remote_uri: &SipUri,
        remote_contact: Option<&SipUri>,
        remote_tag: Option<&str>,
        invite_cseq: u32,
    ) -> SipRequest {
        let target = remote_contact.unwrap_or(remote_uri).clone();
        let branch = self.next_branch();
        let via = SipVia::new(
            &self.config.transport,
            &self.config.via_host,
            self.config.via_port,
            branch,
        );
        let from = SipNameAddr::new(self.config.local_uri.clone()).with_tag(&self.config.local_tag);
        let mut to = SipNameAddr::new(remote_uri.clone());
        if let Some(tag) = remote_tag {
            to = to.with_tag(tag);
        }
        let cseq = SipCSeq {
            seq: invite_cseq,
            method: SipMethod::Ack,
        };
        SipRequest::new(SipMethod::Ack, target)
            .with_header("Via", via.to_string())
            .with_header("Max-Forwards", "70")
            .with_header("From", from.to_string())
            .with_header("To", to.to_string())
            .with_header("Call-ID", call_id)
            .with_header("CSeq", cseq.to_string())
    }

    fn build_in_dialog_request(
        &mut self,
        dialog: &ConfirmedDialog,
        method: SipMethod,
    ) -> SipRequest {
        let target = dialog
            .remote_contact
            .as_ref()
            .unwrap_or(&dialog.remote_uri)
            .clone();
        self.local_cseq += 1;
        let branch = self.next_branch();
        let via = SipVia::new(
            &self.config.transport,
            &self.config.via_host,
            self.config.via_port,
            branch,
        );
        let from = SipNameAddr::new(self.config.local_uri.clone()).with_tag(&self.config.local_tag);
        let to = SipNameAddr::new(dialog.remote_uri.clone()).with_tag(&dialog.remote_tag);
        let cseq = SipCSeq {
            seq: self.local_cseq,
            method,
        };
        SipRequest::new(method, target)
            .with_header("Via", via.to_string())
            .with_header("Max-Forwards", "70")
            .with_header("From", from.to_string())
            .with_header("To", to.to_string())
            .with_header("Call-ID", &dialog.call_id)
            .with_header("CSeq", cseq.to_string())
            .with_header(
                "Contact",
                SipNameAddr::new(self.config.local_contact.clone()).to_string(),
            )
    }

    fn build_invite_response(
        &self,
        pending: &PendingUasInvite,
        status_code: u16,
        reason_phrase: &str,
        include_to_tag: bool,
    ) -> SipResponse {
        let mut to = SipNameAddr::new(self.config.local_uri.clone());
        if include_to_tag {
            to = to.with_tag(&self.config.local_tag);
        }
        let mut resp = SipResponse::new(status_code, reason_phrase);
        for via in &pending.vias {
            resp = resp.with_header("Via", via.to_string());
        }
        resp = resp
            .with_header("From", pending.from.to_string())
            .with_header("To", to.to_string())
            .with_header("Call-ID", &pending.call_id)
            .with_header("CSeq", pending.cseq.to_string());
        if status_code >= 180 {
            resp = resp.with_header(
                "Contact",
                SipNameAddr::new(self.config.local_contact.clone()).to_string(),
            );
        }
        resp
    }
}

fn build_response_for_request(
    req: &SipMessage,
    status_code: u16,
    reason_phrase: &str,
    local_tag: Option<&str>,
    local_contact: Option<&SipUri>,
) -> Result<SipResponse, SipError> {
    let mut resp = SipResponse::new(status_code, reason_phrase);
    for via in req.headers_named("Via") {
        resp = resp.with_header("Via", via);
    }
    let from = req.from()?;
    let mut to = req.to()?;
    if to.tag().is_none()
        && let Some(tag) = local_tag
    {
        to = to.with_tag(tag);
    }
    resp = resp
        .with_header("From", from.to_string())
        .with_header("To", to.to_string())
        .with_header("Call-ID", req.call_id()?.0)
        .with_header("CSeq", req.cseq()?.to_string());
    if let Some(contact) = local_contact {
        resp = resp.with_header("Contact", SipNameAddr::new(contact.clone()).to_string());
    }
    Ok(resp)
}

// ===========================================================================
// Sans-I/O SIP REGISTER Client (RFC 3261 §10)
// ===========================================================================

/// Registration state of [`SipRegisterClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SipRegisterState {
    /// Not currently registered.
    Unregistered,
    /// `REGISTER` sent; awaiting challenge or `200 OK`.
    Registering,
    /// Registered until the deterministic caller-supplied timestamp `expires_at_secs`.
    Registered {
        /// Monotonic seconds timestamp at which registration expires.
        expires_at_secs: u64,
    },
    /// Registration failed with a non-recoverable error status.
    Failed {
        /// SIP error status code.
        status_code: u16,
    },
}

/// Configuration for [`SipRegisterClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipRegisterConfig {
    /// Registrar Request-URI (e.g. `sip:pbx.example.com`).
    pub registrar: SipUri,
    /// Address-of-Record URI (`From` and `To`, e.g. `sip:1001@pbx.example.com`).
    pub aor: SipUri,
    /// Local `Contact` URI.
    pub contact: SipUri,
    /// Local `Via` host.
    pub via_host: String,
    /// Optional local `Via` port.
    pub via_port: Option<u16>,
    /// SIP transport (`"UDP"`, `"TCP"`, `"TLS"`).
    pub transport: String,
    /// Deterministic `Call-ID` reused across registration refreshes.
    pub call_id: String,
    /// Deterministic local `From` tag.
    pub local_tag: String,
    /// Requested registration TTL in seconds (e.g. `3600`).
    pub expires_secs: u32,
    /// Optional Digest credentials.
    pub credentials: Option<SipCredentials>,
}

/// Output of [`SipRegisterClient::handle_response`].
#[derive(Debug, Clone, Default)]
pub struct SipRegisterStep {
    /// Follow-up authenticated `REGISTER` message, if a `401`/`407` challenge was answered.
    pub outbound: Option<SipMessage>,
    /// Updated registration state.
    pub state: Option<SipRegisterState>,
}

/// Pure sans-I/O RFC 3261 `REGISTER` client with Digest auth and deterministic refresh timing.
#[derive(Debug, Clone)]
pub struct SipRegisterClient {
    config: SipRegisterConfig,
    state: SipRegisterState,
    cseq: u32,
    branch_seq: u32,
    nc: u32,
}

impl SipRegisterClient {
    /// Creates a new [`SipRegisterClient`].
    #[must_use]
    pub fn new(config: SipRegisterConfig) -> Self {
        Self {
            config,
            state: SipRegisterState::Unregistered,
            cseq: 0,
            branch_seq: 0,
            nc: 0,
        }
    }

    /// Returns the current [`SipRegisterState`].
    #[must_use]
    pub const fn state(&self) -> SipRegisterState {
        self.state
    }

    /// Builds an initial or refresh `REGISTER` request.
    pub fn build_register(&mut self) -> SipMessage {
        self.state = SipRegisterState::Registering;
        self.build_register_internal(self.config.expires_secs, None)
    }

    /// Builds a de-registration (`Expires: 0`) `REGISTER` request.
    pub fn build_unregister(&mut self) -> SipMessage {
        self.state = SipRegisterState::Unregistered;
        self.build_register_internal(0, None)
    }

    /// Returns `true` when the registration is within `refresh_margin_secs` of expiring at
    /// caller-supplied `now_secs`.
    #[must_use]
    pub const fn needs_refresh(&self, now_secs: u64, refresh_margin_secs: u64) -> bool {
        match self.state {
            SipRegisterState::Registered { expires_at_secs } => {
                now_secs.saturating_add(refresh_margin_secs) >= expires_at_secs
            }
            SipRegisterState::Unregistered => true,
            SipRegisterState::Registering | SipRegisterState::Failed { .. } => false,
        }
    }

    /// Processes a registrar response at caller-supplied `now_secs`.
    pub fn handle_response(
        &mut self,
        msg: &SipMessage,
        now_secs: u64,
    ) -> Result<SipRegisterStep, SipError> {
        let SipMessage::Response(resp) = msg else {
            return Err(SipError::InvalidState(
                "SipRegisterClient only handles SIP responses".to_owned(),
            ));
        };

        let mut step = SipRegisterStep::default();
        match resp.status_code {
            200..=299 => {
                let granted_secs = msg
                    .contact()?
                    .and_then(|c| c.param("expires").and_then(|e| e.parse::<u64>().ok()))
                    .or_else(|| msg.header("Expires").and_then(|e| e.parse::<u64>().ok()))
                    .unwrap_or(u64::from(self.config.expires_secs));
                self.state = if granted_secs == 0 {
                    SipRegisterState::Unregistered
                } else {
                    SipRegisterState::Registered {
                        expires_at_secs: now_secs.saturating_add(granted_secs),
                    }
                };
                step.state = Some(self.state);
            }
            401 | 407 => {
                let hdr_name = if resp.status_code == 401 {
                    "WWW-Authenticate"
                } else {
                    "Proxy-Authenticate"
                };
                let auth_hdr = if resp.status_code == 401 {
                    "Authorization"
                } else {
                    "Proxy-Authorization"
                };
                if let (Some(raw), Some(creds)) = (msg.header(hdr_name), &self.config.credentials) {
                    let challenge = SipDigestChallenge::parse(raw)?;
                    self.nc += 1;
                    let cnonce = format!("reg-cnonce-{}", self.nc);
                    let digest_uri = self.config.registrar.to_string();
                    let auth = SipDigestAuth::respond(
                        &challenge,
                        &creds.username,
                        &creds.password,
                        SipMethod::Register,
                        &digest_uri,
                        &cnonce,
                        self.nc,
                    );
                    self.state = SipRegisterState::Registering;
                    step.outbound = Some(self.build_register_internal(
                        self.config.expires_secs,
                        Some((auth_hdr, auth.to_header_value())),
                    ));
                    step.state = Some(self.state);
                } else {
                    self.state = SipRegisterState::Failed {
                        status_code: resp.status_code,
                    };
                    step.state = Some(self.state);
                }
            }
            300..=699 => {
                self.state = SipRegisterState::Failed {
                    status_code: resp.status_code,
                };
                step.state = Some(self.state);
            }
            _ => {}
        }
        Ok(step)
    }

    fn build_register_internal(
        &mut self,
        expires: u32,
        auth: Option<(&str, String)>,
    ) -> SipMessage {
        self.cseq += 1;
        self.branch_seq += 1;
        let via = SipVia::new(
            &self.config.transport,
            &self.config.via_host,
            self.config.via_port,
            format!("z9hG4bK-reg-{}", self.branch_seq),
        );
        let from = SipNameAddr::new(self.config.aor.clone()).with_tag(&self.config.local_tag);
        let to = SipNameAddr::new(self.config.aor.clone());
        let cseq = SipCSeq {
            seq: self.cseq,
            method: SipMethod::Register,
        };
        let mut req = SipRequest::new(SipMethod::Register, self.config.registrar.clone())
            .with_header("Via", via.to_string())
            .with_header("Max-Forwards", "70")
            .with_header("From", from.to_string())
            .with_header("To", to.to_string())
            .with_header("Call-ID", self.config.call_id.clone())
            .with_header("CSeq", cseq.to_string())
            .with_header(
                "Contact",
                SipNameAddr::new(self.config.contact.clone()).to_string(),
            )
            .with_header("Expires", expires.to_string());
        if let Some((k, v)) = auth {
            req = req.with_header(k, v);
        }
        SipMessage::Request(req)
    }
}

// ===========================================================================
// Pure-Rust MD5 (RFC 1321) & SHA-256 (FIPS 180-4) for SIP Digest Auth
// ===========================================================================

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Pure-Rust RFC 1321 MD5 digest.
fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word =
                u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 digest.
fn sha256_digest(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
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

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().enumerate().take(16) {
            let off = i * 4;
            *word =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::description::media::MediaDescription;
    use crate::sdes::{SdesCryptoAttribute, SdesCryptoSuite, negotiate_sdes};

    #[test]
    fn md5_and_sha256_known_test_vectors() {
        // RFC 1321 MD5 test vectors
        assert_eq!(
            hex_lower(&md5_digest(b"")),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            hex_lower(&md5_digest(b"abc")),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            hex_lower(&md5_digest(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );

        // FIPS 180-4 SHA-256 test vectors
        assert_eq!(
            hex_lower(&sha256_digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_lower(&sha256_digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sip_digest_rfc2617_and_sha256_roundtrip() {
        // RFC 2617 §3.5 / RFC 7616 style verification.
        let md5_chal = SipDigestChallenge::parse(
            r#"Digest realm="atlanta.example.com", qop="auth", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41", algorithm=MD5"#,
        )
        .expect("parse MD5 challenge");
        let md5_auth = SipDigestAuth::respond(
            &md5_chal,
            "alice",
            "secret123",
            SipMethod::Invite,
            "sip:bob@biloxi.example.com",
            "0a4f113b",
            1,
        );
        let wire = md5_auth.to_header_value();
        let reparsed = SipDigestAuth::parse(&wire).expect("parse MD5 auth");
        assert!(reparsed.verify(&md5_chal, "secret123", SipMethod::Invite));
        assert!(!reparsed.verify(&md5_chal, "wrongpass", SipMethod::Invite));

        // RFC 7616 SHA-256 challenge.
        let sha_chal = SipDigestChallenge::parse(
            r#"Digest realm="pbx.rtci.dev", nonce="9f86d081884c7d659a2feaa0c55ad015", qop="auth", algorithm=SHA-256"#,
        )
        .expect("parse SHA-256 challenge");
        let sha_auth = SipDigestAuth::respond(
            &sha_chal,
            "trunk-user",
            "s3cr3t!",
            SipMethod::Register,
            "sip:pbx.rtci.dev",
            "deadbeef",
            1,
        );
        assert_eq!(sha_auth.response.len(), 64);
        assert!(sha_auth.verify(&sha_chal, "s3cr3t!", SipMethod::Register));
        assert!(!sha_auth.verify(&sha_chal, "s3cr3t!", SipMethod::Invite));
    }

    #[test]
    fn sip_message_parse_serialize_compact_headers_and_sdp() {
        let raw = concat!(
            "INVITE sip:bob@biloxi.example.com:5060;transport=udp SIP/2.0\r\n",
            "v: SIP/2.0/UDP 10.0.0.1:5060;branch=z9hG4bK776asdhds\r\n",
            "f: \"Alice\" <sip:alice@atlanta.example.com>;tag=1928301774\r\n",
            "t: <sip:bob@biloxi.example.com>\r\n",
            "i: a84b4c76e66710@pc33.atlanta.example.com\r\n",
            "CSeq: 314159 INVITE\r\n",
            "m: <sip:alice@10.0.0.1:5060>\r\n",
            "c: application/sdp\r\n",
            "l: 0\r\n",
            "\r\n"
        );
        let msg = SipMessage::parse(raw.as_bytes()).expect("parse compact SIP");
        assert_eq!(
            msg.via().unwrap().branch.as_deref(),
            Some("z9hG4bK776asdhds")
        );
        assert_eq!(msg.from().unwrap().display_name.as_deref(), Some("Alice"));
        assert_eq!(msg.from().unwrap().tag(), Some("1928301774"));
        assert_eq!(msg.cseq().unwrap().seq, 314_159);
        assert_eq!(msg.cseq().unwrap().method, SipMethod::Invite);
        assert_eq!(
            msg.call_id().unwrap().as_str(),
            "a84b4c76e66710@pc33.atlanta.example.com"
        );

        let wire = msg.to_bytes();
        let reparsed = SipMessage::parse(&wire).expect("reparse serialized SIP");
        assert_eq!(reparsed.cseq().unwrap(), msg.cseq().unwrap());
        assert_eq!(reparsed.from().unwrap(), msg.from().unwrap());
    }

    #[test]
    fn full_uac_uas_loopback_with_401_digest_sdes_sdp_refer_and_bye() {
        // Build UAC SDP offer containing two RFC 4568 SRTP-SDES suites.
        let offer_crypto_1 = SdesCryptoAttribute::new(
            1,
            SdesCryptoSuite::AesCm128HmacSha1_80,
            vec![0x10; 16],
            vec![0x20; 14],
        )
        .unwrap();
        let offer_crypto_2 = SdesCryptoAttribute::new(
            2,
            SdesCryptoSuite::AeadAes128Gcm,
            vec![0x30; 16],
            vec![0x40; 12],
        )
        .unwrap();
        let mut offer_sdp: SessionDescription =
            "v=0\r\no=- 100 1 IN IP4 192.0.2.10\r\ns=-\r\nt=0 0\r\n"
                .parse()
                .expect("base offer SDP");
        offer_sdp.media_descriptions.push(
            MediaDescription::new_jsep_media_description("audio".to_owned(), vec![])
                .with_codec(9, "G722".to_owned(), 8_000, 0, String::new())
                .with_codec(0, "PCMU".to_owned(), 8_000, 0, String::new())
                .with_sdes_crypto(&offer_crypto_1)
                .with_sdes_crypto(&offer_crypto_2),
        );

        let uac_cfg = SipCallConfig {
            local_uri: SipUri::new(Some("alice"), "atlanta.example.com", None),
            local_contact: SipUri::new(Some("alice"), "192.0.2.10", Some(5060)),
            via_host: "192.0.2.10".to_owned(),
            via_port: Some(5060),
            transport: "TLS".to_owned(),
            local_tag: "uac-tag-1".to_owned(),
            call_id: "call-42@atlanta.example.com".to_owned(),
            branch_prefix: "uac".to_owned(),
            credentials: Some(SipCredentials {
                username: "alice".to_owned(),
                password: "voice-ai-password".to_owned(),
            }),
        };
        let uas_cfg = SipCallConfig {
            local_uri: SipUri::new(Some("agent"), "pbx.example.com", None),
            local_contact: SipUri::new(Some("agent"), "198.51.100.20", Some(5061)),
            via_host: "198.51.100.20".to_owned(),
            via_port: Some(5061),
            transport: "TLS".to_owned(),
            local_tag: "uas-tag-9".to_owned(),
            call_id: String::new(),
            branch_prefix: "uas".to_owned(),
            credentials: None,
        };

        let mut uac =
            SipCallSession::new_uac(uac_cfg, SipUri::new(Some("agent"), "pbx.example.com", None));
        let mut uas = SipCallSession::new_uas(uas_cfg);

        // 1. UAC sends initial unauthenticated INVITE.
        let invite_1 = uac.start_invite(Some(&offer_sdp)).expect("start INVITE");
        assert_eq!(uac.state(), SipCallState::Inviting);
        let invite_1 = SipMessage::parse(&invite_1.to_bytes()).expect("wire roundtrip");

        // 2. Proxy/UAS issues 401 Unauthorized SHA-256 Digest challenge.
        let challenge = SipDigestChallenge {
            realm: "pbx.example.com".to_owned(),
            nonce: "nonce-abcdef123456".to_owned(),
            opaque: Some("op-1".to_owned()),
            qop: vec!["auth".to_owned()],
            algorithm: SipDigestAlgorithm::Sha256,
            stale: false,
        };
        let unauth_resp = SipMessage::Response(
            build_response_for_request(&invite_1, 401, "Unauthorized", Some("chal-tag"), None)
                .unwrap()
                .with_header("WWW-Authenticate", challenge.to_header_value()),
        );
        let auth_step = uac.handle_message(&unauth_resp).expect("handle 401");
        assert_eq!(auth_step.outbound.len(), 2); // ACK + authenticated INVITE
        assert!(matches!(
            auth_step.events[0],
            SipCallEvent::AuthChallenge {
                status_code: 401,
                ..
            }
        ));

        // Verify the authenticated INVITE's Authorization header against the challenge!
        let invite_2 = SipMessage::parse(&auth_step.outbound[1].to_bytes()).expect("wire INVITE 2");
        let parsed_auth = SipDigestAuth::parse(invite_2.header("Authorization").unwrap()).unwrap();
        assert!(parsed_auth.verify(&challenge, "voice-ai-password", SipMethod::Invite));

        // 3. UAS receives authenticated INVITE -> emits 100 Trying + IncomingInvite with SDES offer.
        let uas_step = uas.handle_message(&invite_2).expect("UAS handle INVITE");
        assert_eq!(uas.state(), SipCallState::Ringing);
        assert_eq!(uas_step.outbound.len(), 1);
        let trying = SipMessage::parse(&uas_step.outbound[0].to_bytes()).unwrap();
        assert!(matches!(trying, SipMessage::Response(ref r) if r.status_code == 100));

        // Feed 100 Trying to UAC.
        let uac_trying = uac.handle_message(&trying).unwrap();
        assert!(matches!(uac_trying.events[0], SipCallEvent::Trying));

        // 4. UAS sends 180 Ringing -> feed to UAC.
        let ringing = SipMessage::parse(&uas.send_ringing(None).unwrap().to_bytes()).unwrap();
        let uac_ringing = uac.handle_message(&ringing).unwrap();
        assert_eq!(uac.state(), SipCallState::Ringing);
        assert!(matches!(
            uac_ringing.events[0],
            SipCallEvent::Ringing { .. }
        ));

        // 5. UAS negotiates SRTP-SDES from the received SDP offer and sends 200 OK answer!
        let received_sdp = match &uas_step.events[0] {
            SipCallEvent::IncomingInvite { sdp: Some(s), .. } => s,
            other => panic!("expected IncomingInvite with SDP, got {other:?}"),
        };
        let offered_sdes = received_sdp.media_descriptions[0]
            .sdes_crypto_attributes()
            .unwrap();
        let selected_sdes = negotiate_sdes(
            &offered_sdes,
            &[
                SdesCryptoSuite::AeadAes128Gcm,
                SdesCryptoSuite::AesCm128HmacSha1_80,
            ],
        )
        .expect("negotiated AEAD_AES_128_GCM");
        assert_eq!(selected_sdes.tag, 2);
        let answer_sdes = selected_sdes
            .answer_with_key(vec![0xAA; 16], vec![0xBB; 12])
            .unwrap();
        let mut answer_sdp: SessionDescription =
            "v=0\r\no=- 200 1 IN IP4 198.51.100.20\r\ns=-\r\nt=0 0\r\n"
                .parse()
                .expect("base answer SDP");
        answer_sdp.media_descriptions.push(
            MediaDescription::new_jsep_media_description("audio".to_owned(), vec![])
                .with_codec(9, "G722".to_owned(), 8_000, 0, String::new())
                .with_sdes_crypto(&answer_sdes),
        );

        let ok_200 =
            SipMessage::parse(&uas.accept_invite(Some(&answer_sdp)).unwrap().to_bytes()).unwrap();
        let uac_est = uac.handle_message(&ok_200).unwrap();
        assert_eq!(uac.state(), SipCallState::Established);
        assert_eq!(uac_est.outbound.len(), 1); // ACK
        match &uac_est.events[0] {
            SipCallEvent::Established {
                remote_sdp: Some(sdp),
            } => {
                let remote_crypto = sdp.media_descriptions[0].sdes_crypto_attributes().unwrap();
                assert_eq!(remote_crypto.len(), 1);
                assert_eq!(remote_crypto[0].suite, SdesCryptoSuite::AeadAes128Gcm);
                assert_eq!(remote_crypto[0].master_key(), &[0xAA; 16]);
                assert_eq!(remote_crypto[0].master_salt(), &[0xBB; 12]);
            }
            other => panic!("expected Established with answer SDP, got {other:?}"),
        }

        // 6. Deliver ACK to UAS -> UAS becomes Established.
        let ack = SipMessage::parse(&uac_est.outbound[0].to_bytes()).unwrap();
        let uas_est = uas.handle_message(&ack).unwrap();
        assert_eq!(uas.state(), SipCallState::Established);
        assert!(matches!(
            uas_est.events[0],
            SipCallEvent::Established { .. }
        ));

        // 7. UAC initiates REFER blind transfer to sip:billing@pbx.example.com.
        let refer = SipMessage::parse(
            &uac.send_refer(SipUri::new(Some("billing"), "pbx.example.com", None))
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        let uas_refer = uas.handle_message(&refer).unwrap();
        assert!(matches!(
            uas_refer.events[0],
            SipCallEvent::ReferRequested { ref refer_to, .. }
            if refer_to.user.as_deref() == Some("billing")
        ));
        assert!(matches!(
            uas_refer.outbound[0],
            SipMessage::Response(ref r) if r.status_code == 202
        ));

        // 8. UAC sends BYE -> UAS replies 200 OK -> both Terminated.
        let bye = SipMessage::parse(&uac.send_bye().unwrap().to_bytes()).unwrap();
        assert_eq!(uac.state(), SipCallState::Terminating);
        let uas_bye = uas.handle_message(&bye).unwrap();
        assert_eq!(uas.state(), SipCallState::Terminated);
        let bye_ok = SipMessage::parse(&uas_bye.outbound[0].to_bytes()).unwrap();
        let uac_bye = uac.handle_message(&bye_ok).unwrap();
        assert_eq!(uac.state(), SipCallState::Terminated);
        assert!(matches!(uac_bye.events[0], SipCallEvent::Terminated { .. }));
    }

    #[test]
    fn sip_register_client_digest_challenge_and_deterministic_refresh() {
        let mut reg = SipRegisterClient::new(SipRegisterConfig {
            registrar: SipUri::new(None::<&str>, "sip.twilio.example", None),
            aor: SipUri::new(Some("agent01"), "sip.twilio.example", None),
            contact: SipUri::new(Some("agent01"), "203.0.113.5", Some(5060)),
            via_host: "203.0.113.5".to_owned(),
            via_port: Some(5060),
            transport: "UDP".to_owned(),
            call_id: "reg-1@203.0.113.5".to_owned(),
            local_tag: "reg-tag-1".to_owned(),
            expires_secs: 600,
            credentials: Some(SipCredentials {
                username: "agent01".to_owned(),
                password: "pw".to_owned(),
            }),
        });

        assert!(reg.needs_refresh(100, 60));
        let r1 = reg.build_register();
        assert_eq!(reg.state(), SipRegisterState::Registering);

        let challenge = SipDigestChallenge {
            realm: "sip.twilio.example".to_owned(),
            nonce: "regnonce1".to_owned(),
            opaque: None,
            qop: vec!["auth".to_owned()],
            algorithm: SipDigestAlgorithm::Md5,
            stale: false,
        };
        let resp_401 = SipMessage::Response(
            build_response_for_request(&r1, 401, "Unauthorized", Some("srv1"), None)
                .unwrap()
                .with_header("WWW-Authenticate", challenge.to_header_value()),
        );
        let step1 = reg.handle_response(&resp_401, 1_000).unwrap();
        let r2 = step1.outbound.expect("authenticated REGISTER");
        let auth = SipDigestAuth::parse(r2.header("Authorization").unwrap()).unwrap();
        assert!(auth.verify(&challenge, "pw", SipMethod::Register));

        let resp_200 = SipMessage::Response(
            build_response_for_request(&r2, 200, "OK", Some("srv1"), None)
                .unwrap()
                .with_header("Expires", "300"),
        );
        let step2 = reg.handle_response(&resp_200, 1_005).unwrap();
        assert_eq!(
            step2.state,
            Some(SipRegisterState::Registered {
                expires_at_secs: 1_305
            })
        );
        assert!(!reg.needs_refresh(1_200, 60));
        assert!(reg.needs_refresh(1_250, 60));

        let unreg = reg.build_unregister();
        assert_eq!(unreg.header("Expires"), Some("0"));
        assert_eq!(reg.state(), SipRegisterState::Unregistered);
    }

    fn make_test_cfg(user: &str, host: &str, tag: &str) -> SipCallConfig {
        SipCallConfig {
            local_uri: SipUri::new(Some(user), host, None),
            local_contact: SipUri::new(Some(user), host, Some(5060)),
            via_host: host.to_owned(),
            via_port: Some(5060),
            transport: "UDP".to_owned(),
            local_tag: tag.to_owned(),
            call_id: format!("call-{tag}@{host}"),
            branch_prefix: tag.to_owned(),
            credentials: None,
        }
    }

    #[test]
    fn b2_regression_sip_call_session_phase_guards_and_absorbing_terminated() {
        let mut uac = SipCallSession::new_uac(
            make_test_cfg("alice", "192.0.2.1", "uac1"),
            SipUri::new(Some("bob"), "198.51.100.2", None),
        );
        let mut uas = SipCallSession::new_uas(make_test_cfg("bob", "198.51.100.2", "uas1"));

        let invite = uac.start_invite(None).unwrap();
        let _ = uas.handle_message(&invite).unwrap();
        assert_eq!(uas.state(), SipCallState::Ringing);

        // 1. UAS must NOT transition to Established on ACK before accept_invite() (200 OK) is sent!
        let premature_ack = SipMessage::Request(
            SipRequest::new(
                SipMethod::Ack,
                SipUri::new(Some("bob"), "198.51.100.2", None),
            )
            .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-ack0")
            .with_header("From", "<sip:alice@192.0.2.1>;tag=uac1")
            .with_header("To", "<sip:bob@198.51.100.2>;tag=uas1")
            .with_header("Call-ID", uac.call_id())
            .with_header("CSeq", "1 ACK"),
        );
        assert!(matches!(
            uas.handle_message(&premature_ack),
            Err(SipError::InvalidState(_))
        ));
        assert_eq!(uas.state(), SipCallState::Ringing);

        // 2. UAC must reject 200 OK without a To;tag= (no Established with remote_tag == None!).
        let ok_no_tag = SipMessage::Response(
            SipResponse::new(200, "OK")
                .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-uac1-1")
                .with_header("From", "<sip:alice@192.0.2.1>;tag=uac1")
                .with_header("To", "<sip:bob@198.51.100.2>")
                .with_header("Call-ID", uac.call_id())
                .with_header("CSeq", "1 INVITE"),
        );
        assert!(matches!(
            uac.handle_message(&ok_no_tag),
            Err(SipError::Syntax { context: "To", .. })
        ));
        assert_eq!(uac.state(), SipCallState::Inviting);

        // 3. UAS must reject responses to INVITE.
        let ok_with_tag = uas.accept_invite(None).unwrap();
        assert!(matches!(
            uas.handle_message(&ok_with_tag),
            Err(SipError::InvalidState(_))
        ));
        // Double accept_invite is rejected (already AcceptedAwaitingAck).
        assert!(matches!(
            uas.accept_invite(None),
            Err(SipError::InvalidState(_))
        ));

        // 4. Complete dialog normally, then terminate -> 200 OK / REFER / BYE / CANCEL can NEVER revive Terminated!
        let uac_step = uac.handle_message(&ok_with_tag).unwrap();
        assert_eq!(uac.state(), SipCallState::Established);
        let ack = &uac_step.outbound[0];
        let _ = uas.handle_message(ack).unwrap();
        assert_eq!(uas.state(), SipCallState::Established);

        let bye = uac.send_bye().unwrap();
        let uas_bye = uas.handle_message(&bye).unwrap();
        assert_eq!(uas.state(), SipCallState::Terminated);
        let _ = uac.handle_message(&uas_bye.outbound[0]).unwrap();
        assert_eq!(uac.state(), SipCallState::Terminated);

        // Terminated is strictly absorbing for both UAC and UAS.
        assert!(matches!(
            uac.handle_message(&ok_with_tag),
            Err(SipError::InvalidState(_))
        ));
        assert_eq!(uac.state(), SipCallState::Terminated);
        assert!(matches!(
            uas.handle_message(&bye),
            Err(SipError::InvalidState(_))
        ));
        assert_eq!(uas.state(), SipCallState::Terminated);
    }

    #[test]
    fn b2_randomized_sip_call_session_state_machine_invariants() {
        let mut seed: u64 = 0xB2_5190_CAFE_BABE;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        let mut total_steps = 0usize;
        let refer_target = SipUri::new(Some("transfer"), "198.51.100.99", None);

        for round in 0..80usize {
            let is_uac = round % 2 == 0;
            let mut sess = if is_uac {
                SipCallSession::new_uac(
                    make_test_cfg("alice", "192.0.2.1", "uac"),
                    SipUri::new(Some("bob"), "198.51.100.2", None),
                )
            } else {
                SipCallSession::new_uas(make_test_cfg("bob", "198.51.100.2", "uas"))
            };

            let mut uas_accepted = false;
            let mut was_terminated = false;

            for step_i in 0..70u32 {
                total_steps += 1;
                let prev_state = sess.state();

                match next_u64() % 13 {
                    0 => {
                        let _ = sess.start_invite(None);
                    }
                    1 => {
                        let _ = sess.send_ringing(None);
                    }
                    2 => {
                        if sess.accept_invite(None).is_ok() {
                            uas_accepted = true;
                        }
                    }
                    3 => {
                        let _ = sess.send_bye();
                    }
                    4 => {
                        let _ = sess.send_refer(refer_target.clone());
                    }
                    5 => {
                        // Inbound INVITE (randomly with or without From tag)
                        let from = if (next_u64() & 1) == 0 {
                            "<sip:alice@192.0.2.1>;tag=rem-tag"
                        } else {
                            "<sip:alice@192.0.2.1>"
                        };
                        let msg = SipMessage::Request(
                            SipRequest::new(
                                SipMethod::Invite,
                                SipUri::new(Some("bob"), "198.51.100.2", None),
                            )
                            .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-1")
                            .with_header("From", from)
                            .with_header("To", "<sip:bob@198.51.100.2>")
                            .with_header("Call-ID", "fuzz-call-id")
                            .with_header("CSeq", "1 INVITE"),
                        );
                        let _ = sess.handle_message(&msg);
                    }
                    6 => {
                        // Inbound ACK
                        let msg = SipMessage::Request(
                            SipRequest::new(
                                SipMethod::Ack,
                                SipUri::new(Some("bob"), "198.51.100.2", None),
                            )
                            .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-2")
                            .with_header("From", "<sip:alice@192.0.2.1>;tag=rem-tag")
                            .with_header("To", "<sip:bob@198.51.100.2>;tag=uas")
                            .with_header("Call-ID", "fuzz-call-id")
                            .with_header("CSeq", "1 ACK"),
                        );
                        let res = sess.handle_message(&msg);
                        if !is_uac && !uas_accepted {
                            assert!(res.is_err());
                        }
                    }
                    7 => {
                        // Inbound 180 / 200 (randomly missing To tag) / 486 to INVITE
                        let (code, reason) = match next_u64() % 3 {
                            0 => (180, "Ringing"),
                            1 => (200, "OK"),
                            _ => (486, "Busy Here"),
                        };
                        let to = if (next_u64() & 1) == 0 {
                            "<sip:bob@198.51.100.2>;tag=srv-tag"
                        } else {
                            "<sip:bob@198.51.100.2>"
                        };
                        let msg = SipMessage::Response(
                            SipResponse::new(code, reason)
                                .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-1")
                                .with_header("From", "<sip:alice@192.0.2.1>;tag=uac")
                                .with_header("To", to)
                                .with_header("Call-ID", "call-uac@192.0.2.1")
                                .with_header("CSeq", "1 INVITE"),
                        );
                        let _ = sess.handle_message(&msg);
                    }
                    8 => {
                        // Inbound 200 OK to BYE
                        let msg = SipMessage::Response(
                            SipResponse::new(200, "OK")
                                .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-b")
                                .with_header("From", "<sip:alice@192.0.2.1>;tag=uac")
                                .with_header("To", "<sip:bob@198.51.100.2>;tag=srv-tag")
                                .with_header("Call-ID", "call-uac@192.0.2.1")
                                .with_header("CSeq", format!("{} BYE", step_i + 2)),
                        );
                        let _ = sess.handle_message(&msg);
                    }
                    9 => {
                        // Inbound BYE
                        let msg = SipMessage::Request(
                            SipRequest::new(
                                SipMethod::Bye,
                                SipUri::new(Some("bob"), "198.51.100.2", None),
                            )
                            .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-bye")
                            .with_header("From", "<sip:alice@192.0.2.1>;tag=rem-tag")
                            .with_header("To", "<sip:bob@198.51.100.2>;tag=uas")
                            .with_header("Call-ID", "fuzz-call-id")
                            .with_header("CSeq", "2 BYE"),
                        );
                        let _ = sess.handle_message(&msg);
                    }
                    10 => {
                        // Inbound CANCEL
                        let msg = SipMessage::Request(
                            SipRequest::new(
                                SipMethod::Cancel,
                                SipUri::new(Some("bob"), "198.51.100.2", None),
                            )
                            .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-1")
                            .with_header("From", "<sip:alice@192.0.2.1>;tag=rem-tag")
                            .with_header("To", "<sip:bob@198.51.100.2>")
                            .with_header("Call-ID", "fuzz-call-id")
                            .with_header("CSeq", "1 CANCEL"),
                        );
                        let _ = sess.handle_message(&msg);
                    }
                    _ => {
                        // Inbound REFER
                        let msg = SipMessage::Request(
                            SipRequest::new(
                                SipMethod::Refer,
                                SipUri::new(Some("bob"), "198.51.100.2", None),
                            )
                            .with_header("Via", "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK-ref")
                            .with_header("From", "<sip:alice@192.0.2.1>;tag=rem-tag")
                            .with_header("To", "<sip:bob@198.51.100.2>;tag=uas")
                            .with_header("Call-ID", "fuzz-call-id")
                            .with_header("CSeq", "3 REFER")
                            .with_header("Refer-To", "<sip:transfer@198.51.100.99>"),
                        );
                        let _ = sess.handle_message(&msg);
                    }
                }

                // Invariants verified after EVERY step:
                if was_terminated {
                    assert_eq!(
                        sess.state(),
                        SipCallState::Terminated,
                        "Terminated must be strictly absorbing (prev={prev_state:?})"
                    );
                }
                if sess.state() == SipCallState::Terminated {
                    was_terminated = true;
                }
                if sess.state() == SipCallState::Established {
                    match &sess.phase {
                        CallPhase::Uac(UacPhase::Established(d))
                        | CallPhase::Uas(UasPhase::Established(d)) => {
                            assert!(!d.remote_tag.is_empty());
                            assert!(!d.call_id.is_empty());
                        }
                        _ => panic!("Established state must carry ConfirmedDialog"),
                    }
                    if !is_uac {
                        assert!(
                            uas_accepted,
                            "UAS reached Established without accept_invite"
                        );
                    }
                }
            }
        }

        assert!(total_steps >= 5_000);
    }
}
