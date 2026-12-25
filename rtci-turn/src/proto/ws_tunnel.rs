//! Minimal sans-I/O RFC 6455 WebSocket binary-frame codec and HTTP Upgrade handshake helpers.
//!
//! Enables tunnelling STUN, TURN, and ChannelData frames through HTTP-only corporate proxies
//! over `wss://.../turn` with zero additional crate dependencies, zero ambient clock reads, and
//! `#![forbid(unsafe_code)]`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use crypto::{HashAlgorithm, RTCCrypto};

use crate::error::{Error, Result};

/// RFC 6455 §1.3 globally unique identifier concatenated with `Sec-WebSocket-Key`.
pub const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Default maximum WebSocket frame payload size accepted by [`decode_frame`] (256 KiB, comfortably
/// above TURN's 64 KiB maximum STUN / ChannelData frame size while bounding untrusted allocations).
pub const DEFAULT_MAX_WS_PAYLOAD: usize = 256 * 1024;

/// Maximum HTTP Upgrade header block accepted by [`parse_upgrade_request`] /
/// [`parse_upgrade_response`].
pub const MAX_UPGRADE_HEADER_BYTES: usize = 16 * 1024;

/// RFC 6455 §5.2 frame opcodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WsOpcode {
    /// Continuation frame (`0x0`).
    Continuation,
    /// UTF-8 text frame (`0x1`).
    Text,
    /// Binary frame (`0x2`) — used to carry STUN / TURN / ChannelData payloads.
    Binary,
    /// Connection close control frame (`0x8`).
    Close,
    /// Ping control frame (`0x9`).
    Ping,
    /// Pong control frame (`0xA`).
    Pong,
}

impl WsOpcode {
    /// Returns the 4-bit wire opcode value.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }

    /// Decodes a 4-bit wire opcode value.
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    /// Returns `true` if this is an RFC 6455 §5.5 control frame (`Close`, `Ping`, or `Pong`).
    #[must_use]
    pub const fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// A decoded RFC 6455 WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFrame {
    /// Whether the `FIN` bit was set (final fragment of a message).
    pub fin: bool,
    /// Frame opcode.
    pub opcode: WsOpcode,
    /// Whether the frame arrived masked on the wire (clients MUST mask, servers MUST NOT).
    pub masked: bool,
    /// Unmasked payload bytes.
    pub payload: Vec<u8>,
}

/// Encodes a single final (`FIN=1`) RFC 6455 frame with `opcode`, `payload`, and optional client
/// 4-byte `mask_key` (`Some` sets the `MASK` bit and XOR-masks the payload; `None` writes an
/// unmasked server-to-client frame).
#[must_use]
pub fn encode_frame(opcode: WsOpcode, payload: &[u8], mask_key: Option<[u8; 4]>) -> Vec<u8> {
    let len = payload.len();
    let header_len =
        2 + if len <= 125 {
            0
        } else if len <= usize::from(u16::MAX) {
            2
        } else {
            8
        } + if mask_key.is_some() { 4 } else { 0 };

    let mut out = Vec::with_capacity(header_len + len);
    // FIN = 1, RSV1..3 = 0, opcode in low 4 bits.
    out.push(0x80 | opcode.to_u8());

    let mask_bit = if mask_key.is_some() { 0x80 } else { 0x00 };
    if len <= 125 {
        out.push(mask_bit | (len as u8));
    } else if len <= usize::from(u16::MAX) {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }

    if let Some(key) = mask_key {
        out.extend_from_slice(&key);
        for (idx, &byte) in payload.iter().enumerate() {
            out.push(byte ^ key[idx & 3]);
        }
    } else {
        out.extend_from_slice(payload);
    }

    out
}

/// Encodes a single final (`FIN=1`) RFC 6455 binary frame (`opcode = 0x2`) carrying a STUN, TURN,
/// or ChannelData message.
///
/// Pass `mask_key = Some(key)` for client-to-server frames (RFC 6455 §5.1 requires client masking)
/// and `mask_key = None` for server-to-client frames.
#[must_use]
pub fn encode_binary_frame(payload: &[u8], mask_key: Option<[u8; 4]>) -> Vec<u8> {
    encode_frame(WsOpcode::Binary, payload, mask_key)
}

