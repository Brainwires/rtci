//! Sans-I/O RTSP 1.0 client (RFC 2326) with TCP interleaved RTP/RTCP framing.
//!
//! Drives the standard `OPTIONS -> DESCRIBE -> SETUP (TCP interleaved) -> PLAY -> TEARDOWN`
//! state machine, parses SDP track metadata via [`sdp::SessionDescription`], supports HTTP Basic
//! authentication, and demuxes RFC 2326 §10.12 `$` interleaved binary frames directly into
//! [`IngestEvent::RtpPacket`].

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::{Bytes, BytesMut};
use rtp::packet::Packet;
use sdp::SessionDescription;
use shared::marshal::Unmarshal;

use crate::error::{IngestError, Result};
use crate::{IngestCodec, IngestEvent, IngestTrack};

/// Default User-Agent sent in RTSP requests.
const USER_AGENT: &str = "rtci-ingest/1.0";

/// Maximum accepted RTSP response header block size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Maximum accepted RTSP response body size (1 MiB).
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Maximum accepted RFC 2326 interleaved frame length (`u16::MAX`).
const MAX_INTERLEAVED_LEN: usize = u16::MAX as usize;

/// Maximum consecutive `401 Unauthorized` retries permitted when a server marks challenges
/// `stale=true`, preventing infinite auth-retry loops against a hostile or misconfigured server.
const MAX_STALE_DIGEST_RETRIES: u8 = 3;

/// Hash algorithm negotiated in an RFC 2617 / RFC 7616 HTTP Digest authentication challenge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RtspDigestAlgorithm {
    /// RFC 2617 `MD5` (default when `algorithm` parameter is omitted).
    Md5,
    /// RFC 2617 `MD5-sess`.
    Md5Sess,
    /// RFC 7616 `SHA-256`.
    Sha256,
    /// RFC 7616 `SHA-256-sess`.
    Sha256Sess,
}

impl RtspDigestAlgorithm {
    /// Parses a case-insensitive algorithm token from `WWW-Authenticate: Digest`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "MD5" => Ok(Self::Md5),
            "MD5-SESS" => Ok(Self::Md5Sess),
            "SHA-256" => Ok(Self::Sha256),
            "SHA-256-SESS" => Ok(Self::Sha256Sess),
            _ => Err(IngestError::RtspDigestAuth {
                reason: "unsupported Digest algorithm (expected MD5, MD5-sess, SHA-256, or SHA-256-sess)",
            }),
        }
    }

    /// Returns the wire `algorithm` parameter name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    fn hash_hex(self, input: &[u8]) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => hex_lower(&md5_digest(input)),
            Self::Sha256 | Self::Sha256Sess => hex_lower(&sha256_digest(input)),
        }
    }

    const fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }
}

/// Parsed RFC 2617 / RFC 7616 `WWW-Authenticate: Digest ...` challenge from an RTSP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspDigestChallenge {
    /// Protection realm (`realm="..."`).
    pub realm: String,
    /// Server-specified nonce (`nonce="..."`).
    pub nonce: String,
    /// Optional opaque server token (`opaque="..."`).
    pub opaque: Option<String>,
    /// Selected quality-of-protection mode (currently `"auth"` when offered by server).
    pub qop: Option<String>,
    /// Hash algorithm (`MD5`, `MD5-sess`, `SHA-256`, or `SHA-256-sess`).
    pub algorithm: RtspDigestAlgorithm,
    /// Whether the server flagged the previous nonce as stale (`stale=true`).
    pub stale: bool,
}

impl RtspDigestChallenge {
    /// Parses a `WWW-Authenticate` header value containing a `Digest` challenge.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::RtspDigestAuth`] if the header is not a Digest challenge or is
    /// missing required `realm` or `nonce` parameters.
    pub fn parse(header_value: &str) -> Result<Self> {
        let trimmed = header_value.trim();
        let rest = trimmed
            .strip_prefix("Digest ")
            .or_else(|| {
                let prefix = trimmed.get(..7)?;
                if prefix.eq_ignore_ascii_case("digest ") {
                    trimmed.get(7..)
                } else {
                    None
                }
            })
            .ok_or(IngestError::RtspDigestAuth {
                reason: "WWW-Authenticate header does not start with `Digest `",
            })?;

        let params = parse_digest_params(rest)?;
        let mut realm: Option<String> = None;
        let mut nonce: Option<String> = None;
        let mut opaque: Option<String> = None;
        let mut qop: Option<String> = None;
        let mut algorithm = RtspDigestAlgorithm::Md5;
        let mut stale = false;

        for (k, v) in params {
            match k.to_ascii_lowercase().as_str() {
                "realm" => realm = Some(v),
                "nonce" => nonce = Some(v),
                "opaque" => opaque = Some(v),
                "qop" => {
                    // Server may advertise a comma-separated list like "auth,auth-int".
                    if v.split(',').any(|t| t.trim().eq_ignore_ascii_case("auth")) {
                        qop = Some("auth".to_string());
                    } else if !v.trim().is_empty() {
                        return Err(IngestError::RtspDigestAuth {
                            reason: "unsupported Digest qop mode (only `auth` is supported)",
                        });
                    }
                }
                "algorithm" => {
                    algorithm = RtspDigestAlgorithm::parse(&v)?;
                }
                "stale" => {
                    stale = v.eq_ignore_ascii_case("true");
                }
                _ => {}
            }
        }

        let realm = realm.ok_or(IngestError::RtspDigestAuth {
            reason: "Digest challenge missing required `realm` parameter",
        })?;
        let nonce = nonce.ok_or(IngestError::RtspDigestAuth {
            reason: "Digest challenge missing required `nonce` parameter",
        })?;

        Ok(Self {
            realm,
            nonce,
            opaque,
            qop,
            algorithm,
            stale,
        })
    }
}

/// Credentials used for HTTP Basic and HTTP Digest (RFC 2617 / RFC 7616) authentication on RTSP requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspCredentials {
    /// Username for Basic / Digest auth.
    pub username: String,
    /// Password for Basic / Digest auth.
    pub password: String,
}

impl RtspCredentials {
    /// Formats the `Basic <base64>` Authorization header value.
    pub fn basic_header_value(&self) -> String {
        let raw = format!("{}:{}", self.username, self.password);
        format!("Basic {}", BASE64_STANDARD.encode(raw.as_bytes()))
    }

