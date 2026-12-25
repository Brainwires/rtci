//! Pure sans-I/O enterprise proxy traversal state machines for TURN clients:
//!
//! * [`HttpConnectProxy`] — HTTP/1.1 `CONNECT` tunnel client (RFC 9110 §9.3.6) with optional
//!   `Proxy-Authorization: Basic` credentials and trailing-byte preservation after `\r\n\r\n`.
//! * [`Socks5Proxy`] — SOCKS5 client (RFC 1928) with RFC 1929 username/password authentication,
//!   supporting both `CONNECT` (TCP) and `UDP ASSOCIATE`, plus RFC 1928 §7 UDP datagram header
//!   encoding/decoding ([`encode_socks5_udp_datagram`], [`decode_socks5_udp_datagram`]) for IPv4,
//!   IPv6, and domain names.
//!
//! Both state machines perform zero I/O, zero ambient clock reads, and `#![forbid(unsafe_code)]`.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::error::{Error, Result};

/// Maximum HTTP `CONNECT` response header block buffered before rejecting as oversized.
pub const MAX_HTTP_CONNECT_HEADER_BYTES: usize = 16 * 1024;

/// Username/password credentials for HTTP `CONNECT` (`Basic`) or SOCKS5 (RFC 1929).
///
/// The password is redacted from [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyCredentials {
    /// Proxy username.
    pub username: String,
    /// Proxy password.
    pub password: String,
}

impl ProxyCredentials {
    /// Creates new proxy credentials.
    #[must_use]
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

impl fmt::Debug for ProxyCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyCredentials")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

// ============================================================================
// HTTP CONNECT Proxy (RFC 9110 §9.3.6)
// ============================================================================

/// Current state of an [`HttpConnectProxy`] handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpConnectState {
    /// Ready to emit the `CONNECT` request via [`HttpConnectProxy::build_request`].
    Initial,
    /// Request emitted; waiting for the proxy's HTTP status response.
    WaitingResponse,
    /// Proxy returned `2xx`; tunnel is established and raw TLS/TURN bytes may flow.
    Established,
    /// Proxy returned `407 Proxy Authentication Required`.
    AuthRequired,
    /// Proxy rejected the `CONNECT` with another non-2xx HTTP status code.
    Failed(u16),
}

/// Outcome of feeding bytes from the proxy socket into [`HttpConnectProxy::feed`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpConnectResult {
    /// The terminating `\r\n\r\n` has not arrived yet; feed more bytes.
    NeedMoreData,
    /// The proxy returned `2xx` and the tunnel is open. `trailing` holds any bytes that arrived
    /// immediately after `\r\n\r\n` (for example, an early TLS ServerHello or TURN frame) and
    /// MUST be forwarded to the tunnelled protocol layer.
    Established {
        /// Bytes received after the HTTP response header terminator `\r\n\r\n`.
        trailing: Vec<u8>,
    },
    /// The proxy returned `407 Proxy Authentication Required`.
    AuthRequired {
        /// HTTP status code (`407`).
        status: u16,
        /// HTTP reason phrase.
        reason: String,
    },
    /// The proxy rejected the `CONNECT` with a non-2xx, non-407 HTTP status code.
    Rejected {
        /// HTTP status code.
        status: u16,
        /// HTTP reason phrase.
        reason: String,
    },
}

/// Pure sans-I/O HTTP/1.1 `CONNECT` proxy client (RFC 9110 §9.3.6).
#[derive(Debug, Clone)]
pub struct HttpConnectProxy {
    target_host: String,
    target_port: u16,
    credentials: Option<ProxyCredentials>,
    extra_headers: Vec<(String, String)>,
    state: HttpConnectState,
    buf: Vec<u8>,
}

impl HttpConnectProxy {
    /// Creates an HTTP `CONNECT` handshake state machine targeting `target_host:target_port`.
    #[must_use]
    pub fn new(target_host: impl Into<String>, target_port: u16) -> Self {
        Self {
            target_host: target_host.into(),
            target_port,
            credentials: None,
            extra_headers: Vec::new(),
            state: HttpConnectState::Initial,
            buf: Vec::new(),
        }
    }

