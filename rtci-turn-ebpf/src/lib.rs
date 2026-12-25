//! Linux eBPF XDP & TC kernel fast-path offload for `rtci-turn` `ChannelData` relaying.
//!
//! This crate provides:
//! - [`abi`]: C-compatible `#[repr(C)]` map keys, values, and per-CPU stats structs
//!   matching `bpf/turn_offload.c` (available on all platforms).
//! - [`rewrite`]: Pure-Rust reference implementation of the RFC 1624 incremental checksum
//!   and TURN `ChannelData` packet rewrite logic (available on all platforms).
//! - [`TurnOffload`]: User-space controller that loads `turn_offload.o` via `aya` on
//!   Linux (`XdpNative`, `XdpGeneric`, `Tc`, or `Auto` with graceful fallback) and
//!   returns [`OffloadError::UnsupportedPlatform`] on non-Linux targets so callers fall
//!   back cleanly to user-space relaying.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

pub mod abi;
pub mod rewrite;

#[cfg(test)]
mod lean_oracle_test;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod stub;

use std::fmt;
use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use thiserror::Error;

pub use abi::{
    CHANNEL_MAX, CHANNEL_MIN, ChannelActionV6, ChannelKeyV6, ClientToPeerKey, ClientToPeerVal,
    OffloadStats, PeerActionV6, PeerKeyV6, PeerToClientKey, PeerToClientVal, RateLimitState,
    TURN_FLAG_STATIC_L2, TURN_FLAG_ZERO_UDP_CSUM, TURN_OFFLOAD_MAX_ENTRIES,
};
pub use rewrite::{PolicerVerdict, RateLimiter};

#[cfg(target_os = "linux")]
use linux::LinuxOffload as PlatformOffload;
#[cfg(not(target_os = "linux"))]
use stub::StubOffload as PlatformOffload;

/// Returns the current Linux `CLOCK_MONOTONIC` timestamp in nanoseconds matching
/// kernel `bpf_ktime_get_ns()`, or `0` on non-Linux platforms.
#[inline]
#[must_use]
pub fn monotonic_now_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        linux::monotonic_now_ns()
    }
    #[cfg(not(target_os = "linux"))]
    {
        stub::monotonic_now_ns()
    }
}

/// Computes a monotonic expiry timestamp `ttl` nanoseconds from now (`>= 1` on Linux,
/// `0` on non-Linux).
#[inline]
#[must_use]
pub fn expiry_after(ttl: Duration) -> u64 {
    let now = monotonic_now_ns();
    if now == 0 {
        return 0;
    }
    let delta = u64::try_from(ttl.as_nanos()).unwrap_or(u64::MAX);
    now.saturating_add(delta).max(1)
}

/// Requested or active eBPF offload attachment mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OffloadEngine {
    /// Disable kernel offload; relay entirely in user space.
    #[default]
    None,
    /// Prefer native driver XDP (`XdpNative`) and fall back to TC ingress (`Tc`).
    Auto,
    /// Native driver XDP (`XDP_FLAGS_DRV_MODE`).
    XdpNative,
    /// Generic SKB-mode XDP (`XDP_FLAGS_SKB_MODE`).
    XdpGeneric,
    /// Linux Traffic Control (`clsact` / TCX) ingress classifier (`BPF_PROG_TYPE_SCHED_CLS`).
    Tc,
}

impl fmt::Display for OffloadEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Auto => "auto",
            Self::XdpNative => "xdp",
            Self::XdpGeneric => "xdp-generic",
            Self::Tc => "tc",
        })
    }
}

/// Error returned when parsing an [`OffloadEngine`] string fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid offload engine {value:?}: expected one of none, auto, xdp, xdp-generic, tc")]
pub struct ParseOffloadEngineError {
    /// The unrecognized value.
    pub value: String,
}

impl FromStr for OffloadEngine {
    type Err = ParseOffloadEngineError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Ok(Self::None),
            "auto" => Ok(Self::Auto),
            "xdp" | "xdp-native" => Ok(Self::XdpNative),
            "xdp-generic" | "xdp-skb" => Ok(Self::XdpGeneric),
            "tc" => Ok(Self::Tc),
            _ => Err(ParseOffloadEngineError {
                value: s.to_owned(),
            }),
        }
    }
}