/// Decodes the next RFC 6455 frame from `buf` using [`DEFAULT_MAX_WS_PAYLOAD`] as the payload cap.
///
/// Returns:
/// - `Ok(None)` if `buf` does not yet contain a complete frame.
/// - `Ok(Some((frame, consumed)))` with the unmasked [`WsFrame`] and the number of bytes consumed
///   from the front of `buf`.
/// - `Err(Error::WebSocket(_))` on protocol violations (non-zero RSV bits, unknown opcode,
///   fragmented or oversized control frame, MSB set on 64-bit length, or payload exceeding the cap).
pub fn decode_frame(buf: &[u8]) -> Result<Option<(WsFrame, usize)>> {
    decode_frame_with_limit(buf, DEFAULT_MAX_WS_PAYLOAD)
}

/// Decodes the next RFC 6455 frame from `buf`, rejecting payloads longer than `max_payload`.
pub fn decode_frame_with_limit(buf: &[u8], max_payload: usize) -> Result<Option<(WsFrame, usize)>> {
    if buf.len() < 2 {
        return Ok(None);
    }

    let b0 = buf[0];
    let b1 = buf[1];
    let fin = (b0 & 0x80) != 0;
    let rsv = b0 & 0x70;
    if rsv != 0 {
        return Err(Error::WebSocket(format!(
            "non-zero reserved bits 0x{rsv:02x} without negotiated extension"
        )));
    }
    let opcode = WsOpcode::from_u8(b0 & 0x0F)
        .ok_or_else(|| Error::WebSocket(format!("unknown opcode 0x{:x}", b0 & 0x0F)))?;
    let masked = (b1 & 0x80) != 0;
    let len_code = b1 & 0x7F;

    let mut pos = 2usize;
    let payload_len: usize = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            if buf.len() < pos + 2 {
                return Ok(None);
            }
            let len = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
            pos += 2;
            usize::from(len)
        }
        127 => {
            if buf.len() < pos + 8 {
                return Ok(None);
            }
            let raw_len = u64::from_be_bytes([
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
                buf[pos + 4],
                buf[pos + 5],
                buf[pos + 6],
                buf[pos + 7],
            ]);
            // RFC 6455 §5.2: the most significant bit MUST be 0.
            if (raw_len & (1u64 << 63)) != 0 {
                return Err(Error::WebSocket(
                    "64-bit WebSocket payload length has MSB set".to_owned(),
                ));
            }
            pos += 8;
            usize::try_from(raw_len).map_err(|_| {
                Error::WebSocket("WebSocket payload length exceeds usize".to_owned())
            })?
        }
        _ => unreachable!("7-bit mask"),
    };

    if opcode.is_control() {
        if !fin {
            return Err(Error::WebSocket(
                "control frame MUST NOT be fragmented (FIN=0)".to_owned(),
            ));
        }
        if payload_len > 125 {
            return Err(Error::WebSocket(format!(
                "control frame payload length {payload_len} exceeds 125 bytes"
            )));
        }
    }

    if payload_len > max_payload {
        return Err(Error::WebSocket(format!(
            "WebSocket payload length {payload_len} exceeds limit {max_payload}"
        )));
    }

    let mask_key = if masked {
        if buf.len() < pos + 4 {
            return Ok(None);
        }
        let key = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        pos += 4;
        Some(key)
    } else {
        None
    };

    let Some(total_len) = pos.checked_add(payload_len) else {
        return Err(Error::WebSocket(
            "WebSocket frame length overflow".to_owned(),
        ));
    };
    if buf.len() < total_len {
        return Ok(None);
    }

    let mut payload = buf[pos..total_len].to_vec();
    if let Some(key) = mask_key {
        for (idx, byte) in payload.iter_mut().enumerate() {
            *byte ^= key[idx & 3];
        }
    }

    Ok(Some((
        WsFrame {
            fin,
            opcode,
            masked,
            payload,
        },
        total_len,
    )))
}

/// Computes the RFC 6455 §4.2.2 `Sec-WebSocket-Accept` value for `sec_websocket_key`:
/// `base64(SHA-1(sec_websocket_key || "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"))`.
pub fn compute_accept_key(sec_websocket_key: &str, crypto: &dyn RTCCrypto) -> Result<String> {
    let mut input = Vec::with_capacity(sec_websocket_key.len() + WS_ACCEPT_GUID.len());
    input.extend_from_slice(sec_websocket_key.trim().as_bytes());
    input.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
    let digest = crypto.hash(HashAlgorithm::Sha1, &input)?;
    Ok(BASE64.encode(digest))
}

