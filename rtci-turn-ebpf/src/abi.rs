//! C-compatible ABI types shared between user space and `bpf/turn_offload.c`.
//!
//! # Byte order convention
//!
//! - IPv4 addresses, UDP ports, and `channel_num` are stored in **network byte order**
//!   (raw big-endian bytes, matching Linux kernel `__be32` / `__be16`) so the eBPF hot
//!   path performs lookups and header rewrites without byte-swapping.
//! - `flags`, `out_ifindex`, `expiry_ns`, and all counters in [`OffloadStats`] are
//!   stored in **host byte order**.
//! - Every struct has explicit, zero-initialized padding fields and **zero** implicit
//!   padding bytes so `aya::Pod` transmutation is completely sound.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Default maximum entry count for `CLIENT_TO_PEER` and `PEER_TO_CLIENT` hash maps.
pub const TURN_OFFLOAD_MAX_ENTRIES: u32 = 65_536;

/// Use the statically configured `out_ifindex`, `src_mac`, and `dst_mac` without
/// invoking `bpf_fib_lookup`.
pub const TURN_FLAG_STATIC_L2: u16 = 1 << 0;

/// Zero the outgoing IPv4 UDP checksum (`0x0000`, valid per RFC 768) instead of
/// updating it incrementally.
pub const TURN_FLAG_ZERO_UDP_CSUM: u16 = 1 << 1;

/// Lowest valid RFC 8656 TURN ChannelData channel number.
pub const CHANNEL_MIN: u16 = 0x4000;

/// Highest valid RFC 8656 TURN ChannelData channel number.
pub const CHANNEL_MAX: u16 = 0x7FFF;

/// Encodes an [`Ipv4Addr`] into a network-byte-order `u32` (`__be32`).
///
/// The in-memory byte representation is `[a, b, c, d]` on both little-endian
/// and big-endian hosts, matching Linux `iphdr::saddr` / `iphdr::daddr`.
#[inline]
#[must_use]
pub const fn ipv4_to_be(ip: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(ip.octets())
}

/// Decodes a network-byte-order `u32` (`__be32`) back into an [`Ipv4Addr`].
#[inline]
#[must_use]
pub const fn be_to_ipv4(be: u32) -> Ipv4Addr {
    let [a, b, c, d] = be.to_ne_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// Encodes a host-order `u16` (port or channel number) into network byte order (`__be16`).
#[inline]
#[must_use]
pub const fn u16_to_be(val: u16) -> u16 {
    val.to_be()
}

/// Decodes a network-byte-order `u16` (`__be16`) back into host byte order.
#[inline]
#[must_use]
pub const fn be_to_u16(be: u16) -> u16 {
    u16::from_be(be)
}

/// Encodes an [`Ipv6Addr`] into its 16-byte network-byte-order representation.
#[inline]
#[must_use]
pub const fn ipv6_to_be(ip: Ipv6Addr) -> [u8; 16] {
    ip.octets()
}

/// Decodes a 16-byte network-byte-order IPv6 address back into an [`Ipv6Addr`].
#[inline]
#[must_use]
pub const fn be_to_ipv6(bytes: [u8; 16]) -> Ipv6Addr {
    Ipv6Addr::from_bits(u128::from_be_bytes(bytes))
}

/// Hash map key for `CLIENT_TO_PEER` (`struct client_to_peer_key`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ClientToPeerKey {
    /// Client source IPv4 address (`__be32`).
    pub client_ip: u32,
    /// TURN server listening IPv4 address (`__be32`).
    pub server_ip: u32,
    /// Client source UDP port (`__be16`).
    pub client_port: u16,
    /// TURN server listening UDP port (`__be16`).
    pub server_port: u16,
    /// TURN ChannelData channel number `0x4000..=0x7FFF` (`__be16`).
    pub channel_num: u16,
    /// Explicit zero padding.
    pub _pad: u16,
}

