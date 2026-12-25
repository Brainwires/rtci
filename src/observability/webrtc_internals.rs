//! Chrome `chrome://webrtc-internals` JSON dump exporter.
//!
//! Converts an [`RTCEventLog`], a time-series of timestamped [`RTCStatsReport`] snapshots, and
//! an optional [`FlightTrace`] into a JSON document matching Chrome's `webrtc-internals` dump
//! schema so engineers can drag-and-drop `rtci` incident captures straight into
//! `fippo/dump-importer` or Chrome's `webrtc-internals` viewer.
//!
//! This module reads no ambient clock and performs no I/O; timestamps are derived purely from
//! the event log header, flight-trace session header, or [`WebRtcInternalsConfig::start_unix_micros`].

use crate::observability::event_log::{
    EVENT_LOG_VERSION, RTCEventLogError, RTCEventLogEvent, RTCEventLogHeader, RTCEventLogReader,
    RTCEventLogRecord,
};
use crate::observability::flight_recorder::{ApiCallKind, FlightRecord, FlightTrace};
use crate::statistics::report::{RTCStatsReport, RTCStatsReportEntry};
use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
};
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

/// A decoded `rtci` event log: header plus all records in order.
#[derive(Debug, Clone, PartialEq)]
pub struct RTCEventLog {
    /// Decoded event-log header (version and optional Unix start time in microseconds).
    pub header: RTCEventLogHeader,
    /// Ordered event-log records.
    pub records: Vec<RTCEventLogRecord>,
}

impl RTCEventLog {
    /// Constructs an event log from its header and records.
    pub fn new(header: RTCEventLogHeader, records: Vec<RTCEventLogRecord>) -> Self {
        Self { header, records }
    }

    /// Constructs an event log from records and an optional start time in Unix microseconds.
    pub fn from_records(start_unix_micros: Option<u64>, records: Vec<RTCEventLogRecord>) -> Self {
        Self {
            header: RTCEventLogHeader {
                version: EVENT_LOG_VERSION,
                start_unix_micros,
            },
            records,
        }
    }

    /// Decodes a binary `RTCIELOG` byte buffer into an [`RTCEventLog`].
    pub fn decode(bytes: &[u8]) -> Result<Self, RTCEventLogError> {
        let reader = RTCEventLogReader::new(bytes)?;
        let header = reader.header();
        let mut records = Vec::new();
        for item in reader {
            records.push(item?);
        }
        Ok(Self { header, records })
    }
}

/// Configuration for exporting a Chrome `chrome://webrtc-internals` JSON dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebRtcInternalsConfig {
    /// Key under `"PeerConnections"` (Chrome uses `"<pid>-<lid>"`, e.g. `"1-1"`).
    pub peer_connection_id: String,
    /// Process identifier (`pid`).
    pub pid: u32,
    /// Render frame identifier (`rid`).
    pub rid: u32,
    /// Local peer-connection identifier (`lid`).
    pub lid: u32,
    /// Page or endpoint URL recorded on the peer connection.
    pub url: String,
    /// JSON-serialized `RTCConfiguration` string.
    pub rtc_configuration: String,
    /// Top-level `"UserAgent"` string (defaults to `"rtci/<version>"`).
    pub user_agent: String,
    /// Fallback Unix start timestamp in microseconds used when neither the event log nor the
    /// flight trace carries a wall-clock start time.
    pub start_unix_micros: u64,
    /// Emit pretty-printed indented JSON when `true`, compact JSON when `false`.
    pub pretty: bool,
}

impl Default for WebRtcInternalsConfig {
    fn default() -> Self {
        Self {
            peer_connection_id: "1-1".to_owned(),
            pid: 1,
            rid: 1,
            lid: 1,
            url: "rtci://local".to_owned(),
            rtc_configuration: "{}".to_owned(),
            user_agent: format!("rtci/{}", env!("CARGO_PKG_VERSION")),
            start_unix_micros: 0,
            pretty: true,
        }
    }
}

