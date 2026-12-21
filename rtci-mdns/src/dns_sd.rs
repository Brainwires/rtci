//! Sans-I/O RFC 6763 DNS-Based Service Discovery (DNS-SD) over mDNS (RFC 6762).
//!
//! Provides PTR/SRV/TXT/A/AAAA wire encoding and decoding plus a deterministic,
//! runtime-agnostic [`DnsSdAgent`] implementing [`sansio::Protocol`] for zero-config
//! LAN service advertisement and browsing (for example, `_rtci-terminal._udp.local.`).
//!
//! All time-dependent decisions use caller-supplied [`std::time::Instant`] timestamps so discovery,
//! retry backoff, goodbyes, and TTL expiry can be tested deterministically in virtual time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use sansio::Protocol;
use shared::{TaggedBytesMut, TransportContext, TransportProtocol};

use crate::error::{Error, Result};
use crate::message::header::HeaderInternal;
use crate::message::name::Name;
use crate::proto::wire::{
    CLASS_IN, CLASS_TOP_BIT, FLAGS_QUERY, FLAGS_RESPONSE, MAX_INBOUND_MESSAGE,
    MAX_MESSAGE_QUESTIONS, MAX_MESSAGE_RECORDS, TYPE_A, TYPE_AAAA, TYPE_ANY, TYPE_OPT,
};
use crate::proto::{MDNS_DEST_ADDR, MDNS_PORT};

/// DNS resource record type for PTR (RFC 1035).
pub const TYPE_PTR: u16 = 12;
/// DNS resource record type for TXT (RFC 1035 / RFC 6763 §6).
pub const TYPE_TXT: u16 = 16;
/// DNS resource record type for SRV (RFC 2782).
pub const TYPE_SRV: u16 = 33;

/// Default TTL in seconds for advertised DNS-SD service records (RFC 6762 §10).
pub const DEFAULT_SERVICE_TTL_SECS: u32 = 120;

/// Maximum number of locally advertised services held by a [`DnsSdAgent`].
pub const MAX_ADVERTISED_SERVICES: usize = 64;

/// Maximum number of discovered remote services cached by a [`DnsSdAgent`].
pub const MAX_DISCOVERED_SERVICES: usize = 256;

/// Maximum length in bytes of a single RFC 6763 TXT record `<key>=<value>` character-string.
pub const MAX_TXT_STRING_LEN: usize = 255;

/// Initial interval between browse query retries (RFC 6762 §5.2).
const INITIAL_BROWSE_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum interval between browse query retries (RFC 6762 §5.2).
const MAX_BROWSE_INTERVAL: Duration = Duration::from_secs(3600);

/// Maximum cached TTL accepted from remote peers (75 minutes, RFC 6762 §10).
const MAX_REMOTE_TTL_SECS: u32 = 75 * 60;

/// Announcement schedule offsets (RFC 6762 §8.3: initial, +1s, +2s).
const ANNOUNCE_INTERVALS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

/// Describes a DNS-SD service instance (RFC 6763) advertised or discovered on the local link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInstance {
    /// Human-readable instance label (e.g., `"Alex Mac Mainframe"`).
    pub instance_name: String,
    /// Service type with domain and trailing dot (e.g., `"_rtci-terminal._udp.local."`).
    pub service_type: String,
    /// Target host name with trailing dot (e.g., `"mainframe.local."`).
    pub host_name: String,
    /// Service port (SRV `port`).
    pub port: u16,
    /// SRV priority (lower is preferred; default `0`).
    pub priority: u16,
    /// SRV weight for equal-priority tie-breaking (default `0`).
    pub weight: u16,
    /// Resolved host IPv4 / IPv6 addresses (`A` / `AAAA`).
    pub addresses: Vec<IpAddr>,
    /// RFC 6763 TXT key-value metadata (`None` represents a valueless boolean attribute key).
    pub txt: BTreeMap<String, Option<String>>,
    /// Advertised or remaining TTL in seconds.
    pub ttl: u32,
}

impl ServiceInstance {
    /// Creates a new service instance with normalized trailing dots and default TTL (`120` s).
    #[must_use]
    pub fn new(
        instance_name: impl Into<String>,
        service_type: impl Into<String>,
        host_name: impl Into<String>,
        port: u16,
        addresses: Vec<IpAddr>,
    ) -> Self {
        Self {
            instance_name: instance_name.into(),
            service_type: normalize_dns_name(&service_type.into()),
            host_name: normalize_dns_name(&host_name.into()),
            port,
            priority: 0,
            weight: 0,
            addresses,
            txt: BTreeMap::new(),
            ttl: DEFAULT_SERVICE_TTL_SECS,
        }
    }

    /// Inserts a `key=value` TXT attribute and returns `self` for chaining.
    #[must_use]
    pub fn with_txt(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.txt.insert(key.into(), Some(value.into()));
        self
    }

    /// Inserts a valueless boolean TXT attribute (`key`) and returns `self` for chaining.
    #[must_use]
    pub fn with_txt_flag(mut self, key: impl Into<String>) -> Self {
        self.txt.insert(key.into(), None);
        self
    }

    /// Overrides the advertised TTL in seconds.
    #[must_use]
    pub fn with_ttl(mut self, ttl: u32) -> Self {
        self.ttl = ttl;
        self
    }

    /// Returns the fully qualified service instance name (`"<instance>.<service_type>"`).
    #[must_use]
    pub fn full_name(&self) -> String {
        let st = normalize_dns_name(&self.service_type);
        format!("{}.{}", self.instance_name, st)
    }

    /// Performs a case-insensitive RFC 6763 §6.4 TXT key lookup.
    #[must_use]
    pub fn txt_get(&self, key: &str) -> Option<&str> {
        self.txt.iter().find_map(|(k, v)| {
            if k.eq_ignore_ascii_case(key) {
                v.as_deref()
            } else {
                None
            }
        })
    }