impl ClientToPeerKey {
    /// Builds a `CLIENT_TO_PEER` key from host-order IPv4 addresses, ports, and channel.
    #[inline]
    #[must_use]
    pub const fn new(
        client_ip: Ipv4Addr,
        server_ip: Ipv4Addr,
        client_port: u16,
        server_port: u16,
        channel_num: u16,
    ) -> Self {
        Self {
            client_ip: ipv4_to_be(client_ip),
            server_ip: ipv4_to_be(server_ip),
            client_port: u16_to_be(client_port),
            server_port: u16_to_be(server_port),
            channel_num: u16_to_be(channel_num),
            _pad: 0,
        }
    }
}

/// Hash map value for `CLIENT_TO_PEER` (`struct client_to_peer_val`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientToPeerVal {
    /// TURN relay source IPv4 address (`__be32`).
    pub relay_ip: u32,
    /// Peer destination IPv4 address (`__be32`).
    pub peer_ip: u32,
    /// TURN relay source UDP port (`__be16`).
    pub relay_port: u16,
    /// Peer destination UDP port (`__be16`).
    pub peer_port: u16,
    /// Bitmask of `TURN_FLAG_*` options (host byte order).
    pub flags: u16,
    /// Explicit zero padding.
    pub _pad0: u16,
    /// Optional egress interface index (`0` = resolve via `bpf_fib_lookup`).
    pub out_ifindex: u32,
    /// Explicit zero padding.
    pub _pad1: u32,
    /// Monotonic expiry timestamp in nanoseconds (`bpf_ktime_get_ns()`, `0` = no expiry).
    pub expiry_ns: u64,
    /// Optional static source MAC address.
    pub src_mac: [u8; 6],
    /// Optional static destination MAC address.
    pub dst_mac: [u8; 6],
    /// Explicit trailing zero padding.
    pub _pad: [u8; 4],
}

impl ClientToPeerVal {
    /// Builds a `CLIENT_TO_PEER` value using dynamic FIB lookup (`flags = 0`, `out_ifindex = 0`).
    #[inline]
    #[must_use]
    pub const fn new(
        relay_ip: Ipv4Addr,
        peer_ip: Ipv4Addr,
        relay_port: u16,
        peer_port: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            relay_ip: ipv4_to_be(relay_ip),
            peer_ip: ipv4_to_be(peer_ip),
            relay_port: u16_to_be(relay_port),
            peer_port: u16_to_be(peer_port),
            flags: 0,
            _pad0: 0,
            out_ifindex: 0,
            _pad1: 0,
            expiry_ns,
            src_mac: [0; 6],
            dst_mac: [0; 6],
            _pad: [0; 4],
        }
    }
}

/// Hash map key for `PEER_TO_CLIENT` (`struct peer_to_client_key`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PeerToClientKey {
    /// Peer source IPv4 address (`__be32`).
    pub peer_ip: u32,
    /// TURN relay destination IPv4 address (`__be32`).
    pub relay_ip: u32,
    /// Peer source UDP port (`__be16`).
    pub peer_port: u16,
    /// TURN relay destination UDP port (`__be16`).
    pub relay_port: u16,
}

impl PeerToClientKey {
    /// Builds a `PEER_TO_CLIENT` key from host-order IPv4 addresses and ports.
    #[inline]
    #[must_use]
    pub const fn new(
        peer_ip: Ipv4Addr,
        relay_ip: Ipv4Addr,
        peer_port: u16,
        relay_port: u16,
    ) -> Self {
        Self {
            peer_ip: ipv4_to_be(peer_ip),
            relay_ip: ipv4_to_be(relay_ip),
            peer_port: u16_to_be(peer_port),
            relay_port: u16_to_be(relay_port),
        }
    }
}

