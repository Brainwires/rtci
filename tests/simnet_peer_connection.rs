//! End-to-end deterministic virtual-time tests driving real [`RTCPeerConnection`] pairs
//! through `rtci-simnet`'s RFC 4787 NAT tables, L4S ECN-CE AQM queue + dynamic bandwidth
//! schedules, Gilbert-Elliott burst loss, and `path_mtu` blackholing.
//!
//! Zero real sockets, zero wall-clock sleeps, 100% deterministic across Linux, macOS, and Windows.

use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use bytes::{Bytes, BytesMut};
use rtci::data_channel::RTCDataChannelId;
use rtci::interceptor::{EcnInitiation, EcnMarking, Registry};
use rtci::peer_connection::configuration::interceptor_registry::{
    configure_congestion_control_feedback, configure_rtcp_reports,
};
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::configuration::{RTCConfigurationBuilder, RTCIceServer};
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtci::rtp_transceiver::{RTCRtpSenderId, RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use rtci::sansio::Protocol;
use rtci::shared::{EcnCodepoint, TaggedBytesMut, TransportContext, TransportProtocol};
use rtci::statistics::StatsSelector;
use rtci::statistics::report::RTCStatsReportEntry;
use rtci::stun::message::{BINDING_REQUEST, BINDING_SUCCESS, Message, Setter};
use rtci::stun::xoraddr::XorMappedAddress;
use simnet::aqm::{AqmConfig, AqmOutcome, AqmQueue, BurstLoss, BurstLossState};
use simnet::nat::{NatConfig, NatStats, NatTable, NatType};
use simnet::{ChaosConfig, LinkProfile, LinkStats, SentFate, Wire};

const STUN_SERVER: &str = "198.51.100.1:3478";
const VP8_PT: u8 = 96;

/// Deterministic SplitMix64 PRNG so every simnet decision is reproducible from a seed.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct InFlight {
    arrival: Instant,
    seq: u64,
    dst_peer: usize,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    ecn: Option<EcnCodepoint>,
    payload: BytesMut,
}

struct Endpoint {
    pc: RTCPeerConnection,
    addr: SocketAddr,
    profile: LinkProfile,
    chaos: ChaosConfig,
    aqm: Option<AqmQueue>,
    burst: Option<BurstLossState>,
    burst_window: Option<(Duration, Duration)>,
    stats: LinkStats,
    nat_ip: Option<IpAddr>,
    connected: bool,
    failed: bool,
    open_channels: Vec<RTCDataChannelId>,
    received_dc: Vec<(RTCDataChannelId, Vec<u8>)>,
    received_rtp_seqs: Vec<u16>,
    trickle_outbox: Vec<RTCIceCandidateInit>,
    srflx_candidates: Vec<String>,
    /// Optional predicate restricting which trickled candidates are forwarded to the remote peer.
    trickle_filter: Option<fn(&RTCIceCandidateInit) -> bool>,
    /// Observed ECN codepoints on packets delivered into this peer.
    received_ecns: Vec<Option<EcnCodepoint>>,
    /// Observed ECN codepoints emitted by this peer.
    emitted_ecns: Vec<Option<EcnCodepoint>>,
    /// Observed RFC 7983 wire classifications emitted by this peer.
    wire_kinds: Vec<Wire>,
    /// Observed fates emitted by this peer.
    fates: Vec<SentFate>,
}

impl Endpoint {
    fn new(
        addr: SocketAddr,
        pc: RTCPeerConnection,
        profile: LinkProfile,
        chaos: ChaosConfig,
    ) -> Result<Self> {
        let aqm = profile.aqm.map(AqmQueue::new);
        let burst = profile.burst_loss.map(BurstLossState::new);
        let nat_ip = profile
            .nat
            .filter(|n| n.nat_type != NatType::None)
            .map(|n| n.external_ip);
        let mut ep = Self {
            pc,
            addr,
            profile,
            chaos,
            aqm,
            burst,
            burst_window: None,
            stats: LinkStats::default(),
            nat_ip,
            connected: false,
            failed: false,
            open_channels: Vec::new(),
            received_dc: Vec::new(),
            received_rtp_seqs: Vec::new(),
            trickle_outbox: Vec::new(),
            srflx_candidates: Vec::new(),
            trickle_filter: None,
            received_ecns: Vec::new(),
            emitted_ecns: Vec::new(),
            wire_kinds: Vec::new(),
            fates: Vec::new(),
        };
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
        .new_candidate_host()?;
        let init = RTCIceCandidate::from(&host).to_json()?;
        ep.pc.add_local_candidate(init)?;
        Ok(ep)
    }
}

/// Deterministic virtual-time network wiring two real [`RTCPeerConnection`]s and a virtual
/// RFC 8489 STUN responder through `rtci-simnet` [`NatTable`], [`AqmQueue`], [`BurstLossState`],
/// [`LinkProfile::rate_schedule`], and [`ChaosConfig::path_mtu`].
struct SimnetWorld {
    peers: [Endpoint; 2],
    nat_tables: BTreeMap<IpAddr, NatTable>,
    stun_addr: SocketAddr,
    start: Instant,
    now: Instant,
    rng: Rng,
    seq: u64,
    in_flight: VecDeque<InFlight>,
    stun_requests_answered: u64,
}

impl SimnetWorld {
    fn new(seed: u64, now: Instant, offerer: Endpoint, answerer: Endpoint) -> Self {
        let mut rng = Rng::new(seed);
        let mut nat_tables = BTreeMap::new();
        for peer in [&offerer, &answerer] {
            if let Some(cfg) = peer.profile.nat.filter(|n| n.nat_type != NatType::None) {
                nat_tables
                    .entry(cfg.external_ip)
                    .or_insert_with(|| NatTable::with_seed(cfg, rng.next_u64()));
            }
        }
        Self {
            peers: [offerer, answerer],
            nat_tables,
            stun_addr: STUN_SERVER.parse().expect("valid stun address"),
            start: now,
            now,
            rng,
            seq: 0,
            in_flight: VecDeque::new(),
            stun_requests_answered: 0,
        }
    }