    /// Computes the RFC 2617 / RFC 7616 `Digest ...` `response` hex string for a request.
    #[must_use]
    pub fn compute_digest_response(
        &self,
        challenge: &RtspDigestChallenge,
        method: &str,
        uri: &str,
        nc: u32,
        cnonce: &str,
    ) -> String {
        let alg = challenge.algorithm;
        let a1_base = format!("{}:{}:{}", self.username, challenge.realm, self.password);
        let mut ha1 = alg.hash_hex(a1_base.as_bytes());
        if alg.is_sess() {
            let sess = format!("{ha1}:{}:{cnonce}", challenge.nonce);
            ha1 = alg.hash_hex(sess.as_bytes());
        }

        let a2 = format!("{method}:{uri}");
        let ha2 = alg.hash_hex(a2.as_bytes());

        if let Some(ref qop) = challenge.qop {
            let nc_hex = format!("{nc:08x}");
            let data = format!("{ha1}:{}:{nc_hex}:{cnonce}:{qop}:{ha2}", challenge.nonce);
            alg.hash_hex(data.as_bytes())
        } else {
            let data = format!("{ha1}:{}:{ha2}", challenge.nonce);
            alg.hash_hex(data.as_bytes())
        }
    }

    /// Formats the complete `Digest username="...", ...` Authorization header value.
    #[must_use]
    pub fn digest_header_value(
        &self,
        challenge: &RtspDigestChallenge,
        method: &str,
        uri: &str,
        nc: u32,
        cnonce: &str,
    ) -> String {
        let response = self.compute_digest_response(challenge, method, uri, nc, cnonce);
        let mut out = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\"",
            escape_quoted(&self.username),
            escape_quoted(&challenge.realm),
            escape_quoted(&challenge.nonce),
            escape_quoted(uri),
            response
        );
        if challenge.algorithm != RtspDigestAlgorithm::Md5 {
            let _ = write!(out, ", algorithm={}", challenge.algorithm.as_str());
        }
        if let Some(ref qop) = challenge.qop {
            let _ = write!(
                out,
                ", qop={qop}, nc={nc:08x}, cnonce=\"{}\"",
                escape_quoted(cnonce)
            );
        }
        if let Some(ref opaque) = challenge.opaque {
            let _ = write!(out, ", opaque=\"{}\"", escape_quoted(opaque));
        }
        out
    }
}

/// Current state of an [`RtspClient`] session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspState {
    /// Initial state before [`RtspClient::start`] has been called.
    Init,
    /// `OPTIONS` request queued; awaiting response.
    OptionsSent,
    /// `DESCRIBE` request queued; awaiting SDP response.
    DescribeSent,
    /// `SETUP` request queued for the given zero-based track index.
    SetupSent {
        /// Index into [`RtspClient::tracks`].
        track_index: usize,
    },
    /// `PLAY` request queued; awaiting response.
    PlaySent,
    /// Session is actively playing and demuxing interleaved RTP/RTCP frames.
    Playing,
    /// `TEARDOWN` request queued; awaiting response.
    TeardownSent,
    /// Session closed cleanly.
    Closed,
}

impl RtspState {
    const fn name(self) -> &'static str {
        match self {
            Self::Init => "Init",
            Self::OptionsSent => "OptionsSent",
            Self::DescribeSent => "DescribeSent",
            Self::SetupSent { .. } => "SetupSent",
            Self::PlaySent => "PlaySent",
            Self::Playing => "Playing",
            Self::TeardownSent => "TeardownSent",
            Self::Closed => "Closed",
        }
    }
}

/// Discovered RTSP media track paired with its control URI and TCP interleaved channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspTrackInfo {
    /// Common ingest track metadata.
    pub track: IngestTrack,
    /// Resolved `SETUP` control URI from SDP `a=control:`.
    pub control_uri: String,
    /// Interleaved channel ID carrying RTP packets (even).
    pub rtp_channel: u8,
    /// Interleaved channel ID carrying RTCP packets (odd).
    pub rtcp_channel: u8,
}

#[derive(Debug, Clone)]
struct PendingRtspRequest {
    method: String,
    uri: String,
    extra_headers: Vec<(String, String)>,
    digest_retried: bool,
}

#[derive(Debug, Clone)]
struct DigestState {
    challenge: RtspDigestChallenge,
    nc: u32,
    stale_retries: u8,
}

#[derive(Debug, Clone)]
struct RtspAuthState {
    credentials: RtspCredentials,
    digest: Option<DigestState>,
}

/// Sans-I/O RTSP 1.0 client (RFC 2326) with Basic and RFC 2617/7616 Digest authentication.
#[derive(Debug)]
pub struct RtspClient {
    url: String,
    aggregate_url: String,
    auth: Option<RtspAuthState>,
    digest_cnonce_override: Option<String>,
    last_request: Option<PendingRtspRequest>,
    state: RtspState,
    cseq: u32,
    session_id: Option<String>,
    www_authenticate: Option<String>,
    tracks: Vec<RtspTrackInfo>,
    recv_buf: BytesMut,
    transmit_queue: VecDeque<Bytes>,
    events: VecDeque<IngestEvent>,
    rtcp_packets_received: u64,
}

impl RtspClient {
    /// Creates a new RTSP client targeting `url` (must start with `rtsp://`).
    pub fn new(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("rtsp://") || url.len() <= "rtsp://".len() {
            return Err(IngestError::InvalidUrl {
                url,
                reason: "expected rtsp:// scheme with non-empty host",
            });
        }
        let after_scheme = &url["rtsp://".len()..];
        let host_part = after_scheme.split('/').next().unwrap_or("");
        if host_part.is_empty() {
            return Err(IngestError::InvalidUrl {
                url,
                reason: "missing host in RTSP URL",
            });
        }

        Ok(Self {
            aggregate_url: url.clone(),
            url,
            auth: None,
            digest_cnonce_override: None,
            last_request: None,
            state: RtspState::Init,
            cseq: 0,
            session_id: None,
            www_authenticate: None,
            tracks: Vec::new(),
            recv_buf: BytesMut::new(),
            transmit_queue: VecDeque::new(),
            events: VecDeque::new(),
            rtcp_packets_received: 0,
        })
    }