/// Hash map value for `PEER_TO_CLIENT` (`struct peer_to_client_val`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerToClientVal {
    /// TURN server source IPv4 address (`__be32`).
    pub server_ip: u32,
    /// Client destination IPv4 address (`__be32`).
    pub client_ip: u32,
    /// TURN server source UDP port (`__be16`).
    pub server_port: u16,
    /// Client destination UDP port (`__be16`).
    pub client_port: u16,
    /// TURN ChannelData channel number `0x4000..=0x7FFF` (`__be16`).
    pub channel_num: u16,
    /// Bitmask of `TURN_FLAG_*` options (host byte order).
    pub flags: u16,
    /// Optional egress interface index (`0` = resolve via `bpf_fib_lookup`).
    pub out_ifindex: u32,
    /// Explicit zero padding.
    pub _pad0: u32,
    /// Monotonic expiry timestamp in nanoseconds (`bpf_ktime_get_ns()`, `0` = no expiry).
    pub expiry_ns: u64,
    /// Optional static source MAC address.
    pub src_mac: [u8; 6],
    /// Optional static destination MAC address.
    pub dst_mac: [u8; 6],
    /// Explicit trailing zero padding.
    pub _pad: [u8; 4],
}

impl PeerToClientVal {
    /// Builds a `PEER_TO_CLIENT` value using dynamic FIB lookup (`flags = 0`, `out_ifindex = 0`).
    #[inline]
    #[must_use]
    pub const fn new(
        server_ip: Ipv4Addr,
        client_ip: Ipv4Addr,
        server_port: u16,
        client_port: u16,
        channel_num: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            server_ip: ipv4_to_be(server_ip),
            client_ip: ipv4_to_be(client_ip),
            server_port: u16_to_be(server_port),
            client_port: u16_to_be(client_port),
            channel_num: u16_to_be(channel_num),
            flags: 0,
            out_ifindex: 0,
            _pad0: 0,
            expiry_ns,
            src_mac: [0; 6],
            dst_mac: [0; 6],
            _pad: [0; 4],
        }
    }
}

/// Hash map key for IPv6 `CLIENT_TO_PEER_V6` (`struct channel_key_v6`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ChannelKeyV6 {
    /// Client source IPv6 address (network byte order, 16 bytes).
    pub client_ip: [u8; 16],
    /// TURN server listening IPv6 address (network byte order, 16 bytes).
    pub server_ip: [u8; 16],
    /// Client source UDP port (`__be16`).
    pub client_port: u16,
    /// TURN server listening UDP port (`__be16`).
    pub server_port: u16,
    /// TURN ChannelData channel number `0x4000..=0x7FFF` (`__be16`).
    pub channel_number: u16,
    /// Explicit zero padding.
    pub _pad: u16,
}

impl ChannelKeyV6 {
    /// Builds an IPv6 client-to-peer lookup key from host-order addresses, ports, and channel.
    #[inline]
    #[must_use]
    pub const fn new(
        client_ip: Ipv6Addr,
        server_ip: Ipv6Addr,
        client_port: u16,
        server_port: u16,
        channel_number: u16,
    ) -> Self {
        Self {
            client_ip: ipv6_to_be(client_ip),
            server_ip: ipv6_to_be(server_ip),
            client_port: u16_to_be(client_port),
            server_port: u16_to_be(server_port),
            channel_number: u16_to_be(channel_number),
            _pad: 0,
        }
    }
}

/// Hash map value for IPv6 `CLIENT_TO_PEER_V6` (`struct channel_action_v6`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChannelActionV6 {
    /// TURN relay source IPv6 address (network byte order, 16 bytes).
    pub relay_ip: [u8; 16],
    /// Peer destination IPv6 address (network byte order, 16 bytes).
    pub peer_ip: [u8; 16],
    /// TURN relay source UDP port (`__be16`).
    pub relay_port: u16,
    /// Peer destination UDP port (`__be16`).
    pub peer_port: u16,
    /// Bitmask of `TURN_FLAG_*` options (host byte order).
    pub flags: u16,
    /// Explicit zero padding.
    pub _pad0: u16,
    /// Optional egress interface index (`0` = resolve via `bpf_fib_lookup`).
    pub out_ifindex: u32,
    /// Explicit zero padding.
    pub _pad1: u32,
    /// Monotonic expiry timestamp in nanoseconds (`bpf_ktime_get_ns()`, `0` = no expiry).
    pub expiry_ns: u64,
    /// Maximum sustained relay rate in bits per second (`0` = unlimited).
    pub max_bps: u64,
    /// Token-bucket burst capacity in bytes (`0` = derive default burst from `max_bps`).
    pub burst_bytes: u64,
    /// Optional static source MAC address.
    pub src_mac: [u8; 6],
    /// Optional static destination MAC address.
    pub dst_mac: [u8; 6],
    /// Explicit trailing zero padding.
    pub _pad2: [u8; 4],
}

