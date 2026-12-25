//! Native TURN-over-TLS (`turns:`, RFC 8656 / RFC 7350) listener, zero-downtime certificate
//! hot-reload, and reusable async stream framing via `tokio-rustls`.
//!
//! Enabled by the `tls` crate feature (which keeps default builds of `rtci-turn` strictly
//! sans-I/O with zero async or TLS dependencies).
//!
//! # Architecture
//!
//! * [`ReloadableCertResolver`] — implements [`rustls::server::ResolvesServerCert`] backed by
//!   [`arc_swap::ArcSwap`] so every incoming TLS handshake resolves the active leaf/chain
//!   certificate wait-free. Certificates can be hot-reloaded on PEM file mtime changes (periodic
//!   check) and/or Unix `SIGHUP` without dropping any existing TLS TURN allocations. If a new
//!   PEM file is half-written or invalid during renewal, the previous valid certificate stays
//!   active.
//! * [`TurnTlsAcceptor`] — configures [`tokio_rustls::TlsAcceptor`] with RFC 7350 ALPN
//!   (`stun.turn`), safe TLS 1.3 / 1.2 protocol versions, bounded handshake timeout, and
//!   [`ReloadableCertResolver`].
//! * [`drive_turn_stream`] & [`spawn_turn_stream`] — generic over any
//!   `AsyncRead + AsyncWrite + Unpin + Send + 'static` stream (usable identically for both
//!   plaintext [`tokio::net::TcpStream`] and [`tokio_rustls::server::TlsStream<TcpStream>`]),
//!   implementing RFC 8656 §12.5 STUN + 4-byte-padded ChannelData stream framing over
//!   [`TurnStreamEvent`].
//! * [`TurnTlsListeners`] — binds one or more TLS ports (for example `5349` and `443`
//!   simultaneously), runs the zero-downtime cert reload watcher, and spawns framed accept loops
//!   feeding [`TurnStreamEvent`] directly into the caller's [`crate::server::Server`] event loop.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwap;
use log::{debug, info, warn};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::server::{
    FiveTuple, MAX_STREAM_FRAME, StreamError, TransportProtocol, stream_frame_len,
};

/// ALPN protocol identifier for TURN over TLS (RFC 7350 §5 / RFC 8656).
pub const TURN_TLS_ALPN: &[u8] = b"stun.turn";

/// ALPN protocol identifier for HTTP/2 (`h2`) when multiplexing port 443.
pub const HTTP2_ALPN: &[u8] = b"h2";

/// ALPN protocol identifier for HTTP/1.1 (`http/1.1`) when multiplexing port 443.
pub const HTTP11_ALPN: &[u8] = b"http/1.1";

/// Default ALPN preference list for port-443 TURN + HTTPS multiplexing (`stun.turn`, `h2`,
/// `http/1.1`).
pub const DEFAULT_PORT443_ALPN: &[&[u8]] = &[TURN_TLS_ALPN, HTTP2_ALPN, HTTP11_ALPN];

/// Default IANA port for TURN over TLS (RFC 8656 §3.1).
pub const DEFAULT_TLS_PORT: u16 = 5349;

/// Default interval for polling certificate/key PEM file mtime changes (5 minutes).
pub const DEFAULT_CERT_RELOAD_INTERVAL: Duration = Duration::from_secs(300);

/// Default timeout for completing a client TLS handshake before closing the TCP socket.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default idle read timeout for an accepted TCP/TLS TURN client stream (matches RFC 8656's
/// 10-minute default allocation lifetime).
pub const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Default bounded per-client outbound frame queue depth (evicts slow readers).
pub const DEFAULT_OUTBOUND_QUEUE_CAPACITY: usize = 256;

/// Default maximum number of concurrent TLS connections accepted by [`TurnTlsListeners`].
pub const DEFAULT_MAX_TLS_CONNECTIONS: usize = 4096;

/// Default per-source (`/32` IPv4, `/64` IPv6) TLS handshake burst allowed by [`TurnTlsListeners`].
pub const DEFAULT_HANDSHAKE_RATE_BURST: u32 = 20;

/// Default per-source (`/32` IPv4, `/64` IPv6) sustained TLS handshake rate (handshakes/second).
pub const DEFAULT_HANDSHAKE_RATE_PER_SECOND: u32 = 10;

/// Default maximum number of distinct source prefixes tracked by the TLS handshake rate limiter.
pub const DEFAULT_HANDSHAKE_MAX_SOURCES: usize = 65_536;

/// Tick granularity for the monotonic millisecond clock driving [`HandshakeRateLimiter`].
const HANDSHAKE_CLOCK_TICK_MS: u64 = 100;