    /// Validates instance label, DNS name bounds, and RFC 6763 TXT character-string lengths.
    pub fn validate(&self) -> Result<()> {
        if self.instance_name.is_empty() || self.instance_name.contains('.') {
            return Err(Error::ErrZeroSegLen);
        }
        if self.instance_name.len() > 63 {
            return Err(Error::ErrSegTooLong);
        }
        let full = self.full_name();
        validate_dns_name(&normalize_dns_name(&self.service_type))?;
        validate_dns_name(&normalize_dns_name(&self.host_name))?;
        validate_dns_name(&full)?;
        let _ = encode_txt_strings(&self.txt)?;
        Ok(())
    }
}

/// Events emitted by [`DnsSdAgent`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DnsSdEvent {
    /// A new service instance matching an active browse type was discovered and resolved.
    ServiceDiscovered(ServiceInstance),
    /// A previously discovered service instance changed its host, port, addresses, or TXT metadata.
    ServiceUpdated(ServiceInstance),
    /// A discovered service instance sent a `TTL = 0` Goodbye or expired from the cache.
    ServiceRemoved {
        /// Service type (e.g., `"_rtci-terminal._udp.local."`).
        service_type: String,
        /// Fully qualified service instance name.
        full_name: String,
    },
}

/// Decoded DNS-SD resource record payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsSdRdata {
    /// PTR target domain name (with trailing dot).
    Ptr(String),
    /// SRV record payload.
    Srv {
        /// Priority (lower preferred).
        priority: u16,
        /// Weight for equal priorities.
        weight: u16,
        /// Target port.
        port: u16,
        /// Target host name (with trailing dot).
        target: String,
    },
    /// TXT record character strings.
    Txt(Vec<String>),
    /// Host IPv4 (`A`) or IPv6 (`AAAA`) address.
    Addr(IpAddr),
}

/// Decoded question inside a DNS-SD mDNS packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsSdQuestion {
    /// Queried domain name with trailing dot.
    pub name: String,
    /// Lowercase ASCII comparison key.
    pub key: String,
    /// DNS QTYPE (`TYPE_PTR`, `TYPE_SRV`, `TYPE_TXT`, `TYPE_A`, `TYPE_AAAA`, `TYPE_ANY`).
    pub typ: u16,
    /// DNS QCLASS without unicast-response bit.
    pub class: u16,
    /// Whether the RFC 6762 §5.4 unicast-response (`QU`) bit was set.
    pub unicast: bool,
}

/// Decoded resource record inside a DNS-SD mDNS packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsSdRecord {
    /// Owner domain name with trailing dot.
    pub name: String,
    /// Lowercase ASCII comparison key.
    pub key: String,
    /// Record type.
    pub typ: u16,
    /// Record class without cache-flush bit.
    pub class: u16,
    /// Whether the RFC 6762 §10.2 cache-flush bit was set.
    pub flush: bool,
    /// Record TTL in seconds (`0` indicates an RFC 6762 §10.1 Goodbye).
    pub ttl: u32,
    /// Parsed record payload.
    pub rdata: DnsSdRdata,
}

/// Decoded DNS-SD mDNS message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsSdMessage {
    /// `true` for a DNS response (`QR = 1`), `false` for a query (`QR = 0`).
    pub is_response: bool,
    /// Transaction ID (0 for multicast mDNS; non-zero for legacy unicast).
    pub id: u16,
    /// Questions in the message.
    pub questions: Vec<DnsSdQuestion>,
    /// Resource records across answer, authority, and additional sections.
    pub records: Vec<DnsSdRecord>,
}

/// Normalizes a DNS name to always end with a single trailing dot.
#[must_use]
pub fn normalize_dns_name(name: &str) -> String {
    if name.ends_with('.') {
        name.to_owned()
    } else {
        format!("{name}.")
    }
}

fn validate_dns_name(name: &str) -> Result<()> {
    let body = name.strip_suffix('.').ok_or(Error::ErrNonCanonicalName)?;
    if body.is_empty() {
        return Err(Error::ErrZeroSegLen);
    }
    if name.len() > 254 {
        return Err(Error::ErrResTooLong);
    }
    for label in body.split('.') {
        if label.is_empty() {
            return Err(Error::ErrZeroSegLen);
        }
        if label.len() > 63 {
            return Err(Error::ErrSegTooLong);
        }
    }
    Ok(())
}

/// Encodes an RFC 6763 TXT key-value map into validated character-strings (`<= 255` bytes each).
///
/// An empty map encodes as a single empty string `[""]` per RFC 6763 §6.1.
pub fn encode_txt_strings(txt: &BTreeMap<String, Option<String>>) -> Result<Vec<String>> {
    if txt.is_empty() {
        return Ok(vec![String::new()]);
    }
    let mut out = Vec::with_capacity(txt.len());
    for (k, v) in txt {
        if k.is_empty() || k.contains('=') || !k.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
            return Err(Error::ErrZeroSegLen);
        }
        let s = match v {
            Some(val) => format!("{k}={val}"),
            None => k.clone(),
        };
        if s.len() > MAX_TXT_STRING_LEN {
            return Err(Error::ErrStringTooLong);
        }
        out.push(s);
    }
    Ok(out)
}

/// Decodes RFC 6763 TXT character-strings into a key-value map (RFC 6763 §6.3).
#[must_use]
pub fn decode_txt_strings(strings: &[String]) -> BTreeMap<String, Option<String>> {
    let mut map = BTreeMap::new();
    for s in strings {
        if s.is_empty() {
            continue;
        }
        if let Some((k, v)) = s.split_once('=') {
            if !k.is_empty() {
                map.entry(k.to_owned())
                    .or_insert_with(|| Some(v.to_owned()));
            }
        } else {
            map.entry(s.clone()).or_insert(None);
        }
    }
    map
}