/// Configuration for attaching [`TurnOffload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadConfig {
    /// Offload engine mode (`None`, `Auto`, `XdpNative`, `XdpGeneric`, or `Tc`).
    pub engine: OffloadEngine,
    /// Network interfaces to attach the ingress BPF program to (e.g. `["eth0"]`).
    pub interfaces: Vec<String>,
    /// Optional explicit path to the compiled `turn_offload.o` BPF ELF object.
    /// When `None`, standard locations and `RTCI_TURN_EBPF_ELF` are searched.
    pub bpf_elf_path: Option<PathBuf>,
    /// Maximum number of active channel routes per direction (`CLIENT_TO_PEER` and
    /// `PEER_TO_CLIENT`). Defaults to [`TURN_OFFLOAD_MAX_ENTRIES`] (65,536).
    pub max_entries: u32,
}

impl Default for OffloadConfig {
    fn default() -> Self {
        Self {
            engine: OffloadEngine::None,
            interfaces: Vec::new(),
            bpf_elf_path: None,
            max_entries: TURN_OFFLOAD_MAX_ENTRIES,
        }
    }
}

/// A bidirectional IPv4 UDP TURN `ChannelData` route to install in kernel BPF maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelOffloadRoute {
    /// Client socket address (`client_ip:client_port`).
    pub client: SocketAddrV4,
    /// TURN server listener socket address (`server_ip:server_port`).
    pub server: SocketAddrV4,
    /// Allocated TURN relay socket address (`relay_ip:relay_port`).
    pub relay: SocketAddrV4,
    /// Authorized peer socket address (`peer_ip:peer_port`).
    pub peer: SocketAddrV4,
    /// Bound TURN ChannelData channel number (`0x4000..=0x7FFF`).
    pub channel: u16,
    /// Kernel `CLOCK_MONOTONIC` expiry timestamp in nanoseconds (`0` = no expiry).
    pub expiry_ns: u64,
    /// Bitmask of `TURN_FLAG_*` options.
    pub flags: u16,
    /// Optional static egress interface index for client -> peer packets (`0` = FIB lookup).
    pub out_ifindex_c2p: u32,
    /// Optional static source MAC for client -> peer packets.
    pub src_mac_c2p: [u8; 6],
    /// Optional static destination MAC for client -> peer packets.
    pub dst_mac_c2p: [u8; 6],
    /// Optional static egress interface index for peer -> client packets (`0` = FIB lookup).
    pub out_ifindex_p2c: u32,
    /// Optional static source MAC for peer -> client packets.
    pub src_mac_p2c: [u8; 6],
    /// Optional static destination MAC for peer -> client packets.
    pub dst_mac_p2c: [u8; 6],
}

impl ChannelOffloadRoute {
    /// Creates a route using dynamic kernel `bpf_fib_lookup` resolution (`flags = 0`).
    #[inline]
    #[must_use]
    pub const fn new(
        client: SocketAddrV4,
        server: SocketAddrV4,
        relay: SocketAddrV4,
        peer: SocketAddrV4,
        channel: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            client,
            server,
            relay,
            peer,
            channel,
            expiry_ns,
            flags: 0,
            out_ifindex_c2p: 0,
            src_mac_c2p: [0; 6],
            dst_mac_c2p: [0; 6],
            out_ifindex_p2c: 0,
            src_mac_p2c: [0; 6],
            dst_mac_p2c: [0; 6],
        }
    }

    /// Converts this route into the C-ABI `(c2p_key, c2p_val, p2c_key, p2c_val)` tuple.
    pub fn to_abi(
        &self,
    ) -> Result<
        (
            ClientToPeerKey,
            ClientToPeerVal,
            PeerToClientKey,
            PeerToClientVal,
        ),
        OffloadError,
    > {
        if !(CHANNEL_MIN..=CHANNEL_MAX).contains(&self.channel) {
            return Err(OffloadError::InvalidChannel {
                channel: self.channel,
            });
        }
        if self.server.ip().is_unspecified()
            || self.relay.ip().is_unspecified()
            || self.client.ip().is_unspecified()
            || self.peer.ip().is_unspecified()
        {
            return Err(OffloadError::InvalidRoute {
                reason: "offload routes require concrete non-zero IPv4 addresses",
            });
        }
        if self.client.port() == 0
            || self.server.port() == 0
            || self.relay.port() == 0
            || self.peer.port() == 0
        {
            return Err(OffloadError::InvalidRoute {
                reason: "offload routes require non-zero UDP ports",
            });
        }

        let c2p_key = ClientToPeerKey::new(
            *self.client.ip(),
            *self.server.ip(),
            self.client.port(),
            self.server.port(),
            self.channel,
        );
        let mut c2p_val = ClientToPeerVal::new(
            *self.relay.ip(),
            *self.peer.ip(),
            self.relay.port(),
            self.peer.port(),
            self.expiry_ns,
        );
        c2p_val.flags = self.flags;
        c2p_val.out_ifindex = self.out_ifindex_c2p;
        c2p_val.src_mac = self.src_mac_c2p;
        c2p_val.dst_mac = self.dst_mac_c2p;

        let p2c_key = PeerToClientKey::new(
            *self.peer.ip(),
            *self.relay.ip(),
            self.peer.port(),
            self.relay.port(),
        );
        let mut p2c_val = PeerToClientVal::new(
            *self.server.ip(),
            *self.client.ip(),
            self.server.port(),
            self.client.port(),
            self.channel,
            self.expiry_ns,
        );
        p2c_val.flags = self.flags;
        p2c_val.out_ifindex = self.out_ifindex_p2c;
        p2c_val.src_mac = self.src_mac_p2c;
        p2c_val.dst_mac = self.dst_mac_p2c;

        Ok((c2p_key, c2p_val, p2c_key, p2c_val))
    }
}

