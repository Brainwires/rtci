//! Virtual-time [`SimNet`] and [`SimHost`] backed by `rtci-stream-driver`'s [`MockRuntime`]
//! (feature `mock-runtime`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use rtci_stream_driver::runtime::mock::{Fate, LinkConfig, MockDatagram};
use rtci_stream_driver::runtime::{
    AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, BoxFuture, JoinHandle, LocalInterface,
    MockRuntime, MulticastConfig, RecvMeta, Runtime, Transmit,
};
use shared::EcnCodepoint;
use shared::stream::{DnsRecord, RecordKind};

use crate::aqm::{AqmOutcome, AqmQueue, AqmStats, BurstLossState};
use crate::nat::{FirewallRule, NatConfig, NatStats, NatTable, NatType};
use crate::{
    ChaosConfig, Dropper, LinkProfile, LinkStats, PacketTrace, Sent, SentFate, Wire,
    dtls_client_hello, dtls_server_hello, stun_has_software,
};

thread_local! {
    static CURRENT: RefCell<Option<MockRuntime>> = const { RefCell::new(None) };
}

/// Runs `future` on a fresh virtual-time runtime seeded with `1`.
pub fn run<F: Future>(future: F) -> F::Output {
    run_seeded(1, future)
}

/// Runs `future` on a deterministic virtual-time runtime seeded with `seed`.
pub fn run_seeded<F: Future>(seed: u64, future: F) -> F::Output {
    let runtime = MockRuntime::deterministic(seed);
    let previous = CURRENT.with(|c| c.replace(Some(runtime.clone())));
    struct Restore(Option<MockRuntime>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with(|c| *c.borrow_mut() = previous);
        }
    }
    let _restore = Restore(previous);
    runtime.run(future)
}

fn current() -> MockRuntime {
    CURRENT
        .with(|c| c.borrow().clone())
        .expect("a SimNet must be built inside rtci_simnet::run or rtci_simnet::run_seeded")
}

/// A datagram queued in a simulated UDP socket's inbox: `(from, dst_ip, payload, ecn_bits)`.
type Received = (SocketAddr, IpAddr, Vec<u8>, u8);

struct SimUdpEndpoint {
    local: SocketAddr,
    joined: Vec<IpAddr>,
    inbox: Mutex<(VecDeque<Received>, Option<Waker>)>,
    traffic_class: AtomicU8,
    dont_fragment: AtomicBool,
}

impl SimUdpEndpoint {
    fn new(local: SocketAddr, joined: Vec<IpAddr>) -> Self {
        Self {
            local,
            joined,
            inbox: Mutex::new((VecDeque::new(), None)),
            traffic_class: AtomicU8::new(0),
            dont_fragment: AtomicBool::new(false),
        }
    }