/// Exporter converting `rtci` observability data into Chrome `webrtc-internals` JSON dumps.
#[derive(Debug, Clone)]
pub struct WebRtcInternalsExporter {
    config: WebRtcInternalsConfig,
}

impl WebRtcInternalsExporter {
    /// Creates an exporter with the given configuration.
    pub fn new(config: WebRtcInternalsConfig) -> Self {
        Self { config }
    }

    /// Returns the exporter's configuration.
    pub fn config(&self) -> &WebRtcInternalsConfig {
        &self.config
    }

    /// Exports an optional [`RTCEventLog`], timestamped [`RTCStatsReport`] snapshots
    /// (`(ts_us, report)` where `ts_us` is microseconds since session start), and an optional
    /// [`FlightTrace`] into a Chrome `chrome://webrtc-internals` JSON string.
    pub fn export_json(
        &self,
        event_log: Option<&RTCEventLog>,
        stats_snapshots: &[(u64, RTCStatsReport)],
        flight_trace: Option<&FlightTrace>,
    ) -> String {
        export_webrtc_internals_json(event_log, stats_snapshots, flight_trace, &self.config)
    }
}

/// Convenience function exporting Chrome `chrome://webrtc-internals` JSON from an optional
/// [`RTCEventLog`], timestamped [`RTCStatsReport`] snapshots (`(ts_us, report)`), and an
/// optional [`FlightTrace`].
pub fn export_webrtc_internals_json(
    event_log: Option<&RTCEventLog>,
    stats_snapshots: &[(u64, RTCStatsReport)],
    flight_trace: Option<&FlightTrace>,
    config: &WebRtcInternalsConfig,
) -> String {
    let base_unix_us = event_log
        .and_then(|l| l.header.start_unix_micros)
        .or_else(|| {
            flight_trace
                .and_then(FlightTrace::header)
                .map(|h| h.created_unix_ms.saturating_mul(1_000))
                .filter(|&us| us > 0)
        })
        .unwrap_or(config.start_unix_micros);

    // 1. Collect chronological updateLog entries from RTCEventLog + FlightTrace.
    let mut updates: Vec<(u64, usize, String, String)> = Vec::new();
    let mut seq = 0usize;

    if let Some(log) = event_log {
        for rec in &log.records {
            let ts_us = u64::try_from(rec.at.as_micros()).unwrap_or(u64::MAX);
            let (ty, val) = event_log_to_update(&rec.event);
            updates.push((ts_us, seq, ty, val));
            seq += 1;
        }
    }

    // 2. Collect time-series stats from RTCStatsReport snapshots and FlightTrace BWE samples.
    let mut series_map: BTreeMap<String, StatSeries> = BTreeMap::new();

    for (ts_us, report) in stats_snapshots {
        let wall_us = base_unix_us.saturating_add(*ts_us);
        for entry in report.iter() {
            let entry_id = entry.id();
            let stats_type = stats_type_str(entry);
            let mut obj = serialize_stats_entry(entry);
            if matches!(entry, RTCStatsReportEntry::Transport(_))
                && let Some(group) = report.tls_group(entry_id)
            {
                obj.insert("tlsGroup".to_owned(), JsonValue::String(group.to_owned()));
            }
            for (field, val) in obj {
                if field == "id" || field == "type" || field == "timestamp" {
                    continue;
                }
                let key = format!("{entry_id}-{field}");
                series_map
                    .entry(key)
                    .or_insert_with(|| StatSeries::new(stats_type, wall_us))
                    .push(wall_us, val);
            }
        }
    }

    if let Some(trace) = flight_trace {
        for rec in trace.records() {
            match rec {
                FlightRecord::SessionHeader(h) => {
                    updates.push((
                        0,
                        seq,
                        "sessionHeader".to_owned(),
                        format!("role={}, seed={}, profile={}", h.role, h.seed, h.profile),
                    ));
                    seq += 1;
                }
                FlightRecord::ApiCall { ts_us, kind } => {
                    let (ty, val) = api_call_to_update(kind);
                    updates.push((*ts_us, seq, ty, val));
                    seq += 1;
                }
                FlightRecord::StateMarker {
                    ts_us,
                    category,
                    detail,
                } => {
                    updates.push((*ts_us, seq, category.clone(), detail.clone()));
                    seq += 1;
                }
                FlightRecord::BweSample {
                    ts_us,
                    target_bps,
                    rtt_us,
                    loss_fraction_q8,
                    ecn_ce_count,
                } => {
                    let wall_us = base_unix_us.saturating_add(*ts_us);
                    let metrics = [
                        ("bweforvideo-targetEncBitrate", JsonValue::Uint(*target_bps)),
                        ("bweforvideo-rttUs", JsonValue::Uint(*rtt_us)),
                        (
                            "bweforvideo-lossFractionQ8",
                            JsonValue::Uint(u64::from(*loss_fraction_q8)),
                        ),
                        (
                            "bweforvideo-ecnCeCount",
                            JsonValue::Uint(u64::from(*ecn_ce_count)),
                        ),
                    ];
                    for (key, val) in metrics {
                        series_map
                            .entry(key.to_owned())
                            .or_insert_with(|| StatSeries::new("bwe", wall_us))
                            .push(wall_us, val);
                    }
                }
                FlightRecord::InboundDatagram { .. } | FlightRecord::OutboundDatagram { .. } => {}
            }
        }
    }

    updates.sort_by_key(|(ts_us, order, _, _)| (*ts_us, *order));

    let update_log_json = JsonValue::Array(
        updates
            .into_iter()
            .map(|(ts_us, _, ty, val)| {
                let mut m = BTreeMap::new();
                m.insert(
                    "time".to_owned(),
                    JsonValue::String(format_iso8601_utc(base_unix_us.saturating_add(ts_us))),
                );
                m.insert("type".to_owned(), JsonValue::String(ty));
                m.insert("value".to_owned(), JsonValue::String(val));
                JsonValue::Object(m)
            })
            .collect(),
    );

    let mut stats_json = BTreeMap::new();
    for (key, series) in series_map {
        let mut entry = BTreeMap::new();
        entry.insert(
            "startTime".to_owned(),
            JsonValue::String(format_iso8601_utc(series.start_us)),
        );
        entry.insert(
            "endTime".to_owned(),
            JsonValue::String(format_iso8601_utc(series.end_us)),
        );
        entry.insert(
            "statsType".to_owned(),
            JsonValue::String(series.stats_type.to_owned()),
        );
        let values_str = JsonValue::Array(series.values).to_json_string(false);
        entry.insert("values".to_owned(), JsonValue::String(values_str));
        stats_json.insert(key, JsonValue::Object(entry));
    }

    let mut pc_obj = BTreeMap::new();
    pc_obj.insert("pid".to_owned(), JsonValue::Uint(u64::from(config.pid)));
    pc_obj.insert("rid".to_owned(), JsonValue::Uint(u64::from(config.rid)));
    pc_obj.insert("lid".to_owned(), JsonValue::Uint(u64::from(config.lid)));
    pc_obj.insert("url".to_owned(), JsonValue::String(config.url.clone()));
    pc_obj.insert(
        "rtcConfiguration".to_owned(),
        JsonValue::String(config.rtc_configuration.clone()),
    );
    pc_obj.insert("stats".to_owned(), JsonValue::Object(stats_json));
    pc_obj.insert("updateLog".to_owned(), update_log_json);

    let mut pcs = BTreeMap::new();
    pcs.insert(config.peer_connection_id.clone(), JsonValue::Object(pc_obj));

    let mut root = BTreeMap::new();
    root.insert("PeerConnections".to_owned(), JsonValue::Object(pcs));
    root.insert(
        "UserAgent".to_owned(),
        JsonValue::String(config.user_agent.clone()),
    );

    JsonValue::Object(root).to_json_string(config.pretty)
}