impl ChannelActionV6 {
    /// Builds an IPv6 client-to-peer action using dynamic FIB lookup and unlimited rate.
    #[inline]
    #[must_use]
    pub const fn new(
        relay_ip: Ipv6Addr,
        peer_ip: Ipv6Addr,
        relay_port: u16,
        peer_port: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            relay_ip: ipv6_to_be(relay_ip),
            peer_ip: ipv6_to_be(peer_ip),
            relay_port: u16_to_be(relay_port),
            peer_port: u16_to_be(peer_port),
            flags: 0,
            _pad0: 0,
            out_ifindex: 0,
            _pad1: 0,
            expiry_ns,
            max_bps: 0,
            burst_bytes: 0,
            src_mac: [0; 6],
            dst_mac: [0; 6],
            _pad2: [0; 4],
        }
    }

    /// Configures the in-kernel token-bucket rate limit in bits/sec and burst capacity in bytes.
    #[inline]
    #[must_use]
    pub const fn with_rate_limit(mut self, max_bps: u64, burst_bytes: u64) -> Self {
        self.max_bps = max_bps;
        self.burst_bytes = burst_bytes;
        self
    }
}

/// Hash map key for IPv6 `PEER_TO_CLIENT_V6` (`struct peer_key_v6`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PeerKeyV6 {
    /// Peer source IPv6 address (network byte order, 16 bytes).
    pub peer_ip: [u8; 16],
    /// TURN relay destination IPv6 address (network byte order, 16 bytes).
    pub relay_ip: [u8; 16],
    /// Peer source UDP port (`__be16`).
    pub peer_port: u16,
    /// TURN relay destination UDP port (`__be16`).
    pub relay_port: u16,
}

impl PeerKeyV6 {
    /// Builds an IPv6 peer-to-client lookup key from host-order addresses and ports.
    #[inline]
    #[must_use]
    pub const fn new(
        peer_ip: Ipv6Addr,
        relay_ip: Ipv6Addr,
        peer_port: u16,
        relay_port: u16,
    ) -> Self {
        Self {
            peer_ip: ipv6_to_be(peer_ip),
            relay_ip: ipv6_to_be(relay_ip),
            peer_port: u16_to_be(peer_port),
            relay_port: u16_to_be(relay_port),
        }
    }
}

/// Hash map value for IPv6 `PEER_TO_CLIENT_V6` (`struct peer_action_v6`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerActionV6 {
    /// TURN server source IPv6 address (network byte order, 16 bytes).
    pub server_ip: [u8; 16],
    /// Client destination IPv6 address (network byte order, 16 bytes).
    pub client_ip: [u8; 16],
    /// TURN server source UDP port (`__be16`).
    pub server_port: u16,
    /// Client destination UDP port (`__be16`).
    pub client_port: u16,
    /// TURN ChannelData channel number `0x4000..=0x7FFF` (`__be16`).
    pub channel_number: u16,
    /// Bitmask of `TURN_FLAG_*` options (host byte order).
    pub flags: u16,
    /// Optional egress interface index (`0` = resolve via `bpf_fib_lookup`).
    pub out_ifindex: u32,
    /// Explicit zero padding.
    pub _pad0: u32,
    /// Monotonic expiry timestamp in nanoseconds (`bpf_ktime_get_ns()`, `0` = no expiry).
    pub expiry_ns: u64,
    /// Maximum sustained relay rate in bits per second (`0` = unlimited).
    pub max_bps: u64,
    /// Token-bucket burst capacity in bytes (`0` = derive default burst from `max_bps`).
    pub burst_bytes: u64,
    /// Optional static source MAC address.
    pub src_mac: [u8; 6],
    /// Optional static destination MAC address.
    pub dst_mac: [u8; 6],
    /// Explicit trailing zero padding.
    pub _pad1: [u8; 4],
}

