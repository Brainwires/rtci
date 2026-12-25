//! `rtci-cli bench`: deterministic in-process `rtci` DTLS 1.3 + `X25519MLKEM768` + SCTP DataChannel
//! loopback benchmark measuring handshake steps, message RTT (p50/p99), and bulk throughput (MB/s).

use anyhow::{Context, Result, bail};
use bytes::BytesMut;
use clap::Args;
use rtci::data_channel::RTCDataChannelId;
use rtci::peer_connection::configuration::RTCConfigurationBuilder;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCDtlsRole, RTCIceCandidate,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::sansio::Protocol;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtci::statistics::StatsSelector;
use serde::Serialize;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Default total bulk payload bytes transferred (4 MiB).
pub(crate) const DEFAULT_BENCH_BYTES: usize = 4 * 1024 * 1024;
/// Default DataChannel chunk size in bytes (16 KiB).
pub(crate) const DEFAULT_MSG_SIZE: usize = 16 * 1024;
/// Default number of ping-pong messages sampled for p50/p99 RTT.
const DEFAULT_RTT_SAMPLES: usize = 100;
/// Virtual clock step per sans-I/O round.
const VIRTUAL_STEP: Duration = Duration::from_micros(20);
/// High-water mark on SCTP send queue before pumping the peer.
const BUFFERED_HIGH_WATER: u64 = 256 * 1024;

#[derive(Debug, Args)]
pub(crate) struct BenchArgs {
    /// Total bulk payload bytes to transfer across the loopback DataChannel.
    #[arg(long, default_value_t = DEFAULT_BENCH_BYTES)]
    pub(crate) bytes: usize,

    /// Payload size per bulk DataChannel message in bytes.
    #[arg(long = "msg-size", default_value_t = DEFAULT_MSG_SIZE)]
    pub(crate) msg_size: usize,

    /// Number of ping-pong messages measured for RTT p50/p99.
    #[arg(long = "rtt-samples", default_value_t = DEFAULT_RTT_SAMPLES)]
    pub(crate) rtt_samples: usize,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BenchReport {
    pub(crate) dtls_version: String,
    pub(crate) dtls_group: String,
    pub(crate) dtls_cipher: String,
    pub(crate) handshake_steps: usize,
    pub(crate) handshake_datagrams: usize,
    pub(crate) handshake_ms: f64,
    pub(crate) rtt_samples: usize,
    pub(crate) rtt_p50_us: f64,
    pub(crate) rtt_p99_us: f64,
    pub(crate) bulk_bytes: usize,
    pub(crate) msg_size: usize,
    pub(crate) bulk_messages: usize,
    pub(crate) bulk_elapsed_ms: f64,
    pub(crate) throughput_mb_s: f64,
}

struct LoopbackEnd {
    pc: RTCPeerConnection,
    inbox: Vec<TaggedBytesMut>,
    connected: bool,
    open_dc: Option<RTCDataChannelId>,
    received_messages: Vec<BytesMut>,
    received_bytes: usize,
}

impl LoopbackEnd {
    fn new(addr: &str, role: RTCDtlsRole, now: Instant) -> Result<Self> {
        let settings = SettingEngineBuilder::new()
            .dtls(|s| {
                s.with_answering_role(role)
                    .with_require_post_quantum_key_exchange(true)
            })
            .build();
        let mut pc = RTCPeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_setting_engine(settings)
            .build(now)
            .context("build peer connection")?;

        let addr: SocketAddr = addr.parse().context("parse loopback addr")?;
        let host = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: addr.ip().to_string(),
                port: addr.port(),
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()
        .context("create host candidate")?;
        let init = RTCIceCandidate::from(&host)
            .to_json()
            .context("serialize host candidate")?;
        pc.add_local_candidate(init)
            .context("add local host candidate")?;

        Ok(Self {
            pc,
            inbox: Vec::new(),
            connected: false,
            open_dc: None,
            received_messages: Vec::new(),
            received_bytes: 0,
        })
    }