    /// Configures HTTP Basic / Digest authentication credentials for all RTSP requests.
    ///
    /// If the server responds with `401 Unauthorized` and a `WWW-Authenticate: Digest ...`
    /// challenge, [`RtspClient`] automatically computes the RFC 2617 / RFC 7616 Digest
    /// authorization header and retries the request.
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.auth = Some(RtspAuthState {
            credentials: RtspCredentials {
                username: username.into(),
                password: password.into(),
            },
            digest: None,
        });
        self
    }

    /// Configures an explicit deterministic `cnonce` string for HTTP Digest responses.
    #[must_use]
    pub fn with_digest_cnonce(mut self, cnonce: impl Into<String>) -> Self {
        self.digest_cnonce_override = Some(cnonce.into());
        self
    }

    /// Returns the active [`RtspDigestChallenge`] negotiated from a server `401`, if any.
    #[must_use]
    pub fn digest_challenge(&self) -> Option<&RtspDigestChallenge> {
        self.auth
            .as_ref()
            .and_then(|a| a.digest.as_ref())
            .map(|d| &d.challenge)
    }

    /// Returns the current protocol state.
    pub fn state(&self) -> RtspState {
        self.state
    }

    /// Returns the RTSP `Session` identifier negotiated during `SETUP`, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Returns the last `WWW-Authenticate` header received from the server, if any.
    pub fn www_authenticate(&self) -> Option<&str> {
        self.www_authenticate.as_deref()
    }

    /// Returns all tracks discovered from the `DESCRIBE` SDP response.
    pub fn tracks(&self) -> &[RtspTrackInfo] {
        &self.tracks
    }

    /// Returns the count of interleaved RTCP packets observed on odd channels.
    pub fn rtcp_packets_received(&self) -> u64 {
        self.rtcp_packets_received
    }

    /// Starts the RTSP session by queueing the initial `OPTIONS` request.
    pub fn start(&mut self) -> Result<()> {
        if self.state != RtspState::Init {
            return Err(IngestError::InvalidState {
                expected: "Init",
                actual: self.state.name(),
            });
        }
        let url = self.url.clone();
        self.enqueue_request("OPTIONS", &url, &[]);
        self.state = RtspState::OptionsSent;
        Ok(())
    }

    /// Queues a `TEARDOWN` request to cleanly terminate the RTSP session.
    pub fn teardown(&mut self) -> Result<()> {
        if matches!(self.state, RtspState::Init | RtspState::Closed) {
            return Err(IngestError::InvalidState {
                expected: "active RTSP session",
                actual: self.state.name(),
            });
        }
        let url = self.aggregate_url.clone();
        self.enqueue_request("TEARDOWN", &url, &[]);
        self.state = RtspState::TeardownSent;
        Ok(())
    }

    /// Feeds raw incoming TCP bytes from the RTSP server into the client.
    ///
    /// Supports arbitrary TCP segmentation (including 1-byte reads) across both RTSP response
    /// messages and RFC 2326 §10.12 `$` interleaved binary frames.
    pub fn feed(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.recv_buf.extend_from_slice(data);

        loop {
            if self.recv_buf.is_empty() {
                break;
            }

            if self.recv_buf[0] == b'$' {
                if !self.try_parse_interleaved()? {
                    break;
                }
            } else if !self.try_parse_response()? {
                break;
            }
        }

        Ok(())
    }

    /// Returns the next outbound RTSP request buffer ready to write to the TCP socket.
    pub fn poll_transmit(&mut self) -> Option<Bytes> {
        self.transmit_queue.pop_front()
    }

    /// Returns the next [`IngestEvent`] produced by the client.
    pub fn poll_event(&mut self) -> Option<IngestEvent> {
        self.events.pop_front()
    }

    fn enqueue_request(&mut self, method: &str, uri: &str, extra_headers: &[(&str, &str)]) {
        self.enqueue_request_inner(
            method,
            uri,
            extra_headers
                .iter()
                .map(|&(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            false,
        );
    }

    fn enqueue_request_inner(
        &mut self,
        method: &str,
        uri: &str,
        extra_headers: Vec<(String, String)>,
        digest_retried: bool,
    ) {
        self.cseq = self.cseq.wrapping_add(1);
        let mut req = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: {USER_AGENT}\r\n",
            self.cseq
        );
        if let Some(session) = &self.session_id {
            req.push_str(&format!("Session: {session}\r\n"));
        }
        if let Some(auth) = &mut self.auth {
            if let Some(digest) = &mut auth.digest {
                digest.nc = digest.nc.wrapping_add(1).max(1);
                let cnonce = self.digest_cnonce_override.clone().unwrap_or_else(|| {
                    let seed = format!("rtci:{}:{}", self.cseq, digest.challenge.nonce);
                    hex_lower(&sha256_digest(seed.as_bytes()))[..16].to_string()
                });
                let auth_val = auth.credentials.digest_header_value(
                    &digest.challenge,
                    method,
                    uri,
                    digest.nc,
                    &cnonce,
                );
                req.push_str(&format!("Authorization: {auth_val}\r\n"));
            } else {
                req.push_str(&format!(
                    "Authorization: {}\r\n",
                    auth.credentials.basic_header_value()
                ));
            }
        }
        for (name, value) in &extra_headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str("\r\n");
        self.last_request = Some(PendingRtspRequest {
            method: method.to_string(),
            uri: uri.to_string(),
            extra_headers,
            digest_retried,
        });
        self.transmit_queue.push_back(Bytes::from(req));
    }

    fn try_parse_interleaved(&mut self) -> Result<bool> {
        if self.state != RtspState::Playing {
            self.recv_buf.clear();
            return Err(IngestError::InvalidState {
                expected: "Playing",
                actual: self.state.name(),
            });
        }
        if self.recv_buf.len() < 4 {
            return Ok(false);
        }
        let channel = self.recv_buf[1];
        let length = usize::from(u16::from_be_bytes([self.recv_buf[2], self.recv_buf[3]]));
        if length > MAX_INTERLEAVED_LEN {
            return Err(IngestError::RtspInterleavedFrameTooLarge {
                length,
                max: MAX_INTERLEAVED_LEN,
            });
        }
        let total = 4 + length;
        if self.recv_buf.len() < total {
            return Ok(false);
        }

        let frame = self.recv_buf.split_to(total).freeze();
        let mut payload = frame.slice(4..);

        if channel.is_multiple_of(2) {
            if let Some(info) = self.tracks.iter().find(|t| t.rtp_channel == channel) {
                let packet = Packet::unmarshal(&mut payload)?;
                self.events.push_back(IngestEvent::RtpPacket {
                    track_id: info.track.track_id,
                    packet,
                });
            }
        } else {
            self.rtcp_packets_received = self.rtcp_packets_received.saturating_add(1);
        }

        Ok(true)
    }

    fn try_parse_response(&mut self) -> Result<bool> {
        // Verify prefix once we have enough bytes so malformed binary junk fails fast.
        let prefix = b"RTSP/";
        let check_len = self.recv_buf.len().min(prefix.len());
        if self.recv_buf[..check_len] != prefix[..check_len] {
            return Err(IngestError::RtspMalformedResponse {
                reason: "expected `RTSP/` response line or `$` interleaved frame",
            });
        }

        let Some(header_end_rel) = memchr::memmem::find(&self.recv_buf, b"\r\n\r\n") else {
            if self.recv_buf.len() > MAX_HEADER_BYTES {
                return Err(IngestError::RtspMalformedResponse {
                    reason: "RTSP response headers exceed maximum size",
                });
            }
            return Ok(false);
        };

        let header_str = std::str::from_utf8(&self.recv_buf[..header_end_rel])?;
        let parsed = parse_rtsp_response_headers(header_str)?;

        if parsed.content_length > MAX_BODY_BYTES {
            return Err(IngestError::FrameTooLarge {
                size: parsed.content_length,
                limit: MAX_BODY_BYTES,
            });
        }

        let body_start = header_end_rel + 4;
        let total_len = body_start + parsed.content_length;
        if self.recv_buf.len() < total_len {
            return Ok(false);
        }

        let raw = self.recv_buf.split_to(total_len).freeze();
        let body = raw.slice(body_start..total_len);
        self.handle_response(parsed, &body)?;
        Ok(true)
    }

    fn handle_response(&mut self, resp: RtspResponseHeaders, body: &[u8]) -> Result<()> {
        if matches!(self.state, RtspState::Init | RtspState::Closed) {
            return Err(IngestError::InvalidState {
                expected: "awaiting RTSP response",
                actual: self.state.name(),
            });
        }

        if let Some(auth) = resp.www_authenticate {
            self.www_authenticate = Some(auth);
        }

        if resp.status_code == 401
            && let Some(ref mut auth) = self.auth
            && let Some(www_auth) = self.www_authenticate.as_deref()
            && let Ok(challenge) = RtspDigestChallenge::parse(www_auth)
            && let Some(prev) = self.last_request.clone()
        {
            if !prev.digest_retried {
                auth.digest = Some(DigestState {
                    challenge,
                    nc: 0,
                    stale_retries: 0,
                });
                self.enqueue_request_inner(&prev.method, &prev.uri, prev.extra_headers, true);
                return Ok(());
            } else if challenge.stale {
                let stale_retries = auth.digest.as_ref().map_or(0, |d| d.stale_retries);
                if stale_retries < MAX_STALE_DIGEST_RETRIES {
                    auth.digest = Some(DigestState {
                        challenge,
                        nc: 0,
                        stale_retries: stale_retries + 1,
                    });
                    self.enqueue_request_inner(&prev.method, &prev.uri, prev.extra_headers, true);
                    return Ok(());
                }
                return Err(IngestError::RtspDigestAuth {
                    reason: "exceeded maximum stale Digest authentication retries",
                });
            }
        }

        if !(200..300).contains(&resp.status_code) {
            return Err(IngestError::RtspErrorStatus {
                status_code: resp.status_code,
                reason: resp.reason,
            });
        }

        // Successful 2xx resets the consecutive stale-nonce retry counter.
        if let Some(ref mut auth) = self.auth
            && let Some(ref mut digest) = auth.digest
        {
            digest.stale_retries = 0;
        }

        match self.state {
            RtspState::OptionsSent => {
                let url = self.url.clone();
                self.enqueue_request("DESCRIBE", &url, &[("Accept", "application/sdp")]);
                self.state = RtspState::DescribeSent;
            }
            RtspState::DescribeSent => {
                let sdp_text = std::str::from_utf8(body)?;
                let base_url = resp.content_base.as_deref().unwrap_or(&self.url);
                let (aggregate, tracks) = parse_describe_sdp(sdp_text, base_url)?;
                if tracks.is_empty() {
                    return Err(IngestError::RtspNoSupportedTracks);
                }

                self.aggregate_url = aggregate;
                for info in &tracks {
                    self.events
                        .push_back(IngestEvent::TrackDiscovered(info.track.clone()));
                }
                self.tracks = tracks;
                self.send_setup(0)?;
            }
            RtspState::SetupSent { track_index } => {
                if track_index >= self.tracks.len() {
                    return Err(IngestError::InvalidState {
                        expected: "valid SETUP track index",
                        actual: "out-of-bounds track index",
                    });
                }
                if let Some(session) = resp.session {
                    self.session_id = Some(session);
                }
                if let Some(transport) = resp.transport.as_deref()
                    && let Some((rtp_ch, rtcp_ch)) = parse_interleaved_channels(transport)
                    && let Some(info) = self.tracks.get_mut(track_index)
                {
                    info.rtp_channel = rtp_ch;
                    info.rtcp_channel = rtcp_ch;
                }

                let next_index = track_index + 1;
                if next_index < self.tracks.len() {
                    self.send_setup(next_index)?;
                } else {
                    let url = self.aggregate_url.clone();
                    self.enqueue_request("PLAY", &url, &[("Range", "npt=0.000-")]);
                    self.state = RtspState::PlaySent;
                }
            }
            RtspState::PlaySent => {
                self.state = RtspState::Playing;
            }
            RtspState::TeardownSent => {
                self.state = RtspState::Closed;
                self.events.push_back(IngestEvent::Closed);
            }
            RtspState::Playing => {
                // Allow unsolicited keepalive / GET_PARAMETER 200 OK responses while playing.
            }
            RtspState::Init | RtspState::Closed => {
                return Err(IngestError::InvalidState {
                    expected: "awaiting RTSP response",
                    actual: self.state.name(),
                });
            }
        }

        Ok(())
    }

    fn send_setup(&mut self, track_index: usize) -> Result<()> {
        let Some(info) = self.tracks.get(track_index) else {
            return Err(IngestError::InvalidState {
                expected: "valid SETUP track index",
                actual: "out-of-bounds track index",
            });
        };
        let control_uri = info.control_uri.clone();
        let rtp_ch = info.rtp_channel;
        let rtcp_ch = info.rtcp_channel;
        let transport = format!("RTP/AVP/TCP;unicast;interleaved={rtp_ch}-{rtcp_ch}");
        self.enqueue_request("SETUP", &control_uri, &[("Transport", &transport)]);
        self.state = RtspState::SetupSent { track_index };
        Ok(())
    }
}