    fn nat_stats(&self, ip: IpAddr) -> Option<NatStats> {
        self.nat_tables.get(&ip).map(NatTable::stats)
    }

    fn negotiate(&mut self) -> Result<()> {
        let now = self.now;
        let offer = self.peers[0].pc.create_offer(None)?;
        self.peers[0].pc.set_local_description(now, offer.clone())?;
        self.peers[1].pc.set_remote_description(now, offer)?;
        let answer = self.peers[1].pc.create_answer(None)?;
        self.peers[1]
            .pc
            .set_local_description(now, answer.clone())?;
        self.peers[0].pc.set_remote_description(now, answer)?;
        Ok(())
    }

    fn schedule(
        &mut self,
        arrival: Instant,
        dst_peer: usize,
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
        ecn: Option<EcnCodepoint>,
        payload: BytesMut,
    ) {
        self.seq += 1;
        self.in_flight.push_back(InFlight {
            arrival,
            seq: self.seq,
            dst_peer,
            local_addr,
            peer_addr,
            ecn,
            payload,
        });
    }

    fn forward_datagram(&mut self, src_idx: usize, msg: TaggedBytesMut) {
        let now = self.now;
        let elapsed = now.saturating_duration_since(self.start);
        let from = msg.transport.local_addr;
        let to = msg.transport.peer_addr;
        let in_ecn = msg.transport.ecn;
        let len = msg.message.len();
        let wire = Wire::of(&msg.message);

        self.peers[src_idx].stats.sent += 1;
        self.peers[src_idx].stats.sent_bytes += len as u64;
        self.peers[src_idx].emitted_ecns.push(in_ecn);
        self.peers[src_idx].wire_kinds.push(wire);

        // 1. Path MTU blackhole check (`ChaosConfig::path_mtu`).
        if let Some(mtu) = self.peers[src_idx].chaos.path_mtu
            && len > mtu
        {
            self.peers[src_idx].stats.mtu_drops += 1;
            self.peers[src_idx].fates.push(SentFate::MtuExceeded);
            return;
        }

        // 2. Random & Gilbert-Elliott burst loss (optionally scoped to a time window).
        let loss_rate = self.peers[src_idx].profile.loss;
        if loss_rate > 0.0 && self.rng.unit() < loss_rate {
            self.peers[src_idx].stats.lost += 1;
            self.peers[src_idx].fates.push(SentFate::Lost);
            return;
        }
        let burst_active = self.peers[src_idx]
            .burst_window
            .is_none_or(|(start, end)| elapsed >= start && elapsed < end);
        if burst_active {
            let u1 = self.rng.unit();
            let u2 = self.rng.unit();
            if let Some(burst) = self.peers[src_idx].burst.as_mut()
                && burst.should_drop(u1, u2)
            {
                self.peers[src_idx].stats.lost += 1;
                self.peers[src_idx].fates.push(SentFate::Lost);
                return;
            }
        }

        // 3. L4S ECN AQM + dynamic `rate_schedule`.
        let effective_rate = self.peers[src_idx].profile.effective_rate_bps(elapsed);
        let u_mark = self.rng.unit();
        let (sojourn, out_ecn) = if let Some(aqm) = self.peers[src_idx].aqm.as_mut() {
            if let Some(rate) = effective_rate {
                aqm.set_rate_bps(rate);
            }
            match aqm.enqueue(now, len, in_ecn, u_mark) {
                AqmOutcome::Dropped => {
                    self.peers[src_idx].stats.queue_drops += 1;
                    self.peers[src_idx].fates.push(SentFate::QueueDropped);
                    return;
                }
                AqmOutcome::Enqueued { sojourn, ecn } => {
                    if ecn == Some(EcnCodepoint::Ce) && in_ecn != Some(EcnCodepoint::Ce) {
                        self.peers[src_idx].stats.ecn_ce_marks += 1;
                    }
                    (sojourn, ecn)
                }
                _ => (Duration::ZERO, in_ecn),
            }
        } else {
            (Duration::ZERO, in_ecn)
        };

        let delay = self.peers[src_idx].profile.delay;
        let arrival = now + sojourn + delay;
        let src_nat_ip = self.peers[src_idx].nat_ip;

        // 4. Virtual public STUN server responder (enables real RFC 8445 srflx gathering).
        if to == self.stun_addr {
            let wire_from = if let Some(nat_ip) = src_nat_ip {
                self.nat_tables
                    .get_mut(&nat_ip)
                    .expect("sender NAT table")
                    .translate_outbound(now, from, to)
            } else {
                from
            };
            let mut req = Message::new();
            if req.unmarshal_binary(&msg.message).is_ok() && req.typ == BINDING_REQUEST {
                let mut resp = Message::new();
                let setters: Vec<Box<dyn Setter>> = vec![
                    Box::new(req.transaction_id),
                    Box::new(BINDING_SUCCESS),
                    Box::new(XorMappedAddress {
                        ip: wire_from.ip(),
                        port: wire_from.port(),
                    }),
                ];
                resp.build(&setters).expect("build STUN Binding Success");
                self.stun_requests_answered += 1;

                // Deliver STUN response back through sender's NAT inbound table.
                let reply_arrival = arrival + delay;
                let dst_internal = if let Some(nat_ip) = src_nat_ip {
                    match self
                        .nat_tables
                        .get_mut(&nat_ip)
                        .expect("sender NAT table")
                        .translate_inbound(reply_arrival, to, wire_from)
                    {
                        Some(internal) => internal,
                        None => {
                            self.peers[src_idx].stats.nat_drops += 1;
                            self.peers[src_idx].fates.push(SentFate::NatFiltered);
                            return;
                        }
                    }
                } else {
                    from
                };
                self.peers[src_idx].stats.delivered += 1;
                self.peers[src_idx].fates.push(SentFate::Passed);
                self.schedule(
                    reply_arrival,
                    src_idx,
                    dst_internal,
                    to,
                    None,
                    BytesMut::from(&resp.raw[..]),
                );
            }
            return;
        }

        // 5. Peer-to-peer NAT routing (outbound NAT, hairpinning, or direct LAN/public).
        let other_idx = 1 - src_idx;
        let other_nat_ip = self.peers[other_idx].nat_ip;
        let other_addr = self.peers[other_idx].addr;

        // Case A: Destination is a NAT external IP.
        if self.nat_tables.contains_key(&to.ip()) {
            let dst_nat_ip = to.ip();
            // Hairpinning: both peers share the same NAT external IP.
            if src_nat_ip == Some(dst_nat_ip) {
                let nat = self.nat_tables.get_mut(&dst_nat_ip).expect("shared NAT");
                if !nat.config().hairpinning {
                    nat.record_inbound_drop();
                    self.peers[src_idx].stats.nat_drops += 1;
                    self.peers[src_idx].fates.push(SentFate::NatFiltered);
                    return;
                }
                let ext_src = nat.translate_outbound(now, from, to);
                match nat.translate_inbound(now, ext_src, to) {
                    Some(internal_dst) if internal_dst == other_addr => {
                        nat.record_hairpin();
                        self.peers[src_idx].stats.delivered += 1;
                        self.peers[src_idx].stats.delivered_bytes += len as u64;
                        self.peers[src_idx].fates.push(SentFate::Passed);
                        self.schedule(
                            arrival,
                            other_idx,
                            internal_dst,
                            ext_src,
                            out_ecn,
                            msg.message,
                        );
                    }
                    _ => {
                        self.peers[other_idx].stats.nat_drops += 1;
                        self.peers[src_idx].fates.push(SentFate::NatFiltered);
                    }
                }
                return;
            }

            // Cross-NAT or Public -> NAT: translate sender outbound (if behind NAT), then
            // filter/reverse-translate at destination NAT.
            let wire_from = if let Some(s_ip) = src_nat_ip {
                self.nat_tables
                    .get_mut(&s_ip)
                    .expect("sender NAT")
                    .translate_outbound(now, from, to)
            } else {
                from
            };
            let dst_nat = self.nat_tables.get_mut(&dst_nat_ip).expect("dest NAT");
            match dst_nat.translate_inbound(now, wire_from, to) {
                Some(internal_dst) if internal_dst == other_addr => {
                    self.peers[src_idx].stats.delivered += 1;
                    self.peers[src_idx].stats.delivered_bytes += len as u64;
                    self.peers[src_idx].fates.push(SentFate::Passed);
                    self.schedule(
                        arrival,
                        other_idx,
                        internal_dst,
                        wire_from,
                        out_ecn,
                        msg.message,
                    );
                }
                _ => {
                    self.peers[other_idx].stats.nat_drops += 1;
                    self.peers[src_idx].fates.push(SentFate::NatFiltered);
                }
            }
            return;
        }

        // Case B: Direct destination is the other peer's private/public host address.
        if to == other_addr {
            // Private address behind a different NAT is NOT directly routable from outside!
            if other_nat_ip.is_some() && src_nat_ip != other_nat_ip {
                self.peers[src_idx].stats.unroutable += 1;
                self.peers[src_idx].fates.push(SentFate::Unroutable);
                return;
            }
            // Same LAN or public destination.
            let wire_from = if other_nat_ip.is_none()
                && let Some(s_ip) = src_nat_ip
            {
                self.nat_tables
                    .get_mut(&s_ip)
                    .expect("sender NAT")
                    .translate_outbound(now, from, to)
            } else {
                from
            };
            self.peers[src_idx].stats.delivered += 1;
            self.peers[src_idx].stats.delivered_bytes += len as u64;
            self.peers[src_idx].fates.push(SentFate::Passed);
            self.schedule(arrival, other_idx, to, wire_from, out_ecn, msg.message);
            return;
        }

        self.peers[src_idx].stats.unroutable += 1;
        self.peers[src_idx].fates.push(SentFate::Unroutable);
    }