/// A bidirectional IPv6 UDP TURN `ChannelData` route with optional token-bucket rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelOffloadRouteV6 {
    /// Client IPv6 socket address (`[client_ip]:client_port`).
    pub client: SocketAddrV6,
    /// TURN server IPv6 listener socket address (`[server_ip]:server_port`).
    pub server: SocketAddrV6,
    /// Allocated TURN relay IPv6 socket address (`[relay_ip]:relay_port`).
    pub relay: SocketAddrV6,
    /// Authorized peer IPv6 socket address (`[peer_ip]:peer_port`).
    pub peer: SocketAddrV6,
    /// Bound TURN ChannelData channel number (`0x4000..=0x7FFF`).
    pub channel: u16,
    /// Kernel `CLOCK_MONOTONIC` expiry timestamp in nanoseconds (`0` = no expiry).
    pub expiry_ns: u64,
    /// Maximum sustained relay rate in bits per second (`0` = unlimited).
    pub max_bps: u64,
    /// Token-bucket burst capacity in bytes (`0` = derive default burst from `max_bps`).
    pub burst_bytes: u64,
    /// Bitmask of `TURN_FLAG_*` options.
    pub flags: u16,
    /// Optional static egress interface index for client -> peer packets (`0` = FIB lookup).
    pub out_ifindex_c2p: u32,
    /// Optional static source MAC for client -> peer packets.
    pub src_mac_c2p: [u8; 6],
    /// Optional static destination MAC for client -> peer packets.
    pub dst_mac_c2p: [u8; 6],
    /// Optional static egress interface index for peer -> client packets (`0` = FIB lookup).
    pub out_ifindex_p2c: u32,
    /// Optional static source MAC for peer -> client packets.
    pub src_mac_p2c: [u8; 6],
    /// Optional static destination MAC for peer -> client packets.
    pub dst_mac_p2c: [u8; 6],
}