#[derive(Debug)]
struct RtspResponseHeaders {
    status_code: u16,
    reason: String,
    _cseq: u32,
    session: Option<String>,
    transport: Option<String>,
    content_length: usize,
    content_base: Option<String>,
    www_authenticate: Option<String>,
}

fn parse_rtsp_response_headers(header_block: &str) -> Result<RtspResponseHeaders> {
    let mut lines = header_block.split("\r\n");
    let status_line = lines.next().ok_or(IngestError::RtspMalformedResponse {
        reason: "empty RTSP response",
    })?;

    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("RTSP/") {
        return Err(IngestError::RtspMalformedResponse {
            reason: "invalid RTSP version prefix in status line",
        });
    }
    let code_str = parts.next().ok_or(IngestError::RtspMalformedResponse {
        reason: "missing status code in RTSP status line",
    })?;
    let status_code = code_str
        .parse::<u16>()
        .map_err(|_| IngestError::RtspMalformedResponse {
            reason: "non-numeric status code in RTSP status line",
        })?;
    let reason = parts.next().unwrap_or("").trim().to_string();

    let mut cseq: Option<u32> = None;
    let mut session: Option<String> = None;
    let mut transport: Option<String> = None;
    let mut content_length: usize = 0;
    let mut content_base: Option<String> = None;
    let mut www_authenticate: Option<String> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(IngestError::RtspMalformedResponse {
                reason: "RTSP header line missing colon separator",
            });
        };
        let key = name.trim().to_ascii_lowercase();
        let val = val.trim();

        match key.as_str() {
            "cseq" => {
                cseq = Some(
                    val.parse::<u32>()
                        .map_err(|_| IngestError::RtspHeaderParse {
                            header: "CSeq",
                            value: val.to_string(),
                        })?,
                );
            }
            "session" => {
                let id = val.split(';').next().unwrap_or("").trim();
                if !id.is_empty() {
                    session = Some(id.to_string());
                }
            }
            "transport" => {
                transport = Some(val.to_string());
            }
            "content-length" => {
                content_length =
                    val.parse::<usize>()
                        .map_err(|_| IngestError::RtspHeaderParse {
                            header: "Content-Length",
                            value: val.to_string(),
                        })?;
            }
            "content-base" | "content-location" => {
                if content_base.is_none() && !val.is_empty() {
                    content_base = Some(val.to_string());
                }
            }
            "www-authenticate" => {
                www_authenticate = Some(val.to_string());
            }
            _ => {}
        }
    }

    let cseq = cseq.ok_or(IngestError::RtspMissingHeader { header: "CSeq" })?;

    Ok(RtspResponseHeaders {
        status_code,
        reason,
        _cseq: cseq,
        session,
        transport,
        content_length,
        content_base,
        www_authenticate,
    })
}

