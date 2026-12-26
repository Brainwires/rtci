//! `rtci-cli sdp-inspect`: structured SDP parser and diagnostic breakdown (text + JSON).

use anyhow::{Context, Result};
use clap::Args;
use rtci::sdp::SessionDescription;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{Cursor, Read};

#[derive(Debug, Args)]
pub(crate) struct SdpInspectArgs {
    /// Path to an SDP file, or `-` to read from stdin.
    pub(crate) path: String,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct OriginInfo {
    pub(crate) username: String,
    pub(crate) session_id: String,
    pub(crate) session_version: String,
    pub(crate) network_type: String,
    pub(crate) address_type: String,
    pub(crate) unicast_address: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FingerprintInfo {
    pub(crate) algorithm: String,
    pub(crate) digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CodecInfo {
    pub(crate) payload_type: u8,
    pub(crate) name: String,
    pub(crate) clock_rate: u32,
    pub(crate) channels: u16,
    pub(crate) fmtp: Option<String>,
    pub(crate) rtcp_fb: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RidInfo {
    pub(crate) id: String,
    pub(crate) direction: String,
    pub(crate) restrictions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SrtpSdesCryptoInfo {
    pub(crate) tag: u32,
    pub(crate) suite: String,
    pub(crate) key_method: String,
    pub(crate) session_params: Vec<String>,
    pub(crate) raw: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MediaSectionReport {
    pub(crate) index: usize,
    pub(crate) mid: Option<String>,
    pub(crate) media: String,
    pub(crate) port: isize,
    pub(crate) proto: String,
    pub(crate) direction: String,
    pub(crate) codecs: Vec<CodecInfo>,
    pub(crate) ice_ufrag: Option<String>,
    pub(crate) ice_lite: bool,
    pub(crate) candidate_count: usize,
    pub(crate) candidate_types: BTreeMap<String, usize>,
    pub(crate) dtls_setup: Option<String>,
    pub(crate) fingerprints: Vec<FingerprintInfo>,
    pub(crate) simulcast_send: Vec<String>,
    pub(crate) simulcast_recv: Vec<String>,
    pub(crate) rids: Vec<RidInfo>,
    pub(crate) srtp_sdes_crypto: Vec<SrtpSdesCryptoInfo>,
    pub(crate) sctp_port: Option<u16>,
    pub(crate) max_message_size: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SdpReport {
    pub(crate) origin: OriginInfo,
    pub(crate) session_name: String,
    pub(crate) bundle_groups: Vec<Vec<String>>,
    pub(crate) ice_lite: bool,
    pub(crate) session_ice_ufrag: Option<String>,
    pub(crate) session_dtls_setup: Option<String>,
    pub(crate) session_fingerprints: Vec<FingerprintInfo>,
    pub(crate) media_sections: Vec<MediaSectionReport>,
}

fn normalize_crlf(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 64);
    for line in input.lines() {
        out.push_str(line.trim_end_matches('\r'));
        out.push_str("\r\n");
    }
    out
}

fn format_fingerprint_digest(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn parse_sdes_crypto(value: &str) -> Option<SrtpSdesCryptoInfo> {
    // RFC 4568 §9.1: a=crypto:<tag> <crypto-suite> <key-params> [<session-params>]
    let mut parts = value.split_whitespace();
    let tag: u32 = parts.next()?.parse().ok()?;
    let suite = parts.next()?.to_owned();
    let key_params = parts.next()?;
    let key_method = key_params
        .split_once(':')
        .map(|(m, _)| m)
        .unwrap_or(key_params)
        .to_owned();
    let session_params: Vec<String> = parts.map(str::to_owned).collect();
    Some(SrtpSdesCryptoInfo {
        tag,
        suite,
        key_method,
        session_params,
        raw: value.to_owned(),
    })
}

/// Parses raw SDP text using `rtci::sdp` into a structured diagnostic [`SdpReport`].
pub(crate) fn inspect_sdp(raw: &str) -> Result<SdpReport> {
    let normalized = normalize_crlf(raw);
    let mut cursor = Cursor::new(normalized.as_bytes());
    let desc = SessionDescription::unmarshal(&mut cursor).context("failed to parse SDP")?;

    let origin = OriginInfo {
        username: desc.origin.username.clone(),
        session_id: desc.origin.session_id.to_string(),
        session_version: desc.origin.session_version.to_string(),
        network_type: desc.origin.network_type.clone(),
        address_type: desc.origin.address_type.clone(),
        unicast_address: desc.origin.unicast_address.clone(),
    };

    let bundle_groups = desc
        .bundle_groups()
        .unwrap_or_default()
        .into_iter()
        .map(|g| g.mids)
        .collect();

    let ice_lite = desc.ice_lite().unwrap_or(false);
    let session_ice_ufrag = desc
        .ice_ufrag()
        .ok()
        .flatten()
        .map(|u| u.as_str().to_owned());
    let session_dtls_setup = desc.setup().ok().flatten().map(|s| s.to_string());
    let session_fingerprints: Vec<FingerprintInfo> = desc
        .fingerprints()
        .unwrap_or_default()
        .into_iter()
        .map(|fp| FingerprintInfo {
            algorithm: fp.hash_function,
            digest: format_fingerprint_digest(&fp.bytes),
        })
        .collect();
    let session_direction = desc.direction().ok().flatten().map(|d| d.to_string());

    let mut media_sections = Vec::with_capacity(desc.media_descriptions.len());
    for (index, m) in desc.media_descriptions.iter().enumerate() {
        let mid = m.mid().ok().flatten().map(|v| v.as_str().to_owned());
        let proto = m.media_name.protos.join("/");
        let direction = m
            .direction()
            .ok()
            .flatten()
            .map(|d| d.to_string())
            .or_else(|| session_direction.clone())
            .unwrap_or_else(|| "sendrecv".to_owned());

        let codec_map = m.codecs();
        let mut codecs = Vec::new();
        for fmt in &m.media_name.formats {
            if let Ok(pt) = fmt.parse::<u8>()
                && let Some(c) = codec_map.get(&pt)
            {
                codecs.push(CodecInfo {
                    payload_type: pt,
                    name: c.name.clone(),
                    clock_rate: c.clock_rate,
                    channels: c.encoding_parameters.parse::<u16>().unwrap_or(0),
                    fmtp: if c.fmtp.is_empty() {
                        None
                    } else {
                        Some(c.fmtp.clone())
                    },
                    rtcp_fb: c.rtcp_feedback.clone(),
                });
            }
        }

        let ice_ufrag = m
            .ice_ufrag()
            .ok()
            .flatten()
            .map(|u| u.as_str().to_owned())
            .or_else(|| session_ice_ufrag.clone());

        let candidates = m.candidates().unwrap_or_default();
        let mut candidate_types: BTreeMap<String, usize> = BTreeMap::new();
        for cand in &candidates {
            *candidate_types.entry(cand.typ.clone()).or_insert(0) += 1;
        }

        let dtls_setup = m
            .setup()
            .ok()
            .flatten()
            .map(|s| s.to_string())
            .or_else(|| session_dtls_setup.clone());

        let media_fps: Vec<FingerprintInfo> = m
            .fingerprints()
            .unwrap_or_default()
            .into_iter()
            .map(|fp| FingerprintInfo {
                algorithm: fp.hash_function,
                digest: format_fingerprint_digest(&fp.bytes),
            })
            .collect();
        let fingerprints = if media_fps.is_empty() {
            session_fingerprints.clone()
        } else {
            media_fps
        };

        let mut simulcast_send = Vec::new();
        let mut simulcast_recv = Vec::new();
        if let Ok(Some(sim)) = m.simulcast() {
            for group in &sim.send {
                let ids: Vec<String> = group.iter().map(|id| id.to_string()).collect();
                simulcast_send.push(ids.join(","));
            }
            for group in &sim.recv {
                let ids: Vec<String> = group.iter().map(|id| id.to_string()).collect();
                simulcast_recv.push(ids.join(","));
            }
        }

        let rids: Vec<RidInfo> = m
            .rids()
            .unwrap_or_default()
            .into_iter()
            .map(|r| RidInfo {
                id: r.id,
                direction: r.direction.to_string(),
                restrictions: r
                    .restrictions
                    .into_iter()
                    .map(|(k, v)| match v {
                        Some(val) => format!("{k}={val}"),
                        None => k,
                    })
                    .collect(),
            })
            .collect();

        let srtp_sdes_crypto: Vec<SrtpSdesCryptoInfo> = m
            .attributes
            .iter()
            .filter_map(|a| {
                let (k, Some(v)) = a.parts() else {
                    return None;
                };
                if k == "crypto" {
                    parse_sdes_crypto(v)
                } else {
                    None
                }
            })
            .collect();

        let sctp_port = m.sctp_port().ok().flatten().map(|p| p.0);
        let max_message_size = m.max_message_size().ok().flatten().map(|s| s.0);

        media_sections.push(MediaSectionReport {
            index,
            mid,
            media: m.media_name.media.clone(),
            port: m.media_name.port.value,
            proto,
            direction,
            codecs,
            ice_ufrag,
            ice_lite,
            candidate_count: candidates.len(),
            candidate_types,
            dtls_setup,
            fingerprints,
            simulcast_send,
            simulcast_recv,
            rids,
            srtp_sdes_crypto,
            sctp_port,
            max_message_size,
        });
    }

    Ok(SdpReport {
        origin,
        session_name: desc.session_name,
        bundle_groups,
        ice_lite,
        session_ice_ufrag,
        session_dtls_setup,
        session_fingerprints,
        media_sections,
    })
}

pub(crate) fn format_human_report(report: &SdpReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "SDP Inspection");
    let _ = writeln!(out, "==============");
    let _ = writeln!(
        out,
        "Origin:  {} {} {} {} {} {}",
        report.origin.username,
        report.origin.session_id,
        report.origin.session_version,
        report.origin.network_type,
        report.origin.address_type,
        report.origin.unicast_address
    );
    let _ = writeln!(out, "Title:   {}", report.session_name);
    if !report.bundle_groups.is_empty() {
        let bundles: Vec<String> = report.bundle_groups.iter().map(|g| g.join(" ")).collect();
        let _ = writeln!(out, "BUNDLE:  {}", bundles.join(" | "));
    }
    let _ = writeln!(
        out,
        "ICE:     ice-lite={}{}",
        report.ice_lite,
        report
            .session_ice_ufrag
            .as_deref()
            .map(|u| format!(" session-ufrag={u}"))
            .unwrap_or_default()
    );
    let _ = writeln!(out, "Media sections: {}", report.media_sections.len());

    for m in &report.media_sections {
        let _ = writeln!(out);
        let mid_label = m.mid.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "[m={} #{}, mid={}] port={} proto={} dir={}",
            m.media, m.index, mid_label, m.port, m.proto, m.direction
        );
        if let Some(port) = m.sctp_port {
            let max_msg = m
                .max_message_size
                .map(|s| format!(" max-message-size={s}"))
                .unwrap_or_default();
            let _ = writeln!(out, "  SCTP:   port={port}{max_msg}");
        }
        if !m.codecs.is_empty() {
            let _ = writeln!(out, "  Codecs ({}):", m.codecs.len());
            for c in &m.codecs {
                let ch = if c.channels > 0 {
                    format!("/{}", c.channels)
                } else {
                    String::new()
                };
                let fmtp = c
                    .fmtp
                    .as_deref()
                    .map(|f| format!(" fmtp=\"{f}\""))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "    PT {:>3}: {}/{}{}{}",
                    c.payload_type, c.name, c.clock_rate, ch, fmtp
                );
            }
        }
        let cand_summary = if m.candidate_types.is_empty() {
            "none".to_owned()
        } else {
            m.candidate_types
                .iter()
                .map(|(ty, n)| format!("{ty}={n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "  ICE:    ufrag={} ice-lite={} candidates={} ({})",
            m.ice_ufrag.as_deref().unwrap_or("-"),
            m.ice_lite,
            m.candidate_count,
            cand_summary
        );
        let fp_summary = if m.fingerprints.is_empty() {
            "none".to_owned()
        } else {
            m.fingerprints
                .iter()
                .map(|fp| fp.algorithm.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "  DTLS:   setup={} fingerprint={}",
            m.dtls_setup.as_deref().unwrap_or("-"),
            fp_summary
        );
        if !m.simulcast_send.is_empty() || !m.simulcast_recv.is_empty() || !m.rids.is_empty() {
            let _ = writeln!(
                out,
                "  Simulcast: send=[{}] recv=[{}]",
                m.simulcast_send.join(";"),
                m.simulcast_recv.join(";")
            );
            for rid in &m.rids {
                let restr = if rid.restrictions.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", rid.restrictions.join("; "))
                };
                let _ = writeln!(out, "    rid: {} {}{}", rid.id, rid.direction, restr);
            }
        }
        if !m.srtp_sdes_crypto.is_empty() {
            let _ = writeln!(out, "  SRTP-SDES a=crypto ({}):", m.srtp_sdes_crypto.len());
            for c in &m.srtp_sdes_crypto {
                let params = if c.session_params.is_empty() {
                    String::new()
                } else {
                    format!(" {}", c.session_params.join(" "))
                };
                let _ = writeln!(
                    out,
                    "    tag={} suite={} method={}{}",
                    c.tag, c.suite, c.key_method, params
                );
            }
        }
    }

    out
}

pub(crate) fn run(args: SdpInspectArgs) -> Result<()> {
    let raw = if args.path == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read SDP from stdin")?;
        buf
    } else {
        std::fs::read_to_string(&args.path)
            .with_context(|| format!("failed to read SDP file `{}`", args.path))?
    };

    let report = inspect_sdp(&raw)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_human_report(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SDP: &str = "\
v=0
o=rtci 4611731400430051336 2 IN IP4 127.0.0.1
s=rtci-demo-call
t=0 0
a=group:BUNDLE 0 1 2
a=ice-lite
a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF
m=audio 9 UDP/TLS/RTP/SAVPF 111
c=IN IP4 0.0.0.0
a=mid:0
a=sendrecv
a=ice-ufrag:audufrag
a=ice-pwd:audiopassword1234567890ab
a=setup:actpass
a=rtpmap:111 opus/48000/2
a=fmtp:111 minptime=10;useinbandfec=1
a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:WVNfX19zZW1jdGwgKCkgewkyMjA7fQp9CnVubGVz
a=candidate:1 1 udp 2130706431 192.0.2.10 50000 typ host
a=candidate:2 1 udp 1694498815 198.51.100.20 60000 typ srflx raddr 192.0.2.10 rport 50000
m=video 9 UDP/TLS/RTP/SAVPF 96
c=IN IP4 0.0.0.0
a=mid:1
a=sendonly
a=ice-ufrag:vidufra1
a=ice-pwd:videopassword1234567890ab
a=setup:active
a=rtpmap:96 VP8/90000
a=rtcp-fb:96 nack pli
a=rid:lo send max-width=320;max-height=180
a=rid:hi send max-width=1280;max-height=720
a=simulcast:send lo;hi
a=candidate:3 1 udp 16777215 203.0.113.5 3478 typ relay raddr 198.51.100.20 rport 60000
m=application 9 UDP/DTLS/SCTP webrtc-datachannel
c=IN IP4 0.0.0.0
a=mid:2
a=ice-ufrag:dcufrag1
a=ice-pwd:datachannelpwd1234567890a
a=setup:actpass
a=sctp-port:5000
a=max-message-size:262144
";

    #[test]
    fn sdp_inspect_parses_simulcast_sdes_ice_dtls_and_json() {
        let report = inspect_sdp(SAMPLE_SDP).expect("sample SDP parses");
        assert_eq!(report.origin.username, "rtci");
        assert_eq!(report.session_name, "rtci-demo-call");
        assert_eq!(report.bundle_groups, vec![vec!["0", "1", "2"]]);
        assert!(report.ice_lite);
        assert_eq!(report.media_sections.len(), 3);

        // Audio section: Opus + fmtp + SRTP-SDES a=crypto + host & srflx candidates
        let audio = &report.media_sections[0];
        assert_eq!(audio.media, "audio");
        assert_eq!(audio.mid.as_deref(), Some("0"));
        assert_eq!(audio.direction, "sendrecv");
        assert_eq!(audio.ice_ufrag.as_deref(), Some("audufrag"));
        assert_eq!(audio.dtls_setup.as_deref(), Some("actpass"));
        assert_eq!(audio.fingerprints[0].algorithm, "sha-256");
        assert_eq!(audio.candidate_count, 2);
        assert_eq!(audio.candidate_types.get("host"), Some(&1));
        assert_eq!(audio.candidate_types.get("srflx"), Some(&1));
        assert_eq!(audio.codecs.len(), 1);
        assert_eq!(audio.codecs[0].payload_type, 111);
        assert_eq!(audio.codecs[0].name, "opus");
        assert_eq!(
            audio.codecs[0].fmtp.as_deref(),
            Some("minptime=10;useinbandfec=1")
        );
        assert_eq!(audio.srtp_sdes_crypto.len(), 1);
        assert_eq!(audio.srtp_sdes_crypto[0].tag, 1);
        assert_eq!(audio.srtp_sdes_crypto[0].suite, "AES_CM_128_HMAC_SHA1_80");
        assert_eq!(audio.srtp_sdes_crypto[0].key_method, "inline");

        // Video section: VP8 + simulcast RIDs + relay candidate
        let video = &report.media_sections[1];
        assert_eq!(video.media, "video");
        assert_eq!(video.direction, "sendonly");
        assert_eq!(video.simulcast_send, vec!["lo", "hi"]);
        assert_eq!(video.rids.len(), 2);
        assert_eq!(video.rids[0].id, "lo");
        assert_eq!(video.rids[1].id, "hi");
        assert_eq!(video.candidate_types.get("relay"), Some(&1));

        // Application section: SCTP data channel
        let app = &report.media_sections[2];
        assert_eq!(app.media, "application");
        assert_eq!(app.sctp_port, Some(5000));
        assert_eq!(app.max_message_size, Some(262_144));

        // Text and JSON representations
        let text = format_human_report(&report);
        assert!(text.contains("BUNDLE:  0 1 2"));
        assert!(text.contains("AES_CM_128_HMAC_SHA1_80"));
        assert!(text.contains("Simulcast: send=[lo;hi]"));
        assert!(text.contains("PT 111: opus/48000/2"));

        let json = serde_json::to_string_pretty(&report).expect("serialize JSON");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed["session_name"], "rtci-demo-call");
        assert_eq!(
            parsed["media_sections"][0]["srtp_sdes_crypto"][0]["suite"],
            "AES_CM_128_HMAC_SHA1_80"
        );
        assert_eq!(parsed["media_sections"][1]["rids"][1]["id"], "hi");
    }
}