impl PeerActionV6 {
    /// Builds an IPv6 peer-to-client action using dynamic FIB lookup and unlimited rate.
    #[inline]
    #[must_use]
    pub const fn new(
        server_ip: Ipv6Addr,
        client_ip: Ipv6Addr,
        server_port: u16,
        client_port: u16,
        channel_number: u16,
        expiry_ns: u64,
    ) -> Self {
        Self {
            server_ip: ipv6_to_be(server_ip),
            client_ip: ipv6_to_be(client_ip),
            server_port: u16_to_be(server_port),
            client_port: u16_to_be(client_port),
            channel_number: u16_to_be(channel_number),
            flags: 0,
            out_ifindex: 0,
            _pad0: 0,
            expiry_ns,
            max_bps: 0,
            burst_bytes: 0,
            src_mac: [0; 6],
            dst_mac: [0; 6],
            _pad1: [0; 4],
        }
    }

    /// Configures the in-kernel token-bucket rate limit in bits/sec and burst capacity in bytes.
    #[inline]
    #[must_use]
    pub const fn with_rate_limit(mut self, max_bps: u64, burst_bytes: u64) -> Self {
        self.max_bps = max_bps;
        self.burst_bytes = burst_bytes;
        self
    }
}

/// Per-route in-kernel token-bucket policer state (`struct rate_limit_state`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateLimitState {
    /// Remaining token balance in bytes.
    pub tokens_bytes: u64,
    /// Monotonic timestamp (`bpf_ktime_get_ns()`) of the last token refill (`0` = uninitialized).
    pub last_refill_ns: u64,
    /// Cumulative number of packets dropped by the policer.
    pub dropped_packets: u64,
    /// Cumulative number of bytes dropped by the policer.
    pub dropped_bytes: u64,
}

impl RateLimitState {
    /// Initializes a token-bucket state with an explicit token balance and start timestamp.
    #[inline]
    #[must_use]
    pub const fn new(tokens_bytes: u64, last_refill_ns: u64) -> Self {
        Self {
            tokens_bytes,
            last_refill_ns,
            dropped_packets: 0,
            dropped_bytes: 0,
        }
    }
}

/// Per-CPU packet and byte counters (`OFFLOAD_STATS`, `struct offload_stats`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OffloadStats {
    /// Client-to-peer ChannelData packets offloaded in kernel.
    pub c2p_packets: u64,
    /// Client-to-peer relayed payload bytes offloaded in kernel.
    pub c2p_bytes: u64,
    /// Peer-to-client packets wrapped in ChannelData and offloaded in kernel.
    pub p2c_packets: u64,
    /// Peer-to-client relayed payload bytes offloaded in kernel.
    pub p2c_bytes: u64,
    /// Control / STUN / padded-UDP / oversize packets passed to user space.
    pub pass_control: u64,
    /// Unmatched UDP packets passed to user space.
    pub pass_miss: u64,
    /// Expired offload entries passed to user space.
    pub pass_expired: u64,
    /// Packets passed to user space because FIB/neighbor lookup failed.
    pub pass_fib: u64,
    /// Truncated / malformed ChannelData frames dropped in kernel.
    pub drop_malformed: u64,
}