impl ChannelOffloadRouteV6 {
    /// Creates an IPv6 route using dynamic kernel `bpf_fib_lookup` resolution and no rate limit.
    #[inline]
    #[must_use]
    pub const fn new(
        client: SocketAddrV6,
        server: SocketAddrV6,
        relay: SocketAddrV6,
        peer: SocketAddrV6,
        channel: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            client,
            server,
            relay,
            peer,
            channel,
            expiry_ns,
            max_bps: 0,
            burst_bytes: 0,
            flags: 0,
            out_ifindex_c2p: 0,
            src_mac_c2p: [0; 6],
            dst_mac_c2p: [0; 6],
            out_ifindex_p2c: 0,
            src_mac_p2c: [0; 6],
            dst_mac_p2c: [0; 6],
        }
    }

    /// Sets the sustained `max_bps` rate limit (deriving a default burst when `burst_bytes == 0`).
    #[inline]
    #[must_use]
    pub const fn with_max_bps(mut self, max_bps: u64) -> Self {
        self.max_bps = max_bps;
        if self.burst_bytes == 0 {
            self.burst_bytes = RateLimiter::default_burst_bytes(max_bps);
        }
        self
    }

    /// Sets both the sustained `max_bps` rate limit and explicit token-bucket `burst_bytes`.
    #[inline]
    #[must_use]
    pub const fn with_rate_limit(mut self, max_bps: u64, burst_bytes: u64) -> Self {
        self.max_bps = max_bps;
        self.burst_bytes = burst_bytes;
        self
    }

    /// Converts this IPv6 route into the C-ABI `(c2p_key, c2p_action, p2c_key, p2c_action)` tuple.
    pub fn to_abi(
        &self,
    ) -> Result<(ChannelKeyV6, ChannelActionV6, PeerKeyV6, PeerActionV6), OffloadError> {
        if !(CHANNEL_MIN..=CHANNEL_MAX).contains(&self.channel) {
            return Err(OffloadError::InvalidChannel {
                channel: self.channel,
            });
        }
        if self.server.ip().is_unspecified()
            || self.relay.ip().is_unspecified()
            || self.client.ip().is_unspecified()
            || self.peer.ip().is_unspecified()
        {
            return Err(OffloadError::InvalidRoute {
                reason: "offload routes require concrete non-zero IPv6 addresses",
            });
        }
        if self.client.port() == 0
            || self.server.port() == 0
            || self.relay.port() == 0
            || self.peer.port() == 0
        {
            return Err(OffloadError::InvalidRoute {
                reason: "offload routes require non-zero UDP ports",
            });
        }

        let c2p_key = ChannelKeyV6::new(
            *self.client.ip(),
            *self.server.ip(),
            self.client.port(),
            self.server.port(),
            self.channel,
        );
        let mut c2p_val = ChannelActionV6::new(
            *self.relay.ip(),
            *self.peer.ip(),
            self.relay.port(),
            self.peer.port(),
            self.expiry_ns,
        )
        .with_rate_limit(self.max_bps, self.burst_bytes);
        c2p_val.flags = self.flags;
        c2p_val.out_ifindex = self.out_ifindex_c2p;
        c2p_val.src_mac = self.src_mac_c2p;
        c2p_val.dst_mac = self.dst_mac_c2p;

        let p2c_key = PeerKeyV6::new(
            *self.peer.ip(),
            *self.relay.ip(),
            self.peer.port(),
            self.relay.port(),
        );
        let mut p2c_val = PeerActionV6::new(
            *self.server.ip(),
            *self.client.ip(),
            self.server.port(),
            self.client.port(),
            self.channel,
            self.expiry_ns,
        )
        .with_rate_limit(self.max_bps, self.burst_bytes);
        p2c_val.flags = self.flags;
        p2c_val.out_ifindex = self.out_ifindex_p2c;
        p2c_val.src_mac = self.src_mac_p2c;
        p2c_val.dst_mac = self.dst_mac_p2c;

        Ok((c2p_key, c2p_val, p2c_key, p2c_val))
    }
}

/// Address-family-neutral TURN `ChannelData` offload rule (IPv4 or IPv6) with optional
/// in-kernel token-bucket `max_bps` bandwidth policing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffloadRule {
    /// Client socket address (`SocketAddr::V4` or `SocketAddr::V6`).
    pub client: SocketAddr,
    /// TURN server listener socket address (same address family as `client`).
    pub server: SocketAddr,
    /// Allocated TURN relay socket address (same address family as `client`).
    pub relay: SocketAddr,
    /// Authorized peer socket address (same address family as `client`).
    pub peer: SocketAddr,
    /// Bound TURN ChannelData channel number (`0x4000..=0x7FFF`).
    pub channel: u16,
    /// Kernel `CLOCK_MONOTONIC` expiry timestamp in nanoseconds (`0` = no expiry).
    pub expiry_ns: u64,
    /// Maximum sustained relay rate in bits per second (`0` = unlimited).
    pub max_bps: u64,
    /// Token-bucket burst capacity in bytes (`0` = derive default burst from `max_bps`).
    pub burst_bytes: u64,
    /// Bitmask of `TURN_FLAG_*` options.
    pub flags: u16,
}