fn ensure_no_crlf(field: &str, value: &str) -> Result<()> {
    if value.contains('\r') || value.contains('\n') {
        return Err(Error::WebSocket(format!(
            "CRLF injection rejected in WebSocket upgrade {field}"
        )));
    }
    Ok(())
}

/// Builds an RFC 6455 §4.1 client HTTP/1.1 WebSocket Upgrade request (e.g., for `wss://.../turn`).
pub fn build_upgrade_request(
    host: &str,
    path: &str,
    sec_websocket_key: &str,
    subprotocol: Option<&str>,
) -> Result<Vec<u8>> {
    ensure_no_crlf("host", host)?;
    ensure_no_crlf("path", path)?;
    ensure_no_crlf("Sec-WebSocket-Key", sec_websocket_key)?;
    if host.is_empty() || path.is_empty() || sec_websocket_key.is_empty() {
        return Err(Error::WebSocket(
            "host, path, and Sec-WebSocket-Key must be non-empty".to_owned(),
        ));
    }
    if !path.starts_with('/') {
        return Err(Error::WebSocket(
            "WebSocket request path must start with '/'".to_owned(),
        ));
    }
    let mut req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {sec_websocket_key}\r\n\
         Sec-WebSocket-Version: 13\r\n"
    );
    if let Some(proto) = subprotocol {
        ensure_no_crlf("Sec-WebSocket-Protocol", proto)?;
        if !proto.is_empty() {
            req.push_str("Sec-WebSocket-Protocol: ");
            req.push_str(proto);
            req.push_str("\r\n");
        }
    }
    req.push_str("\r\n");
    Ok(req.into_bytes())
}

/// Builds an RFC 6455 §4.2.2 server `HTTP/1.1 101 Switching Protocols` WebSocket Upgrade response.
pub fn build_upgrade_response(
    sec_websocket_key: &str,
    subprotocol: Option<&str>,
    crypto: &dyn RTCCrypto,
) -> Result<Vec<u8>> {
    ensure_no_crlf("Sec-WebSocket-Key", sec_websocket_key)?;
    let accept = compute_accept_key(sec_websocket_key, crypto)?;
    let mut resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n"
    );
    if let Some(proto) = subprotocol {
        ensure_no_crlf("Sec-WebSocket-Protocol", proto)?;
        if !proto.is_empty() {
            resp.push_str("Sec-WebSocket-Protocol: ");
            resp.push_str(proto);
            resp.push_str("\r\n");
        }
    }
    resp.push_str("\r\n");
    Ok(resp.into_bytes())
}

/// Parsed client WebSocket HTTP Upgrade request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsUpgradeRequest {
    /// Request path (for example `"/turn"`).
    pub path: String,
    /// `Host` header value, if supplied.
    pub host: Option<String>,
    /// Client's `Sec-WebSocket-Key` header value.
    pub sec_websocket_key: String,
    /// Optional `Sec-WebSocket-Protocol` header value.
    pub subprotocol: Option<String>,
    /// Number of bytes consumed from the input buffer (including `\r\n\r\n`).
    pub consumed: usize,
}

/// Parsed server WebSocket HTTP Upgrade response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsUpgradeResponse {
    /// Negotiated `Sec-WebSocket-Protocol`, if any.
    pub subprotocol: Option<String>,
    /// Number of bytes consumed from the input buffer (including `\r\n\r\n`).
    pub consumed: usize,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Parses an inbound client HTTP/1.1 WebSocket Upgrade request from `buf`.