/// Errors returned by native TURN-over-TLS configuration, certificate loading/reloading,
/// listener binding, handshakes, and stream framing.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TlsError {
    /// [`TlsServerConfig::bind_addrs`] was empty when calling [`TurnTlsListeners::bind`].
    #[error("at least one TLS bind address is required")]
    NoBindAddresses,

    /// Neither `crypto-ring` nor `crypto-aws-lc-rs` is enabled and no custom
    /// [`rustls::crypto::CryptoProvider`] was supplied.
    #[error(
        "no default rustls CryptoProvider available; enable `crypto-ring` or `crypto-aws-lc-rs` \
         or supply one via TlsServerConfig::with_crypto_provider"
    )]
    NoCryptoProvider,

    /// The PEM certificate file parsed cleanly but contained zero certificates.
    #[error("TLS certificate file {0} contained no PEM certificates")]
    EmptyCertificateChain(PathBuf),

    /// Failed to inspect or read the PEM certificate file.
    #[error("failed to read TLS certificate file {path}: {source}")]
    CertRead {
        /// Path to the PEM certificate chain file.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// Failed to inspect or read the PEM private key file.
    #[error("failed to read TLS private key file {path}: {source}")]
    KeyRead {
        /// Path to the PEM private key file.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// Failed to decode PEM certificates from the certificate chain file.
    #[error("failed to parse PEM certificates in {path}: {source}")]
    CertPem {
        /// Path to the PEM certificate chain file.
        path: PathBuf,
        /// Underlying PEM parse error.
        #[source]
        source: rustls::pki_types::pem::Error,
    },

    /// Failed to decode a PEM private key from the key file.
    #[error("failed to parse PEM private key in {path}: {source}")]
    KeyPem {
        /// Path to the PEM private key file.
        path: PathBuf,
        /// Underlying PEM parse error.
        #[source]
        source: rustls::pki_types::pem::Error,
    },

    /// The loaded certificate chain and private key did not form a valid [`CertifiedKey`].
    #[error("invalid TLS certificate/key pair: {0}")]
    InvalidCertifiedKey(#[source] rustls::Error),

    /// Failed to build `rustls::ServerConfig`.
    #[error("failed to construct rustls ServerConfig: {0}")]
    TlsConfig(#[source] rustls::Error),

    /// Failed to bind a TCP listener for a configured TLS address.
    #[error("failed to bind TURN TLS listener on {addr}: {source}")]
    Bind {
        /// Target bind address.
        addr: SocketAddr,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// The TLS handshake with a connecting client failed.
    #[error("TURN TLS handshake failed: {0}")]
    Handshake(#[source] io::Error),

    /// The TLS handshake did not finish within [`TlsServerConfig::handshake_timeout`].
    #[error("TURN TLS handshake timed out after {0:?}")]
    HandshakeTimeout(Duration),

    /// A client stream emitted malformed or oversized TURN framing bytes (RFC 8656 §12.5).
    #[error("TURN stream framing error: {0}")]
    StreamFraming(#[source] StreamError),

    /// Underlying I/O error while reading or writing a TURN stream.
    #[error("TURN stream I/O error: {0}")]
    StreamIo(#[from] io::Error),
}

/// Configuration for [`TurnTlsAcceptor`] and [`TurnTlsListeners`].
#[derive(Clone)]
pub struct TlsServerConfig {
    /// Path to the PEM-encoded server certificate chain (e.g., Let's Encrypt `fullchain.pem`).
    pub tls_cert_path: PathBuf,
    /// Path to the PEM-encoded server private key (e.g., Let's Encrypt `privkey.pem`).
    pub tls_key_path: PathBuf,
    /// One or more socket addresses to bind for TURN-over-TLS (e.g., `0.0.0.0:5349` and
    /// `0.0.0.0:443`).
    pub bind_addrs: Vec<SocketAddr>,
    /// ALPN protocol identifiers advertised during TLS negotiation. Defaults to `["stun.turn"]`.
    pub alpn_protocols: Vec<Vec<u8>>,
    /// Periodic file mtime polling interval for zero-downtime certificate hot-reload.
    /// Set to `None` to disable periodic polling (SIGHUP / manual reload still work).
    pub cert_reload_interval: Option<Duration>,
    /// Whether to reload certificates upon receiving Unix `SIGHUP`. Defaults to `true` on Unix.
    pub reload_on_sighup: bool,
    /// Maximum time allowed for a client TLS handshake to complete.
    pub handshake_timeout: Duration,
    /// Idle read timeout applied to accepted TURN TLS streams.
    pub idle_timeout: Duration,
    /// Bounded outbound frame queue depth per accepted client connection.
    pub outbound_queue_capacity: usize,
    max_connections: usize,
    handshake_rate_burst: u32,
    handshake_rate_per_second: u32,
    handshake_max_sources: usize,
    crypto_provider: Option<Arc<CryptoProvider>>,
}

impl fmt::Debug for TlsServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsServerConfig")
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("bind_addrs", &self.bind_addrs)
            .field("alpn_protocols", &self.alpn_protocols)
            .field("cert_reload_interval", &self.cert_reload_interval)
            .field("reload_on_sighup", &self.reload_on_sighup)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("outbound_queue_capacity", &self.outbound_queue_capacity)
            .field("max_connections", &self.max_connections)
            .field("handshake_rate_burst", &self.handshake_rate_burst)
            .field("handshake_rate_per_second", &self.handshake_rate_per_second)
            .field("handshake_max_sources", &self.handshake_max_sources)
            .field(
                "has_custom_crypto_provider",
                &self.crypto_provider.is_some(),
            )
            .finish()
    }
}

impl TlsServerConfig {
    /// Creates a new [`TlsServerConfig`] pointing to PEM certificate chain and private key paths
    /// with production defaults (ALPN `stun.turn`, 5-minute mtime reload, Unix `SIGHUP` reload,
    /// 10 s handshake timeout, 600 s idle timeout, 256-frame outbound queue, 4096 max concurrent
    /// connections, and 20-burst / 10 req/s per-source handshake rate limit).
    #[must_use]
    pub fn new(cert_path: impl Into<PathBuf>, key_path: impl Into<PathBuf>) -> Self {
        Self {
            tls_cert_path: cert_path.into(),
            tls_key_path: key_path.into(),
            bind_addrs: Vec::new(),
            alpn_protocols: vec![TURN_TLS_ALPN.to_vec()],
            cert_reload_interval: Some(DEFAULT_CERT_RELOAD_INTERVAL),
            reload_on_sighup: cfg!(unix),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT,
            outbound_queue_capacity: DEFAULT_OUTBOUND_QUEUE_CAPACITY,
            max_connections: DEFAULT_MAX_TLS_CONNECTIONS,
            handshake_rate_burst: DEFAULT_HANDSHAKE_RATE_BURST,
            handshake_rate_per_second: DEFAULT_HANDSHAKE_RATE_PER_SECOND,
            handshake_max_sources: DEFAULT_HANDSHAKE_MAX_SOURCES,
            crypto_provider: None,
        }
    }

    /// Appends a single TLS bind address (e.g., `0.0.0.0:5349` or `0.0.0.0:443`).
    #[must_use]
    pub fn with_bind_addr(mut self, addr: SocketAddr) -> Self {
        self.bind_addrs.push(addr);
        self
    }

    /// Appends multiple TLS bind addresses (e.g., both port `5349` and port `443`).
    #[must_use]
    pub fn with_bind_addrs(mut self, addrs: impl IntoIterator<Item = SocketAddr>) -> Self {
        self.bind_addrs.extend(addrs);
        self
    }

    /// Overrides the advertised ALPN protocols.
    #[must_use]
    pub fn with_alpn_protocols(mut self, protocols: Vec<Vec<u8>>) -> Self {
        self.alpn_protocols = protocols;
        self
    }

    /// Overrides the periodic mtime certificate reload interval (`None` disables polling).
    #[must_use]
    pub fn with_cert_reload_interval(mut self, interval: Option<Duration>) -> Self {
        self.cert_reload_interval = interval;
        self
    }

    /// Enables or disables Unix `SIGHUP` certificate hot-reload.
    #[must_use]
    pub fn with_reload_on_sighup(mut self, enabled: bool) -> Self {
        self.reload_on_sighup = enabled;
        self
    }

    /// Overrides the per-connection TLS handshake timeout.
    #[must_use]
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Overrides the idle read timeout for accepted TURN streams.
    #[must_use]
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Overrides the bounded outbound frame queue capacity per client connection.
    #[must_use]
    pub fn with_outbound_queue_capacity(mut self, capacity: usize) -> Self {
        self.outbound_queue_capacity = capacity.max(1);
        self
    }

    /// Caps the maximum number of concurrent accepted TLS connections (handshaking + active)
    /// across all listeners in a [`TurnTlsListeners`] set. Defaults to
    /// [`DEFAULT_MAX_TLS_CONNECTIONS`] (`4096`).
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// Returns the configured maximum number of concurrent TLS connections.
    #[must_use]
    pub fn max_connections(&self) -> usize {
        self.max_connections
    }

    /// Sets the per-source (`/32` IPv4, `/64` IPv6) TLS handshake rate limit enforced by
    /// [`TurnTlsListeners::spawn`]. Defaults to [`DEFAULT_HANDSHAKE_RATE_BURST`] (`20`) burst
    /// and [`DEFAULT_HANDSHAKE_RATE_PER_SECOND`] (`10`/s).
    #[must_use]
    pub fn with_handshake_rate_limit(mut self, burst: u32, per_second: u32) -> Self {
        self.handshake_rate_burst = burst;
        self.handshake_rate_per_second = per_second;
        self
    }

    /// Sets the maximum number of distinct source prefixes tracked by the TLS handshake rate
    /// limiter. Defaults to [`DEFAULT_HANDSHAKE_MAX_SOURCES`] (`65_536`).
    #[must_use]
    pub fn with_handshake_max_sources(mut self, max_sources: usize) -> Self {
        self.handshake_max_sources = max_sources.max(1);
        self
    }

    /// Returns the configured per-source TLS handshake `(burst, per_second)` rate limit.
    #[must_use]
    pub fn handshake_rate_limit(&self) -> (u32, u32) {
        (self.handshake_rate_burst, self.handshake_rate_per_second)
    }

    /// Supplies a custom [`rustls::crypto::CryptoProvider`] instead of the crate's feature-selected
    /// default (`aws-lc-rs` or `ring`).
    #[must_use]
    pub fn with_crypto_provider(mut self, provider: Arc<CryptoProvider>) -> Self {
        self.crypto_provider = Some(provider);
        self
    }

    fn resolve_crypto_provider(&self) -> Result<Arc<CryptoProvider>, TlsError> {
        if let Some(provider) = &self.crypto_provider {
            return Ok(Arc::clone(provider));
        }
        default_rustls_crypto_provider()
    }
}

/// Returns the default [`rustls::crypto::CryptoProvider`] matching this crate's active crypto
/// provider feature (`crypto-aws-lc-rs` or `crypto-ring`).
pub fn default_rustls_crypto_provider() -> Result<Arc<CryptoProvider>, TlsError> {
    #[cfg(feature = "crypto-aws-lc-rs")]
    {
        Ok(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
    }
    #[cfg(all(not(feature = "crypto-aws-lc-rs"), feature = "crypto-ring"))]
    {
        #[allow(deprecated)]
        {
            Ok(Arc::new(rustls::crypto::ring::default_provider()))
        }
    }
    #[cfg(not(any(feature = "crypto-aws-lc-rs", feature = "crypto-ring")))]
    {
        Err(TlsError::NoCryptoProvider)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> io::Result<FileStamp> {
    let meta = std::fs::metadata(path)?;
    Ok(FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

fn load_certified_key(
    cert_path: &Path,
    key_path: &Path,
    provider: &CryptoProvider,
) -> Result<(Arc<CertifiedKey>, FileStamp, FileStamp), TlsError> {
    let cert_stamp = file_stamp(cert_path).map_err(|source| TlsError::CertRead {
        path: cert_path.to_path_buf(),
        source,
    })?;
    let key_stamp = file_stamp(key_path).map_err(|source| TlsError::KeyRead {
        path: key_path.to_path_buf(),
        source,
    })?;

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|source| TlsError::CertPem {
            path: cert_path.to_path_buf(),
            source,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| TlsError::CertPem {
            path: cert_path.to_path_buf(),
            source,
        })?;
    if certs.is_empty() {
        return Err(TlsError::EmptyCertificateChain(cert_path.to_path_buf()));
    }

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|source| TlsError::KeyPem {
        path: key_path.to_path_buf(),
        source,
    })?;

    let certified_key =
        CertifiedKey::from_der(certs, key, provider).map_err(TlsError::InvalidCertifiedKey)?;

    Ok((Arc::new(certified_key), cert_stamp, key_stamp))
}

/// Zero-downtime hot-reloadable [`rustls::server::ResolvesServerCert`] backed by [`ArcSwap`].
///
/// Active TLS connections keep using the certificate negotiated at handshake time, while new
/// handshakes atomically pick up freshly reloaded PEM certificates with zero lock contention.
/// If a reload fails (e.g., `certbot` is mid-write), the existing valid certificate remains
/// active.
pub struct ReloadableCertResolver {
    cert_path: PathBuf,
    key_path: PathBuf,
    provider: Arc<CryptoProvider>,
    current: ArcSwap<CertifiedKey>,
    stamps: Mutex<(FileStamp, FileStamp)>,
}

impl fmt::Debug for ReloadableCertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReloadableCertResolver")
            .field("cert_path", &self.cert_path)
            .field("key_path", &self.key_path)
            .finish_non_exhaustive()
    }
}

impl ReloadableCertResolver {
    /// Loads the initial PEM certificate chain and private key from disk and validates them.
    pub fn from_pem_files(
        cert_path: impl Into<PathBuf>,
        key_path: impl Into<PathBuf>,
        provider: Arc<CryptoProvider>,
    ) -> Result<Self, TlsError> {
        let cert_path = cert_path.into();
        let key_path = key_path.into();
        let (certified_key, cert_stamp, key_stamp) =
            load_certified_key(&cert_path, &key_path, &provider)?;
        Ok(Self {
            cert_path,
            key_path,
            provider,
            current: ArcSwap::new(certified_key),
            stamps: Mutex::new((cert_stamp, key_stamp)),
        })
    }

    /// Returns the configured PEM certificate chain path.
    #[must_use]
    pub fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    /// Returns the configured PEM private key path.
    #[must_use]
    pub fn key_path(&self) -> &Path {
        &self.key_path
    }

    /// Returns the DER bytes of the currently active leaf certificate.
    #[must_use]
    pub fn current_leaf_cert_der(&self) -> Vec<u8> {
        let guard = self.current.load();
        guard
            .cert
            .first()
            .map(|c| c.as_ref().to_vec())
            .unwrap_or_default()
    }

    /// Unconditionally reloads the PEM certificate chain and private key from disk, atomically
    /// swapping the active [`CertifiedKey`] if valid.
    ///
    /// Returns `Ok(true)` if the new leaf certificate differs from the previous one, or
    /// `Ok(false)` if the same certificate was reloaded. On error, the previous valid certificate
    /// remains active untouched.
    pub fn reload(&self) -> Result<bool, TlsError> {
        let (next_key, cert_stamp, key_stamp) =
            load_certified_key(&self.cert_path, &self.key_path, &self.provider)?;
        let prev = self.current.load();
        let changed = prev.cert != next_key.cert;
        self.current.store(next_key);
        if let Ok(mut guard) = self.stamps.lock() {
            *guard = (cert_stamp, key_stamp);
        }
        info!(
            "TURN TLS certificate reloaded from {} (changed={changed})",
            self.cert_path.display()
        );
        Ok(changed)
    }

    /// Checks whether either the certificate or private key file's metadata (`mtime` or byte
    /// length) has changed since the last load, and reloads atomically if so.
    ///
    /// Returns `Ok(true)` when a reload occurred, `Ok(false)` when files are unchanged. On any
    /// I/O or PEM validation error, keeps serving the previous valid certificate.
    pub fn reload_if_changed(&self) -> Result<bool, TlsError> {
        let cert_stamp = file_stamp(&self.cert_path).map_err(|source| TlsError::CertRead {
            path: self.cert_path.clone(),
            source,
        })?;
        let key_stamp = file_stamp(&self.key_path).map_err(|source| TlsError::KeyRead {
            path: self.key_path.clone(),
            source,
        })?;

        let unchanged = self
            .stamps
            .lock()
            .map(|guard| *guard == (cert_stamp, key_stamp))
            .unwrap_or(false);
        if unchanged {
            return Ok(false);
        }

        let _ = self.reload()?;
        Ok(true)
    }
}

impl ResolvesServerCert for ReloadableCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.load_full())
    }
}

/// Normalizes an SNI hostname or configured host pattern: ASCII lowercase, trailing dot removed.
fn normalize_hostname(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// Multi-tenant SNI [`rustls::server::ResolvesServerCert`] mapping exact hostnames and single-label
/// wildcard patterns (`*.example.com`, case-insensitive) to independent
/// [`ReloadableCertResolver`] instances, with a default fallback certificate.
#[derive(Debug)]
pub struct SniCertResolver {
    exact: HashMap<String, Arc<ReloadableCertResolver>>,
    wildcards: HashMap<String, Arc<ReloadableCertResolver>>,
    default: Arc<ReloadableCertResolver>,
}

impl SniCertResolver {
    /// Creates a new multi-tenant SNI certificate resolver with `default` as the fallback when
    /// no SNI hostname is present or no tenant rule matches.
    #[must_use]
    pub fn new(default: Arc<ReloadableCertResolver>) -> Self {
        Self {
            exact: HashMap::new(),
            wildcards: HashMap::new(),
            default,
        }
    }

    /// Registers a hostname rule (`"turn.example.com"` or wildcard `"*.example.com"`,
    /// case-insensitive) backed by `resolver`.
    ///
    /// Exact matches take precedence over wildcard matches; wildcard `"*.example.com"` matches
    /// single-label subdomains such as `"a.example.com"` and `"turn.example.com"`, and does not
    /// match `"example.com"` itself or multi-level `"a.b.example.com"` (RFC 6125).
    #[must_use]
    pub fn with_host(
        mut self,
        hostname: impl AsRef<str>,
        resolver: Arc<ReloadableCertResolver>,
    ) -> Self {
        let normalized = normalize_hostname(hostname.as_ref());
        if let Some(suffix) = normalized.strip_prefix("*.") {
            if !suffix.is_empty() {
                self.wildcards.insert(suffix.to_owned(), resolver);
            }
        } else if !normalized.is_empty() {
            self.exact.insert(normalized, resolver);
        }
        self
    }

    /// Returns the default fallback [`ReloadableCertResolver`].
    #[must_use]
    pub fn default_resolver(&self) -> &Arc<ReloadableCertResolver> {
        &self.default
    }

    /// Resolves `server_name` (SNI) to the matching tenant [`ReloadableCertResolver`], falling
    /// back to the default resolver when absent or unmatched.
    #[must_use]
    pub fn resolve_hostname(&self, server_name: Option<&str>) -> Arc<ReloadableCertResolver> {
        let Some(name) = server_name else {
            return Arc::clone(&self.default);
        };
        let normalized = normalize_hostname(name);
        if let Some(resolver) = self.exact.get(&normalized) {
            return Arc::clone(resolver);
        }
        // Single-label wildcard match: split at the first '.' so `a.example.com` looks up
        // wildcard suffix `example.com`, while `a.b.example.com` looks up `b.example.com`.
        if let Some((label, suffix)) = normalized.split_once('.')
            && !label.is_empty()
            && let Some(resolver) = self.wildcards.get(suffix)
        {
            return Arc::clone(resolver);
        }
        Arc::clone(&self.default)
    }

    /// Reloads the default and every registered tenant certificate resolver from disk.
    pub fn reload_all(&self) -> Vec<(String, Result<bool, TlsError>)> {
        let mut results = Vec::with_capacity(1 + self.exact.len() + self.wildcards.len());
        results.push(("<default>".to_owned(), self.default.reload()));
        for (host, resolver) in &self.exact {
            results.push((host.clone(), resolver.reload()));
        }
        for (suffix, resolver) in &self.wildcards {
            results.push((format!("*.{suffix}"), resolver.reload()));
        }
        results
    }
}

impl ResolvesServerCert for SniCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.resolve_hostname(client_hello.server_name())
            .resolve(client_hello)
    }
}

/// Outcome of accepting a TLS connection on a shared port-443 [`AlpnDemux`] listener.
#[derive(Debug)]
pub enum AlpnDispatch {
    /// Client negotiated TURN-over-TLS (`stun.turn`).
    Turn(TlsStream<TcpStream>),
    /// Client negotiated a non-TURN ALPN protocol (for example `h2` or `http/1.1`) or no ALPN.
    NonTurn {
        /// Negotiated ALPN protocol bytes, if any.
        protocol: Option<Vec<u8>>,
        /// Completed TLS stream ready to be handed to an HTTP/WebSocket handler.
        stream: TlsStream<TcpStream>,
    },
}

/// Port-443 TLS ALPN multiplexer negotiating `["stun.turn", "h2", "http/1.1"]` so TURN-over-TLS
/// traffic and HTTPS/WebSocket traffic can cleanly share TCP port 443.
#[derive(Clone)]
pub struct AlpnDemux {
    acceptor: TlsAcceptor,
    rustls_config: Arc<rustls::ServerConfig>,
    handshake_timeout: Duration,
    turn_alpn: Vec<u8>,
}

impl fmt::Debug for AlpnDemux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlpnDemux")
            .field("handshake_timeout", &self.handshake_timeout)
            .field("turn_alpn", &self.turn_alpn)
            .finish_non_exhaustive()
    }
}

impl AlpnDemux {
    /// Creates an [`AlpnDemux`] from an already-configured `rustls::ServerConfig`.
    #[must_use]
    pub fn new(rustls_config: Arc<rustls::ServerConfig>, handshake_timeout: Duration) -> Self {
        let acceptor = TlsAcceptor::from(Arc::clone(&rustls_config));
        Self {
            acceptor,
            rustls_config,
            handshake_timeout,
            turn_alpn: TURN_TLS_ALPN.to_vec(),
        }
    }

    /// Builds an [`AlpnDemux`] configured for port 443 with ALPN `["stun.turn", "h2", "http/1.1"]`
    /// and any [`ResolvesServerCert`] (for example [`ReloadableCertResolver`] or
    /// [`SniCertResolver`]).
    pub fn for_port_443(
        resolver: Arc<dyn ResolvesServerCert>,
        provider: Arc<CryptoProvider>,
        handshake_timeout: Duration,
    ) -> Result<Self, TlsError> {
        let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(TlsError::TlsConfig)?
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        server_cfg.alpn_protocols = DEFAULT_PORT443_ALPN.iter().map(|p| p.to_vec()).collect();
        Ok(Self::new(Arc::new(server_cfg), handshake_timeout))
    }

    /// Returns the underlying `rustls::ServerConfig`.
    #[must_use]
    pub fn rustls_config(&self) -> &Arc<rustls::ServerConfig> {
        &self.rustls_config
    }

    /// Accepts a TCP connection, completes the TLS handshake within `handshake_timeout`, and
    /// classifies it as [`AlpnDispatch::Turn`] (`stun.turn`) or [`AlpnDispatch::NonTurn`]
    /// (`h2`, `http/1.1`, or absent).
    pub async fn accept(&self, stream: TcpStream) -> Result<AlpnDispatch, TlsError> {
        let _ = stream.set_nodelay(true);
        let tls_stream = match tokio::time::timeout(
            self.handshake_timeout,
            self.acceptor.accept(stream),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(TlsError::Handshake(e)),
            Err(_) => return Err(TlsError::HandshakeTimeout(self.handshake_timeout)),
        };
        let negotiated = tls_stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        if negotiated.as_deref() == Some(self.turn_alpn.as_slice()) {
            Ok(AlpnDispatch::Turn(tls_stream))
        } else {
            Ok(AlpnDispatch::NonTurn {
                protocol: negotiated,
                stream: tls_stream,
            })
        }
    }

    /// Accepts `stream` on port 443 and dispatches it:
    /// - `stun.turn` → emits [`TurnStreamEvent::Opened`] and drives RFC 8656 §12.5 TURN framing
    ///   into `turn_events_tx`.
    /// - Any other ALPN (`h2`, `http/1.1`, or none) → invokes `non_turn_handler` with the
    ///   negotiated ALPN bytes, the established TLS stream, and the client's address.
    pub async fn accept_with_alpn_dispatch<F, Fut>(
        &self,
        stream: TcpStream,
        tuple: FiveTuple,
        turn_events_tx: mpsc::Sender<TurnStreamEvent>,
        outbound_queue_capacity: usize,
        idle_timeout: Duration,
        non_turn_handler: F,
    ) -> Result<(), TlsError>
    where
        F: FnOnce(Option<Vec<u8>>, TlsStream<TcpStream>, SocketAddr) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        match self.accept(stream).await? {
            AlpnDispatch::Turn(tls_stream) => {
                let (outbound_tx, outbound_rx) = mpsc::channel(outbound_queue_capacity.max(1));
                if turn_events_tx
                    .send(TurnStreamEvent::Opened { tuple, outbound_tx })
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                drive_turn_stream(tls_stream, tuple, turn_events_tx, outbound_rx, idle_timeout)
                    .await;
            }
            AlpnDispatch::NonTurn { protocol, stream } => {
                non_turn_handler(protocol, stream, tuple.client).await;
            }
        }
        Ok(())
    }
}