impl OffloadRule {
    /// Creates an unlimited offload rule for either IPv4 or IPv6 endpoints.
    #[inline]
    #[must_use]
    pub const fn new(
        client: SocketAddr,
        server: SocketAddr,
        relay: SocketAddr,
        peer: SocketAddr,
        channel: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            client,
            server,
            relay,
            peer,
            channel,
            expiry_ns,
            max_bps: 0,
            burst_bytes: 0,
            flags: 0,
        }
    }

    /// Configures a sustained in-kernel bandwidth limit in bits per second (`0` = unlimited).
    ///
    /// Automatically populates `burst_bytes` using [`RateLimiter::default_burst_bytes`]
    /// if no explicit burst capacity has been set yet.
    #[inline]
    #[must_use]
    pub const fn with_max_bps(mut self, max_bps: u64) -> Self {
        self.max_bps = max_bps;
        if self.burst_bytes == 0 {
            self.burst_bytes = RateLimiter::default_burst_bytes(max_bps);
        }
        self
    }

    /// Configures both the sustained `max_bps` limit and explicit token-bucket `burst_bytes`.
    #[inline]
    #[must_use]
    pub const fn with_rate_limit(mut self, max_bps: u64, burst_bytes: u64) -> Self {
        self.max_bps = max_bps;
        self.burst_bytes = burst_bytes;
        self
    }

    /// Sets the `TURN_FLAG_*` option bitmask on this rule.
    #[inline]
    #[must_use]
    pub const fn with_flags(mut self, flags: u16) -> Self {
        self.flags = flags;
        self
    }

    /// Converts an all-IPv4 rule into a [`ChannelOffloadRoute`].
    pub fn to_v4_route(&self) -> Result<ChannelOffloadRoute, OffloadError> {
        match (self.client, self.server, self.relay, self.peer) {
            (
                SocketAddr::V4(client),
                SocketAddr::V4(server),
                SocketAddr::V4(relay),
                SocketAddr::V4(peer),
            ) => {
                let mut route = ChannelOffloadRoute::new(
                    client,
                    server,
                    relay,
                    peer,
                    self.channel,
                    self.expiry_ns,
                );
                route.flags = self.flags;
                let _ = route.to_abi()?;
                Ok(route)
            }
            _ => Err(OffloadError::InvalidRoute {
                reason: "expected IPv4 addresses for IPv4 offload route",
            }),
        }
    }

    /// Converts an all-IPv6 rule into a [`ChannelOffloadRouteV6`].
    pub fn to_v6_route(&self) -> Result<ChannelOffloadRouteV6, OffloadError> {
        match (self.client, self.server, self.relay, self.peer) {
            (
                SocketAddr::V6(client),
                SocketAddr::V6(server),
                SocketAddr::V6(relay),
                SocketAddr::V6(peer),
            ) => {
                let mut route = ChannelOffloadRouteV6::new(
                    client,
                    server,
                    relay,
                    peer,
                    self.channel,
                    self.expiry_ns,
                )
                .with_rate_limit(self.max_bps, self.burst_bytes);
                route.flags = self.flags;
                let _ = route.to_abi()?;
                Ok(route)
            }
            _ => Err(OffloadError::InvalidRoute {
                reason: "expected IPv6 addresses for IPv6 offload route",
            }),
        }
    }
}

impl From<ChannelOffloadRoute> for OffloadRule {
    fn from(r: ChannelOffloadRoute) -> Self {
        Self {
            client: SocketAddr::V4(r.client),
            server: SocketAddr::V4(r.server),
            relay: SocketAddr::V4(r.relay),
            peer: SocketAddr::V4(r.peer),
            channel: r.channel,
            expiry_ns: r.expiry_ns,
            max_bps: 0,
            burst_bytes: 0,
            flags: r.flags,
        }
    }
}

impl From<ChannelOffloadRouteV6> for OffloadRule {
    fn from(r: ChannelOffloadRouteV6) -> Self {
        Self {
            client: SocketAddr::V6(r.client),
            server: SocketAddr::V6(r.server),
            relay: SocketAddr::V6(r.relay),
            peer: SocketAddr::V6(r.peer),
            channel: r.channel,
            expiry_ns: r.expiry_ns,
            max_bps: r.max_bps,
            burst_bytes: r.burst_bytes,
            flags: r.flags,
        }
    }
}

