#![no_main]
//! Parser + state-machine target: RFC 9110 `HttpConnectProxy` response parser,
//! RFC 1928 / RFC 1929 `Socks5Proxy` handshake parser (`CONNECT` & `UDP ASSOCIATE`),
//! and RFC 1928 §7 SOCKS5 UDP datagram header codec (`decode_socks5_udp_datagram` /
//! `encode_socks5_udp_datagram`).

use std::net::Ipv4Addr;

use libfuzzer_sys::fuzz_target;
use rtci_turn::client::proxy::{
    HttpConnectProxy, Socks5Addr, Socks5Command, Socks5Proxy, decode_socks5_udp_datagram,
    encode_socks5_udp_datagram,
};

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. RFC 1928 §7 SOCKS5 UDP datagram header decode + canonical round-trip.
    if let Ok((addr, payload)) = decode_socks5_udp_datagram(data) {
        let reencoded = encode_socks5_udp_datagram(&addr, payload)
            .expect("decoded SOCKS5 UDP datagram must re-encode");
        let (addr2, payload2) = decode_socks5_udp_datagram(&reencoded)
            .expect("re-encoded SOCKS5 UDP datagram must decode");
        assert_eq!(addr2, addr);
        assert_eq!(payload2, payload);
    }

    // 2. HTTP CONNECT proxy response parser (whole buffer + fragmented chunks).
    {
        let mut proxy =
            HttpConnectProxy::new("turn.example.com", 443).with_credentials("alice", "secret");
        let _ = proxy.build_request();
        let _ = proxy.feed(data);
    }
    {
        let mut proxy = HttpConnectProxy::new("2001:db8::1", 5349);
        let _ = proxy.build_request();
        for chunk in data.chunks(13).take(64) {
            if proxy.feed(chunk).is_err() {
                break;
            }
        }
    }

    // 3. HTTP CONNECT request-builder header-injection guards on arbitrary UTF-8.
    if let Ok(s) = std::str::from_utf8(data) {
        let mut p = HttpConnectProxy::new(s, 443)
            .with_credentials(s, s)
            .with_header(s, s);
        let _ = p.build_request();
    }

    // 4. SOCKS5 CONNECT (with auth) & UDP ASSOCIATE (without auth) handshake parsers.
    for (cmd, target, with_auth) in [
        (
            Socks5Command::Connect,
            Socks5Addr::Domain("turn.example.com".to_owned(), 443),
            true,
        ),
        (
            Socks5Command::UdpAssociate,
            Socks5Addr::Ipv4(Ipv4Addr::UNSPECIFIED, 0),
            false,
        ),
    ] {
        let mut proxy = Socks5Proxy::new(cmd, target);
        if with_auth {
            proxy = proxy.with_credentials("bob", "hunter2");
        }
        let _ = proxy.start();
        // Feed in small slices so multi-step GreetingSent -> AuthSent -> RequestSent transitions
        // are exercised cleanly from one fuzz buffer.
        for chunk in data.chunks(2).take(64) {
            if proxy.feed(chunk).is_err() {
                break;
            }
        }
    }
});