struct StatSeries {
    stats_type: &'static str,
    start_us: u64,
    end_us: u64,
    values: Vec<JsonValue>,
}

impl StatSeries {
    fn new(stats_type: &'static str, start_us: u64) -> Self {
        Self {
            stats_type,
            start_us,
            end_us: start_us,
            values: Vec::new(),
        }
    }

    fn push(&mut self, ts_us: u64, value: JsonValue) {
        if ts_us < self.start_us {
            self.start_us = ts_us;
        }
        if ts_us > self.end_us {
            self.end_us = ts_us;
        }
        self.values.push(value);
    }
}

fn event_log_to_update(event: &RTCEventLogEvent) -> (String, String) {
    match event {
        RTCEventLogEvent::SignalingState(s) => ("signalingstatechange".to_owned(), s.to_string()),
        RTCEventLogEvent::IceGatheringState(s) => {
            ("icegatheringstatechange".to_owned(), s.to_string())
        }
        RTCEventLogEvent::IceConnectionState(s) => {
            ("iceconnectionstatechange".to_owned(), s.to_string())
        }
        RTCEventLogEvent::PeerConnectionState(s) => {
            ("connectionstatechange".to_owned(), s.to_string())
        }
        RTCEventLogEvent::NegotiationNeeded => ("negotiationneeded".to_owned(), String::new()),
        RTCEventLogEvent::Description {
            local,
            sdp_type,
            error,
        } => {
            let base = if *local {
                "setLocalDescription"
            } else {
                "setRemoteDescription"
            };
            match error {
                None => (base.to_owned(), format!("type: {sdp_type}")),
                Some(err) => (
                    format!("{base}OnFailure"),
                    format!("type: {sdp_type}, error: {err}"),
                ),
            }
        }
        RTCEventLogEvent::IceCandidateError {
            error_code,
            error_text,
        } => (
            "icecandidateerror".to_owned(),
            format!("errorCode: {error_code}, errorText: {error_text}"),
        ),
        RTCEventLogEvent::CandidatePair {
            transport,
            change,
            pair,
        } => (
            "icecandidatepair".to_owned(),
            format!(
                "transport={transport:016x} change={change:?} local={} remote={}",
                pair.local, pair.remote
            ),
        ),
        other => (other.name().to_owned(), other.to_string()),
    }
}