fn parse_interleaved_channels(transport: &str) -> Option<(u8, u8)> {
    for param in transport.split(';') {
        let param = param.trim();
        if let Some(val) = param
            .strip_prefix("interleaved=")
            .or_else(|| param.strip_prefix("INTERLEAVED="))
        {
            if let Some((a, b)) = val.split_once('-') {
                if let (Ok(rtp_ch), Ok(rtcp_ch)) = (a.trim().parse::<u8>(), b.trim().parse::<u8>())
                {
                    return Some((rtp_ch, rtcp_ch));
                }
            } else if let Ok(rtp_ch) = val.trim().parse::<u8>() {
                return Some((rtp_ch, rtp_ch.saturating_add(1)));
            }
        }
    }
    None
}

fn resolve_control_uri(base_url: &str, control: &str) -> String {
    let control = control.trim();
    if control.is_empty() || control == "*" {
        return base_url.to_string();
    }
    let lower = control.to_ascii_lowercase();
    if lower.starts_with("rtsp://") || lower.starts_with("rtsps://") {
        return control.to_string();
    }
    if base_url.ends_with('/') {
        format!("{base_url}{}", control.trim_start_matches('/'))
    } else {
        format!("{base_url}/{}", control.trim_start_matches('/'))
    }
}

fn parse_describe_sdp(sdp_text: &str, base_url: &str) -> Result<(String, Vec<RtspTrackInfo>)> {
    let mut cursor = Cursor::new(sdp_text.as_bytes());
    let desc = SessionDescription::unmarshal(&mut cursor)?;

    let session_control = desc
        .attribute("control")
        .map(|c| resolve_control_uri(base_url, c))
        .unwrap_or_else(|| base_url.to_string());

    let mut tracks = Vec::new();

    for media in &desc.media_descriptions {
        let codecs = media.codecs();

        // Walk formats in m-line order for deterministic track codec selection.
        let mut selected = None;
        for fmt in &media.media_name.formats {
            if let Ok(pt) = fmt.parse::<u8>()
                && let Some(codec) = codecs.get(&pt)
                && let Some(ingest_codec) = IngestCodec::from_sdp_name(&codec.name)
            {
                selected = Some((pt, ingest_codec, codec.clock_rate, codec.fmtp.clone()));
                break;
            }
        }

        let Some((payload_type, codec, clock_rate, fmtp)) = selected else {
            continue;
        };

        let track_id = tracks.len() as u8;
        let control_uri = media
            .attribute("control")
            .flatten()
            .map(|c| resolve_control_uri(&session_control, c))
            .unwrap_or_else(|| session_control.clone());

        let ssrc = media
            .attribute("ssrc")
            .flatten()
            .and_then(|v| v.split_whitespace().next())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0x5254_5300 + u32::from(track_id));

        let clock_rate = if clock_rate == 0 {
            codec.default_clock_rate()
        } else {
            clock_rate
        };

        let rtp_channel = track_index_channel(track_id, false);
        let rtcp_channel = track_index_channel(track_id, true);

        tracks.push(RtspTrackInfo {
            track: IngestTrack {
                track_id,
                codec,
                clock_rate,
                payload_type,
                ssrc,
                fmtp: if fmtp.is_empty() { None } else { Some(fmtp) },
            },
            control_uri,
            rtp_channel,
            rtcp_channel,
        });
    }

    Ok((session_control, tracks))
}

const fn track_index_channel(track_id: u8, is_rtcp: bool) -> u8 {
    let base = track_id.saturating_mul(2);
    if is_rtcp {
        base.saturating_add(1)
    } else {
        base
    }
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_digest_params(input: &str) -> Result<Vec<(String, String)>> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();

    while pos < bytes.len() {
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b',') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }

        let key_start = pos;
        while pos < bytes.len() && bytes[pos] != b'=' && bytes[pos] != b',' {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] != b'=' {
            return Err(IngestError::RtspDigestAuth {
                reason: "malformed Digest parameter (missing `=`)",
            });
        }
        let key = std::str::from_utf8(&bytes[key_start..pos])?
            .trim()
            .to_string();
        pos += 1; // skip '='

        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            out.push((key, String::new()));
            break;
        }

        let value = if bytes[pos] == b'"' {
            pos += 1;
            let mut val = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
                    val.push(bytes[pos + 1] as char);
                    pos += 2;
                } else if bytes[pos] == b'"' {
                    pos += 1;
                    closed = true;
                    break;
                } else {
                    val.push(bytes[pos] as char);
                    pos += 1;
                }
            }
            if !closed {
                return Err(IngestError::RtspDigestAuth {
                    reason: "unterminated quoted string in Digest challenge",
                });
            }
            val
        } else {
            let val_start = pos;
            while pos < bytes.len() && bytes[pos] != b',' {
                pos += 1;
            }
            std::str::from_utf8(&bytes[val_start..pos])?
                .trim()
                .to_string()
        };

        out.push((key, value));
    }

    Ok(out)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Pure-Rust RFC 1321 MD5 digest (used exclusively for RFC 2617 HTTP Digest compatibility).
fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xEFCD_AB89;
    let mut c0: u32 = 0x98BA_DCFE;
    let mut d0: u32 = 0x1032_5476;

    for chunk in padded.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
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