/// Convenience helper for port-443 ALPN multiplexing that routes `stun.turn` connections straight
/// into [`drive_turn_stream`] / `turn_events_tx` while dispatching non-TURN ALPN connections
/// (`h2`, `http/1.1`, etc.) to `non_turn_handler`.
pub async fn accept_with_alpn_dispatch<F, Fut>(
    demux: &AlpnDemux,
    stream: TcpStream,
    tuple: FiveTuple,
    turn_events_tx: mpsc::Sender<TurnStreamEvent>,
    outbound_queue_capacity: usize,
    idle_timeout: Duration,
    non_turn_handler: F,
) -> Result<(), TlsError>
where
    F: FnOnce(Option<Vec<u8>>, TlsStream<TcpStream>, SocketAddr) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    demux
        .accept_with_alpn_dispatch(
            stream,
            tuple,
            turn_events_tx,
            outbound_queue_capacity,
            idle_timeout,
            non_turn_handler,
        )
        .await
}

/// Spawns a background task that hot-reloads `resolver` on periodic PEM file `mtime`/size changes
/// and/or Unix `SIGHUP`.
pub fn spawn_cert_reloader(
    resolver: Arc<ReloadableCertResolver>,
    interval: Option<Duration>,
    reload_on_sighup: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval.filter(|d| !d.is_zero()).map(|d| {
            let mut iv = tokio::time::interval(d);
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            iv
        });
        if let Some(iv) = ticker.as_mut() {
            iv.tick().await; // skip immediate tick at t=0
        }

        #[cfg(unix)]
        let mut sighup = if reload_on_sighup {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                Ok(sig) => Some(sig),
                Err(e) => {
                    warn!("failed to register SIGHUP handler for TURN TLS cert reload: {e}");
                    None
                }
            }
        } else {
            None
        };
        #[cfg(not(unix))]
        let _ = reload_on_sighup;

        loop {
            let tick_fut = async {
                match ticker.as_mut() {
                    Some(iv) => {
                        iv.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            #[cfg(unix)]
            let sighup_fut = async {
                match sighup.as_mut() {
                    Some(sig) => {
                        sig.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            #[cfg(unix)]
            tokio::select! {
                _ = tick_fut => {
                    let r = Arc::clone(&resolver);
                    match tokio::task::spawn_blocking(move || r.reload_if_changed()).await {
                        Ok(Ok(true)) => debug!("TURN TLS cert hot-reloaded on mtime change"),
                        Ok(Ok(false)) => {}
                        Ok(Err(e)) => warn!("TURN TLS mtime cert reload failed (keeping previous cert): {e}"),
                        Err(e) => warn!("TURN TLS cert reload task panicked: {e}"),
                    }
                }
                _ = sighup_fut => {
                    let r = Arc::clone(&resolver);
                    match tokio::task::spawn_blocking(move || r.reload()).await {
                        Ok(Ok(_)) => info!("TURN TLS cert reloaded on SIGHUP"),
                        Ok(Err(e)) => warn!("TURN TLS SIGHUP cert reload failed (keeping previous cert): {e}"),
                        Err(e) => warn!("TURN TLS SIGHUP reload task panicked: {e}"),
                    }
                }
            }

            #[cfg(not(unix))]
            {
                tick_fut.await;
                let r = Arc::clone(&resolver);
                match tokio::task::spawn_blocking(move || r.reload_if_changed()).await {
                    Ok(Ok(true)) => debug!("TURN TLS cert hot-reloaded on mtime change"),
                    Ok(Ok(false)) => {}
                    Ok(Err(e)) => {
                        warn!("TURN TLS mtime cert reload failed (keeping previous cert): {e}")
                    }
                    Err(e) => warn!("TURN TLS cert reload task panicked: {e}"),
                }
            }
        }
    })
}

/// Configured `tokio-rustls` acceptor for TURN-over-TLS (`turns:`) with zero-downtime certificate
/// hot-reload support.
#[derive(Clone)]
pub struct TurnTlsAcceptor {
    acceptor: TlsAcceptor,
    rustls_config: Arc<rustls::ServerConfig>,
    resolver: Arc<ReloadableCertResolver>,
    handshake_timeout: Duration,
}

impl fmt::Debug for TurnTlsAcceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnTlsAcceptor")
            .field("resolver", &self.resolver)
            .field("handshake_timeout", &self.handshake_timeout)
            .finish_non_exhaustive()
    }
}

impl TurnTlsAcceptor {
    /// Builds a [`TurnTlsAcceptor`] from `config`, loading and validating the PEM cert/key pair
    /// immediately.
    pub fn new(config: &TlsServerConfig) -> Result<Self, TlsError> {
        let provider = config.resolve_crypto_provider()?;
        let resolver = Arc::new(ReloadableCertResolver::from_pem_files(
            &config.tls_cert_path,
            &config.tls_key_path,
            Arc::clone(&provider),
        )?);
        let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(TlsError::TlsConfig)?
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>);
        server_cfg.alpn_protocols = config.alpn_protocols.clone();
        let rustls_config = Arc::new(server_cfg);
        let acceptor = TlsAcceptor::from(Arc::clone(&rustls_config));
        Ok(Self {
            acceptor,
            rustls_config,
            resolver,
            handshake_timeout: config.handshake_timeout,
        })
    }

    /// Performs a TLS server handshake on `stream` bounded by [`TlsServerConfig::handshake_timeout`].
    pub async fn accept(&self, stream: TcpStream) -> Result<TlsStream<TcpStream>, TlsError> {
        let _ = stream.set_nodelay(true);
        match tokio::time::timeout(self.handshake_timeout, self.acceptor.accept(stream)).await {
            Ok(Ok(tls_stream)) => Ok(tls_stream),
            Ok(Err(e)) => Err(TlsError::Handshake(e)),
            Err(_) => Err(TlsError::HandshakeTimeout(self.handshake_timeout)),
        }
    }

    /// Returns the underlying hot-reloadable certificate resolver.
    #[must_use]
    pub fn resolver(&self) -> &Arc<ReloadableCertResolver> {
        &self.resolver
    }

    /// Forces an immediate zero-downtime certificate reload from disk.
    pub fn reload_cert(&self) -> Result<bool, TlsError> {
        self.resolver.reload()
    }

    /// Reloads the certificate from disk if either PEM file's `mtime` or size changed.
    pub fn reload_cert_if_changed(&self) -> Result<bool, TlsError> {
        self.resolver.reload_if_changed()
    }

    /// Returns the underlying `rustls::ServerConfig`.
    #[must_use]
    pub fn rustls_config(&self) -> &Arc<rustls::ServerConfig> {
        &self.rustls_config
    }

    /// Returns the underlying [`tokio_rustls::TlsAcceptor`].
    #[must_use]
    pub fn tokio_acceptor(&self) -> &TlsAcceptor {
        &self.acceptor
    }

    /// Returns the configured TLS handshake timeout.
    #[must_use]
    pub fn handshake_timeout(&self) -> Duration {
        self.handshake_timeout
    }
}

