//! A sans-I/O TURN server (RFC 8656) with the hardening a public relay needs.
//!
//! [`Server`] is the protocol core: allocations, permissions, channel bindings, their
//! lifetimes, the long-term credential mechanism (RFC 8489 section 9.2) with coturn's
//! `use-auth-secret` REST credentials, quotas, a bandwidth limit and a peer address policy.
//! It opens no socket and reads no clock. The caller (a driver, such as the repository's
//! `examples/turn-server`) owns the client listeners and the relay sockets, hands the core
//! what arrives with the time, and carries out what [`Server::poll_output`] returns:
//!
//! * inputs: a datagram (or one framed message off a TCP stream, see [`stream_frame_len`])
//!   from a client and its [`FiveTuple`] ([`Server::handle_client`]); a datagram a relay socket
//!   received and the peer it came from ([`Server::handle_peer`]); the outcome of opening a
//!   relay socket ([`Server::relay_opened`]); a TCP client gone ([`Server::client_closed`]);
//!   the timer ([`Server::handle_timeout`], when [`Server::poll_timeout`] says).
//! * outputs ([`Output`]): bytes to send to a client, bytes to send from a relay socket to a
//!   peer, a relay socket to open (of an address family) or to close, and events for metrics.
//!
//! ```
//! use std::time::{Instant, SystemTime};
//! use rtci_turn::server::{Credentials, Output, Server, ServerConfig};
//!
//! let provider = rtci_turn::crypto::default_provider().unwrap();
//! let config = ServerConfig {
//!     realm: "example.org".to_owned(),
//!     credentials: Credentials::new().with_rest_secret(b"shared secret".to_vec()),
//!     ..Default::default()
//! };
//! let now = Instant::now();
//! let mut server = Server::new(config, provider, now, SystemTime::now()).unwrap();
//! // The driver loop: feed what arrives, then drain the outputs.
//! while let Some(output) = server.poll_output() {
//!     match output {
//!         Output::ToClient { .. } | Output::ToPeer { .. } => { /* send it */ }
//!         Output::OpenRelay { .. } | Output::CloseRelay { .. } => { /* bind or drop a socket */ }
//!         Output::Event(_) => { /* count it */ }
//!         _ => {}
//!     }
//! }
//! ```
//!
//! # What it implements
//!
//! * Allocate with REQUESTED-TRANSPORT UDP, of the family REQUESTED-ADDRESS-FAMILY names (IPv4
//!   unless it says IPv6; 440 for a family the server does not relay), with LIFETIME clamped to
//!   [`ServerConfig::default_lifetime`]..=[`ServerConfig::max_lifetime`]; a retransmitted
//!   Allocate gets its success response again, any other Allocate on the 5-tuple 437.
//!   ADDITIONAL-ADDRESS-FAMILY (comprehension-optional) is ignored: one relayed address per
//!   allocation. TCP relaying (RFC 6062) is not implemented: REQUESTED-TRANSPORT TCP is
//!   answered 442. EVEN-PORT, RESERVATION-TOKEN and DONT-FRAGMENT are not supported and,
//!   being comprehension-required, are answered 420 (RFC 8656 sections 7.2 and 18).
//! * Refresh (LIFETIME 0 deletes), CreatePermission (one or more XOR-PEER-ADDRESS, all or
//!   nothing), ChannelBind (0x4000..=0x4FFF, one peer per channel and one channel per peer),
//!   Send and Data indications, ChannelData (padded to four bytes towards a TCP client,
//!   unpadded over UDP). Permissions last [`ServerConfig::permission_lifetime`], channels
//!   [`ServerConfig::channel_lifetime`]; data in either direction needs a permission for the
//!   peer's IP address.
//! * Binding requests on the same port, answered by [`stun::server::BindingServer`] under a
//!   per-source rate limit.
//! * Long-term credentials: a request without integrity gets 401 with REALM and a NONCE; one
//!   with a stale or forged nonce 438 with a fresh one; a wrong user, an expired REST
//!   username or a wrong MESSAGE-INTEGRITY or MESSAGE-INTEGRITY-SHA256 401. Responses carry the
//!   integrity attribute the request used, and FINGERPRINT. Nonces are stateless: the expiry
//!   and an HMAC over it and the client's 5-tuple, under a key drawn at start. The key is the
//!   RFC 5389 MD5 one (what browsers implement); PASSWORD-ALGORITHMS and USERHASH are not
//!   offered. Every request on an allocation must use the user that created it (441).
//!
//! # Hardening
//!
//! * Peers: [`PeerPolicy`] denies the special-purpose ranges by default (private, loopback,
//!   link-local, CGNAT, documentation, benchmarking, multicast, broadcast; IPv4-mapped, NAT64
//!   and 6to4 IPv6 addresses by the IPv4 address they carry), with an allow-list override.
//!   CreatePermission and ChannelBind for a denied peer are answered 403.
//! * Loops: nothing is relayed to [`ServerConfig::own_addresses`] (the server's listening
//!   addresses), and a ChannelBind to one is answered 403.
//! * Quotas: [`ServerConfig::user_quota`] allocations per user (a REST credential's user is the
//!   part after the timestamp, so fresh credentials do not reset it) and
//!   [`ServerConfig::total_quota`] in all; past either, 486.
//! * Bandwidth: [`ServerConfig::max_bps`] bytes a second per allocation and direction, a token
//!   bucket with a second's worth of burst; what does not fit is dropped.
//! * Permissions per allocation are capped ([`ServerConfig::max_permissions`], 508 past it).
//! * Malformed input, indications and ChannelData that match nothing are dropped without an
//!   answer and counted ([`Metrics`]).

#[cfg(test)]
mod client_server_test;
#[cfg(test)]
mod policy_test;
#[cfg(test)]
mod server_test;

mod framing;
mod policy;

pub use framing::stream_frame_len;
pub use policy::{DEFAULT_DENIED_IPV4, DEFAULT_DENIED_IPV6, IpRange, PeerPolicy, embedded_ipv4};
pub use shared::TransportProtocol;
pub use stun::server::StreamError;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crypto::{HmacAlgorithm, RTCCryptoProvider, SecretVec, constant_time_eq};
use shared::error::{Error, Result};
use stun::attributes::*;
use stun::error_code::*;
use stun::fingerprint::FINGERPRINT;
use stun::integrity::{
    IntegrityAlgorithm, MessageIntegrity, MessageIntegritySha256, long_term_key,
};
use stun::message::*;
use stun::password_algorithm::PASSWORD_ALGORITHM_MD5;
use stun::server::{BindingServer, PerSourceRateLimiter};
use stun::textattrs::TextAttribute;
use stun::validated::{Rejection, ValidatedMessage, Validator, unknown_attributes_response};
use stun::xoraddr::XorMappedAddress;

use crate::proto::PROTO_UDP;
use crate::proto::chandata::ChannelData;
use crate::proto::channum::ChannelNumber;
use crate::proto::data::Data;
use crate::proto::lifetime::Lifetime;
use crate::proto::peeraddr::PeerAddress;
use crate::proto::relayaddr::RelayedAddress;
use crate::proto::reqfamily::{REQUESTED_FAMILY_IPV4, REQUESTED_FAMILY_IPV6};
use crate::proto::reqtrans::RequestedTransport;
use crate::rest::{rest_password, rest_username_expiry};

