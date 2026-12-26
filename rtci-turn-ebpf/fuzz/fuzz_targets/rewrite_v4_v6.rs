#![no_main]
//! Packet-rewrite + policer target: IPv4 and IPv6 TURN ChannelData eBPF reference packet
//! rewriters (`rewrite_client_to_peer`, `rewrite_peer_to_client`, `rewrite_client_to_peer_v6`,
//! `rewrite_peer_to_client_v6`) and the deterministic 128-bit integer token-bucket rate limiter
//! (`RateLimiter::check_and_consume`).

use libfuzzer_sys::fuzz_target;
use rtci_turn_ebpf::abi::{
    ChannelActionV6, ClientToPeerVal, PeerActionV6, PeerToClientVal, RateLimitState,
    TURN_FLAG_ZERO_UDP_CSUM,
};
use rtci_turn_ebpf::rewrite::{
    PolicerVerdict, RateLimiter, rewrite_client_to_peer, rewrite_client_to_peer_v6,
    rewrite_peer_to_client, rewrite_peer_to_client_v6,
};

fuzz_target!(|data: &[u8]| {
    if data.len() < 16 || data.len() > 64 * 1024 {
        return;
    }

    let smac = [0x02, 0x00, 0x00, 0x00, 0x00, data[0]];
    let dmac = [0x02, 0x00, 0x00, 0x00, 0x01, data[1]];
    let flags = if (data[2] & 1) != 0 {
        TURN_FLAG_ZERO_UDP_CSUM
    } else {
        0
    };
    let channel = 0x4000u16 | (u16::from_be_bytes([data[3], data[4]]) & 0x3FFF);
    let port_a = u16::from_be_bytes([data[5], data[6]]).to_be();
    let port_b = u16::from_be_bytes([data[7], data[8]]).to_be();
    let ip_a = u32::from_ne_bytes([10, 0, data[9], data[10]]);
    let ip_b = u32::from_ne_bytes([10, 1, data[11], data[12]]);

    // 1. IPv4 Client->Peer and Peer->Client rewriters on both full buffer and offset frame slice.
    let c2p_v4 = ClientToPeerVal {
        relay_ip: ip_a,
        peer_ip: ip_b,
        relay_port: port_a,
        peer_port: port_b,
        flags,
        ..Default::default()
    };
    let p2c_v4 = PeerToClientVal {
        server_ip: ip_a,
        client_ip: ip_b,
        server_port: port_a,
        client_port: port_b,
        channel_num: channel.to_be(),
        flags,
        ..Default::default()
    };
    let frame = &data[13..];
    for candidate in [data, frame] {
        if let Some(out) = rewrite_client_to_peer(candidate, &c2p_v4, smac, dmac) {
            assert!(out.len() >= 14 + 20 + 8);
            let _ = rewrite_peer_to_client(&out, &p2c_v4, smac, dmac);
        }
        if let Some(out) = rewrite_peer_to_client(candidate, &p2c_v4, smac, dmac) {
            assert!(out.len() >= 14 + 20 + 8 + 4);
            let _ = rewrite_client_to_peer(&out, &c2p_v4, smac, dmac);
        }
    }

    // 2. IPv6 Client->Peer and Peer->Client rewriters.
    let v6_a = [
        0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, data[9], data[10],
    ];
    let v6_b = [
        0x20, 0x01, 0x0d, 0xb8, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, data[11], data[12],
    ];
    let c2p_v6 = ChannelActionV6 {
        relay_ip: v6_a,
        peer_ip: v6_b,
        relay_port: port_a,
        peer_port: port_b,
        flags,
        ..Default::default()
    };
    let p2c_v6 = PeerActionV6 {
        server_ip: v6_a,
        client_ip: v6_b,
        server_port: port_a,
        client_port: port_b,
        channel_number: channel.to_be(),
        flags,
        ..Default::default()
    };
    for candidate in [data, frame] {
        if let Some(out) = rewrite_client_to_peer_v6(candidate, &c2p_v6, smac, dmac) {
            assert!(out.len() >= 14 + 40 + 8);
            let _ = rewrite_peer_to_client_v6(&out, &p2c_v6, smac, dmac);
        }
        if let Some(out) = rewrite_peer_to_client_v6(candidate, &p2c_v6, smac, dmac) {
            assert!(out.len() >= 14 + 40 + 8 + 4);
            let _ = rewrite_client_to_peer_v6(&out, &c2p_v6, smac, dmac);
        }
    }

    // 3. Deterministic 128-bit integer token-bucket RateLimiter across arbitrary time/byte ops.
    let max_bps = u64::from_le_bytes(data[0..8].try_into().unwrap());
    let burst_bytes = u64::from_le_bytes(data[8..16].try_into().unwrap());
    let expected_cap = if burst_bytes == 0 {
        RateLimiter::default_burst_bytes(max_bps)
    } else {
        burst_bytes
    };
    let mut state = RateLimitState::default();
    let mut prev_dropped_pkts = 0u64;
    let mut prev_dropped_bytes = 0u64;
    for chunk in data[16..].chunks_exact(16).take(64) {
        let now_ns = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let pkt_bytes = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let verdict =
            RateLimiter::check_and_consume(&mut state, now_ns, pkt_bytes, max_bps, burst_bytes);
        if max_bps == 0 {
            assert_eq!(verdict, PolicerVerdict::Allow);
        } else {
            assert!(state.tokens_bytes <= expected_cap);
        }
        assert!(state.dropped_packets >= prev_dropped_pkts);
        assert!(state.dropped_bytes >= prev_dropped_bytes);
        prev_dropped_pkts = state.dropped_packets;
        prev_dropped_bytes = state.dropped_bytes;
    }
});