    /// Configures `Proxy-Authorization: Basic` credentials.
    #[must_use]
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.credentials = Some(ProxyCredentials::new(username, password));
        self
    }

    /// Adds an extra request header (for example `User-Agent`).
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// Returns the current handshake state.
    #[must_use]
    pub fn state(&self) -> HttpConnectState {
        self.state
    }

    /// Builds the RFC 9110 §9.3.6 `CONNECT host:port HTTP/1.1` request bytes and transitions to
    /// [`HttpConnectState::WaitingResponse`].
    pub fn build_request(&mut self) -> Result<Vec<u8>> {
        if self.target_host.is_empty()
            || self.target_host.contains('\r')
            || self.target_host.contains('\n')
            || self.target_host.contains(' ')
        {
            return Err(Error::Proxy(format!(
                "invalid CONNECT target host {:?}",
                self.target_host
            )));
        }
        let authority = if self.target_host.contains(':') && !self.target_host.starts_with('[') {
            format!("[{}]:{}", self.target_host, self.target_port)
        } else {
            format!("{}:{}", self.target_host, self.target_port)
        };

        let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
        if let Some(creds) = &self.credentials {
            if creds.username.contains('\r')
                || creds.username.contains('\n')
                || creds.password.contains('\r')
                || creds.password.contains('\n')
            {
                return Err(Error::Proxy(
                    "proxy credentials must not contain CR or LF".to_owned(),
                ));
            }
            let raw = format!("{}:{}", creds.username, creds.password);
            let encoded = BASE64.encode(raw.as_bytes());
            req.push_str("Proxy-Authorization: Basic ");
            req.push_str(&encoded);
            req.push_str("\r\n");
        }
        for (name, value) in &self.extra_headers {
            if name.is_empty()
                || name.contains('\r')
                || name.contains('\n')
                || name.contains(':')
                || value.contains('\r')
                || value.contains('\n')
            {
                return Err(Error::Proxy(format!(
                    "invalid extra CONNECT header {name:?}"
                )));
            }
            req.push_str(name);
            req.push_str(": ");
            req.push_str(value);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        self.buf.clear();
        self.state = HttpConnectState::WaitingResponse;
        Ok(req.into_bytes())
    }

    /// Feeds bytes read from the proxy TCP socket and advances the handshake state machine.
    pub fn feed(&mut self, data: &[u8]) -> Result<HttpConnectResult> {
        if self.state != HttpConnectState::WaitingResponse {
            return Err(Error::Proxy(format!(
                "HttpConnectProxy::feed called in unexpected state {:?}",
                self.state
            )));
        }
        if self.buf.len().saturating_add(data.len()) > MAX_HTTP_CONNECT_HEADER_BYTES * 2 {
            return Err(Error::Proxy(
                "HTTP CONNECT response exceeds maximum buffer size".to_owned(),
            ));
        }
        self.buf.extend_from_slice(data);

        let Some(end) = self
            .buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| i + 4)
        else {
            if self.buf.len() > MAX_HTTP_CONNECT_HEADER_BYTES {
                return Err(Error::Proxy(
                    "HTTP CONNECT response header block exceeds 16 KiB".to_owned(),
                ));
            }
            return Ok(HttpConnectResult::NeedMoreData);
        };
        if end > MAX_HTTP_CONNECT_HEADER_BYTES {
            return Err(Error::Proxy(
                "HTTP CONNECT response header block exceeds 16 KiB".to_owned(),
            ));
        }

        let header_text = std::str::from_utf8(&self.buf[..end - 4])?;
        let status_line = header_text
            .split("\r\n")
            .next()
            .ok_or_else(|| Error::Proxy("missing HTTP CONNECT status line".to_owned()))?;
        let mut parts = status_line.splitn(3, ' ');
        let version = parts.next().unwrap_or("");
        let status_str = parts.next().unwrap_or("");
        let reason = parts.next().unwrap_or("").trim().to_owned();
        if !version.starts_with("HTTP/1.") {
            return Err(Error::Proxy(format!(
                "invalid HTTP version in CONNECT response: {status_line}"
            )));
        }
        let status: u16 = status_str.parse().map_err(|_| {
            Error::Proxy(format!(
                "invalid HTTP status code in CONNECT response: {status_line}"
            ))
        })?;

        let trailing = self.buf[end..].to_vec();
        self.buf.clear();

        if (200..300).contains(&status) {
            self.state = HttpConnectState::Established;
            Ok(HttpConnectResult::Established { trailing })
        } else if status == 407 {
            self.state = HttpConnectState::AuthRequired;
            Ok(HttpConnectResult::AuthRequired { status, reason })
        } else {
            self.state = HttpConnectState::Failed(status);
            Ok(HttpConnectResult::Rejected { status, reason })
        }
    }
}