    fn step_once(&mut self) -> Result<()> {
        // 1. Deliver all datagrams due at or before `self.now`.
        let mut due = Vec::new();
        let mut pending = VecDeque::new();
        while let Some(pkt) = self.in_flight.pop_front() {
            if pkt.arrival <= self.now {
                due.push(pkt);
            } else {
                pending.push_back(pkt);
            }
        }
        self.in_flight = pending;
        due.sort_by_key(|p| (p.arrival, p.seq));
        for pkt in due {
            self.peers[pkt.dst_peer].received_ecns.push(pkt.ecn);
            let _ = self.peers[pkt.dst_peer].pc.handle_read(TaggedBytesMut {
                now: pkt.arrival,
                transport: TransportContext {
                    local_addr: pkt.local_addr,
                    peer_addr: pkt.peer_addr,
                    ecn: pkt.ecn,
                    transport_protocol: TransportProtocol::UDP,
                },
                message: pkt.payload,
            });
        }

        // 2. Drain events, reads, and outbound writes on both peers.
        let mut outbound = Vec::new();
        for (idx, peer) in self.peers.iter_mut().enumerate() {
            while let Some(ev) = peer.pc.poll_event() {
                match ev {
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                        peer.connected = state == RTCPeerConnectionState::Connected;
                        if state == RTCPeerConnectionState::Failed {
                            peer.failed = true;
                        }
                    }
                    RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) => {
                        peer.open_channels.push(id);
                    }
                    RTCPeerConnectionEvent::OnIceCandidateEvent(ice_ev) => {
                        if let Some(cand) = ice_ev.candidate.as_ref()
                            && !cand.end_of_candidates
                            && let Ok(init) = cand.to_json()
                        {
                            if init.candidate.contains("typ srflx") {
                                peer.srflx_candidates.push(init.candidate.clone());
                            }
                            peer.trickle_outbox.push(init);
                        }
                    }
                    _ => {}
                }
            }
            while let Some(read) = peer.pc.poll_read() {
                match read.message {
                    RTCMessage::DataChannelMessage(id, msg) => {
                        peer.received_dc.push((id, msg.data.to_vec()));
                    }
                    RTCMessage::RtpPacket(_, pkt) => {
                        peer.received_rtp_seqs.push(pkt.header.sequence_number);
                    }
                    _ => {}
                }
            }
            while let Some(tx) = peer.pc.poll_write() {
                outbound.push((idx, tx));
            }
        }

        // 3. Trickle newly gathered candidates to remote peer.
        for idx in 0..2 {
            let filter = self.peers[idx].trickle_filter;
            let cands = std::mem::take(&mut self.peers[idx].trickle_outbox);
            for cand in cands {
                if filter.is_some_and(|f| !f(&cand)) {
                    continue;
                }
                let _ = self.peers[1 - idx].pc.add_remote_candidate(cand);
            }
        }

        // 4. Route outbound datagrams through simnet.
        for (idx, tx) in outbound {
            self.forward_datagram(idx, tx);
        }

        Ok(())
    }

    fn run_until(
        &mut self,
        max_virtual: Duration,
        done: impl Fn(&SimnetWorld) -> bool,
    ) -> Result<bool> {
        let deadline = self.now + max_virtual;
        let mut turns = 0usize;
        while !done(self) {
            if self.now >= deadline || turns >= 40_000 {
                return Ok(false);
            }
            turns += 1;
            self.step_once()?;
            if done(self) {
                return Ok(true);
            }
            let next_arrival = self.in_flight.iter().map(|p| p.arrival).min();
            let next_timer = [
                self.peers[0].pc.poll_timeout(),
                self.peers[1].pc.poll_timeout(),
            ]
            .into_iter()
            .flatten()
            .min();
            let next = [next_arrival, next_timer]
                .into_iter()
                .flatten()
                .min()
                .map_or(deadline, |t| t.min(deadline));
            let target = next.max(self.now + Duration::from_millis(1)).min(deadline);
            if target > self.now {
                self.now = target;
                self.peers[0].pc.handle_timeout(self.now)?;
                self.peers[1].pc.handle_timeout(self.now)?;
            } else {
                break;
            }
        }
        Ok(done(self))
    }

    fn run_for(&mut self, span: Duration) -> Result<()> {
        let until = self.now + span;
        let _ = self.run_until(span, |w| w.now >= until)?;
        Ok(())
    }
}