/// Errors produced while loading, attaching, or updating [`TurnOffload`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OffloadError {
    /// Kernel eBPF offload is only available on Linux.
    #[error("TURN eBPF kernel offload is only supported on Linux")]
    UnsupportedPlatform,
    /// `OffloadEngine::None` was passed to [`TurnOffload::attach`].
    #[error("TURN eBPF kernel offload is disabled (`engine = none`)")]
    Disabled,
    /// No network interfaces were configured.
    #[error("no network interfaces configured for TURN eBPF offload")]
    NoInterfaces,
    /// No compiled `turn_offload.o` BPF ELF object was found.
    #[error(
        "compiled BPF ELF object `turn_offload.o` not found; pass `--offload-bpf <path>` or set `RTCI_TURN_EBPF_ELF`"
    )]
    MissingBpfObject,
    /// Failed to read the BPF ELF file from disk.
    #[error("failed to read BPF object `{path}`: {source}")]
    BpfObjectRead {
        /// Path that failed to read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Failed to load or verify the BPF ELF object in the kernel.
    #[error("failed to load BPF program: {detail}")]
    LoadFailed {
        /// Error detail from `aya` / kernel verifier.
        detail: String,
    },
    /// Expected BPF program section was missing from the ELF object.
    #[error("BPF program `{name}` not found in ELF object")]
    ProgramNotFound {
        /// Missing program symbol name.
        name: &'static str,
    },
    /// Expected BPF map was missing from the ELF object.
    #[error("BPF map `{name}` not found in ELF object")]
    MapNotFound {
        /// Missing map symbol name.
        name: &'static str,
    },
    /// Failed to attach the BPF program to an interface.
    #[error("failed to attach `{engine}` program to interface `{interface}`: {detail}")]
    AttachFailed {
        /// Engine that failed to attach.
        engine: OffloadEngine,
        /// Target interface name.
        interface: String,
        /// Error detail from netlink / `bpf_link_create`.
        detail: String,
    },
    /// A BPF map read, insert, or delete operation failed.
    #[error("BPF map `{map}` operation failed: {detail}")]
    MapOpFailed {
        /// Target map name.
        map: &'static str,
        /// Error detail from `aya`.
        detail: String,
    },
    /// Channel number is outside the RFC 8656 `0x4000..=0x7FFF` range.
    #[error("invalid TURN ChannelData channel number 0x{channel:04x} (expected 0x4000..=0x7fff)")]
    InvalidChannel {
        /// Out-of-range channel number.
        channel: u16,
    },
    /// Route contains an unspecified address or zero port.
    #[error("invalid offload route: {reason}")]
    InvalidRoute {
        /// Why the route was rejected.
        reason: &'static str,
    },
    /// Internal controller mutex was poisoned.
    #[error("internal offload controller lock poisoned")]
    LockPoisoned,
}

/// Handle to an attached Linux eBPF TURN `ChannelData` offload program and its maps.
///
/// Dropping `TurnOffload` cleanly detaches all XDP / TC links and closes map file
/// descriptors so traffic reverts seamlessly to user space.
#[derive(Debug)]
pub struct TurnOffload {
    inner: PlatformOffload,
}

impl TurnOffload {
    /// Loads `turn_offload.o` and attaches the requested offload engine.
    ///
    /// On [`OffloadEngine::Auto`], tries [`OffloadEngine::XdpNative`] first and falls
    /// back to [`OffloadEngine::Tc`]. Returns an [`OffloadError`] on non-Linux hosts or
    /// when BPF loading/attachment fails so callers can fall back to user-space relaying.
    pub fn attach(cfg: OffloadConfig) -> Result<Self, OffloadError> {
        Ok(Self {
            inner: PlatformOffload::attach(cfg)?,
        })
    }

    /// Returns the active offload engine (resolving [`OffloadEngine::Auto`] to the actual
    /// attached engine).
    #[must_use]
    pub const fn active_engine(&self) -> OffloadEngine {
        self.inner.active_engine()
    }

    /// Returns the list of network interfaces to which the offload program is attached.
    #[must_use]
    pub fn interfaces(&self) -> &[String] {
        self.inner.interfaces()
    }

    /// Returns the number of bidirectional channel routes currently installed.
    #[must_use]
    pub fn route_count(&self) -> usize {
        self.inner.route_count()
    }

    /// Inserts or updates a bidirectional `ChannelData` offload route in `CLIENT_TO_PEER`
    /// and `PEER_TO_CLIENT`.
    pub fn upsert_channel_route(&self, route: ChannelOffloadRoute) -> Result<(), OffloadError> {
        self.inner.upsert_channel_route(route)
    }

    /// Removes a single channel route for `(client, server, channel)`.
    pub fn remove_channel_route(
        &self,
        client: SocketAddrV4,
        server: SocketAddrV4,
        channel: u16,
    ) -> Result<(), OffloadError> {
        self.inner.remove_channel_route(client, server, channel)
    }

    /// Removes all channel routes belonging to the allocation identified by `(client, server)`.
    ///
    /// Returns the number of channel routes removed.
    pub fn remove_allocation(
        &self,
        client: SocketAddrV4,
        server: SocketAddrV4,
    ) -> Result<usize, OffloadError> {
        self.inner.remove_allocation(client, server)
    }

    /// Updates `expiry_ns` on every active channel route belonging to `(client, server)`.
    ///
    /// Returns the number of channel routes refreshed.
    pub fn refresh_allocation_expiry(
        &self,
        client: SocketAddrV4,
        server: SocketAddrV4,
        expiry_ns: u64,
    ) -> Result<usize, OffloadError> {
        self.inner
            .refresh_allocation_expiry(client, server, expiry_ns)
    }