fn api_call_to_update(kind: &ApiCallKind) -> (String, String) {
    match kind {
        ApiCallKind::CreateOffer => ("createOffer".to_owned(), String::new()),
        ApiCallKind::CreateAnswer => ("createAnswer".to_owned(), String::new()),
        ApiCallKind::SetLocalDescription(sdp) => ("setLocalDescription".to_owned(), sdp.clone()),
        ApiCallKind::SetRemoteDescription(sdp) => ("setRemoteDescription".to_owned(), sdp.clone()),
        ApiCallKind::AddIceCandidate(cand) => ("addIceCandidate".to_owned(), cand.clone()),
        ApiCallKind::RestartIce => ("restartIce".to_owned(), String::new()),
        ApiCallKind::DataChannelSend { label, len } => (
            "dataChannelSend".to_owned(),
            format!("label: {label}, bytes: {len}"),
        ),
        ApiCallKind::Close => ("close".to_owned(), String::new()),
    }
}

fn stats_type_str(entry: &RTCStatsReportEntry) -> &'static str {
    use crate::statistics::stats::RTCStatsType;
    match entry.stats_type() {
        RTCStatsType::Codec => "codec",
        RTCStatsType::InboundRTP => "inbound-rtp",
        RTCStatsType::OutboundRTP => "outbound-rtp",
        RTCStatsType::RemoteInboundRTP => "remote-inbound-rtp",
        RTCStatsType::RemoteOutboundRTP => "remote-outbound-rtp",
        RTCStatsType::MediaSource => "media-source",
        RTCStatsType::MediaPlayout => "media-playout",
        RTCStatsType::PeerConnection => "peer-connection",
        RTCStatsType::DataChannel => "data-channel",
        RTCStatsType::Transport => "transport",
        RTCStatsType::CandidatePair => "candidate-pair",
        RTCStatsType::LocalCandidate => "local-candidate",
        RTCStatsType::RemoteCandidate => "remote-candidate",
        RTCStatsType::Certificate => "certificate",
    }
}