///
/// Returns `Ok(None)` if the terminating `\r\n\r\n` has not arrived yet.
pub fn parse_upgrade_request(buf: &[u8]) -> Result<Option<WsUpgradeRequest>> {
    let Some(consumed) = find_header_end(buf) else {
        if buf.len() > MAX_UPGRADE_HEADER_BYTES {
            return Err(Error::WebSocket(
                "WebSocket upgrade request headers exceed limit".to_owned(),
            ));
        }
        return Ok(None);
    };
    if consumed > MAX_UPGRADE_HEADER_BYTES {
        return Err(Error::WebSocket(
            "WebSocket upgrade request headers exceed limit".to_owned(),
        ));
    }
    let text = std::str::from_utf8(&buf[..consumed - 4])?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| Error::WebSocket("missing HTTP request line".to_owned()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if method != "GET" || !version.starts_with("HTTP/1.1") || path.is_empty() {
        return Err(Error::WebSocket(format!(
            "invalid WebSocket upgrade request line: {request_line}"
        )));
    }

    let mut host = None;
    let mut upgrade_ok = false;
    let mut connection_ok = false;
    let mut version_ok = false;
    let mut sec_key = None;
    let mut subprotocol = None;

    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("host") {
                host = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("upgrade") {
                upgrade_ok = value.eq_ignore_ascii_case("websocket");
            } else if name.eq_ignore_ascii_case("connection") {
                connection_ok = value
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"));
            } else if name.eq_ignore_ascii_case("sec-websocket-version") {
                version_ok = value == "13";
            } else if name.eq_ignore_ascii_case("sec-websocket-key") {
                sec_key = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("sec-websocket-protocol") {
                subprotocol = Some(value.to_owned());
            }
        }
    }

    if !upgrade_ok || !connection_ok || !version_ok {
        return Err(Error::WebSocket(
            "missing or invalid Upgrade/Connection/Sec-WebSocket-Version headers".to_owned(),
        ));
    }
    let sec_websocket_key = sec_key
        .filter(|k| !k.is_empty())
        .ok_or_else(|| Error::WebSocket("missing Sec-WebSocket-Key header".to_owned()))?;

    Ok(Some(WsUpgradeRequest {
        path: path.to_owned(),
        host,
        sec_websocket_key,
        subprotocol,
        consumed,
    }))
}

/// Parses and validates an RFC 6455 server `101 Switching Protocols` response against
/// `expected_sec_websocket_key`.
///
/// Returns `Ok(None)` if the terminating `\r\n\r\n` has not arrived yet. Any bytes in `buf` at or
/// after `response.consumed` are already WebSocket frame bytes and should be preserved by the
/// caller.
pub fn parse_upgrade_response(
    buf: &[u8],
    expected_sec_websocket_key: &str,
    crypto: &dyn RTCCrypto,
) -> Result<Option<WsUpgradeResponse>> {
    let Some(consumed) = find_header_end(buf) else {
        if buf.len() > MAX_UPGRADE_HEADER_BYTES {
            return Err(Error::WebSocket(
                "WebSocket upgrade response headers exceed limit".to_owned(),
            ));
        }
        return Ok(None);
    };
    if consumed > MAX_UPGRADE_HEADER_BYTES {
        return Err(Error::WebSocket(
            "WebSocket upgrade response headers exceed limit".to_owned(),
        ));
    }
    let text = std::str::from_utf8(&buf[..consumed - 4])?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| Error::WebSocket("missing HTTP status line".to_owned()))?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let status_code = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") || status_code != "101" {
        return Err(Error::WebSocket(format!(
            "WebSocket upgrade rejected: {status_line}"
        )));
    }

    let mut upgrade_ok = false;
    let mut connection_ok = false;
    let mut accept_header = None;
    let mut subprotocol = None;

    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("upgrade") {
                upgrade_ok = value.eq_ignore_ascii_case("websocket");
            } else if name.eq_ignore_ascii_case("connection") {
                connection_ok = value
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"));
            } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
                accept_header = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("sec-websocket-protocol") {
                subprotocol = Some(value.to_owned());
            }
        }
    }

    if !upgrade_ok || !connection_ok {
        return Err(Error::WebSocket(
            "missing Upgrade or Connection header in 101 response".to_owned(),
        ));
    }
    let expected_accept = compute_accept_key(expected_sec_websocket_key, crypto)?;
    let given_accept = accept_header.ok_or_else(|| {
        Error::WebSocket("missing Sec-WebSocket-Accept header in 101 response".to_owned())
    })?;
    if !crypto::constant_time_eq(given_accept.as_bytes(), expected_accept.as_bytes()) {
        return Err(Error::WebSocket("Sec-WebSocket-Accept mismatch".to_owned()));
    }

    Ok(Some(WsUpgradeResponse {
        subprotocol,
        consumed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_vector() {
        let provider = crypto::default_provider().expect("built-in crypto provider");
        // Official RFC 6455 §1.3 / §4.2.2 test vector.
        let accept = compute_accept_key("dGhlIHNhbXBsZSBub25jZQ==", provider.crypto()).unwrap();
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn binary_frame_roundtrip_7bit_16bit_64bit_masked_and_unmasked() {
        let mask = [0x37, 0xFA, 0x21, 0x3D];
        for payload_len in [0usize, 5, 125, 126, 1024, 65_535, 65_536, 70_000] {
            let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
            for mask_key in [None, Some(mask)] {
                let wire = encode_binary_frame(&payload, mask_key);
                // Partial slices return Ok(None).
                if wire.len() > 1 {
                    assert_eq!(decode_frame(&wire[..wire.len() - 1]).unwrap(), None);
                }
                let (frame, consumed) = decode_frame(&wire).unwrap().expect("complete frame");
                assert_eq!(consumed, wire.len());
                assert!(frame.fin);
                assert_eq!(frame.opcode, WsOpcode::Binary);
                assert_eq!(frame.masked, mask_key.is_some());
                assert_eq!(frame.payload, payload);
            }
        }
    }

    #[test]
    fn control_frames_ping_pong_close_detected_and_validated() {
        let ping = encode_frame(WsOpcode::Ping, b"hb", Some([1, 2, 3, 4]));
        let (f, n) = decode_frame(&ping).unwrap().unwrap();
        assert_eq!(n, ping.len());
        assert_eq!(f.opcode, WsOpcode::Ping);
        assert_eq!(f.payload, b"hb");

        let pong = encode_frame(WsOpcode::Pong, b"hb", None);
        let (f, _) = decode_frame(&pong).unwrap().unwrap();
        assert_eq!(f.opcode, WsOpcode::Pong);

        let close = encode_frame(WsOpcode::Close, &[0x03, 0xE8], None);
        let (f, _) = decode_frame(&close).unwrap().unwrap();
        assert_eq!(f.opcode, WsOpcode::Close);
        assert_eq!(f.payload, &[0x03, 0xE8]);

        // Fragmented control frame (FIN=0, Ping) must be rejected.
        let bad_fragmented_ping = [0x09u8, 0x00];
        assert!(decode_frame(&bad_fragmented_ping).is_err());

        // Control frame with length 126 must be rejected.
        let mut oversized_ping = vec![0x89u8, 126, 0, 126];
        oversized_ping.extend_from_slice(&[0u8; 126]);
        assert!(decode_frame(&oversized_ping).is_err());
    }

    #[test]
    fn upgrade_handshake_roundtrip_preserves_trailing_ws_frame() {
        let provider = crypto::default_provider().expect("built-in crypto provider");
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let req =
            build_upgrade_request("turn.example.com:443", "/turn", key, Some("stun.turn")).unwrap();
        let parsed_req = parse_upgrade_request(&req).unwrap().expect("full request");
        assert_eq!(parsed_req.path, "/turn");
        assert_eq!(parsed_req.host.as_deref(), Some("turn.example.com:443"));
        assert_eq!(parsed_req.sec_websocket_key, key);
        assert_eq!(parsed_req.subprotocol.as_deref(), Some("stun.turn"));
        assert_eq!(parsed_req.consumed, req.len());

        let mut resp = build_upgrade_response(
            &parsed_req.sec_websocket_key,
            Some("stun.turn"),
            provider.crypto(),
        )
        .unwrap();
        let trailing_frame = encode_binary_frame(b"STUN_BYTES", None);
        resp.extend_from_slice(&trailing_frame);

        let parsed_resp = parse_upgrade_response(&resp, key, provider.crypto())
            .unwrap()
            .expect("full response");
        assert_eq!(parsed_resp.subprotocol.as_deref(), Some("stun.turn"));

        let (frame, consumed) = decode_frame(&resp[parsed_resp.consumed..])
            .unwrap()
            .expect("trailing ws frame");
        assert_eq!(consumed, trailing_frame.len());
        assert_eq!(frame.opcode, WsOpcode::Binary);
        assert_eq!(frame.payload, b"STUN_BYTES");
    }
}
