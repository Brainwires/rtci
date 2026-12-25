//! NAT (RFC 4787) and firewall simulation models for deterministic virtual networks.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// RFC 4787 NAT mapping & filtering behavior.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NatType {
    /// No address translation; host is directly routable.
    #[default]
    None,
    /// Full-cone / Endpoint-Independent Mapping & Filtering: one external port per internal
    /// socket; any external peer can send back to that external port once mapped.
    EndpointIndependent,
    /// Address-Dependent Filtering (restricted cone): one external port per internal socket;
    /// inbound packets are accepted only from external IPs the internal socket previously
    /// sent to.
    AddressDependent,
    /// Symmetric NAT (Address- and Port-Dependent Mapping & Filtering): allocates a distinct
    /// external port for each `(internal_socket, remote_socket)` pair; inbound packets must
    /// match the exact remote `(ip, port)` the internal socket contacted.
    Symmetric,
}

/// Firewall policy applied to a simulated host's traffic.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FirewallRule {
    /// Allow all UDP and TCP traffic.
    #[default]
    AllowAll,
    /// Drop all UDP datagrams (forces ICE-TCP or TURN-TCP / TURN-TLS).
    BlockUdp,
    /// Drop unsolicited inbound UDP packets unless the host previously sent to that peer.
    AllowOutboundOnly,
}

/// Configuration for a simulated NAT gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatConfig {
    /// NAT mapping/filtering behavior.
    pub nat_type: NatType,
    /// Public external IP address assigned to translated packets.
    pub external_ip: IpAddr,
    /// Starting ephemeral external port (wraps within `base_port..=65000`).
    pub base_port: u16,
    /// Idle lifetime after which an unused binding expires.
    pub binding_timeout: Duration,
    /// Whether hairpinning (routing traffic addressed to `external_ip` back to an internal
    /// host behind the same NAT) is permitted.
    pub hairpinning: bool,
}

impl NatConfig {
    /// Creates a NAT configuration with default 30 s binding timeout, base port 40000, and
    /// hairpinning enabled.
    pub fn new(nat_type: NatType, external_ip: IpAddr) -> Self {
        Self {
            nat_type,
            external_ip,
            base_port: 40_000,
            binding_timeout: Duration::from_secs(30),
            hairpinning: true,
        }
    }
}

/// Cumulative statistics for a [`NatTable`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct NatStats {
    /// Total outbound packets translated through this NAT.
    pub outbound_translations: u64,
    /// Total inbound packets permitted and reverse-translated by this NAT.
    pub inbound_translations: u64,
    /// Total inbound or hairpinned packets dropped by NAT filtering / hairpin policy.
    pub inbound_drops: u64,
    /// Total bindings expired due to `binding_timeout`.
    pub expired_bindings: u64,
    /// Total hairpinned packets routed between hosts behind this NAT.
    pub hairpins: u64,
    /// Currently active NAT bindings.
    pub active_bindings: usize,
}

#[derive(Debug, Clone)]
struct Binding {
    internal: SocketAddr,
    external_port: u16,
    last_used: Instant,
    /// Remote IPs contacted (used for `AddressDependent` filtering).
    allowed_ips: Vec<IpAddr>,
    /// Exact remote socket (used for `Symmetric` mapping/filtering).
    symmetric_remote: Option<SocketAddr>,
}

/// Stateful deterministic NAT translation table (no wall-clock calls; all timestamps are
/// injected via `now: Instant`).
#[derive(Debug, Clone)]
pub struct NatTable {
    config: NatConfig,
    next_port: u16,
    bindings: BTreeMap<u16, Binding>,
    outbound_translations: u64,
    inbound_translations: u64,
    inbound_drops: u64,
    expired_bindings: u64,
    hairpins: u64,
}

impl NatTable {
    /// Creates a new empty [`NatTable`].
    pub fn new(config: NatConfig) -> Self {
        Self {
            next_port: config.base_port.max(1024),
            config,
            bindings: BTreeMap::new(),
            outbound_translations: 0,
            inbound_translations: 0,
            inbound_drops: 0,
            expired_bindings: 0,
            hairpins: 0,
        }
    }

    /// Creates a new empty [`NatTable`] whose starting external port is chosen deterministically
    /// within `config.base_port.max(1024)..=65000` from `seed`.
    pub fn with_seed(config: NatConfig, seed: u64) -> Self {
        let base = config.base_port.max(1024);
        let span = u64::from(65_000u16.saturating_sub(base)) + 1;
        // SplitMix64 mixing so nearby seeds spread across the ephemeral port range.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let offset = (z % span) as u16;
        Self {
            next_port: base.saturating_add(offset),
            config,
            bindings: BTreeMap::new(),
            outbound_translations: 0,
            inbound_translations: 0,
            inbound_drops: 0,
            expired_bindings: 0,
            hairpins: 0,
        }
    }

