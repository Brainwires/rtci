#![cfg(feature = "server")]

//! Differential oracle tests comparing `rtci-turn`'s RFC 6890 SSRF `PeerPolicy`
//! (IPv4, IPv6, IPv4-mapped, NAT64, 6to4), `Server::set_draining(true)` zero-interruption
//! drain behavior, and per-prefix (`/32` IPv4, `/64` IPv6) unauthenticated 401 amplification
//! rate limiting against the formally verified Lean 4 specification
//! (`formal/lean/RtciFormal/TurnSecurity.lean` via `rtci-oracle`).

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crypto::RTCCryptoProvider;
use shared::TransportProtocol;
use stun::attributes::{ATTR_NONCE, ATTR_REALM, ATTR_USERNAME};
use stun::error_code::ErrorCodeAttribute;
use stun::fingerprint::FINGERPRINT;
use stun::integrity::{MessageIntegrity, MessageIntegritySha256, long_term_key};
use stun::message::{
    CLASS_REQUEST, Getter, METHOD_ALLOCATE, METHOD_CHANNEL_BIND, METHOD_CREATE_PERMISSION,
    METHOD_REFRESH, Message, MessageType, Method, Setter, TransactionId,
};
use stun::password_algorithm::PASSWORD_ALGORITHM_MD5;
use stun::textattrs::TextAttribute;

use crate::proto::PROTO_UDP;
use crate::proto::chandata::ChannelData;
use crate::proto::channum::ChannelNumber;
use crate::proto::lifetime::Lifetime;
use crate::proto::peeraddr::PeerAddress;
use crate::proto::reqtrans::RequestedTransport;
use crate::server::{
    Credentials, FiveTuple, Output, PeerPolicy, Server, ServerConfig, embedded_ipv4,
};

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn next_u128(&mut self) -> u128 {
        (u128::from(self.next_u64()) << 64) | u128::from(self.next_u64())
    }

    fn gen_range(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}

fn find_oracle() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("RTCI_LEAN_ORACLE") {
        let p = PathBuf::from(&path);
        assert!(
            p.exists(),
            "RTCI_LEAN_ORACLE={path} was set but does not exist"
        );
        return Some(p);
    }
    let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../formal/lean/.lake/build/bin/rtci-oracle");
    fallback.exists().then_some(fallback)
}

fn run_oracle_batch(oracle: &PathBuf, commands: &[String]) -> Vec<String> {
    let mut child = Command::new(oracle)
        .arg("batch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to spawn rtci-oracle");

    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");

    let lines = std::thread::scope(|s| {
        s.spawn(move || {
            let mut writer = BufWriter::new(stdin);
            for cmd in commands {
                writeln!(writer, "{cmd}").expect("write command");
            }
            writer.flush().expect("flush commands");
        });

        BufReader::new(stdout)
            .lines()
            .map(|l| l.expect("read oracle line"))
            .collect::<Vec<String>>()
    });

    let status = child.wait().expect("wait rtci-oracle");
    assert!(status.success(), "rtci-oracle exited with {status}");
    assert_eq!(lines.len(), commands.len(), "oracle line count mismatch");
    lines
}

fn ipv4_mapped(v4: Ipv4Addr) -> Ipv6Addr {
    v4.to_ipv6_mapped()
}

fn nat64_well_known(v4: Ipv4Addr) -> Ipv6Addr {
    let [a, b, c, d] = v4.octets();
    Ipv6Addr::from([0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0, a, b, c, d])
}

fn six_to_four(v4: Ipv4Addr, host_lo: u64) -> Ipv6Addr {
    let [a, b, c, d] = v4.octets();
    let h = host_lo.to_be_bytes();
    Ipv6Addr::from([
        0x20, 0x02, a, b, c, d, 0x12, 0x34, h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7],
    ])
}

fn fmt_policy_cmd(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => format!("turn-security-policy v4 {}", u32::from(v4)),
        IpAddr::V6(v6) => format!("turn-security-policy v6 {}", u128::from(v6)),
    }
}