impl OffloadStats {
    /// Adds another [`OffloadStats`] sample into `self` with saturating arithmetic.
    #[inline]
    pub fn saturating_add_assign(&mut self, other: &Self) {
        self.c2p_packets = self.c2p_packets.saturating_add(other.c2p_packets);
        self.c2p_bytes = self.c2p_bytes.saturating_add(other.c2p_bytes);
        self.p2c_packets = self.p2c_packets.saturating_add(other.p2c_packets);
        self.p2c_bytes = self.p2c_bytes.saturating_add(other.p2c_bytes);
        self.pass_control = self.pass_control.saturating_add(other.pass_control);
        self.pass_miss = self.pass_miss.saturating_add(other.pass_miss);
        self.pass_expired = self.pass_expired.saturating_add(other.pass_expired);
        self.pass_fib = self.pass_fib.saturating_add(other.pass_fib);
        self.drop_malformed = self.drop_malformed.saturating_add(other.drop_malformed);
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, offset_of, size_of};

    use super::*;

    #[test]
    fn client_to_peer_key_layout_matches_c_abi() {
        assert_eq!(size_of::<ClientToPeerKey>(), 16);
        assert_eq!(align_of::<ClientToPeerKey>(), 4);
        assert_eq!(offset_of!(ClientToPeerKey, client_ip), 0);
        assert_eq!(offset_of!(ClientToPeerKey, server_ip), 4);
        assert_eq!(offset_of!(ClientToPeerKey, client_port), 8);
        assert_eq!(offset_of!(ClientToPeerKey, server_port), 10);
        assert_eq!(offset_of!(ClientToPeerKey, channel_num), 12);
        assert_eq!(offset_of!(ClientToPeerKey, _pad), 14);
        // Sum of field sizes equals struct size => zero implicit padding.
        assert_eq!(4 + 4 + 2 + 2 + 2 + 2, size_of::<ClientToPeerKey>());
    }

    #[test]
    fn client_to_peer_val_layout_matches_c_abi() {
        assert_eq!(size_of::<ClientToPeerVal>(), 48);
        assert_eq!(align_of::<ClientToPeerVal>(), 8);
        assert_eq!(offset_of!(ClientToPeerVal, relay_ip), 0);
        assert_eq!(offset_of!(ClientToPeerVal, peer_ip), 4);
        assert_eq!(offset_of!(ClientToPeerVal, relay_port), 8);
        assert_eq!(offset_of!(ClientToPeerVal, peer_port), 10);
        assert_eq!(offset_of!(ClientToPeerVal, flags), 12);
        assert_eq!(offset_of!(ClientToPeerVal, _pad0), 14);
        assert_eq!(offset_of!(ClientToPeerVal, out_ifindex), 16);
        assert_eq!(offset_of!(ClientToPeerVal, _pad1), 20);
        assert_eq!(offset_of!(ClientToPeerVal, expiry_ns), 24);
        assert_eq!(offset_of!(ClientToPeerVal, src_mac), 32);
        assert_eq!(offset_of!(ClientToPeerVal, dst_mac), 38);
        assert_eq!(offset_of!(ClientToPeerVal, _pad), 44);
        assert_eq!(
            4 + 4 + 2 + 2 + 2 + 2 + 4 + 4 + 8 + 6 + 6 + 4,
            size_of::<ClientToPeerVal>()
        );
    }

    #[test]
    fn peer_to_client_key_layout_matches_c_abi() {
        assert_eq!(size_of::<PeerToClientKey>(), 12);
        assert_eq!(align_of::<PeerToClientKey>(), 4);
        assert_eq!(offset_of!(PeerToClientKey, peer_ip), 0);
        assert_eq!(offset_of!(PeerToClientKey, relay_ip), 4);
        assert_eq!(offset_of!(PeerToClientKey, peer_port), 8);
        assert_eq!(offset_of!(PeerToClientKey, relay_port), 10);
        assert_eq!(4 + 4 + 2 + 2, size_of::<PeerToClientKey>());
    }