    /// Returns the NAT configuration.
    pub fn config(&self) -> NatConfig {
        self.config
    }

    /// Updates mutable NAT policy parameters (such as `binding_timeout` and `hairpinning`)
    /// without clearing active bindings.
    pub fn set_config(&mut self, config: NatConfig) {
        self.config = config;
    }

    /// Removes all bindings idle longer than `binding_timeout` at `now`.
    pub fn expire(&mut self, now: Instant) {
        let timeout = self.config.binding_timeout;
        let before = self.bindings.len();
        self.bindings
            .retain(|_, b| now.saturating_duration_since(b.last_used) <= timeout);
        self.expired_bindings += (before - self.bindings.len()) as u64;
    }

    /// Translates an outbound packet from `internal_src` destined for `remote_dst`, creating
    /// or refreshing a binding at `now`. Returns the public translated source [`SocketAddr`].
    pub fn translate_outbound(
        &mut self,
        now: Instant,
        internal_src: SocketAddr,
        remote_dst: SocketAddr,
    ) -> SocketAddr {
        self.expire(now);
        match self.config.nat_type {
            NatType::None => internal_src,
            NatType::EndpointIndependent | NatType::AddressDependent => {
                self.outbound_translations += 1;
                if let Some(binding) = self
                    .bindings
                    .values_mut()
                    .find(|b| b.internal == internal_src)
                {
                    binding.last_used = now;
                    if !binding.allowed_ips.contains(&remote_dst.ip()) {
                        binding.allowed_ips.push(remote_dst.ip());
                    }
                    return SocketAddr::new(self.config.external_ip, binding.external_port);
                }
                let port = self.alloc_port();
                self.bindings.insert(
                    port,
                    Binding {
                        internal: internal_src,
                        external_port: port,
                        last_used: now,
                        allowed_ips: vec![remote_dst.ip()],
                        symmetric_remote: None,
                    },
                );
                SocketAddr::new(self.config.external_ip, port)
            }
            NatType::Symmetric => {
                self.outbound_translations += 1;
                if let Some(binding) = self
                    .bindings
                    .values_mut()
                    .find(|b| b.internal == internal_src && b.symmetric_remote == Some(remote_dst))
                {
                    binding.last_used = now;
                    return SocketAddr::new(self.config.external_ip, binding.external_port);
                }
                let port = self.alloc_port();
                self.bindings.insert(
                    port,
                    Binding {
                        internal: internal_src,
                        external_port: port,
                        last_used: now,
                        allowed_ips: vec![remote_dst.ip()],
                        symmetric_remote: Some(remote_dst),
                    },
                );
                SocketAddr::new(self.config.external_ip, port)
            }
        }
    }

    /// Translates an inbound packet from `remote_src` addressed to `external_dst`.
    /// Returns `Some(internal_dst)` if permitted by the NAT's filtering rules, or `None` if
    /// dropped.
    pub fn translate_inbound(
        &mut self,
        now: Instant,
        remote_src: SocketAddr,
        external_dst: SocketAddr,
    ) -> Option<SocketAddr> {
        self.expire(now);
        if self.config.nat_type == NatType::None {
            return Some(external_dst);
        }
        if external_dst.ip() != self.config.external_ip {
            self.inbound_drops += 1;
            return None;
        }
        let Some(binding) = self.bindings.get_mut(&external_dst.port()) else {
            self.inbound_drops += 1;
            return None;
        };
        let allowed = match self.config.nat_type {
            NatType::None | NatType::EndpointIndependent => true,
            NatType::AddressDependent => binding.allowed_ips.contains(&remote_src.ip()),
            NatType::Symmetric => binding.symmetric_remote == Some(remote_src),
        };
        if allowed {
            binding.last_used = now;
            self.inbound_translations += 1;
            Some(binding.internal)
        } else {
            self.inbound_drops += 1;
            None
        }
    }

    /// Looks up the internal socket currently mapped to `external_port`, if any (without
    /// refreshing or filtering).
    pub fn lookup_internal(&self, external_port: u16) -> Option<SocketAddr> {
        self.bindings.get(&external_port).map(|b| b.internal)
    }

    /// Records a hairpinned packet routed through this NAT.
    pub fn record_hairpin(&mut self) {
        self.hairpins += 1;
    }

    /// Records an inbound or hairpinned packet dropped by policy (e.g. disabled hairpinning).
    pub fn record_inbound_drop(&mut self) {
        self.inbound_drops += 1;
    }