    fn turn(&mut self, now: Instant, capture_messages: bool) -> Result<Vec<TaggedBytesMut>> {
        for dgram in self.inbox.drain(..) {
            self.pc.handle_read(dgram).context("handle_read")?;
        }
        if self.pc.poll_timeout().is_some_and(|t| t <= now) {
            self.pc.handle_timeout(now).context("handle_timeout")?;
        }
        while let Some(event) = self.pc.poll_event() {
            match event {
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Connected,
                ) => self.connected = true,
                RTCPeerConnectionEvent::OnDataChannel(
                    RTCDataChannelEvent::OnOpen(id) | RTCDataChannelEvent::OnDataChannel(id),
                ) => self.open_dc = Some(id),
                _ => {}
            }
        }
        while let Some(read) = self.pc.poll_read() {
            if let RTCMessage::DataChannelMessage(_, msg) = read.message {
                self.received_bytes += msg.data.len();
                if capture_messages {
                    self.received_messages.push(msg.data);
                }
            }
        }
        let mut out = Vec::new();
        while let Some(dgram) = self.pc.poll_write() {
            out.push(dgram);
        }
        Ok(out)
    }

    fn deliver(&mut self, datagrams: Vec<TaggedBytesMut>, now: Instant) {
        for dgram in datagrams {
            self.inbox.push(TaggedBytesMut {
                now,
                transport: TransportContext {
                    local_addr: dgram.transport.peer_addr,
                    peer_addr: dgram.transport.local_addr,
                    ecn: None,
                    transport_protocol: TransportProtocol::UDP,
                },
                message: dgram.message,
            });
        }
    }
}

struct LoopbackPair {
    a: LoopbackEnd,
    b: LoopbackEnd,
    now: Instant,
    steps: usize,
    datagrams: usize,
}

impl LoopbackPair {
    fn new() -> Result<Self> {
        let now = Instant::now();
        let mut a = LoopbackEnd::new("127.0.0.1:50010", RTCDtlsRole::Server, now)?;
        let b = LoopbackEnd::new("127.0.0.1:50011", RTCDtlsRole::Client, now)?;
        let _dc =
            a.pc.create_data_channel("bench", None)
                .context("create_data_channel")?;
        Ok(Self {
            a,
            b,
            now,
            steps: 0,
            datagrams: 0,
        })
    }

    fn negotiate(&mut self) -> Result<()> {
        let offer = self.a.pc.create_offer(None).context("create_offer")?;
        self.a
            .pc
            .set_local_description(self.now, offer.clone())
            .context("a.set_local_description")?;
        self.b
            .pc
            .set_remote_description(self.now, offer)
            .context("b.set_remote_description")?;
        let answer = self.b.pc.create_answer(None).context("create_answer")?;
        self.b
            .pc
            .set_local_description(self.now, answer.clone())
            .context("b.set_local_description")?;
        self.a
            .pc
            .set_remote_description(self.now, answer)
            .context("a.set_remote_description")?;
        Ok(())
    }

    fn round(&mut self, capture_messages: bool) -> Result<()> {
        self.steps += 1;
        let from_a = self.a.turn(self.now, capture_messages)?;
        self.datagrams += from_a.len();
        self.b.deliver(from_a, self.now);
        let from_b = self.b.turn(self.now, capture_messages)?;
        self.datagrams += from_b.len();
        self.a.deliver(from_b, self.now);
        Ok(())
    }

    fn advance_when_idle(&mut self) {
        if self.a.inbox.is_empty() && self.b.inbox.is_empty() {
            let next = [self.a.pc.poll_timeout(), self.b.pc.poll_timeout()]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(self.now + Duration::from_millis(5));
            self.now = self.now.max(next);
        }
    }