#[test]
fn lean_oracle_turn_peer_policy_ssrf_and_embeddings() {
    let Some(oracle) = find_oracle() else {
        eprintln!(
            "skipping lean_oracle_turn_peer_policy_ssrf_and_embeddings (rtci-oracle not built)"
        );
        return;
    };

    let started = Instant::now();
    let policy = PeerPolicy::new();
    let mut rng = SplitMix64::new(0x7052_5EC0_2026);
    let mut commands = Vec::with_capacity(4_500);
    let mut rust_outputs = Vec::with_capacity(4_500);

    // 1. Exhaustive boundary IPv4 addresses across all 16 RFC 6890 denied ranges + public IPs.
    let v4_boundaries: &[Ipv4Addr] = &[
        Ipv4Addr::new(0, 0, 0, 0),
        Ipv4Addr::new(0, 255, 255, 255),
        Ipv4Addr::new(1, 1, 1, 1),
        Ipv4Addr::new(8, 8, 8, 8),
        Ipv4Addr::new(9, 255, 255, 255),
        Ipv4Addr::new(10, 0, 0, 0),
        Ipv4Addr::new(10, 0, 0, 1),
        Ipv4Addr::new(10, 255, 255, 255),
        Ipv4Addr::new(11, 0, 0, 1),
        Ipv4Addr::new(93, 184, 216, 34),
        Ipv4Addr::new(100, 63, 255, 255),
        Ipv4Addr::new(100, 64, 0, 0),
        Ipv4Addr::new(100, 127, 255, 255),
        Ipv4Addr::new(100, 128, 0, 1),
        Ipv4Addr::new(126, 255, 255, 255),
        Ipv4Addr::new(127, 0, 0, 1),
        Ipv4Addr::new(127, 255, 255, 254),
        Ipv4Addr::new(128, 0, 0, 1),
        Ipv4Addr::new(169, 253, 255, 255),
        Ipv4Addr::new(169, 254, 0, 1),
        Ipv4Addr::new(169, 254, 169, 254), // AWS/GCP/Azure IMDS metadata
        Ipv4Addr::new(169, 255, 0, 1),
        Ipv4Addr::new(172, 15, 255, 255),
        Ipv4Addr::new(172, 16, 0, 1),
        Ipv4Addr::new(172, 31, 255, 254),
        Ipv4Addr::new(172, 32, 0, 1),
        Ipv4Addr::new(192, 0, 0, 1),
        Ipv4Addr::new(192, 0, 2, 1),
        Ipv4Addr::new(192, 88, 99, 1),
        Ipv4Addr::new(192, 167, 255, 255),
        Ipv4Addr::new(192, 168, 0, 1),
        Ipv4Addr::new(192, 168, 255, 254),
        Ipv4Addr::new(192, 169, 0, 1),
        Ipv4Addr::new(198, 18, 0, 1),
        Ipv4Addr::new(198, 19, 255, 255),
        Ipv4Addr::new(198, 20, 0, 1),
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(203, 0, 113, 1),
        Ipv4Addr::new(223, 255, 255, 255),
        Ipv4Addr::new(224, 0, 0, 1),
        Ipv4Addr::new(239, 255, 255, 255),
        Ipv4Addr::new(240, 0, 0, 1),
        Ipv4Addr::new(255, 255, 255, 255),
    ];

    for &v4 in v4_boundaries {
        // Direct IPv4 check.
        let allowed = policy.is_allowed(IpAddr::V4(v4));
        commands.push(fmt_policy_cmd(IpAddr::V4(v4)));
        rust_outputs.push(if allowed { "1" } else { "0" }.to_owned());

        // Same IPv4 embedded via IPv4-mapped (::ffff:0:0/96), NAT64 (64:ff9b::/96), and 6to4 (2002::/16).
        for v6 in [
            ipv4_mapped(v4),
            nat64_well_known(v4),
            six_to_four(v4, rng.next_u64()),
        ] {
            let emb_allowed = policy.is_allowed(IpAddr::V6(v6));
            assert_eq!(
                emb_allowed, allowed,
                "embedded IPv6 {v6} must match direct IPv4 {v4} policy"
            );
            commands.push(fmt_policy_cmd(IpAddr::V6(v6)));
            rust_outputs.push(if emb_allowed { "1" } else { "0" }.to_owned());

            let rust_emb = match embedded_ipv4(IpAddr::V6(v6)) {
                Some(e) => format!("some {}", u32::from(e)),
                None => "none".to_owned(),
            };
            commands.push(format!("turn-security-embedded {}", u128::from(v6)));
            rust_outputs.push(rust_emb);
        }
    }

    // 2. Direct IPv6 special ranges and public global unicast IPv6 addresses.
    let v6_boundaries: &[&str] = &[
        "::",
        "::1",
        "::ffff:0:0",
        "64:ff9b:1::1",
        "100::1",
        "2001::1",
        "2001:db8::1",
        "2001:4860:4860::8888",
        "2606:4700:4700::1111",
        "2a00:1450:4001:800::200e",
        "3fff::1",
        "fc00::1",
        "fd12:3456:789a::1",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    ];
    for s in v6_boundaries {
        let v6: Ipv6Addr = s.parse().unwrap();
        let allowed = policy.is_allowed(IpAddr::V6(v6));
        commands.push(fmt_policy_cmd(IpAddr::V6(v6)));
        rust_outputs.push(if allowed { "1" } else { "0" }.to_owned());

        let rust_emb = match embedded_ipv4(IpAddr::V6(v6)) {
            Some(e) => format!("some {}", u32::from(e)),
            None => "none".to_owned(),
        };
        commands.push(format!("turn-security-embedded {}", u128::from(v6)));
        rust_outputs.push(rust_emb);
    }

    // 3. 2,000 randomized IPv4, IPv6, IPv4-mapped, NAT64, and 6to4 addresses.
    for i in 0..2_000 {
        let ip = match i % 5 {
            0 => IpAddr::V4(Ipv4Addr::from(rng.next_u32())),
            1 => IpAddr::V6(Ipv6Addr::from(rng.next_u128())),
            2 => IpAddr::V6(ipv4_mapped(Ipv4Addr::from(rng.next_u32()))),
            3 => IpAddr::V6(nat64_well_known(Ipv4Addr::from(rng.next_u32()))),
            _ => IpAddr::V6(six_to_four(Ipv4Addr::from(rng.next_u32()), rng.next_u64())),
        };
        let allowed = policy.is_allowed(ip);
        commands.push(fmt_policy_cmd(ip));
        rust_outputs.push(if allowed { "1" } else { "0" }.to_owned());

        if let IpAddr::V6(v6) = ip {
            let rust_emb = match embedded_ipv4(IpAddr::V6(v6)) {
                Some(e) => format!("some {}", u32::from(e)),
                None => "none".to_owned(),
            };
            commands.push(format!("turn-security-embedded {}", u128::from(v6)));
            rust_outputs.push(rust_emb);
        }
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (cmd, (r, l)) in commands
        .iter()
        .zip(rust_outputs.iter().zip(oracle_outputs.iter()))
    {
        assert_eq!(r, l, "turn-security policy/embedded mismatch for `{cmd}`");
    }

    eprintln!(
        "lean_oracle_turn_peer_policy_ssrf_and_embeddings: {} queries matched in {:.2?}",
        commands.len(),
        started.elapsed()
    );
}

fn provider() -> Arc<dyn RTCCryptoProvider> {
    crypto::default_provider().expect("built-in crypto provider")
}

fn build_stun_req(
    method: Method,
    tid: TransactionId,
    attrs: Vec<Box<dyn Setter>>,
    auth: Option<(&str, &str, &str, &[u8], bool)>,
) -> Vec<u8> {
    let p = provider();
    let mut setters: Vec<Box<dyn Setter + '_>> = vec![
        Box::new(MessageType::new(method, CLASS_REQUEST)),
        Box::new(tid),
    ];
    setters.extend(attrs);
    if let Some((username, realm, nonce, key, sha256)) = auth {
        setters.push(Box::new(TextAttribute::new(ATTR_USERNAME, username.into())));
        setters.push(Box::new(TextAttribute::new(ATTR_REALM, realm.into())));
        setters.push(Box::new(TextAttribute::new(ATTR_NONCE, nonce.into())));
        if sha256 {
            setters.push(Box::new(MessageIntegritySha256::new_raw(
                key.to_vec(),
                p.crypto(),
            )));
        } else {
            setters.push(Box::new(MessageIntegrity::new_raw_integrity_with_provider(
                key.to_vec(),
                p.crypto(),
            )));
        }
    }
    setters.push(Box::new(FINGERPRINT));
    let mut m = Message::new();
    m.build(&setters).unwrap();
    m.raw
}