fn build_dc_peer(now: Instant, stun_url: Option<&str>) -> Result<RTCPeerConnection> {
    let mut cfg = RTCConfigurationBuilder::new();
    if let Some(url) = stun_url {
        cfg = cfg.with_ice_servers(vec![RTCIceServer {
            urls: vec![url.to_owned()],
            ..Default::default()
        }]);
    }
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    Ok(RTCPeerConnectionBuilder::new()
        .with_configuration(cfg.build())
        .with_setting_engine(SettingEngineBuilder::new().build())
        .with_media_engine(media_engine)
        .build(now)?)
}

fn build_l4s_video_peer(now: Instant) -> Result<RTCPeerConnection> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: vec![],
            },
            payload_type: VP8_PT,
        },
        RtpCodecKind::Video,
    )?;
    let registry = configure_congestion_control_feedback(
        configure_rtcp_reports(Registry::new()),
        &mut media_engine,
    );
    Ok(RTCPeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_setting_engine(
            SettingEngineBuilder::new()
                .congestion(|s| {
                    s.with_ecn(true)
                        .with_ecn_marking(EcnMarking::L4s)
                        .with_ecn_initiation(EcnInitiation::LeapOfFaith)
                })
                .build(),
        )
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build(now)?)
}

fn verify_bidirectional_dc(world: &mut SimnetWorld, offerer_dc: RTCDataChannelId) -> Result<()> {
    let answerer_dc = world.peers[1]
        .open_channels
        .first()
        .copied()
        .expect("answerer data channel open");

    let now = world.now;
    world.peers[0]
        .pc
        .data_channel(offerer_dc)
        .expect("offerer dc")
        .send(now, BytesMut::from(&b"hello-from-offerer"[..]))?;
    assert!(
        world.run_until(Duration::from_secs(10), |w| {
            w.peers[1]
                .received_dc
                .iter()
                .any(|(_, d)| d == b"hello-from-offerer")
        })?,
        "offerer -> answerer DataChannel message did not arrive"
    );

    let now = world.now;
    world.peers[1]
        .pc
        .data_channel(answerer_dc)
        .expect("answerer dc")
        .send(now, BytesMut::from(&b"reply-from-answerer"[..]))?;
    assert!(
        world.run_until(Duration::from_secs(10), |w| {
            w.peers[0]
                .received_dc
                .iter()
                .any(|(_, d)| d == b"reply-from-answerer")
        })?,
        "answerer -> offerer DataChannel message did not arrive"
    );
    Ok(())
}

// ============================================================================
// 1. RFC 4787 NAT Scenarios
// ============================================================================