/// The realm a [`ServerConfig`] has by default.
pub const DEFAULT_REALM: &str = "rtci";
/// The SOFTWARE a [`ServerConfig`] has by default.
pub const DEFAULT_SOFTWARE: &str = "rtci";
/// The default allocation lifetime (RFC 8656 section 3.2: 10 minutes).
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(600);
/// The default longest allocation lifetime (RFC 8656 section 7.2: 3600 s recommended).
pub const DEFAULT_MAX_LIFETIME: Duration = Duration::from_secs(3600);
/// The permission lifetime (RFC 8656 section 9: 300 s).
pub const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
/// The channel binding lifetime (RFC 8656 section 12: 10 minutes).
pub const CHANNEL_LIFETIME: Duration = Duration::from_secs(600);
/// How long a nonce is accepted by default (coturn's `stale-nonce` default, 600 s).
pub const DEFAULT_NONCE_LIFETIME: Duration = Duration::from_secs(600);
/// The default cap on permissions per allocation.
pub const DEFAULT_MAX_PERMISSIONS: usize = 1024;
/// The longest message [`stream_frame_len`] needs to accept for any TURN message: a STUN
/// message of the largest length a STUN header can say, or a padded ChannelData message of
/// the largest.
pub const MAX_STREAM_FRAME: usize = MESSAGE_HEADER_SIZE + 65_532;

/// How often the timer sweeps expired allocations, permissions and channels.
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// Hex digits of a nonce's expiry, and of its MAC.
const NONCE_EXPIRY_HEX: usize = 16;
const NONCE_MAC_BYTES: usize = 12;

/// The long-term credentials a [`Server`] accepts: users with a password (or a precomputed
/// key), a REST shared secret, or both. A user listed by name is looked up first.
///
/// Passwords, keys and the secret are erased when this is dropped and never printed.
#[derive(Clone, Default)]
pub struct Credentials {
    users: HashMap<String, UserSecret>,
    rest_secret: Option<SecretVec>,
    rest_separator: Option<char>,
}

#[derive(Clone)]
enum UserSecret {
    Password(SecretVec),
    Key(SecretVec),
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("users", &self.users.len())
            .field(
                "rest_secret",
                &self.rest_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("rest_separator", &self.separator())
            .finish()
    }
}

impl Credentials {
    /// No users and no REST secret: every authenticated request is refused until some are
    /// added.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds (or replaces) a user with its password (coturn's `user=name:password`).
    #[must_use]
    pub fn with_user(mut self, username: &str, password: &str) -> Self {
        self.users.insert(
            username.to_owned(),
            UserSecret::Password(SecretVec::new(password.as_bytes().to_vec())),
        );
        self
    }

    /// Adds (or replaces) a user by its long-term key, MD5(username ":" realm ":" password)
    /// (coturn's `user=name:0x<hex key>`, from `turnadmin -k`): the password need not be
    /// stored. The key is only right for the server's realm.
    #[must_use]
    pub fn with_user_key(mut self, username: &str, key: Vec<u8>) -> Self {
        self.users
            .insert(username.to_owned(), UserSecret::Key(SecretVec::new(key)));
        self
    }

    /// Accepts REST credentials (coturn's `use-auth-secret` with `static-auth-secret`): a
    /// username `<unix expiry>[:<id>]` whose password is base64(HMAC-SHA1(secret, username)),
    /// refused once the expiry has passed ([`crate::rest`]).
    #[must_use]
    pub fn with_rest_secret(mut self, secret: Vec<u8>) -> Self {
        self.rest_secret = Some(SecretVec::new(secret));
        self
    }

    /// The separator between a REST username's timestamp and its id (coturn's
    /// `rest-api-separator`); `:` by default.
    #[must_use]
    pub fn with_rest_separator(mut self, separator: char) -> Self {
        self.rest_separator = Some(separator);
        self
    }

    /// How many users are listed.
    #[must_use]
    pub fn user_count(&self) -> usize {
        self.users.len()
    }

    /// Whether a REST secret is set.
    #[must_use]
    pub fn has_rest_secret(&self) -> bool {
        self.rest_secret.is_some()
    }

    fn separator(&self) -> char {
        self.rest_separator.unwrap_or(':')
    }
}

/// A [`Server`]'s configuration. [`Default`] is a server on the default realm with no
/// credentials, relaying IPv4 and IPv6 under the default [`PeerPolicy`], with no quota or
/// bandwidth limit.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The REALM of the long-term credentials (coturn's `realm`).
    pub realm: String,
    /// Who may allocate.
    pub credentials: Credentials,
    /// The SOFTWARE of responses, or `None` for none (coturn's `no-software-attribute`).
    pub software: Option<String>,
    /// Whether IPv4 relayed addresses are handed out.
    pub relay_ipv4: bool,
    /// Whether IPv6 relayed addresses are handed out.
    pub relay_ipv6: bool,
    /// The server's own transport addresses (its listeners, under their public addresses
    /// too): nothing is relayed to them, so a client cannot loop the relay into the server.
    pub own_addresses: Vec<SocketAddr>,
    /// Which peers may be reached.
    pub peer_policy: PeerPolicy,
    /// The lifetime of an allocation that asks for less, or for none.
    pub default_lifetime: Duration,
    /// The longest lifetime granted (coturn's `max-allocate-lifetime`).
    pub max_lifetime: Duration,
    /// How long a permission lasts.
    pub permission_lifetime: Duration,
    /// How long a channel binding lasts (coturn's `channel-lifetime`).
    pub channel_lifetime: Duration,
    /// How long a nonce is accepted (coturn's `stale-nonce`).
    pub nonce_lifetime: Duration,
    /// Allocations one user may hold at once; 0 for no limit (coturn's `user-quota`).
    pub user_quota: u32,
    /// Allocations the server holds at once; 0 for no limit (coturn's `total-quota`).
    pub total_quota: u32,
    /// Bytes a second an allocation may relay in each direction; 0 for no limit (coturn's
    /// `max-bps`, which is bytes a second as well).
    pub max_bps: u64,
    /// Permissions one allocation may hold at once.
    pub max_permissions: usize,
    /// Binding requests a source may send at once, and a second after that
    /// ([`PerSourceRateLimiter`]).
    pub binding_burst: u32,
    /// See [`binding_burst`](Self::binding_burst).
    pub binding_rate: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            realm: DEFAULT_REALM.to_owned(),
            credentials: Credentials::new(),
            software: Some(DEFAULT_SOFTWARE.to_owned()),
            relay_ipv4: true,
            relay_ipv6: true,
            own_addresses: vec![],
            peer_policy: PeerPolicy::new(),
            default_lifetime: DEFAULT_LIFETIME,
            max_lifetime: DEFAULT_MAX_LIFETIME,
            permission_lifetime: PERMISSION_LIFETIME,
            channel_lifetime: CHANNEL_LIFETIME,
            nonce_lifetime: DEFAULT_NONCE_LIFETIME,
            user_quota: 0,
            total_quota: 0,
            max_bps: 0,
            max_permissions: DEFAULT_MAX_PERMISSIONS,
            binding_burst: PerSourceRateLimiter::DEFAULT_BURST,
            binding_rate: PerSourceRateLimiter::DEFAULT_PER_SECOND,
        }
    }
}

/// The 5-tuple that names an allocation (RFC 8656 section 2): the client's address, the
/// server's address the client reached (the listener's), and the transport between them.
/// TLS counts as TCP and DTLS as UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FiveTuple {
    /// The client's address as the server sees it.
    pub client: SocketAddr,
    /// The server's address the client sent to.
    pub server: SocketAddr,
    /// UDP (or DTLS) or TCP (or TLS).
    pub protocol: TransportProtocol,
}