/// Events emitted by [`drive_turn_stream`] and [`TurnTlsListeners::spawn`] for integration into a
/// caller's [`crate::server::Server`] event loop.
#[derive(Debug)]
pub enum TurnStreamEvent {
    /// A new TCP or TLS TURN client completed transport setup and is ready to receive outbound
    /// frames over `outbound_tx`.
    Opened {
        /// Client/server 5-tuple (`protocol == TransportProtocol::TCP`).
        tuple: FiveTuple,
        /// Bounded outbound channel; dropping or closing it terminates the stream writer.
        outbound_tx: mpsc::Sender<Vec<u8>>,
    },
    /// A complete RFC 8656 §12.5 STUN message or 4-byte-padded ChannelData frame arrived.
    Frame {
        /// Client/server 5-tuple that delivered the frame.
        tuple: FiveTuple,
        /// Complete framed STUN or ChannelData bytes ready for
        /// [`crate::server::Server::handle_client`].
        data: Vec<u8>,
    },
    /// The client stream reached EOF, timed out, failed framing, or encountered an I/O error.
    /// Feed `tuple` to [`crate::server::Server::client_closed`] and drop its outbound sender.
    Closed {
        /// Client/server 5-tuple that closed.
        tuple: FiveTuple,
    },
}

/// Reads the next complete RFC 8656 §12.5 TURN frame (STUN message or 4-byte-padded ChannelData)
/// from any async byte stream `reader`, reusing `acc` as the stream reassembly buffer.
///
/// Returns:
/// - `Ok(Some(frame))` when a complete framed message is ready.
/// - `Ok(None)` on clean EOF or idle read timeout.
/// - `Err(TlsError::StreamFraming(_))` on malformed bytes or an oversized message.
/// - `Err(TlsError::StreamIo(_))` on underlying socket/TLS read error.
pub async fn read_turn_frame<R>(
    reader: &mut R,
    acc: &mut Vec<u8>,
    max_frame: usize,
    idle_timeout: Duration,
) -> Result<Option<Vec<u8>>, TlsError>
where
    R: AsyncRead + Unpin,
{
    let mut tmp = [0u8; 8192];
    loop {
        match stream_frame_len(acc, max_frame) {
            Ok(Some(len)) if acc.len() >= len => {
                let frame: Vec<u8> = acc.drain(..len).collect();
                return Ok(Some(frame));
            }
            Ok(_) => {}
            Err(e) => return Err(TlsError::StreamFraming(e)),
        }

        if acc.len() > max_frame.saturating_mul(2) {
            return Err(TlsError::StreamFraming(StreamError::TooLong));
        }

        let read_res = tokio::time::timeout(idle_timeout, reader.read(&mut tmp)).await;
        let n = match read_res {
            Ok(Ok(0)) | Err(_) => return Ok(None),
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(TlsError::StreamIo(e)),
        };
        acc.extend_from_slice(&tmp[..n]);
    }
}