// ============================================================================
// SOCKS5 Proxy (RFC 1928 + RFC 1929)
// ============================================================================

const SOCKS5_VERSION: u8 = 0x05;
const SOCKS5_AUTH_NONE: u8 = 0x00;
const SOCKS5_AUTH_USERPASS: u8 = 0x02;
const SOCKS5_AUTH_NO_ACCEPTABLE: u8 = 0xFF;
const SOCKS5_USERPASS_VERSION: u8 = 0x01;

const SOCKS5_ATYP_IPV4: u8 = 0x01;
const SOCKS5_ATYP_DOMAIN: u8 = 0x03;
const SOCKS5_ATYP_IPV6: u8 = 0x04;

/// SOCKS5 command (RFC 1928 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Socks5Command {
    /// TCP tunnel (`CMD = 0x01`).
    Connect,
    /// UDP relay association (`CMD = 0x03`).
    UdpAssociate,
}

impl Socks5Command {
    const fn wire(self) -> u8 {
        match self {
            Self::Connect => 0x01,
            Self::UdpAssociate => 0x03,
        }
    }
}

/// SOCKS5 target or bound address (RFC 1928 §5).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Socks5Addr {
    /// IPv4 address and port (`ATYP = 0x01`).
    Ipv4(Ipv4Addr, u16),
    /// IPv6 address and port (`ATYP = 0x04`).
    Ipv6(Ipv6Addr, u16),
    /// Domain name (at most 255 bytes) and port (`ATYP = 0x03`).
    Domain(String, u16),
}

impl From<SocketAddr> for Socks5Addr {
    fn from(addr: SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(v4) => Self::Ipv4(*v4.ip(), v4.port()),
            SocketAddr::V6(v6) => Self::Ipv6(*v6.ip(), v6.port()),
        }
    }
}

impl Socks5Addr {
    fn encode_into(&self, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Self::Ipv4(ip, port) => {
                out.push(SOCKS5_ATYP_IPV4);
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&port.to_be_bytes());
            }
            Self::Ipv6(ip, port) => {
                out.push(SOCKS5_ATYP_IPV6);
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&port.to_be_bytes());
            }
            Self::Domain(host, port) => {
                let bytes = host.as_bytes();
                let len = u8::try_from(bytes.len()).map_err(|_| {
                    Error::Proxy(format!("SOCKS5 domain length {} exceeds 255", bytes.len()))
                })?;
                if len == 0 {
                    return Err(Error::Proxy("SOCKS5 domain must not be empty".to_owned()));
                }
                out.push(SOCKS5_ATYP_DOMAIN);
                out.push(len);
                out.extend_from_slice(bytes);
                out.extend_from_slice(&port.to_be_bytes());
            }
        }
        Ok(())
    }

    /// Decodes `(Socks5Addr, consumed_bytes)` starting at `atyp`, returning `Ok(None)` if
    /// truncated.
    fn decode_from(buf: &[u8]) -> Result<Option<(Self, usize)>> {
        let Some(&atyp) = buf.first() else {
            return Ok(None);
        };
        match atyp {
            SOCKS5_ATYP_IPV4 => {
                if buf.len() < 1 + 4 + 2 {
                    return Ok(None);
                }
                let ip = Ipv4Addr::new(buf[1], buf[2], buf[3], buf[4]);
                let port = u16::from_be_bytes([buf[5], buf[6]]);
                Ok(Some((Self::Ipv4(ip, port), 7)))
            }
            SOCKS5_ATYP_IPV6 => {
                if buf.len() < 1 + 16 + 2 {
                    return Ok(None);
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&buf[1..17]);
                let ip = Ipv6Addr::from(octets);
                let port = u16::from_be_bytes([buf[17], buf[18]]);
                Ok(Some((Self::Ipv6(ip, port), 19)))
            }
            SOCKS5_ATYP_DOMAIN => {
                if buf.len() < 2 {
                    return Ok(None);
                }
                let len = usize::from(buf[1]);
                if len == 0 {
                    return Err(Error::Proxy(
                        "SOCKS5 domain address has zero length".to_owned(),
                    ));
                }
                let total = 2 + len + 2;
                if buf.len() < total {
                    return Ok(None);
                }
                let host = std::str::from_utf8(&buf[2..2 + len])?.to_owned();
                let port = u16::from_be_bytes([buf[2 + len], buf[3 + len]]);
                Ok(Some((Self::Domain(host, port), total)))
            }
            other => Err(Error::Proxy(format!(
                "unsupported SOCKS5 address type 0x{other:02x}"
            ))),
        }
    }
}