    fn deliver(&self, from: SocketAddr, destination: IpAddr, data: Vec<u8>, ecn: u8) {
        let waker = {
            let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            inbox.0.push_back((from, destination, data, ecn));
            inbox.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct ScheduledDelivery {
    endpoint: Arc<SimUdpEndpoint>,
    arrival: Instant,
    from: SocketAddr,
    dst_ip: IpAddr,
    data: Vec<u8>,
    ecn: u8,
}

struct Host {
    addresses: Vec<IpAddr>,
    ever: Vec<IpAddr>,
    profile: LinkProfile,
    chaos: ChaosConfig,
    burst: Option<BurstLossState>,
    aqm: Option<AqmQueue>,
    busy_until: Option<Instant>,
    outbound_peers: HashSet<SocketAddr>,
    stats: LinkStats,
}

impl Host {
    fn active_nat(&self) -> Option<NatConfig> {
        self.profile.nat.filter(|n| n.nat_type != NatType::None)
    }

    fn active_nat_ip(&self) -> Option<IpAddr> {
        self.active_nat().map(|n| n.external_ip)
    }
}

struct World {
    hosts: Vec<Host>,
    /// Shared NAT gateways keyed by their public `external_ip`, enabling deterministic
    /// multi-host hairpinning behind the same NAT without port collisions.
    nat_tables: BTreeMap<IpAddr, NatTable>,
    udp_sockets: BTreeMap<SocketAddr, Weak<SimUdpEndpoint>>,
    multicast_sockets: Vec<(SocketAddr, Weak<SimUdpEndpoint>)>,
    next_port: BTreeMap<IpAddr, u16>,
    last_arrival: BTreeMap<(usize, IpAddr), Instant>,
    rng: u64,
    trace: Vec<Sent>,
    packet_trace: Vec<PacketTrace>,
    start: Instant,
    dropper: Option<Dropper>,
}

impl World {
    fn next_random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next_random() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn sender(&self, ip: IpAddr) -> Option<usize> {
        self.hosts.iter().position(|h| h.ever.contains(&ip))
    }

    fn receiver(&self, ip: IpAddr) -> Option<usize> {
        self.hosts.iter().position(|h| h.addresses.contains(&ip))
    }

    fn nat_owner_host(
        &self,
        external_ip: IpAddr,
        internal_hint: Option<SocketAddr>,
    ) -> Option<usize> {
        if let Some(internal) = internal_hint
            && let Some(id) = self
                .receiver(internal.ip())
                .or_else(|| self.sender(internal.ip()))
        {
            return Some(id);
        }
        self.hosts
            .iter()
            .position(|h| h.active_nat_ip() == Some(external_ip))
    }

    fn sync_nat_for_host(&mut self, host_id: usize) {
        if let Some(cfg) = self.hosts[host_id].active_nat() {
            match self.nat_tables.get_mut(&cfg.external_ip) {
                Some(existing)
                    if existing.config().nat_type == cfg.nat_type
                        && existing.config().base_port == cfg.base_port =>
                {
                    existing.set_config(cfg);
                }
                _ => {
                    let seed = self.next_random();
                    self.nat_tables
                        .insert(cfg.external_ip, NatTable::with_seed(cfg, seed));
                }
            }
        }
        let active_ips: HashSet<IpAddr> =
            self.hosts.iter().filter_map(Host::active_nat_ip).collect();
        self.nat_tables.retain(|ip, _| active_ips.contains(ip));
    }

    fn bind_udp(&mut self, local: SocketAddr) -> io::Result<Arc<SimUdpEndpoint>> {
        self.udp_sockets.retain(|_, e| e.strong_count() > 0);
        let ip = local.ip();
        let port = match local.port() {
            0 => {
                let sockets = &self.udp_sockets;
                free_port(self.next_port.entry(ip).or_insert(49152), |p| {
                    sockets.contains_key(&SocketAddr::new(ip, p))
                })?
            }
            port => port,
        };
        let local = SocketAddr::new(ip, port);
        if self.udp_sockets.contains_key(&local) {
            return Err(io::Error::from(io::ErrorKind::AddrInUse));
        }
        let endpoint = Arc::new(SimUdpEndpoint::new(local, Vec::new()));
        self.udp_sockets.insert(local, Arc::downgrade(&endpoint));
        Ok(endpoint)
    }

    fn bind_udp_multicast(
        &mut self,
        host_id: Option<usize>,
        config: &MulticastConfig,
    ) -> io::Result<Arc<SimUdpEndpoint>> {
        self.multicast_sockets.retain(|(_, e)| e.strong_count() > 0);
        let group = SocketAddr::new(config.group, config.port);
        let local = SocketAddr::new(unspecified(config.group), config.port);
        let mut joined: Vec<IpAddr> = config.interfaces_of_family().collect();
        if joined.is_empty()
            && let Some(id) = host_id
        {
            joined.extend(
                self.hosts[id]
                    .addresses
                    .iter()
                    .copied()
                    .filter(|ip| ip.is_ipv4() == config.group.is_ipv4()),
            );
        }
        let endpoint = Arc::new(SimUdpEndpoint::new(local, joined));
        self.multicast_sockets
            .push((group, Arc::downgrade(&endpoint)));
        Ok(endpoint)
    }

    fn udp_receivers(&self, to: SocketAddr) -> Vec<Arc<SimUdpEndpoint>> {
        if to.ip().is_multicast() {
            return self
                .multicast_sockets
                .iter()
                .filter(|(group, _)| *group == to)
                .filter_map(|(_, e)| e.upgrade())
                .collect();
        }
        self.udp_sockets
            .get(&to)
            .or_else(|| {
                self.udp_sockets
                    .get(&SocketAddr::new(unspecified(to.ip()), to.port()))
            })
            .and_then(Weak::upgrade)
            .into_iter()
            .collect()
    }

    /// Fallback filter for sockets bound directly on `MockRuntime` outside `SimHost` /
    /// `SimNet::runtime()`.
    fn pass_mock_filter(&mut self, datagram: &MockDatagram<'_>) -> bool {
        let fate = self.decide_mock_filter(datagram);
        let host = self.sender(datagram.from.ip());
        let mut sent = Sent {
            at: datagram.at.saturating_duration_since(self.start),
            host: host.unwrap_or(usize::MAX),
            from: datagram.from,
            to: datagram.to,
            len: datagram.data.len(),
            wire: Wire::of(datagram.data),
            fate,
        };
        if fate == SentFate::Passed
            && let Some(id) = host
            && self.dropper.as_mut().is_some_and(|drop| drop(&sent))
        {
            sent.fate = SentFate::Lost;
            self.hosts[id].stats.lost += 1;
        }
        self.trace.push(sent);
        self.packet_trace.push(PacketTrace {
            sent,
            original_from: datagram.from,
            original_to: datagram.to,
            ecn: None,
            sojourn: Duration::ZERO,
            duplicated: false,
            corrupted: false,
            truncated: false,
        });
        matches!(sent.fate, SentFate::Passed | SentFate::Foreign)
    }

    fn decide_mock_filter(&mut self, datagram: &MockDatagram<'_>) -> SentFate {
        let Some(id) = self.sender(datagram.from.ip()) else {
            return SentFate::Foreign;
        };
        record_sent_counters(&mut self.hosts[id].stats, datagram.data);

        if self.hosts[id].profile.firewall == FirewallRule::BlockUdp {
            self.hosts[id].stats.firewall_drops += 1;
            return SentFate::FirewallBlocked;
        }
        self.hosts[id].outbound_peers.insert(datagram.to);

        if let Some(mtu) = self.hosts[id].chaos.path_mtu
            && datagram.data.len() > mtu
        {
            self.hosts[id].stats.mtu_drops += 1;
            return SentFate::MtuExceeded;
        }

        let to_ip = datagram.to.ip();
        let routable = self.hosts[id].addresses.contains(&datagram.from.ip())
            && datagram.from.is_ipv4() == datagram.to.is_ipv4()
            && (to_ip.is_multicast() || self.hosts.iter().any(|h| h.addresses.contains(&to_ip)));
        if !routable {
            self.hosts[id].stats.unroutable += 1;
            return SentFate::Unroutable;
        }

        if let Some(dst_id) = self.receiver(to_ip) {
            match self.hosts[dst_id].profile.firewall {
                FirewallRule::AllowAll => {}
                FirewallRule::BlockUdp => {
                    self.hosts[dst_id].stats.firewall_drops += 1;
                    return SentFate::FirewallBlocked;
                }
                FirewallRule::AllowOutboundOnly => {
                    if !self.hosts[dst_id].outbound_peers.contains(&datagram.from) {
                        self.hosts[dst_id].stats.firewall_drops += 1;
                        return SentFate::FirewallBlocked;
                    }
                }
            }
        }

        let loss = self.hosts[id].profile.loss;
        if loss > 0.0 && self.unit() < loss {
            self.hosts[id].stats.lost += 1;
            return SentFate::Lost;
        }
        let u1 = self.unit();
        let u2 = self.unit();
        if let Some(burst) = self.hosts[id].burst.as_mut()
            && burst.should_drop(u1, u2)
        {
            self.hosts[id].stats.lost += 1;
            return SentFate::Lost;
        }

        SentFate::Passed
    }

    /// Full simulated UDP forwarding pipeline: firewalls, MTU blackholing, RFC 4787 NAT
    /// (outbound translation, inbound filtering, hairpinning, binding expiry), uniform &
    /// Gilbert-Elliott burst loss, custom dropper, dynamic `rate_schedule`, L4S ECN `AqmQueue`,
    /// jitter/reordering, and chaos impairments (duplication, bit corruption, truncation).
    fn forward_udp(
        &mut self,
        now: Instant,
        sender_hint: Option<usize>,
        from: SocketAddr,
        to: SocketAddr,
        data: &[u8],
        traffic_class: u8,
    ) -> Vec<ScheduledDelivery> {
        let at = now.saturating_duration_since(self.start);
        let wire = Wire::of(data);
        let in_ecn = EcnCodepoint::from_bits(traffic_class & 0b11);

        let sender_id = self.sender(from.ip()).or(sender_hint);
        let Some(id) = sender_id else {
            // Foreign sender: pass directly without host policy.
            let receivers = self.udp_receivers(to);
            let sent = Sent {
                at,
                host: usize::MAX,
                from,
                to,
                len: data.len(),
                wire,
                fate: SentFate::Foreign,
            };
            self.trace.push(sent);
            self.packet_trace.push(PacketTrace {
                sent,
                original_from: from,
                original_to: to,
                ecn: in_ecn,
                sojourn: Duration::ZERO,
                duplicated: false,
                corrupted: false,
                truncated: false,
            });
            return receivers
                .into_iter()
                .map(|endpoint| ScheduledDelivery {
                    endpoint,
                    arrival: now,
                    from,
                    dst_ip: to.ip(),
                    data: data.to_vec(),
                    ecn: traffic_class & 0b11,
                })
                .collect();
        };

        record_sent_counters(&mut self.hosts[id].stats, data);

        let record_drop = |world: &mut World,
                           wire_from: SocketAddr,
                           wire_to: SocketAddr,
                           fate: SentFate,
                           ecn: Option<EcnCodepoint>,
                           sojourn: Duration| {
            let sent = Sent {
                at,
                host: id,
                from: wire_from,
                to: wire_to,
                len: data.len(),
                wire,
                fate,
            };
            world.trace.push(sent);
            world.packet_trace.push(PacketTrace {
                sent,
                original_from: from,
                original_to: to,
                ecn,
                sojourn,
                duplicated: false,
                corrupted: false,
                truncated: false,
            });
        };

        // 1. Sender firewall check.
        if self.hosts[id].profile.firewall == FirewallRule::BlockUdp {
            self.hosts[id].stats.firewall_drops += 1;
            record_drop(
                self,
                from,
                to,
                SentFate::FirewallBlocked,
                in_ecn,
                Duration::ZERO,
            );
            return Vec::new();
        }
        self.hosts[id].outbound_peers.insert(to);

        // 2. Path MTU blackholing on sender uplink.
        if let Some(mtu) = self.hosts[id].chaos.path_mtu
            && data.len() > mtu
        {
            self.hosts[id].stats.mtu_drops += 1;
            record_drop(
                self,
                from,
                to,
                SentFate::MtuExceeded,
                in_ecn,
                Duration::ZERO,
            );
            return Vec::new();
        }

        // 3. Verify sender IP is currently active (roaming check) and address families match.
        if !self.hosts[id].addresses.contains(&from.ip()) || from.is_ipv4() != to.is_ipv4() {
            self.hosts[id].stats.unroutable += 1;
            record_drop(self, from, to, SentFate::Unroutable, in_ecn, Duration::ZERO);
            return Vec::new();
        }

        // 4. Routing & RFC 4787 NAT translation (outbound, inbound filtering, hairpinning).
        let sender_nat_ip = self.hosts[id].active_nat_ip();
        let (wire_from, wire_to, dst_id) = if to.ip().is_multicast() {
            (from, to, None)
        } else if Some(to.ip()) == sender_nat_ip {
            // Hairpinning: packet from a host behind a NAT addressed to its own NAT's external IP.
            let nat_ip = to.ip();
            let hairpin_allowed = self
                .nat_tables
                .get(&nat_ip)
                .is_some_and(|n| n.config().hairpinning);
            if !hairpin_allowed {
                if let Some(nat) = self.nat_tables.get_mut(&nat_ip) {
                    nat.record_inbound_drop();
                }
                self.hosts[id].stats.nat_drops += 1;
                record_drop(
                    self,
                    from,
                    to,
                    SentFate::NatFiltered,
                    in_ecn,
                    Duration::ZERO,
                );
                return Vec::new();
            }
            let (ext_from, internal_to, hint) = {
                let nat = self.nat_tables.get_mut(&nat_ip).expect("NAT table present");
                let ext_from = nat.translate_outbound(now, from, to);
                let hint = nat.lookup_internal(to.port());
                let internal_to = nat.translate_inbound(now, ext_from, to);
                if internal_to.is_some() {
                    nat.record_hairpin();
                }
                (ext_from, internal_to, hint)
            };
            let Some(internal_to) = internal_to else {
                let owner = self.nat_owner_host(nat_ip, hint).unwrap_or(id);
                self.hosts[owner].stats.nat_drops += 1;
                record_drop(
                    self,
                    ext_from,
                    to,
                    SentFate::NatFiltered,
                    in_ecn,
                    Duration::ZERO,
                );
                return Vec::new();
            };
            let Some(dst) = self.receiver(internal_to.ip()) else {
                self.hosts[id].stats.unroutable += 1;
                record_drop(
                    self,
                    ext_from,
                    internal_to,
                    SentFate::Unroutable,
                    in_ecn,
                    Duration::ZERO,
                );
                return Vec::new();
            };
            (ext_from, internal_to, Some(dst))
        } else if self.nat_tables.contains_key(&to.ip()) {
            // Destination is another NAT gateway's public external IP.
            let dst_nat_ip = to.ip();
            let ext_from = if let Some(s_nat_ip) = sender_nat_ip {
                self.nat_tables
                    .get_mut(&s_nat_ip)
                    .expect("sender NAT table present")
                    .translate_outbound(now, from, to)
            } else {
                from
            };
            let (internal_to, hint) = {
                let dst_nat = self
                    .nat_tables
                    .get_mut(&dst_nat_ip)
                    .expect("destination NAT table present");
                let hint = dst_nat.lookup_internal(to.port());
                let internal_to = dst_nat.translate_inbound(now, ext_from, to);
                (internal_to, hint)
            };
            let Some(internal_to) = internal_to else {
                let owner = self.nat_owner_host(dst_nat_ip, hint).unwrap_or(id);
                self.hosts[owner].stats.nat_drops += 1;
                record_drop(
                    self,
                    ext_from,
                    to,
                    SentFate::NatFiltered,
                    in_ecn,
                    Duration::ZERO,
                );
                return Vec::new();
            };
            let Some(dst) = self.receiver(internal_to.ip()) else {
                self.hosts[id].stats.unroutable += 1;
                record_drop(
                    self,
                    ext_from,
                    internal_to,
                    SentFate::Unroutable,
                    in_ecn,
                    Duration::ZERO,
                );
                return Vec::new();
            };
            (ext_from, internal_to, Some(dst))
        } else if let Some(target_id) = self.receiver(to.ip()) {
            let target_nat_ip = self.hosts[target_id].active_nat_ip();
            if let Some(t_nat_ip) = target_nat_ip {
                if target_id == id || sender_nat_ip == Some(t_nat_ip) {
                    // Direct LAN / loopback traffic behind the same NAT.
                    (from, to, Some(target_id))
                } else {
                    // Public or foreign-NAT host cannot route directly to a private IP behind NAT.
                    self.hosts[id].stats.unroutable += 1;
                    record_drop(self, from, to, SentFate::Unroutable, in_ecn, Duration::ZERO);
                    return Vec::new();
                }
            } else {
                // Public destination host.
                let ext_from = if let Some(s_nat_ip) = sender_nat_ip {
                    self.nat_tables
                        .get_mut(&s_nat_ip)
                        .expect("sender NAT table present")
                        .translate_outbound(now, from, to)
                } else {
                    from
                };
                (ext_from, to, Some(target_id))
            }
        } else {
            self.hosts[id].stats.unroutable += 1;
            record_drop(self, from, to, SentFate::Unroutable, in_ecn, Duration::ZERO);
            return Vec::new();
        };

        // 5. Receiver firewall check.
        if let Some(dst) = dst_id {
            match self.hosts[dst].profile.firewall {
                FirewallRule::AllowAll => {}
                FirewallRule::BlockUdp => {
                    self.hosts[dst].stats.firewall_drops += 1;
                    record_drop(
                        self,
                        wire_from,
                        wire_to,
                        SentFate::FirewallBlocked,
                        in_ecn,
                        Duration::ZERO,
                    );
                    return Vec::new();
                }
                FirewallRule::AllowOutboundOnly => {
                    if !self.hosts[dst].outbound_peers.contains(&wire_from) {
                        self.hosts[dst].stats.firewall_drops += 1;
                        record_drop(
                            self,
                            wire_from,
                            wire_to,
                            SentFate::FirewallBlocked,
                            in_ecn,
                            Duration::ZERO,
                        );
                        return Vec::new();
                    }
                }
            }
        }

        // 6. Random loss, Gilbert-Elliott burst loss, and custom dropper.
        let loss = self.hosts[id].profile.loss;
        if loss > 0.0 && self.unit() < loss {
            self.hosts[id].stats.lost += 1;
            record_drop(
                self,
                wire_from,
                wire_to,
                SentFate::Lost,
                in_ecn,
                Duration::ZERO,
            );
            return Vec::new();
        }
        let u1 = self.unit();
        let u2 = self.unit();
        if let Some(burst) = self.hosts[id].burst.as_mut()
            && burst.should_drop(u1, u2)
        {
            self.hosts[id].stats.lost += 1;
            record_drop(
                self,
                wire_from,
                wire_to,
                SentFate::Lost,
                in_ecn,
                Duration::ZERO,
            );
            return Vec::new();
        }

        let sent_preview = Sent {
            at,
            host: id,
            from: wire_from,
            to: wire_to,
            len: data.len(),
            wire,
            fate: SentFate::Passed,
        };
        if self
            .dropper
            .as_mut()
            .is_some_and(|drop| drop(&sent_preview))
        {
            self.hosts[id].stats.lost += 1;
            record_drop(
                self,
                wire_from,
                wire_to,
                SentFate::Lost,
                in_ecn,
                Duration::ZERO,
            );
            return Vec::new();
        }

        // 7. Dynamic rate_schedule & L4S ECN AQM / drop-tail queueing.
        let sched_override = scheduled_rate_override(&self.hosts[id].profile, at);
        let (sojourn, out_ecn) = if self.hosts[id].aqm.is_some() {
            let u_mark = self.unit();
            match sched_override {
                Some(None) => (Duration::ZERO, in_ecn),
                Some(Some(rate)) => {
                    let q = self.hosts[id].aqm.as_mut().expect("AQM present");
                    q.set_rate_bps(rate);
                    match q.enqueue(now, data.len(), in_ecn, u_mark) {
                        AqmOutcome::Dropped => {
                            self.hosts[id].stats.queue_drops += 1;
                            record_drop(
                                self,
                                wire_from,
                                wire_to,
                                SentFate::QueueDropped,
                                in_ecn,
                                Duration::ZERO,
                            );
                            return Vec::new();
                        }
                        AqmOutcome::Enqueued { sojourn, ecn } => {
                            if ecn == Some(EcnCodepoint::Ce) && in_ecn != Some(EcnCodepoint::Ce) {
                                self.hosts[id].stats.ecn_ce_marks += 1;
                            }
                            (sojourn, ecn)
                        }
                    }
                }
                None => {
                    let q = self.hosts[id].aqm.as_mut().expect("AQM present");
                    match q.enqueue(now, data.len(), in_ecn, u_mark) {
                        AqmOutcome::Dropped => {
                            self.hosts[id].stats.queue_drops += 1;
                            record_drop(
                                self,
                                wire_from,
                                wire_to,
                                SentFate::QueueDropped,
                                in_ecn,
                                Duration::ZERO,
                            );
                            return Vec::new();
                        }
                        AqmOutcome::Enqueued { sojourn, ecn } => {
                            if ecn == Some(EcnCodepoint::Ce) && in_ecn != Some(EcnCodepoint::Ce) {
                                self.hosts[id].stats.ecn_ce_marks += 1;
                            }
                            (sojourn, ecn)
                        }
                    }
                }
            }
        } else if let Some(rate) = self.hosts[id]
            .profile
            .effective_rate_bps(at)
            .filter(|&r| r > 0)
        {
            let queue_limit = self.hosts[id].profile.queue;
            let start = self.hosts[id].busy_until.map_or(now, |b| b.max(now));
            if start.saturating_duration_since(now) > queue_limit {
                self.hosts[id].stats.queue_drops += 1;
                record_drop(
                    self,
                    wire_from,
                    wire_to,
                    SentFate::QueueDropped,
                    in_ecn,
                    Duration::ZERO,
                );
                return Vec::new();
            }
            let bits = (data.len() as u64).saturating_mul(8);
            let carry = Duration::from_nanos(bits.saturating_mul(1_000_000_000) / rate);
            let departs = start + carry;
            self.hosts[id].busy_until = Some(departs);
            (departs.saturating_duration_since(now), in_ecn)
        } else {
            (Duration::ZERO, in_ecn)
        };

        // 8. Destination socket lookup.
        let receivers = self.udp_receivers(wire_to);
        if receivers.is_empty() {
            self.hosts[id].stats.unroutable += 1;
            record_drop(
                self,
                wire_from,
                wire_to,
                SentFate::Unroutable,
                out_ecn,
                sojourn,
            );
            return Vec::new();
        }

        // 9. Propagation delay, jitter, and non-reordering enforcement.
        let delay = self.hosts[id].profile.delay;
        let jitter = self.hosts[id].profile.jitter;
        let reorder = self.hosts[id].profile.reorder;
        let mut arrival = now + sojourn + delay;
        if !jitter.is_zero() {
            arrival += jitter.mul_f64(self.unit());
        }
        if !reorder {
            let key = (id, wire_to.ip());
            if let Some(&last) = self.last_arrival.get(&key) {
                arrival = arrival.max(last);
            }
            self.last_arrival.insert(key, arrival);
        }

        // 10. Chaos impairments: bit corruption, payload truncation, and duplication.
        let chaos = self.hosts[id].chaos;
        let mut payload = data.to_vec();
        let mut corrupted = false;
        let mut truncated = false;

        if chaos.corruption_rate > 0.0 && !payload.is_empty() && self.unit() < chaos.corruption_rate
        {
            let r = self.next_random();
            if ChaosConfig::corrupt_bit(&mut payload, r).is_some() {
                self.hosts[id].stats.corrupted += 1;
                corrupted = true;
            }
        }
        if chaos.truncation_rate > 0.0
            && payload.len() > chaos.truncation_min_bytes
            && self.unit() < chaos.truncation_rate
        {
            let r = self.next_random();
            if ChaosConfig::truncate_payload(&mut payload, chaos.truncation_min_bytes, r).is_some()
            {
                self.hosts[id].stats.truncated += 1;
                truncated = true;
            }
        }
        let duplicated = chaos.duplication_rate > 0.0 && self.unit() < chaos.duplication_rate;
        if duplicated {
            self.hosts[id].stats.duplicated += 1;
        }

        // 11. Build scheduled deliveries and record trace & delivery stats.
        let ecn_byte = out_ecn.map_or(0u8, |e| e as u8);
        let mut deliveries = Vec::with_capacity(receivers.len() * if duplicated { 2 } else { 1 });
        for endpoint in receivers {
            self.hosts[id].stats.delivered += 1;
            self.hosts[id].stats.delivered_bytes += payload.len() as u64;
            deliveries.push(ScheduledDelivery {
                endpoint: endpoint.clone(),
                arrival,
                from: wire_from,
                dst_ip: wire_to.ip(),
                data: payload.clone(),
                ecn: ecn_byte,
            });
            if duplicated {
                self.hosts[id].stats.delivered += 1;
                self.hosts[id].stats.delivered_bytes += payload.len() as u64;
                deliveries.push(ScheduledDelivery {
                    endpoint,
                    arrival: arrival + chaos.duplication_delay,
                    from: wire_from,
                    dst_ip: wire_to.ip(),
                    data: payload.clone(),
                    ecn: ecn_byte,
                });
            }
        }

        let sent = Sent {
            at,
            host: id,
            from: wire_from,
            to: wire_to,
            len: payload.len(),
            wire,
            fate: SentFate::Passed,
        };
        self.trace.push(sent);
        self.packet_trace.push(PacketTrace {
            sent,
            original_from: from,
            original_to: to,
            ecn: out_ecn,
            sojourn,
            duplicated,
            corrupted,
            truncated,
        });

        deliveries
    }
}

fn record_sent_counters(stats: &mut LinkStats, data: &[u8]) {
    stats.sent += 1;
    stats.sent_bytes += data.len() as u64;
    if data.first().is_some_and(|b| (128..=191).contains(b)) {
        stats.sent_rtp_or_rtcp += 1;
    }
    if let Some(software) = stun_has_software(data) {
        stats.sent_stun += 1;
        if software {
            stats.sent_stun_with_software += 1;
        }
    }
    if dtls_client_hello(data) {
        stats.sent_dtls_client_hello_datagrams += 1;
    }
    if let Some(hello) = dtls_server_hello(data) {
        if hello.hello_retry {
            stats.sent_dtls_hello_retry_requests += 1;
        } else {
            stats.sent_dtls_server_hellos += 1;
            stats.last_dtls_key_share_group = hello.key_share_group;
        }
    }
}

/// Returns `Some(rate_opt)` if at least one `rate_schedule` entry has taken effect by `elapsed`,
/// or `None` if no schedule entry has triggered yet.
fn scheduled_rate_override(profile: &LinkProfile, elapsed: Duration) -> Option<Option<u64>> {
    let mut active = None;
    for &(at, rate) in &profile.rate_schedule {
        if elapsed >= at {
            active = Some(rate);
        }
    }
    active
}

fn unspecified(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    }
}

fn free_port(next: &mut u16, taken: impl Fn(u16) -> bool) -> io::Result<u16> {
    for _ in 0..16384 {
        let port = *next;
        *next = if *next == u16::MAX { 49152 } else { *next + 1 };
        if !taken(port) {
            return Ok(port);
        }
    }
    Err(io::Error::from(io::ErrorKind::AddrInUse))
}

fn lock(world: &Mutex<World>) -> MutexGuard<'_, World> {
    world.lock().unwrap_or_else(|e| e.into_inner())
}

/// UDP socket bound on [`SimNet`] routing through NAT, AQM, dynamic rate schedules, and chaos.
struct SimUdpSocket {
    net: SimNet,
    host_id: Option<usize>,
    endpoint: Arc<SimUdpEndpoint>,
}

impl fmt::Debug for SimUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimUdpSocket")
            .field("local", &self.endpoint.local)
            .field("host_id", &self.host_id)
            .finish()
    }
}