    /// Active number of NAT bindings.
    pub fn active_bindings(&self) -> usize {
        self.bindings.len()
    }

    /// Snapshot of cumulative [`NatStats`].
    pub fn stats(&self) -> NatStats {
        NatStats {
            outbound_translations: self.outbound_translations,
            inbound_translations: self.inbound_translations,
            inbound_drops: self.inbound_drops,
            expired_bindings: self.expired_bindings,
            hairpins: self.hairpins,
            active_bindings: self.bindings.len(),
        }
    }

    fn alloc_port(&mut self) -> u16 {
        for _ in 0..25_000 {
            let p = self.next_port;
            self.next_port = if self.next_port >= 65_000 {
                self.config.base_port.max(1024)
            } else {
                self.next_port + 1
            };
            if !self.bindings.contains_key(&p) {
                return p;
            }
        }
        self.next_port
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_independent_reuses_port_and_accepts_any_remote() {
        let now = Instant::now();
        let pub_ip: IpAddr = "203.0.113.1".parse().unwrap();
        let mut nat = NatTable::new(NatConfig::new(NatType::EndpointIndependent, pub_ip));
        let internal: SocketAddr = "192.168.1.10:5000".parse().unwrap();
        let peer1: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let peer2: SocketAddr = "198.51.100.2:9000".parse().unwrap();

        let ext1 = nat.translate_outbound(now, internal, peer1);
        let ext2 = nat.translate_outbound(now, internal, peer2);
        assert_eq!(ext1, ext2);
        // Unsolicited third peer can reach the mapped external port.
        let peer3: SocketAddr = "198.51.100.99:1234".parse().unwrap();
        assert_eq!(nat.translate_inbound(now, peer3, ext1), Some(internal));
    }

    #[test]
    fn address_dependent_blocks_uncontacted_ip_but_allows_new_port_on_contacted_ip() {
        let now = Instant::now();
        let pub_ip: IpAddr = "203.0.113.2".parse().unwrap();
        let mut nat = NatTable::new(NatConfig::new(NatType::AddressDependent, pub_ip));
        let internal: SocketAddr = "192.168.1.11:5000".parse().unwrap();
        let peer1: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let peer1_other_port: SocketAddr = "198.51.100.1:9999".parse().unwrap();
        let stranger: SocketAddr = "198.51.100.2:3478".parse().unwrap();

        let ext = nat.translate_outbound(now, internal, peer1);
        assert_eq!(
            nat.translate_inbound(now, peer1_other_port, ext),
            Some(internal)
        );
        assert_eq!(nat.translate_inbound(now, stranger, ext), None);
    }

    #[test]
    fn symmetric_nat_allocates_distinct_ports_and_expires_bindings() {
        let now = Instant::now();
        let pub_ip: IpAddr = "203.0.113.3".parse().unwrap();
        let mut nat = NatTable::new(NatConfig::new(NatType::Symmetric, pub_ip));
        let internal: SocketAddr = "192.168.1.12:5000".parse().unwrap();
        let peer1: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let peer2: SocketAddr = "198.51.100.2:3478".parse().unwrap();

        let ext1 = nat.translate_outbound(now, internal, peer1);
        let ext2 = nat.translate_outbound(now, internal, peer2);
        assert_ne!(ext1.port(), ext2.port());
        assert_eq!(nat.translate_inbound(now, peer1, ext1), Some(internal));
        assert_eq!(nat.translate_inbound(now, peer2, ext1), None);

        // After 31 s idle, binding expires.
        let later = now + Duration::from_secs(31);
        assert_eq!(nat.translate_inbound(later, peer1, ext1), None);
        assert_eq!(nat.active_bindings(), 0);
        assert_eq!(nat.stats().expired_bindings, 2);
    }

    #[test]
    fn seeded_nat_table_is_deterministic_within_port_range() {
        let now = Instant::now();
        let cfg = NatConfig::new(NatType::EndpointIndependent, "203.0.113.9".parse().unwrap());
        let internal: SocketAddr = "192.168.1.50:5000".parse().unwrap();
        let peer: SocketAddr = "198.51.100.1:3478".parse().unwrap();

        let mut nat1 = NatTable::with_seed(cfg, 12345);
        let mut nat2 = NatTable::with_seed(cfg, 12345);
        let mut nat3 = NatTable::with_seed(cfg, 54321);

        let ext1 = nat1.translate_outbound(now, internal, peer);
        let ext2 = nat2.translate_outbound(now, internal, peer);
        let ext3 = nat3.translate_outbound(now, internal, peer);
        assert_eq!(ext1, ext2);
        assert_ne!(ext1, ext3);
        assert!((cfg.base_port..=65_000).contains(&ext1.port()));
    }
}