impl FiveTuple {
    fn is_stream(&self) -> bool {
        self.protocol == TransportProtocol::TCP
    }
}

impl fmt::Display for FiveTuple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} {} -> {}", self.protocol, self.client, self.server)
    }
}

/// A relay socket, as the core names it to the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RelayId(pub u64);

/// The address family of a relay socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddressFamily {
    /// IPv4.
    Ipv4,
    /// IPv6.
    Ipv6,
}

impl AddressFamily {
    fn of(ip: IpAddr) -> Self {
        if ip.is_ipv4() { Self::Ipv4 } else { Self::Ipv6 }
    }
}

/// Why an allocation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeleteReason {
    /// The client refreshed it with LIFETIME 0.
    Released,
    /// Its lifetime ran out.
    Expired,
    /// Its TCP (or TLS) connection closed.
    ConnectionClosed,
    /// The driver could not open its relay socket.
    RelayFailed,
}

/// Something worth counting or logging. Usernames may name a person; the secret and
/// passwords never appear.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerEvent {
    /// An allocation was granted.
    AllocationCreated {
        /// Its 5-tuple.
        tuple: FiveTuple,
        /// Its relay socket.
        relay: RelayId,
        /// Its relayed address.
        relayed: SocketAddr,
        /// The user it belongs to.
        username: String,
    },
    /// An allocation ended.
    AllocationDeleted {
        /// Its 5-tuple.
        tuple: FiveTuple,
        /// Its relay socket.
        relay: RelayId,
        /// Why.
        reason: DeleteReason,
    },
    /// A CreatePermission or ChannelBind named a peer the policy denies (answered 403).
    PeerDenied {
        /// The client's 5-tuple.
        tuple: FiveTuple,
        /// The peer.
        peer: SocketAddr,
    },
    /// An Allocate was refused for a quota (486).
    QuotaReached {
        /// The client's 5-tuple.
        tuple: FiveTuple,
        /// The user.
        username: String,
    },
}

/// What the driver does next: [`Server::poll_output`] until `None` after every input.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Output {
    /// Send `data` to the client of `tuple`, from `tuple.server` (on its TCP connection for a
    /// stream).
    ToClient {
        /// Where to.
        tuple: FiveTuple,
        /// The message.
        data: Vec<u8>,
    },
    /// Send `data` from relay socket `relay` to `peer`.
    ToPeer {
        /// The relay socket.
        relay: RelayId,
        /// Where to.
        peer: SocketAddr,
        /// The payload.
        data: Vec<u8>,
    },
    /// Open a UDP relay socket of `family` for the allocation of `tuple`, and answer with
    /// [`Server::relay_opened`].
    OpenRelay {
        /// The name the core gives it.
        relay: RelayId,
        /// Its address family.
        family: AddressFamily,
        /// The allocation it is for.
        tuple: FiveTuple,
    },
    /// Close relay socket `relay`; its allocation is gone.
    CloseRelay {
        /// The relay socket.
        relay: RelayId,
    },
    /// An event for metrics and logs.
    Event(ServerEvent),
}

/// Running totals, for metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metrics {
    /// Allocations granted.
    pub allocations_created: u64,
    /// Allocations ended, for any reason.
    pub allocations_deleted: u64,
    /// 401 answers to requests without integrity (the normal first step).
    pub challenges: u64,
    /// 401 answers to requests with the wrong user, password or an expired REST username.
    pub auth_failures: u64,
    /// 438 answers.
    pub stale_nonces: u64,
    /// 403 answers for a denied peer.
    pub peers_denied: u64,
    /// 486 answers.
    pub quota_refusals: u64,
    /// Other error responses sent.
    pub error_responses: u64,
    /// Binding requests answered.
    pub bindings: u64,
    /// Datagrams and payloads relayed to peers.
    pub packets_to_peers: u64,
    /// Bytes relayed to peers (payload only).
    pub bytes_to_peers: u64,
    /// Datagrams relayed to clients.
    pub packets_to_clients: u64,
    /// Bytes relayed to clients (payload only).
    pub bytes_to_clients: u64,
    /// Payloads dropped by the bandwidth limit.
    pub bandwidth_drops: u64,
    /// Payloads dropped because no permission or channel covered them.
    pub permission_drops: u64,
    /// Payloads to the server's own addresses dropped.
    pub loop_drops: u64,
    /// Input dropped as malformed or unexpected.
    pub malformed: u64,
}

/// A token bucket of bytes.
#[derive(Debug, Clone, Copy)]
struct ByteBucket {
    capacity: f64,
    rate: f64,
    tokens: f64,
    last: Instant,
}

impl ByteBucket {
    fn new(per_second: u64, now: Instant) -> Self {
        // u64 to f64 is exact well past any real bandwidth.
        let rate = per_second as f64;
        Self {
            capacity: rate,
            rate,
            tokens: rate,
            last: now,
        }
    }

    fn take(&mut self, now: Instant, bytes: usize) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
        if now > self.last {
            self.last = now;
        }
        let bytes = bytes as f64;
        if self.tokens >= bytes {
            self.tokens -= bytes;
            true
        } else {
            false
        }
    }
}

struct Channel {
    peer: SocketAddr,
    expires: Instant,
}

struct Allocation {
    relay: RelayId,
    /// `None` until the driver has opened the relay socket.
    relayed: Option<SocketAddr>,
    family: AddressFamily,
    username: String,
    quota_key: String,
    /// The Allocate's transaction, its integrity and key: a retransmission is answered again,
    /// and the deferred success response is signed with them.
    allocate_tid: TransactionId,
    integrity: IntegrityAlgorithm,
    key: SecretVec,
    lifetime: Duration,
    expires: Instant,
    permissions: HashMap<IpAddr, Instant>,
    channels: HashMap<u16, Channel>,
    channel_of_peer: HashMap<SocketAddr, u16>,
    to_peer: Option<ByteBucket>,
    to_client: Option<ByteBucket>,
}

impl Allocation {
    fn active(&self, now: Instant) -> bool {
        self.relayed.is_some() && self.expires > now
    }

    fn permitted(&self, now: Instant, ip: IpAddr) -> bool {
        self.permissions.get(&ip).is_some_and(|e| *e > now)
    }

    fn channel(&self, now: Instant, number: u16) -> Option<SocketAddr> {
        self.channels
            .get(&number)
            .filter(|c| c.expires > now)
            .map(|c| c.peer)
    }

    fn channel_for(&self, now: Instant, peer: SocketAddr) -> Option<u16> {
        let number = *self.channel_of_peer.get(&peer)?;
        self.channel(now, number).map(|_| number)
    }

    fn prune(&mut self, now: Instant) {
        self.permissions.retain(|_, e| *e > now);
        self.channels.retain(|_, c| c.expires > now);
        let channels = &self.channels;
        self.channel_of_peer
            .retain(|peer, n| channels.get(n).is_some_and(|c| c.peer == *peer));
    }
}

/// A request that passed the long-term credential checks.
struct Authenticated {
    request: ValidatedMessage,
    username: String,
    quota_key: String,
    key: SecretVec,
    integrity: IntegrityAlgorithm,
}