fn serialize_stats_entry(entry: &RTCStatsReportEntry) -> BTreeMap<String, JsonValue> {
    let value = match entry {
        RTCStatsReportEntry::PeerConnection(s) => to_json_value(s),
        RTCStatsReportEntry::Transport(s) => to_json_value(s),
        RTCStatsReportEntry::IceCandidatePair(s) => to_json_value(s),
        RTCStatsReportEntry::LocalCandidate(s) => to_json_value(s),
        RTCStatsReportEntry::RemoteCandidate(s) => to_json_value(s),
        RTCStatsReportEntry::Certificate(s) => to_json_value(s),
        RTCStatsReportEntry::Codec(s) => to_json_value(s),
        RTCStatsReportEntry::DataChannel(s) => to_json_value(s),
        RTCStatsReportEntry::InboundRtp(s) => to_json_value(s),
        RTCStatsReportEntry::OutboundRtp(s) => to_json_value(s),
        RTCStatsReportEntry::RemoteInboundRtp(s) => to_json_value(s),
        RTCStatsReportEntry::RemoteOutboundRtp(s) => to_json_value(s),
        RTCStatsReportEntry::AudioSource(s) => to_json_value(s),
        RTCStatsReportEntry::VideoSource(s) => to_json_value(s),
        RTCStatsReportEntry::AudioPlayout(s) => to_json_value(s),
    };
    match value {
        Ok(JsonValue::Object(map)) => map,
        _ => BTreeMap::new(),
    }
}

/// Converts Unix microseconds into an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.mmmZ`)
/// using Howard Hinnant's civil-from-days algorithm with zero external dependencies.
fn format_iso8601_utc(unix_us: u64) -> String {
    let total_ms = unix_us / 1_000;
    let millis = total_ms % 1_000;
    let total_secs = total_ms / 1_000;
    let sec = total_secs % 60;
    let total_mins = total_secs / 60;
    let min = total_mins % 60;
    let total_hours = total_mins / 60;
    let hour = total_hours % 24;
    let days = (total_hours / 24) as i64;

    // Howard Hinnant's civil_from_days (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

// ============================================================================
// Lightweight pure-Rust JSON value + serde::Serializer (avoids adding deps)
// ============================================================================

#[derive(Debug, Clone)]
enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn to_json_string(&self, pretty: bool) -> String {
        let mut out = String::new();
        self.write_json(&mut out, pretty, 0);
        out
    }

    fn write_json(&self, out: &mut String, pretty: bool, indent: usize) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Uint(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Float(f) => {
                if f.is_finite() {
                    let _ = write!(out, "{f}");
                } else {
                    out.push_str("null");
                }
            }
            Self::String(s) => write_json_str(out, s),
            Self::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if pretty {
                        out.push('\n');
                        push_indent(out, indent + 2);
                    }
                    item.write_json(out, pretty, indent + 2);
                }
                if pretty {
                    out.push('\n');
                    push_indent(out, indent);
                }
                out.push(']');
            }
            Self::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if pretty {
                        out.push('\n');
                        push_indent(out, indent + 2);
                    }
                    write_json_str(out, k);
                    if pretty {
                        out.push_str(": ");
                    } else {
                        out.push(':');
                    }
                    v.write_json(out, pretty, indent + 2);
                }
                if pretty {
                    out.push('\n');
                    push_indent(out, indent);
                }
                out.push('}');
            }
        }
    }
}

fn push_indent(out: &mut String, spaces: usize) {
    for _ in 0..spaces {
        out.push(' ');
    }
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Debug)]
struct SerError(String);

impl fmt::Display for SerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SerError {}

impl ser::Error for SerError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

fn to_json_value<T: Serialize>(value: &T) -> Result<JsonValue, SerError> {
    value.serialize(JsonValueSerializer)
}

