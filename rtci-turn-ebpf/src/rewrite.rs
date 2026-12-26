//! Pure-Rust reference implementation of the eBPF packet-rewrite and RFC 1624
//! incremental checksum mathematics used in `bpf/turn_offload.c`.
//!
//! This module runs on all platforms (Linux, macOS, Windows, WASM, FreeBSD, iOS,
//! Android) so unit tests verify the exact incremental checksum and ChannelData
//! framing logic without needing a Linux kernel.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::abi::{
    CHANNEL_MAX, CHANNEL_MIN, ChannelActionV6, ClientToPeerVal, PeerActionV6, PeerToClientVal,
    RateLimitState, TURN_FLAG_ZERO_UDP_CSUM,
};

const ETH_LEN: usize = 14;
const IP_LEN: usize = 20;
const IPV6_LEN: usize = 40;
const UDP_LEN: usize = 8;
const HDR_LEN: usize = ETH_LEN + IP_LEN + UDP_LEN;
const HDR_LEN_V6: usize = ETH_LEN + IPV6_LEN + UDP_LEN;
const CD_LEN: usize = 4;

/// Default minimum token-bucket burst size in bytes (one standard Ethernet MTU).
const DEFAULT_MIN_BURST_BYTES: u64 = 1_500;
/// Nanoseconds per second (`10^9`) times 8 bits per byte (`8 * 10^9`), used for exact
/// 128-bit integer conversion between bits/sec and bytes/nanosecond.
const BITS_PER_BYTE_NS: u128 = 8_000_000_000;

/// Folds a 32-bit one's-complement accumulator into a 16-bit checksum (RFC 1071).
#[inline]
#[must_use]
pub const fn csum_fold_16(mut csum: u32) -> u16 {
    csum = (csum & 0xFFFF) + (csum >> 16);
    csum = (csum & 0xFFFF) + (csum >> 16);
    !(csum as u16)
}

/// Computes the one's-complement sum of big-endian 16-bit words (native-endian
/// memory representation of `u16`, matching Linux `csum_partial`).
#[inline]
fn csum_partial_words(bytes: &[u8], mut seed: u32) -> u32 {
    let (pairs, remainder) = bytes.as_chunks::<2>();
    for &[lo, hi] in pairs {
        let word = u16::from_ne_bytes([lo, hi]);
        seed = seed.wrapping_add(u32::from(word));
        seed = (seed & 0xFFFF) + (seed >> 16);
    }
    if let &[last] = remainder {
        let word = u16::from_ne_bytes([last, 0]);
        seed = seed.wrapping_add(u32::from(word));
        seed = (seed & 0xFFFF) + (seed >> 16);
    }
    seed
}

/// Pure-Rust equivalent of Linux `bpf_csum_diff(from, to, seed)` over slices of `__be32`.
#[must_use]
pub fn csum_diff_be32(from: &[u32], to: &[u32], seed: u32) -> u32 {
    let mut acc = seed;
    for &w in from {
        let inv = !w;
        acc = csum_partial_words(&inv.to_ne_bytes(), acc);
    }
    for &w in to {
        acc = csum_partial_words(&w.to_ne_bytes(), acc);
    }
    acc
}

/// Computes a full RFC 791 IPv4 header checksum (returned as `__sum16` in network byte order).
#[must_use]
pub fn ipv4_checksum_be(ip_hdr: &[u8; IP_LEN]) -> u16 {
    let mut copy = *ip_hdr;
    copy[10] = 0;
    copy[11] = 0;
    csum_fold_16(csum_partial_words(&copy, 0))
}

/// Computes a full RFC 768 UDP-over-IPv4 checksum (returned as `__sum16` in network byte order).
///
/// Maps a computed checksum of `0x0000` to `0xFFFF` per RFC 768.
#[must_use]
pub fn udp_ipv4_checksum_be(src: Ipv4Addr, dst: Ipv4Addr, udp_segment: &[u8]) -> u16 {
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src.octets());
    pseudo[4..8].copy_from_slice(&dst.octets());
    pseudo[8] = 0;
    pseudo[9] = 17; // IPPROTO_UDP
    pseudo[10..12].copy_from_slice(&(udp_segment.len() as u16).to_be_bytes());

    let mut acc = csum_partial_words(&pseudo, 0);
    // Zero out the checksum field (bytes 6..8) before summing.
    let mut hdr = [0u8; UDP_LEN];
    hdr.copy_from_slice(&udp_segment[..UDP_LEN]);
    hdr[6] = 0;
    hdr[7] = 0;
    acc = csum_partial_words(&hdr, acc);
    acc = csum_partial_words(&udp_segment[UDP_LEN..], acc);
    let res = csum_fold_16(acc);
    if res == 0 { 0xFFFF } else { res }
}

/// Incremental RFC 1624 IPv4 header checksum update matching `update_ip_csum` in `turn_offload.c`.
#[must_use]
pub fn incremental_ip_csum_be(
    old_check_be: u16,
    old_tot_len_be: u16,
    new_tot_len_be: u16,
    old_saddr_be: u32,
    new_saddr_be: u32,
    old_daddr_be: u32,
    new_daddr_be: u32,
) -> u16 {
    let old_vals = [u32::from(old_tot_len_be), old_saddr_be, old_daddr_be];
    let new_vals = [u32::from(new_tot_len_be), new_saddr_be, new_daddr_be];
    let seed = (!u32::from(old_check_be)) & 0xFFFF;
    csum_fold_16(csum_diff_be32(&old_vals, &new_vals, seed))
}

/// Incremental RFC 1624 UDP checksum update matching `update_udp_csum` in `turn_offload.c`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn incremental_udp_csum_be(
    old_check_be: u16,
    flags: u16,
    old_saddr_be: u32,
    new_saddr_be: u32,
    old_daddr_be: u32,
    new_daddr_be: u32,
    old_sport_be: u16,
    new_sport_be: u16,
    old_dport_be: u16,
    new_dport_be: u16,
    old_len_be: u16,
    new_len_be: u16,
    old_cd0_be: u16,
    new_cd0_be: u16,
    old_cd1_be: u16,
    new_cd1_be: u16,
) -> u16 {
    if old_check_be == 0 || (flags & TURN_FLAG_ZERO_UDP_CSUM) != 0 {
        return 0;
    }

    let old_vals = [
        old_saddr_be,
        old_daddr_be,
        u32::from(old_sport_be) | (u32::from(old_dport_be) << 16),
        u32::from(old_len_be) | (u32::from(old_len_be) << 16),
        u32::from(old_cd0_be) | (u32::from(old_cd1_be) << 16),
    ];
    let new_vals = [
        new_saddr_be,
        new_daddr_be,
        u32::from(new_sport_be) | (u32::from(new_dport_be) << 16),
        u32::from(new_len_be) | (u32::from(new_len_be) << 16),
        u32::from(new_cd0_be) | (u32::from(new_cd1_be) << 16),
    ];

    let seed = (!u32::from(old_check_be)) & 0xFFFF;
    let res = csum_fold_16(csum_diff_be32(&old_vals, &new_vals, seed));
    if res == 0 { 0xFFFF } else { res }
}

