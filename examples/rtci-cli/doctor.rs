//! `rtci-cli doctor`: capability inspection + dual-STUN NAT mapping diagnostics.

use anyhow::{Context, Result};
use clap::Args;
use rtci::crypto::{CryptoAlgorithm, KeyExchangeAlgorithm, SignatureScheme};
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtci::stun::attributes::ATTR_SOFTWARE;
use rtci::stun::message::{BINDING_REQUEST, BINDING_SUCCESS, Getter, Message, TransactionId};
use rtci::stun::textattrs::TextAttribute;
use rtci::stun::xoraddr::XorMappedAddress;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// Default primary public `rtci-turn` community STUN server (US).
pub(crate) const DEFAULT_STUN_PRIMARY: &str = "turn-us.reachmy.dev:3478";
/// Default secondary public `rtci-turn` community STUN server (EU).
pub(crate) const DEFAULT_STUN_SECONDARY: &str = "turn-eu.reachmy.dev:3478";
/// Bounded per-probe UDP timeout so offline runs return promptly.
const DEFAULT_STUN_TIMEOUT_MS: u64 = 1500;

#[derive(Debug, Args)]
pub(crate) struct DoctorArgs {
    /// Primary STUN server (`host:port`) for reflexive address & RTT probing.
    #[arg(long, default_value = DEFAULT_STUN_PRIMARY)]
    pub(crate) stun: String,

    /// Secondary STUN server (`host:port`) probed from the same UDP socket to classify NAT mapping.
    #[arg(long, default_value = DEFAULT_STUN_SECONDARY)]
    pub(crate) stun2: String,

    /// Per-probe UDP timeout in milliseconds.
    #[arg(long = "timeout-ms", default_value_t = DEFAULT_STUN_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

/// NAT mapping behavior inferred from probing two STUN servers from the same local UDP socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum NatMapping {
    #[serde(rename = "Open / Direct")]
    OpenDirect,
    #[serde(rename = "Endpoint-Independent (Cone)")]
    EndpointIndependentCone,
    #[serde(rename = "Address/Port-Dependent (Symmetric)")]
    AddressPortDependentSymmetric,
    #[serde(rename = "UDP Blocked / Offline")]
    UdpBlockedOrOffline,
    #[serde(rename = "Indeterminate (Single Probe)")]
    Indeterminate,
}

impl fmt::Display for NatMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenDirect => f.write_str("Open / Direct"),
            Self::EndpointIndependentCone => f.write_str("Endpoint-Independent (Cone)"),
            Self::AddressPortDependentSymmetric => {
                f.write_str("Address/Port-Dependent (Symmetric)")
            }
            Self::UdpBlockedOrOffline => f.write_str("UDP Blocked / Offline"),
            Self::Indeterminate => f.write_str("Indeterminate (only one STUN server responded)"),
        }
    }
}