/// The sans-I/O TURN server. See the [module documentation](self).
pub struct Server {
    config: ServerConfig,
    provider: Arc<dyn RTCCryptoProvider>,
    known: Vec<AttrType>,
    user_keys: HashMap<String, SecretVec>,
    binding: BindingServer,
    binding_limiter: PerSourceRateLimiter,
    nonce_key: SecretVec,
    start: Instant,
    unix_anchor: (Instant, SystemTime),
    allocations: HashMap<FiveTuple, Allocation>,
    relays: HashMap<RelayId, FiveTuple>,
    quota_use: HashMap<String, u32>,
    next_relay: u64,
    next_sweep: Option<Instant>,
    outputs: VecDeque<Output>,
    metrics: Metrics,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("realm", &self.config.realm)
            .field("allocations", &self.allocations.len())
            .field("metrics", &self.metrics)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// A server with `config`, started at `now`, when the wall clock read `unix_time` (for
    /// REST credential expiry; keep it current with [`set_unix_time`](Self::set_unix_time)).
    ///
    /// # Errors
    ///
    /// Fails when the realm or SOFTWARE cannot be sent, a user's long-term key cannot be
    /// derived (a name, realm or password OpaqueString does not allow), the relay families
    /// are both off, or the provider cannot draw the nonce key.
    pub fn new(
        config: ServerConfig,
        provider: Arc<dyn RTCCryptoProvider>,
        now: Instant,
        unix_time: SystemTime,
    ) -> Result<Self> {
        if !config.relay_ipv4 && !config.relay_ipv6 {
            return Err(Error::Other("no relay address family is enabled".into()));
        }
        let mut probe = Message::new();
        probe.write_header();
        TextAttribute::new(ATTR_REALM, config.realm.clone()).add_to(&mut probe)?;
        let binding = BindingServer::new().with_software(config.software.clone())?;

        let mut user_keys = HashMap::new();
        for (name, secret) in &config.credentials.users {
            let key = match secret {
                UserSecret::Key(key) => key.clone(),
                UserSecret::Password(password) => {
                    let password = std::str::from_utf8(password.as_ref())
                        .map_err(|_| Error::Other("a password is not UTF-8".into()))?;
                    SecretVec::new(long_term_key(
                        PASSWORD_ALGORITHM_MD5,
                        name,
                        &config.realm,
                        password,
                        provider.crypto(),
                    )?)
                }
            };
            user_keys.insert(name.clone(), key);
        }

        let mut nonce_key = SecretVec::new(vec![0u8; 32]);
        provider
            .random()
            .fill_secret(nonce_key.as_mut())
            .map_err(|e| Error::Crypto(e.to_string()))?;

        let known = [
            &STUN_ATTRIBUTES[..],
            &[
                ATTR_CHANNEL_NUMBER,
                ATTR_LIFETIME,
                ATTR_XOR_PEER_ADDRESS,
                ATTR_DATA,
                ATTR_REQUESTED_ADDRESS_FAMILY,
                ATTR_REQUESTED_TRANSPORT,
            ],
        ]
        .concat();
        let binding_limiter = PerSourceRateLimiter::new(
            config.binding_burst,
            config.binding_rate,
            PerSourceRateLimiter::DEFAULT_MAX_SOURCES,
        );
        Ok(Self {
            config,
            provider,
            known,
            user_keys,
            binding,
            binding_limiter,
            nonce_key,
            start: now,
            unix_anchor: (now, unix_time),
            allocations: HashMap::new(),
            relays: HashMap::new(),
            quota_use: HashMap::new(),
            next_relay: 1,
            next_sweep: None,
            outputs: VecDeque::new(),
            metrics: Metrics::default(),
        })
    }

    /// The configuration.
    #[must_use]
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The running totals.
    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// How many allocations are held (pending ones included).
    #[must_use]
    pub fn allocation_count(&self) -> usize {
        self.allocations.len()
    }

    /// The relayed address of the allocation of `tuple`, once it has one.
    #[must_use]
    pub fn relayed_address(&self, tuple: &FiveTuple) -> Option<SocketAddr> {
        self.allocations.get(tuple)?.relayed
    }

    /// Tells the server that the wall clock reads `unix_time` at `now`. REST usernames expire
    /// against it; between calls it advances with `now`. A driver calls this with its timer.
    pub fn set_unix_time(&mut self, now: Instant, unix_time: SystemTime) {
        self.unix_anchor = (now, unix_time);
    }

    fn unix_now(&self, now: Instant) -> SystemTime {
        let (at, unix) = self.unix_anchor;
        if now >= at {
            unix + (now - at)
        } else {
            unix.checked_sub(at - now).unwrap_or(unix)
        }
    }

    /// The next output, if any. Drain this after every input.
    pub fn poll_output(&mut self) -> Option<Output> {
        self.outputs.pop_front()
    }

