//! Virtual-time [`SimNet`] and [`SimHost`] backed by `rtci-stream-driver`'s [`MockRuntime`]
//! (feature `mock-runtime`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rtci_stream_driver::runtime::mock::{Fate, LinkConfig, MockDatagram};
use rtci_stream_driver::runtime::{
    AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, BoxFuture, JoinHandle, LocalInterface,
    MockRuntime, MulticastConfig, Runtime,
};
use shared::stream::{DnsRecord, RecordKind};

use crate::aqm::BurstLossState;
use crate::nat::FirewallRule;
use crate::{
    Dropper, LinkProfile, LinkStats, Sent, SentFate, Wire, dtls_client_hello, dtls_server_hello,
    stun_has_software,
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

struct Host {
    addresses: Vec<IpAddr>,
    ever: Vec<IpAddr>,
    profile: LinkProfile,
    burst: Option<BurstLossState>,
    outbound_peers: HashSet<SocketAddr>,
    stats: LinkStats,
}

struct World {
    hosts: Vec<Host>,
    rng: u64,
    trace: Vec<Sent>,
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

    fn pass(&mut self, datagram: &MockDatagram<'_>) -> bool {
        let fate = self.decide(datagram);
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
        matches!(sent.fate, SentFate::Passed | SentFate::Foreign)
    }

    fn decide(&mut self, datagram: &MockDatagram<'_>) -> SentFate {
        let Some(id) = self.sender(datagram.from.ip()) else {
            return SentFate::Foreign;
        };
        let size = datagram.data.len() as u64;
        {
            let stats = &mut self.hosts[id].stats;
            stats.sent += 1;
            stats.sent_bytes += size;
            if datagram
                .data
                .first()
                .is_some_and(|b| (128..=191).contains(b))
            {
                stats.sent_rtp_or_rtcp += 1;
            }
            if let Some(software) = stun_has_software(datagram.data) {
                stats.sent_stun += 1;
                if software {
                    stats.sent_stun_with_software += 1;
                }
            }
            if dtls_client_hello(datagram.data) {
                stats.sent_dtls_client_hello_datagrams += 1;
            }
            if let Some(hello) = dtls_server_hello(datagram.data) {
                if hello.hello_retry {
                    stats.sent_dtls_hello_retry_requests += 1;
                } else {
                    stats.sent_dtls_server_hellos += 1;
                    stats.last_dtls_key_share_group = hello.key_share_group;
                }
            }
        }

        // Firewall checks on sender and receiver.
        if self.hosts[id].profile.firewall == FirewallRule::BlockUdp {
            self.hosts[id].stats.firewall_drops += 1;
            return SentFate::FirewallBlocked;
        }
        self.hosts[id].outbound_peers.insert(datagram.to);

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
}

fn lock(world: &Mutex<World>) -> MutexGuard<'_, World> {
    world.lock().unwrap_or_else(|e| e.into_inner())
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
    /// Creates a new simulated network whose random loss draws follow `seed`, bound to the
    /// thread-local [`MockRuntime`] started by [`run`] or [`run_seeded`].
    pub fn new(seed: u64) -> Self {
        let runtime = current();
        Self::with_runtime(runtime, seed)
    }

    /// Creates a new simulated network on an explicit [`MockRuntime`].
    pub fn with_runtime(runtime: MockRuntime, seed: u64) -> Self {
        let world = Arc::new(Mutex::new(World {
            hosts: Vec::new(),
            rng: seed,
            trace: Vec::new(),
            start: runtime.now(),
            dropper: None,
        }));
        let filtered = world.clone();
        let net = runtime.net();
        net.set_filter(Box::new(move |datagram| lock(&filtered).pass(datagram)));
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
                burst: None,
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

    /// Installs or clears a custom datagram dropper predicate.
    pub fn drop_when(&self, dropper: Option<Dropper>) {
        lock(&self.world).dropper = dropper;
    }

    /// Returns a snapshot of every datagram observed on this network in send order.
    pub fn trace(&self) -> Vec<Sent> {
        lock(&self.world).trace.clone()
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
        Arc::new(self.runtime.clone())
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
    /// Updates this host's uplink [`LinkProfile`] (including burst loss, firewall, rate cap).
    pub fn set_profile(&self, profile: LinkProfile) {
        {
            let mut world = lock(&self.net.world);
            let host = &mut world.hosts[self.id];
            host.burst = profile.burst_loss.map(BurstLossState::new);
            host.profile = profile;
        }
        self.net.update_links();
    }

    /// Returns this host's current [`LinkProfile`].
    pub fn profile(&self) -> LinkProfile {
        lock(&self.net.world).hosts[self.id].profile.clone()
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
        self.net.runtime.bind_udp(local)
    }

    fn bind_udp_multicast(&self, config: &MulticastConfig) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        self.net.runtime.bind_udp_multicast(config)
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

    #[test]
    fn simnet_delivers_and_enforces_firewall_and_roaming() {
        run_seeded(7, async {
            let net = SimNet::new(7);
            let a = net.host(&["10.0.0.1"]);
            let b = net.host(&["10.0.0.2"]);

            let sock_a = a
                .runtime()
                .bind_udp("10.0.0.1:5000".parse().unwrap())
                .unwrap();
            let sock_b = b
                .runtime()
                .bind_udp("10.0.0.2:6000".parse().unwrap())
                .unwrap();

            sock_a
                .send_to(b"ping", "10.0.0.2:6000".parse().unwrap())
                .await
                .unwrap();
            let mut buf = [0u8; 64];
            let (n, from) = sock_b.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"ping");
            assert_eq!(from, "10.0.0.1:5000".parse().unwrap());

            // Firewall blocks UDP on host A -> dropped and counted.
            a.set_profile(LinkProfile::default().with_firewall(FirewallRule::BlockUdp));
            sock_a
                .send_to(b"blocked", "10.0.0.2:6000".parse().unwrap())
                .await
                .unwrap();
            assert_eq!(a.stats().firewall_drops, 1);

            // Roaming: A moves to 10.0.0.99; old address becomes unroutable.
            a.set_profile(LinkProfile::default());
            a.set_addresses(&["10.0.0.99"]);
            sock_a
                .send_to(b"stale-ip", "10.0.0.2:6000".parse().unwrap())
                .await
                .unwrap();
            assert_eq!(a.stats().unroutable, 1);
        });
    }
}