/// Drives a single accepted TCP or TLS TURN client stream (`AsyncRead + AsyncWrite`) to
/// completion, forwarding inbound RFC 8656 §12.5 framed STUN / ChannelData messages to
/// `events_tx` and flushing outbound frames from `outbound_rx`.
///
/// Generic over any `AsyncRead + AsyncWrite + Unpin + Send + 'static` so callers such as
/// `rmd-turn-edge` and `rtci-access` can reuse one framing loop for both plaintext TCP and TLS
/// connections without duplicating framing, flushing, or backpressure logic.
///
/// Always emits [`TurnStreamEvent::Closed`] before returning (unless `events_tx` is already
/// closed).
pub async fn drive_turn_stream<S>(
    stream: S,
    tuple: FiveTuple,
    events_tx: mpsc::Sender<TurnStreamEvent>,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    idle_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    let writer_handle = tokio::spawn(async move {
        while let Some(frame) = outbound_rx.recv().await {
            if writer.write_all(&frame).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let mut acc = Vec::with_capacity(4096);
    loop {
        match read_turn_frame(&mut reader, &mut acc, MAX_STREAM_FRAME, idle_timeout).await {
            Ok(Some(frame)) => {
                if events_tx
                    .send(TurnStreamEvent::Frame { tuple, data: frame })
                    .await
                    .is_err()
                {
                    writer_handle.abort();
                    return;
                }
            }
            Ok(None) => break,
            Err(e) => {
                debug!("TURN stream {} closing on error: {e}", tuple.client);
                break;
            }
        }
    }

    writer_handle.abort();
    let _ = events_tx.send(TurnStreamEvent::Closed { tuple }).await;
}

/// Spawns [`drive_turn_stream`] for an already-accepted TCP or TLS stream, returning its bounded
/// outbound sender and task handle.
pub fn spawn_turn_stream<S>(
    stream: S,
    tuple: FiveTuple,
    events_tx: mpsc::Sender<TurnStreamEvent>,
    outbound_queue_capacity: usize,
    idle_timeout: Duration,
) -> (mpsc::Sender<Vec<u8>>, JoinHandle<()>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (outbound_tx, outbound_rx) = mpsc::channel(outbound_queue_capacity.max(1));
    let handle = tokio::spawn(drive_turn_stream(
        stream,
        tuple,
        events_tx,
        outbound_rx,
        idle_timeout,
    ));
    (outbound_tx, handle)
}

/// Deterministic per-source (`/32` IPv4, `/64` IPv6) token-bucket rate limiter for TLS
/// handshakes, keyed on monotonic millisecond timestamps so it never performs ambient clock reads.
#[derive(Debug)]
struct HandshakeRateLimiter {
    buckets: HashMap<IpAddr, HandshakeBucket>,
    burst: u32,
    per_second: u32,
    max_sources: usize,
    next_sweep_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct HandshakeBucket {
    tokens: f64,
    burst: f64,
    per_second: f64,
    last_ms: u64,
}

impl HandshakeBucket {
    fn new(burst: u32, per_second: u32, now_ms: u64) -> Self {
        let burst = f64::from(burst);
        Self {
            tokens: burst,
            burst,
            per_second: f64::from(per_second),
            last_ms: now_ms,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed_ms = now_ms.saturating_sub(self.last_ms);
        if elapsed_ms > 0 {
            let added = (elapsed_ms as f64 / 1000.0) * self.per_second;
            self.tokens = (self.tokens + added).min(self.burst);
            self.last_ms = now_ms;
        }
    }

    fn try_take(&mut self, now_ms: u64) -> bool {
        self.refill(now_ms);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn is_full(&self, now_ms: u64) -> bool {
        let mut probe = *self;
        probe.refill(now_ms);
        probe.tokens >= probe.burst
    }
}

impl HandshakeRateLimiter {
    fn new(burst: u32, per_second: u32, max_sources: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            burst,
            per_second,
            max_sources: max_sources.max(1),
            next_sweep_ms: None,
        }
    }

    fn key(ip: IpAddr) -> IpAddr {
        let canonical = match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            v4 => v4,
        };
        match canonical {
            IpAddr::V6(v6) => {
                let mut octets = v6.octets();
                octets[8..].fill(0);
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            v4 => v4,
        }
    }

    fn sweep(&mut self, now_ms: u64) {
        if self.next_sweep_ms.is_some_and(|at| now_ms < at) {
            return;
        }
        self.buckets.retain(|_, bucket| !bucket.is_full(now_ms));
        self.next_sweep_ms = Some(now_ms.saturating_add(1000));
    }

    fn allow(&mut self, ip: IpAddr, now_ms: u64) -> bool {
        let key = Self::key(ip);
        if let Some(bucket) = self.buckets.get_mut(&key) {
            return bucket.try_take(now_ms);
        }
        if self.buckets.len() >= self.max_sources {
            self.sweep(now_ms);
            if self.buckets.len() >= self.max_sources {
                return false;
            }
        }
        let mut bucket = HandshakeBucket::new(self.burst, self.per_second, now_ms);
        let allowed = bucket.try_take(now_ms);
        self.buckets.insert(key, bucket);
        allowed
    }
}

/// Multi-port native TURN-over-TLS listener set (`5349`, `443`, etc.) with zero-downtime
/// certificate hot-reload, bounded concurrent connections, and per-source handshake rate limiting.
pub struct TurnTlsListeners {
    acceptor: TurnTlsAcceptor,
    listeners: Vec<(TcpListener, SocketAddr)>,
    cert_reload_interval: Option<Duration>,
    reload_on_sighup: bool,
    idle_timeout: Duration,
    outbound_queue_capacity: usize,
    max_connections: usize,
    handshake_rate_burst: u32,
    handshake_rate_per_second: u32,
    handshake_max_sources: usize,
}

impl fmt::Debug for TurnTlsListeners {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnTlsListeners")
            .field("local_addrs", &self.local_addrs())
            .field("cert_reload_interval", &self.cert_reload_interval)
            .field("reload_on_sighup", &self.reload_on_sighup)
            .field("idle_timeout", &self.idle_timeout)
            .field("outbound_queue_capacity", &self.outbound_queue_capacity)
            .field("max_connections", &self.max_connections)
            .field("handshake_rate_burst", &self.handshake_rate_burst)
            .field("handshake_rate_per_second", &self.handshake_rate_per_second)
            .field("handshake_max_sources", &self.handshake_max_sources)
            .finish()
    }
}

impl TurnTlsListeners {
    /// Loads the PEM cert/key pair and binds TCP listeners on every address in
    /// [`TlsServerConfig::bind_addrs`].
    pub async fn bind(config: TlsServerConfig) -> Result<Self, TlsError> {
        if config.bind_addrs.is_empty() {
            return Err(TlsError::NoBindAddresses);
        }
        let acceptor = TurnTlsAcceptor::new(&config)?;
        let mut listeners = Vec::with_capacity(config.bind_addrs.len());
        for addr in &config.bind_addrs {
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|source| TlsError::Bind {
                    addr: *addr,
                    source,
                })?;
            let local = listener.local_addr().map_err(|source| TlsError::Bind {
                addr: *addr,
                source,
            })?;
            listeners.push((listener, local));
        }
        Ok(Self {
            acceptor,
            listeners,
            cert_reload_interval: config.cert_reload_interval,
            reload_on_sighup: config.reload_on_sighup,
            idle_timeout: config.idle_timeout,
            outbound_queue_capacity: config.outbound_queue_capacity,
            max_connections: config.max_connections,
            handshake_rate_burst: config.handshake_rate_burst,
            handshake_rate_per_second: config.handshake_rate_per_second,
            handshake_max_sources: config.handshake_max_sources,
        })
    }

    /// Returns the actual bound local socket addresses (useful when binding port `0` in tests or
    /// populating [`crate::server::ServerConfig::own_addresses`]).
    #[must_use]
    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.listeners.iter().map(|(_, addr)| *addr).collect()
    }

    /// Returns the configured [`TurnTlsAcceptor`].
    #[must_use]
    pub fn acceptor(&self) -> &TurnTlsAcceptor {
        &self.acceptor
    }

    /// Returns the hot-reloadable certificate resolver.
    #[must_use]
    pub fn resolver(&self) -> &Arc<ReloadableCertResolver> {
        self.acceptor.resolver()
    }

    /// Starts the zero-downtime certificate reload watcher and spawns accept + TLS handshake +
    /// RFC 8656 §12.5 stream framing loops for every bound TLS port, forwarding
    /// [`TurnStreamEvent`]s into `events_tx`.
    ///
    /// Accepted connections are bounded by [`TlsServerConfig::max_connections`] via a shared
    /// [`Semaphore`], per-source (`/32` IPv4, `/64` IPv6) TLS handshake rate limiting, and
    /// [`TlsServerConfig::handshake_timeout`], so neither connection floods nor stalled
    /// handshakes can exhaust tasks or stall accepting other clients.
    pub fn spawn(self, events_tx: mpsc::Sender<TurnStreamEvent>) -> TurnTlsHandle {
        let local_addrs = self.local_addrs();
        let resolver = Arc::clone(self.acceptor.resolver());
        let mut tasks = Vec::with_capacity(self.listeners.len() + 2);

        if self.cert_reload_interval.is_some() || (cfg!(unix) && self.reload_on_sighup) {
            tasks.push(spawn_cert_reloader(
                Arc::clone(&resolver),
                self.cert_reload_interval,
                self.reload_on_sighup,
            ));
        }

        let connections = Arc::new(Semaphore::new(self.max_connections.max(1)));
        let handshake_limiter = Arc::new(Mutex::new(HandshakeRateLimiter::new(
            self.handshake_rate_burst,
            self.handshake_rate_per_second,
            self.handshake_max_sources,
        )));
        let clock_ms = Arc::new(AtomicU64::new(0));
        {
            let tick_clock = Arc::clone(&clock_ms);
            tasks.push(tokio::spawn(async move {
                let mut ticker =
                    tokio::time::interval(Duration::from_millis(HANDSHAKE_CLOCK_TICK_MS));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    tick_clock.fetch_add(HANDSHAKE_CLOCK_TICK_MS, Ordering::Relaxed);
                }
            }));
        }

        let idle_timeout = self.idle_timeout;
        let outbound_cap = self.outbound_queue_capacity;
        for (listener, server_addr) in self.listeners {
            let acceptor = self.acceptor.clone();
            let tx = events_tx.clone();
            let connections = Arc::clone(&connections);
            let handshake_limiter = Arc::clone(&handshake_limiter);
            let clock_ms = Arc::clone(&clock_ms);
            tasks.push(tokio::spawn(async move {
                info!("TURN TLS listener ready on {server_addr}");
                loop {
                    let (tcp_stream, client_addr) = match listener.accept().await {
                        Ok(pair) => pair,
                        Err(e) => {
                            warn!("TURN TLS accept error on {server_addr}: {e}");
                            continue;
                        }
                    };

                    let now_ms = clock_ms.load(Ordering::Relaxed);
                    let allowed = handshake_limiter
                        .lock()
                        .map(|mut lim| lim.allow(client_addr.ip(), now_ms))
                        .unwrap_or(true);
                    if !allowed {
                        debug!(
                            "TURN TLS handshake rate-limited for {client_addr} on {server_addr}"
                        );
                        drop(tcp_stream);
                        continue;
                    }

                    let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                        debug!(
                            "TURN TLS connection cap reached; rejecting {client_addr} on {server_addr}"
                        );
                        drop(tcp_stream);
                        continue;
                    };

                    let conn_acceptor = acceptor.clone();
                    let conn_tx = tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let tls_stream = match conn_acceptor.accept(tcp_stream).await {
                            Ok(s) => s,
                            Err(e) => {
                                debug!(
                                    "TURN TLS handshake failed for {client_addr} on {server_addr}: {e}"
                                );
                                return;
                            }
                        };

                        let tuple = FiveTuple {
                            client: client_addr,
                            server: server_addr,
                            protocol: TransportProtocol::TCP,
                        };
                        let (outbound_tx, outbound_rx) = mpsc::channel(outbound_cap.max(1));
                        if conn_tx
                            .send(TurnStreamEvent::Opened { tuple, outbound_tx })
                            .await
                            .is_err()
                        {
                            return;
                        }

                        drive_turn_stream(tls_stream, tuple, conn_tx, outbound_rx, idle_timeout)
                            .await;
                    });
                }
            }));
        }

        TurnTlsHandle {
            local_addrs,
            resolver,
            tasks,
        }
    }
}