/// Encodes an RFC 6763 PTR browse query for `service_type` (e.g., `"_rtci-terminal._udp.local."`).
pub fn encode_browse_query(service_type: &str, unicast_response: bool) -> Result<Vec<u8>> {
    let st = normalize_dns_name(service_type);
    validate_dns_name(&st)?;

    let mut w = PacketWriter::new(0, FLAGS_QUERY, 1, 0, 0, 0);
    w.write_name(&st)?;
    w.write_u16(TYPE_PTR);
    w.write_u16(CLASS_IN | if unicast_response { CLASS_TOP_BIT } else { 0 });
    Ok(w.finish())
}

/// Encodes an authoritative RFC 6763 DNS-SD response for `service` carrying `PTR`, `SRV`, `TXT`,
/// and `A`/`AAAA` records.
///
/// When `goodbye` is `true`, all records are emitted with `TTL = 0` (RFC 6762 §10.1).
pub fn encode_service_response(service: &ServiceInstance, goodbye: bool) -> Result<Vec<u8>> {
    encode_service_response_with_id(service, goodbye, 0)
}

fn encode_service_response_with_id(
    service: &ServiceInstance,
    goodbye: bool,
    tx_id: u16,
) -> Result<Vec<u8>> {
    service.validate()?;
    let st = normalize_dns_name(&service.service_type);
    let full = service.full_name();
    let host = normalize_dns_name(&service.host_name);
    let txt_strings = encode_txt_strings(&service.txt)?;
    let ttl = if goodbye { 0 } else { service.ttl };
    let additional_count =
        u16::try_from(2 + service.addresses.len()).map_err(|_| Error::ErrResTooLong)?;

    let mut w = PacketWriter::new(tx_id, FLAGS_RESPONSE, 0, 1, 0, additional_count);

    // Answer: PTR (shared record -> cache-flush MUST be false per RFC 6762 §10.2).
    w.write_record(&st, TYPE_PTR, false, ttl, |rw| rw.write_name(&full))?;

    // Additional: SRV (unique record -> cache-flush = true).
    w.write_record(&full, TYPE_SRV, true, ttl, |rw| {
        rw.write_u16(service.priority);
        rw.write_u16(service.weight);
        rw.write_u16(service.port);
        // RFC 2782 §0: SRV target uncompressed.
        rw.write_name_uncompressed(&host)
    })?;

    // Additional: TXT (unique record -> cache-flush = true).
    w.write_record(&full, TYPE_TXT, true, ttl, |rw| {
        for s in &txt_strings {
            if s.len() > MAX_TXT_STRING_LEN {
                return Err(Error::ErrStringTooLong);
            }
            rw.buf.push(s.len() as u8);
            rw.buf.extend_from_slice(s.as_bytes());
        }
        Ok(())
    })?;

    // Additional: A / AAAA host address records (unique -> cache-flush = true).
    for ip in &service.addresses {
        match ip {
            IpAddr::V4(v4) => {
                w.write_record(&host, TYPE_A, true, ttl, |rw| {
                    rw.buf.extend_from_slice(&v4.octets());
                    Ok(())
                })?;
            }
            IpAddr::V6(v6) => {
                w.write_record(&host, TYPE_AAAA, true, ttl, |rw| {
                    rw.buf.extend_from_slice(&v6.octets());
                    Ok(())
                })?;
            }
        }
    }

    Ok(w.finish())
}

/// Decodes a DNS-SD mDNS packet, preserving PTR, SRV, TXT, A, and AAAA records.
#[must_use]
pub fn decode_dns_sd_message(msg: &[u8]) -> Option<DnsSdMessage> {
    if msg.len() > MAX_INBOUND_MESSAGE {
        return None;
    }
    let mut header = HeaderInternal::default();
    let mut off = header.unpack(msg, 0).ok()?;
    let h = header.header();

    let mut parsed = DnsSdMessage {
        is_response: h.response,
        id: h.id,
        questions: Vec::new(),
        records: Vec::new(),
    };

    for _ in 0..header.questions {
        let (name, next) = read_name(msg, off)?;
        let typ = read_u16(msg, next)?;
        let class = read_u16(msg, next + 2)?;
        off = next + 4;
        if let Some(name) = name
            && parsed.questions.len() < MAX_MESSAGE_QUESTIONS
        {
            parsed.questions.push(DnsSdQuestion {
                key: name.to_ascii_lowercase(),
                name,
                typ,
                class: class & !CLASS_TOP_BIT,
                unicast: class & CLASS_TOP_BIT != 0,
            });
        }
    }

    let total_rrs = usize::from(header.answers)
        + usize::from(header.authorities)
        + usize::from(header.additionals);
    let mut kept = 0usize;
    for _ in 0..total_rrs {
        let Some((record, next)) = read_dns_sd_record(msg, off) else {
            return Some(parsed);
        };
        off = next;
        if let Some(record) = record
            && kept < MAX_MESSAGE_RECORDS
        {
            kept += 1;
            parsed.records.push(record);
        }
    }

    Some(parsed)
}