struct JsonValueSerializer;

impl Serializer for JsonValueSerializer {
    type Ok = JsonValue;
    type Error = SerError;
    type SerializeSeq = SeqSer;
    type SerializeTuple = SeqSer;
    type SerializeTupleStruct = SeqSer;
    type SerializeTupleVariant = TupleVariantSer;
    type SerializeMap = MapSer;
    type SerializeStruct = MapSer;
    type SerializeStructVariant = StructVariantSer;

    fn serialize_bool(self, v: bool) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Bool(v))
    }
    fn serialize_i8(self, v: i8) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Int(i64::from(v)))
    }
    fn serialize_i16(self, v: i16) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Int(i64::from(v)))
    }
    fn serialize_i32(self, v: i32) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Int(i64::from(v)))
    }
    fn serialize_i64(self, v: i64) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Int(v))
    }
    fn serialize_u8(self, v: u8) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Uint(u64::from(v)))
    }
    fn serialize_u16(self, v: u16) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Uint(u64::from(v)))
    }
    fn serialize_u32(self, v: u32) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Uint(u64::from(v)))
    }
    fn serialize_u64(self, v: u64) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Uint(v))
    }
    fn serialize_f32(self, v: f32) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Float(f64::from(v)))
    }
    fn serialize_f64(self, v: f64) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Float(v))
    }
    fn serialize_char(self, v: char) -> Result<JsonValue, SerError> {
        Ok(JsonValue::String(v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<JsonValue, SerError> {
        Ok(JsonValue::String(v.to_owned()))
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Array(
            v.iter().map(|&b| JsonValue::Uint(u64::from(b))).collect(),
        ))
    }
    fn serialize_none(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Null)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<JsonValue, SerError> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Null)
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Null)
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<JsonValue, SerError> {
        Ok(JsonValue::String(variant.to_owned()))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<JsonValue, SerError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<JsonValue, SerError> {
        let mut map = BTreeMap::new();
        map.insert(variant.to_owned(), value.serialize(self)?);
        Ok(JsonValue::Object(map))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<SeqSer, SerError> {
        Ok(SeqSer(Vec::with_capacity(len.unwrap_or(0))))
    }
    fn serialize_tuple(self, len: usize) -> Result<SeqSer, SerError> {
        Ok(SeqSer(Vec::with_capacity(len)))
    }
    fn serialize_tuple_struct(self, _name: &'static str, len: usize) -> Result<SeqSer, SerError> {
        Ok(SeqSer(Vec::with_capacity(len)))
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<TupleVariantSer, SerError> {
        Ok(TupleVariantSer {
            name: variant.to_owned(),
            items: Vec::with_capacity(len),
        })
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<MapSer, SerError> {
        Ok(MapSer {
            map: BTreeMap::new(),
            next_key: None,
        })
    }
    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<MapSer, SerError> {
        Ok(MapSer {
            map: BTreeMap::new(),
            next_key: None,
        })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<StructVariantSer, SerError> {
        Ok(StructVariantSer {
            name: variant.to_owned(),
            map: BTreeMap::new(),
        })
    }
}

struct SeqSer(Vec<JsonValue>);

impl SerializeSeq for SeqSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), SerError> {
        self.0.push(value.serialize(JsonValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Array(self.0))
    }
}

impl SerializeTuple for SeqSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Array(self.0))
    }
}

impl SerializeTupleStruct for SeqSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, value)
    }
    fn end(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Array(self.0))
    }
}

struct TupleVariantSer {
    name: String,
    items: Vec<JsonValue>,
}