/// Handle to a running set of native TURN-over-TLS listeners and certificate reload watcher.
#[derive(Debug)]
pub struct TurnTlsHandle {
    local_addrs: Vec<SocketAddr>,
    resolver: Arc<ReloadableCertResolver>,
    tasks: Vec<JoinHandle<()>>,
}

impl TurnTlsHandle {
    /// Returns the bound local TLS listener addresses.
    #[must_use]
    pub fn local_addrs(&self) -> &[SocketAddr] {
        &self.local_addrs
    }

    /// Returns the hot-reloadable certificate resolver.
    #[must_use]
    pub fn resolver(&self) -> &Arc<ReloadableCertResolver> {
        &self.resolver
    }

    /// Forces an immediate zero-downtime certificate reload from disk.
    pub fn reload_cert(&self) -> Result<bool, TlsError> {
        self.resolver.reload()
    }

    /// Reloads the certificate from disk if either PEM file's `mtime` or size changed.
    pub fn reload_cert_if_changed(&self) -> Result<bool, TlsError> {
        self.resolver.reload_if_changed()
    }

    /// Stops all accept loops and the certificate reload watcher.
    ///
    /// Already-established TLS client streams continue until closed or idle-timed-out.
    pub fn shutdown(self) {
        for task in self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn handshake_rate_limiter_buckets_ipv4_32_ipv4_mapped_and_ipv6_64() {
        let mut lim = HandshakeRateLimiter::new(2, 1, 16);
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let v4_mapped = IpAddr::V6("::ffff:192.0.2.10".parse().unwrap());
        let other_v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11));