/// Pure-Rust FIPS 180-4 SHA-256 digest (for RFC 7616 HTTP Digest SHA-256).
fn sha256_digest(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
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
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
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
    for (i, &word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BufMut;
    use rtp::header::{Header, RTP_VERSION};
    use shared::marshal::Marshal;

    const SAMPLE_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=Camera Feed\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1;profile-level-id=42c01f\r\n\
a=control:trackID=0\r\n\
m=audio 0 RTP/AVP 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=control:trackID=1\r\n";

    fn interleaved_frame(channel: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + payload.len());
        out.put_u8(b'$');
        out.put_u8(channel);
        out.put_u16(payload.len() as u16);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn full_rtsp_session_with_split_tcp_interleaved_rtp() {
        let mut client = RtspClient::new("rtsp://127.0.0.1:8554/live/cam1")
            .unwrap()
            .with_credentials("admin", "secret");
        client.start().unwrap();
        assert_eq!(client.state(), RtspState::OptionsSent);

        // 1. OPTIONS request carries Basic auth header.
        let req1 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req1.starts_with("OPTIONS rtsp://127.0.0.1:8554/live/cam1 RTSP/1.0\r\n"));
        assert!(req1.contains("CSeq: 1\r\n"));
        assert!(req1.contains("Authorization: Basic YWRtaW46c2VjcmV0\r\n"));

        // Server responds to OPTIONS.
        client
            .feed(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nPublic: DESCRIBE, SETUP, TEARDOWN, PLAY\r\n\r\n")
            .unwrap();
        assert_eq!(client.state(), RtspState::DescribeSent);

        // 2. DESCRIBE request.
        let req2 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req2.starts_with("DESCRIBE rtsp://127.0.0.1:8554/live/cam1 RTSP/1.0\r\n"));
        assert!(req2.contains("Accept: application/sdp\r\n"));

        // Feed DESCRIBE response split across two TCP chunks.
        let describe_resp = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
            SAMPLE_SDP.len(),
            SAMPLE_SDP
        );
        let mid = describe_resp.len() / 2;
        client.feed(&describe_resp.as_bytes()[..mid]).unwrap();
        assert_eq!(client.state(), RtspState::DescribeSent);
        client.feed(&describe_resp.as_bytes()[mid..]).unwrap();
        assert_eq!(client.state(), RtspState::SetupSent { track_index: 0 });

        // Verify discovered tracks.
        let ev0 = client.poll_event().unwrap();
        let ev1 = client.poll_event().unwrap();
        match ev0 {
            IngestEvent::TrackDiscovered(t) => {
                assert_eq!(t.track_id, 0);
                assert_eq!(t.codec, IngestCodec::H264);
                assert_eq!(t.clock_rate, 90_000);
                assert_eq!(t.payload_type, 96);
            }
            other => panic!("expected video TrackDiscovered, got {other:?}"),
        }
        match ev1 {
            IngestEvent::TrackDiscovered(t) => {
                assert_eq!(t.track_id, 1);
                assert_eq!(t.codec, IngestCodec::Opus);
                assert_eq!(t.clock_rate, 48_000);
                assert_eq!(t.payload_type, 111);
            }
            other => panic!("expected audio TrackDiscovered, got {other:?}"),
        }

        // 3. SETUP track 0.
        let req3 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req3.starts_with("SETUP rtsp://127.0.0.1:8554/live/cam1/trackID=0 RTSP/1.0\r\n"));
        assert!(req3.contains("Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n"));

        client
            .feed(
                b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: SESS42;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
            )
            .unwrap();
        assert_eq!(client.session_id(), Some("SESS42"));
        assert_eq!(client.state(), RtspState::SetupSent { track_index: 1 });

        // 4. SETUP track 1 (with Session header).
        let req4 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req4.starts_with("SETUP rtsp://127.0.0.1:8554/live/cam1/trackID=1 RTSP/1.0\r\n"));
        assert!(req4.contains("Session: SESS42\r\n"));
        assert!(req4.contains("Transport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n"));

        client
            .feed(
                b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: SESS42\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n",
            )
            .unwrap();
        assert_eq!(client.state(), RtspState::PlaySent);

        // 5. PLAY request.
        let req5 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req5.starts_with("PLAY rtsp://127.0.0.1:8554/live/cam1 RTSP/1.0\r\n"));
        assert!(req5.contains("Session: SESS42\r\n"));

        // Build a real video RTP packet, an RTCP packet, and an audio RTP packet and feed
        // them right after PLAY 200 OK, fragmented 3 bytes at a time!
        let video_pkt = Packet {
            header: Header {
                version: RTP_VERSION,
                marker: true,
                payload_type: 96,
                sequence_number: 1001,
                timestamp: 90_000,
                ssrc: 0xDEAD_BEEF,
                ..Header::default()
            },
            payload: Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]),
        };
        let audio_pkt = Packet {
            header: Header {
                version: RTP_VERSION,
                marker: false,
                payload_type: 111,
                sequence_number: 500,
                timestamp: 48_000,
                ssrc: 0xCAFE_BABE,
                ..Header::default()
            },
            payload: Bytes::from_static(&[0xFC, 0x01, 0x02]),
        };

        let mut wire = Vec::new();
        wire.extend_from_slice(b"RTSP/1.0 200 OK\r\nCSeq: 5\r\nSession: SESS42\r\n\r\n");
        wire.extend_from_slice(&interleaved_frame(0, &video_pkt.marshal().unwrap()));
        wire.extend_from_slice(&interleaved_frame(1, &[0x80, 0xC8, 0x00, 0x01, 0, 0, 0, 0]));
        wire.extend_from_slice(&interleaved_frame(2, &audio_pkt.marshal().unwrap()));

        for chunk in wire.chunks(3) {
            client.feed(chunk).unwrap();
        }

        assert_eq!(client.state(), RtspState::Playing);
        assert_eq!(client.rtcp_packets_received(), 1);

        match client.poll_event().unwrap() {
            IngestEvent::RtpPacket { track_id, packet } => {
                assert_eq!(track_id, 0);
                assert_eq!(packet, video_pkt);
            }
            other => panic!("expected video RtpPacket, got {other:?}"),
        }
        match client.poll_event().unwrap() {
            IngestEvent::RtpPacket { track_id, packet } => {
                assert_eq!(track_id, 1);
                assert_eq!(packet, audio_pkt);
            }
            other => panic!("expected audio RtpPacket, got {other:?}"),
        }

        // 6. TEARDOWN.
        client.teardown().unwrap();
        let req6 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req6.starts_with("TEARDOWN rtsp://127.0.0.1:8554/live/cam1 RTSP/1.0\r\n"));
        client
            .feed(b"RTSP/1.0 200 OK\r\nCSeq: 6\r\nSession: SESS42\r\n\r\n")
            .unwrap();
        assert_eq!(client.state(), RtspState::Closed);
        assert_eq!(client.poll_event(), Some(IngestEvent::Closed));
    }

    #[test]
    fn rejects_malformed_url_and_error_status() {
        assert!(matches!(
            RtspClient::new("http://127.0.0.1/live"),
            Err(IngestError::InvalidUrl { .. })
        ));

        let mut client = RtspClient::new("rtsp://127.0.0.1:8554/live").unwrap();
        client.start().unwrap();
        let err = client
            .feed(b"RTSP/1.0 401 Unauthorized\r\nCSeq: 1\r\nWWW-Authenticate: Basic realm=\"cam\"\r\n\r\n")
            .unwrap_err();
        assert!(matches!(
            err,
            IngestError::RtspErrorStatus {
                status_code: 401,
                ..
            }
        ));
        assert_eq!(client.www_authenticate(), Some("Basic realm=\"cam\""));
    }

    #[test]
    fn rejects_malformed_response_bytes_without_panic() {
        let mut client = RtspClient::new("rtsp://127.0.0.1:8554/live").unwrap();
        client.start().unwrap();
        assert!(matches!(
            client.feed(b"GARBAGE_BYTES_NOT_RTSP"),
            Err(IngestError::RtspMalformedResponse { .. })
        ));
    }

    #[test]
    fn handles_content_base_channel_reassignment_and_missing_cseq() {
        let mut client = RtspClient::new("rtsp://127.0.0.1:8554/stream").unwrap();
        client.start().unwrap();
        let _ = client.poll_transmit();
        assert!(matches!(
            client.feed(b"RTSP/1.0 200 OK\r\nPublic: PLAY\r\n\r\n"),
            Err(IngestError::RtspMissingHeader { header: "CSeq" })
        ));

        let mut client = RtspClient::new("rtsp://127.0.0.1:8554/stream").unwrap();
        client.start().unwrap();
        let _ = client.poll_transmit();
        client.feed(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n").unwrap();
        let _ = client.poll_transmit();

        let single_sdp = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=control:video0\r\n";
        let resp = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Base: rtsp://127.0.0.1:8554/base/\r\nContent-Length: {}\r\n\r\n{}",
            single_sdp.len(),
            single_sdp
        );
        client.feed(resp.as_bytes()).unwrap();
        let setup_req = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(setup_req.starts_with("SETUP rtsp://127.0.0.1:8554/base/video0 RTSP/1.0\r\n"));

        // Server reassigns interleaved channels to 4-5.
        client
            .feed(
                b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: S9\r\nTransport: RTP/AVP/TCP;unicast;interleaved=4-5\r\n\r\n",
            )
            .unwrap();
        assert_eq!(client.tracks()[0].rtp_channel, 4);
        assert_eq!(client.tracks()[0].rtcp_channel, 5);

        let _ = client.poll_transmit();
        client
            .feed(b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: S9\r\n\r\n")
            .unwrap();
        let _ = client.poll_event(); // TrackDiscovered

        // Truncated RTP packet inside `$` frame on channel 4 yields RtpMarshal error.
        let bad_frame = interleaved_frame(4, &[0x80, 0x60]);
        assert!(matches!(
            client.feed(&bad_frame),
            Err(IngestError::RtpMarshal(_))
        ));
    }

    #[test]
    fn rtsp_digest_auth_rfc2617_and_rfc7616_official_vectors() {
        // 1. RFC 2617 §3.5 official MD5 test vector.
        let ch_2617 = RtspDigestChallenge::parse(
            "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
             opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
        )
        .unwrap();
        assert_eq!(ch_2617.algorithm, RtspDigestAlgorithm::Md5);
        assert_eq!(ch_2617.qop.as_deref(), Some("auth"));

        let creds_2617 = RtspCredentials {
            username: "Mufasa".into(),
            password: "Circle Of Life".into(),
        };
        let resp_2617 =
            creds_2617.compute_digest_response(&ch_2617, "GET", "/dir/index.html", 1, "0a4f113b");
        assert_eq!(resp_2617, "6629fae49393a05397450978507c4ef1");

        // 2. RFC 7616 §3.9.1 official SHA-256 test vector.
        let ch_7616 = RtspDigestChallenge::parse(
            "Digest realm=\"http-auth@example.org\", qop=\"auth, auth-int\", \
             algorithm=SHA-256, \
             nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\", \
             opaque=\"FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS\"",
        )
        .unwrap();
        assert_eq!(ch_7616.algorithm, RtspDigestAlgorithm::Sha256);

        let creds_7616 = RtspCredentials {
            username: "Mufasa".into(),
            password: "Circle of Life".into(),
        };
        let resp_7616 = creds_7616.compute_digest_response(
            &ch_7616,
            "GET",
            "/dir/index.html",
            1,
            "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
        );
        assert_eq!(
            resp_7616,
            "753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1"
        );
    }

    #[test]
    fn rtsp_client_automatic_401_digest_challenge_response_and_retry_limit() {
        let mut client = RtspClient::new("rtsp://10.0.0.5:554/Streaming/Channels/101")
            .unwrap()
            .with_credentials("admin", "HikPass123!")
            .with_digest_cnonce("deadbeef01");
        client.start().unwrap();
        let req1 = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(req1.contains("Authorization: Basic "));

        // Camera responds 401 with Digest challenge (no qop — typical Hikvision/Dahua).
        client
            .feed(
                b"RTSP/1.0 401 Unauthorized\r\nCSeq: 1\r\n\
                  WWW-Authenticate: Digest realm=\"IP Camera\", nonce=\"abc999\", algorithm=SHA-256, qop=\"auth\", opaque=\"cam1\"\r\n\r\n",
            )
            .unwrap();
        assert_eq!(client.state(), RtspState::OptionsSent);

        // Client automatically retries OPTIONS with Digest Authorization header (nc=00000001).
        let retry_req = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(
            retry_req
                .starts_with("OPTIONS rtsp://10.0.0.5:554/Streaming/Channels/101 RTSP/1.0\r\n")
        );
        assert!(retry_req.contains("CSeq: 2\r\n"));
        assert!(retry_req.contains("Authorization: Digest username=\"admin\""));
        assert!(retry_req.contains("algorithm=SHA-256"));
        assert!(retry_req.contains("nc=00000001"));
        assert!(retry_req.contains("cnonce=\"deadbeef01\""));
        assert!(retry_req.contains("opaque=\"cam1\""));

        // Server accepts OPTIONS -> client immediately sends DESCRIBE with nc=00000002!
        client.feed(b"RTSP/1.0 200 OK\r\nCSeq: 2\r\n\r\n").unwrap();
        assert_eq!(client.state(), RtspState::DescribeSent);
        let describe_req = String::from_utf8(client.poll_transmit().unwrap().to_vec()).unwrap();
        assert!(describe_req.starts_with("DESCRIBE "));
        assert!(describe_req.contains("Authorization: Digest "));
        assert!(describe_req.contains("nc=00000002"));

        // If a second 401 arrives with stale=false on a retried request, client surfaces 401 error
        // instead of looping infinitely.
        client
            .feed(
                b"RTSP/1.0 401 Unauthorized\r\nCSeq: 3\r\n\
                  WWW-Authenticate: Digest realm=\"IP Camera\", nonce=\"n2\"\r\n\r\n",
            )
            .unwrap();
        let _ = client.poll_transmit().unwrap();
        let err = client
            .feed(
                b"RTSP/1.0 401 Unauthorized\r\nCSeq: 4\r\n\
                  WWW-Authenticate: Digest realm=\"IP Camera\", nonce=\"n2\"\r\n\r\n",
            )
            .unwrap_err();
        assert!(matches!(
            err,
            IngestError::RtspErrorStatus {
                status_code: 401,
                ..
            }
        ));
    }

    #[test]
    fn b7_regression_gates_interleaved_rtp_to_playing_and_caps_stale_digest_retries() {
        let rtp_pkt = Packet {
            header: Header {
                version: RTP_VERSION,
                marker: true,
                payload_type: 96,
                sequence_number: 1,
                timestamp: 90_000,
                ssrc: 0x1122_3344,
                ..Header::default()
            },
            payload: Bytes::from_static(b"MEDIA"),
        };
        let rtp_frame = interleaved_frame(0, &rtp_pkt.marshal().unwrap());
        let rtcp_frame = interleaved_frame(1, &[0x80, 0xC8, 0x00, 0x01, 0, 0, 0, 0]);

        // 1. Interleaved `$` frames MUST be rejected in Init (and never increment RTCP or emit RTP).
        let mut client = RtspClient::new("rtsp://127.0.0.1:8554/cam").unwrap();
        assert!(matches!(
            client.feed(&rtp_frame),
            Err(IngestError::InvalidState {
                expected: "Playing",
                actual: "Init",
            })
        ));
        assert!(matches!(
            client.feed(&rtcp_frame),
            Err(IngestError::InvalidState {
                expected: "Playing",
                actual: "Init",
            })
        ));
        assert_eq!(client.rtcp_packets_received(), 0);
        assert!(client.poll_event().is_none());

        // 2. Hostile server returning repeated `401 stale=true` MUST terminate at MAX_STALE_DIGEST_RETRIES.
        let mut auth_client = RtspClient::new("rtsp://10.0.0.5:554/cam")
            .unwrap()
            .with_credentials("admin", "pw");
        auth_client.start().unwrap();
        let _ = auth_client.poll_transmit();

        // First 401 -> initial Digest retry (stale_retries = 0).
        // Next MAX_STALE_DIGEST_RETRIES 401s with stale=true -> allowed retries (1..=3).
        for i in 0..=MAX_STALE_DIGEST_RETRIES {
            let resp = format!(
                "RTSP/1.0 401 Unauthorized\r\nCSeq: {}\r\n\
                 WWW-Authenticate: Digest realm=\"cam\", nonce=\"n{i}\", stale=true\r\n\r\n",
                i + 1
            );
            auth_client.feed(resp.as_bytes()).unwrap();
            assert!(auth_client.poll_transmit().is_some());
        }
        // Next 401 stale=true exceeds cap -> MUST fail with RtspDigestAuth!
        let overflow = "RTSP/1.0 401 Unauthorized\r\nCSeq: 99\r\n\
                        WWW-Authenticate: Digest realm=\"cam\", nonce=\"n_overflow\", stale=true\r\n\r\n";
        assert!(matches!(
            auth_client.feed(overflow.as_bytes()),
            Err(IngestError::RtspDigestAuth { .. })
        ));
        assert!(auth_client.poll_transmit().is_none());

        // 3. Interleaved `$` frames MUST also be rejected in Closed!
        let mut closed_client = RtspClient::new("rtsp://127.0.0.1:8554/cam").unwrap();
        closed_client.start().unwrap();
        let _ = closed_client.poll_transmit();
        closed_client.teardown().unwrap();
        let _ = closed_client.poll_transmit();
        closed_client
            .feed(b"RTSP/1.0 200 OK\r\nCSeq: 2\r\n\r\n")
            .unwrap();
        assert_eq!(closed_client.state(), RtspState::Closed);
        let _ = closed_client.poll_event();
        assert!(matches!(
            closed_client.feed(&rtp_frame),
            Err(IngestError::InvalidState {
                expected: "Playing",
                actual: "Closed",
            })
        ));
        assert!(closed_client.poll_event().is_none());
    }

    #[test]
    fn b7_randomized_rtsp_client_state_machine_invariants() {
        let mut seed: u64 = 0xB7_5540_DEAD_BEEF;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        let rtp_pkt = Packet {
            header: Header {
                version: RTP_VERSION,
                marker: true,
                payload_type: 96,
                sequence_number: 7,
                timestamp: 90_000,
                ssrc: 0x1234,
                ..Header::default()
            },
            payload: Bytes::from_static(b"PAYLOAD"),
        };
        let rtp_frame = interleaved_frame(0, &rtp_pkt.marshal().unwrap());
        let rtcp_frame = interleaved_frame(1, &[0x80, 0xC8, 0x00, 0x01, 0, 0, 0, 0]);
        let describe_200 = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
            SAMPLE_SDP.len(),
            SAMPLE_SDP
        );

        let mut total_steps = 0usize;

        for round in 0..80usize {
            let mut client = RtspClient::new("rtsp://127.0.0.1:8554/live/cam").unwrap();
            if round % 2 == 0 {
                client = client.with_credentials("admin", "pw");
            }
            let mut cseq_resp = 0u32;

            for _ in 0..70 {
                total_steps += 1;
                let prev_state = client.state();
                let prev_rtcp = client.rtcp_packets_received();

                match next_u64() % 8 {
                    0 => {
                        let _ = client.start();
                    }
                    1 => {
                        let _ = client.teardown();
                    }
                    2 => {
                        cseq_resp += 1;
                        let resp = match prev_state {
                            RtspState::DescribeSent => describe_200.clone(),
                            RtspState::SetupSent { track_index } => format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq_resp}\r\nSession: S1\r\n\
                                 Transport: RTP/AVP/TCP;unicast;interleaved={}-{}\r\n\r\n",
                                track_index * 2,
                                track_index * 2 + 1
                            ),
                            _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq_resp}\r\n\r\n"),
                        };
                        let res = client.feed(resp.as_bytes());
                        if matches!(prev_state, RtspState::Init | RtspState::Closed) {
                            assert!(res.is_err());
                        }
                    }
                    3 => {
                        cseq_resp += 1;
                        let stale = if (next_u64() & 1) == 0 {
                            "true"
                        } else {
                            "false"
                        };
                        let resp = format!(
                            "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq_resp}\r\n\
                             WWW-Authenticate: Digest realm=\"cam\", nonce=\"n{cseq_resp}\", stale={stale}\r\n\r\n"
                        );
                        let _ = client.feed(resp.as_bytes());
                    }
                    4 => {
                        let res = client.feed(&rtp_frame);
                        if prev_state != RtspState::Playing {
                            assert!(res.is_err());
                        }
                    }
                    5 => {
                        let res = client.feed(&rtcp_frame);
                        if prev_state != RtspState::Playing {
                            assert!(res.is_err());
                            assert_eq!(client.rtcp_packets_received(), prev_rtcp);
                        }
                    }
                    6 => {
                        let _ = client.poll_transmit();
                    }
                    _ => {
                        let _ = client.poll_event();
                    }
                }

                // Invariants verified after EVERY step!
                if let RtspState::SetupSent { track_index } = client.state() {
                    assert!(track_index < client.tracks().len());
                }
                if round % 2 != 0 {
                    assert!(client.digest_challenge().is_none());
                }
                while let Some(ev) = client.poll_event() {
                    if matches!(ev, IngestEvent::RtpPacket { .. }) {
                        assert_eq!(client.state(), RtspState::Playing);
                    }
                }
            }
        }

        assert!(total_steps >= 5_000);
    }
}