/// Current state of a [`Socks5Proxy`] handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Socks5State {
    /// Ready to emit the client greeting via [`Socks5Proxy::start`].
    Init,
    /// Greeting sent; awaiting the server's chosen authentication method.
    GreetingSent,
    /// RFC 1929 username/password auth sent; awaiting server status byte.
    AuthSent,
    /// `CONNECT` or `UDP ASSOCIATE` request sent; awaiting server reply.
    RequestSent,
    /// Tunnel or UDP association established; `bound_addr` is the server's `BND.ADDR:BND.PORT`.
    Established {
        /// Server-reported bound address (for `UDP ASSOCIATE`, the proxy's UDP relay endpoint).
        bound_addr: Socks5Addr,
    },
    /// Handshake failed with SOCKS5 reply code `rep` (or `0xFF` on auth rejection).
    Failed(u8),
}

/// Action returned by [`Socks5Proxy::feed`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Socks5Step {
    /// More bytes are needed from the proxy TCP stream before advancing.
    NeedMoreData,
    /// Send these bytes to the proxy TCP stream and wait for the next response.
    Send(Vec<u8>),
    /// Handshake completed! For [`Socks5Command::Connect`], `trailing` holds any tunnelled bytes
    /// already received after the SOCKS5 reply; for [`Socks5Command::UdpAssociate`], send
    /// [`encode_socks5_udp_datagram`]-framed UDP packets to `bound_addr` while keeping the TCP
    /// control connection open.
    Established {
        /// Proxy's `BND.ADDR:BND.PORT`.
        bound_addr: Socks5Addr,
        /// Any trailing bytes received on the TCP stream after the SOCKS5 reply.
        trailing: Vec<u8>,
    },
}

/// Pure sans-I/O SOCKS5 client supporting RFC 1928 `CONNECT` & `UDP ASSOCIATE` and RFC 1929
/// username/password authentication.
#[derive(Debug, Clone)]
pub struct Socks5Proxy {
    command: Socks5Command,
    target: Socks5Addr,
    credentials: Option<ProxyCredentials>,
    state: Socks5State,
    buf: Vec<u8>,
}

impl Socks5Proxy {
    /// Creates a new SOCKS5 handshake state machine for `command` targeting `target`.
    ///
    /// For [`Socks5Command::UdpAssociate`], pass `Socks5Addr::Ipv4(Ipv4Addr::UNSPECIFIED, 0)` (or
    /// the client's known UDP source address) per RFC 1928 §4.
    #[must_use]
    pub fn new(command: Socks5Command, target: Socks5Addr) -> Self {
        Self {
            command,
            target,
            credentials: None,
            state: Socks5State::Init,
            buf: Vec::new(),
        }
    }