impl AsyncUdpSocket for SimUdpSocket {
    fn poll_send(&self, _cx: &mut Context<'_>, transmit: &Transmit<'_>) -> Poll<io::Result<usize>> {
        self.endpoint
            .traffic_class
            .store(transmit.traffic_class, Ordering::Relaxed);
        let now = self.net.runtime.now();
        let local = self.endpoint.local;
        let from = match transmit.source {
            Some(ip) if local.ip().is_unspecified() && ip.is_ipv4() == local.is_ipv4() => {
                SocketAddr::new(ip, local.port())
            }
            _ if local.ip().is_unspecified() => {
                if let Some(ip) = self.endpoint.joined.first().copied() {
                    SocketAddr::new(ip, local.port())
                } else if let Some(id) = self.host_id {
                    let world = lock(&self.net.world);
                    world.hosts[id]
                        .addresses
                        .iter()
                        .copied()
                        .find(|ip| ip.is_ipv4() == local.is_ipv4())
                        .map_or(local, |ip| SocketAddr::new(ip, local.port()))
                } else {
                    local
                }
            }
            _ => local,
        };

        let mut all_deliveries = Vec::new();
        {
            let mut world = lock(&self.net.world);
            let segment_size = transmit.segment_size.filter(|&s| s > 0);
            match segment_size {
                Some(seg) if !transmit.contents.is_empty() => {
                    for chunk in transmit.contents.chunks(seg) {
                        all_deliveries.extend(world.forward_udp(
                            now,
                            self.host_id,
                            from,
                            transmit.destination,
                            chunk,
                            transmit.traffic_class,
                        ));
                    }
                }
                _ => {
                    all_deliveries = world.forward_udp(
                        now,
                        self.host_id,
                        from,
                        transmit.destination,
                        transmit.contents,
                        transmit.traffic_class,
                    );
                }
            }
        }

        // Schedule deliveries outside the World lock so task wakes never deadlock.
        for delivery in all_deliveries {
            if delivery.arrival <= now {
                delivery.endpoint.deliver(
                    delivery.from,
                    delivery.dst_ip,
                    delivery.data,
                    delivery.ecn,
                );
            } else {
                let runtime = self.net.runtime.clone();
                let _ = self.net.runtime.spawn(Box::pin(async move {
                    runtime.sleep_until(delivery.arrival).await;
                    delivery.endpoint.deliver(
                        delivery.from,
                        delivery.dst_ip,
                        delivery.data,
                        delivery.ecn,
                    );
                }));
            }
        }

        Poll::Ready(Ok(transmit.contents.len()))
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut inbox = self
            .endpoint
            .inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut filled = 0;
        while filled < bufs.len().min(meta.len()) {
            let Some((from, destination, data, ecn)) = inbox.0.pop_front() else {
                break;
            };
            let len = data.len().min(bufs[filled].len());
            bufs[filled][..len].copy_from_slice(&data[..len]);
            meta[filled] = RecvMeta {
                addr: from,
                len,
                stride: len,
                ecn: Some(ecn),
                dst_ip: Some(destination),
            };
            filled += 1;
        }
        if filled == 0 {
            inbox.1 = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(Ok(filled))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.endpoint.local)
    }