    #[test]
    fn peer_to_client_val_layout_matches_c_abi() {
        assert_eq!(size_of::<PeerToClientVal>(), 48);
        assert_eq!(align_of::<PeerToClientVal>(), 8);
        assert_eq!(offset_of!(PeerToClientVal, server_ip), 0);
        assert_eq!(offset_of!(PeerToClientVal, client_ip), 4);
        assert_eq!(offset_of!(PeerToClientVal, server_port), 8);
        assert_eq!(offset_of!(PeerToClientVal, client_port), 10);
        assert_eq!(offset_of!(PeerToClientVal, channel_num), 12);
        assert_eq!(offset_of!(PeerToClientVal, flags), 14);
        assert_eq!(offset_of!(PeerToClientVal, out_ifindex), 16);
        assert_eq!(offset_of!(PeerToClientVal, _pad0), 20);
        assert_eq!(offset_of!(PeerToClientVal, expiry_ns), 24);
        assert_eq!(offset_of!(PeerToClientVal, src_mac), 32);
        assert_eq!(offset_of!(PeerToClientVal, dst_mac), 38);
        assert_eq!(offset_of!(PeerToClientVal, _pad), 44);
        assert_eq!(
            4 + 4 + 2 + 2 + 2 + 2 + 4 + 4 + 8 + 6 + 6 + 4,
            size_of::<PeerToClientVal>()
        );
    }

    #[test]
    fn offload_stats_layout_matches_c_abi() {
        assert_eq!(size_of::<OffloadStats>(), 72);
        assert_eq!(align_of::<OffloadStats>(), 8);
        assert_eq!(offset_of!(OffloadStats, c2p_packets), 0);
        assert_eq!(offset_of!(OffloadStats, c2p_bytes), 8);
        assert_eq!(offset_of!(OffloadStats, p2c_packets), 16);
        assert_eq!(offset_of!(OffloadStats, p2c_bytes), 24);
        assert_eq!(offset_of!(OffloadStats, pass_control), 32);
        assert_eq!(offset_of!(OffloadStats, pass_miss), 40);
        assert_eq!(offset_of!(OffloadStats, pass_expired), 48);
        assert_eq!(offset_of!(OffloadStats, pass_fib), 56);
        assert_eq!(offset_of!(OffloadStats, drop_malformed), 64);
    }

    #[test]
    fn network_byte_order_helpers_round_trip() {
        let ip = Ipv4Addr::new(192, 0, 2, 42);
        let be_ip = ipv4_to_be(ip);
        assert_eq!(be_ip.to_ne_bytes(), [192, 0, 2, 42]);
        assert_eq!(be_to_ipv4(be_ip), ip);

        let port = 3478u16;
        let be_port = u16_to_be(port);
        assert_eq!(be_port.to_ne_bytes(), [0x0D, 0x96]);
        assert_eq!(be_to_u16(be_port), port);

        let channel = 0x4001u16;
        let be_ch = u16_to_be(channel);
        assert_eq!(be_ch.to_ne_bytes(), [0x40, 0x01]);
        assert_eq!(be_to_u16(be_ch), channel);

        let v6 = Ipv6Addr::new(0x2001, 0x0db8, 0x85a3, 0, 0, 0x8a2e, 0x0370, 0x7334);
        let be_v6 = ipv6_to_be(v6);
        assert_eq!(be_to_ipv6(be_v6), v6);
    }