        // IPv4 and its IPv4-mapped IPv6 form share one /32 bucket.
        assert!(lim.allow(v4, 0));
        assert!(lim.allow(v4_mapped, 0));
        assert!(!lim.allow(v4, 0));
        assert!(lim.allow(other_v4, 0));

        // IPv6 addresses in the same /64 share one bucket; a different /64 has its own.
        let v6_a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let v6_b: IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
        let v6_other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert!(lim.allow(v6_a, 0));
        assert!(lim.allow(v6_b, 0));
        assert!(!lim.allow(v6_a, 0));
        assert!(lim.allow(v6_other, 0));

        // Advancing 1000 ms refills 1 token.
        assert!(lim.allow(v4, 1000));
        assert!(!lim.allow(v4, 1000));
    }

    #[test]
    fn handshake_rate_limiter_bounds_tracked_sources_and_sweeps_refilled() {
        let mut lim = HandshakeRateLimiter::new(1, 1, 2);
        let ip1 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
        let ip3 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));

        assert!(lim.allow(ip1, 0));
        assert!(lim.allow(ip2, 0));
        // Table is full at t=0: new source rejected.
        assert!(!lim.allow(ip3, 0));
        // After 1000 ms, old buckets are full and swept, making room for ip3.
        assert!(lim.allow(ip3, 1000));
    }
}