    fn max_receive_batch(&self) -> usize {
        64
    }

    fn traffic_class(&self) -> io::Result<u32> {
        Ok(u32::from(
            self.endpoint.traffic_class.load(Ordering::Relaxed),
        ))
    }

    fn set_dont_fragment(&self, on: bool) -> io::Result<()> {
        self.endpoint.dont_fragment.store(on, Ordering::Relaxed);
        Ok(())
    }
}

/// Shared [`Runtime`] adapter for [`SimNet::runtime`] (without host-specific interfaces) so
/// UDP sockets created directly from `SimNet::runtime()` share the same virtual internet.
#[derive(Clone)]
struct SimRuntime(SimNet);

impl fmt::Debug for SimRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimRuntime").finish_non_exhaustive()
    }
}

impl Runtime for SimRuntime {
    fn spawn(&self, future: BoxFuture<'static, ()>) -> Box<dyn JoinHandle> {
        self.0.runtime.spawn(future)
    }

    fn now(&self) -> Instant {
        self.0.runtime.now()
    }

    fn sleep_until(&self, deadline: Instant) -> BoxFuture<'static, ()> {
        self.0.runtime.sleep_until(deadline)
    }

    fn bind_udp(&self, local: SocketAddr) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        self.0.bind_udp_for_host(None, local)
    }

    fn bind_udp_multicast(&self, config: &MulticastConfig) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        self.0.bind_udp_multicast_for_host(None, config)
    }

    fn listen_tcp(
        &self,
        local: SocketAddr,
        reuse_address: bool,
    ) -> io::Result<Arc<dyn AsyncTcpListener>> {
        self.0.runtime.listen_tcp(local, reuse_address)
    }

    fn connect_tcp(
        &self,
        local: SocketAddr,
        remote: SocketAddr,
        reuse_address: bool,
    ) -> BoxFuture<'static, io::Result<Arc<dyn AsyncTcpStream>>> {
        self.0.runtime.connect_tcp(local, remote, reuse_address)
    }

    fn resolve_host(
        &self,
        host: &str,
        port: u16,
    ) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>> {
        self.0.runtime.resolve_host(host, port)
    }

    fn resolve_records(&self, name: &str, kind: RecordKind) -> BoxFuture<'static, Vec<DnsRecord>> {
        self.0.runtime.resolve_records(name, kind)
    }

    fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
        self.0.runtime.block_on(future);
    }

    fn virtual_clock(&self) -> bool {
        true
    }

    fn interfaces(&self) -> io::Result<Vec<LocalInterface>> {
        self.0.runtime.interfaces()
    }

    fn preferred_source(&self, ipv6: bool) -> Option<IpAddr> {
        self.0.runtime.preferred_source(ipv6)
    }

    fn route_source(&self, destination: IpAddr) -> Option<IpAddr> {
        self.0.runtime.route_source(destination)
    }
}

/// Deterministic simulated internet running on [`MockRuntime`].
#[derive(Clone)]
pub struct SimNet {
    runtime: MockRuntime,
    world: Arc<Mutex<World>>,
    log_start: usize,
}

impl fmt::Debug for SimNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimNet").finish_non_exhaustive()
    }
}

impl SimNet {
    /// Creates a new simulated network whose random draws follow `seed`, bound to the
    /// thread-local [`MockRuntime`] started by [`run`] or [`run_seeded`].
    pub fn new(seed: u64) -> Self {
        let runtime = current();
        Self::with_runtime(runtime, seed)
    }

    /// Creates a new simulated network on an explicit [`MockRuntime`].
    pub fn with_runtime(runtime: MockRuntime, seed: u64) -> Self {
        let world = Arc::new(Mutex::new(World {
            hosts: Vec::new(),
            nat_tables: BTreeMap::new(),
            udp_sockets: BTreeMap::new(),
            multicast_sockets: Vec::new(),
            next_port: BTreeMap::new(),
            last_arrival: BTreeMap::new(),
            rng: seed,
            trace: Vec::new(),
            packet_trace: Vec::new(),
            start: runtime.now(),
            dropper: None,
        }));
        let filtered = world.clone();
        let net = runtime.net();
        net.set_filter(Box::new(move |datagram| {
            lock(&filtered).pass_mock_filter(datagram)
        }));
        net.set_default_link(LinkConfig::new());
        Self {
            log_start: net.log().len(),
            runtime,
            world,
        }
    }

    /// Adds a simulated machine with the given IP addresses on interface `sim0`.
    pub fn host(&self, addresses: &[&str]) -> SimHost {
        let addresses = parse_addresses(addresses);
        let id = {
            let mut world = lock(&self.world);
            world.hosts.push(Host {
                ever: addresses.clone(),
                addresses,
                profile: LinkProfile::default(),
                chaos: ChaosConfig::default(),
                burst: None,
                aqm: None,
                busy_until: None,
                outbound_peers: HashSet::new(),
                stats: LinkStats::default(),
            });
            world.hosts.len() - 1
        };
        self.update_links();
        SimHost {
            net: self.clone(),
            id,
        }
    }

    /// Current virtual clock instant.
    pub fn now(&self) -> Instant {
        self.runtime.now()
    }

    /// Elapsed virtual time since this [`SimNet`] was created.
    pub fn elapsed(&self) -> Duration {
        self.runtime
            .now()
            .saturating_duration_since(lock(&self.world).start)
    }

    /// Installs or clears a custom datagram dropper predicate.
    pub fn drop_when(&self, dropper: Option<Dropper>) {
        lock(&self.world).dropper = dropper;
    }

    /// Returns a snapshot of every datagram observed on this network in send order.
    pub fn trace(&self) -> Vec<Sent> {
        lock(&self.world).trace.clone()
    }

    /// Returns an extended snapshot of every datagram observed on this network, including
    /// NAT-translated addresses, AQM sojourn delay, ECN codepoints, and chaos flags.
    pub fn packet_trace(&self) -> Vec<PacketTrace> {
        lock(&self.world).packet_trace.clone()
    }

    /// Advances virtual time for `time`.
    pub async fn sleep(&self, time: Duration) {
        self.runtime.sleep_until(self.runtime.now() + time).await;
    }

    /// Sleeps until `deadline` (never resolves for `None`).
    pub async fn sleep_until(&self, deadline: Option<Instant>) {
        match deadline {
            Some(at) => self.runtime.sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    /// Spawns `future` onto the simulation runtime.
    pub fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) -> Box<dyn JoinHandle> {
        self.runtime.spawn(Box::pin(future))
    }

    /// Returns the shared runtime handle (without host-specific interfaces).
    pub fn runtime(&self) -> Arc<dyn Runtime> {
        Arc::new(SimRuntime(self.clone()))
    }

    fn bind_udp_for_host(
        &self,
        host_id: Option<usize>,
        local: SocketAddr,
    ) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        let endpoint = lock(&self.world).bind_udp(local)?;
        Ok(Arc::new(SimUdpSocket {
            net: self.clone(),
            host_id,
            endpoint,
        }))
    }