    /// When [`handle_timeout`](Self::handle_timeout) is next due, or `None` while there is
    /// nothing to expire.
    #[must_use]
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.allocations.is_empty() {
            None
        } else {
            Some(self.next_sweep.unwrap_or(self.start))
        }
    }

    /// Expires allocations, permissions and channels whose time has passed by `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        if self.next_sweep.is_some_and(|at| now < at) {
            return;
        }
        let expired: Vec<FiveTuple> = self
            .allocations
            .iter()
            .filter(|(_, a)| a.expires <= now)
            .map(|(t, _)| *t)
            .collect();
        for tuple in expired {
            self.delete_allocation(tuple, DeleteReason::Expired);
        }
        for allocation in self.allocations.values_mut() {
            allocation.prune(now);
        }
        self.next_sweep = Some(now + SWEEP_INTERVAL);
    }

    /// A TCP (or TLS) client connection closed: its allocation, if any, is deleted (RFC 8656
    /// section 3.1 ties a stream allocation to its connection).
    pub fn client_closed(&mut self, tuple: FiveTuple) {
        if self.allocations.contains_key(&tuple) {
            self.delete_allocation(tuple, DeleteReason::ConnectionClosed);
        }
    }

    /// The driver opened relay socket `relay` (an [`Output::OpenRelay`]) and peers reach it
    /// at `relayed` (the address handed to the client, the public one behind a NAT), or could
    /// not open it (`None`, answered 508).
    pub fn relay_opened(&mut self, now: Instant, relay: RelayId, relayed: Option<SocketAddr>) {
        let Some(tuple) = self.relays.get(&relay).copied() else {
            // The allocation went while the socket was being opened.
            if relayed.is_some() {
                self.outputs.push_back(Output::CloseRelay { relay });
            }
            return;
        };
        let Some(allocation) = self.allocations.get_mut(&tuple) else {
            return;
        };
        if allocation.relayed.is_some() {
            return;
        }
        let tid = allocation.allocate_tid;
        let integrity = allocation.integrity;
        let key = allocation.key.clone();
        match relayed {
            Some(relayed) => {
                allocation.relayed = Some(relayed);
                allocation.expires = now + allocation.lifetime;
                let username = allocation.username.clone();
                let response = self.allocate_success(tuple, tid, integrity, &key);
                self.metrics.allocations_created += 1;
                self.send(tuple, response);
                self.outputs
                    .push_back(Output::Event(ServerEvent::AllocationCreated {
                        tuple,
                        relay,
                        relayed,
                        username,
                    }));
            }
            None => {
                self.delete_allocation(tuple, DeleteReason::RelayFailed);
                let response = self.build(
                    METHOD_ALLOCATE,
                    CLASS_ERROR_RESPONSE,
                    tid,
                    vec![Box::new(CODE_INSUFFICIENT_CAPACITY)],
                    Some((key.as_ref(), integrity)),
                );
                self.metrics.error_responses += 1;
                self.send(tuple, response);
            }
        }
    }

    /// A datagram from a client (or one message framed off its stream with
    /// [`stream_frame_len`]).
    pub fn handle_client(&mut self, now: Instant, tuple: FiveTuple, data: &[u8]) {
        match data.first().map(|b| b >> 6) {
            Some(0b00) => self.client_stun(now, tuple, data),
            Some(0b01) => self.client_channel_data(now, tuple, data),
            _ => self.metrics.malformed += 1,
        }
    }

    /// A datagram relay socket `relay` received from `peer`.
    pub fn handle_peer(&mut self, now: Instant, relay: RelayId, peer: SocketAddr, data: &[u8]) {
        let Some(tuple) = self.relays.get(&relay).copied() else {
            self.metrics.malformed += 1;
            return;
        };
        let Some(allocation) = self.allocations.get_mut(&tuple) else {
            return;
        };
        if !allocation.active(now) || !allocation.permitted(now, peer.ip()) {
            self.metrics.permission_drops += 1;
            return;
        }
        if let Some(bucket) = &mut allocation.to_client
            && !bucket.take(now, data.len())
        {
            self.metrics.bandwidth_drops += 1;
            return;
        }
        let message = match allocation.channel_for(now, peer) {
            Some(number) => {
                let mut channel_data = ChannelData {
                    data: data.to_vec(),
                    number: ChannelNumber(number),
                    raw: Vec::with_capacity(data.len() + 8),
                };
                let encoded = if tuple.is_stream() {
                    channel_data.encode()
                } else {
                    channel_data.encode_unpadded()
                };
                encoded.ok().map(|()| channel_data.raw)
            }
            None => {
                let mut indication = Message::new();
                indication
                    .build(&[
                        Box::new(MessageType::new(METHOD_DATA, CLASS_INDICATION)),
                        Box::new(TransactionId::new()),
                        Box::new(PeerAddress {
                            ip: peer.ip(),
                            port: peer.port(),
                        }),
                        Box::new(Data(data.to_vec())),
                        Box::new(FINGERPRINT),
                    ])
                    .ok()
                    .map(|()| indication.raw)
            }
        };
        let Some(message) = message else {
            self.metrics.malformed += 1;
            return;
        };
        self.metrics.packets_to_clients += 1;
        self.metrics.bytes_to_clients += data.len() as u64;
        self.outputs.push_back(Output::ToClient {
            tuple,
            data: message,
        });
    }

    fn client_channel_data(&mut self, now: Instant, tuple: FiveTuple, data: &[u8]) {
        let mut channel_data = ChannelData {
            raw: data.to_vec(),
            ..Default::default()
        };
        if channel_data.decode().is_err() {
            self.metrics.malformed += 1;
            return;
        }
        let peer = self
            .allocations
            .get(&tuple)
            .filter(|a| a.active(now))
            .and_then(|a| a.channel(now, channel_data.number.0));
        match peer {
            Some(peer) => self.relay_to_peer(now, tuple, peer, channel_data.data),
            None => self.metrics.permission_drops += 1,
        }
    }

    fn relay_to_peer(&mut self, now: Instant, tuple: FiveTuple, peer: SocketAddr, data: Vec<u8>) {
        if self.config.own_addresses.contains(&peer) {
            self.metrics.loop_drops += 1;
            return;
        }
        let Some(allocation) = self.allocations.get_mut(&tuple) else {
            return;
        };
        if !allocation.permitted(now, peer.ip()) {
            self.metrics.permission_drops += 1;
            return;
        }
        if let Some(bucket) = &mut allocation.to_peer
            && !bucket.take(now, data.len())
        {
            self.metrics.bandwidth_drops += 1;
            return;
        }
        self.metrics.packets_to_peers += 1;
        self.metrics.bytes_to_peers += data.len() as u64;
        self.outputs.push_back(Output::ToPeer {
            relay: allocation.relay,
            peer,
            data,
        });
    }

    fn client_stun(&mut self, now: Instant, tuple: FiveTuple, data: &[u8]) {
        let mut message = Message::new();
        if data.len() < MESSAGE_HEADER_SIZE || message.unmarshal_binary(data).is_err() {
            self.metrics.malformed += 1;
            return;
        }
        let (method, class) = (message.typ.method, message.typ.class);
        match (method, class) {
            (METHOD_BINDING, CLASS_REQUEST) => {
                if let Some(response) =
                    self.binding
                        .handle_limited(data, tuple.client, now, &mut self.binding_limiter)
                {
                    self.metrics.bindings += 1;
                    self.send(tuple, Some(response));
                }
            }
            (METHOD_SEND, CLASS_INDICATION) => self.send_indication(now, tuple, &message),
            (
                METHOD_ALLOCATE | METHOD_REFRESH | METHOD_CREATE_PERMISSION | METHOD_CHANNEL_BIND,
                CLASS_REQUEST,
            ) => self.request(now, tuple, &message),
            _ => self.metrics.malformed += 1,
        }
    }

    fn send_indication(&mut self, now: Instant, tuple: FiveTuple, message: &Message) {
        let Ok(covered) = Validator::new()
            .known_attributes(&self.known)
            .unauthenticated(message)
        else {
            self.metrics.malformed += 1;
            return;
        };
        if !self.allocations.get(&tuple).is_some_and(|a| a.active(now)) {
            self.metrics.permission_drops += 1;
            return;
        }
        let mut peer = PeerAddress::default();
        let mut data = Data::default();
        if peer.get_from(&covered).is_err() || data.get_from(&covered).is_err() {
            self.metrics.malformed += 1;
            return;
        }
        let peer = SocketAddr::new(peer.ip, peer.port);
        self.relay_to_peer(now, tuple, peer, data.0);
    }

    fn request(&mut self, now: Instant, tuple: FiveTuple, message: &Message) {
        let auth = match self.authenticate(now, tuple, message) {
            Ok(auth) => auth,
            Err(response) => {
                self.send(tuple, response);
                return;
            }
        };
        let method = message.typ.method;
        if method != METHOD_ALLOCATE
            && let Some(allocation) = self.allocations.get(&tuple)
            && allocation.username != auth.username
        {
            // RFC 8656 section 5: the allocation's user only. Unsigned: the credentials are
            // not the allocation's.
            let response = self.error(&auth.request, CODE_WRONG_CREDENTIALS, None);
            self.send(tuple, response);
            return;
        }
        match method {
            METHOD_ALLOCATE => self.allocate(now, tuple, auth),
            METHOD_REFRESH => self.refresh(now, tuple, auth),
            METHOD_CREATE_PERMISSION => self.create_permission(now, tuple, auth),
            _ => self.channel_bind(now, tuple, auth),
        }
    }

    // --- Authentication ---------------------------------------------------------------

    /// RFC 8489 section 9.2.4, in its order. `Err` holds the answer (or `None` to drop).
    fn authenticate(
        &mut self,
        now: Instant,
        tuple: FiveTuple,
        message: &Message,
    ) -> std::result::Result<Authenticated, Option<Vec<u8>>> {
        // A wrong FINGERPRINT: not STUN, dropped.
        let covered = Validator::new().unauthenticated(message).map_err(|_| {
            self.metrics.malformed += 1;
            None
        })?;
        if !message.contains(ATTR_MESSAGE_INTEGRITY)
            && !message.contains(ATTR_MESSAGE_INTEGRITY_SHA256)
        {
            self.metrics.challenges += 1;
            return Err(self.challenge(now, tuple, message, CODE_UNAUTHORIZED));
        }
        let (Ok(username), Ok(_realm), Ok(nonce)) = (
            TextAttribute::get_from_as(&covered, ATTR_USERNAME),
            TextAttribute::get_from_as(&covered, ATTR_REALM),
            TextAttribute::get_from_as(&covered, ATTR_NONCE),
        ) else {
            return Err(self.error(message, CODE_BAD_REQUEST, None));
        };
        if !self.nonce_valid(now, tuple, &nonce.text) {
            self.metrics.stale_nonces += 1;
            return Err(self.challenge(now, tuple, message, CODE_STALE_NONCE));
        }
        let Some((key, quota_key)) = self.key_for(now, &username.text) else {
            self.metrics.auth_failures += 1;
            return Err(self.challenge(now, tuple, message, CODE_UNAUTHORIZED));
        };
        let crypto = self.provider.crypto();
        match Validator::new().known_attributes(&self.known).authenticate(
            message,
            key.as_ref(),
            crypto,
        ) {
            Ok(request) => {
                let integrity = request.integrity().unwrap_or(IntegrityAlgorithm::Sha1);
                Ok(Authenticated {
                    request,
                    username: username.text,
                    quota_key,
                    key,
                    integrity,
                })
            }
            Err(Rejection::IntegrityMismatch | Rejection::IntegrityMissing) => {
                self.metrics.auth_failures += 1;
                Err(self.challenge(now, tuple, message, CODE_UNAUTHORIZED))
            }
            Err(Rejection::UnknownAttributes(unknown)) => {
                // RFC 8489 section 6.3.1.1: the 420 to an authenticated request is signed.
                let algorithm = if message.contains(ATTR_MESSAGE_INTEGRITY_SHA256) {
                    IntegrityAlgorithm::Sha256
                } else {
                    IntegrityAlgorithm::Sha1
                };
                self.metrics.error_responses += 1;
                let then = [
                    integrity_setter(algorithm, key.as_ref(), self.provider.as_ref()),
                    Box::new(FINGERPRINT) as Box<dyn Setter>,
                ];
                Err(unknown_attributes_response(message, &unknown, &then)
                    .ok()
                    .map(|m| m.raw))
            }
            Err(_) => {
                self.metrics.malformed += 1;
                Err(None)
            }
        }
    }

    /// The long-term key of `username` and the name its quota is counted under, or `None`
    /// for an unknown user or an expired REST username.
    fn key_for(&self, now: Instant, username: &str) -> Option<(SecretVec, String)> {
        if let Some(key) = self.user_keys.get(username) {
            return Some((key.clone(), username.to_owned()));
        }
        let secret = self.config.credentials.rest_secret.as_ref()?;
        let separator = self.config.credentials.separator();
        let expiry = rest_username_expiry(username, separator)?;
        if expiry <= self.unix_now(now) {
            return None;
        }
        let crypto = self.provider.crypto();
        let password = rest_password(secret.as_ref(), username, crypto).ok()?;
        let password = std::str::from_utf8(password.as_ref()).ok()?;
        let key = long_term_key(
            PASSWORD_ALGORITHM_MD5,
            username,
            &self.config.realm,
            password,
            crypto,
        )
        .ok()?;
        let quota_key = username
            .split_once(separator)
            .map_or(username, |(_, id)| id)
            .to_owned();
        Some((SecretVec::new(key), quota_key))
    }

    /// A 401 or 438 with REALM and a fresh NONCE, unsigned (RFC 8489 section 9.2.4).
    fn challenge(
        &self,
        now: Instant,
        tuple: FiveTuple,
        request: &Message,
        code: ErrorCode,
    ) -> Option<Vec<u8>> {
        let nonce = self.new_nonce(now, tuple)?;
        self.build(
            request.typ.method,
            CLASS_ERROR_RESPONSE,
            request.transaction_id,
            vec![
                Box::new(code),
                Box::new(TextAttribute::new(ATTR_REALM, self.config.realm.clone())),
                Box::new(TextAttribute::new(ATTR_NONCE, nonce)),
            ],
            None,
        )
    }

    fn nonce_mac(&self, expiry: u64, tuple: FiveTuple) -> Option<[u8; NONCE_MAC_BYTES]> {
        let mut mac = self
            .provider
            .crypto()
            .new_hmac(HmacAlgorithm::Sha256, self.nonce_key.as_ref())
            .ok()?;
        let mut out = vec![0u8; mac.output_len()];
        let protocol: u8 = if tuple.is_stream() { 6 } else { 17 };
        mac.sign(
            &[
                &expiry.to_be_bytes(),
                &socket_addr_bytes(tuple.client),
                &socket_addr_bytes(tuple.server),
                &[protocol],
            ],
            &mut out,
        )
        .ok()?;
        let mut tag = [0u8; NONCE_MAC_BYTES];
        tag.copy_from_slice(out.get(..NONCE_MAC_BYTES)?);
        Some(tag)
    }

    fn new_nonce(&self, now: Instant, tuple: FiveTuple) -> Option<String> {
        let expiry =
            (now.saturating_duration_since(self.start) + self.config.nonce_lifetime).as_secs();
        let mac = self.nonce_mac(expiry, tuple)?;
        let mut nonce = format!("{expiry:0width$x}", width = NONCE_EXPIRY_HEX);
        for b in mac {
            nonce.push_str(&format!("{b:02x}"));
        }
        Some(nonce)
    }

    fn nonce_valid(&self, now: Instant, tuple: FiveTuple, nonce: &str) -> bool {
        if nonce.len() != NONCE_EXPIRY_HEX + 2 * NONCE_MAC_BYTES || !nonce.is_ascii() {
            return false;
        }
        let (expiry, mac) = nonce.split_at(NONCE_EXPIRY_HEX);
        let Ok(expiry) = u64::from_str_radix(expiry, 16) else {
            return false;
        };
        let Some(given) = decode_hex(mac) else {
            return false;
        };
        let Some(expected) = self.nonce_mac(expiry, tuple) else {
            return false;
        };
        constant_time_eq(&given, &expected)
            && now.saturating_duration_since(self.start).as_secs() < expiry
    }

    // --- Responses ------------------------------------------------------------------------

    fn build(
        &self,
        method: Method,
        class: MessageClass,
        tid: TransactionId,
        attrs: Vec<Box<dyn Setter + '_>>,
        sign: Option<(&[u8], IntegrityAlgorithm)>,
    ) -> Option<Vec<u8>> {
        let mut setters: Vec<Box<dyn Setter + '_>> =
            vec![Box::new(MessageType::new(method, class)), Box::new(tid)];
        setters.extend(attrs);
        if let Some(software) = &self.config.software {
            setters.push(Box::new(TextAttribute::new(
                ATTR_SOFTWARE,
                software.clone(),
            )));
        }
        if let Some((key, algorithm)) = sign {
            setters.push(integrity_setter(algorithm, key, self.provider.as_ref()));
        }
        setters.push(Box::new(FINGERPRINT));
        let mut message = Message::new();
        message.build(&setters).ok().map(|()| message.raw)
    }

    /// An error response to `request` with `code`, signed when `auth` is given.
    fn error(
        &mut self,
        request: &Message,
        code: ErrorCode,
        auth: Option<&Authenticated>,
    ) -> Option<Vec<u8>> {
        self.metrics.error_responses += 1;
        self.build(
            request.typ.method,
            CLASS_ERROR_RESPONSE,
            request.transaction_id,
            vec![Box::new(code)],
            auth.map(|a| (a.key.as_ref(), a.integrity)),
        )
    }

    fn signed_error(&mut self, tuple: FiveTuple, auth: &Authenticated, code: ErrorCode) {
        let response = self.error(&auth.request, code, Some(auth));
        self.send(tuple, response);
    }

    fn success(
        &mut self,
        tuple: FiveTuple,
        auth: &Authenticated,
        attrs: Vec<Box<dyn Setter + '_>>,
    ) {
        let response = self.build(
            auth.request.typ.method,
            CLASS_SUCCESS_RESPONSE,
            auth.request.transaction_id,
            attrs,
            Some((auth.key.as_ref(), auth.integrity)),
        );
        self.send(tuple, response);
    }

    fn allocate_success(
        &self,
        tuple: FiveTuple,
        tid: TransactionId,
        integrity: IntegrityAlgorithm,
        key: &SecretVec,
    ) -> Option<Vec<u8>> {
        let allocation = self.allocations.get(&tuple)?;
        let relayed = allocation.relayed?;
        self.build(
            METHOD_ALLOCATE,
            CLASS_SUCCESS_RESPONSE,
            tid,
            vec![
                Box::new(RelayedAddress {
                    ip: relayed.ip(),
                    port: relayed.port(),
                }),
                Box::new(Lifetime(allocation.lifetime)),
                Box::new(XorMappedAddress {
                    ip: tuple.client.ip(),
                    port: tuple.client.port(),
                }),
            ],
            Some((key.as_ref(), integrity)),
        )
    }

    fn send(&mut self, tuple: FiveTuple, data: Option<Vec<u8>>) {
        if let Some(data) = data {
            self.outputs.push_back(Output::ToClient { tuple, data });
        }
    }

    // --- Methods --------------------------------------------------------------------------

    /// The lifetime a request asks for, clamped (RFC 8656 sections 7.2 and 7.3), or zero.
    fn requested_lifetime(&self, request: &Message) -> Duration {
        let mut lifetime = Lifetime::default();
        if lifetime.get_from(request).is_err() {
            return self.config.default_lifetime;
        }
        if lifetime.0.is_zero() {
            return Duration::ZERO;
        }
        lifetime
            .0
            .min(self.config.max_lifetime)
            .max(self.config.default_lifetime)
    }

    fn allocate(&mut self, now: Instant, tuple: FiveTuple, auth: Authenticated) {
        if let Some(existing) = self.allocations.get(&tuple) {
            if existing.allocate_tid == auth.request.transaction_id {
                // A retransmission (RFC 8656 section 7.2): the same answer, or nothing yet
                // while the relay socket is being opened.
                if existing.relayed.is_some() {
                    let response = self.allocate_success(
                        tuple,
                        existing.allocate_tid,
                        existing.integrity,
                        &existing.key.clone(),
                    );
                    self.send(tuple, response);
                }
            } else {
                self.signed_error(tuple, &auth, CODE_ALLOC_MISMATCH);
            }
            return;
        }
        let mut transport = RequestedTransport::default();
        if transport.get_from(&auth.request).is_err() {
            return self.signed_error(tuple, &auth, CODE_BAD_REQUEST);
        }
        if transport.protocol != PROTO_UDP {
            // TCP relaying (RFC 6062) is not implemented.
            return self.signed_error(tuple, &auth, CODE_UNSUPPORTED_TRANS_PROTO);
        }
        let family = match requested_family(&auth.request) {
            RequestedFamily::Absent => AddressFamily::Ipv4,
            RequestedFamily::Family(family) => family,
            RequestedFamily::Unknown => {
                return self.signed_error(tuple, &auth, CODE_ADDR_FAMILY_NOT_SUPPORTED);
            }
            RequestedFamily::Malformed => {
                return self.signed_error(tuple, &auth, CODE_BAD_REQUEST);
            }
        };
        let supported = match family {
            AddressFamily::Ipv4 => self.config.relay_ipv4,
            AddressFamily::Ipv6 => self.config.relay_ipv6,
        };
        if !supported {
            return self.signed_error(tuple, &auth, CODE_ADDR_FAMILY_NOT_SUPPORTED);
        }
        let total_full = self.config.total_quota > 0
            && self.allocations.len() >= self.config.total_quota as usize;
        let user_full = self.config.user_quota > 0
            && self.quota_use.get(&auth.quota_key).copied().unwrap_or(0) >= self.config.user_quota;
        if total_full || user_full {
            self.metrics.quota_refusals += 1;
            self.outputs
                .push_back(Output::Event(ServerEvent::QuotaReached {
                    tuple,
                    username: auth.username.clone(),
                }));
            return self.signed_error(tuple, &auth, CODE_ALLOC_QUOTA_REACHED);
        }

        let lifetime = self.requested_lifetime(&auth.request);
        // An Allocate asking for LIFETIME 0 gets the default (section 7.2: the minimum is the
        // default lifetime).
        let lifetime = if lifetime.is_zero() {
            self.config.default_lifetime
        } else {
            lifetime
        };
        let relay = RelayId(self.next_relay);
        self.next_relay += 1;
        let bucket = (self.config.max_bps > 0).then(|| ByteBucket::new(self.config.max_bps, now));
        *self.quota_use.entry(auth.quota_key.clone()).or_insert(0) += 1;
        self.allocations.insert(
            tuple,
            Allocation {
                relay,
                relayed: None,
                family,
                username: auth.username,
                quota_key: auth.quota_key,
                allocate_tid: auth.request.transaction_id,
                integrity: auth.integrity,
                key: auth.key,
                lifetime,
                // Until the socket is open; reset then.
                expires: now + lifetime,
                permissions: HashMap::new(),
                channels: HashMap::new(),
                channel_of_peer: HashMap::new(),
                to_peer: bucket,
                to_client: bucket,
            },
        );
        self.relays.insert(relay, tuple);
        if self.next_sweep.is_none() {
            self.next_sweep = Some(now + SWEEP_INTERVAL);
        }
        self.outputs.push_back(Output::OpenRelay {
            relay,
            family,
            tuple,
        });
    }

    fn refresh(&mut self, now: Instant, tuple: FiveTuple, auth: Authenticated) {
        let Some(allocation) = self.allocations.get(&tuple).filter(|a| a.active(now)) else {
            return self.signed_error(tuple, &auth, CODE_ALLOC_MISMATCH);
        };
        // RFC 8656 section 7.3: a family other than the allocation's is 443.
        match requested_family(&auth.request) {
            RequestedFamily::Absent => {}
            RequestedFamily::Family(family) if family == allocation.family => {}
            RequestedFamily::Malformed => {
                return self.signed_error(tuple, &auth, CODE_BAD_REQUEST);
            }
            _ => return self.signed_error(tuple, &auth, CODE_PEER_ADDR_FAMILY_MISMATCH),
        }
        let lifetime = self.requested_lifetime(&auth.request);
        if lifetime.is_zero() {
            self.delete_allocation(tuple, DeleteReason::Released);
        } else if let Some(allocation) = self.allocations.get_mut(&tuple) {
            allocation.lifetime = lifetime;
            allocation.expires = now + lifetime;
        }
        self.success(tuple, &auth, vec![Box::new(Lifetime(lifetime))]);
    }

    /// The XOR-PEER-ADDRESS attributes of `request`, in order; `None` when one does not
    /// decode.
    fn peers(request: &Message) -> Option<Vec<SocketAddr>> {
        request
            .attributes
            .0
            .iter()
            .filter(|a| a.typ == ATTR_XOR_PEER_ADDRESS)
            .map(|a| {
                let mut one = Message::new();
                one.transaction_id = request.transaction_id;
                one.add(a.typ, &a.value);
                let mut peer = PeerAddress::default();
                peer.get_from(&one).ok()?;
                Some(SocketAddr::new(peer.ip, peer.port))
            })
            .collect()
    }

    /// The answer to a peer an allocation of `family` may not use: 443 for the wrong family,
    /// 403 for a denied address.
    fn check_peer(
        &mut self,
        tuple: FiveTuple,
        family: AddressFamily,
        peer: SocketAddr,
    ) -> Option<ErrorCode> {
        if AddressFamily::of(peer.ip()) != family {
            return Some(CODE_PEER_ADDR_FAMILY_MISMATCH);
        }
        if !self.config.peer_policy.is_allowed(peer.ip()) {
            self.metrics.peers_denied += 1;
            self.outputs
                .push_back(Output::Event(ServerEvent::PeerDenied { tuple, peer }));
            return Some(CODE_FORBIDDEN);
        }
        None
    }

    fn create_permission(&mut self, now: Instant, tuple: FiveTuple, auth: Authenticated) {
        let Some(family) = self
            .allocations
            .get(&tuple)
            .filter(|a| a.active(now))
            .map(|a| a.family)
        else {
            return self.signed_error(tuple, &auth, CODE_ALLOC_MISMATCH);
        };
        let peers = match Self::peers(&auth.request) {
            Some(peers) if !peers.is_empty() => peers,
            _ => return self.signed_error(tuple, &auth, CODE_BAD_REQUEST),
        };
        for peer in &peers {
            if let Some(code) = self.check_peer(tuple, family, *peer) {
                return self.signed_error(tuple, &auth, code);
            }
        }
        let lifetime = self.config.permission_lifetime;
        let max = self.config.max_permissions;
        let Some(allocation) = self.allocations.get_mut(&tuple) else {
            return;
        };
        allocation.permissions.retain(|_, e| *e > now);
        let new = peers
            .iter()
            .map(SocketAddr::ip)
            .filter(|ip| !allocation.permissions.contains_key(ip))
            .collect::<std::collections::HashSet<_>>()
            .len();
        if allocation.permissions.len() + new > max {
            return self.signed_error(tuple, &auth, CODE_INSUFFICIENT_CAPACITY);
        }
        for peer in &peers {
            allocation.permissions.insert(peer.ip(), now + lifetime);
        }
        self.success(tuple, &auth, vec![]);
    }

    fn channel_bind(&mut self, now: Instant, tuple: FiveTuple, auth: Authenticated) {
        let Some(family) = self
            .allocations
            .get(&tuple)
            .filter(|a| a.active(now))
            .map(|a| a.family)
        else {
            return self.signed_error(tuple, &auth, CODE_ALLOC_MISMATCH);
        };
        let mut number = ChannelNumber::default();
        let mut peer = PeerAddress::default();
        if number.get_from(&auth.request).is_err()
            || !number.valid()
            || peer.get_from(&auth.request).is_err()
        {
            return self.signed_error(tuple, &auth, CODE_BAD_REQUEST);
        }
        let peer = SocketAddr::new(peer.ip, peer.port);
        if let Some(code) = self.check_peer(tuple, family, peer) {
            return self.signed_error(tuple, &auth, code);
        }
        if self.config.own_addresses.contains(&peer) {
            self.metrics.peers_denied += 1;
            self.outputs
                .push_back(Output::Event(ServerEvent::PeerDenied { tuple, peer }));
            return self.signed_error(tuple, &auth, CODE_FORBIDDEN);
        }
        let (channel_lifetime, permission_lifetime) = (
            self.config.channel_lifetime,
            self.config.permission_lifetime,
        );
        let max = self.config.max_permissions;
        let Some(allocation) = self.allocations.get_mut(&tuple) else {
            return;
        };
        // RFC 8656 section 11.2: the channel is unbound or bound to this peer, and the peer
        // is unbound or bound to this channel.
        let channel_peer = allocation.channel(now, number.0);
        let peer_channel = allocation.channel_for(now, peer);
        if channel_peer.is_some_and(|p| p != peer) || peer_channel.is_some_and(|n| n != number.0) {
            return self.signed_error(tuple, &auth, CODE_BAD_REQUEST);
        }
        if !allocation.permitted(now, peer.ip()) {
            allocation.permissions.retain(|_, e| *e > now);
            if allocation.permissions.len() >= max {
                return self.signed_error(tuple, &auth, CODE_INSUFFICIENT_CAPACITY);
            }
        }
        allocation.channels.insert(
            number.0,
            Channel {
                peer,
                expires: now + channel_lifetime,
            },
        );
        allocation.channel_of_peer.insert(peer, number.0);
        allocation
            .permissions
            .insert(peer.ip(), now + permission_lifetime);
        self.success(tuple, &auth, vec![]);
    }

    fn delete_allocation(&mut self, tuple: FiveTuple, reason: DeleteReason) {
        let Some(allocation) = self.allocations.remove(&tuple) else {
            return;
        };
        self.relays.remove(&allocation.relay);
        if let Some(count) = self.quota_use.get_mut(&allocation.quota_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.quota_use.remove(&allocation.quota_key);
            }
        }
        if allocation.relayed.is_some() {
            self.metrics.allocations_deleted += 1;
        }
        if self.allocations.is_empty() {
            self.next_sweep = None;
        }
        self.outputs.push_back(Output::CloseRelay {
            relay: allocation.relay,
        });
        self.outputs
            .push_back(Output::Event(ServerEvent::AllocationDeleted {
                tuple,
                relay: allocation.relay,
                reason,
            }));
    }
}