    /// Aggregates per-CPU packet and byte counters from `OFFLOAD_STATS`.
    pub fn stats(&self) -> Result<OffloadStats, OffloadError> {
        self.inner.stats()
    }

    /// Configures or updates the in-kernel token-bucket rate limit (`max_bps`, `burst_bytes`)
    /// for the route identified by `(client, server, channel)`.
    ///
    /// Passing `max_bps == 0` disables rate limiting for that route. When `burst_bytes == 0`
    /// and `max_bps > 0`, [`RateLimiter::default_burst_bytes`] is used.
    pub fn set_rate_limit(
        &self,
        client: SocketAddr,
        server: SocketAddr,
        channel: u16,
        max_bps: u64,
        burst_bytes: u64,
    ) -> Result<(), OffloadError> {
        if !(CHANNEL_MIN..=CHANNEL_MAX).contains(&channel) {
            return Err(OffloadError::InvalidChannel { channel });
        }
        let effective_burst = if max_bps == 0 {
            0
        } else if burst_bytes == 0 {
            RateLimiter::default_burst_bytes(max_bps)
        } else {
            burst_bytes
        };
        self.inner
            .set_rate_limit(client, server, channel, max_bps, effective_burst)
    }

    /// Returns the configured `(max_bps, burst_bytes)` rate limit for `(client, server, channel)`,
    /// or `None` if unlimited / not set.
    pub fn rate_limit(
        &self,
        client: SocketAddr,
        server: SocketAddr,
        channel: u16,
    ) -> Result<Option<(u64, u64)>, OffloadError> {
        self.inner.rate_limit(client, server, channel)
    }

    /// Installs an [`OffloadRule`] (IPv4 or IPv6) together with its optional `max_bps`
    /// rate-limit configuration.
    pub fn upsert_rule(&self, rule: OffloadRule) -> Result<(), OffloadError> {
        match (rule.client, rule.server, rule.relay, rule.peer) {
            (SocketAddr::V4(_), SocketAddr::V4(_), SocketAddr::V4(_), SocketAddr::V4(_)) => {
                let route = rule.to_v4_route()?;
                self.upsert_channel_route(route)?;
                self.set_rate_limit(
                    rule.client,
                    rule.server,
                    rule.channel,
                    rule.max_bps,
                    rule.burst_bytes,
                )
            }
            (SocketAddr::V6(_), SocketAddr::V6(_), SocketAddr::V6(_), SocketAddr::V6(_)) => {
                let _ = rule.to_v6_route()?;
                self.set_rate_limit(
                    rule.client,
                    rule.server,
                    rule.channel,
                    rule.max_bps,
                    rule.burst_bytes,
                )
            }
            _ => Err(OffloadError::InvalidRoute {
                reason: "offload rule addresses must share the same IP address family",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn offload_engine_parse_and_display_round_trip() {
        for (raw, expected, canonical) in [
            ("none", OffloadEngine::None, "none"),
            ("off", OffloadEngine::None, "none"),
            ("auto", OffloadEngine::Auto, "auto"),
            ("xdp", OffloadEngine::XdpNative, "xdp"),
            ("xdp-native", OffloadEngine::XdpNative, "xdp"),
            ("xdp-generic", OffloadEngine::XdpGeneric, "xdp-generic"),
            ("xdp-skb", OffloadEngine::XdpGeneric, "xdp-generic"),
            ("tc", OffloadEngine::Tc, "tc"),
        ] {
            let parsed: OffloadEngine = raw.parse().unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), canonical);
        }
        assert!("bogus".parse::<OffloadEngine>().is_err());
    }

    #[test]
    fn route_validation_rejects_bad_channel_and_unspecified_addrs() {
        let client = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 50000);
        let server = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 3478);
        let relay = SocketAddrV4::new(Ipv4Addr::new(10, 0, 1, 1), 49152);
        let peer = SocketAddrV4::new(Ipv4Addr::new(10, 0, 1, 2), 60000);

        let ok_route = ChannelOffloadRoute::new(client, server, relay, peer, 0x4000, 123_456);
        let (c2p_k, c2p_v, p2c_k, p2c_v) = ok_route.to_abi().unwrap();
        assert_eq!(c2p_v.expiry_ns, 123_456);
        assert_eq!(p2c_v.expiry_ns, 123_456);
        assert_eq!(abi::be_to_u16(c2p_k.channel_num), 0x4000);
        assert_eq!(abi::be_to_u16(p2c_v.channel_num), 0x4000);
        assert_eq!(abi::be_to_ipv4(p2c_k.peer_ip), *peer.ip());

        // Channel outside 0x4000..=0x7FFF fails.
        let bad_ch = ChannelOffloadRoute::new(client, server, relay, peer, 0x3FFF, 0);
        assert!(matches!(
            bad_ch.to_abi(),
            Err(OffloadError::InvalidChannel { channel: 0x3FFF })
        ));
        let bad_ch_hi = ChannelOffloadRoute::new(client, server, relay, peer, 0x8000, 0);
        assert!(matches!(
            bad_ch_hi.to_abi(),
            Err(OffloadError::InvalidChannel { channel: 0x8000 })
        ));

        // Unspecified server IP (0.0.0.0) fails.
        let unspec = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3478);
        let bad_ip = ChannelOffloadRoute::new(client, unspec, relay, peer, 0x4001, 0);
        assert!(matches!(
            bad_ip.to_abi(),
            Err(OffloadError::InvalidRoute { .. })
        ));