    fn bind_udp_multicast_for_host(
        &self,
        host_id: Option<usize>,
        config: &MulticastConfig,
    ) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        let endpoint = lock(&self.world).bind_udp_multicast(host_id, config)?;
        Ok(Arc::new(SimUdpSocket {
            net: self.clone(),
            host_id,
            endpoint,
        }))
    }

    fn update_links(&self) {
        let elapsed = self
            .runtime
            .now()
            .saturating_duration_since(lock(&self.world).start);
        let links: Vec<(IpAddr, IpAddr, LinkConfig)> = {
            let world = lock(&self.world);
            let mut links = Vec::new();
            for (i, from) in world.hosts.iter().enumerate() {
                let link = link_config(&from.profile, elapsed);
                for (j, to) in world.hosts.iter().enumerate() {
                    if i == j {
                        continue;
                    }
                    for a in &from.addresses {
                        for b in to.addresses.iter().filter(|b| b.is_ipv4() == a.is_ipv4()) {
                            links.push((*a, *b, link));
                        }
                    }
                }
            }
            links
        };
        let net = self.runtime.net();
        for (a, b, link) in links {
            net.set_link(a, b, link);
        }
    }
}

fn link_config(profile: &LinkProfile, elapsed: Duration) -> LinkConfig {
    let mut link = LinkConfig::new()
        .with_delay(profile.delay)
        .with_jitter(profile.jitter)
        .with_reorder(profile.reorder)
        .with_queue(profile.queue);
    if let Some(rate) = profile.effective_rate_bps(elapsed).filter(|r| *r > 0) {
        link = link.with_rate_bps(rate);
    }
    link
}

fn parse_addresses(addresses: &[&str]) -> Vec<IpAddr> {
    addresses
        .iter()
        .map(|a| a.parse().expect("valid IP address"))
        .collect()
}

/// One simulated host on [`SimNet`], implementing [`Runtime`] with its own interfaces.
#[derive(Clone)]
pub struct SimHost {
    net: SimNet,
    id: usize,
}

impl fmt::Debug for SimHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimHost").field("id", &self.id).finish()
    }
}

impl SimHost {
    /// Updates this host's uplink [`LinkProfile`] (including burst loss, AQM, NAT, firewall,
    /// rate cap, and dynamic bandwidth schedule).
    pub fn set_profile(&self, profile: LinkProfile) {
        {
            let mut world = lock(&self.net.world);
            let host = &mut world.hosts[self.id];
            host.burst = profile.burst_loss.map(BurstLossState::new);
            host.aqm = profile.aqm.map(AqmQueue::new);
            host.busy_until = None;
            host.profile = profile;
            world.sync_nat_for_host(self.id);
        }
        self.net.update_links();
    }

    /// Returns this host's current [`LinkProfile`].
    pub fn profile(&self) -> LinkProfile {
        lock(&self.net.world).hosts[self.id].profile.clone()
    }

    /// Configures deterministic chaos impairments and clock skew/drift for this host.
    pub fn set_chaos(&self, chaos: ChaosConfig) {
        lock(&self.net.world).hosts[self.id].chaos = chaos;
    }

    /// Returns this host's current [`ChaosConfig`].
    pub fn chaos(&self) -> ChaosConfig {
        lock(&self.net.world).hosts[self.id].chaos
    }

    /// Convenience helper to configure this host's clock skew (`offset_micros`) and frequency
    /// drift (`drift_ppm`) without changing other [`ChaosConfig`] settings.
    pub fn set_clock_skew(&self, offset_micros: i64, drift_ppm: f64) {
        let mut world = lock(&self.net.world);
        let chaos = &mut world.hosts[self.id].chaos;
        chaos.clock_offset_micros = offset_micros;
        chaos.clock_drift_ppm = drift_ppm;
    }

    /// Returns this host's local clock [`Instant`], incorporating its configured
    /// `clock_offset_micros` and `clock_drift_ppm`.
    pub fn local_now(&self) -> Instant {
        let (start, chaos) = {
            let world = lock(&self.net.world);
            (world.start, world.hosts[self.id].chaos)
        };
        let elapsed = self.net.runtime.now().saturating_duration_since(start);
        let local_ns = chaos.skewed_elapsed_nanos(elapsed);
        if local_ns >= 0 {
            start + Duration::from_nanos(u64::try_from(local_ns).unwrap_or(u64::MAX))
        } else {
            let neg =
                Duration::from_nanos(u64::try_from(local_ns.unsigned_abs()).unwrap_or(u64::MAX));
            start.checked_sub(neg).unwrap_or(start)
        }
    }

    /// Returns this host's signed local elapsed microseconds since simulation start,
    /// incorporating `clock_offset_micros` and `clock_drift_ppm`.
    pub fn local_elapsed_micros(&self) -> i128 {
        let (start, chaos) = {
            let world = lock(&self.net.world);
            (world.start, world.hosts[self.id].chaos)
        };
        let elapsed = self.net.runtime.now().saturating_duration_since(start);
        chaos.skewed_elapsed_micros(elapsed)
    }

    /// Returns the signed microsecond clock difference (`self - other`) between this host's
    /// local clock and `other`'s local clock at the current virtual instant.
    pub fn clock_skew_micros(&self, other: &SimHost) -> i128 {
        self.local_elapsed_micros() - other.local_elapsed_micros()
    }

    /// Replaces this host's active IP addresses (simulates network roaming / interface swap).
    pub fn set_addresses(&self, addresses: &[&str]) {
        {
            let mut world = lock(&self.net.world);
            let host = &mut world.hosts[self.id];
            host.addresses = parse_addresses(addresses);
            for ip in host.addresses.clone() {
                if !host.ever.contains(&ip) {
                    host.ever.push(ip);
                }
            }
        }
        self.net.update_links();
    }

    /// Returns the active bandwidth cap in bits per second at the current virtual instant,
    /// accounting for any configured `rate_schedule`.
    pub fn current_rate_bps(&self) -> Option<u64> {
        let world = lock(&self.net.world);
        let elapsed = self
            .net
            .runtime
            .now()
            .saturating_duration_since(world.start);
        world.hosts[self.id].profile.effective_rate_bps(elapsed)
    }

    /// Returns cumulative [`AqmStats`] if this host has an [`AqmConfig`](crate::aqm::AqmConfig)
    /// attached, or `None` otherwise.
    pub fn aqm_stats(&self) -> Option<AqmStats> {
        lock(&self.net.world).hosts[self.id]
            .aqm
            .as_ref()
            .map(AqmQueue::stats)
    }

    /// Expires idle bindings at the current virtual instant and returns the number of active
    /// bindings on this host's NAT gateway (or `0` if this host is not behind a NAT).
    pub fn nat_bindings(&self) -> usize {
        let now = self.net.runtime.now();
        let mut world = lock(&self.net.world);
        let Some(nat_ip) = world.hosts[self.id].active_nat_ip() else {
            return 0;
        };
        let Some(nat) = world.nat_tables.get_mut(&nat_ip) else {
            return 0;
        };
        nat.expire(now);
        nat.active_bindings()
    }

    /// Expires idle bindings at the current virtual instant and returns cumulative [`NatStats`]
    /// for this host's NAT gateway, or `None` if this host is not behind a NAT.
    pub fn nat_stats(&self) -> Option<NatStats> {
        let now = self.net.runtime.now();
        let mut world = lock(&self.net.world);
        let nat_ip = world.hosts[self.id].active_nat_ip()?;
        let nat = world.nat_tables.get_mut(&nat_ip)?;
        nat.expire(now);
        Some(nat.stats())
    }

    /// Returns cumulative [`LinkStats`] for this host.
    pub fn stats(&self) -> LinkStats {
        let (mut stats, ever) = {
            let world = lock(&self.net.world);
            let host = &world.hosts[self.id];
            (host.stats, host.ever.clone())
        };
        let log = self.net.runtime.net().log();
        for record in log
            .iter()
            .skip(self.net.log_start)
            .filter(|r| ever.contains(&r.from.ip()))
        {
            match record.fate {
                Fate::Delivered(_) => {
                    stats.delivered += 1;
                    stats.delivered_bytes += record.len as u64;
                }
                Fate::QueueFull => stats.queue_drops += 1,
                Fate::Unbound | Fate::Blocked => stats.unroutable += 1,
                _ => {}
            }
        }
        stats
    }

    /// Returns this host as an `Arc<dyn Runtime>` suitable for `PeerDriver::with_runtime`.
    pub fn runtime(&self) -> Arc<dyn Runtime> {
        Arc::new(self.clone())
    }

    fn addresses(&self) -> Vec<IpAddr> {
        lock(&self.net.world).hosts[self.id].addresses.clone()
    }
}

impl Runtime for SimHost {
    fn spawn(&self, future: BoxFuture<'static, ()>) -> Box<dyn JoinHandle> {
        self.net.runtime.spawn(future)
    }

    fn now(&self) -> Instant {
        self.net.runtime.now()
    }