/// What REQUESTED-ADDRESS-FAMILY says.
enum RequestedFamily {
    Absent,
    Family(AddressFamily),
    /// A value other than IPv4 and IPv6: a family the server does not support (440).
    Unknown,
    /// Not four bytes.
    Malformed,
}

fn requested_family(request: &Message) -> RequestedFamily {
    let Ok(value) = request.get(ATTR_REQUESTED_ADDRESS_FAMILY) else {
        return RequestedFamily::Absent;
    };
    if value.len() != 4 {
        return RequestedFamily::Malformed;
    }
    match value[0] {
        v if v == REQUESTED_FAMILY_IPV4.0 => RequestedFamily::Family(AddressFamily::Ipv4),
        v if v == REQUESTED_FAMILY_IPV6.0 => RequestedFamily::Family(AddressFamily::Ipv6),
        _ => RequestedFamily::Unknown,
    }
}

fn integrity_setter<'a>(
    algorithm: IntegrityAlgorithm,
    key: &[u8],
    provider: &'a dyn RTCCryptoProvider,
) -> Box<dyn Setter + 'a> {
    let crypto = provider.crypto();
    match algorithm {
        IntegrityAlgorithm::Sha1 => Box::new(MessageIntegrity::new_raw_integrity_with_provider(
            key.to_vec(),
            crypto,
        )),
        IntegrityAlgorithm::Sha256 => {
            Box::new(MessageIntegritySha256::new_raw(key.to_vec(), crypto))
        }
    }
}

fn socket_addr_bytes(addr: SocketAddr) -> Vec<u8> {
    let mut out = match addr.ip() {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    out.extend_from_slice(&addr.port().to_be_bytes());
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}