    /// Configures RFC 1929 username/password credentials.
    #[must_use]
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.credentials = Some(ProxyCredentials::new(username, password));
        self
    }

    /// Returns the current SOCKS5 handshake state.
    #[must_use]
    pub fn state(&self) -> &Socks5State {
        &self.state
    }

    /// Emits the initial SOCKS5 method-selection greeting and transitions to
    /// [`Socks5State::GreetingSent`].
    pub fn start(&mut self) -> Result<Vec<u8>> {
        self.buf.clear();
        self.state = Socks5State::GreetingSent;
        if self.credentials.is_some() {
            Ok(vec![
                SOCKS5_VERSION,
                2,
                SOCKS5_AUTH_NONE,
                SOCKS5_AUTH_USERPASS,
            ])
        } else {
            Ok(vec![SOCKS5_VERSION, 1, SOCKS5_AUTH_NONE])
        }
    }

    fn build_request(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(24);
        out.push(SOCKS5_VERSION);
        out.push(self.command.wire());
        out.push(0x00); // RSV
        self.target.encode_into(&mut out)?;
        Ok(out)
    }

    fn build_userpass_auth(&self) -> Result<Vec<u8>> {
        let creds = self.credentials.as_ref().ok_or_else(|| {
            Error::Proxy("server selected username/password auth but no credentials set".to_owned())
        })?;
        let ubytes = creds.username.as_bytes();
        let pbytes = creds.password.as_bytes();
        let ulen = u8::try_from(ubytes.len())
            .map_err(|_| Error::Proxy("SOCKS5 username exceeds 255 bytes".to_owned()))?;
        let plen = u8::try_from(pbytes.len())
            .map_err(|_| Error::Proxy("SOCKS5 password exceeds 255 bytes".to_owned()))?;
        let mut out = Vec::with_capacity(3 + ubytes.len() + pbytes.len());
        out.push(SOCKS5_USERPASS_VERSION);
        out.push(ulen);
        out.extend_from_slice(ubytes);
        out.push(plen);
        out.extend_from_slice(pbytes);
        Ok(out)
    }

    /// Feeds bytes read from the SOCKS5 proxy TCP stream and returns the next step.
    pub fn feed(&mut self, data: &[u8]) -> Result<Socks5Step> {
        self.buf.extend_from_slice(data);
        match self.state {
            Socks5State::GreetingSent => {
                if self.buf.len() < 2 {
                    return Ok(Socks5Step::NeedMoreData);
                }
                let ver = self.buf[0];
                let method = self.buf[1];
                self.buf.drain(..2);
                if ver != SOCKS5_VERSION {
                    self.state = Socks5State::Failed(0xFF);
                    return Err(Error::Proxy(format!(
                        "unexpected SOCKS version 0x{ver:02x} in method reply"
                    )));
                }
                match method {
                    SOCKS5_AUTH_NONE => {
                        let req = self.build_request()?;
                        self.state = Socks5State::RequestSent;
                        Ok(Socks5Step::Send(req))
                    }
                    SOCKS5_AUTH_USERPASS => {
                        let auth = self.build_userpass_auth()?;
                        self.state = Socks5State::AuthSent;
                        Ok(Socks5Step::Send(auth))
                    }
                    SOCKS5_AUTH_NO_ACCEPTABLE => {
                        self.state = Socks5State::Failed(SOCKS5_AUTH_NO_ACCEPTABLE);
                        Err(Error::Proxy(
                            "SOCKS5 server rejected all authentication methods (0xFF)".to_owned(),
                        ))
                    }
                    other => {
                        self.state = Socks5State::Failed(0xFF);
                        Err(Error::Proxy(format!(
                            "SOCKS5 server selected unsupported auth method 0x{other:02x}"
                        )))
                    }
                }
            }
            Socks5State::AuthSent => {
                if self.buf.len() < 2 {
                    return Ok(Socks5Step::NeedMoreData);
                }
                let ver = self.buf[0];
                let status = self.buf[1];
                self.buf.drain(..2);
                if ver != SOCKS5_USERPASS_VERSION {
                    self.state = Socks5State::Failed(0xFF);
                    return Err(Error::Proxy(format!(
                        "unexpected RFC 1929 auth version 0x{ver:02x}"
                    )));
                }
                if status != 0x00 {
                    self.state = Socks5State::Failed(status);
                    return Err(Error::Proxy(format!(
                        "SOCKS5 username/password authentication failed (status 0x{status:02x})"
                    )));
                }
                let req = self.build_request()?;
                self.state = Socks5State::RequestSent;
                Ok(Socks5Step::Send(req))
            }
            Socks5State::RequestSent => {
                if self.buf.len() < 4 {
                    return Ok(Socks5Step::NeedMoreData);
                }
                let ver = self.buf[0];
                let rep = self.buf[1];
                let rsv = self.buf[2];
                if ver != SOCKS5_VERSION || rsv != 0x00 {
                    self.state = Socks5State::Failed(0xFF);
                    return Err(Error::Proxy(format!(
                        "malformed SOCKS5 reply header (ver=0x{ver:02x}, rsv=0x{rsv:02x})"
                    )));
                }
                let Some((bound_addr, addr_len)) = Socks5Addr::decode_from(&self.buf[3..])? else {
                    return Ok(Socks5Step::NeedMoreData);
                };
                let consumed = 3 + addr_len;
                let trailing = self.buf[consumed..].to_vec();
                self.buf.clear();
                if rep != 0x00 {
                    self.state = Socks5State::Failed(rep);
                    return Err(Error::Proxy(format!(
                        "SOCKS5 request rejected with reply code 0x{rep:02x}"
                    )));
                }
                self.state = Socks5State::Established {
                    bound_addr: bound_addr.clone(),
                };
                Ok(Socks5Step::Established {
                    bound_addr,
                    trailing,
                })
            }
            _ => Err(Error::Proxy(format!(
                "Socks5Proxy::feed called in unexpected state {:?}",
                self.state
            ))),
        }
    }
}