fn decode_msg(data: &[u8]) -> Message {
    let mut m = Message::new();
    m.unmarshal_binary(data).expect("decode server response");
    m
}

fn error_code(m: &Message) -> Option<u16> {
    let mut ec = ErrorCodeAttribute::default();
    ec.get_from(m).ok().map(|()| ec.code.0)
}

fn extract_nonce(m: &Message) -> String {
    let mut n = TextAttribute::new(ATTR_NONCE, String::new());
    n.get_from(m).expect("nonce attribute");
    n.text
}

fn drain_outputs(server: &mut Server) -> Vec<Output> {
    std::iter::from_fn(|| server.poll_output()).collect()
}

fn client_packets(outputs: &[Output], tuple: FiveTuple) -> Vec<Vec<u8>> {
    outputs
        .iter()
        .filter_map(|o| match o {
            Output::ToClient { tuple: t, data } if *t == tuple => Some(data.clone()),
            _ => None,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn sign_and_exchange(
    server: &mut Server,
    now: Instant,
    tuple: FiveTuple,
    user: &str,
    realm: &str,
    key: &[u8],
    nonce: &mut String,
    method: Method,
    make_attrs: impl Fn() -> Vec<Box<dyn Setter>>,
) -> (Message, Vec<Output>) {
    if nonce.is_empty() {
        let unauth = build_stun_req(method, TransactionId::new(), make_attrs(), None);
        server.handle_client(now, tuple, &unauth);
        let outs = drain_outputs(server);
        let sent = client_packets(&outs, tuple);
        assert_eq!(sent.len(), 1);
        let resp = decode_msg(&sent[0]);
        assert_eq!(error_code(&resp), Some(401));
        *nonce = extract_nonce(&resp);
    }
    let req = build_stun_req(
        method,
        TransactionId::new(),
        make_attrs(),
        Some((user, realm, nonce, key, false)),
    );
    server.handle_client(now, tuple, &req);
    let outs = drain_outputs(server);
    let sent = client_packets(&outs, tuple);
    assert_eq!(sent.len(), 1);
    (decode_msg(&sent[0]), outs)
}

#[test]
fn lean_oracle_turn_server_drain_and_ipv6_slash64_rate_limit() {
    let Some(oracle) = find_oracle() else {
        eprintln!(
            "skipping lean_oracle_turn_server_drain_and_ipv6_slash64_rate_limit (rtci-oracle not built)"
        );
        return;
    };

    let started = Instant::now();
    let realm = "oracle.example";
    let user = "alice";
    let password = "secret";
    let key = long_term_key(
        PASSWORD_ALGORITHM_MD5,
        user,
        realm,
        password,
        provider().crypto(),
    )
    .unwrap();
    let listener: SocketAddr = "198.51.100.100:3478".parse().unwrap();
    let relayed_v4: SocketAddr = "198.51.100.100:49152".parse().unwrap();
    let unix_start = UNIX_EPOCH + Duration::from_secs(1_800_000_000);

    let mut commands = Vec::new();
    let mut rust_outputs = Vec::new();

    // Part A: Real Server allocation + SSRF peer denial + ChannelData relay + set_draining(true)
    // cross-checked step-by-step against `turn-security-server`.
    {
        let start = Instant::now();
        let cfg = ServerConfig {
            realm: realm.to_owned(),
            credentials: Credentials::new().with_user(user, password),
            own_addresses: vec![listener],
            peer_policy: PeerPolicy::new(),
            ..Default::default()
        };
        let mut server = Server::new(cfg, provider(), start, unix_start).unwrap();
        let now = start;

        let client_a = FiveTuple {
            client: "198.51.100.10:40000".parse().unwrap(),
            server: listener,
            protocol: TransportProtocol::UDP,
        };
        let client_b = FiveTuple {
            client: "198.51.100.20:40001".parse().unwrap(),
            server: listener,
            protocol: TransportProtocol::UDP,
        };
        let mut nonce_a;
        let mut nonce_b = String::new();

        let public_peer: SocketAddr = "8.8.8.8:5000".parse().unwrap();
        let ssrf_imds: SocketAddr = "169.254.169.254:80".parse().unwrap();
        let ssrf_mapped: SocketAddr = "[::ffff:127.0.0.1]:80".parse().unwrap();

        let mut ops = Vec::new();
        let mut rust_steps = Vec::new();

        // 1. Client A allocates (TTL 600s = 600_000ms): fetch 401 nonce, send signed Allocate,
        //    complete async OpenRelay via relay_opened, and verify 200 Allocate Success.
        {
            let unauth = build_stun_req(
                METHOD_ALLOCATE,
                TransactionId::new(),
                vec![Box::new(RequestedTransport {
                    protocol: PROTO_UDP,
                })],
                None,
            );
            server.handle_client(now, client_a, &unauth);
            let outs = drain_outputs(&mut server);
            let sent = client_packets(&outs, client_a);
            assert_eq!(sent.len(), 1);
            let resp = decode_msg(&sent[0]);
            assert_eq!(error_code(&resp), Some(401));
            nonce_a = extract_nonce(&resp);

            let req = build_stun_req(
                METHOD_ALLOCATE,
                TransactionId::new(),
                vec![Box::new(RequestedTransport {
                    protocol: PROTO_UDP,
                })],
                Some((user, realm, &nonce_a, &key, false)),
            );
            server.handle_client(now, client_a, &req);
            let outs = drain_outputs(&mut server);
            let relay_id = outs
                .iter()
                .find_map(|o| match o {
                    Output::OpenRelay { relay, .. } => Some(*relay),
                    _ => None,
                })
                .expect("OpenRelay output");
            server.relay_opened(now, relay_id, Some(relayed_v4));
            let opened_outs = drain_outputs(&mut server);
            let alloc_sent = client_packets(&opened_outs, client_a);
            assert_eq!(alloc_sent.len(), 1);
            assert!(error_code(&decode_msg(&alloc_sent[0])).is_none());
        }
        assert_eq!(server.allocation_count(), 1);
        ops.push("alloc:0:1:600000".to_owned());
        rust_steps.push("created".to_owned());

        // 2. Client A attempts CreatePermission to SSRF targets -> rejected (403 Forbidden for IPv4
        //    SSRF targets; 403 or 443 Peer Address Family Mismatch for IPv4-mapped IPv6 on v4 alloc).
        for (bad_peer, expect_403) in [(ssrf_imds, true), (ssrf_mapped, false)] {
            let (resp, _) = sign_and_exchange(
                &mut server,
                now,
                client_a,
                user,
                realm,
                &key,
                &mut nonce_a,
                METHOD_CREATE_PERMISSION,
                || {
                    vec![Box::new(PeerAddress {
                        ip: bad_peer.ip(),
                        port: bad_peer.port(),
                    })]
                },
            );
            if expect_403 {
                assert_eq!(error_code(&resp), Some(403));
            } else {
                assert!(matches!(error_code(&resp), Some(403 | 443)));
            }
            let ip_tok = match bad_peer.ip() {
                IpAddr::V4(v4) => format!("v4:{}", u32::from(v4)),
                IpAddr::V6(v6) => format!("v6:{}", u128::from(v6)),
            };
            ops.push(format!("relay:0:1:{ip_tok}:64"));
            rust_steps.push("none".to_owned());
        }

        // 3. Client A binds channel 0x4000 to public peer 8.8.8.8:5000 and relays ChannelData.
        let (bind_resp, _) = sign_and_exchange(
            &mut server,
            now,
            client_a,
            user,
            realm,
            &key,
            &mut nonce_a,
            METHOD_CHANNEL_BIND,
            || {
                vec![
                    Box::new(ChannelNumber(0x4000)),
                    Box::new(PeerAddress {
                        ip: public_peer.ip(),
                        port: public_peer.port(),
                    }),
                ]
            },
        );
        assert!(error_code(&bind_resp).is_none());
        ops.push(format!(
            "bind:1:16384:v4:{}:600000",
            u32::from(Ipv4Addr::new(8, 8, 8, 8))
        ));
        rust_steps.push("ok".to_owned());

        let mut cd = ChannelData {
            number: ChannelNumber(0x4000),
            data: vec![0x42; 32],
            ..Default::default()
        };
        cd.encode().unwrap();
        server.handle_client(now, client_a, &cd.raw);
        let outs = drain_outputs(&mut server);
        let relayed_len = outs.iter().find_map(|o| match o {
            Output::ToPeer { peer, data, .. } if *peer == public_peer => Some(data.len()),
            _ => None,
        });
        assert_eq!(relayed_len, Some(32));
        ops.push(format!(
            "relay:0:1:v4:{}:32",
            u32::from(Ipv4Addr::new(8, 8, 8, 8))
        ));
        rust_steps.push("ok:32".to_owned());

        // 4. Enter draining mode (`server.set_draining(true)`).
        server.set_draining(true);
        assert!(server.is_draining());
        ops.push("drain:1".to_owned());
        rust_steps.push("ok".to_owned());

        // 5. Client B's new Allocate MUST be rejected with 503 while allocation_count stays 1.
        let (b_resp, _) = sign_and_exchange(
            &mut server,
            now,
            client_b,
            user,
            realm,
            &key,
            &mut nonce_b,
            METHOD_ALLOCATE,
            || {
                vec![Box::new(RequestedTransport {
                    protocol: PROTO_UDP,
                })]
            },
        );
        assert_eq!(error_code(&b_resp), Some(503));
        assert_eq!(server.allocation_count(), 1);
        ops.push("alloc:0:2:600000".to_owned());
        rust_steps.push("draining".to_owned());

        // 6. Client A's existing allocation can still Refresh and relay while draining.
        let (ref_resp, _) = sign_and_exchange(
            &mut server,
            now,
            client_a,
            user,
            realm,
            &key,
            &mut nonce_a,
            METHOD_REFRESH,
            || vec![Box::new(Lifetime(Duration::from_secs(900)))],
        );
        assert!(error_code(&ref_resp).is_none());
        ops.push("refresh:0:1:900000".to_owned());
        rust_steps.push("1".to_owned());

        server.handle_client(now, client_a, &cd.raw);
        let outs = drain_outputs(&mut server);
        let relayed_drain = outs.iter().find_map(|o| match o {
            Output::ToPeer { peer, data, .. } if *peer == public_peer => Some(data.len()),
            _ => None,
        });
        assert_eq!(relayed_drain, Some(32));
        ops.push(format!(
            "relay:0:1:v4:{}:32",
            u32::from(Ipv4Addr::new(8, 8, 8, 8))
        ));
        rust_steps.push("ok:32".to_owned());

        commands.push(format!("turn-security-server {}", ops.join(" ")));
        rust_outputs.push(rust_steps.join(" "));
    }

    // Part B: Real Server IPv6 /64 prefix bucketing + unauth token-bucket rate limiting
    // cross-checked against `turn-security-prefix` and `turn-security-bucket`.
    {
        let start = Instant::now();
        let burst = 4u32;
        let rate = 2u32;
        let cfg = ServerConfig {
            realm: realm.to_owned(),
            credentials: Credentials::new().with_user(user, password),
            own_addresses: vec![listener],
            peer_policy: PeerPolicy::new(),
            ..Default::default()
        };
        let mut server = Server::new(cfg, provider(), start, unix_start)
            .unwrap()
            .with_unauth_rate_limit(burst, rate);

        // Verify IPv6 /64 prefix key equivalence across distinct host IDs inside the same /64.
        let same_slash64: &[Ipv6Addr] = &[
            "2001:4860:4860:1::1".parse().unwrap(),
            "2001:4860:4860:1::2".parse().unwrap(),
            "2001:4860:4860:1::3".parse().unwrap(),
            "2001:4860:4860:1::4".parse().unwrap(),
            "2001:4860:4860:1::ffff".parse().unwrap(),
            "2001:4860:4860:1:dead:beef:cafe:1234".parse().unwrap(),
        ];
        let expected_net64 = (u128::from(same_slash64[0]) >> 64) as u64;
        for &v6 in same_slash64 {
            commands.push(format!("turn-security-prefix v6 {}", u128::from(v6)));
            rust_outputs.push(format!("v6:{expected_net64}"));
        }

        // Drive real Server with arrivals across same /64 at t=0s (6 requests -> 4 allowed, 2 dropped),
        // then t=1s (3 requests -> 2 allowed, 1 dropped), then t=3s (5 requests -> 4 allowed, 1 dropped).
        let schedule: &[(u64, usize)] = &[
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 4),
            (0, 5),
            (1, 0),
            (1, 1),
            (1, 2),
            (3, 0),
            (3, 1),
            (3, 2),
            (3, 3),
            (3, 4),
        ];
        let mut bucket_ops = Vec::with_capacity(schedule.len());
        let mut rust_sent = Vec::with_capacity(schedule.len());
        let mut max_challenge_bytes = 0usize;

        for (idx, &(sec, host_idx)) in schedule.iter().enumerate() {
            let now = start + Duration::from_secs(sec);
            let tuple = FiveTuple {
                client: SocketAddr::new(IpAddr::V6(same_slash64[host_idx]), 40_000 + idx as u16),
                server: listener,
                protocol: TransportProtocol::UDP,
            };
            let req = build_stun_req(METHOD_ALLOCATE, TransactionId::new(), vec![], None);
            server.handle_client(now, tuple, &req);
            let outs = drain_outputs(&mut server);
            let sent = client_packets(&outs, tuple);
            let bytes = sent.first().map_or(0, Vec::len);
            if bytes > max_challenge_bytes {
                max_challenge_bytes = bytes;
            }
            if bytes > 0 {
                assert_eq!(error_code(&decode_msg(&sent[0])), Some(401));
            }
            rust_sent.push(bytes);
        }
        assert!(max_challenge_bytes > 0);
        // Normalize emitted challenge sizes to `max_challenge_bytes` when allowed (since exact 401
        // challenge length is deterministic for identical method/realm/nonce format).
        for (&(sec, _), &sent) in schedule.iter().zip(rust_sent.iter()) {
            let req_sz = if sent > 0 { sent } else { max_challenge_bytes };
            bucket_ops.push(format!("{sec}:{req_sz}"));
        }
        commands.push(format!(
            "turn-security-bucket {burst} {rate} {max_challenge_bytes} 0 {}",
            bucket_ops.join(" ")
        ));
        rust_outputs.push(
            rust_sent
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        );

        // Distinct /64 prefix gets its own fresh bucket and is unaffected by the exhausted /64.
        let other_v6: Ipv6Addr = "2001:4860:4860:2::1".parse().unwrap();
        let other_tuple = FiveTuple {
            client: SocketAddr::new(IpAddr::V6(other_v6), 45_000),
            server: listener,
            protocol: TransportProtocol::UDP,
        };
        let req = build_stun_req(METHOD_ALLOCATE, TransactionId::new(), vec![], None);
        server.handle_client(start + Duration::from_secs(3), other_tuple, &req);
        let outs = drain_outputs(&mut server);
        let sent = client_packets(&outs, other_tuple);
        assert_eq!(sent.len(), 1);
        assert_eq!(error_code(&decode_msg(&sent[0])), Some(401));
        commands.push(format!("turn-security-prefix v6 {}", u128::from(other_v6)));
        rust_outputs.push(format!("v6:{}", (u128::from(other_v6) >> 64) as u64));
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (cmd, (r, l)) in commands
        .iter()
        .zip(rust_outputs.iter().zip(oracle_outputs.iter()))
    {
        assert_eq!(r, l, "turn-security drain/rate-limit mismatch for `{cmd}`");
    }

    eprintln!(
        "lean_oracle_turn_server_drain_and_ipv6_slash64_rate_limit: {} queries matched in {:.2?}",
        commands.len(),
        started.elapsed()
    );
}