fn read_u16(msg: &[u8], off: usize) -> Option<u16> {
    let bytes = msg.get(off..off.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_u32(msg: &[u8], off: usize) -> Option<u32> {
    let bytes = msg.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_name(msg: &[u8], off: usize) -> Option<(Option<String>, usize)> {
    let mut name = Name::default();
    match name.unpack(msg, off) {
        Ok(next) => Some((Some(name.data), next)),
        Err(_) => Name::skip(msg, off).ok().map(|next| (None, next)),
    }
}

fn read_dns_sd_record(msg: &[u8], off: usize) -> Option<(Option<DnsSdRecord>, usize)> {
    let (name, off) = read_name(msg, off)?;
    let typ = read_u16(msg, off)?;
    let class = read_u16(msg, off + 2)?;
    let ttl = read_u32(msg, off + 4)?;
    let len = usize::from(read_u16(msg, off + 8)?);
    let data_off = off + 10;
    let end = data_off.checked_add(len)?;
    let rdata_slice = msg.get(data_off..end)?;

    let Some(name) = name.filter(|_| typ != TYPE_OPT) else {
        return Some((None, end));
    };

    let rdata = match typ {
        TYPE_PTR => {
            let (Some(target), _) = read_name(msg, data_off)? else {
                return Some((None, end));
            };
            DnsSdRdata::Ptr(target)
        }
        TYPE_SRV => {
            if len < 7 {
                return Some((None, end));
            }
            let priority = read_u16(msg, data_off)?;
            let weight = read_u16(msg, data_off + 2)?;
            let port = read_u16(msg, data_off + 4)?;
            let (Some(target), _) = read_name(msg, data_off + 6)? else {
                return Some((None, end));
            };
            DnsSdRdata::Srv {
                priority,
                weight,
                port,
                target,
            }
        }
        TYPE_TXT => {
            let mut strings = Vec::new();
            let mut pos = data_off;
            while pos < end {
                let slen = usize::from(*msg.get(pos)?);
                pos += 1;
                let s_end = pos.checked_add(slen)?;
                if s_end > end {
                    return Some((None, end));
                }
                let text = std::str::from_utf8(msg.get(pos..s_end)?).ok()?;
                strings.push(text.to_owned());
                pos = s_end;
            }
            DnsSdRdata::Txt(strings)
        }
        TYPE_A => {
            let octets: [u8; 4] = rdata_slice.try_into().ok()?;
            DnsSdRdata::Addr(IpAddr::V4(Ipv4Addr::from(octets)))
        }
        TYPE_AAAA => {
            let octets: [u8; 16] = rdata_slice.try_into().ok()?;
            DnsSdRdata::Addr(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        _ => return Some((None, end)),
    };

    Some((
        Some(DnsSdRecord {
            key: name.to_ascii_lowercase(),
            name,
            typ,
            class: class & !CLASS_TOP_BIT,
            flush: class & CLASS_TOP_BIT != 0,
            ttl,
            rdata,
        }),
        end,
    ))
}

struct PacketWriter {
    buf: Vec<u8>,
    suffixes: Vec<(String, usize)>,
}

impl PacketWriter {
    fn new(id: u16, flags: u16, qd: u16, an: u16, ns: u16, ar: u16) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&flags.to_be_bytes());
        buf.extend_from_slice(&qd.to_be_bytes());
        buf.extend_from_slice(&an.to_be_bytes());
        buf.extend_from_slice(&ns.to_be_bytes());
        buf.extend_from_slice(&ar.to_be_bytes());
        Self {
            buf,
            suffixes: Vec::new(),
        }
    }

    fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_name(&mut self, name: &str) -> Result<()> {
        validate_dns_name(name)?;
        let body = name.strip_suffix('.').ok_or(Error::ErrNonCanonicalName)?;
        let mut rest = name;
        for label in body.split('.') {
            if let Some((_, at)) = self
                .suffixes
                .iter()
                .find(|(suffix, _)| suffix.eq_ignore_ascii_case(rest))
            {
                self.write_u16(0xC000 | (*at as u16));
                return Ok(());
            }
            if self.buf.len() <= 0x3FFF {
                self.suffixes.push((rest.to_owned(), self.buf.len()));
            }
            self.buf.push(label.len() as u8);
            self.buf.extend_from_slice(label.as_bytes());
            rest = &rest[label.len() + 1..];
        }
        self.buf.push(0);
        Ok(())
    }

    fn write_name_uncompressed(&mut self, name: &str) -> Result<()> {
        validate_dns_name(name)?;
        let body = name.strip_suffix('.').ok_or(Error::ErrNonCanonicalName)?;
        for label in body.split('.') {
            self.buf.push(label.len() as u8);
            self.buf.extend_from_slice(label.as_bytes());
        }
        self.buf.push(0);
        Ok(())
    }

    fn write_record<F>(
        &mut self,
        name: &str,
        typ: u16,
        flush: bool,
        ttl: u32,
        write_rdata: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut Self) -> Result<()>,
    {
        self.write_name(name)?;
        self.write_u16(typ);
        self.write_u16(CLASS_IN | if flush { CLASS_TOP_BIT } else { 0 });
        self.write_u32(ttl);
        let len_at = self.buf.len();
        self.write_u16(0);
        let rdata_start = self.buf.len();
        write_rdata(self)?;
        let rdata_len = self.buf.len() - rdata_start;
        if rdata_len > usize::from(u16::MAX) {
            return Err(Error::ErrResTooLong);
        }
        let len_bytes = (rdata_len as u16).to_be_bytes();
        self.buf[len_at] = len_bytes[0];
        self.buf[len_at + 1] = len_bytes[1];
        Ok(())
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[derive(Debug, Clone)]
struct AdvertisedEntry {
    service: ServiceInstance,
    next_announce: Option<Instant>,
    announce_step: usize,
}

#[derive(Debug, Clone)]
struct BrowseEntry {
    service_type: String,
    next_query: Instant,
    interval: Duration,
}

#[derive(Debug, Clone)]
struct SrvCacheEntry {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct TxtCacheEntry {
    txt: BTreeMap<String, Option<String>>,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct PtrCacheEntry {
    service_type: String,
    full_name: String,
    expires_at: Instant,
    ttl: u32,
}

/// Sans-I/O RFC 6763 DNS-SD service advertiser and browser over mDNS.
///
/// Implements [`sansio::Protocol`] with [`TaggedBytesMut`] datagrams (224.0.0.251:5353) and
/// [`DnsSdEvent`] notifications. Can be driven alongside [`crate::Mdns`] on the same multicast
/// socket or on its own socket.
pub struct DnsSdAgent {
    local_addr: SocketAddr,
    advertised: BTreeMap<String, AdvertisedEntry>,
    browses: BTreeMap<String, BrowseEntry>,
    /// Keyed by `(service_type_key, full_name_key)`.
    ptrs: BTreeMap<(String, String), PtrCacheEntry>,
    /// Keyed by `full_name_key`.
    srvs: BTreeMap<String, SrvCacheEntry>,
    /// Keyed by `full_name_key`.
    txts: BTreeMap<String, TxtCacheEntry>,
    /// Keyed by `host_name_key` -> `(IpAddr -> expires_at)`.
    addrs: BTreeMap<String, BTreeMap<IpAddr, Instant>>,
    /// Currently emitted resolved services keyed by `full_name_key`.
    resolved: BTreeMap<String, ServiceInstance>,
    transmit_queue: VecDeque<TaggedBytesMut>,
    event_queue: VecDeque<DnsSdEvent>,
}

impl std::fmt::Debug for DnsSdAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DnsSdAgent")
            .field("local_addr", &self.local_addr)
            .field("advertised_count", &self.advertised.len())
            .field("browses_count", &self.browses.len())
            .field("resolved_count", &self.resolved.len())
            .field("pending_writes", &self.transmit_queue.len())
            .field("pending_events", &self.event_queue.len())
            .finish()
    }
}

impl Default for DnsSdAgent {
    fn default() -> Self {
        Self::new(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            MDNS_PORT,
        ))
    }
}

impl DnsSdAgent {
    /// Creates a new sans-I/O DNS-SD agent bound logically to `local_addr`.
    #[must_use]
    pub fn new(local_addr: SocketAddr) -> Self {
        Self {
            local_addr,
            advertised: BTreeMap::new(),
            browses: BTreeMap::new(),
            ptrs: BTreeMap::new(),
            srvs: BTreeMap::new(),
            txts: BTreeMap::new(),
            addrs: BTreeMap::new(),
            resolved: BTreeMap::new(),
            transmit_queue: VecDeque::new(),
            event_queue: VecDeque::new(),
        }
    }

    /// Registers and immediately announces a local [`ServiceInstance`] on the multicast group.
    ///
    /// Follow-up announcements are scheduled per RFC 6762 §8.3 (+1 s, +3 s).
    pub fn advertise(&mut self, now: Instant, mut service: ServiceInstance) -> Result<()> {
        service.service_type = normalize_dns_name(&service.service_type);
        service.host_name = normalize_dns_name(&service.host_name);
        service.validate()?;

        let key = service.full_name().to_ascii_lowercase();
        if !self.advertised.contains_key(&key) && self.advertised.len() >= MAX_ADVERTISED_SERVICES {
            return Err(Error::ErrResTooLong);
        }

        let pkt = encode_service_response(&service, false)?;
        self.enqueue_packet(now, MDNS_DEST_ADDR, pkt);

        self.advertised.insert(
            key,
            AdvertisedEntry {
                service,
                next_announce: Some(now + ANNOUNCE_INTERVALS[0]),
                announce_step: 1,
            },
        );
        Ok(())
    }

    /// Withdraws an advertised service by its `full_name`, sending an RFC 6762 §10.1 `TTL = 0`
    /// Goodbye packet immediately.
    pub fn withdraw(&mut self, now: Instant, full_name: &str) -> Result<bool> {
        let key = normalize_dns_name(full_name).to_ascii_lowercase();
        let Some(entry) = self.advertised.remove(&key) else {
            return Ok(false);
        };
        let goodbye = encode_service_response(&entry.service, true)?;
        self.enqueue_packet(now, MDNS_DEST_ADDR, goodbye);
        Ok(true)
    }

    /// Begins browsing for services of `service_type` (e.g., `"_rtci-terminal._udp.local."`),
    /// sending an immediate multicast PTR query and scheduling exponential backoff retries.
    pub fn browse(&mut self, now: Instant, service_type: &str) -> Result<()> {
        let st = normalize_dns_name(service_type);
        validate_dns_name(&st)?;
        let key = st.to_ascii_lowercase();

        let query = encode_browse_query(&st, false)?;
        self.enqueue_packet(now, MDNS_DEST_ADDR, query);

        self.browses.insert(
            key,
            BrowseEntry {
                service_type: st,
                next_query: now + INITIAL_BROWSE_INTERVAL,
                interval: INITIAL_BROWSE_INTERVAL,
            },
        );
        self.reconcile_discovered(now);
        Ok(())
    }

    /// Stops active browsing for `service_type`.
    pub fn stop_browse(&mut self, service_type: &str) {
        let key = normalize_dns_name(service_type).to_ascii_lowercase();
        self.browses.remove(&key);
    }

    /// Returns all currently resolved services matching `service_type`.
    #[must_use]
    pub fn discovered_services(&self, service_type: &str) -> Vec<&ServiceInstance> {
        let key = normalize_dns_name(service_type).to_ascii_lowercase();
        self.resolved
            .values()
            .filter(|svc| svc.service_type.eq_ignore_ascii_case(&key))
            .collect()
    }

    /// Returns all locally advertised services.
    #[must_use]
    pub fn advertised_services(&self) -> Vec<&ServiceInstance> {
        self.advertised.values().map(|e| &e.service).collect()
    }

    fn enqueue_packet(&mut self, now: Instant, peer_addr: SocketAddr, bytes: Vec<u8>) {
        self.transmit_queue.push_back(TaggedBytesMut {
            now,
            transport: TransportContext {
                local_addr: self.local_addr,
                peer_addr,
                ecn: None,
                transport_protocol: TransportProtocol::UDP,
            },
            message: BytesMut::from(bytes.as_slice()),
        });
    }

    fn handle_inbound_questions(&mut self, now: Instant, src: SocketAddr, msg: &DnsSdMessage) {
        if msg.is_response || self.advertised.is_empty() {
            return;
        }
        let mut responded: BTreeSet<String> = BTreeSet::new();
        let mut outbound: Vec<(SocketAddr, Vec<u8>)> = Vec::new();
        for q in &msg.questions {
            if q.class != CLASS_IN && q.class != 255 {
                continue;
            }
            for (full_key, entry) in &self.advertised {
                let st_key = entry.service.service_type.to_ascii_lowercase();
                let host_key = entry.service.host_name.to_ascii_lowercase();
                let matches = ((q.typ == TYPE_PTR || q.typ == TYPE_ANY) && q.key == st_key)
                    || ((q.typ == TYPE_SRV || q.typ == TYPE_TXT || q.typ == TYPE_ANY)
                        && q.key == *full_key)
                    || ((q.typ == TYPE_A || q.typ == TYPE_AAAA || q.typ == TYPE_ANY)
                        && q.key == host_key);
                if matches && responded.insert(full_key.clone()) {
                    let dst = if q.unicast || src.port() != MDNS_PORT {
                        src
                    } else {
                        MDNS_DEST_ADDR
                    };
                    let tx_id = if src.port() != MDNS_PORT { msg.id } else { 0 };
                    if let Ok(pkt) = encode_service_response_with_id(&entry.service, false, tx_id) {
                        outbound.push((dst, pkt));
                    }
                }
            }
        }
        for (dst, pkt) in outbound {
            self.enqueue_packet(now, dst, pkt);
        }
    }

    fn handle_inbound_records(&mut self, now: Instant, msg: &DnsSdMessage) {
        if !msg.is_response {
            return;
        }
        for rec in &msg.records {
            if rec.class != CLASS_IN {
                continue;
            }
            let bounded_ttl = rec.ttl.min(MAX_REMOTE_TTL_SECS);
            let is_goodbye = rec.ttl == 0;
            let expires_at = now + Duration::from_secs(u64::from(bounded_ttl));

            match &rec.rdata {
                DnsSdRdata::Ptr(target) => {
                    let st_key = rec.key.clone();
                    let full_key = target.to_ascii_lowercase();
                    if is_goodbye {
                        self.ptrs.remove(&(st_key, full_key));
                    } else if self.ptrs.contains_key(&(st_key.clone(), full_key.clone()))
                        || self.ptrs.len() < MAX_DISCOVERED_SERVICES
                    {
                        self.ptrs.insert(
                            (st_key, full_key),
                            PtrCacheEntry {
                                service_type: rec.name.clone(),
                                full_name: target.clone(),
                                expires_at,
                                ttl: bounded_ttl,
                            },
                        );
                    }
                }
                DnsSdRdata::Srv {
                    priority,
                    weight,
                    port,
                    target,
                } => {
                    if is_goodbye {
                        self.srvs.remove(&rec.key);
                    } else if self.srvs.contains_key(&rec.key)
                        || self.srvs.len() < MAX_DISCOVERED_SERVICES
                    {
                        self.srvs.insert(
                            rec.key.clone(),
                            SrvCacheEntry {
                                priority: *priority,
                                weight: *weight,
                                port: *port,
                                target: target.clone(),
                                expires_at,
                            },
                        );
                    }
                }
                DnsSdRdata::Txt(strings) => {
                    if is_goodbye {
                        self.txts.remove(&rec.key);
                    } else if self.txts.contains_key(&rec.key)
                        || self.txts.len() < MAX_DISCOVERED_SERVICES
                    {
                        self.txts.insert(
                            rec.key.clone(),
                            TxtCacheEntry {
                                txt: decode_txt_strings(strings),
                                expires_at,
                            },
                        );
                    }
                }
                DnsSdRdata::Addr(ip) => {
                    if is_goodbye {
                        if let Some(map) = self.addrs.get_mut(&rec.key) {
                            map.remove(ip);
                            if map.is_empty() {
                                self.addrs.remove(&rec.key);
                            }
                        }
                    } else if self.addrs.contains_key(&rec.key)
                        || self.addrs.len() < MAX_DISCOVERED_SERVICES
                    {
                        let map = self.addrs.entry(rec.key.clone()).or_default();
                        if rec.flush {
                            // Cache-flush clears older addresses of the same IP family.
                            map.retain(|existing, _| existing.is_ipv4() != ip.is_ipv4());
                        }
                        map.insert(*ip, expires_at);
                    }
                }
            }
        }
        self.reconcile_discovered(now);
    }

    fn purge_expired(&mut self, now: Instant) {
        self.ptrs.retain(|_, v| now < v.expires_at);
        self.srvs.retain(|_, v| now < v.expires_at);
        self.txts.retain(|_, v| now < v.expires_at);
        self.addrs.retain(|_, map| {
            map.retain(|_, exp| now < *exp);
            !map.is_empty()
        });
    }

    fn reconcile_discovered(&mut self, now: Instant) {
        self.purge_expired(now);

        let mut next_resolved: BTreeMap<String, ServiceInstance> = BTreeMap::new();
        for ((st_key, full_key), ptr) in &self.ptrs {
            if !self.browses.contains_key(st_key) {
                continue;
            }
            let Some(srv) = self.srvs.get(full_key) else {
                continue;
            };
            let host_key = srv.target.to_ascii_lowercase();
            let Some(addr_map) = self.addrs.get(&host_key) else {
                continue;
            };
            let addresses: Vec<IpAddr> = addr_map.keys().copied().collect();
            if addresses.is_empty() {
                continue;
            }
            let instance_name = extract_instance_label(&ptr.full_name, &ptr.service_type);
            let txt = self
                .txts
                .get(full_key)
                .map(|t| t.txt.clone())
                .unwrap_or_default();

            next_resolved.insert(
                full_key.clone(),
                ServiceInstance {
                    instance_name,
                    service_type: normalize_dns_name(&ptr.service_type),
                    host_name: normalize_dns_name(&srv.target),
                    port: srv.port,
                    priority: srv.priority,
                    weight: srv.weight,
                    addresses,
                    txt,
                    ttl: ptr.ttl,
                },
            );
        }

        // Emit removals for services no longer resolved.
        for (full_key, prev) in &self.resolved {
            if !next_resolved.contains_key(full_key) {
                self.event_queue.push_back(DnsSdEvent::ServiceRemoved {
                    service_type: prev.service_type.clone(),
                    full_name: prev.full_name(),
                });
            }
        }

        // Emit discoveries and updates.
        for (full_key, svc) in &next_resolved {
            match self.resolved.get(full_key) {
                None => self
                    .event_queue
                    .push_back(DnsSdEvent::ServiceDiscovered(svc.clone())),
                Some(prev) if prev != svc => self
                    .event_queue
                    .push_back(DnsSdEvent::ServiceUpdated(svc.clone())),
                Some(_) => {}
            }
        }

        self.resolved = next_resolved;
    }
}

fn extract_instance_label(full_name: &str, service_type: &str) -> String {
    let full = normalize_dns_name(full_name);
    let st = normalize_dns_name(service_type);
    let suffix = format!(".{st}");
    if full.len() > suffix.len() && full[full.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
    {
        return full[..full.len() - suffix.len()].to_owned();
    }
    full.split('.').next().unwrap_or(full_name).to_owned()
}

impl Protocol<TaggedBytesMut, (), ()> for DnsSdAgent {
    type Rout = ();
    type Wout = TaggedBytesMut;
    type Eout = DnsSdEvent;
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedBytesMut) -> Result<()> {
        let Some(parsed) = decode_dns_sd_message(&msg.message) else {
            return Ok(());
        };
        self.handle_inbound_questions(msg.now, msg.transport.peer_addr, &parsed);
        self.handle_inbound_records(msg.now, &parsed);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        None
    }

    fn handle_write(&mut self, _msg: ()) -> Result<()> {
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.transmit_queue.pop_front()
    }

    fn handle_event(&mut self, _evt: ()) -> Result<()> {
        Ok(())
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        self.event_queue.pop_front()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<()> {
        // 1. Follow-up service announcements (RFC 6762 §8.3).
        let mut to_announce = Vec::new();
        for entry in self.advertised.values_mut() {
            if let Some(at) = entry.next_announce
                && at <= now
            {
                to_announce.push(entry.service.clone());
                if entry.announce_step < ANNOUNCE_INTERVALS.len() {
                    entry.next_announce = Some(now + ANNOUNCE_INTERVALS[entry.announce_step]);
                    entry.announce_step += 1;
                } else {
                    entry.next_announce = None;
                }
            }
        }
        for svc in to_announce {
            if let Ok(pkt) = encode_service_response(&svc, false) {
                self.enqueue_packet(now, MDNS_DEST_ADDR, pkt);
            }
        }

        // 2. Browse query exponential backoff (RFC 6762 §5.2).
        let mut queries = Vec::new();
        for entry in self.browses.values_mut() {
            if entry.next_query <= now {
                queries.push(entry.service_type.clone());
                entry.interval = (entry.interval * 2).min(MAX_BROWSE_INTERVAL);
                entry.next_query = now + entry.interval;
            }
        }
        for st in queries {
            if let Ok(pkt) = encode_browse_query(&st, false) {
                self.enqueue_packet(now, MDNS_DEST_ADDR, pkt);
            }
        }

        // 3. Reap expired remote records and emit ServiceRemoved.
        self.reconcile_discovered(now);
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        for entry in self.advertised.values() {
            if let Some(at) = entry.next_announce {
                consider(at);
            }
        }
        for entry in self.browses.values() {
            consider(entry.next_query);
        }
        for ptr in self.ptrs.values() {
            consider(ptr.expires_at);
        }
        for srv in self.srvs.values() {
            consider(srv.expires_at);
        }
        for txt in self.txts.values() {
            consider(txt.expires_at);
        }
        for map in self.addrs.values() {
            for exp in map.values() {
                consider(*exp);
            }
        }
        earliest
    }

    fn close(&mut self) -> Result<()> {
        self.advertised.clear();
        self.browses.clear();
        self.ptrs.clear();
        self.srvs.clear();
        self.txts.clear();
        self.addrs.clear();
        self.resolved.clear();
        self.transmit_queue.clear();
        self.event_queue.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deliver_all(from: &mut DnsSdAgent, to: &mut DnsSdAgent, now: Instant) -> usize {
        let mut delivered = 0;
        while let Some(mut pkt) = from.poll_write() {
            pkt.now = now;
            pkt.transport.peer_addr = from.local_addr;
            to.handle_read(pkt).expect("handle_read");
            delivered += 1;
        }
        delivered
    }

    #[test]
    fn dns_sd_wire_round_trip_ptr_srv_txt_and_dual_stack_addresses() {
        let svc = ServiceInstance::new(
            "Mac-Mainframe",
            "_rtci-terminal._udp.local",
            "mainframe.local",
            8443,
            vec![
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)),
                IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            ],
        )
        .with_txt("v", "1")
        .with_txt("role", "mainframe")
        .with_txt_flag("https");

        let bytes = encode_service_response(&svc, false).expect("encode response");
        let parsed = decode_dns_sd_message(&bytes).expect("decode response");
        assert!(parsed.is_response);
        assert_eq!(parsed.records.len(), 5); // PTR + SRV + TXT + A + AAAA

        let has_ptr = parsed.records.iter().any(|r| {
            r.typ == TYPE_PTR
                && !r.flush
                && r.rdata == DnsSdRdata::Ptr("Mac-Mainframe._rtci-terminal._udp.local.".to_owned())
        });
        assert!(has_ptr);

        let has_srv = parsed.records.iter().any(|r| {
            r.typ == TYPE_SRV
                && r.flush
                && r.rdata
                    == DnsSdRdata::Srv {
                        priority: 0,
                        weight: 0,
                        port: 8443,
                        target: "mainframe.local.".to_owned(),
                    }
        });
        assert!(has_srv);

        let txt = parsed
            .records
            .iter()
            .find_map(|r| match &r.rdata {
                DnsSdRdata::Txt(v) => Some(decode_txt_strings(v)),
                _ => None,
            })
            .expect("TXT record");
        assert_eq!(txt.get("v").and_then(|v| v.as_deref()), Some("1"));
        assert_eq!(
            txt.get("role").and_then(|v| v.as_deref()),
            Some("mainframe")
        );
        assert_eq!(txt.get("https"), Some(&None));
    }

    #[test]
    fn dns_sd_virtual_time_discovery_update_goodbye_and_ttl_expiry() {
        let t0 = Instant::now();
        let mut mainframe = DnsSdAgent::new(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            MDNS_PORT,
        ));
        let mut terminal = DnsSdAgent::new(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            MDNS_PORT,
        ));

        // Terminal starts browsing before mainframe joins.
        terminal
            .browse(t0, "_rtci-terminal._udp.local")
            .expect("browse");
        assert!(terminal.poll_write().is_some()); // initial PTR query

        // Mainframe advertises itself -> terminal discovers it from announcement.
        let svc = ServiceInstance::new(
            "LivingRoom-Mainframe",
            "_rtci-terminal._udp.local",
            "mac-studio.local",
            8443,
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))],
        )
        .with_txt("v", "1")
        .with_txt("tls", "1")
        .with_ttl(60);

        mainframe.advertise(t0, svc.clone()).expect("advertise");
        assert_eq!(deliver_all(&mut mainframe, &mut terminal, t0), 1);

        let ev = terminal.poll_event().expect("ServiceDiscovered");
        match ev {
            DnsSdEvent::ServiceDiscovered(found) => {
                assert_eq!(found.instance_name, "LivingRoom-Mainframe");
                assert_eq!(found.port, 8443);
                assert_eq!(
                    found.addresses,
                    vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))]
                );
                assert_eq!(found.txt_get("v"), Some("1"));
                assert_eq!(found.txt_get("tls"), Some("1"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(
            terminal
                .discovered_services("_rtci-terminal._udp.local.")
                .len(),
            1
        );

        // Mainframe updates TXT metadata -> terminal emits ServiceUpdated.
        let updated = svc.clone().with_txt("skin_pack", "v2");
        mainframe
            .advertise(t0 + Duration::from_secs(2), updated)
            .expect("re-advertise");
        deliver_all(&mut mainframe, &mut terminal, t0 + Duration::from_secs(2));
        assert!(matches!(
            terminal.poll_event(),
            Some(DnsSdEvent::ServiceUpdated(ref s)) if s.txt_get("skin_pack") == Some("v2")
        ));

        // Mainframe withdraws -> TTL=0 Goodbye removes it immediately on terminal.
        assert!(
            mainframe
                .withdraw(t0 + Duration::from_secs(5), &svc.full_name())
                .expect("withdraw")
        );
        deliver_all(&mut mainframe, &mut terminal, t0 + Duration::from_secs(5));
        assert!(matches!(
            terminal.poll_event(),
            Some(DnsSdEvent::ServiceRemoved { ref full_name, .. })
            if full_name == "LivingRoom-Mainframe._rtci-terminal._udp.local."
        ));
        assert!(
            terminal
                .discovered_services("_rtci-terminal._udp.local.")
                .is_empty()
        );

        // Now test query-driven discovery + deterministic TTL expiration without Goodbye.
        let short_svc = ServiceInstance::new(
            "Kitchen-Node",
            "_rtci-terminal._udp.local",
            "kitchen.local",
            8444,
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55))],
        )
        .with_ttl(10);
        mainframe
            .advertise(t0 + Duration::from_secs(6), short_svc)
            .expect("advertise short");
        // Drop announcement on the floor; let terminal's retry PTR query discover it!
        while mainframe.poll_write().is_some() {}

        let retry_at = terminal.poll_timeout().expect("browse retry armed");
        terminal.handle_timeout(retry_at).expect("retry");
        assert!(deliver_all(&mut terminal, &mut mainframe, retry_at) >= 1);
        assert!(deliver_all(&mut mainframe, &mut terminal, retry_at) >= 1);
        assert!(matches!(
            terminal.poll_event(),
            Some(DnsSdEvent::ServiceDiscovered(ref s)) if s.instance_name == "Kitchen-Node"
        ));

        // Advance past the 10-second TTL -> ServiceRemoved emitted deterministically.
        terminal
            .handle_timeout(retry_at + Duration::from_secs(11))
            .expect("expire");
        assert!(matches!(
            terminal.poll_event(),
            Some(DnsSdEvent::ServiceRemoved { ref full_name, .. })
            if full_name == "Kitchen-Node._rtci-terminal._udp.local."
        ));
    }

    #[test]
    fn dns_sd_rejects_oversized_txt_and_bad_instance_names() {
        let bad_instance = ServiceInstance::new(
            "bad.dotted.name",
            "_rtci-terminal._udp.local",
            "host.local",
            8443,
            vec![],
        );
        assert!(bad_instance.validate().is_err());

        let long_txt = ServiceInstance::new(
            "Good-Name",
            "_rtci-terminal._udp.local",
            "host.local",
            8443,
            vec![],
        )
        .with_txt("payload", "x".repeat(260));
        assert!(long_txt.validate().is_err());
    }
}