    #[test]
    fn ipv6_and_rate_limit_layouts_match_c_abi_with_zero_implicit_padding() {
        assert_eq!(size_of::<ChannelKeyV6>(), 40);
        assert_eq!(align_of::<ChannelKeyV6>(), 2);
        assert_eq!(offset_of!(ChannelKeyV6, client_ip), 0);
        assert_eq!(offset_of!(ChannelKeyV6, server_ip), 16);
        assert_eq!(offset_of!(ChannelKeyV6, client_port), 32);
        assert_eq!(offset_of!(ChannelKeyV6, server_port), 34);
        assert_eq!(offset_of!(ChannelKeyV6, channel_number), 36);
        assert_eq!(offset_of!(ChannelKeyV6, _pad), 38);
        assert_eq!(16 + 16 + 2 + 2 + 2 + 2, size_of::<ChannelKeyV6>());

        assert_eq!(size_of::<ChannelActionV6>(), 88);
        assert_eq!(align_of::<ChannelActionV6>(), 8);
        assert_eq!(offset_of!(ChannelActionV6, relay_ip), 0);
        assert_eq!(offset_of!(ChannelActionV6, peer_ip), 16);
        assert_eq!(offset_of!(ChannelActionV6, relay_port), 32);
        assert_eq!(offset_of!(ChannelActionV6, peer_port), 34);
        assert_eq!(offset_of!(ChannelActionV6, flags), 36);
        assert_eq!(offset_of!(ChannelActionV6, _pad0), 38);
        assert_eq!(offset_of!(ChannelActionV6, out_ifindex), 40);
        assert_eq!(offset_of!(ChannelActionV6, _pad1), 44);
        assert_eq!(offset_of!(ChannelActionV6, expiry_ns), 48);
        assert_eq!(offset_of!(ChannelActionV6, max_bps), 56);
        assert_eq!(offset_of!(ChannelActionV6, burst_bytes), 64);
        assert_eq!(offset_of!(ChannelActionV6, src_mac), 72);
        assert_eq!(offset_of!(ChannelActionV6, dst_mac), 78);
        assert_eq!(offset_of!(ChannelActionV6, _pad2), 84);
        assert_eq!(
            16 + 16 + 2 + 2 + 2 + 2 + 4 + 4 + 8 + 8 + 8 + 6 + 6 + 4,
            size_of::<ChannelActionV6>()
        );

        assert_eq!(size_of::<PeerKeyV6>(), 36);
        assert_eq!(align_of::<PeerKeyV6>(), 2);
        assert_eq!(offset_of!(PeerKeyV6, peer_ip), 0);
        assert_eq!(offset_of!(PeerKeyV6, relay_ip), 16);
        assert_eq!(offset_of!(PeerKeyV6, peer_port), 32);
        assert_eq!(offset_of!(PeerKeyV6, relay_port), 34);
        assert_eq!(16 + 16 + 2 + 2, size_of::<PeerKeyV6>());

        assert_eq!(size_of::<PeerActionV6>(), 88);
        assert_eq!(align_of::<PeerActionV6>(), 8);
        assert_eq!(offset_of!(PeerActionV6, server_ip), 0);
        assert_eq!(offset_of!(PeerActionV6, client_ip), 16);
        assert_eq!(offset_of!(PeerActionV6, server_port), 32);
        assert_eq!(offset_of!(PeerActionV6, client_port), 34);
        assert_eq!(offset_of!(PeerActionV6, channel_number), 36);
        assert_eq!(offset_of!(PeerActionV6, flags), 38);
        assert_eq!(offset_of!(PeerActionV6, out_ifindex), 40);
        assert_eq!(offset_of!(PeerActionV6, _pad0), 44);
        assert_eq!(offset_of!(PeerActionV6, expiry_ns), 48);
        assert_eq!(offset_of!(PeerActionV6, max_bps), 56);
        assert_eq!(offset_of!(PeerActionV6, burst_bytes), 64);
        assert_eq!(offset_of!(PeerActionV6, src_mac), 72);
        assert_eq!(offset_of!(PeerActionV6, dst_mac), 78);
        assert_eq!(offset_of!(PeerActionV6, _pad1), 84);
        assert_eq!(
            16 + 16 + 2 + 2 + 2 + 2 + 4 + 4 + 8 + 8 + 8 + 6 + 6 + 4,
            size_of::<PeerActionV6>()
        );

        assert_eq!(size_of::<RateLimitState>(), 32);
        assert_eq!(align_of::<RateLimitState>(), 8);
        assert_eq!(offset_of!(RateLimitState, tokens_bytes), 0);
        assert_eq!(offset_of!(RateLimitState, last_refill_ns), 8);
        assert_eq!(offset_of!(RateLimitState, dropped_packets), 16);
        assert_eq!(offset_of!(RateLimitState, dropped_bytes), 24);
        assert_eq!(8 + 8 + 8 + 8, size_of::<RateLimitState>());
    }
}