impl SerializeTupleVariant for TupleVariantSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), SerError> {
        self.items.push(value.serialize(JsonValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<JsonValue, SerError> {
        let mut map = BTreeMap::new();
        map.insert(self.name, JsonValue::Array(self.items));
        Ok(JsonValue::Object(map))
    }
}

struct MapSer {
    map: BTreeMap<String, JsonValue>,
    next_key: Option<String>,
}

impl SerializeMap for MapSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), SerError> {
        let k = match key.serialize(JsonValueSerializer)? {
            JsonValue::String(s) => s,
            other => other.to_json_string(false),
        };
        self.next_key = Some(k);
        Ok(())
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), SerError> {
        let key = self
            .next_key
            .take()
            .ok_or_else(|| SerError("map value without key".to_owned()))?;
        self.map.insert(key, value.serialize(JsonValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Object(self.map))
    }
}

impl SerializeStruct for MapSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerError> {
        self.map
            .insert(key.to_owned(), value.serialize(JsonValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<JsonValue, SerError> {
        Ok(JsonValue::Object(self.map))
    }
}

struct StructVariantSer {
    name: String,
    map: BTreeMap<String, JsonValue>,
}

impl SerializeStructVariant for StructVariantSer {
    type Ok = JsonValue;
    type Error = SerError;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerError> {
        self.map
            .insert(key.to_owned(), value.serialize(JsonValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<JsonValue, SerError> {
        let mut outer = BTreeMap::new();
        outer.insert(self.name, JsonValue::Object(self.map));
        Ok(JsonValue::Object(outer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::flight_recorder::{
        FlightRecorder, FlightRecorderConfig, FlightRole, SessionHeader,
    };
    use crate::peer_connection::RTCPeerConnectionBuilder;
    use crate::peer_connection::sdp::RTCSdpType;
    use crate::peer_connection::state::{RTCPeerConnectionState, RTCSignalingState};
    use crate::statistics::StatsSelector;
    use std::time::{Duration, Instant};

    #[test]
    fn iso8601_formats_known_epochs_accurately() {
        assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00.000Z");
        // 2026-01-01T00:00:00.123Z = 1767225600 seconds + 123 ms
        assert_eq!(
            format_iso8601_utc(1_767_225_600_123_000),
            "2026-01-01T00:00:00.123Z"
        );
    }

    #[test]
    fn webrtc_internals_exporter_produces_valid_chrome_schema() {
        let start = Instant::now();
        let mut pc = RTCPeerConnectionBuilder::new().build(start).unwrap();
        pc.create_data_channel("chat", None).unwrap();
        let offer = pc.create_offer(None).unwrap();
        pc.set_local_description(start + Duration::from_millis(50), offer.clone())
            .unwrap();

        let snap1 = pc.get_stats(start + Duration::from_secs(1), StatsSelector::None);
        let snap2 = pc.get_stats(start + Duration::from_secs(2), StatsSelector::None);
        let snapshots = vec![(1_000_000u64, snap1), (2_000_000u64, snap2)];

        let event_log = RTCEventLog::from_records(
            Some(1_767_225_600_000_000),
            vec![
                RTCEventLogRecord {
                    at: Duration::from_millis(50),
                    event: RTCEventLogEvent::Description {
                        local: true,
                        sdp_type: RTCSdpType::Offer,
                        error: None,
                    },
                },
                RTCEventLogRecord {
                    at: Duration::from_millis(60),
                    event: RTCEventLogEvent::SignalingState(RTCSignalingState::HaveLocalOffer),
                },
                RTCEventLogRecord {
                    at: Duration::from_millis(120),
                    event: RTCEventLogEvent::PeerConnectionState(RTCPeerConnectionState::Connected),
                },
            ],
        );

        let mut recorder = FlightRecorder::with_header(
            FlightRecorderConfig::new(64 * 1024),
            SessionHeader {
                seed: 123,
                role: FlightRole::Offerer,
                created_unix_ms: 1_767_225_600_000,
                profile: "chrome".to_owned(),
            },
        );
        recorder.record_api_call(55_000, ApiCallKind::SetLocalDescription(offer.sdp));
        recorder.record_bwe_sample(1_000_000, 1_200_000, 22_000, 1, 0);
        recorder.record_bwe_sample(2_000_000, 2_400_000, 19_000, 0, 0);
        let trace = recorder.snapshot();

        let exporter = WebRtcInternalsExporter::new(WebRtcInternalsConfig {
            peer_connection_id: "42-1".to_owned(),
            pid: 42,
            rid: 7,
            lid: 1,
            url: "https://call.example.com/room/1".to_owned(),
            rtc_configuration: r#"{"bundlePolicy":"max-bundle"}"#.to_owned(),
            ..Default::default()
        });

        let json_str = exporter.export_json(Some(&event_log), &snapshots, Some(&trace));
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("must be valid JSON");

        // Top-level structure
        let user_agent = parsed["UserAgent"].as_str().unwrap();
        assert!(user_agent.starts_with("rtci/"), "{user_agent}");

        let pc_entry = &parsed["PeerConnections"]["42-1"];
        assert_eq!(pc_entry["pid"], 42);
        assert_eq!(pc_entry["rid"], 7);
        assert_eq!(pc_entry["lid"], 1);
        assert_eq!(pc_entry["url"], "https://call.example.com/room/1");
        assert_eq!(
            pc_entry["rtcConfiguration"],
            r#"{"bundlePolicy":"max-bundle"}"#
        );

        // updateLog entries
        let update_log = pc_entry["updateLog"].as_array().unwrap();
        assert!(update_log.len() >= 4, "{update_log:?}");
        assert!(
            update_log
                .iter()
                .any(|u| u["type"] == "setLocalDescription")
        );
        assert!(
            update_log
                .iter()
                .any(|u| u["type"] == "connectionstatechange" && u["value"] == "connected")
        );
        for item in update_log {
            assert!(item["time"].as_str().unwrap().ends_with('Z'));
        }

        // stats time-series arrays (Chrome encodes `values` as a JSON array string)
        let stats = pc_entry["stats"].as_object().unwrap();
        assert!(
            !stats.is_empty(),
            "stats should contain report + BWE series"
        );

        let bwe = stats
            .get("bweforvideo-targetEncBitrate")
            .expect("BWE series present");
        assert_eq!(bwe["statsType"], "bwe");
        assert_eq!(bwe["startTime"], "2026-01-01T00:00:01.000Z");
        assert_eq!(bwe["endTime"], "2026-01-01T00:00:02.000Z");
        let bwe_values: Vec<u64> = serde_json::from_str(bwe["values"].as_str().unwrap()).unwrap();
        assert_eq!(bwe_values, vec![1_200_000, 2_400_000]);

        // Verify PeerConnection stats series from get_stats snapshots
        let dc_opened_key = stats
            .keys()
            .find(|k| k.ends_with("-dataChannelsOpened"))
            .expect("peer-connection dataChannelsOpened series");
        let dc_series = &stats[dc_opened_key];
        assert_eq!(dc_series["statsType"], "peer-connection");
        let dc_values: Vec<u64> =
            serde_json::from_str(dc_series["values"].as_str().unwrap()).unwrap();
        assert_eq!(dc_values.len(), 2);
    }

    #[test]
    fn event_log_binary_decodes_and_escapes_special_json_characters() {
        use crate::observability::event_log::encode_event_log_header;
        let mut raw = encode_event_log_header(Some(1_767_225_600_000_000));
        RTCEventLogRecord {
            at: Duration::from_millis(25),
            event: RTCEventLogEvent::Description {
                local: false,
                sdp_type: RTCSdpType::Offer,
                error: Some("bad \"quote\" \\ slash\nline2\t\x01".to_owned()),
            },
        }
        .encode(&mut raw);

        let decoded = RTCEventLog::decode(&raw).unwrap();
        let json = export_webrtc_internals_json(
            Some(&decoded),
            &[],
            None,
            &WebRtcInternalsConfig {
                pretty: false,
                ..Default::default()
            },
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid escaped JSON");
        let log = parsed["PeerConnections"]["1-1"]["updateLog"]
            .as_array()
            .unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0]["type"], "setRemoteDescriptionOnFailure");
        assert!(
            log[0]["value"]
                .as_str()
                .unwrap()
                .contains("bad \"quote\" \\ slash\nline2\t\x01")
        );
    }
}