/// Reference client-to-peer frame rewrite: strips the 4-byte TURN ChannelData header,
/// rewrites Eth/IPv4/UDP headers, and updates checksums incrementally.
#[must_use]
pub fn rewrite_client_to_peer(
    frame: &[u8],
    val: &ClientToPeerVal,
    smac: [u8; 6],
    dmac: [u8; 6],
) -> Option<Vec<u8>> {
    if frame.len() < HDR_LEN + CD_LEN {
        return None;
    }
    if frame[12..14] != [0x08, 0x00] || frame[ETH_LEN] != 0x45 || frame[ETH_LEN + 9] != 17 {
        return None;
    }
    let ip_tot_len = u16::from_be_bytes([frame[ETH_LEN + 2], frame[ETH_LEN + 3]]);
    let udp_len = u16::from_be_bytes([frame[ETH_LEN + IP_LEN + 4], frame[ETH_LEN + IP_LEN + 5]]);
    let cd_ch = u16::from_be_bytes([frame[HDR_LEN], frame[HDR_LEN + 1]]);
    let cd_len = u16::from_be_bytes([frame[HDR_LEN + 2], frame[HDR_LEN + 3]]);
    if !(CHANNEL_MIN..=CHANNEL_MAX).contains(&cd_ch) {
        return None;
    }
    if usize::from(udp_len) != UDP_LEN + CD_LEN + usize::from(cd_len) {
        return None;
    }
    if usize::from(ip_tot_len) != IP_LEN + usize::from(udp_len) {
        return None;
    }
    if frame.len() < ETH_LEN + usize::from(ip_tot_len) {
        return None;
    }

    let old_ip_check_be = u16::from_ne_bytes([frame[ETH_LEN + 10], frame[ETH_LEN + 11]]);
    let old_tot_len_be = u16::from_ne_bytes([frame[ETH_LEN + 2], frame[ETH_LEN + 3]]);
    let new_tot_len_be = (ip_tot_len - 4).to_be();
    let old_saddr_be = u32::from_ne_bytes(frame[ETH_LEN + 12..ETH_LEN + 16].try_into().ok()?);
    let old_daddr_be = u32::from_ne_bytes(frame[ETH_LEN + 16..ETH_LEN + 20].try_into().ok()?);

    let old_sport_be = u16::from_ne_bytes([frame[ETH_LEN + IP_LEN], frame[ETH_LEN + IP_LEN + 1]]);
    let old_dport_be =
        u16::from_ne_bytes([frame[ETH_LEN + IP_LEN + 2], frame[ETH_LEN + IP_LEN + 3]]);
    let old_udp_len_be =
        u16::from_ne_bytes([frame[ETH_LEN + IP_LEN + 4], frame[ETH_LEN + IP_LEN + 5]]);
    let new_udp_len_be = (udp_len - 4).to_be();
    let old_udp_check_be =
        u16::from_ne_bytes([frame[ETH_LEN + IP_LEN + 6], frame[ETH_LEN + IP_LEN + 7]]);

    let cd0_be = u16::from_ne_bytes([frame[HDR_LEN], frame[HDR_LEN + 1]]);
    let cd1_be = u16::from_ne_bytes([frame[HDR_LEN + 2], frame[HDR_LEN + 3]]);

    let new_ip_check_be = incremental_ip_csum_be(
        old_ip_check_be,
        old_tot_len_be,
        new_tot_len_be,
        old_saddr_be,
        val.relay_ip,
        old_daddr_be,
        val.peer_ip,
    );
    let new_udp_check_be = incremental_udp_csum_be(
        old_udp_check_be,
        val.flags,
        old_saddr_be,
        val.relay_ip,
        old_daddr_be,
        val.peer_ip,
        old_sport_be,
        val.relay_port,
        old_dport_be,
        val.peer_port,
        old_udp_len_be,
        new_udp_len_be,
        cd0_be,
        0,
        cd1_be,
        0,
    );

    let payload = &frame[HDR_LEN + CD_LEN..HDR_LEN + CD_LEN + usize::from(cd_len)];
    let mut out = Vec::with_capacity(HDR_LEN + payload.len());
    out.extend_from_slice(&dmac);
    out.extend_from_slice(&smac);
    out.extend_from_slice(&[0x08, 0x00]);
    out.extend_from_slice(&frame[ETH_LEN..ETH_LEN + IP_LEN]);
    out[ETH_LEN + 2..ETH_LEN + 4].copy_from_slice(&new_tot_len_be.to_ne_bytes());
    out[ETH_LEN + 10..ETH_LEN + 12].copy_from_slice(&new_ip_check_be.to_ne_bytes());
    out[ETH_LEN + 12..ETH_LEN + 16].copy_from_slice(&val.relay_ip.to_ne_bytes());
    out[ETH_LEN + 16..ETH_LEN + 20].copy_from_slice(&val.peer_ip.to_ne_bytes());
    out.extend_from_slice(&val.relay_port.to_ne_bytes());
    out.extend_from_slice(&val.peer_port.to_ne_bytes());
    out.extend_from_slice(&new_udp_len_be.to_ne_bytes());
    out.extend_from_slice(&new_udp_check_be.to_ne_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Reference peer-to-client frame rewrite: prepends the 4-byte TURN ChannelData header,
/// rewrites Eth/IPv4/UDP headers, and updates checksums incrementally.
#[must_use]
pub fn rewrite_peer_to_client(
    frame: &[u8],
    val: &PeerToClientVal,
    smac: [u8; 6],
    dmac: [u8; 6],
) -> Option<Vec<u8>> {
    if frame.len() < HDR_LEN {
        return None;
    }
    if frame[12..14] != [0x08, 0x00] || frame[ETH_LEN] != 0x45 || frame[ETH_LEN + 9] != 17 {
        return None;
    }
    let ip_tot_len = u16::from_be_bytes([frame[ETH_LEN + 2], frame[ETH_LEN + 3]]);
    let udp_len = u16::from_be_bytes([frame[ETH_LEN + IP_LEN + 4], frame[ETH_LEN + IP_LEN + 5]]);
    if usize::from(udp_len) < UDP_LEN
        || usize::from(ip_tot_len) != IP_LEN + usize::from(udp_len)
        || ip_tot_len > u16::MAX - 4
        || udp_len > u16::MAX - 4
    {
        return None;
    }
    let payload_len = usize::from(udp_len) - UDP_LEN;
    if frame.len() < HDR_LEN + payload_len {
        return None;
    }

    let old_ip_check_be = u16::from_ne_bytes([frame[ETH_LEN + 10], frame[ETH_LEN + 11]]);
    let old_tot_len_be = u16::from_ne_bytes([frame[ETH_LEN + 2], frame[ETH_LEN + 3]]);
    let new_tot_len_be = (ip_tot_len + 4).to_be();
    let old_saddr_be = u32::from_ne_bytes(frame[ETH_LEN + 12..ETH_LEN + 16].try_into().ok()?);
    let old_daddr_be = u32::from_ne_bytes(frame[ETH_LEN + 16..ETH_LEN + 20].try_into().ok()?);

    let old_sport_be = u16::from_ne_bytes([frame[ETH_LEN + IP_LEN], frame[ETH_LEN + IP_LEN + 1]]);
    let old_dport_be =
        u16::from_ne_bytes([frame[ETH_LEN + IP_LEN + 2], frame[ETH_LEN + IP_LEN + 3]]);
    let old_udp_len_be =
        u16::from_ne_bytes([frame[ETH_LEN + IP_LEN + 4], frame[ETH_LEN + IP_LEN + 5]]);
    let new_udp_len_be = (udp_len + 4).to_be();
    let old_udp_check_be =
        u16::from_ne_bytes([frame[ETH_LEN + IP_LEN + 6], frame[ETH_LEN + IP_LEN + 7]]);

    let cd0_be = val.channel_num;
    let cd1_be = (payload_len as u16).to_be();

    let new_ip_check_be = incremental_ip_csum_be(
        old_ip_check_be,
        old_tot_len_be,
        new_tot_len_be,
        old_saddr_be,
        val.server_ip,
        old_daddr_be,
        val.client_ip,
    );
    let new_udp_check_be = incremental_udp_csum_be(
        old_udp_check_be,
        val.flags,
        old_saddr_be,
        val.server_ip,
        old_daddr_be,
        val.client_ip,
        old_sport_be,
        val.server_port,
        old_dport_be,
        val.client_port,
        old_udp_len_be,
        new_udp_len_be,
        0,
        cd0_be,
        0,
        cd1_be,
    );

    let payload = &frame[HDR_LEN..HDR_LEN + payload_len];
    let mut out = Vec::with_capacity(HDR_LEN + CD_LEN + payload.len());
    out.extend_from_slice(&dmac);
    out.extend_from_slice(&smac);
    out.extend_from_slice(&[0x08, 0x00]);
    out.extend_from_slice(&frame[ETH_LEN..ETH_LEN + IP_LEN]);
    out[ETH_LEN + 2..ETH_LEN + 4].copy_from_slice(&new_tot_len_be.to_ne_bytes());
    out[ETH_LEN + 10..ETH_LEN + 12].copy_from_slice(&new_ip_check_be.to_ne_bytes());
    out[ETH_LEN + 12..ETH_LEN + 16].copy_from_slice(&val.server_ip.to_ne_bytes());
    out[ETH_LEN + 16..ETH_LEN + 20].copy_from_slice(&val.client_ip.to_ne_bytes());
    out.extend_from_slice(&val.server_port.to_ne_bytes());
    out.extend_from_slice(&val.client_port.to_ne_bytes());
    out.extend_from_slice(&new_udp_len_be.to_ne_bytes());
    out.extend_from_slice(&new_udp_check_be.to_ne_bytes());
    out.extend_from_slice(&cd0_be.to_ne_bytes());
    out.extend_from_slice(&cd1_be.to_ne_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Splits a 16-byte network-byte-order IPv6 address into four `__be32` words.
#[inline]
fn ipv6_bytes_to_be32_words(addr: &[u8; 16]) -> [u32; 4] {
    [
        u32::from_ne_bytes([addr[0], addr[1], addr[2], addr[3]]),
        u32::from_ne_bytes([addr[4], addr[5], addr[6], addr[7]]),
        u32::from_ne_bytes([addr[8], addr[9], addr[10], addr[11]]),
        u32::from_ne_bytes([addr[12], addr[13], addr[14], addr[15]]),
    ]
}

/// Computes a full RFC 8200 / RFC 768 UDP-over-IPv6 checksum (returned as `__sum16` in
/// network byte order).
///
/// Maps a computed checksum of `0x0000` to `0xFFFF` as required by RFC 8200 §8.1.
#[must_use]
pub fn udp_ipv6_checksum_be(src: Ipv6Addr, dst: Ipv6Addr, udp_segment: &[u8]) -> u16 {
    let mut pseudo = [0u8; 40];
    pseudo[0..16].copy_from_slice(&src.octets());
    pseudo[16..32].copy_from_slice(&dst.octets());
    pseudo[32..36].copy_from_slice(&(udp_segment.len() as u32).to_be_bytes());
    pseudo[39] = 17; // IPPROTO_UDP

    let mut acc = csum_partial_words(&pseudo, 0);
    let mut hdr = [0u8; UDP_LEN];
    hdr.copy_from_slice(&udp_segment[..UDP_LEN]);
    hdr[6] = 0;
    hdr[7] = 0;
    acc = csum_partial_words(&hdr, acc);
    acc = csum_partial_words(&udp_segment[UDP_LEN..], acc);
    let res = csum_fold_16(acc);
    if res == 0 { 0xFFFF } else { res }
}

/// Incremental RFC 1624 UDP-over-IPv6 checksum update for TURN `ChannelData` offload.
///
/// Replaces the IPv6 pseudo-header addresses and upper-layer length, UDP ports and length,
/// and the 4-byte `ChannelData` header (removed in Client->Peer or inserted in Peer->Client).
/// Because RFC 8200 §8.1 mandates non-zero UDP checksums over IPv6, a computed checksum of
/// `0x0000` is mapped to `0xFFFF`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn incremental_udp_ipv6_csum_be(
    old_check_be: u16,
    old_saddr: &[u8; 16],
    new_saddr: &[u8; 16],
    old_daddr: &[u8; 16],
    new_daddr: &[u8; 16],
    old_sport_be: u16,
    new_sport_be: u16,
    old_dport_be: u16,
    new_dport_be: u16,
    old_len_be: u16,
    new_len_be: u16,
    old_cd0_be: u16,
    new_cd0_be: u16,
    old_cd1_be: u16,
    new_cd1_be: u16,
) -> u16 {
    let old_s = ipv6_bytes_to_be32_words(old_saddr);
    let new_s = ipv6_bytes_to_be32_words(new_saddr);
    let old_d = ipv6_bytes_to_be32_words(old_daddr);
    let new_d = ipv6_bytes_to_be32_words(new_daddr);

    let old_vals = [
        old_s[0],
        old_s[1],
        old_s[2],
        old_s[3],
        old_d[0],
        old_d[1],
        old_d[2],
        old_d[3],
        u32::from(old_sport_be) | (u32::from(old_dport_be) << 16),
        u32::from(old_len_be) | (u32::from(old_len_be) << 16),
        u32::from(old_cd0_be) | (u32::from(old_cd1_be) << 16),
    ];
    let new_vals = [
        new_s[0],
        new_s[1],
        new_s[2],
        new_s[3],
        new_d[0],
        new_d[1],
        new_d[2],
        new_d[3],
        u32::from(new_sport_be) | (u32::from(new_dport_be) << 16),
        u32::from(new_len_be) | (u32::from(new_len_be) << 16),
        u32::from(new_cd0_be) | (u32::from(new_cd1_be) << 16),
    ];

    let seed = (!u32::from(old_check_be)) & 0xFFFF;
    let res = csum_fold_16(csum_diff_be32(&old_vals, &new_vals, seed));
    if res == 0 { 0xFFFF } else { res }
}

/// Reference IPv6 client-to-peer frame rewrite: strips the 4-byte TURN `ChannelData` header,
/// rewrites Eth/IPv6/UDP headers, updates IPv6 payload length, and updates the UDP checksum
/// incrementally with the IPv6 pseudo-header.
///
/// Returns `None` for non-IPv6, non-UDP (or extension-header) packets, zero incoming UDP
/// checksums (illegal under RFC 8200 §8.1), non-ChannelData frames, or length mismatches.
#[must_use]
pub fn rewrite_client_to_peer_v6(
    frame: &[u8],
    val: &ChannelActionV6,
    smac: [u8; 6],
    dmac: [u8; 6],
) -> Option<Vec<u8>> {
    if frame.len() < HDR_LEN_V6 + CD_LEN {
        return None;
    }
    // EtherType 0x86DD (IPv6), IPv6 version == 6, Next Header == 17 (UDP, no extension headers).
    if frame[12..14] != [0x86, 0xDD] || (frame[ETH_LEN] >> 4) != 6 || frame[ETH_LEN + 6] != 17 {
        return None;
    }
    let ipv6_payload_len = u16::from_be_bytes([frame[ETH_LEN + 4], frame[ETH_LEN + 5]]);
    let udp_off = ETH_LEN + IPV6_LEN;
    let udp_len = u16::from_be_bytes([frame[udp_off + 4], frame[udp_off + 5]]);
    let cd_ch = u16::from_be_bytes([frame[HDR_LEN_V6], frame[HDR_LEN_V6 + 1]]);
    let cd_len = u16::from_be_bytes([frame[HDR_LEN_V6 + 2], frame[HDR_LEN_V6 + 3]]);

    if !(CHANNEL_MIN..=CHANNEL_MAX).contains(&cd_ch) {
        return None;
    }
    if ipv6_payload_len != udp_len {
        return None;
    }
    if usize::from(udp_len) != UDP_LEN + CD_LEN + usize::from(cd_len) {
        return None;
    }
    if frame.len() < ETH_LEN + IPV6_LEN + usize::from(ipv6_payload_len) {
        return None;
    }

    let old_udp_check_be = u16::from_ne_bytes([frame[udp_off + 6], frame[udp_off + 7]]);
    if old_udp_check_be == 0 {
        return None;
    }

    let old_saddr: [u8; 16] = frame[ETH_LEN + 8..ETH_LEN + 24].try_into().ok()?;
    let old_daddr: [u8; 16] = frame[ETH_LEN + 24..ETH_LEN + 40].try_into().ok()?;
    let old_sport_be = u16::from_ne_bytes([frame[udp_off], frame[udp_off + 1]]);
    let old_dport_be = u16::from_ne_bytes([frame[udp_off + 2], frame[udp_off + 3]]);
    let old_udp_len_be = u16::from_ne_bytes([frame[udp_off + 4], frame[udp_off + 5]]);
    let new_udp_len_host = udp_len - 4;
    let new_udp_len_be = new_udp_len_host.to_be();

    let cd0_be = u16::from_ne_bytes([frame[HDR_LEN_V6], frame[HDR_LEN_V6 + 1]]);
    let cd1_be = u16::from_ne_bytes([frame[HDR_LEN_V6 + 2], frame[HDR_LEN_V6 + 3]]);

    let new_udp_check_be = incremental_udp_ipv6_csum_be(
        old_udp_check_be,
        &old_saddr,
        &val.relay_ip,
        &old_daddr,
        &val.peer_ip,
        old_sport_be,
        val.relay_port,
        old_dport_be,
        val.peer_port,
        old_udp_len_be,
        new_udp_len_be,
        cd0_be,
        0,
        cd1_be,
        0,
    );

    let payload = &frame[HDR_LEN_V6 + CD_LEN..HDR_LEN_V6 + CD_LEN + usize::from(cd_len)];
    let mut out = Vec::with_capacity(HDR_LEN_V6 + payload.len());
    out.extend_from_slice(&dmac);
    out.extend_from_slice(&smac);
    out.extend_from_slice(&[0x86, 0xDD]);
    out.extend_from_slice(&frame[ETH_LEN..ETH_LEN + IPV6_LEN]);
    out[ETH_LEN + 4..ETH_LEN + 6].copy_from_slice(&new_udp_len_host.to_be_bytes());
    out[ETH_LEN + 8..ETH_LEN + 24].copy_from_slice(&val.relay_ip);
    out[ETH_LEN + 24..ETH_LEN + 40].copy_from_slice(&val.peer_ip);
    out.extend_from_slice(&val.relay_port.to_ne_bytes());
    out.extend_from_slice(&val.peer_port.to_ne_bytes());
    out.extend_from_slice(&new_udp_len_be.to_ne_bytes());
    out.extend_from_slice(&new_udp_check_be.to_ne_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Reference IPv6 peer-to-client frame rewrite: prepends the 4-byte TURN `ChannelData` header,
/// rewrites Eth/IPv6/UDP headers, updates IPv6 payload length, and updates the UDP checksum
/// incrementally with the IPv6 pseudo-header.
///
/// Returns `None` for non-IPv6, non-UDP (or extension-header) packets, zero incoming UDP
/// checksums, truncated payloads, or packets that would overflow `u16` IPv6/UDP lengths.
#[must_use]
pub fn rewrite_peer_to_client_v6(
    frame: &[u8],
    val: &PeerActionV6,
    smac: [u8; 6],
    dmac: [u8; 6],
) -> Option<Vec<u8>> {
    if frame.len() < HDR_LEN_V6 {
        return None;
    }
    if frame[12..14] != [0x86, 0xDD] || (frame[ETH_LEN] >> 4) != 6 || frame[ETH_LEN + 6] != 17 {
        return None;
    }
    let ipv6_payload_len = u16::from_be_bytes([frame[ETH_LEN + 4], frame[ETH_LEN + 5]]);
    let udp_off = ETH_LEN + IPV6_LEN;
    let udp_len = u16::from_be_bytes([frame[udp_off + 4], frame[udp_off + 5]]);
    if ipv6_payload_len != udp_len
        || usize::from(udp_len) < UDP_LEN
        || ipv6_payload_len > u16::MAX - 4
    {
        return None;
    }
    let payload_len = usize::from(udp_len) - UDP_LEN;
    if frame.len() < HDR_LEN_V6 + payload_len {
        return None;
    }

    let old_udp_check_be = u16::from_ne_bytes([frame[udp_off + 6], frame[udp_off + 7]]);
    if old_udp_check_be == 0 {
        return None;
    }

    let old_saddr: [u8; 16] = frame[ETH_LEN + 8..ETH_LEN + 24].try_into().ok()?;
    let old_daddr: [u8; 16] = frame[ETH_LEN + 24..ETH_LEN + 40].try_into().ok()?;
    let old_sport_be = u16::from_ne_bytes([frame[udp_off], frame[udp_off + 1]]);
    let old_dport_be = u16::from_ne_bytes([frame[udp_off + 2], frame[udp_off + 3]]);
    let old_udp_len_be = u16::from_ne_bytes([frame[udp_off + 4], frame[udp_off + 5]]);
    let new_udp_len_host = udp_len + 4;
    let new_udp_len_be = new_udp_len_host.to_be();

    let cd0_be = val.channel_number;
    let cd1_be = (payload_len as u16).to_be();

    let new_udp_check_be = incremental_udp_ipv6_csum_be(
        old_udp_check_be,
        &old_saddr,
        &val.server_ip,
        &old_daddr,
        &val.client_ip,
        old_sport_be,
        val.server_port,
        old_dport_be,
        val.client_port,
        old_udp_len_be,
        new_udp_len_be,
        0,
        cd0_be,
        0,
        cd1_be,
    );

    let payload = &frame[HDR_LEN_V6..HDR_LEN_V6 + payload_len];
    let mut out = Vec::with_capacity(HDR_LEN_V6 + CD_LEN + payload.len());
    out.extend_from_slice(&dmac);
    out.extend_from_slice(&smac);
    out.extend_from_slice(&[0x86, 0xDD]);
    out.extend_from_slice(&frame[ETH_LEN..ETH_LEN + IPV6_LEN]);
    out[ETH_LEN + 4..ETH_LEN + 6].copy_from_slice(&new_udp_len_host.to_be_bytes());
    out[ETH_LEN + 8..ETH_LEN + 24].copy_from_slice(&val.server_ip);
    out[ETH_LEN + 24..ETH_LEN + 40].copy_from_slice(&val.client_ip);
    out.extend_from_slice(&val.server_port.to_ne_bytes());
    out.extend_from_slice(&val.client_port.to_ne_bytes());
    out.extend_from_slice(&new_udp_len_be.to_ne_bytes());
    out.extend_from_slice(&new_udp_check_be.to_ne_bytes());
    out.extend_from_slice(&cd0_be.to_ne_bytes());
    out.extend_from_slice(&cd1_be.to_ne_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Decision returned by [`RateLimiter::check_and_consume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PolicerVerdict {
    /// Packet fits within the configured token bucket and is allowed through.
    Allow,
    /// Packet exceeds the available token budget and is dropped.
    Drop,
}

/// Deterministic, BPF-compatible integer token-bucket `max_bps` bandwidth policer.
///
/// Uses pure 128-bit integer nanosecond arithmetic (zero floats, zero divisions by zero,
/// overflow-safe across the full `u64` domain) so the user-space reference implementation
/// and Linux eBPF kernel datapath produce bit-identical verdicts.
#[derive(Debug, Clone, Copy, Default)]
pub struct RateLimiter;

impl RateLimiter {
    /// Computes the default token-bucket burst capacity in bytes for a given `max_bps`
    /// rate limit (100 ms of sustained bandwidth, floored at 1,500 bytes, or `0` when
    /// `max_bps == 0`).
    #[inline]
    #[must_use]
    pub const fn default_burst_bytes(max_bps: u64) -> u64 {
        if max_bps == 0 {
            return 0;
        }
        // 100 ms in bytes = max_bps / (8 bits/byte * 10) = max_bps / 80.
        let hundred_ms_bytes = max_bps / 80;
        if hundred_ms_bytes < DEFAULT_MIN_BURST_BYTES {
            DEFAULT_MIN_BURST_BYTES
        } else {
            hundred_ms_bytes
        }
    }

    /// Evaluates a packet of `pkt_bytes` at monotonic timestamp `now_ns` against a token
    /// bucket configured for `max_bps` bits/second and `burst_bytes` capacity.
    ///
    /// - `max_bps == 0` disables policing and always returns [`PolicerVerdict::Allow`].
    /// - `burst_bytes == 0` uses [`Self::default_burst_bytes`]`(max_bps)`.
    /// - On first call (`state.last_refill_ns == 0`), the bucket initializes full at `burst_bytes`.
    /// - Sub-byte fractional refill intervals are preserved without drift by advancing
    ///   `last_refill_ns` only by the exact nanoseconds consumed for the whole bytes refilled.
    #[must_use]
    pub fn check_and_consume(
        state: &mut RateLimitState,
        now_ns: u64,
        pkt_bytes: u64,
        max_bps: u64,
        burst_bytes: u64,
    ) -> PolicerVerdict {
        if max_bps == 0 {
            return PolicerVerdict::Allow;
        }

        let capacity = if burst_bytes == 0 {
            Self::default_burst_bytes(max_bps)
        } else {
            burst_bytes
        };

        if state.last_refill_ns == 0 {
            state.tokens_bytes = capacity;
            // Anchor at >= 1 so `last_refill_ns == 0` remains the uninitialized sentinel
            // even if a caller begins a synthetic test at `now_ns == 0`.
            state.last_refill_ns = now_ns.max(1);
        } else if now_ns > state.last_refill_ns {
            let elapsed_ns = now_ns - state.last_refill_ns;
            // Proof of overflow freedom:
            // elapsed_ns <= u64::MAX and max_bps <= u64::MAX, so
            // elapsed_ns * max_bps <= (2^64 - 1)^2 < u128::MAX.
            let numerator = u128::from(elapsed_ns) * u128::from(max_bps);
            let added_bytes_u128 = numerator / BITS_PER_BYTE_NS;
            if added_bytes_u128 > 0 {
                let cap_u128 = u128::from(capacity);
                let new_tokens = u128::from(state.tokens_bytes).saturating_add(added_bytes_u128);
                if new_tokens >= cap_u128 {
                    state.tokens_bytes = capacity;
                    state.last_refill_ns = now_ns;
                } else {
                    state.tokens_bytes = new_tokens as u64;
                    // Advance `last_refill_ns` by the exact nanoseconds corresponding to the
                    // integer bytes added so remainder nanoseconds carry over without drift.
                    // Because added_bytes_u128 * BITS_PER_BYTE_NS <= numerator <= u128::MAX
                    // and max_bps > 0, this division cannot overflow or divide by zero.
                    let consumed_ns =
                        ((added_bytes_u128 * BITS_PER_BYTE_NS) / u128::from(max_bps)) as u64;
                    state.last_refill_ns = state.last_refill_ns.saturating_add(consumed_ns);
                }
            }
        }

        if state.tokens_bytes >= pkt_bytes {
            state.tokens_bytes -= pkt_bytes;
            PolicerVerdict::Allow
        } else {
            state.dropped_packets = state.dropped_packets.saturating_add(1);
            state.dropped_bytes = state.dropped_bytes.saturating_add(pkt_bytes);
            PolicerVerdict::Drop
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_udp_frame(
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
        compute_udp_csum: bool,
    ) -> Vec<u8> {
        let udp_len = (UDP_LEN + payload.len()) as u16;
        let ip_tot_len = (IP_LEN + usize::from(udp_len)) as u16;
        let mut ip = [0u8; IP_LEN];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&ip_tot_len.to_be_bytes());
        ip[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        ip[8] = 64; // TTL
        ip[9] = 17; // UDP
        ip[12..16].copy_from_slice(&src_ip.octets());
        ip[16..20].copy_from_slice(&dst_ip.octets());
        let ip_csum = ipv4_checksum_be(&ip);
        ip[10..12].copy_from_slice(&ip_csum.to_ne_bytes());

        let mut udp = Vec::with_capacity(UDP_LEN + payload.len());
        udp.extend_from_slice(&src_port.to_be_bytes());
        udp.extend_from_slice(&dst_port.to_be_bytes());
        udp.extend_from_slice(&udp_len.to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.extend_from_slice(payload);
        if compute_udp_csum {
            let udp_csum = udp_ipv4_checksum_be(src_ip, dst_ip, &udp);
            udp[6..8].copy_from_slice(&udp_csum.to_ne_bytes());
        }

        let mut frame = Vec::with_capacity(ETH_LEN + IP_LEN + udp.len());
        frame.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x02]); // dst mac
        frame.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]); // src mac
        frame.extend_from_slice(&[0x08, 0x00]); // ETH_P_IP
        frame.extend_from_slice(&ip);
        frame.extend_from_slice(&udp);
        frame
    }

    fn verify_frame_checksums(frame: &[u8], expected_src: Ipv4Addr, expected_dst: Ipv4Addr) {
        let ip_hdr: [u8; IP_LEN] = frame[ETH_LEN..ETH_LEN + IP_LEN].try_into().unwrap();
        let stored_ip = u16::from_ne_bytes([ip_hdr[10], ip_hdr[11]]);
        assert_eq!(
            stored_ip,
            ipv4_checksum_be(&ip_hdr),
            "IPv4 incremental checksum mismatch"
        );
        assert_eq!(&ip_hdr[12..16], &expected_src.octets());
        assert_eq!(&ip_hdr[16..20], &expected_dst.octets());

        let udp = &frame[ETH_LEN + IP_LEN..];
        let stored_udp = u16::from_ne_bytes([udp[6], udp[7]]);
        if stored_udp != 0 {
            assert_eq!(
                stored_udp,
                udp_ipv4_checksum_be(expected_src, expected_dst, udp),
                "UDP incremental checksum mismatch"
            );
        }
    }

    #[test]
    fn client_to_peer_and_peer_to_client_round_trip_checksums_exact() {
        let client_ip = Ipv4Addr::new(10, 10, 0, 2);
        let server_ip = Ipv4Addr::new(10, 10, 0, 1);
        let relay_ip = Ipv4Addr::new(10, 20, 0, 1);
        let peer_ip = Ipv4Addr::new(10, 20, 0, 2);
        let client_port = 51234;
        let server_port = 3478;
        let relay_port = 50000;
        let peer_port = 40000;
        let channel = 0x4005u16;

        let c2p_val = ClientToPeerVal::new(relay_ip, peer_ip, relay_port, peer_port, 0);
        let p2c_val =
            PeerToClientVal::new(server_ip, client_ip, server_port, client_port, channel, 0);
        let smac = [0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x01];
        let dmac = [0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x02];

        // Test empty, odd, even, and MTU-sized payloads.
        for len in [0usize, 1, 2, 3, 4, 5, 17, 64, 172, 1199, 1200, 1400] {
            let media: Vec<u8> = (0..len).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();

            // Client -> TURN: ChannelData(channel, media)
            let mut cd = Vec::with_capacity(4 + media.len());
            cd.extend_from_slice(&channel.to_be_bytes());
            cd.extend_from_slice(&(media.len() as u16).to_be_bytes());
            cd.extend_from_slice(&media);

            let c2s_frame =
                build_udp_frame(client_ip, server_ip, client_port, server_port, &cd, true);
            let r2p_frame = rewrite_client_to_peer(&c2s_frame, &c2p_val, smac, dmac)
                .expect("valid C2P rewrite");
            verify_frame_checksums(&r2p_frame, relay_ip, peer_ip);
            assert_eq!(&r2p_frame[HDR_LEN..], media.as_slice());

            // Peer -> TURN: raw media payload -> TURN -> Client: ChannelData(channel, media)
            let p2r_frame = build_udp_frame(peer_ip, relay_ip, peer_port, relay_port, &media, true);
            let s2c_frame = rewrite_peer_to_client(&p2r_frame, &p2c_val, smac, dmac)
                .expect("valid P2C rewrite");
            verify_frame_checksums(&s2c_frame, server_ip, client_ip);
            assert_eq!(&s2c_frame[HDR_LEN..], cd.as_slice());
        }
    }

    #[test]
    fn zero_udp_checksum_is_preserved_and_flag_works() {
        let client_ip = Ipv4Addr::new(192, 0, 2, 10);
        let server_ip = Ipv4Addr::new(192, 0, 2, 1);
        let relay_ip = Ipv4Addr::new(198, 51, 100, 1);
        let peer_ip = Ipv4Addr::new(198, 51, 100, 20);
        let smac = [0x02, 0, 0, 0, 0, 1];
        let dmac = [0x02, 0, 0, 0, 0, 2];

        let mut cd = vec![0x40, 0x00, 0x00, 0x05];
        cd.extend_from_slice(b"hello");

        // Incoming UDP checksum == 0 stays 0.
        let frame_no_csum = build_udp_frame(client_ip, server_ip, 5000, 3478, &cd, false);
        let c2p = ClientToPeerVal::new(relay_ip, peer_ip, 55000, 6000, 0);
        let out = rewrite_client_to_peer(&frame_no_csum, &c2p, smac, dmac).unwrap();
        assert_eq!(&out[ETH_LEN + IP_LEN + 6..ETH_LEN + IP_LEN + 8], &[0, 0]);
        verify_frame_checksums(&out, relay_ip, peer_ip);

        // TURN_FLAG_ZERO_UDP_CSUM forces outgoing UDP checksum to 0.
        let frame_with_csum = build_udp_frame(client_ip, server_ip, 5000, 3478, &cd, true);
        let mut c2p_zero = c2p;
        c2p_zero.flags = TURN_FLAG_ZERO_UDP_CSUM;
        let out_zero = rewrite_client_to_peer(&frame_with_csum, &c2p_zero, smac, dmac).unwrap();
        assert_eq!(
            &out_zero[ETH_LEN + IP_LEN + 6..ETH_LEN + IP_LEN + 8],
            &[0, 0]
        );
        verify_frame_checksums(&out_zero, relay_ip, peer_ip);
    }

    #[test]
    fn rejects_non_channel_data_and_truncated_frames() {
        let client_ip = Ipv4Addr::new(10, 0, 0, 2);
        let server_ip = Ipv4Addr::new(10, 0, 0, 1);
        let c2p = ClientToPeerVal::new(
            Ipv4Addr::new(10, 0, 1, 1),
            Ipv4Addr::new(10, 0, 1, 2),
            50000,
            60000,
            0,
        );
        let smac = [0; 6];
        let dmac = [0; 6];

        // STUN Binding request (first two bits 0b00) must not be rewritten.
        let stun_frame =
            build_udp_frame(client_ip, server_ip, 5000, 3478, &[0x00, 0x01, 0, 0], true);
        assert!(rewrite_client_to_peer(&stun_frame, &c2p, smac, dmac).is_none());

        // Truncated ChannelData (claims 100 bytes, only 4 present).
        let trunc_frame = build_udp_frame(
            client_ip,
            server_ip,
            5000,
            3478,
            &[0x40, 0x00, 0x00, 0x64, 1, 2, 3, 4],
            true,
        );
        assert!(rewrite_client_to_peer(&trunc_frame, &c2p, smac, dmac).is_none());
    }

    fn build_udp_frame_v6(
        src_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
        compute_udp_csum: bool,
    ) -> Vec<u8> {
        let udp_len = (UDP_LEN + payload.len()) as u16;
        let mut ip6 = [0u8; IPV6_LEN];
        ip6[0] = 0x60; // Version 6, TC 0
        ip6[4..6].copy_from_slice(&udp_len.to_be_bytes());
        ip6[6] = 17; // Next Header: UDP
        ip6[7] = 64; // Hop Limit
        ip6[8..24].copy_from_slice(&src_ip.octets());
        ip6[24..40].copy_from_slice(&dst_ip.octets());

        let mut udp = Vec::with_capacity(UDP_LEN + payload.len());
        udp.extend_from_slice(&src_port.to_be_bytes());
        udp.extend_from_slice(&dst_port.to_be_bytes());
        udp.extend_from_slice(&udp_len.to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.extend_from_slice(payload);
        if compute_udp_csum {
            let udp_csum = udp_ipv6_checksum_be(src_ip, dst_ip, &udp);
            udp[6..8].copy_from_slice(&udp_csum.to_ne_bytes());
        }

        let mut frame = Vec::with_capacity(ETH_LEN + IPV6_LEN + udp.len());
        frame.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);
        frame.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        frame.extend_from_slice(&[0x86, 0xDD]); // ETH_P_IPV6
        frame.extend_from_slice(&ip6);
        frame.extend_from_slice(&udp);
        frame
    }

    fn verify_frame_v6_checksums(frame: &[u8], expected_src: Ipv6Addr, expected_dst: Ipv6Addr) {
        assert_eq!(&frame[12..14], &[0x86, 0xDD]);
        assert_eq!(frame[ETH_LEN] >> 4, 6);
        assert_eq!(frame[ETH_LEN + 6], 17);
        assert_eq!(&frame[ETH_LEN + 8..ETH_LEN + 24], &expected_src.octets());
        assert_eq!(&frame[ETH_LEN + 24..ETH_LEN + 40], &expected_dst.octets());

        let udp = &frame[ETH_LEN + IPV6_LEN..];
        let payload_len = u16::from_be_bytes([frame[ETH_LEN + 4], frame[ETH_LEN + 5]]);
        let udp_len = u16::from_be_bytes([udp[4], udp[5]]);
        assert_eq!(usize::from(payload_len), udp.len());
        assert_eq!(usize::from(udp_len), udp.len());

        let stored_udp = u16::from_ne_bytes([udp[6], udp[7]]);
        assert_ne!(stored_udp, 0, "RFC 8200 forbids zero UDP checksum in IPv6");
        assert_eq!(
            stored_udp,
            udp_ipv6_checksum_be(expected_src, expected_dst, udp),
            "IPv6 UDP incremental checksum mismatch"
        );
    }

    #[test]
    fn ipv6_client_to_peer_and_peer_to_client_round_trip_checksums_exact() {
        let client_ip = Ipv6Addr::new(0x2001, 0x0db8, 0x0001, 0, 0, 0, 0, 2);
        let server_ip = Ipv6Addr::new(0x2001, 0x0db8, 0x0001, 0, 0, 0, 0, 1);
        let relay_ip = Ipv6Addr::new(0x2001, 0x0db8, 0x0002, 0xabcd, 0, 0, 0, 1);
        let peer_ip = Ipv6Addr::new(0x2001, 0x0db8, 0x0002, 0xabcd, 0, 0, 0, 99);
        let client_port = 51234;
        let server_port = 3478;
        let relay_port = 50000;
        let peer_port = 40000;
        let channel = 0x4009u16;

        let c2p = ChannelActionV6::new(relay_ip, peer_ip, relay_port, peer_port, 0);
        let p2c = PeerActionV6::new(server_ip, client_ip, server_port, client_port, channel, 0);
        let smac = [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33];
        let dmac = [0xDD, 0xEE, 0xFF, 0x44, 0x55, 0x66];

        // Deterministic PRNG payloads across empty, odd, even, all-zero, all-0xFF, and MTU sizes.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for (idx, len) in [0usize, 1, 2, 3, 4, 5, 17, 63, 64, 172, 1199, 1200, 1420]
            .into_iter()
            .enumerate()
        {
            let media: Vec<u8> = match idx % 3 {
                0 => (0..len)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        (seed & 0xFF) as u8
                    })
                    .collect(),
                1 => vec![0x00; len],
                _ => vec![0xFF; len],
            };

            let mut cd = Vec::with_capacity(4 + media.len());
            cd.extend_from_slice(&channel.to_be_bytes());
            cd.extend_from_slice(&(media.len() as u16).to_be_bytes());
            cd.extend_from_slice(&media);

            let c2s = build_udp_frame_v6(client_ip, server_ip, client_port, server_port, &cd, true);
            let r2p = rewrite_client_to_peer_v6(&c2s, &c2p, smac, dmac).expect("valid IPv6 C2P");
            verify_frame_v6_checksums(&r2p, relay_ip, peer_ip);
            assert_eq!(&r2p[HDR_LEN_V6..], media.as_slice());

            let p2r = build_udp_frame_v6(peer_ip, relay_ip, peer_port, relay_port, &media, true);
            let s2c = rewrite_peer_to_client_v6(&p2r, &p2c, smac, dmac).expect("valid IPv6 P2C");
            verify_frame_v6_checksums(&s2c, server_ip, client_ip);
            assert_eq!(&s2c[HDR_LEN_V6..], cd.as_slice());
        }
    }

    #[test]
    fn ipv6_rejects_zero_udp_checksum_and_invalid_frames() {
        let client_ip = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 2);
        let server_ip = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1);
        let relay_ip = Ipv6Addr::new(0x2001, 0x0db8, 1, 0, 0, 0, 0, 1);
        let peer_ip = Ipv6Addr::new(0x2001, 0x0db8, 1, 0, 0, 0, 0, 2);
        let c2p = ChannelActionV6::new(relay_ip, peer_ip, 50000, 60000, 0);
        let p2c = PeerActionV6::new(server_ip, client_ip, 3478, 5000, 0x4000, 0);
        let smac = [0; 6];
        let dmac = [0; 6];

        let mut cd = vec![0x40, 0x00, 0x00, 0x04];
        cd.extend_from_slice(b"test");

        // Zero UDP checksum is invalid in IPv6 per RFC 8200 §8.1.
        let bad_c2s = build_udp_frame_v6(client_ip, server_ip, 5000, 3478, &cd, false);
        assert!(rewrite_client_to_peer_v6(&bad_c2s, &c2p, smac, dmac).is_none());

        let bad_p2r = build_udp_frame_v6(peer_ip, relay_ip, 60000, 50000, b"test", false);
        assert!(rewrite_peer_to_client_v6(&bad_p2r, &p2c, smac, dmac).is_none());

        // STUN packet (not ChannelData) is rejected.
        let stun_v6 =
            build_udp_frame_v6(client_ip, server_ip, 5000, 3478, &[0x00, 0x01, 0, 0], true);
        assert!(rewrite_client_to_peer_v6(&stun_v6, &c2p, smac, dmac).is_none());

        // Non-UDP next header (e.g. TCP = 6) is rejected.
        let mut tcp_v6 = build_udp_frame_v6(client_ip, server_ip, 5000, 3478, &cd, true);
        tcp_v6[ETH_LEN + 6] = 6;
        assert!(rewrite_client_to_peer_v6(&tcp_v6, &c2p, smac, dmac).is_none());
    }

    #[test]
    fn token_bucket_policer_burst_sustained_rate_unlimited_and_overflow_safety() {
        // 1. max_bps == 0 is unlimited.
        let mut st = RateLimitState::default();
        for i in 0..100 {
            assert_eq!(
                RateLimiter::check_and_consume(&mut st, 1_000_000_000 + i, 1500, 0, 0),
                PolicerVerdict::Allow
            );
        }
        assert_eq!(st.dropped_packets, 0);
        assert_eq!(st.dropped_bytes, 0);

        // 2. Burst allowance & drop accounting: 8 Mbps (1_000_000 B/s), burst = 3000 B.
        let max_bps = 8_000_000u64;
        let burst = 3_000u64;
        let t0 = 10_000_000_000u64;
        let mut state = RateLimitState::default();

        // Three 1000-byte packets consume the exact 3000-byte burst.
        assert_eq!(
            RateLimiter::check_and_consume(&mut state, t0, 1_000, max_bps, burst),
            PolicerVerdict::Allow
        );
        assert_eq!(
            RateLimiter::check_and_consume(&mut state, t0, 1_000, max_bps, burst),
            PolicerVerdict::Allow
        );
        assert_eq!(
            RateLimiter::check_and_consume(&mut state, t0, 1_000, max_bps, burst),
            PolicerVerdict::Allow
        );
        assert_eq!(state.tokens_bytes, 0);

        // 4th immediate packet is dropped.
        assert_eq!(
            RateLimiter::check_and_consume(&mut state, t0, 1_000, max_bps, burst),
            PolicerVerdict::Drop
        );
        assert_eq!(state.dropped_packets, 1);
        assert_eq!(state.dropped_bytes, 1_000);

        // After 1 ms (1_000_000 ns) at 1_000_000 B/s, exactly 1000 bytes refill.
        assert_eq!(
            RateLimiter::check_and_consume(&mut state, t0 + 1_000_000, 1_000, max_bps, burst),
            PolicerVerdict::Allow
        );
        assert_eq!(state.tokens_bytes, 0);

        // Another immediate 1000-byte packet is dropped.
        assert_eq!(
            RateLimiter::check_and_consume(&mut state, t0 + 1_000_000, 1_000, max_bps, burst),
            PolicerVerdict::Drop
        );
        assert_eq!(state.dropped_packets, 2);
        assert_eq!(state.dropped_bytes, 2_000);

        // Sustained rate over 1 second: 1000 packets of 1000 bytes spaced every 1 ms all pass.
        let mut allowed_bytes = 0u64;
        for step in 1..=1_000u64 {
            let now = t0 + 1_000_000 + step * 1_000_000;
            if RateLimiter::check_and_consume(&mut state, now, 1_000, max_bps, burst)
                == PolicerVerdict::Allow
            {
                allowed_bytes += 1_000;
            }
        }
        assert_eq!(allowed_bytes, 1_000_000);

        // 3. Fractional sub-byte accumulation does not starve low-rate flows (8 kbps = 1000 B/s).
        let mut low_rate = RateLimitState::default();
        let low_bps = 8_000u64; // 1 byte per 1 ms
        assert_eq!(
            RateLimiter::check_and_consume(&mut low_rate, t0, 100, low_bps, 100),
            PolicerVerdict::Allow
        );
        assert_eq!(low_rate.tokens_bytes, 0);
        // Poll every 250 us (0.25 bytes/poll): after 4 polls (1 ms), 1 byte must be available.
        assert_eq!(
            RateLimiter::check_and_consume(&mut low_rate, t0 + 250_000, 1, low_bps, 100),
            PolicerVerdict::Drop
        );
        assert_eq!(
            RateLimiter::check_and_consume(&mut low_rate, t0 + 500_000, 1, low_bps, 100),
            PolicerVerdict::Drop
        );
        assert_eq!(
            RateLimiter::check_and_consume(&mut low_rate, t0 + 750_000, 1, low_bps, 100),
            PolicerVerdict::Drop
        );
        assert_eq!(
            RateLimiter::check_and_consume(&mut low_rate, t0 + 1_000_000, 1, low_bps, 100),
            PolicerVerdict::Allow
        );

        // 4. Non-monotonic clock and u64::MAX extremes never panic or overflow.
        let mut extreme = RateLimitState::new(0, 1);
        assert_eq!(
            RateLimiter::check_and_consume(&mut extreme, u64::MAX, 1_500, u64::MAX, 10_000),
            PolicerVerdict::Allow
        );
        // Backwards timestamp does not underflow.
        assert_eq!(
            RateLimiter::check_and_consume(&mut extreme, 500, 1_500, u64::MAX, 10_000),
            PolicerVerdict::Allow
        );
        // Starting at now_ns == 0 does not re-initialize on the second packet.
        let mut zero_start = RateLimitState::default();
        assert_eq!(
            RateLimiter::check_and_consume(&mut zero_start, 0, 1_000, 8_000_000, 1_000),
            PolicerVerdict::Allow
        );
        assert_eq!(
            RateLimiter::check_and_consume(&mut zero_start, 0, 1_000, 8_000_000, 1_000),
            PolicerVerdict::Drop
        );
    }

    #[test]
    fn malformed_ipv4_and_ipv6_header_lengths_never_panic() {
        let smac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let dmac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
        let c2p_v4 = ClientToPeerVal::new(
            Ipv4Addr::new(10, 20, 0, 1),
            Ipv4Addr::new(10, 20, 0, 2),
            50000,
            60000,
            0,
        );
        let p2c_v4 = PeerToClientVal::new(
            Ipv4Addr::new(10, 10, 0, 1),
            Ipv4Addr::new(10, 10, 0, 2),
            3478,
            51234,
            0x4000,
            0,
        );

        // Exact fuzz crash input (ip_tot_len = 0, udp_len = 12, cd_len = 0) previously
        // underflowed `(ip_tot_len - 4)` in `rewrite_client_to_peer`.
        let fuzz_crash: &[u8] = &[
            194, 0, 255, 255, 255, 255, 171, 75, 0, 0, 2, 4, 8, 0, 69, 123, 0, 0, 96, 7, 59, 123,
            123, 17, 0, 8, 0, 69, 120, 0, 0, 96, 0, 80, 123, 123, 17, 0, 0, 12, 0, 0, 93, 17, 0, 0,
            255, 255, 0, 0, 0, 0, 16, 253, 255, 247, 10, 255, 17, 0, 0, 0, 10,
        ];
        assert!(rewrite_client_to_peer(fuzz_crash, &c2p_v4, smac, dmac).is_none());
        assert!(rewrite_peer_to_client(fuzz_crash, &p2c_v4, smac, dmac).is_none());

        // IPv4 C2P: ip_tot_len smaller than IP_LEN + udp_len (would slice OOB on cd_len).
        let mut bad_c2p = build_udp_frame(
            Ipv4Addr::new(10, 10, 0, 2),
            Ipv4Addr::new(10, 10, 0, 1),
            51234,
            3478,
            &[0x40, 0x00, 0x01, 0x00],
            true,
        );
        bad_c2p[ETH_LEN + 2..ETH_LEN + 4].copy_from_slice(&20u16.to_be_bytes());
        bad_c2p[ETH_LEN + IP_LEN + 4..ETH_LEN + IP_LEN + 6]
            .copy_from_slice(&(UDP_LEN as u16 + CD_LEN as u16 + 256).to_be_bytes());
        assert!(rewrite_client_to_peer(&bad_c2p, &c2p_v4, smac, dmac).is_none());

        // IPv4 P2C: ip_tot_len mismatch and u16::MAX overflow boundary.
        let mut bad_p2c = build_udp_frame(
            Ipv4Addr::new(10, 20, 0, 2),
            Ipv4Addr::new(10, 20, 0, 1),
            60000,
            50000,
            b"hi",
            true,
        );
        bad_p2c[ETH_LEN + 2..ETH_LEN + 4].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(rewrite_peer_to_client(&bad_p2c, &p2c_v4, smac, dmac).is_none());
        bad_p2c[ETH_LEN + 2..ETH_LEN + 4].copy_from_slice(&0u16.to_be_bytes());
        assert!(rewrite_peer_to_client(&bad_p2c, &p2c_v4, smac, dmac).is_none());

        // IPv6 C2P & P2C: payload length mismatch and u16::MAX overflow boundary.
        let v6_a = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1);
        let v6_b = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 2);
        let c2p_v6 = ChannelActionV6::new(v6_a, v6_b, 50000, 60000, 0);
        let p2c_v6 = PeerActionV6::new(v6_a, v6_b, 3478, 51234, 0x4000, 0);
        let mut bad_v6 = build_udp_frame_v6(v6_a, v6_b, 51234, 3478, &[0x40, 0x00, 0, 0], true);
        bad_v6[ETH_LEN + 4..ETH_LEN + 6].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(rewrite_client_to_peer_v6(&bad_v6, &c2p_v6, smac, dmac).is_none());
        assert!(rewrite_peer_to_client_v6(&bad_v6, &p2c_v6, smac, dmac).is_none());
    }
}