/// Encapsulates `payload` with an RFC 1928 §7 SOCKS5 UDP request header (`RSV=0, FRAG=0`)
/// targeting `dst` (IPv4, IPv6, or domain).
pub fn encode_socks5_udp_datagram(dst: &Socks5Addr, payload: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(24 + payload.len());
    out.extend_from_slice(&[0x00, 0x00, 0x00]); // RSV (2 bytes) + FRAG = 0
    dst.encode_into(&mut out)?;
    out.extend_from_slice(payload);
    Ok(out)
}

/// Parses an RFC 1928 §7 SOCKS5 UDP datagram header, returning `(src_or_dst_addr, payload)`.
///
/// Rejects malformed headers and fragmented datagrams (`FRAG != 0`).
pub fn decode_socks5_udp_datagram(datagram: &[u8]) -> Result<(Socks5Addr, &[u8])> {
    if datagram.len() < 4 {
        return Err(Error::Proxy(
            "SOCKS5 UDP datagram shorter than 4-byte header".to_owned(),
        ));
    }
    if datagram[0] != 0x00 || datagram[1] != 0x00 {
        return Err(Error::Proxy(
            "SOCKS5 UDP datagram has non-zero RSV bytes".to_owned(),
        ));
    }
    if datagram[2] != 0x00 {
        return Err(Error::Proxy(format!(
            "fragmented SOCKS5 UDP datagrams (FRAG={}) are not supported",
            datagram[2]
        )));
    }
    let Some((addr, addr_len)) = Socks5Addr::decode_from(&datagram[3..])? else {
        return Err(Error::Proxy(
            "truncated address in SOCKS5 UDP datagram".to_owned(),
        ));
    };
    Ok((addr, &datagram[3 + addr_len..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_connect_without_auth_and_trailing_bytes() {
        let mut proxy = HttpConnectProxy::new("turn.example.com", 443);
        let req = proxy.build_request().unwrap();
        let req_str = std::str::from_utf8(&req).unwrap();
        assert_eq!(
            req_str,
            "CONNECT turn.example.com:443 HTTP/1.1\r\nHost: turn.example.com:443\r\n\r\n"
        );
        assert_eq!(proxy.state(), HttpConnectState::WaitingResponse);

        // Feed fragmented response + trailing TLS bytes.
        assert_eq!(
            proxy.feed(b"HTTP/1.1 200 Connection ").unwrap(),
            HttpConnectResult::NeedMoreData
        );
        let res = proxy
            .feed(b"Established\r\nProxy-Agent: corp\r\n\r\n\x16\x03\x03hello")
            .unwrap();
        assert_eq!(
            res,
            HttpConnectResult::Established {
                trailing: b"\x16\x03\x03hello".to_vec()
            }
        );
        assert_eq!(proxy.state(), HttpConnectState::Established);
    }

    #[test]
    fn http_connect_with_basic_auth_and_407_handling() {
        let mut proxy =
            HttpConnectProxy::new("2001:db8::1", 5349).with_credentials("alice", "s3cr3t");
        let req = proxy.build_request().unwrap();
        let req_str = std::str::from_utf8(&req).unwrap();
        assert!(req_str.starts_with("CONNECT [2001:db8::1]:5349 HTTP/1.1\r\n"));
        assert!(req_str.contains("Host: [2001:db8::1]:5349\r\n"));
        // base64("alice:s3cr3t") == "YWxpY2U6czNjcjN0"
        assert!(req_str.contains("Proxy-Authorization: Basic YWxpY2U6czNjcjN0\r\n"));

        let res = proxy
            .feed(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n",
            )
            .unwrap();
        assert_eq!(
            res,
            HttpConnectResult::AuthRequired {
                status: 407,
                reason: "Proxy Authentication Required".to_owned()
            }
        );
        assert_eq!(proxy.state(), HttpConnectState::AuthRequired);
    }

    #[test]
    fn socks5_connect_with_userpass_auth_and_trailing_bytes() {
        let mut proxy = Socks5Proxy::new(
            Socks5Command::Connect,
            Socks5Addr::Domain("turn.example.com".to_owned(), 443),
        )
        .with_credentials("bob", "hunter2");

        let greeting = proxy.start().unwrap();
        assert_eq!(greeting, vec![0x05, 0x02, 0x00, 0x02]);
        assert_eq!(proxy.state(), &Socks5State::GreetingSent);

        // Server selects username/password auth (0x02).
        let step = proxy.feed(&[0x05, 0x02]).unwrap();
        let Socks5Step::Send(auth_msg) = step else {
            panic!("expected auth send, got {step:?}");
        };
        assert_eq!(auth_msg, b"\x01\x03bob\x07hunter2");
        assert_eq!(proxy.state(), &Socks5State::AuthSent);

        // Auth succeeds (0x01, 0x00) -> client sends CONNECT.
        let step = proxy.feed(&[0x01, 0x00]).unwrap();
        let Socks5Step::Send(req_msg) = step else {
            panic!("expected CONNECT send, got {step:?}");
        };
        assert_eq!(&req_msg[..5], &[0x05, 0x01, 0x00, 0x03, 16]);
        assert_eq!(&req_msg[5..21], b"turn.example.com");
        assert_eq!(&req_msg[21..23], &443u16.to_be_bytes());

        // Server replies with bound IPv4 + trailing bytes.
        let reply = [0x05, 0x00, 0x00, 0x01, 192, 0, 2, 5, 0x1F, 0x90, 0xDE, 0xAD];
        let step = proxy.feed(&reply).unwrap();
        assert_eq!(
            step,
            Socks5Step::Established {
                bound_addr: Socks5Addr::Ipv4(Ipv4Addr::new(192, 0, 2, 5), 8080),
                trailing: vec![0xDE, 0xAD],
            }
        );
    }

    #[test]
    fn socks5_udp_associate_and_udp_datagram_v4_v6_domain() {
        let mut proxy = Socks5Proxy::new(
            Socks5Command::UdpAssociate,
            Socks5Addr::Ipv4(Ipv4Addr::UNSPECIFIED, 0),
        );
        assert_eq!(proxy.start().unwrap(), vec![0x05, 0x01, 0x00]);
        let Socks5Step::Send(req) = proxy.feed(&[0x05, 0x00]).unwrap() else {
            panic!("expected UDP ASSOCIATE request");
        };
        assert_eq!(req, vec![0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);

        // Server returns IPv6 UDP relay endpoint [2001:db8::9]:3478.
        let v6: Ipv6Addr = "2001:db8::9".parse().unwrap();
        let mut reply = vec![0x05, 0x00, 0x00, 0x04];
        reply.extend_from_slice(&v6.octets());
        reply.extend_from_slice(&3478u16.to_be_bytes());
        let step = proxy.feed(&reply).unwrap();
        assert_eq!(
            step,
            Socks5Step::Established {
                bound_addr: Socks5Addr::Ipv6(v6, 3478),
                trailing: vec![],
            }
        );

        // RFC 1928 §7 UDP datagram roundtrips for IPv4, IPv6, and Domain.
        let targets = [
            Socks5Addr::Ipv4(Ipv4Addr::new(198, 51, 100, 42), 3478),
            Socks5Addr::Ipv6("2001:db8:abcd::1".parse().unwrap(), 5349),
            Socks5Addr::Domain("relay.corp.example".to_owned(), 3478),
        ];
        for dst in targets {
            let wire = encode_socks5_udp_datagram(&dst, b"stun-turn-payload").unwrap();
            let (decoded_addr, decoded_payload) = decode_socks5_udp_datagram(&wire).unwrap();
            assert_eq!(decoded_addr, dst);
            assert_eq!(decoded_payload, b"stun-turn-payload");
        }

        // Fragmented UDP datagram (FRAG != 0) rejected.
        let mut bad =
            encode_socks5_udp_datagram(&Socks5Addr::Ipv4(Ipv4Addr::LOCALHOST, 3478), b"x").unwrap();
        bad[2] = 1;
        assert!(decode_socks5_udp_datagram(&bad).is_err());
    }
}