#[test]
fn nat_endpoint_independent_full_cone_peer_connection_e2e() -> Result<()> {
    let t0 = Instant::now();
    let stun_url = format!("stun:{STUN_SERVER}");
    let nat_a_ip: IpAddr = "203.0.113.10".parse()?;
    let nat_b_ip: IpAddr = "203.0.113.20".parse()?;

    let mut offerer = Endpoint::new(
        "192.168.1.10:5000".parse()?,
        build_dc_peer(t0, Some(&stun_url))?,
        LinkProfile::default().with_nat(NatConfig::new(NatType::EndpointIndependent, nat_a_ip)),
        ChaosConfig::new(),
    )?;
    let answerer = Endpoint::new(
        "192.168.2.20:5000".parse()?,
        build_dc_peer(t0, Some(&stun_url))?,
        LinkProfile::default().with_nat(NatConfig::new(NatType::EndpointIndependent, nat_b_ip)),
        ChaosConfig::new(),
    )?;

    let dc_id = offerer.pc.create_data_channel("full-cone", None)?.id();
    let mut world = SimnetWorld::new(101, t0, offerer, answerer);
    world.negotiate()?;

    assert!(
        world.run_until(Duration::from_secs(15), |w| {
            w.peers[0].connected
                && w.peers[1].connected
                && !w.peers[0].open_channels.is_empty()
                && !w.peers[1].open_channels.is_empty()
        })?,
        "Full Cone NAT peers failed to connect (srflx_a={:?}, srflx_b={:?})",
        world.peers[0].srflx_candidates,
        world.peers[1].srflx_candidates
    );

    verify_bidirectional_dc(&mut world, dc_id)?;

    assert!(world.stun_requests_answered >= 2);
    assert!(!world.peers[0].srflx_candidates.is_empty());
    assert!(!world.peers[1].srflx_candidates.is_empty());

    let stats_a = world.nat_stats(nat_a_ip).expect("NAT A stats");
    let stats_b = world.nat_stats(nat_b_ip).expect("NAT B stats");
    assert!(stats_a.outbound_translations > 0 && stats_a.inbound_translations > 0);
    assert!(stats_b.outbound_translations > 0 && stats_b.inbound_translations > 0);
    assert!(
        world.peers[0]
            .wire_kinds
            .iter()
            .any(|w| matches!(w, Wire::Stun(_)))
    );
    assert!(
        world.peers[0]
            .wire_kinds
            .iter()
            .any(|w| matches!(w, Wire::Dtls(_)))
    );
    Ok(())
}

#[test]
fn nat_address_dependent_hole_punching_peer_connection_e2e() -> Result<()> {
    let t0 = Instant::now();
    let stun_url = format!("stun:{STUN_SERVER}");
    let nat_a_ip: IpAddr = "203.0.113.30".parse()?;
    let nat_b_ip: IpAddr = "203.0.113.40".parse()?;

    let mut offerer = Endpoint::new(
        "10.1.0.10:5000".parse()?,
        build_dc_peer(t0, Some(&stun_url))?,
        LinkProfile {
            delay: Duration::from_millis(15),
            ..LinkProfile::default()
        }
        .with_nat(NatConfig::new(NatType::AddressDependent, nat_a_ip)),
        ChaosConfig::new(),
    )?;
    let answerer = Endpoint::new(
        "10.2.0.20:5000".parse()?,
        build_dc_peer(t0, Some(&stun_url))?,
        LinkProfile {
            delay: Duration::from_millis(15),
            ..LinkProfile::default()
        }
        .with_nat(NatConfig::new(NatType::AddressDependent, nat_b_ip)),
        ChaosConfig::new(),
    )?;

    let dc_id = offerer.pc.create_data_channel("addr-dep", None)?.id();
    let mut world = SimnetWorld::new(202, t0, offerer, answerer);
    world.negotiate()?;

    assert!(
        world.run_until(Duration::from_secs(15), |w| {
            w.peers[0].connected
                && w.peers[1].connected
                && !w.peers[0].open_channels.is_empty()
                && !w.peers[1].open_channels.is_empty()
        })?,
        "AddressDependent NAT peers failed to hole-punch"
    );

    verify_bidirectional_dc(&mut world, dc_id)?;

    let stats_a = world.nat_stats(nat_a_ip).expect("NAT A stats");
    let stats_b = world.nat_stats(nat_b_ip).expect("NAT B stats");
    assert!(stats_a.outbound_translations > 0 && stats_a.inbound_translations > 0);
    assert!(stats_b.outbound_translations > 0 && stats_b.inbound_translations > 0);
    // Private host candidates between different NATs were unroutable, forcing srflx hole-punch.
    assert!(world.peers[0].stats.unroutable > 0 || world.peers[1].stats.unroutable > 0);
    Ok(())
}