        // Zero port fails.
        let zero_port = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 0);
        let bad_port = ChannelOffloadRoute::new(zero_port, server, relay, peer, 0x4001, 0);
        assert!(matches!(
            bad_port.to_abi(),
            Err(OffloadError::InvalidRoute { .. })
        ));
    }

    #[test]
    fn attach_disabled_and_missing_interfaces_return_typed_errors() {
        let disabled = TurnOffload::attach(OffloadConfig::default());
        assert!(matches!(disabled, Err(OffloadError::Disabled)));

        let no_if = TurnOffload::attach(OffloadConfig {
            engine: OffloadEngine::Tc,
            interfaces: vec![],
            bpf_elf_path: None,
            max_entries: TURN_OFFLOAD_MAX_ENTRIES,
        });
        assert!(matches!(
            no_if,
            Err(OffloadError::NoInterfaces | OffloadError::UnsupportedPlatform)
        ));
    }

    #[test]
    fn offload_rule_with_max_bps_and_ipv6_route_validation() {
        let client_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 2), 50000, 0, 0);
        let server_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1), 3478, 0, 0);
        let relay_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0x0db8, 1, 0, 0, 0, 0, 1), 49152, 0, 0);
        let peer_v6 =
            SocketAddrV6::new(Ipv6Addr::new(0x2001, 0x0db8, 1, 0, 0, 0, 0, 2), 60000, 0, 0);

        let rule = OffloadRule::new(
            SocketAddr::V6(client_v6),
            SocketAddr::V6(server_v6),
            SocketAddr::V6(relay_v6),
            SocketAddr::V6(peer_v6),
            0x4005,
            999_999,
        )
        .with_max_bps(10_000_000);
        assert_eq!(rule.max_bps, 10_000_000);
        assert_eq!(
            rule.burst_bytes,
            RateLimiter::default_burst_bytes(10_000_000)
        );

        let v6_route = rule.to_v6_route().expect("valid IPv6 rule");
        let (c2p_k, c2p_a, p2c_k, p2c_a) = v6_route.to_abi().expect("valid IPv6 ABI");
        assert_eq!(abi::be_to_u16(c2p_k.channel_number), 0x4005);
        assert_eq!(abi::be_to_ipv6(c2p_a.peer_ip), *peer_v6.ip());
        assert_eq!(c2p_a.max_bps, 10_000_000);
        assert_eq!(p2c_a.max_bps, 10_000_000);
        assert_eq!(abi::be_to_ipv6(p2c_k.peer_ip), *peer_v6.ip());

        // Mixed IPv4/IPv6 rule is rejected.
        let mixed = OffloadRule::new(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 50000)),
            SocketAddr::V6(server_v6),
            SocketAddr::V6(relay_v6),
            SocketAddr::V6(peer_v6),
            0x4005,
            0,
        );
        assert!(matches!(
            mixed.to_v6_route(),
            Err(OffloadError::InvalidRoute { .. })
        ));
        assert!(matches!(
            mixed.to_v4_route(),
            Err(OffloadError::InvalidRoute { .. })
        ));

        // Unspecified IPv6 address is rejected.
        let unspec_v6 = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 3478, 0, 0);
        let bad_v6 = ChannelOffloadRouteV6::new(client_v6, unspec_v6, relay_v6, peer_v6, 0x4001, 0);
        assert!(matches!(
            bad_v6.to_abi(),
            Err(OffloadError::InvalidRoute { .. })
        ));
    }
}