/// Pure NAT mapping classification helper.
///
/// `local_addr` is the local socket endpoint (concrete outbound IP + bound UDP port) if known.
/// `mapped1` and `mapped2` are the `XOR-MAPPED-ADDRESS` endpoints returned by two distinct STUN
/// servers queried from that same local UDP socket.
pub(crate) fn classify_nat(
    local_addr: Option<SocketAddr>,
    mapped1: Option<SocketAddr>,
    mapped2: Option<SocketAddr>,
) -> NatMapping {
    match (mapped1, mapped2) {
        (None, None) => NatMapping::UdpBlockedOrOffline,
        (Some(m1), Some(m2)) => {
            if local_addr == Some(m1) && m1 == m2 {
                NatMapping::OpenDirect
            } else if m1 == m2 {
                NatMapping::EndpointIndependentCone
            } else {
                NatMapping::AddressPortDependentSymmetric
            }
        }
        (Some(m), None) | (None, Some(m)) => {
            if local_addr == Some(m) {
                NatMapping::OpenDirect
            } else {
                NatMapping::Indeterminate
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CapabilitiesReport {
    pub(crate) rtci_version: String,
    pub(crate) dtls_1_3: bool,
    pub(crate) post_quantum_groups: Vec<String>,
    pub(crate) post_quantum_signatures: Vec<String>,
    pub(crate) crypto_backend: String,
    pub(crate) fips_mode: bool,
    pub(crate) audio_codecs: Vec<String>,
    pub(crate) video_codecs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StunProbeResult {
    pub(crate) server: String,
    pub(crate) resolved_addr: Option<String>,
    pub(crate) mapped_addr: Option<String>,
    pub(crate) rtt_ms: Option<f64>,
    pub(crate) software: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorReport {
    pub(crate) capabilities: CapabilitiesReport,
    pub(crate) local_udp_endpoint: Option<String>,
    pub(crate) stun_probes: Vec<StunProbeResult>,
    pub(crate) nat_mapping: NatMapping,
}

/// Inspects compiled `rtci` version, crypto provider, PQ support, FIPS mode, and default codecs.
pub(crate) fn inspect_capabilities() -> Result<CapabilitiesReport> {
    let provider = rtci::crypto::default_provider().context("no default crypto provider")?;
    let crypto = provider.crypto();

    let mut pq_groups = Vec::new();
    if crypto.supports(CryptoAlgorithm::KeyExchange(
        KeyExchangeAlgorithm::X25519MlKem768,
    )) {
        pq_groups.push("X25519MLKEM768".to_owned());
    }
    if crypto.supports(CryptoAlgorithm::KeyExchange(
        KeyExchangeAlgorithm::SecP384r1MlKem1024,
    )) {
        pq_groups.push("SecP384r1MLKEM1024".to_owned());
    }

    let mut pq_sigs = Vec::new();
    if crypto.supports(CryptoAlgorithm::Signature(SignatureScheme::MlDsa87)) {
        pq_sigs.push("ML-DSA-87".to_owned());
    }

    let (audio_codecs, video_codecs) = collect_default_codecs()?;

    Ok(CapabilitiesReport {
        rtci_version: env!("CARGO_PKG_VERSION").to_owned(),
        dtls_1_3: true,
        post_quantum_groups: pq_groups,
        post_quantum_signatures: pq_sigs,
        crypto_backend: provider.name().to_owned(),
        fips_mode: rtci::crypto::providers::is_fips_mode(),
        audio_codecs,
        video_codecs,
    })
}

fn collect_default_codecs() -> Result<(Vec<String>, Vec<String>)> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_default_codecs()
        .context("register default codecs")?;
    let now = Instant::now();
    let mut pc = RTCPeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .build(now)
        .context("build peer connection for codec inspection")?;

    let mut collect_kind = |kind: RtpCodecKind| -> Result<Vec<String>> {
        let tx_id = pc
            .add_transceiver_from_kind(kind, None)
            .context("add transceiver")?;
        let rx_id = pc
            .rtp_transceiver(tx_id)
            .context("transceiver missing")?
            .receiver();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        if let Some(rx_id) = rx_id
            && let Some(caps) = pc
                .rtp_receiver(rx_id)
                .and_then(|rx| rx.get_capabilities(kind))
        {
            for c in caps.codecs {
                let entry = if c.channels > 0 {
                    format!("{}/{}/{}", c.mime_type, c.clock_rate, c.channels)
                } else {
                    format!("{}/{}", c.mime_type, c.clock_rate)
                };
                if seen.insert(entry.clone()) {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    };

    let audio = collect_kind(RtpCodecKind::Audio)?;
    let video = collect_kind(RtpCodecKind::Video)?;
    Ok((audio, video))
}

/// Resolves a `host:port` target preferring IPv4 to match an IPv4 UDP probe socket.
fn resolve_ipv4_first(target: &str) -> Result<SocketAddr> {
    let mut addrs: Vec<SocketAddr> = target
        .to_socket_addrs()
        .with_context(|| format!("DNS resolution failed for `{target}`"))?
        .collect();
    if addrs.is_empty() {
        anyhow::bail!("no addresses resolved for `{target}`");
    }
    addrs.sort_by_key(|a| !a.is_ipv4());
    Ok(addrs[0])
}

/// Discovers the outbound local IP the OS routing table chooses toward `dest`, without sending any
/// packet, and pairs it with `bound_port`.
fn discover_local_endpoint(dest: SocketAddr, bound_port: u16) -> Option<SocketAddr> {
    let bind_ip = if dest.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let probe = UdpSocket::bind(bind_ip).ok()?;
    probe.connect(dest).ok()?;
    let ip: IpAddr = probe.local_addr().ok()?.ip();
    Some(SocketAddr::new(ip, bound_port))
}

/// Sends a single RFC 8489 STUN Binding Request over `socket` to `target` and waits up to `timeout`
/// for a matching `TransactionId` response.
pub(crate) fn probe_stun_udp(
    socket: &UdpSocket,
    server: &str,
    timeout: Duration,
) -> (StunProbeResult, Option<SocketAddr>, Option<SocketAddr>) {
    let resolved = match resolve_ipv4_first(server) {
        Ok(addr) => addr,
        Err(err) => {
            return (
                StunProbeResult {
                    server: server.to_owned(),
                    resolved_addr: None,
                    mapped_addr: None,
                    rtt_ms: None,
                    software: None,
                    error: Some(err.to_string()),
                },
                None,
                None,
            );
        }
    };

    let tid = TransactionId::new();
    let mut req = Message::new();
    if let Err(err) = req.build(&[Box::new(tid), Box::new(BINDING_REQUEST)]) {
        return (
            StunProbeResult {
                server: server.to_owned(),
                resolved_addr: Some(resolved.to_string()),
                mapped_addr: None,
                rtt_ms: None,
                software: None,
                error: Some(format!("failed to build STUN request: {err}")),
            },
            Some(resolved),
            None,
        );
    }

    let _ = socket.set_read_timeout(Some(timeout));
    let started = Instant::now();
    if let Err(err) = socket.send_to(&req.raw, resolved) {
        return (
            StunProbeResult {
                server: server.to_owned(),
                resolved_addr: Some(resolved.to_string()),
                mapped_addr: None,
                rtt_ms: None,
                software: None,
                error: Some(format!("UDP send failed: {err}")),
            },
            Some(resolved),
            None,
        );
    }

    let deadline = started + timeout;
    let mut buf = [0u8; 2048];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return (
                StunProbeResult {
                    server: server.to_owned(),
                    resolved_addr: Some(resolved.to_string()),
                    mapped_addr: None,
                    rtt_ms: None,
                    software: None,
                    error: Some(format!("timed out after {} ms", timeout.as_millis())),
                },
                Some(resolved),
                None,
            );
        }
        let _ = socket.set_read_timeout(Some(remaining));
        let (n, _from) = match socket.recv_from(&mut buf) {
            Ok(pair) => pair,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return (
                    StunProbeResult {
                        server: server.to_owned(),
                        resolved_addr: Some(resolved.to_string()),
                        mapped_addr: None,
                        rtt_ms: None,
                        software: None,
                        error: Some(format!("timed out after {} ms", timeout.as_millis())),
                    },
                    Some(resolved),
                    None,
                );
            }
            Err(err) => {
                return (
                    StunProbeResult {
                        server: server.to_owned(),
                        resolved_addr: Some(resolved.to_string()),
                        mapped_addr: None,
                        rtt_ms: None,
                        software: None,
                        error: Some(format!("UDP receive failed: {err}")),
                    },
                    Some(resolved),
                    None,
                );
            }
        };

        let mut resp = Message::new();
        resp.raw = buf[..n].to_vec();
        if resp.decode().is_err() || resp.transaction_id != tid || resp.typ != BINDING_SUCCESS {
            continue;
        }

        let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut xor_mapped = XorMappedAddress::default();
        if let Err(err) = xor_mapped.get_from(&resp) {
            return (
                StunProbeResult {
                    server: server.to_owned(),
                    resolved_addr: Some(resolved.to_string()),
                    mapped_addr: None,
                    rtt_ms: Some(rtt_ms),
                    software: None,
                    error: Some(format!("response missing XOR-MAPPED-ADDRESS: {err}")),
                },
                Some(resolved),
                None,
            );
        }

        let mapped = SocketAddr::new(xor_mapped.ip, xor_mapped.port);
        let software = TextAttribute::get_from_as(&resp, ATTR_SOFTWARE)
            .ok()
            .map(|t| t.text);

        return (
            StunProbeResult {
                server: server.to_owned(),
                resolved_addr: Some(resolved.to_string()),
                mapped_addr: Some(mapped.to_string()),
                rtt_ms: Some(rtt_ms),
                software,
                error: None,
            },
            Some(resolved),
            Some(mapped),
        );
    }
}

pub(crate) fn run(args: DoctorArgs) -> Result<()> {
    let capabilities = inspect_capabilities()?;
    let timeout = Duration::from_millis(args.timeout_ms.max(100));

    let socket = UdpSocket::bind("0.0.0.0:0").context("failed to bind local UDP socket")?;
    let bound_port = socket.local_addr()?.port();

    let (probe1, resolved1, mapped1) = probe_stun_udp(&socket, &args.stun, timeout);
    let (probe2, resolved2, mapped2) = probe_stun_udp(&socket, &args.stun2, timeout);

    let local_endpoint = resolved1
        .or(resolved2)
        .and_then(|dest| discover_local_endpoint(dest, bound_port));

    let nat_mapping = classify_nat(local_endpoint, mapped1, mapped2);

    let report = DoctorReport {
        capabilities,
        local_udp_endpoint: local_endpoint.map(|a| a.to_string()),
        stun_probes: vec![probe1, probe2],
        nat_mapping,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report);
    }
    Ok(())
}

fn print_human_report(report: &DoctorReport) {
    let cap = &report.capabilities;
    println!("rtci doctor");
    println!("===========");
    println!("Version:         rtci {}", cap.rtci_version);
    println!("Crypto backend:  {}", cap.crypto_backend);
    println!(
        "FIPS 140-3:      {}",
        if cap.fips_mode { "enabled" } else { "disabled" }
    );
    println!(
        "DTLS 1.3:        {}",
        if cap.dtls_1_3 { "supported" } else { "no" }
    );
    println!(
        "PQ key exchange: {}",
        if cap.post_quantum_groups.is_empty() {
            "none".to_owned()
        } else {
            cap.post_quantum_groups.join(", ")
        }
    );
    if !cap.post_quantum_signatures.is_empty() {
        println!(
            "PQ signatures:   {}",
            cap.post_quantum_signatures.join(", ")
        );
    }
    println!("Audio codecs:    {}", cap.audio_codecs.join(", "));
    println!("Video codecs:    {}", cap.video_codecs.join(", "));
    println!();
    println!("STUN & NAT Diagnostics");
    println!("----------------------");
    if let Some(local) = &report.local_udp_endpoint {
        println!("Local UDP socket: {local}");
    }
    for (idx, probe) in report.stun_probes.iter().enumerate() {
        let label = format!("STUN #{} ({})", idx + 1, probe.server);
        if let Some(mapped) = &probe.mapped_addr {
            let rtt = probe
                .rtt_ms
                .map(|ms| format!("{ms:.2} ms"))
                .unwrap_or_else(|| "n/a".to_owned());
            let sw = probe
                .software
                .as_deref()
                .map(|s| format!(" [software: {s}]"))
                .unwrap_or_default();
            println!("  {label}: mapped={mapped} rtt={rtt}{sw}");
        } else {
            let err = probe.error.as_deref().unwrap_or("no response");
            println!("  {label}: FAILED ({err})");
        }
    }
    println!("NAT mapping:     {}", report.nat_mapping);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().expect("valid socket addr")
    }

    #[test]
    fn classify_nat_direct() {
        let local = Some(sa("198.51.100.10:41234"));
        let m1 = Some(sa("198.51.100.10:41234"));
        let m2 = Some(sa("198.51.100.10:41234"));
        assert_eq!(classify_nat(local, m1, m2), NatMapping::OpenDirect);
        assert_eq!(NatMapping::OpenDirect.to_string(), "Open / Direct");
    }

    #[test]
    fn classify_nat_cone() {
        let local = Some(sa("192.168.1.25:41234"));
        let m1 = Some(sa("203.0.113.5:60001"));
        let m2 = Some(sa("203.0.113.5:60001"));
        assert_eq!(
            classify_nat(local, m1, m2),
            NatMapping::EndpointIndependentCone
        );
        assert_eq!(
            NatMapping::EndpointIndependentCone.to_string(),
            "Endpoint-Independent (Cone)"
        );
    }

    #[test]
    fn classify_nat_symmetric_port_or_ip_change() {
        let local = Some(sa("192.168.1.25:41234"));
        let m1 = Some(sa("203.0.113.5:60001"));
        let m2 = Some(sa("203.0.113.5:60002"));
        assert_eq!(
            classify_nat(local, m1, m2),
            NatMapping::AddressPortDependentSymmetric
        );
        assert_eq!(
            NatMapping::AddressPortDependentSymmetric.to_string(),
            "Address/Port-Dependent (Symmetric)"
        );

        let m3 = Some(sa("203.0.113.6:60001"));
        assert_eq!(
            classify_nat(local, m1, m3),
            NatMapping::AddressPortDependentSymmetric
        );
    }

    #[test]
    fn classify_nat_offline() {
        let local = Some(sa("192.168.1.25:41234"));
        assert_eq!(
            classify_nat(local, None, None),
            NatMapping::UdpBlockedOrOffline
        );
        assert_eq!(
            NatMapping::UdpBlockedOrOffline.to_string(),
            "UDP Blocked / Offline"
        );
    }

    #[test]
    fn classify_nat_single_probe() {
        let local = Some(sa("192.168.1.25:41234"));
        let m1 = Some(sa("203.0.113.5:60001"));
        assert_eq!(classify_nat(local, m1, None), NatMapping::Indeterminate);
        assert_eq!(
            classify_nat(Some(sa("203.0.113.5:60001")), m1, None),
            NatMapping::OpenDirect
        );
    }

    #[test]
    fn capabilities_report_has_pq_and_codecs() {
        let cap = inspect_capabilities().expect("capabilities");
        assert!(!cap.rtci_version.is_empty());
        assert!(cap.dtls_1_3);
        assert!(
            cap.post_quantum_groups
                .iter()
                .any(|g| g == "X25519MLKEM768"),
            "expected X25519MLKEM768 in {:?}",
            cap.post_quantum_groups
        );
        assert!(
            cap.post_quantum_groups
                .iter()
                .any(|g| g == "SecP384r1MLKEM1024"),
            "expected SecP384r1MLKEM1024 in {:?}",
            cap.post_quantum_groups
        );
        assert!(!cap.crypto_backend.is_empty());
        assert!(cap.audio_codecs.iter().any(|c| c.contains("opus")));
        assert!(cap.video_codecs.iter().any(|c| c.contains("VP8")));

        let json = serde_json::to_string(&cap).expect("json");
        assert!(json.contains("X25519MLKEM768"));
    }
}