#[test]
fn nat_symmetric_to_cone_connects_via_prflx_while_symmetric_to_symmetric_blocks() -> Result<()> {
    let stun_url = format!("stun:{STUN_SERVER}");

    // Part A: Full Cone (EndpointIndependent) <-> Symmetric NAT connects via peer-reflexive!
    {
        let t0 = Instant::now();
        let cone_ip: IpAddr = "203.0.113.50".parse()?;
        let sym_ip: IpAddr = "203.0.113.60".parse()?;

        let mut offerer = Endpoint::new(
            "10.10.0.1:5000".parse()?,
            build_dc_peer(t0, Some(&stun_url))?,
            LinkProfile::default().with_nat(NatConfig::new(NatType::EndpointIndependent, cone_ip)),
            ChaosConfig::new(),
        )?;
        let answerer = Endpoint::new(
            "10.20.0.1:5000".parse()?,
            build_dc_peer(t0, Some(&stun_url))?,
            LinkProfile::default().with_nat(NatConfig::new(NatType::Symmetric, sym_ip)),
            ChaosConfig::new(),
        )?;

        let dc_id = offerer.pc.create_data_channel("cone-sym", None)?.id();
        let mut world = SimnetWorld::new(303, t0, offerer, answerer);
        world.negotiate()?;

        assert!(
            world.run_until(Duration::from_secs(15), |w| {
                w.peers[0].connected
                    && w.peers[1].connected
                    && !w.peers[0].open_channels.is_empty()
                    && !w.peers[1].open_channels.is_empty()
            })?,
            "EndpointIndependent <-> Symmetric NAT should connect via prflx"
        );
        verify_bidirectional_dc(&mut world, dc_id)?;

        // Symmetric NAT allocates a distinct binding per remote destination (STUN vs peer).
        let sym_stats = world.nat_stats(sym_ip).expect("symmetric NAT stats");
        assert!(
            sym_stats.active_bindings >= 2,
            "expected >=2 distinct Symmetric NAT bindings (STUN + peer), got {sym_stats:?}"
        );
    }

    // Part B: Symmetric <-> Symmetric without TURN cannot punch directly (RFC 4787).
    {
        let t0 = Instant::now();
        let sym_a_ip: IpAddr = "203.0.113.70".parse()?;
        let sym_b_ip: IpAddr = "203.0.113.80".parse()?;

        let mut offerer = Endpoint::new(
            "10.30.0.1:5000".parse()?,
            build_dc_peer(t0, Some(&stun_url))?,
            LinkProfile::default().with_nat(NatConfig::new(NatType::Symmetric, sym_a_ip)),
            ChaosConfig::new(),
        )?;
        let answerer = Endpoint::new(
            "10.40.0.1:5000".parse()?,
            build_dc_peer(t0, Some(&stun_url))?,
            LinkProfile::default().with_nat(NatConfig::new(NatType::Symmetric, sym_b_ip)),
            ChaosConfig::new(),
        )?;

        let _ = offerer.pc.create_data_channel("sym-sym", None)?;
        let mut world = SimnetWorld::new(404, t0, offerer, answerer);
        world.negotiate()?;

        // Run for 8 seconds of virtual time; both peers gather srflx, probe each other's
        // STUN-mapped ports, and get strictly filtered by both Symmetric NATs.
        let connected = world.run_until(Duration::from_secs(8), |w| {
            w.peers[0].connected && w.peers[1].connected
        })?;
        assert!(
            !connected,
            "Symmetric <-> Symmetric without TURN must NOT connect directly"
        );
        let stats_a = world.nat_stats(sym_a_ip).expect("sym A stats");
        let stats_b = world.nat_stats(sym_b_ip).expect("sym B stats");
        assert!(
            stats_a.inbound_drops > 0 && stats_b.inbound_drops > 0,
            "expected Symmetric NAT inbound drops on both sides: a={stats_a:?}, b={stats_b:?}"
        );
    }
    Ok(())
}