    fn sleep_until(&self, deadline: Instant) -> BoxFuture<'static, ()> {
        self.net.runtime.sleep_until(deadline)
    }

    fn bind_udp(&self, local: SocketAddr) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        self.net.bind_udp_for_host(Some(self.id), local)
    }

    fn bind_udp_multicast(&self, config: &MulticastConfig) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        self.net.bind_udp_multicast_for_host(Some(self.id), config)
    }

    fn listen_tcp(
        &self,
        local: SocketAddr,
        reuse_address: bool,
    ) -> io::Result<Arc<dyn AsyncTcpListener>> {
        self.net.runtime.listen_tcp(local, reuse_address)
    }

    fn connect_tcp(
        &self,
        local: SocketAddr,
        remote: SocketAddr,
        reuse_address: bool,
    ) -> BoxFuture<'static, io::Result<Arc<dyn AsyncTcpStream>>> {
        self.net.runtime.connect_tcp(local, remote, reuse_address)
    }

    fn resolve_host(
        &self,
        host: &str,
        port: u16,
    ) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>> {
        self.net.runtime.resolve_host(host, port)
    }

    fn resolve_records(&self, name: &str, kind: RecordKind) -> BoxFuture<'static, Vec<DnsRecord>> {
        self.net.runtime.resolve_records(name, kind)
    }

    fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
        self.net.runtime.block_on(future);
    }

    fn virtual_clock(&self) -> bool {
        true
    }

    fn interfaces(&self) -> io::Result<Vec<LocalInterface>> {
        Ok(self
            .addresses()
            .into_iter()
            .map(|addr| LocalInterface::new("sim0", addr))
            .collect())
    }

    fn preferred_source(&self, ipv6: bool) -> Option<IpAddr> {
        self.addresses().into_iter().find(|ip| ip.is_ipv6() == ipv6)
    }

    fn route_source(&self, destination: IpAddr) -> Option<IpAddr> {
        self.preferred_source(destination.is_ipv6())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aqm::AqmConfig;

    async fn recv_with_meta(
        sock: &Arc<dyn AsyncUdpSocket>,
        buf: &mut [u8],
    ) -> io::Result<(usize, RecvMeta)> {
        std::future::poll_fn(|cx| {
            let mut meta = [RecvMeta::default()];
            let mut bufs = [IoSliceMut::new(&mut *buf)];
            match sock.poll_recv(cx, &mut bufs, &mut meta) {
                Poll::Ready(Ok(_)) => Poll::Ready(Ok((meta[0].len, meta[0]))),
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }

    async fn send_with_ecn(
        sock: &Arc<dyn AsyncUdpSocket>,
        data: &[u8],
        destination: SocketAddr,
        ecn: Option<EcnCodepoint>,
    ) -> io::Result<usize> {
        let transmit = Transmit {
            destination,
            contents: data,
            traffic_class: ecn.map_or(0, |e| e as u8),
            segment_size: None,
            source: None,
        };
        std::future::poll_fn(|cx| sock.poll_send(cx, &transmit)).await
    }

    fn try_recv_now(sock: &Arc<dyn AsyncUdpSocket>, buf: &mut [u8]) -> Option<(usize, RecvMeta)> {
        let mut meta = [RecvMeta::default()];
        let mut bufs = [IoSliceMut::new(buf)];
        let mut cx = Context::from_waker(Waker::noop());
        match sock.poll_recv(&mut cx, &mut bufs, &mut meta) {
            Poll::Ready(Ok(_)) => Some((meta[0].len, meta[0])),
            _ => None,
        }
    }

    #[test]
    fn simnet_delivers_and_enforces_firewall_and_roaming() {
        run_seeded(7, async {
            let net = SimNet::new(7);
            let a = net.host(&["192.0.2.1"]);
            let b = net.host(&["192.0.2.2"]);

            let addr_a: SocketAddr = "192.0.2.1:5000".parse().unwrap();
            let addr_b: SocketAddr = "192.0.2.2:6000".parse().unwrap();
            let sock_a = a.runtime().bind_udp(addr_a).unwrap();
            let sock_b = b.runtime().bind_udp(addr_b).unwrap();

            sock_a.send_to(b"ping", addr_b).await.unwrap();
            let mut buf = [0u8; 64];
            let (n, from) = sock_b.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"ping");
            assert_eq!(from, addr_a);

            // Firewall blocks UDP on host A -> dropped and counted.
            a.set_profile(LinkProfile::default().with_firewall(FirewallRule::BlockUdp));
            sock_a.send_to(b"blocked", addr_b).await.unwrap();
            assert_eq!(a.stats().firewall_drops, 1);

            // Roaming: A moves to 192.0.2.99; old address becomes unroutable.
            a.set_profile(LinkProfile::default());
            a.set_addresses(&["192.0.2.99"]);
            sock_a.send_to(b"stale-ip", addr_b).await.unwrap();
            assert_eq!(a.stats().unroutable, 1);
        });
    }

    #[test]
    fn nat_endpoint_independent_mapping_filtering_and_expiry() {
        run_seeded(42, async {
            let net = SimNet::new(42);
            let client = net.host(&["192.168.1.10"]);
            let stun = net.host(&["198.51.100.1"]);
            let stranger = net.host(&["198.51.100.99"]);

            let nat_ip: IpAddr = "203.0.113.1".parse().unwrap();
            let mut nat_cfg = NatConfig::new(NatType::EndpointIndependent, nat_ip);
            nat_cfg.binding_timeout = Duration::from_secs(15);
            client.set_profile(LinkProfile::default().with_nat(nat_cfg));

            let c_addr: SocketAddr = "192.168.1.10:5000".parse().unwrap();
            let s_addr: SocketAddr = "198.51.100.1:3478".parse().unwrap();
            let x_addr: SocketAddr = "198.51.100.99:7777".parse().unwrap();
            let sock_c = client.runtime().bind_udp(c_addr).unwrap();
            let sock_s = stun.runtime().bind_udp(s_addr).unwrap();
            let sock_x = stranger.runtime().bind_udp(x_addr).unwrap();

            // Direct send to private IP from public stranger must fail as unroutable.
            sock_x.send_to(b"private-probe", c_addr).await.unwrap();
            net.sleep(Duration::from_millis(50)).await;
            let mut buf = [0u8; 64];
            assert!(try_recv_now(&sock_c, &mut buf).is_none());
            assert_eq!(stranger.stats().unroutable, 1);

            // Client punches out to STUN server -> source translated to external NAT IP:port.
            sock_c.send_to(b"stun-req", s_addr).await.unwrap();
            let (n, ext_from_s) = sock_s.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"stun-req");
            assert_eq!(ext_from_s.ip(), nat_ip);
            assert!(ext_from_s.port() >= nat_cfg.base_port);
            assert_eq!(client.nat_bindings(), 1);

            // Full-cone (EIM/EIF): unsolicited stranger can send to the mapped external address.
            sock_x
                .send_to(b"hello-from-stranger", ext_from_s)
                .await
                .unwrap();
            let (n, meta) = recv_with_meta(&sock_c, &mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"hello-from-stranger");
            assert_eq!(meta.addr, x_addr);
            assert_eq!(meta.dst_ip, Some(c_addr.ip()));

            // Advance virtual clock past binding_timeout (15 s) -> binding expires!
            net.sleep(Duration::from_secs(16)).await;
            assert_eq!(client.nat_bindings(), 0);
            sock_x.send_to(b"after-expiry", ext_from_s).await.unwrap();
            net.sleep(Duration::from_millis(50)).await;
            assert!(try_recv_now(&sock_c, &mut buf).is_none());
            assert_eq!(client.stats().nat_drops, 1);
            let nstats = client.nat_stats().unwrap();
            assert_eq!(nstats.expired_bindings, 1);
            assert_eq!(nstats.inbound_drops, 1);
        });
    }

    #[test]
    fn nat_address_dependent_filters_uncontacted_ip_but_allows_other_port() {
        run_seeded(101, async {
            let net = SimNet::new(101);
            let client = net.host(&["192.168.1.20"]);
            let peer = net.host(&["198.51.100.10"]);
            let stranger = net.host(&["198.51.100.20"]);

            let nat_ip: IpAddr = "203.0.113.2".parse().unwrap();
            client.set_profile(
                LinkProfile::default().with_nat(NatConfig::new(NatType::AddressDependent, nat_ip)),
            );

            let c_addr: SocketAddr = "192.168.1.20:5000".parse().unwrap();
            let p_addr1: SocketAddr = "198.51.100.10:3478".parse().unwrap();
            let p_addr2: SocketAddr = "198.51.100.10:9999".parse().unwrap();
            let x_addr: SocketAddr = "198.51.100.20:3478".parse().unwrap();

            let sock_c = client.runtime().bind_udp(c_addr).unwrap();
            let sock_p1 = peer.runtime().bind_udp(p_addr1).unwrap();
            let sock_p2 = peer.runtime().bind_udp(p_addr2).unwrap();
            let sock_x = stranger.runtime().bind_udp(x_addr).unwrap();

            sock_c.send_to(b"outbound", p_addr1).await.unwrap();
            let mut buf = [0u8; 64];
            let (_, ext_c) = sock_p1.recv_from(&mut buf).await.unwrap();
            assert_eq!(ext_c.ip(), nat_ip);

            // Stranger IP is filtered out.
            sock_x.send_to(b"blocked-stranger", ext_c).await.unwrap();
            net.sleep(Duration::from_millis(50)).await;
            assert!(try_recv_now(&sock_c, &mut buf).is_none());
            assert_eq!(client.stats().nat_drops, 1);

            // Different port on contacted peer IP IS allowed by AddressDependent NAT.
            sock_p2.send_to(b"allowed-other-port", ext_c).await.unwrap();
            let (n, from) = sock_c.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"allowed-other-port");
            assert_eq!(from, p_addr2);
        });
    }

    #[test]
    fn nat_symmetric_allocates_distinct_ports_and_enforces_strict_filtering() {
        run_seeded(202, async {
            let net = SimNet::new(202);
            let client = net.host(&["10.0.0.5"]);
            let peer1 = net.host(&["198.51.100.1"]);
            let peer2 = net.host(&["198.51.100.2"]);

            let nat_ip: IpAddr = "203.0.113.3".parse().unwrap();
            client.set_profile(
                LinkProfile::default().with_nat(NatConfig::new(NatType::Symmetric, nat_ip)),
            );

            let c_addr: SocketAddr = "10.0.0.5:5000".parse().unwrap();
            let p1_a: SocketAddr = "198.51.100.1:3478".parse().unwrap();
            let p1_b: SocketAddr = "198.51.100.1:3479".parse().unwrap();
            let p2: SocketAddr = "198.51.100.2:3478".parse().unwrap();

            let sock_c = client.runtime().bind_udp(c_addr).unwrap();
            let sock_p1a = peer1.runtime().bind_udp(p1_a).unwrap();
            let sock_p1b = peer1.runtime().bind_udp(p1_b).unwrap();
            let sock_p2 = peer2.runtime().bind_udp(p2).unwrap();

            sock_c.send_to(b"to-p1", p1_a).await.unwrap();
            sock_c.send_to(b"to-p2", p2).await.unwrap();
            let mut buf = [0u8; 64];
            let (_, ext1) = sock_p1a.recv_from(&mut buf).await.unwrap();
            let (_, ext2) = sock_p2.recv_from(&mut buf).await.unwrap();
            assert_eq!(ext1.ip(), nat_ip);
            assert_eq!(ext2.ip(), nat_ip);
            assert_ne!(ext1.port(), ext2.port());
            assert_eq!(client.nat_bindings(), 2);

            // Different port on peer1 cannot send to ext1; peer2 cannot send to ext1.
            sock_p1b.send_to(b"wrong-port", ext1).await.unwrap();
            sock_p2.send_to(b"wrong-peer", ext1).await.unwrap();
            net.sleep(Duration::from_millis(50)).await;
            assert!(try_recv_now(&sock_c, &mut buf).is_none());
            assert_eq!(client.stats().nat_drops, 2);

            // Exact matching peer1:3478 -> ext1 succeeds.
            sock_p1a.send_to(b"exact-match", ext1).await.unwrap();
            let (n, from) = sock_c.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"exact-match");
            assert_eq!(from, p1_a);
        });
    }

    #[test]
    fn nat_hairpinning_between_two_hosts_behind_same_nat() {
        run_seeded(303, async {
            let net = SimNet::new(303);
            let a = net.host(&["192.168.1.10"]);
            let b = net.host(&["192.168.1.11"]);
            let stun = net.host(&["198.51.100.1"]);

            let nat_ip: IpAddr = "203.0.113.10".parse().unwrap();
            let nat_cfg = NatConfig::new(NatType::EndpointIndependent, nat_ip);
            a.set_profile(LinkProfile::default().with_nat(nat_cfg));
            b.set_profile(LinkProfile::default().with_nat(nat_cfg));

            let addr_a: SocketAddr = "192.168.1.10:5000".parse().unwrap();
            let addr_b: SocketAddr = "192.168.1.11:5000".parse().unwrap();
            let addr_s: SocketAddr = "198.51.100.1:3478".parse().unwrap();

            let sock_a = a.runtime().bind_udp(addr_a).unwrap();
            let sock_b = b.runtime().bind_udp(addr_b).unwrap();
            let sock_s = stun.runtime().bind_udp(addr_s).unwrap();

            // Both A and B punch out to STUN to discover their external NAT ports.
            sock_a.send_to(b"a-stun", addr_s).await.unwrap();
            sock_b.send_to(b"b-stun", addr_s).await.unwrap();
            let mut buf1 = [0u8; 64];
            let mut buf2 = [0u8; 64];
            let (n1, ext_1) = sock_s.recv_from(&mut buf1).await.unwrap();
            let (n2, ext_2) = sock_s.recv_from(&mut buf2).await.unwrap();
            let (ext_a, ext_b) = if &buf1[..n1] == b"a-stun" {
                assert_eq!(&buf2[..n2], b"b-stun");
                (ext_1, ext_2)
            } else {
                assert_eq!(&buf1[..n1], b"b-stun");
                assert_eq!(&buf2[..n2], b"a-stun");
                (ext_2, ext_1)
            };
            assert_eq!(ext_a.ip(), nat_ip);
            assert_eq!(ext_b.ip(), nat_ip);
            assert_ne!(ext_a.port(), ext_b.port());

            // B sends to A's external mapped address -> hairpins cleanly with B's external source!
            let mut buf = [0u8; 64];
            sock_b.send_to(b"hairpin-hello", ext_a).await.unwrap();
            let (n, from) = sock_a.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"hairpin-hello");
            assert_eq!(from, ext_b);
            assert_eq!(a.nat_stats().unwrap().hairpins, 1);

            // Direct LAN traffic between A and B behind the same NAT bypasses NAT cleanly.
            sock_b.send_to(b"lan-direct", addr_a).await.unwrap();
            let (n, from) = sock_a.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"lan-direct");
            assert_eq!(from, addr_b);

            // Disable hairpinning -> hairpinned packet is dropped.
            let mut no_hairpin = nat_cfg;
            no_hairpin.hairpinning = false;
            b.set_profile(LinkProfile::default().with_nat(no_hairpin));
            sock_b.send_to(b"hairpin-blocked", ext_a).await.unwrap();
            net.sleep(Duration::from_millis(50)).await;
            assert!(try_recv_now(&sock_a, &mut buf).is_none());
            assert_eq!(b.stats().nat_drops, 1);
        });
    }

    #[test]
    fn aqm_combines_with_dynamic_rate_schedule_on_virtual_time() {
        run_seeded(707, async {
            let net = SimNet::new(707);
            let sender = net.host(&["192.0.2.1"]);
            let receiver = net.host(&["192.0.2.2"]);

            // Starts at 10 Mbps (no CE marks for 1250 B bursts), steps down to 500 kbps at 1s.
            let aqm_cfg = AqmConfig::l4s(10_000_000);
            sender.set_profile(
                LinkProfile {
                    delay: Duration::from_millis(5),
                    ..LinkProfile::default()
                }
                .with_aqm(aqm_cfg)
                .with_rate_schedule(vec![(Duration::from_secs(1), Some(500_000))]),
            );

            let s_addr: SocketAddr = "192.0.2.1:5000".parse().unwrap();
            let r_addr: SocketAddr = "192.0.2.2:6000".parse().unwrap();
            let sock_s = sender.runtime().bind_udp(s_addr).unwrap();
            let sock_r = receiver.runtime().bind_udp(r_addr).unwrap();
            let mut buf = [0u8; 2048];

            // At t = 0s (10 Mbps): 1250 B = 1 ms sojourn (< 2 ms threshold) -> stays ECT(1).
            send_with_ecn(&sock_s, &[0x80; 1250], r_addr, Some(EcnCodepoint::Ect1))
                .await
                .unwrap();
            let (_, meta1) = recv_with_meta(&sock_r, &mut buf).await.unwrap();
            assert_eq!(
                meta1.ecn.and_then(EcnCodepoint::from_bits),
                Some(EcnCodepoint::Ect1)
            );
            assert_eq!(sender.aqm_stats().unwrap().ce_marked, 0);

            // Advance to t = 1.5s (500 kbps): 1250 B = 20 ms sojourn (> 10 ms ce_full) -> CE!
            net.sleep(Duration::from_millis(1500)).await;
            send_with_ecn(&sock_s, &[0x80; 1250], r_addr, Some(EcnCodepoint::Ect1))
                .await
                .unwrap();
            let (_, meta2) = recv_with_meta(&sock_r, &mut buf).await.unwrap();
            assert_eq!(
                meta2.ecn.and_then(EcnCodepoint::from_bits),
                Some(EcnCodepoint::Ce)
            );
            assert_eq!(sender.aqm_stats().unwrap().ce_marked, 1);
        });
    }

    #[test]
    fn aqm_queue_sojourn_ecn_ce_marking_and_tail_drop() {
        run_seeded(404, async {
            let net = SimNet::new(404);
            let sender = net.host(&["192.0.2.1"]);
            let receiver = net.host(&["192.0.2.2"]);

            // 1 Mbit/s L4S bottleneck: 1250 bytes = 10 ms serialization.
            // ce_threshold = 2 ms, ce_full = 10 ms, max_queue = 50 ms.
            let mut aqm_cfg = AqmConfig::l4s(1_000_000);
            aqm_cfg.max_queue = Duration::from_millis(50);
            sender.set_profile(
                LinkProfile {
                    delay: Duration::from_millis(5),
                    ..LinkProfile::default()
                }
                .with_aqm(aqm_cfg),
            );

            let s_addr: SocketAddr = "192.0.2.1:5000".parse().unwrap();
            let r_addr: SocketAddr = "192.0.2.2:6000".parse().unwrap();
            let sock_s = sender.runtime().bind_udp(s_addr).unwrap();
            let sock_r = receiver.runtime().bind_udp(r_addr).unwrap();

            let t0 = net.now();
            // Small ECT(1) packet (200 B = 1.6 ms < 2 ms) -> stays ECT(1).
            send_with_ecn(&sock_s, &[0x80; 200], r_addr, Some(EcnCodepoint::Ect1))
                .await
                .unwrap();

            // Burst of 10 x 1250 B ECT(1) packets (= 100 ms of serialization > 50 ms max_queue):
            // first several get ECN-CE marked as sojourn rises past 10 ms, remainder tail-drop!
            for _ in 0..10 {
                send_with_ecn(&sock_s, &[0x80; 1250], r_addr, Some(EcnCodepoint::Ect1))
                    .await
                    .unwrap();
            }

            let aqm_stats = sender.aqm_stats().unwrap();
            assert!(aqm_stats.enqueued >= 4, "stats={aqm_stats:?}");
            assert!(aqm_stats.ce_marked >= 3, "stats={aqm_stats:?}");
            assert!(aqm_stats.dropped >= 4, "stats={aqm_stats:?}");
            assert!(aqm_stats.peak_sojourn > Duration::from_millis(30));
            assert_eq!(sender.stats().ecn_ce_marks, aqm_stats.ce_marked);
            assert_eq!(sender.stats().queue_drops, aqm_stats.dropped);

            // Receive all enqueued packets and verify ECN-CE propagation & growing arrival latency!
            let mut buf = [0u8; 2048];
            let mut arrivals = Vec::new();
            let mut ecn_marks = Vec::new();
            for _ in 0..aqm_stats.enqueued {
                let (_, meta) = recv_with_meta(&sock_r, &mut buf).await.unwrap();
                arrivals.push(net.now().saturating_duration_since(t0));
                ecn_marks.push(meta.ecn.and_then(EcnCodepoint::from_bits));
            }
            // First packet stayed ECT(1); congested packets arrived marked CE.
            assert_eq!(ecn_marks[0], Some(EcnCodepoint::Ect1));
            assert!(
                ecn_marks
                    .iter()
                    .filter(|&&e| e == Some(EcnCodepoint::Ce))
                    .count()
                    >= 3
            );
            // Arrival times grow monotonically with queue sojourn.
            assert!(arrivals.last().unwrap() > arrivals.first().unwrap());
            assert!(*arrivals.last().unwrap() >= Duration::from_millis(40));
        });
    }

    #[test]
    fn dynamic_rate_schedule_advances_automatically_on_virtual_time() {
        run_seeded(505, async {
            let net = SimNet::new(505);
            let sender = net.host(&["192.0.2.1"]);
            let receiver = net.host(&["192.0.2.2"]);

            // 5G (10 Mbps) -> at 2s step down to 3G (100 kbps) -> at 5s ramp back up to 5G (10 Mbps).
            let profile = LinkProfile {
                delay: Duration::from_millis(5),
                queue: Duration::from_millis(150),
                rate_bps: Some(10_000_000),
                ..LinkProfile::default()
            }
            .with_rate_schedule(vec![
                (Duration::from_secs(2), Some(100_000)),
                (Duration::from_secs(5), Some(10_000_000)),
            ]);
            sender.set_profile(profile);

            let s_addr: SocketAddr = "192.0.2.1:5000".parse().unwrap();
            let r_addr: SocketAddr = "192.0.2.2:6000".parse().unwrap();
            let sock_s = sender.runtime().bind_udp(s_addr).unwrap();
            let sock_r = receiver.runtime().bind_udp(r_addr).unwrap();
            let mut buf = [0u8; 2048];

            // Phase 1 (t = 0s, 10 Mbps): 1250 B serializes in 1 ms + 5 ms delay = 6 ms.
            assert_eq!(sender.current_rate_bps(), Some(10_000_000));
            let t1 = net.now();
            sock_s.send_to(&[1u8; 1250], r_addr).await.unwrap();
            sock_r.recv_from(&mut buf).await.unwrap();
            let fast_rtt = net.now().saturating_duration_since(t1);
            assert_eq!(fast_rtt, Duration::from_millis(6));

            // Advance to t = 2.5s WITHOUT calling set_profile()!
            net.sleep(Duration::from_millis(2500)).await;
            assert_eq!(sender.current_rate_bps(), Some(100_000));
            let t2 = net.now();
            // 1250 B at 100 kbps serializes in 100 ms + 5 ms delay = 105 ms.
            sock_s.send_to(&[2u8; 1250], r_addr).await.unwrap();
            sock_r.recv_from(&mut buf).await.unwrap();
            let slow_rtt = net.now().saturating_duration_since(t2);
            assert_eq!(slow_rtt, Duration::from_millis(105));

            // Advance past t = 5s WITHOUT calling set_profile() -> back to 10 Mbps!
            net.sleep(Duration::from_secs(3)).await;
            assert_eq!(sender.current_rate_bps(), Some(10_000_000));
            let t3 = net.now();
            sock_s.send_to(&[3u8; 1250], r_addr).await.unwrap();
            sock_r.recv_from(&mut buf).await.unwrap();
            let recovered_rtt = net.now().saturating_duration_since(t3);
            assert_eq!(recovered_rtt, Duration::from_millis(6));
        });
    }

    #[test]
    fn chaos_clock_skew_duplication_corruption_truncation_and_path_mtu() {
        run_seeded(606, async {
            let net = SimNet::new(606);
            let a = net.host(&["192.0.2.1"]);
            let b = net.host(&["192.0.2.2"]);

            // 1. Per-host clock skew (+50 ms, +100 ppm) vs (-25 ms, -50 ppm).
            a.set_clock_skew(50_000, 100.0);
            b.set_clock_skew(-25_000, -50.0);
            assert_eq!(a.local_elapsed_micros(), 50_000);
            assert_eq!(b.local_elapsed_micros(), -25_000);
            assert_eq!(a.clock_skew_micros(&b), 75_000);

            // After 10 s virtual time: A drifts +1000 µs, B drifts -500 µs -> skew grows by +1500 µs.
            net.sleep(Duration::from_secs(10)).await;
            assert_eq!(a.local_elapsed_micros(), 10_051_000);
            assert_eq!(b.local_elapsed_micros(), 9_974_500);
            assert_eq!(a.clock_skew_micros(&b), 76_500);
            assert_eq!(
                a.local_now().saturating_duration_since(b.local_now()),
                Duration::from_micros(76_500)
            );

            let addr_a: SocketAddr = "192.0.2.1:5000".parse().unwrap();
            let addr_b: SocketAddr = "192.0.2.2:6000".parse().unwrap();
            let sock_a = a.runtime().bind_udp(addr_a).unwrap();
            let sock_b = b.runtime().bind_udp(addr_b).unwrap();
            let mut buf = [0u8; 2048];

            // 2. Packet duplication (100%, 3 ms extra delay).
            a.set_chaos(
                ChaosConfig::new()
                    .with_duplication_rate(1.0)
                    .with_duplication_delay(Duration::from_millis(3)),
            );
            sock_a.send_to(b"dup-payload", addr_b).await.unwrap();
            let (n1, _) = sock_b.recv_from(&mut buf).await.unwrap();
            let t_first = net.now();
            assert_eq!(&buf[..n1], b"dup-payload");
            let (n2, _) = sock_b.recv_from(&mut buf).await.unwrap();
            let t_second = net.now();
            assert_eq!(&buf[..n2], b"dup-payload");
            assert_eq!(
                t_second.saturating_duration_since(t_first),
                Duration::from_millis(3)
            );
            assert_eq!(a.stats().duplicated, 1);

            // 3. Deterministic bit corruption (100%): payload differs by exactly 1 bit.
            a.set_chaos(ChaosConfig::new().with_corruption_rate(1.0));
            let original = b"aead-protected-rtp-packet";
            sock_a.send_to(original, addr_b).await.unwrap();
            let (n, _) = sock_b.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, original.len());
            let flipped_bits: u32 = buf[..n]
                .iter()
                .zip(original.iter())
                .map(|(x, y)| (x ^ y).count_ones())
                .sum();
            assert_eq!(flipped_bits, 1);
            assert_eq!(a.stats().corrupted, 1);

            // 4. Deterministic payload truncation (100%).
            a.set_chaos(
                ChaosConfig::new()
                    .with_truncation_rate(1.0)
                    .with_truncation_min_bytes(4),
            );
            sock_a.send_to(&[0xAB; 64], addr_b).await.unwrap();
            let (n, _) = sock_b.recv_from(&mut buf).await.unwrap();
            assert!((4..64).contains(&n));
            assert_eq!(a.stats().truncated, 1);

            // 5. Path MTU blackholing (1200 B): 1200 B passes, 1201 B is silently dropped!
            a.set_chaos(ChaosConfig::new().with_path_mtu(1200));
            sock_a.send_to(&[0x55; 1201], addr_b).await.unwrap();
            sock_a.send_to(&[0x44; 1200], addr_b).await.unwrap();
            let (n, _) = sock_b.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 1200);
            assert_eq!(buf[0], 0x44);
            assert_eq!(a.stats().mtu_drops, 1);
            assert!(
                net.trace()
                    .iter()
                    .any(|s| s.fate == SentFate::MtuExceeded && s.len == 1201)
            );
        });
    }

    #[test]
    fn identical_seed_produces_byte_identical_traces_and_metrics() {
        #[derive(Debug, PartialEq)]
        struct RunSnapshot {
            trace: Vec<Sent>,
            packet_trace: Vec<PacketTrace>,
            stats: LinkStats,
            aqm: AqmStats,
            nat: NatStats,
            received: Vec<Vec<u8>>,
        }

        fn run_scenario(seed: u64) -> RunSnapshot {
            run_seeded(seed, async {
                let net = SimNet::new(seed);
                let client = net.host(&["192.168.10.5"]);
                let server = net.host(&["198.51.100.5"]);

                let nat_ip: IpAddr = "203.0.113.77".parse().unwrap();
                let mut aqm_cfg = AqmConfig::l4s(500_000);
                aqm_cfg.max_queue = Duration::from_millis(80);
                client.set_profile(
                    LinkProfile {
                        loss: 0.05,
                        delay: Duration::from_millis(12),
                        jitter: Duration::from_millis(8),
                        reorder: true,
                        ..LinkProfile::default()
                    }
                    .with_nat(NatConfig::new(NatType::Symmetric, nat_ip))
                    .with_aqm(aqm_cfg)
                    .with_rate_schedule(vec![(Duration::from_millis(200), Some(250_000))]),
                );
                client.set_chaos(
                    ChaosConfig::new()
                        .with_clock_offset_micros(12_345)
                        .with_clock_drift_ppm(42.5)
                        .with_duplication_rate(0.15)
                        .with_corruption_rate(0.10)
                        .with_truncation_rate(0.10)
                        .with_path_mtu(1100),
                );

                let c_addr: SocketAddr = "192.168.10.5:5000".parse().unwrap();
                let s_addr: SocketAddr = "198.51.100.5:6000".parse().unwrap();
                let sock_c = client.runtime().bind_udp(c_addr).unwrap();
                let sock_s = server.runtime().bind_udp(s_addr).unwrap();

                let received = Arc::new(Mutex::new(Vec::new()));
                let received_bg = received.clone();
                let _reader = net.spawn(async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let (n, meta) = recv_with_meta(&sock_s, &mut buf).await.unwrap();
                        let mut rec = Vec::with_capacity(n + 3);
                        rec.extend_from_slice(&meta.addr.port().to_be_bytes());
                        rec.push(meta.ecn.unwrap_or(0));
                        rec.extend_from_slice(&buf[..n]);
                        received_bg.lock().unwrap().push(rec);
                    }
                });

                for i in 0u32..40 {
                    let len = if i % 10 == 0 { 1200 } else { 600 };
                    let mut pkt = vec![0x80u8; len];
                    pkt[2..6].copy_from_slice(&i.to_be_bytes());
                    send_with_ecn(&sock_c, &pkt, s_addr, Some(EcnCodepoint::Ect1))
                        .await
                        .unwrap();
                    if i % 5 == 0 {
                        net.sleep(Duration::from_millis(50)).await;
                    }
                }
                net.sleep(Duration::from_millis(500)).await;

                let rx = received.lock().unwrap().clone();
                RunSnapshot {
                    trace: net.trace(),
                    packet_trace: net.packet_trace(),
                    stats: client.stats(),
                    aqm: client.aqm_stats().unwrap(),
                    nat: client.nat_stats().unwrap(),
                    received: rx,
                }
            })
        }

        let run1 = run_scenario(0xDEAD_BEEF);
        let run2 = run_scenario(0xDEAD_BEEF);
        assert_eq!(run1, run2);
        // Sanity check that the scenario actually exercised every subsystem.
        assert!(run1.stats.mtu_drops > 0);
        assert!(run1.stats.delivered > 0);
        assert!(run1.aqm.enqueued > 0);
        assert!(run1.nat.outbound_translations > 0);
        assert!(!run1.received.is_empty());

        // Different seed produces different random draws / external port.
        let run3 = run_scenario(0xCAFE_BABE);
        assert_ne!(run1.trace, run3.trace);
    }
}