    fn run_until(
        &mut self,
        capture_messages: bool,
        done: impl Fn(&LoopbackPair) -> bool,
    ) -> Result<()> {
        let deadline = self.now + Duration::from_secs(60);
        while !done(self) {
            if self.now >= deadline {
                bail!("loopback benchmark timed out waiting for condition");
            }
            self.round(capture_messages)?;
            if !done(self) {
                self.advance_when_idle();
            }
        }
        Ok(())
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn format_tls_version(raw: &str) -> String {
    match raw {
        "FEFC" => "DTLS 1.3 (FEFC)".to_owned(),
        "FEFD" => "DTLS 1.2 (FEFD)".to_owned(),
        "" => "unknown".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn run_bench(bytes: usize, msg_size: usize, rtt_samples: usize) -> Result<BenchReport> {
    if msg_size == 0 {
        bail!("--msg-size must be > 0");
    }
    if bytes == 0 {
        bail!("--bytes must be > 0");
    }

    let hs_wall_start = Instant::now();
    let mut pair = LoopbackPair::new()?;
    pair.negotiate()?;
    pair.run_until(false, |p| {
        p.a.connected && p.b.connected && p.a.open_dc.is_some() && p.b.open_dc.is_some()
    })?;
    let handshake_ms = hs_wall_start.elapsed().as_secs_f64() * 1000.0;
    let handshake_steps = pair.steps;
    let handshake_datagrams = pair.datagrams;

    let a_dc = pair.a.open_dc.context("offerer data channel missing")?;
    let b_dc = pair.b.open_dc.context("answerer data channel missing")?;

    // Inspect negotiated DTLS version, cipher suite, and post-quantum group via RTCStatsReport.
    let stats = pair.a.pc.get_stats(pair.now, StatsSelector::None);
    let mut dtls_version = String::from("unknown");
    let mut dtls_cipher = String::from("unknown");
    let mut dtls_group = String::from("unknown");
    if let Some(t) = stats.transport() {
        if !t.tls_version.is_empty() {
            dtls_version = format_tls_version(&t.tls_version);
        }
        if !t.dtls_cipher.is_empty() {
            dtls_cipher = t.dtls_cipher.clone();
        }
        if let Some(group) = stats.tls_group(&t.stats.id) {
            dtls_group = group.to_owned();
        }
    }

    // Phase 1: Ping-pong DataChannel RTT sampling (p50 / p99 in microseconds).
    let samples = rtt_samples.max(1);
    let mut rtt_us_samples = Vec::with_capacity(samples);
    let ping_payload = BytesMut::from(&[0x5Au8; 64][..]);
    for _ in 0..samples {
        pair.a.received_messages.clear();
        pair.b.received_messages.clear();
        let wall_start = Instant::now();

        pair.now += VIRTUAL_STEP;
        pair.a
            .pc
            .data_channel(a_dc)
            .context("offerer dc")?
            .send(pair.now, ping_payload.clone())
            .context("send ping")?;

        // Drive until answerer receives ping.
        pair.run_until(true, |p| !p.b.received_messages.is_empty())?;
        let echoed = pair.b.received_messages.pop().unwrap();

        pair.now += VIRTUAL_STEP;
        pair.b
            .pc
            .data_channel(b_dc)
            .context("answerer dc")?
            .send(pair.now, echoed)
            .context("send pong")?;

        // Drive until offerer receives pong.
        pair.run_until(true, |p| !p.a.received_messages.is_empty())?;
        rtt_us_samples.push(wall_start.elapsed().as_secs_f64() * 1_000_000.0);
    }
    rtt_us_samples.sort_by(|a, b| a.total_cmp(b));
    let rtt_p50_us = percentile(&rtt_us_samples, 0.50);
    let rtt_p99_us = percentile(&rtt_us_samples, 0.99);

    // Phase 2: Bulk DataChannel throughput transfer.
    pair.b.received_bytes = 0;
    pair.a.received_messages.clear();
    pair.b.received_messages.clear();

    let chunk_template = vec![0xA5u8; msg_size];
    let mut remaining = bytes;
    let mut bulk_messages = 0usize;
    let bulk_wall_start = Instant::now();

    while remaining > 0 {
        let len = remaining.min(msg_size);
        let payload = BytesMut::from(&chunk_template[..len]);
        pair.now += VIRTUAL_STEP;
        pair.a
            .pc
            .data_channel(a_dc)
            .context("offerer dc")?
            .send(pair.now, payload)
            .context("send bulk chunk")?;
        remaining -= len;
        bulk_messages += 1;

        // Pump whenever the SCTP send queue exceeds high-water or after a small burst.
        let buffered = pair
            .a
            .pc
            .data_channel(a_dc)
            .map(|dc| dc.buffered_amount())
            .unwrap_or(0);
        if buffered >= BUFFERED_HIGH_WATER || bulk_messages.is_multiple_of(8) {
            for _ in 0..8 {
                pair.round(false)?;
                if pair.a.inbox.is_empty() && pair.b.inbox.is_empty() {
                    break;
                }
            }
        }
    }

    pair.run_until(false, |p| p.b.received_bytes >= bytes)?;
    let bulk_elapsed = bulk_wall_start.elapsed();
    let bulk_elapsed_secs = bulk_elapsed.as_secs_f64().max(1e-9);
    let throughput_mb_s = (bytes as f64 / (1024.0 * 1024.0)) / bulk_elapsed_secs;

    Ok(BenchReport {
        dtls_version,
        dtls_group,
        dtls_cipher,
        handshake_steps,
        handshake_datagrams,
        handshake_ms,
        rtt_samples: samples,
        rtt_p50_us,
        rtt_p99_us,
        bulk_bytes: bytes,
        msg_size,
        bulk_messages,
        bulk_elapsed_ms: bulk_elapsed_secs * 1000.0,
        throughput_mb_s,
    })
}

pub(crate) fn run(args: BenchArgs) -> Result<()> {
    let report = run_bench(args.bytes, args.msg_size, args.rtt_samples)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("rtci bench (DTLS 1.3 + X25519MLKEM768 + SCTP DataChannel loopback)");
        println!("==================================================================");
        println!("DTLS version:     {}", report.dtls_version);
        println!("DTLS key group:   {}", report.dtls_group);
        println!("DTLS cipher:      {}", report.dtls_cipher);
        println!(
            "Handshake:        {} steps, {} datagrams ({:.2} ms)",
            report.handshake_steps, report.handshake_datagrams, report.handshake_ms
        );
        println!(
            "Message RTT ({}): p50={:.1} us, p99={:.1} us",
            report.rtt_samples, report.rtt_p50_us, report.rtt_p99_us
        );
        println!(
            "Bulk throughput:  {} B in {} msgs ({} B/msg) — {:.2} ms ({:.2} MB/s)",
            report.bulk_bytes,
            report.bulk_messages,
            report.msg_size,
            report.bulk_elapsed_ms,
            report.throughput_mb_s
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_loopback_smoke_negotiates_dtls13_pq_and_transfers_data() {
        let report = run_bench(65_536, 4_096, 12).expect("loopback bench succeeds");
        assert!(
            report.dtls_version.contains("1.3"),
            "expected DTLS 1.3, got {}",
            report.dtls_version
        );
        assert_eq!(report.dtls_group, "X25519MLKEM768");
        assert!(report.handshake_steps > 0);
        assert!(report.handshake_datagrams > 0);
        assert!(report.rtt_p50_us >= 0.0);
        assert!(report.rtt_p99_us >= report.rtt_p50_us);
        assert_eq!(report.bulk_bytes, 65_536);
        assert_eq!(report.bulk_messages, 16);
        assert!(report.throughput_mb_s > 0.0);

        let json = serde_json::to_string(&report).expect("bench JSON serializes");
        assert!(json.contains("X25519MLKEM768"));
    }
}