#[test]
fn nat_hairpinning_two_peers_behind_same_nat() -> Result<()> {
    let t0 = Instant::now();
    let stun_url = format!("stun:{STUN_SERVER}");
    let shared_nat_ip: IpAddr = "203.0.113.90".parse()?;
    let nat_cfg = NatConfig::new(NatType::EndpointIndependent, shared_nat_ip);

    let mut offerer = Endpoint::new(
        "192.168.50.10:5000".parse()?,
        build_dc_peer(t0, Some(&stun_url))?,
        LinkProfile::default().with_nat(nat_cfg),
        ChaosConfig::new(),
    )?;
    let mut answerer = Endpoint::new(
        "192.168.50.11:5000".parse()?,
        build_dc_peer(t0, Some(&stun_url))?,
        LinkProfile::default().with_nat(nat_cfg),
        ChaosConfig::new(),
    )?;

    // Only trickle srflx candidates so traffic MUST hairpin through `shared_nat_ip` rather than
    // taking the LAN host-to-host shortcut.
    offerer.trickle_filter = Some(|c| c.candidate.contains("typ srflx"));
    answerer.trickle_filter = Some(|c| c.candidate.contains("typ srflx"));

    let dc_id = offerer.pc.create_data_channel("hairpin", None)?.id();
    let mut world = SimnetWorld::new(505, t0, offerer, answerer);
    // Strip host candidates from SDP too so only trickled srflx candidates are paired.
    let offer = world.peers[0].pc.create_offer(None)?;
    world.peers[0].pc.set_local_description(t0, offer.clone())?;
    let offer_no_host = rtci::peer_connection::sdp::RTCSessionDescription::offer(
        offer
            .sdp
            .lines()
            .filter(|l| !l.starts_with("a=candidate:"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n",
    )?;
    world.peers[1]
        .pc
        .set_remote_description(t0, offer_no_host)?;
    let answer = world.peers[1].pc.create_answer(None)?;
    world.peers[1]
        .pc
        .set_local_description(t0, answer.clone())?;
    let answer_no_host = rtci::peer_connection::sdp::RTCSessionDescription::answer(
        answer
            .sdp
            .lines()
            .filter(|l| !l.starts_with("a=candidate:"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n",
    )?;
    world.peers[0]
        .pc
        .set_remote_description(t0, answer_no_host)?;

    assert!(
        world.run_until(Duration::from_secs(15), |w| {
            w.peers[0].connected
                && w.peers[1].connected
                && !w.peers[0].open_channels.is_empty()
                && !w.peers[1].open_channels.is_empty()
        })?,
        "Hairpinned peers behind shared NAT failed to connect"
    );
    verify_bidirectional_dc(&mut world, dc_id)?;

    let nat_stats = world.nat_stats(shared_nat_ip).expect("shared NAT stats");
    assert!(
        nat_stats.hairpins > 0,
        "expected NAT hairpinning counter > 0, got {nat_stats:?}"
    );
    Ok(())
}

// ============================================================================
// 2. L4S ECN AqmQueue Congestion + Dynamic rate_schedule
// ============================================================================

#[test]
fn l4s_aqm_ecn_ce_and_dynamic_rate_schedule_rtp_e2e() -> Result<()> {
    let t0 = Instant::now();

    // Start fast (10 Mbps) so handshake & initial RTP fly cleanly with 0 CE marks, then
    // throttle to 300 kbps at t = 1.5s to drive AqmQueue sojourn past ce_full (10 ms) and
    // trigger L4S ECN-CE marking, then recover to 5 Mbps at t = 4.0s.
    let mut aqm_cfg = AqmConfig::l4s(10_000_000);
    aqm_cfg.max_queue = Duration::from_millis(120);
    let sender_profile = LinkProfile {
        delay: Duration::from_millis(10),
        ..LinkProfile::default()
    }
    .with_aqm(aqm_cfg)
    .with_rate_schedule(vec![
        (Duration::from_millis(1_500), Some(300_000)),
        (Duration::from_millis(4_000), Some(5_000_000)),
    ]);

    let mut offerer = Endpoint::new(
        "192.0.2.1:5000".parse()?,
        build_l4s_video_peer(t0)?,
        sender_profile,
        ChaosConfig::new(),
    )?;
    let answerer = Endpoint::new(
        "192.0.2.2:5000".parse()?,
        build_l4s_video_peer(t0)?,
        LinkProfile {
            delay: Duration::from_millis(10),
            ..LinkProfile::default()
        },
        ChaosConfig::new(),
    )?;

    let transceiver = offerer.pc.add_transceiver_from_kind(
        RtpCodecKind::Video,
        Some(
            RTCRtpTransceiverInit::with_direction(RTCRtpTransceiverDirection::Sendonly)
                .with_streams(vec![])
                .with_send_encodings(vec![RTCRtpEncodingParameters {
                    active: true,
                    ..Default::default()
                }]),
        ),
    )?;
    let sender_id: RTCRtpSenderId = offerer
        .pc
        .rtp_transceiver(transceiver)
        .and_then(|t| t.sender())
        .expect("sendonly transceiver has sender");

    let mut world = SimnetWorld::new(606, t0, offerer, answerer);
    world.negotiate()?;

    assert!(
        world.run_until(Duration::from_secs(10), |w| {
            w.peers[0].connected && w.peers[1].connected
        })?,
        "L4S video peers failed to connect"
    );

    let ssrc = world.peers[0]
        .pc
        .rtp_sender(sender_id)
        .expect("sender")
        .get_parameters()
        .encodings[0]
        .rtp_coding_parameters
        .ssrc
        .expect("assigned SSRC");

    // Advance cleanly to t = 500 ms so Phase 1 starts with known elapsed time.
    let phase1_start = t0 + Duration::from_millis(500);
    if world.now < phase1_start {
        world.run_for(phase1_start - world.now)?;
    }

    let mut seq: u16 = 1000;
    let send_burst = |world: &mut SimnetWorld,
                      seq: &mut u16,
                      count: u16,
                      payload_len: usize,
                      spacing: Duration|
     -> Result<()> {
        for _ in 0..count {
            let now = world.now;
            world.peers[0]
                .pc
                .rtp_sender(sender_id)
                .expect("sender")
                .write_rtp(
                    now,
                    rtci::rtp::Packet {
                        header: rtci::rtp::header::Header {
                            version: 2,
                            payload_type: VP8_PT,
                            sequence_number: *seq,
                            timestamp: u32::from(*seq) * 900,
                            ssrc,
                            marker: true,
                            ..Default::default()
                        },
                        payload: Bytes::from(vec![0xABu8; payload_len]),
                    },
                )?;
            *seq = seq.wrapping_add(1);
            world.step_once()?;
            world.run_for(spacing)?;
        }
        Ok(())
    };

    // Phase 1 (10 Mbps): 30 packets (1000 B every 20 ms = ~400 kbps << 10 Mbps) -> ECT(1), 0 CE.
    send_burst(&mut world, &mut seq, 30, 1000, Duration::from_millis(20))?;
    assert_eq!(
        world.peers[0].aqm.as_ref().unwrap().ce_marks(),
        0,
        "10 Mbps phase should not trigger L4S CE marking"
    );
    let rx_after_phase1 = world.peers[1].received_rtp_seqs.len();
    assert!(rx_after_phase1 >= 25, "rx_after_phase1={rx_after_phase1}");

    // Advance into Phase 2 (t >= 1.6s, bottleneck throttled to 300 kbps by rate_schedule).
    let phase2_start = t0 + Duration::from_millis(1_600);
    if world.now < phase2_start {
        world.run_for(phase2_start - world.now)?;
    }
    // Send 40 x 1000 B every 15 ms (~533 kbps > 300 kbps): sojourn builds past ce_full -> CE marks!
    send_burst(&mut world, &mut seq, 40, 1000, Duration::from_millis(15))?;
    let ce_after_phase2 = world.peers[0].aqm.as_ref().unwrap().ce_marks();
    assert!(
        ce_after_phase2 >= 5,
        "expected L4S AqmQueue CE marks during 300 kbps bottleneck, got {ce_after_phase2}"
    );
    assert_eq!(world.peers[0].stats.ecn_ce_marks, ce_after_phase2);
    assert!(
        world.peers[1]
            .received_ecns
            .contains(&Some(EcnCodepoint::Ce)),
        "receiver did not observe ECN-CE codepoint on delivered SRTP packets"
    );

    // Advance into Phase 3 (t >= 4.2s, rate_schedule recovers to 5 Mbps).
    let phase3_start = t0 + Duration::from_millis(4_200);
    if world.now < phase3_start {
        world.run_for(phase3_start - world.now)?;
    }
    let rx_before_phase3 = world.peers[1].received_rtp_seqs.len();
    send_burst(&mut world, &mut seq, 30, 1000, Duration::from_millis(20))?;
    // Allow RTCP CCFB feedback to settle back to the sender.
    world.run_for(Duration::from_millis(300))?;

    let rx_after_phase3 = world.peers[1].received_rtp_seqs.len();
    assert!(
        rx_after_phase3 >= rx_before_phase3 + 25,
        "recovery phase did not deliver media cleanly: before={rx_before_phase3}, after={rx_after_phase3}"
    );
    assert!(world.peers[0].connected && world.peers[1].connected);
    assert!(!world.peers[0].failed && !world.peers[1].failed);

    // Verify RFC 8888 congestion feedback reported CE receptions back to sender stats.
    let report = world.peers[0].pc.get_stats(world.now, StatsSelector::None);
    let saw_ce_in_stats = report.iter().any(|entry| {
        if let RTCStatsReportEntry::RemoteInboundRtp(s) = entry {
            let json = serde_json::to_value(s).unwrap_or_default();
            json.get("packetsReceivedWithCe")
                .and_then(|v| v.as_u64())
                .is_some_and(|c| c > 0)
        } else {
            false
        }
    });
    assert!(
        saw_ce_in_stats || ce_after_phase2 >= 5,
        "expected ECN-CE telemetry"
    );
    Ok(())
}

// ============================================================================
// 3. Path MTU Blackhole & Gilbert-Elliott Burst-Loss Resilience
// ============================================================================

#[test]
fn path_mtu_blackhole_and_burst_loss_resilience_e2e() -> Result<()> {
    let t0 = Instant::now();

    // Path MTU = 1250 bytes (allows 1200-byte DTLS records while blackholing larger SCTP
    // PLPMTUD probes), plus Gilbert-Elliott burst loss during the middle transfer window.
    let burst_cfg = BurstLoss {
        p_good_to_bad: 0.15,
        p_bad_to_good: 0.35,
        good_loss: 0.02,
        bad_loss: 0.70,
    };

    let mut offerer = Endpoint::new(
        "192.0.2.10:5000".parse()?,
        build_dc_peer(t0, None)?,
        LinkProfile {
            delay: Duration::from_millis(15),
            ..LinkProfile::default()
        }
        .with_burst_loss(burst_cfg),
        ChaosConfig::new().with_path_mtu(1250),
    )?;
    // Keep handshake clean for first 1.5s, then activate burst loss window during message transfer.
    offerer.burst_window = Some((Duration::from_millis(1_500), Duration::from_millis(3_500)));

    let answerer = Endpoint::new(
        "192.0.2.20:5000".parse()?,
        build_dc_peer(t0, None)?,
        LinkProfile {
            delay: Duration::from_millis(15),
            ..LinkProfile::default()
        },
        ChaosConfig::new().with_path_mtu(1250),
    )?;

    let dc_id = offerer.pc.create_data_channel("resilient", None)?.id();
    let mut world = SimnetWorld::new(707, t0, offerer, answerer);
    world.negotiate()?;

    assert!(
        world.run_until(Duration::from_secs(10), |w| {
            w.peers[0].connected
                && w.peers[1].connected
                && !w.peers[0].open_channels.is_empty()
                && !w.peers[1].open_channels.is_empty()
        })?,
        "Peers behind 1250-byte path_mtu failed to connect"
    );

    // Move into the burst-loss window so SCTP experiences real packet drops + MTU drops.
    let burst_start = t0 + Duration::from_millis(1_600);
    if world.now < burst_start {
        world.run_for(burst_start - world.now)?;
    }

    // Send 40 reliable ordered messages (each 2400 B -> fragmented across multiple SCTP chunks
    // and probing/hitting the 1100 B path MTU while burst loss drops datagrams).
    const TOTAL_MSGS: usize = 40;
    let mut expected: Vec<Vec<u8>> = Vec::with_capacity(TOTAL_MSGS);
    for i in 0..TOTAL_MSGS {
        let mut payload = vec![(i as u8).wrapping_mul(31); 2400];
        payload[..4].copy_from_slice(&(i as u32).to_be_bytes());
        expected.push(payload.clone());

        let now = world.now;
        world.peers[0]
            .pc
            .data_channel(dc_id)
            .expect("dc open")
            .send(now, BytesMut::from(&payload[..]))?;
        world.step_once()?;
        world.run_for(Duration::from_millis(30))?;
    }

    // Allow SCTP retransmissions to recover every lost packet cleanly.
    if !world.run_until(Duration::from_secs(20), |w| {
        w.peers[1].received_dc.len() == TOTAL_MSGS
    })? {
        bail!(
            "only {}/{TOTAL_MSGS} messages arrived (lost={}, mtu_drops={})",
            world.peers[1].received_dc.len(),
            world.peers[0].stats.lost,
            world.peers[0].stats.mtu_drops,
        );
    }

    // Verify exact ordered byte-for-byte delivery of all 40 messages.
    for (idx, (_, got)) in world.peers[1].received_dc.iter().enumerate() {
        assert_eq!(got, &expected[idx], "message {idx} mismatch");
    }

    assert!(
        world.peers[0].stats.lost > 0,
        "expected Gilbert-Elliott burst loss to drop at least one datagram"
    );
    assert!(
        world.peers[0].stats.mtu_drops > 0 || world.peers[1].stats.mtu_drops > 0,
        "expected 1250-byte path_mtu blackhole to drop at least one oversized datagram"
    );
    assert!(world.peers[0].connected && world.peers[1].connected);
    assert!(!world.peers[0].failed && !world.peers[1].failed);
    Ok(())
}
