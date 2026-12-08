//! The peer address policy on its own: ranges, the default denials, the allow-list, and
//! IPv6 addresses that carry an IPv4 one.
use super::*;

use std::net::{Ipv4Addr, Ipv6Addr};

fn ip(s: &str) -> IpAddr {
    s.parse().expect("an IP address")
}

fn range(s: &str) -> IpRange {
    s.parse().expect("an IP range")
}

#[test]
fn ranges_parse_and_clear_host_bits() {
    let r = range("10.1.2.3/8");
    assert_eq!(r.network(), ip("10.0.0.0"));
    assert_eq!(r.prefix(), 8);
    assert_eq!(r.to_string(), "10.0.0.0/8");
    assert_eq!(range("192.0.2.7"), IpRange::host(ip("192.0.2.7")));
    assert_eq!(range("fe80::1/10").to_string(), "fe80::/10");
    assert_eq!(range(" ::1 ").prefix(), 128);
    assert_eq!(range("0.0.0.0/0").prefix(), 0);
    for bad in [
        "10.0.0.0/33",
        "::/129",
        "10.0.0.0/x",
        "ten/8",
        "",
        "10.0.0.0/",
    ] {
        assert!(bad.parse::<IpRange>().is_err(), "{bad:?}");
    }
}

#[test]
fn a_range_holds_its_own_family_only() {
    let v4 = range("10.0.0.0/8");
    assert!(v4.contains(ip("10.255.255.255")));
    assert!(!v4.contains(ip("11.0.0.0")));
    assert!(
        !v4.contains(ip("::ffff:10.0.0.1")),
        "families are not mixed by contains"
    );
    let all4 = range("0.0.0.0/0");
    assert!(all4.contains(ip("255.255.255.255")));
    assert!(!all4.contains(ip("::")));
    let v6 = range("2001:db8::/32");
    assert!(v6.contains(ip("2001:db8:ffff::1")));
    assert!(!v6.contains(ip("2001:db9::1")));
}

#[test]
fn the_default_lists_parse() {
    let policy = PeerPolicy::new();
    assert_eq!(
        policy.denied().len(),
        DEFAULT_DENIED_IPV4.len() + DEFAULT_DENIED_IPV6.len()
    );
    assert!(policy.allowed().is_empty());
    assert!(PeerPolicy::permissive().denied().is_empty());
    assert_eq!(PeerPolicy::default(), PeerPolicy::new());
}

#[test]
fn each_default_range_denies_its_first_and_last_address() {
    let policy = PeerPolicy::new();
    for s in DEFAULT_DENIED_IPV4.iter().chain(DEFAULT_DENIED_IPV6) {
        let r = range(s);
        let (first, last) = match r.network() {
            IpAddr::V4(net) => {
                let host = if r.prefix() == 32 {
                    0
                } else {
                    u32::MAX >> r.prefix()
                };
                (
                    IpAddr::V4(net),
                    IpAddr::V4(Ipv4Addr::from(u32::from(net) | host)),
                )
            }
            IpAddr::V6(net) => {
                let host = if r.prefix() == 128 {
                    0
                } else {
                    u128::MAX >> r.prefix()
                };
                (
                    IpAddr::V6(net),
                    IpAddr::V6(Ipv6Addr::from(u128::from(net) | host)),
                )
            }
        };
        assert!(!policy.is_allowed(first), "{s}: {first}");
        assert!(!policy.is_allowed(last), "{s}: {last}");
    }
}

#[test]
fn public_addresses_are_allowed() {
    let policy = PeerPolicy::new();
    for s in [
        "1.1.1.1",
        "8.8.4.4",
        "100.63.255.255",
        "100.128.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.0.1.255",
        "192.0.3.0",
        "192.169.0.0",
        "198.17.255.255",
        "198.20.0.0",
        "223.255.255.255",
        "2a00:1450::1",
        "2606:4700::1111",
        "2001:200::1",
        "64:ff9b::808:808",
        "::ffff:8.8.8.8",
        "2002:808:808::1",
    ] {
        assert!(policy.is_allowed(ip(s)), "{s}");
    }
}

#[test]
fn ipv6_addresses_carrying_a_denied_ipv4_address_are_denied() {
    let policy = PeerPolicy::new();
    for s in [
        "::ffff:127.0.0.1",
        "::ffff:10.1.2.3",
        "::ffff:169.254.169.254",
        "::ffff:100.64.0.1",
        "::ffff:224.0.0.1",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b::ac10:1",
        "2002:c0a8:101::1",
        "2002:7f00:1:ffff::1",
    ] {
        assert!(!policy.is_allowed(ip(s)), "{s}");
    }
    assert_eq!(
        embedded_ipv4(ip("::ffff:192.0.2.1")),
        Some(Ipv4Addr::new(192, 0, 2, 1))
    );
    assert_eq!(
        embedded_ipv4(ip("64:ff9b::c000:201")),
        Some(Ipv4Addr::new(192, 0, 2, 1))
    );
    assert_eq!(
        embedded_ipv4(ip("2002:c000:201::")),
        Some(Ipv4Addr::new(192, 0, 2, 1))
    );
    assert_eq!(embedded_ipv4(ip("2001:db8::1")), None);
    assert_eq!(embedded_ipv4(ip("192.0.2.1")), None);
    // Local-use NAT64 is not the well-known prefix: denied as a range, not read as IPv4.
    assert_eq!(embedded_ipv4(ip("64:ff9b:1::808:808")), None);
    assert!(!policy.is_allowed(ip("64:ff9b:1::808:808")));
}

#[test]
fn the_allow_list_wins_over_the_deny_list() {
    let policy = PeerPolicy::new()
        .allow(range("10.1.0.0/16"))
        .allow(range("fd00:1::/32"));
    assert!(policy.is_allowed(ip("10.1.200.3")));
    assert!(!policy.is_allowed(ip("10.2.0.1")));
    assert!(policy.is_allowed(ip("fd00:1::5")));
    assert!(!policy.is_allowed(ip("fd00:2::5")));
    // An allowed IPv4 range covers its mapped and NAT64 forms as well.
    assert!(policy.is_allowed(ip("::ffff:10.1.0.9")));
    assert!(policy.is_allowed(ip("64:ff9b::a01:9")));

    let wider = PeerPolicy::new().allow(range("0.0.0.0/0"));
    assert!(wider.is_allowed(ip("127.0.0.1")));
    assert!(!wider.is_allowed(ip("::1")));
}

#[test]
fn deny_adds_a_range() {
    let policy = PeerPolicy::new().deny(range("8.8.8.0/24"));
    assert!(!policy.is_allowed(ip("8.8.8.8")));
    assert!(policy.is_allowed(ip("8.8.4.4")));
    let only = PeerPolicy::permissive().deny(range("203.0.113.0/24"));
    assert!(only.is_allowed(ip("127.0.0.1")));
    assert!(!only.is_allowed(ip("203.0.113.9")));
}
