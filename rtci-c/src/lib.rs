//! C11 and C++ FFI bindings for the [`rtci`] sans-I/O WebRTC engine.
//!
//! This crate exposes a thin, panic-safe, opaque-handle C API (`rtci.h`) over
//! [`rtci::peer_connection::RTCPeerConnection`]. In keeping with `rtci`'s sans-I/O
//! architecture, `rtci-c` performs no socket I/O and spawns no background threads: the
//! caller owns the event loop, UDP sockets, and monotonic clock (`now_us`).

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use bytes::BytesMut;
use rtci::data_channel::RTCDataChannelInit;
use rtci::media_stream::MediaStreamTrack;
use rtci::peer_connection::configuration::interceptor_registry::{
    Registry, register_default_interceptors,
};
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::{
    RTCConfiguration, RTCConfigurationBuilder, RTCIceServer,
};
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtci::rtp::packet::Packet as RtpPacket;
use rtci::rtp_transceiver::RTCRtpSenderId;
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtci::sansio::Protocol;
use rtci::shared::marshal::{Marshal, Unmarshal};
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtci::statistics::StatsSelector;
use rtci::statistics::report::{RTCStatsReport, RTCStatsReportEntry};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char};
use std::net::{IpAddr, SocketAddr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::slice;
use std::sync::OnceLock;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Null-terminated crate version returned by [`rtci_version`].
const VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

fn set_last_error(msg: impl Into<String>) {
    let mut s = msg.into();
    // Replace interior NULs so `CString::new` always succeeds.
    if s.as_bytes().contains(&0) {
        s = s.replace('\0', " ");
    }
    let cstr = CString::new(s).unwrap_or_default();
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = cstr;
    });
}

fn clear_last_error() {
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = CString::default();
    });
}

/// Returns a single process-wide monotonic anchor [`Instant`] without directly reading an
/// ambient clock inside `rtci-c`.
///
/// All caller-supplied `now_us` values are mapped relative to the connection's `origin_us`
/// as offsets from this anchor, preserving pure sans-I/O deterministic time progression.
fn base_instant() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(|| {
        let epoch = rtci::shared::time::wall_clock_now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        rtci::shared::time::SystemInstant::from_epoch(epoch).instant(epoch)
    })
}

/// Allocates an owned heap buffer containing `bytes` followed by a convenience NUL byte.
///
/// The returned pointer must be released via [`rtci_bytes_free`] with the same `len`
/// (which equals `bytes.len()`, excluding the trailing NUL).
fn alloc_owned_bytes(bytes: &[u8]) -> (*mut u8, usize) {
    let len = bytes.len();
    let mut buf = Vec::with_capacity(len + 1);
    buf.extend_from_slice(bytes);
    buf.push(0);
    let boxed: Box<[u8]> = buf.into_boxed_slice();
    let ptr = Box::into_raw(boxed) as *mut u8;
    (ptr, len)
}

/// Reads a required NUL-terminated UTF-8 C string.
///
/// # Safety
///
/// If `ptr` is non-null, it must point to a valid NUL-terminated byte string that remains
/// live for the duration of this call.
unsafe fn read_required_cstr<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, RtciStatus> {
    if ptr.is_null() {
        set_last_error(format!("null pointer for `{name}`"));
        return Err(RtciStatus::RtciErrNull);
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated C string.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str().map_err(|e| {
        set_last_error(format!("invalid UTF-8 in `{name}`: {e}"));
        RtciStatus::RtciErrInvalidArg
    })
}

/// Reads an optional NUL-terminated UTF-8 C string (`NULL` returns `Ok(None)`).
///
/// # Safety
///
/// If `ptr` is non-null, it must point to a valid NUL-terminated byte string that remains
/// live for the duration of this call.
unsafe fn read_optional_cstr<'a>(
    ptr: *const c_char,
    name: &str,
) -> Result<Option<&'a str>, RtciStatus> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated C string when non-null.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str().map(Some).map_err(|e| {
        set_last_error(format!("invalid UTF-8 in `{name}`: {e}"));
        RtciStatus::RtciErrInvalidArg
    })
}

/// Writes a NUL-terminated string into a caller-supplied buffer.
///
/// Always writes `text.len()` (bytes excluding the trailing NUL) to `*out_len` if `out_len`
/// is non-null. Returns [`RtciStatus::RtciErrBufferTooSmall`] when `buf` is null or
/// `cap < text.len() + 1`.
///
/// # Safety
///
/// - If `buf` is non-null, it must point to at least `cap` writable bytes.
/// - If `out_len` is non-null, it must be valid for writing a `usize`.
unsafe fn write_cstr_buf(
    text: &str,
    buf: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> RtciStatus {
    let bytes = text.as_bytes();
    if !out_len.is_null() {
        // SAFETY: Caller guarantees `out_len` is valid for writes when non-null.
        unsafe { *out_len = bytes.len() };
    }
    if buf.is_null() || cap < bytes.len() + 1 {
        set_last_error(format!(
            "buffer too small: need {} bytes (including NUL), got {cap}",
            bytes.len() + 1
        ));
        return RtciStatus::RtciErrBufferTooSmall;
    }
    // SAFETY: `buf` is non-null and has capacity >= `bytes.len() + 1`.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), bytes.len());
        *buf.add(bytes.len()) = 0;
    }
    RtciStatus::RtciOk
}

/// Monotonic C ABI version returned by [`rtci_abi_version`].
///
/// Bumped only when a binary-incompatible C ABI change is introduced.
pub const RTCI_ABI_VERSION: u32 = 1;

fn run_ffi(f: impl FnOnce() -> RtciStatus) -> RtciStatus {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(_) => {
            set_last_error("internal panic caught at FFI boundary");
            RtciStatus::RtciErrPanic
        }
    }
}

/// Status code returned by `rtci_*` C API functions.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum RtciStatus {
    /// Operation succeeded.
    RtciOk = 0,
    /// A required pointer argument was `NULL`.
    RtciErrNull = 1,
    /// An argument value was invalid (e.g. bad UTF-8, invalid IP address, out-of-range integer).
    RtciErrInvalidArg = 2,
    /// The caller-supplied output buffer was too small; retry with a larger buffer.
    RtciErrBufferTooSmall = 3,
    /// An underlying WebRTC / ICE / DTLS / SCTP protocol error occurred.
    RtciErrProtocol = 4,
    /// No pending event or timeout is currently available.
    RtciErrNoEvent = 5,
    /// No outgoing network packet is currently queued for transmission.
    RtciErrNoTransmit = 6,
    /// The requested operation is not supported in this build or configuration.
    RtciErrUnsupported = 7,
    /// An internal Rust panic was caught at the FFI boundary (never unwound into C/C++).
    RtciErrPanic = 8,
}

/// SDP session description type.
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum RtciSdpType {
    /// Initial or renegotiation SDP offer.
    RtciSdpOffer = 0,
    /// Final SDP answer.
    RtciSdpAnswer = 1,
    /// Provisional SDP answer.
    RtciSdpPranswer = 2,
    /// Rollback to the previous stable signaling state.
    RtciSdpRollback = 3,
}

/// Media track kind for [`rtci_pc_add_track`].
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum RtciMediaKind {
    /// Audio media track (e.g. `"audio/opus"`, `"audio/PCMU"`, `"audio/G722"`).
    RtciMediaAudio = 0,
    /// Video media track (e.g. `"video/VP8"`, `"video/VP9"`, `"video/H264"`, `"video/AV1"`).
    RtciMediaVideo = 1,
}

impl From<RtciMediaKind> for RtpCodecKind {
    fn from(kind: RtciMediaKind) -> Self {
        match kind {
            RtciMediaKind::RtciMediaAudio => Self::Audio,
            RtciMediaKind::RtciMediaVideo => Self::Video,
        }
    }
}

/// Overall peer connection state (aggregates ICE and DTLS transport states).
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum RtciConnectionState {
    /// Initial state before connection establishment begins.
    RtciConnStateNew = 0,
    /// ICE connectivity checks and/or DTLS handshake are in progress.
    RtciConnStateConnecting = 1,
    /// Both ICE and DTLS are connected.
    RtciConnStateConnected = 2,
    /// Connectivity has been lost temporarily.
    RtciConnStateDisconnected = 3,
    /// Connectivity or security establishment has failed permanently.
    RtciConnStateFailed = 4,
    /// The peer connection has been closed.
    RtciConnStateClosed = 5,
}

impl From<RTCPeerConnectionState> for RtciConnectionState {
    fn from(state: RTCPeerConnectionState) -> Self {
        match state {
            RTCPeerConnectionState::New => Self::RtciConnStateNew,
            RTCPeerConnectionState::Connecting => Self::RtciConnStateConnecting,
            RTCPeerConnectionState::Connected => Self::RtciConnStateConnected,
            RTCPeerConnectionState::Disconnected => Self::RtciConnStateDisconnected,
            RTCPeerConnectionState::Failed => Self::RtciConnStateFailed,
            RTCPeerConnectionState::Closed => Self::RtciConnStateClosed,
            _ => Self::RtciConnStateNew,
        }
    }
}

/// Discriminator tag for [`RtciEvent`].
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum RtciEventKind {
    /// Connection state changed (`connection_state` field is valid).
    RtciEventConnectionState = 0,
    /// A data channel opened (`channel_id` is valid; `data`/`len` holds its UTF-8 label).
    RtciEventDataChannelOpen = 1,
    /// A data channel message arrived (`channel_id`, `is_string`, `data`, and `len` are valid).
    RtciEventDataChannelMessage = 2,
    /// A data channel closed (`channel_id` is valid).
    RtciEventDataChannelClose = 3,
    /// A local ICE candidate was surfaced (`data`/`len` holds the SDP candidate string, or empty
    /// string for end-of-candidates).
    RtciEventIceCandidate = 4,
}

/// Tagged event returned by [`rtci_pc_poll_event`].
///
/// Whenever `data` is non-null, the caller owns that buffer and must release it by calling
/// [`rtci_event_free_payload`] (or [`rtci_bytes_free`]).
#[repr(C)]
#[derive(Debug)]
pub struct RtciEvent {
    /// Size of `RtciEvent` in bytes (`sizeof(RtciEvent)`), populated by the library for ABI
    /// forward-compatibility checks.
    pub struct_size: usize,
    /// Identifies which fields of this event are populated.
    pub kind: RtciEventKind,
    /// Valid when `kind == RTCI_EVENT_CONNECTION_STATE`.
    pub connection_state: RtciConnectionState,
    /// Valid for `RTCI_EVENT_DATA_CHANNEL_OPEN`, `RTCI_EVENT_DATA_CHANNEL_MESSAGE`, and
    /// `RTCI_EVENT_DATA_CHANNEL_CLOSE`.
    pub channel_id: u64,
    /// Valid when `kind == RTCI_EVENT_DATA_CHANNEL_MESSAGE` (`true` for UTF-8 text, `false`
    /// for binary).
    pub is_string: bool,
    /// Optional heap-allocated payload owned by the caller until freed with
    /// [`rtci_event_free_payload`]. Always followed by a NUL byte at `data[len]` when non-null.
    pub data: *mut u8,
    /// Length of `data` in bytes (excluding the convenience trailing NUL byte).
    pub len: usize,
    /// Reserved for future ABI-compatible fields; always zeroed by the library.
    pub reserved: [u64; 4],
}

impl Default for RtciEvent {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>(),
            kind: RtciEventKind::RtciEventConnectionState,
            connection_state: RtciConnectionState::RtciConnStateNew,
            channel_id: 0,
            is_string: false,
            data: ptr::null_mut(),
            len: 0,
            reserved: [0; 4],
        }
    }
}

/// Opaque configuration handle used to create an [`RtciPeerConnection`].
pub struct RtciConfig {
    ice_servers: Vec<RTCIceServer>,
}

enum QueuedEvent {
    ConnectionState(RtciConnectionState),
    DataChannelOpen {
        channel_id: u64,
        label: Vec<u8>,
    },
    DataChannelMessage {
        channel_id: u64,
        is_string: bool,
        data: Vec<u8>,
    },
    DataChannelClose {
        channel_id: u64,
    },
    IceCandidate(Vec<u8>),
}

impl QueuedEvent {
    fn into_ffi(self) -> RtciEvent {
        match self {
            Self::ConnectionState(connection_state) => RtciEvent {
                kind: RtciEventKind::RtciEventConnectionState,
                connection_state,
                ..Default::default()
            },
            Self::DataChannelOpen { channel_id, label } => {
                let (data, len) = alloc_owned_bytes(&label);
                RtciEvent {
                    kind: RtciEventKind::RtciEventDataChannelOpen,
                    channel_id,
                    data,
                    len,
                    ..Default::default()
                }
            }
            Self::DataChannelMessage {
                channel_id,
                is_string,
                data: payload,
            } => {
                let (data, len) = alloc_owned_bytes(&payload);
                RtciEvent {
                    kind: RtciEventKind::RtciEventDataChannelMessage,
                    channel_id,
                    is_string,
                    data,
                    len,
                    ..Default::default()
                }
            }
            Self::DataChannelClose { channel_id } => RtciEvent {
                kind: RtciEventKind::RtciEventDataChannelClose,
                channel_id,
                ..Default::default()
            },
            Self::IceCandidate(cand) => {
                let (data, len) = alloc_owned_bytes(&cand);
                RtciEvent {
                    kind: RtciEventKind::RtciEventIceCandidate,
                    data,
                    len,
                    ..Default::default()
                }
            }
        }
    }
}

/// Opaque sans-I/O WebRTC peer connection handle.
///
/// Not thread-safe: a single [`RtciPeerConnection`] must be driven from one thread at a time
/// (or externally synchronized by the caller).
pub struct RtciPeerConnection {
    inner: RTCPeerConnection,
    origin_instant: Instant,
    origin_us: u64,
    last_now: Instant,
    pending_write: Option<TaggedBytesMut>,
    senders: Vec<RTCRtpSenderId>,
    pending_events: VecDeque<QueuedEvent>,
    pending_rtp: VecDeque<(u32, Vec<u8>)>,
    pending_kfr: VecDeque<u64>,
}

impl RtciPeerConnection {
    fn register_sender(&mut self, id: RTCRtpSenderId) -> u64 {
        if let Some(pos) = self.senders.iter().position(|&s| s == id) {
            return pos as u64;
        }
        let pos = self.senders.len();
        self.senders.push(id);
        pos as u64
    }

    fn pump_inner_events(&mut self) {
        while let Some(event) = self.inner.poll_event() {
            match event {
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                    self.pending_events
                        .push_back(QueuedEvent::ConnectionState(state.into()));
                }
                RTCPeerConnectionEvent::OnDataChannel(dc_event) => match dc_event {
                    RTCDataChannelEvent::OnOpen(channel_id) => {
                        let label = self
                            .inner
                            .data_channel(channel_id)
                            .map(|dc| dc.label().as_bytes().to_vec())
                            .unwrap_or_default();
                        self.pending_events.push_back(QueuedEvent::DataChannelOpen {
                            channel_id: channel_id as u64,
                            label,
                        });
                    }
                    RTCDataChannelEvent::OnClose(channel_id) => {
                        self.pending_events
                            .push_back(QueuedEvent::DataChannelClose {
                                channel_id: channel_id as u64,
                            });
                    }
                    _ => {}
                },
                RTCPeerConnectionEvent::OnIceCandidateEvent(ice_event) => {
                    let candidate_str = match ice_event.candidate {
                        Some(c) if c.end_of_candidates => String::new(),
                        Some(c) => c.to_json().map(|init| init.candidate).unwrap_or_default(),
                        None => String::new(),
                    };
                    self.pending_events
                        .push_back(QueuedEvent::IceCandidate(candidate_str.into_bytes()));
                }
                RTCPeerConnectionEvent::OnKeyFrameRequest { sender, .. } => {
                    let handle = self.register_sender(sender);
                    self.pending_kfr.push_back(handle);
                }
                _ => {}
            }
        }
    }

    fn pump_inner_reads(&mut self) {
        while let Some(TaggedRTCMessage { message, .. }) = self.inner.poll_read() {
            match message {
                RTCMessage::DataChannelMessage(channel_id, dc_msg) => {
                    self.pending_events
                        .push_back(QueuedEvent::DataChannelMessage {
                            channel_id: channel_id as u64,
                            is_string: dc_msg.is_string,
                            data: dc_msg.data.to_vec(),
                        });
                }
                RTCMessage::RtpPacket(_track_id, rtp_packet) => {
                    if let Ok(raw) = rtp_packet.marshal() {
                        self.pending_rtp
                            .push_back((rtp_packet.header.ssrc, raw.to_vec()));
                    }
                }
                _ => {}
            }
        }
    }

    fn advance_time(&mut self, now_us: u64) -> Instant {
        let delta_us = now_us.saturating_sub(self.origin_us);
        let inst = self.origin_instant + Duration::from_micros(delta_us);
        if inst > self.last_now {
            self.last_now = inst;
        }
        self.last_now
    }

    fn instant_to_us(&self, inst: Instant) -> u64 {
        let delta = inst.saturating_duration_since(self.origin_instant);
        let delta_us = u64::try_from(delta.as_micros()).unwrap_or(u64::MAX);
        self.origin_us.saturating_add(delta_us)
    }
}

/// Returns the NUL-terminated `rtci-c` library version string (e.g. `"0.8.0"`).
///
/// The returned pointer has static lifetime and must not be freed.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub extern "C" fn rtci_version() -> *const c_char {
    VERSION_CSTR.as_ptr().cast::<c_char>()
}

/// Returns the monotonic C ABI version of this `rtci-c` binary ([`RTCI_ABI_VERSION`]).
///
/// C/C++ callers can compare this value against the compile-time `RTCI_ABI_VERSION` constant from
/// `rtci.h` to verify binary compatibility when dynamically linking.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub extern "C" fn rtci_abi_version() -> u32 {
    RTCI_ABI_VERSION
}

/// Returns the last error message recorded on the calling thread as a NUL-terminated UTF-8 string.
///
/// Returns an empty string `""` if no error has occurred on this thread. The returned pointer is
/// valid until the next `rtci_*` call on the same thread and must not be freed.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub extern "C" fn rtci_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| slot.borrow().as_ptr())
}

/// Frees a byte buffer previously returned in [`RtciEvent::data`].
///
/// Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// If `data` is non-null, it must be a pointer returned by `rtci-c` (such as [`RtciEvent::data`])
/// with its exact matching `len`, and it must not have been freed already.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_bytes_free(data: *mut u8, len: usize) {
    if data.is_null() {
        return;
    }
    let slice_ptr = ptr::slice_from_raw_parts_mut(data, len + 1);
    // SAFETY: `alloc_owned_bytes` allocated a `Box<[u8]>` of length `len + 1` via `Box::into_raw`.
    unsafe {
        drop(Box::from_raw(slice_ptr));
    }
}

/// Frees any heap payload attached to `event` and resets `event->data` to `NULL` and
/// `event->len` to `0`.
///
/// Calling this function on `NULL` or on an event with `data == NULL` is a safe no-op, so it
/// is idempotent.
///
/// # Safety
///
/// If `event` is non-null, it must point to a valid [`RtciEvent`] populated by
/// [`rtci_pc_poll_event`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_event_free_payload(event: *mut RtciEvent) {
    if event.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `event` is a valid mutable pointer to `RtciEvent`.
    let ev = unsafe { &mut *event };
    if !ev.data.is_null() {
        let data = ev.data;
        let len = ev.len;
        ev.data = ptr::null_mut();
        ev.len = 0;
        // SAFETY: `data` and `len` were created by `alloc_owned_bytes` in `rtci_pc_poll_event`.
        unsafe { rtci_bytes_free(data, len) };
    }
}

/// Allocates a new default [`RtciConfig`].
///
/// Release the returned handle with [`rtci_config_free`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub extern "C" fn rtci_config_new() -> *mut RtciConfig {
    clear_last_error();
    Box::into_raw(Box::new(RtciConfig {
        ice_servers: Vec::new(),
    }))
}

/// Adds one or more STUN, TURN, or TURNS server URLs (with optional credentials) to `cfg`.
///
/// `url` may be a single URI (e.g. `"stun:stun.example.org:3478"`) or a comma-separated list of
/// URIs sharing the same credentials (e.g.
/// `"turn:turn.example.org:3478?transport=udp,turns:turn.example.org:5349?transport=tcp"`).
/// `username` and `credential` may be `NULL` for STUN servers.
///
/// # Safety
///
/// - `cfg` must be a valid pointer returned by [`rtci_config_new`].
/// - `url` must be a valid NUL-terminated UTF-8 string.
/// - `username` and `credential`, if non-null, must be valid NUL-terminated UTF-8 strings.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_config_add_ice_server(
    cfg: *mut RtciConfig,
    url: *const c_char,
    username: *const c_char,
    credential: *const c_char,
) -> RtciStatus {
    run_ffi(|| {
        if cfg.is_null() {
            set_last_error("null pointer for `cfg`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `url` is a valid C string when non-null.
        let url_str = match unsafe { read_required_cstr(url, "url") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        let urls: Vec<String> = url_str
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if urls.is_empty() {
            set_last_error("`url` must contain at least one non-empty ICE server URI");
            return RtciStatus::RtciErrInvalidArg;
        }
        // SAFETY: Caller guarantees `username` is a valid C string when non-null.
        let user_str = match unsafe { read_optional_cstr(username, "username") } {
            Ok(s) => s.unwrap_or_default(),
            Err(status) => return status,
        };
        // SAFETY: Caller guarantees `credential` is a valid C string when non-null.
        let cred_str = match unsafe { read_optional_cstr(credential, "credential") } {
            Ok(s) => s.unwrap_or_default(),
            Err(status) => return status,
        };

        // SAFETY: `cfg` was checked non-null and caller guarantees exclusive access.
        let config = unsafe { &mut *cfg };
        config.ice_servers.push(RTCIceServer {
            urls,
            username: user_str.to_owned(),
            credential: cred_str.to_owned(),
        });
        clear_last_error();
        RtciStatus::RtciOk
    })
}

/// Frees an [`RtciConfig`] created by [`rtci_config_new`].
///
/// Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// If `cfg` is non-null, it must be a valid pointer returned by [`rtci_config_new`] and not
/// already freed.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_config_free(cfg: *mut RtciConfig) {
    if cfg.is_null() {
        return;
    }
    // SAFETY: Caller transfers ownership of the `Box<RtciConfig>` created by `rtci_config_new`.
    unsafe {
        drop(Box::from_raw(cfg));
    }
}

/// Creates a new sans-I/O [`RtciPeerConnection`] anchored at the caller's monotonic timestamp
/// `now_us` (in microseconds).
///
/// `cfg` may be `NULL` to use default configuration. Returns `NULL` on error (inspect
/// [`rtci_last_error`] for details). Release the returned handle with [`rtci_pc_free`].
///
/// # Safety
///
/// If `cfg` is non-null, it must point to a valid [`RtciConfig`] created by [`rtci_config_new`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_new(
    cfg: *const RtciConfig,
    now_us: u64,
) -> *mut RtciPeerConnection {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let rtc_cfg: RTCConfiguration = if cfg.is_null() {
            RTCConfigurationBuilder::new().build()
        } else {
            // SAFETY: Caller guarantees `cfg` is a valid `RtciConfig` pointer when non-null.
            let c = unsafe { &*cfg };
            RTCConfigurationBuilder::new()
                .with_ice_servers(c.ice_servers.clone())
                .build()
        };

        let mut media_engine = MediaEngine::default();
        if let Err(e) = media_engine.register_default_codecs() {
            set_last_error(format!("failed to register default codecs: {e}"));
            return ptr::null_mut();
        }
        let registry = match register_default_interceptors(Registry::new(), &mut media_engine) {
            Ok(r) => r,
            Err(e) => {
                set_last_error(format!("failed to register default interceptors: {e}"));
                return ptr::null_mut();
            }
        };

        let origin_instant = base_instant();
        match RTCPeerConnectionBuilder::new()
            .with_configuration(rtc_cfg)
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build(origin_instant)
        {
            Ok(inner) => {
                clear_last_error();
                Box::into_raw(Box::new(RtciPeerConnection {
                    inner,
                    origin_instant,
                    origin_us: now_us,
                    last_now: origin_instant,
                    pending_write: None,
                    senders: Vec::new(),
                    pending_events: VecDeque::new(),
                    pending_rtp: VecDeque::new(),
                    pending_kfr: VecDeque::new(),
                }))
            }
            Err(e) => {
                set_last_error(format!("failed to build peer connection: {e}"));
                ptr::null_mut()
            }
        }
    }));

    match result {
        Ok(ptr) => ptr,
        Err(_) => {
            set_last_error("internal panic caught in rtci_pc_new");
            ptr::null_mut()
        }
    }
}

/// Frees an [`RtciPeerConnection`] created by [`rtci_pc_new`].
///
/// Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// If `pc` is non-null, it must be a valid pointer returned by [`rtci_pc_new`] and not
/// already freed.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_free(pc: *mut RtciPeerConnection) {
    if pc.is_null() {
        return;
    }
    // SAFETY: Caller transfers ownership of the `Box<RtciPeerConnection>` created by `rtci_pc_new`.
    unsafe {
        drop(Box::from_raw(pc));
    }
}

/// Closes the peer connection and all of its transports and data channels.
///
/// # Safety
///
/// `pc` must be a valid pointer returned by [`rtci_pc_new`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_close(pc: *mut RtciPeerConnection) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.close() {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("close failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Creates an in-band WebRTC data channel and writes its connection-local handle to `*out_id`.
///
/// - `ordered`: `true` for ordered delivery, `false` to allow out-of-order delivery.
/// - `max_retransmits`: `< 0` for reliable delivery; `0..=65535` for partial reliability.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `label` must be a valid NUL-terminated UTF-8 string.
/// - `out_id` must be a valid writable pointer to `uint64_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_create_data_channel(
    pc: *mut RtciPeerConnection,
    label: *const c_char,
    ordered: bool,
    max_retransmits: i32,
    out_id: *mut u64,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_id.is_null() {
            set_last_error("null pointer for `pc` or `out_id`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `label` is a valid NUL-terminated C string.
        let label_str = match unsafe { read_required_cstr(label, "label") } {
            Ok(s) => s,
            Err(status) => return status,
        };

        let max_retx = if max_retransmits < 0 {
            None
        } else if let Ok(v) = u16::try_from(max_retransmits) {
            Some(v)
        } else {
            set_last_error(format!(
                "`max_retransmits` out of range (expected < 0 or 0..=65535, got {max_retransmits})"
            ));
            return RtciStatus::RtciErrInvalidArg;
        };

        let mut init = RTCDataChannelInit::new().with_ordered(ordered);
        init.max_retransmits = max_retx;

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.create_data_channel(label_str, Some(init)) {
            Ok(dc) => {
                let id = dc.id() as u64;
                // SAFETY: `out_id` was checked non-null and caller guarantees writability.
                unsafe { *out_id = id };
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("create_data_channel failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Adds a local audio or video media track to `pc` and writes its connection-local sender handle
/// to `*out_sender_id`.
///
/// - `kind`: [`RtciMediaKind::RtciMediaAudio`] or [`RtciMediaKind::RtciMediaVideo`].
/// - `mime_type`: standard WebRTC codec MIME type (e.g. `"audio/opus"`, `"video/VP8"`,
///   `"video/VP9"`, `"video/H264"`, `"video/AV1"`).
/// - `clock_rate`: RTP clock rate in Hz (e.g. `48000` for Opus, `90000` for video).
/// - `channels`: channel count (`2` for stereo Opus, `0` for video).
/// - `ssrc`: outbound SSRC, or `0` to let `rtci` allocate an unused random SSRC automatically.
/// - `track_id`: non-empty UTF-8 track identifier.
/// - `stream_id`: optional UTF-8 media stream identifier (`NULL` or `""` for default).
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `mime_type` and `track_id` must be valid NUL-terminated UTF-8 strings.
/// - `stream_id`, if non-null, must be a valid NUL-terminated UTF-8 string.
/// - `out_sender_id` must be a valid writable pointer to `uint64_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_add_track(
    pc: *mut RtciPeerConnection,
    kind: RtciMediaKind,
    mime_type: *const c_char,
    clock_rate: u32,
    channels: u16,
    ssrc: u32,
    track_id: *const c_char,
    stream_id: *const c_char,
    out_sender_id: *mut u64,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_sender_id.is_null() {
            set_last_error("null pointer for `pc` or `out_sender_id`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `mime_type` is a valid C string when non-null.
        let mime_str = match unsafe { read_required_cstr(mime_type, "mime_type") } {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => {
                set_last_error("`mime_type` must not be empty");
                return RtciStatus::RtciErrInvalidArg;
            }
            Err(status) => return status,
        };
        if clock_rate == 0 {
            set_last_error("`clock_rate` must be greater than zero");
            return RtciStatus::RtciErrInvalidArg;
        }
        // SAFETY: Caller guarantees `track_id` is a valid C string when non-null.
        let track_id_str = match unsafe { read_required_cstr(track_id, "track_id") } {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => {
                set_last_error("`track_id` must not be empty");
                return RtciStatus::RtciErrInvalidArg;
            }
            Err(status) => return status,
        };
        // SAFETY: Caller guarantees `stream_id` is a valid C string when non-null.
        let stream_id_str = match unsafe { read_optional_cstr(stream_id, "stream_id") } {
            Ok(s) => s.unwrap_or_default(),
            Err(status) => return status,
        };

        let codec = RTCRtpCodec {
            mime_type: mime_str.to_owned(),
            clock_rate,
            channels,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: Vec::new(),
        };
        let track = MediaStreamTrack::new(
            stream_id_str.to_owned(),
            track_id_str.to_owned(),
            track_id_str.to_owned(),
            kind.into(),
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: (ssrc != 0).then_some(ssrc),
                    ..Default::default()
                },
                codec,
                ..Default::default()
            }],
        );

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.add_track(track) {
            Ok(sender_id) => {
                let handle = conn.register_sender(sender_id);
                // SAFETY: `out_sender_id` was checked non-null and caller guarantees writability.
                unsafe { *out_sender_id = handle };
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("add_track failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Writes a marshaled RTP packet to the local media sender identified by `sender_id`.
///
/// `packet_bytes` must contain a valid wire-format RFC 3550 RTP packet (header + payload).
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `packet_bytes` must be non-null and valid for reading `packet_len` bytes.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_write_rtp(
    pc: *mut RtciPeerConnection,
    sender_id: u64,
    packet_bytes: *const u8,
    packet_len: usize,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || packet_bytes.is_null() {
            set_last_error("null pointer for `pc` or `packet_bytes`");
            return RtciStatus::RtciErrNull;
        }
        if packet_len == 0 {
            set_last_error("`packet_len` must be greater than zero");
            return RtciStatus::RtciErrInvalidArg;
        }
        let Ok(sender_idx) = usize::try_from(sender_id) else {
            set_last_error("`sender_id` out of range");
            return RtciStatus::RtciErrInvalidArg;
        };

        // SAFETY: `packet_bytes` is non-null and caller guarantees `packet_len` readable bytes.
        let mut raw = unsafe { slice::from_raw_parts(packet_bytes, packet_len) };
        let packet = match RtpPacket::unmarshal(&mut raw) {
            Ok(p) => p,
            Err(e) => {
                set_last_error(format!("invalid RTP packet: {e}"));
                return RtciStatus::RtciErrInvalidArg;
            }
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        let now = conn.last_now;
        let Some(&rtci_sender_id) = conn.senders.get(sender_idx) else {
            set_last_error(format!("unknown RTP sender id {sender_id}"));
            return RtciStatus::RtciErrInvalidArg;
        };
        let Some(mut sender) = conn.inner.rtp_sender(rtci_sender_id) else {
            set_last_error(format!("unknown RTP sender id {sender_id}"));
            return RtciStatus::RtciErrInvalidArg;
        };

        match sender.write_rtp(now, packet) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("write_rtp failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Sends an RFC 4585 Picture Loss Indication (PLI) RTCP feedback packet requesting a key frame
/// for the remote media stream with SSRC `media_ssrc`.
///
/// # Safety
///
/// `pc` must be a valid pointer returned by [`rtci_pc_new`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_send_pli(
    pc: *mut RtciPeerConnection,
    media_ssrc: u32,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        let now = conn.last_now;
        let receiver_ids: Vec<_> = conn.inner.get_receivers().collect();

        // Prefer the receiver whose remote track owns `media_ssrc`, then fall back to the first
        // video receiver, then any receiver.
        let mut target_receiver = None;
        let mut first_video = None;
        for &rid in &receiver_ids {
            if let Some(rx) = conn.inner.rtp_receiver(rid) {
                let track = rx.track();
                if track.ssrcs().any(|s| s == media_ssrc) {
                    target_receiver = Some(rid);
                    break;
                }
                if first_video.is_none() && track.kind() == RtpCodecKind::Video {
                    first_video = Some(rid);
                }
            }
        }
        let Some(rid) = target_receiver
            .or(first_video)
            .or_else(|| receiver_ids.first().copied())
        else {
            set_last_error("no RTP receiver available to send PLI");
            return RtciStatus::RtciErrInvalidArg;
        };

        let Some(mut receiver) = conn.inner.rtp_receiver(rid) else {
            set_last_error("RTP receiver no longer exists");
            return RtciStatus::RtciErrProtocol;
        };
        let pli = Box::new(PictureLossIndication {
            sender_ssrc: 0,
            media_ssrc,
        });
        match receiver.write_rtcp(now, vec![pli]) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("send_pli failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Marks the connection for an ICE restart so the next call to [`rtci_pc_create_offer`] generates
/// fresh ICE credentials (`ice-ufrag` / `ice-pwd`) per W3C `RTCPeerConnection.restartIce()`.
///
/// # Safety
///
/// `pc` must be a valid pointer returned by [`rtci_pc_new`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_restart_ice(pc: *mut RtciPeerConnection) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        conn.inner.restart_ice();
        clear_last_error();
        RtciStatus::RtciOk
    })
}

/// Copies the 32-byte RFC 9266 `tls-exporter` DTLS channel binding (`EXPORTER-Channel-Binding`)
/// into `out_buf_32`.
///
/// Returns [`RtciStatus::RtciErrNoEvent`] if the DTLS handshake has not yet completed or the
/// transport is closed/failed.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `out_buf_32` must be non-null and valid for writing at least 32 bytes.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_channel_binding(
    pc: *const RtciPeerConnection,
    out_buf_32: *mut u8,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_buf_32.is_null() {
            set_last_error("null pointer for `pc` or `out_buf_32`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees valid shared access.
        let conn = unsafe { &*pc };
        match conn.inner.channel_binding() {
            Some(binding) => {
                // SAFETY: `out_buf_32` was checked non-null and caller guarantees 32 writable bytes.
                unsafe {
                    ptr::copy_nonoverlapping(binding.as_ptr(), out_buf_32, binding.len());
                }
                clear_last_error();
                RtciStatus::RtciOk
            }
            None => {
                set_last_error(
                    "DTLS channel binding is not available (handshake incomplete or closed)",
                );
                RtciStatus::RtciErrNoEvent
            }
        }
    })
}

fn serialize_stats_report_json(report: &RTCStatsReport) -> Result<String, serde_json::Error> {
    let mut map = serde_json::Map::with_capacity(report.len());
    for entry in report.iter() {
        let id = entry.id().to_owned();
        let mut val = match entry {
            RTCStatsReportEntry::PeerConnection(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::Transport(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::IceCandidatePair(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::LocalCandidate(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::RemoteCandidate(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::Certificate(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::Codec(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::DataChannel(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::InboundRtp(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::OutboundRtp(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::RemoteInboundRtp(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::RemoteOutboundRtp(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::AudioSource(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::VideoSource(s) => serde_json::to_value(s)?,
            RTCStatsReportEntry::AudioPlayout(s) => serde_json::to_value(s)?,
            _ => continue,
        };
        if let RTCStatsReportEntry::Transport(_) = entry
            && let Some(group) = report.tls_group(&id)
            && let Some(obj) = val.as_object_mut()
        {
            obj.insert(
                "tlsGroup".to_owned(),
                serde_json::Value::String(group.to_owned()),
            );
        }
        map.insert(id, val);
    }
    serde_json::to_string(&serde_json::Value::Object(map))
}

/// Serializes a live W3C `RTCStatsReport` snapshot as UTF-8 JSON into `out_buf`.
///
/// The JSON object maps each stats dictionary `id` to its W3C stats object (including transport
/// `tlsGroup` when negotiated). `*out_len` always receives the JSON byte length excluding the
/// trailing NUL byte. If `out_buf` is `NULL` or `cap < *out_len + 1`, returns
/// [`RtciStatus::RtciErrBufferTooSmall`].
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - If `out_buf` is non-null, it must have at least `cap` writable bytes.
/// - If `out_len` is non-null, it must be valid for writing a `size_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_get_stats_json(
    pc: *mut RtciPeerConnection,
    out_buf: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        let report = conn.inner.get_stats(conn.last_now, StatsSelector::None);
        let json = match serialize_stats_report_json(&report) {
            Ok(j) => j,
            Err(e) => {
                set_last_error(format!("failed to serialize stats JSON: {e}"));
                return RtciStatus::RtciErrProtocol;
            }
        };
        // SAFETY: Caller guarantees `out_buf`/`cap`/`out_len` validity.
        let status = unsafe { write_cstr_buf(&json, out_buf, cap, out_len) };
        if status == RtciStatus::RtciOk {
            clear_last_error();
        }
        status
    })
}

/// Polls the next inbound RTP packet received by `pc` into caller-supplied buffer `buf`.
///
/// Writes the packet's SSRC to `*out_ssrc` (if non-null) and the wire-format RTP byte length to
/// `*out_len`. Returns [`RtciStatus::RtciErrNoEvent`] when no inbound RTP packet is queued.
///
/// If `buf` is `NULL` or `cap < *out_len`, the packet is retained internally and
/// [`RtciStatus::RtciErrBufferTooSmall`] is returned so the caller can retry with a larger buffer.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `out_len` must be a valid writable pointer to `size_t`.
/// - If `out_ssrc` is non-null, it must be valid for writing a `uint32_t`.
/// - If `buf` is non-null, it must have at least `cap` writable bytes.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_poll_rtp(
    pc: *mut RtciPeerConnection,
    out_ssrc: *mut u32,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_len.is_null() {
            set_last_error("null pointer for `pc` or `out_len`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        if conn.pending_rtp.is_empty() {
            conn.pump_inner_reads();
        }
        let Some(&(ssrc, ref raw)) = conn.pending_rtp.front() else {
            return RtciStatus::RtciErrNoEvent;
        };

        let pkt_len = raw.len();
        // SAFETY: `out_len` was checked non-null and caller guarantees writability.
        unsafe { *out_len = pkt_len };
        if !out_ssrc.is_null() {
            // SAFETY: Caller guarantees `out_ssrc` is valid for writes when non-null.
            unsafe { *out_ssrc = ssrc };
        }
        if buf.is_null() || cap < pkt_len {
            set_last_error(format!(
                "RTP buffer too small: need {pkt_len} bytes, got {cap}"
            ));
            return RtciStatus::RtciErrBufferTooSmall;
        }
        // SAFETY: `buf` is non-null and has capacity >= `pkt_len`.
        unsafe {
            if pkt_len > 0 {
                ptr::copy_nonoverlapping(raw.as_ptr(), buf, pkt_len);
            }
        }
        conn.pending_rtp.pop_front();
        clear_last_error();
        RtciStatus::RtciOk
    })
}

/// Polls the next pending key-frame request (PLI / FIR) for a local outbound media sender.
///
/// Writes the `sender_id` handle (as returned by [`rtci_pc_add_track`]) to `*out_sender_id` and
/// returns [`RtciStatus::RtciOk`], or returns [`RtciStatus::RtciErrNoEvent`] when none is queued.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `out_sender_id` must be a valid writable pointer to `uint64_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_poll_key_frame_request(
    pc: *mut RtciPeerConnection,
    out_sender_id: *mut u64,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_sender_id.is_null() {
            set_last_error("null pointer for `pc` or `out_sender_id`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        if conn.pending_kfr.is_empty() {
            conn.pump_inner_events();
        }
        let Some(sender_id) = conn.pending_kfr.pop_front() else {
            return RtciStatus::RtciErrNoEvent;
        };
        // SAFETY: `out_sender_id` was checked non-null and caller guarantees writability.
        unsafe { *out_sender_id = sender_id };
        clear_last_error();
        RtciStatus::RtciOk
    })
}

/// Generates an SDP offer and writes the NUL-terminated SDP text into `buf`.
///
/// `*out_len` always receives the SDP byte length excluding the trailing NUL byte. If `buf` is
/// `NULL` or `cap < *out_len + 1`, returns [`RtciStatus::RtciErrBufferTooSmall`].
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - If `buf` is non-null, it must have at least `cap` writable bytes.
/// - If `out_len` is non-null, it must be valid for writing a `size_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_create_offer(
    pc: *mut RtciPeerConnection,
    buf: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.create_offer(None) {
            Ok(offer) => {
                // SAFETY: Caller guarantees `buf`/`cap`/`out_len` validity.
                let status = unsafe { write_cstr_buf(&offer.sdp, buf, cap, out_len) };
                if status == RtciStatus::RtciOk {
                    clear_last_error();
                }
                status
            }
            Err(e) => {
                set_last_error(format!("create_offer failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Generates an SDP answer and writes the NUL-terminated SDP text into `buf`.
///
/// `*out_len` always receives the SDP byte length excluding the trailing NUL byte. If `buf` is
/// `NULL` or `cap < *out_len + 1`, returns [`RtciStatus::RtciErrBufferTooSmall`].
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - If `buf` is non-null, it must have at least `cap` writable bytes.
/// - If `out_len` is non-null, it must be valid for writing a `size_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_create_answer(
    pc: *mut RtciPeerConnection,
    buf: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.create_answer(None) {
            Ok(answer) => {
                // SAFETY: Caller guarantees `buf`/`cap`/`out_len` validity.
                let status = unsafe { write_cstr_buf(&answer.sdp, buf, cap, out_len) };
                if status == RtciStatus::RtciOk {
                    clear_last_error();
                }
                status
            }
            Err(e) => {
                set_last_error(format!("create_answer failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

fn build_session_description(
    sdp_type: RtciSdpType,
    sdp: Option<&str>,
) -> Result<RTCSessionDescription, RtciStatus> {
    let result = match sdp_type {
        RtciSdpType::RtciSdpOffer => {
            let text = sdp.ok_or_else(|| {
                set_last_error("null pointer for `sdp`");
                RtciStatus::RtciErrNull
            })?;
            RTCSessionDescription::offer(text.to_owned())
        }
        RtciSdpType::RtciSdpAnswer => {
            let text = sdp.ok_or_else(|| {
                set_last_error("null pointer for `sdp`");
                RtciStatus::RtciErrNull
            })?;
            RTCSessionDescription::answer(text.to_owned())
        }
        RtciSdpType::RtciSdpPranswer => {
            let text = sdp.ok_or_else(|| {
                set_last_error("null pointer for `sdp`");
                RtciStatus::RtciErrNull
            })?;
            RTCSessionDescription::pranswer(text.to_owned())
        }
        RtciSdpType::RtciSdpRollback => {
            RTCSessionDescription::rollback(sdp.filter(|s| !s.is_empty()).map(str::to_owned))
        }
    };
    result.map_err(|e| {
        set_last_error(format!("invalid SDP description: {e}"));
        RtciStatus::RtciErrProtocol
    })
}

/// Applies a local SDP session description to `pc`.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `sdp` must be a valid NUL-terminated UTF-8 string (or `NULL` when `sdp_type == RTCI_SDP_ROLLBACK`).
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_set_local_description(
    pc: *mut RtciPeerConnection,
    sdp_type: RtciSdpType,
    sdp: *const c_char,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `sdp` is a valid C string when non-null.
        let sdp_opt = match unsafe { read_optional_cstr(sdp, "sdp") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        let desc = match build_session_description(sdp_type, sdp_opt) {
            Ok(d) => d,
            Err(status) => return status,
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.set_local_description(conn.last_now, desc) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("set_local_description failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Applies a remote SDP session description to `pc`.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `sdp` must be a valid NUL-terminated UTF-8 string (or `NULL` when `sdp_type == RTCI_SDP_ROLLBACK`).
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_set_remote_description(
    pc: *mut RtciPeerConnection,
    sdp_type: RtciSdpType,
    sdp: *const c_char,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `sdp` is a valid C string when non-null.
        let sdp_opt = match unsafe { read_optional_cstr(sdp, "sdp") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        let desc = match build_session_description(sdp_type, sdp_opt) {
            Ok(d) => d,
            Err(status) => return status,
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.set_remote_description(conn.last_now, desc) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("set_remote_description failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

fn parse_candidate_init(
    candidate: Option<&str>,
    sdp_mid: Option<&str>,
    sdp_mline_index: i32,
) -> Result<RTCIceCandidateInit, RtciStatus> {
    let mline = if sdp_mline_index < 0 {
        None
    } else if let Ok(v) = u16::try_from(sdp_mline_index) {
        Some(v)
    } else {
        set_last_error(format!(
            "`sdp_mline_index` out of range (expected < 0 or 0..=65535, got {sdp_mline_index})"
        ));
        return Err(RtciStatus::RtciErrInvalidArg);
    };

    Ok(RTCIceCandidateInit {
        candidate: candidate.unwrap_or_default().to_owned(),
        sdp_mid: sdp_mid.map(str::to_owned),
        sdp_mline_index: mline,
        ..Default::default()
    })
}

/// Adds a local ICE candidate (SDP candidate line, or `NULL`/empty string for end-of-candidates).
///
/// - `sdp_mid`: optional media section ID (`NULL` for default/unspecified).
/// - `sdp_mline_index`: `< 0` for unspecified, or `0..=65535`.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `candidate` and `sdp_mid`, if non-null, must be valid NUL-terminated UTF-8 strings.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_add_local_candidate(
    pc: *mut RtciPeerConnection,
    candidate: *const c_char,
    sdp_mid: *const c_char,
    sdp_mline_index: i32,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `candidate` is a valid C string when non-null.
        let cand_opt = match unsafe { read_optional_cstr(candidate, "candidate") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        // SAFETY: Caller guarantees `sdp_mid` is a valid C string when non-null.
        let mid_opt = match unsafe { read_optional_cstr(sdp_mid, "sdp_mid") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        let init = match parse_candidate_init(cand_opt, mid_opt, sdp_mline_index) {
            Ok(i) => i,
            Err(status) => return status,
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.add_local_candidate(init) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("add_local_candidate failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Convenience helper that registers a local UDP host candidate for a bound socket `(ip, port)`.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `ip` must be a valid NUL-terminated UTF-8 IP address string (IPv4 or IPv6).
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_add_local_host_candidate(
    pc: *mut RtciPeerConnection,
    ip: *const c_char,
    port: u16,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `ip` is a valid NUL-terminated C string.
        let ip_str = match unsafe { read_required_cstr(ip, "ip") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        if ip_str.parse::<IpAddr>().is_err() {
            set_last_error(format!("invalid IP address: `{ip_str}`"));
            return RtciStatus::RtciErrInvalidArg;
        }

        let candidate = match (CandidateHostConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: ip_str.to_owned(),
                port,
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        })
        .new_candidate_host()
        {
            Ok(c) => c,
            Err(e) => {
                set_last_error(format!("failed to construct host candidate: {e}"));
                return RtciStatus::RtciErrProtocol;
            }
        };

        let init = match RTCIceCandidate::from(&candidate).to_json() {
            Ok(i) => i,
            Err(e) => {
                set_last_error(format!("failed to serialize host candidate: {e}"));
                return RtciStatus::RtciErrProtocol;
            }
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.add_local_candidate(init) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("add_local_candidate failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Adds a remote ICE candidate (SDP candidate line, or `NULL`/empty string for end-of-candidates).
///
/// - `sdp_mid`: optional media section ID (`NULL` for unspecified).
/// - `sdp_mline_index`: `< 0` for unspecified, or `0..=65535`.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `candidate` and `sdp_mid`, if non-null, must be valid NUL-terminated UTF-8 strings.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_add_remote_candidate(
    pc: *mut RtciPeerConnection,
    candidate: *const c_char,
    sdp_mid: *const c_char,
    sdp_mline_index: i32,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `candidate` is a valid C string when non-null.
        let cand_opt = match unsafe { read_optional_cstr(candidate, "candidate") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        // SAFETY: Caller guarantees `sdp_mid` is a valid C string when non-null.
        let mid_opt = match unsafe { read_optional_cstr(sdp_mid, "sdp_mid") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        let init = match parse_candidate_init(cand_opt, mid_opt, sdp_mline_index) {
            Ok(i) => i,
            Err(status) => return status,
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.add_remote_candidate(init) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("add_remote_candidate failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Sends a text or binary message over an open data channel.
///
/// - `dc_id`: connection-local data channel handle from [`rtci_pc_create_data_channel`] or an
///   `RTCI_EVENT_DATA_CHANNEL_OPEN` event.
/// - `is_string`: `true` to send as UTF-8 text (`data` must be valid UTF-8), `false` for binary.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - If `len > 0`, `data` must be non-null and valid for reading `len` bytes.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_send_data(
    pc: *mut RtciPeerConnection,
    dc_id: u64,
    data: *const u8,
    len: usize,
    is_string: bool,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        if len > 0 && data.is_null() {
            set_last_error("null pointer for `data` with non-zero `len`");
            return RtciStatus::RtciErrNull;
        }
        let Ok(channel_id) = usize::try_from(dc_id) else {
            set_last_error("`dc_id` out of range");
            return RtciStatus::RtciErrInvalidArg;
        };

        let payload: &[u8] = if len == 0 {
            &[]
        } else {
            // SAFETY: `data` is non-null and caller guarantees `len` readable bytes.
            unsafe { slice::from_raw_parts(data, len) }
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        let now = conn.last_now;
        let Some(mut dc) = conn.inner.data_channel(channel_id) else {
            set_last_error(format!("unknown data channel id {dc_id}"));
            return RtciStatus::RtciErrInvalidArg;
        };

        let send_result = if is_string {
            match std::str::from_utf8(payload) {
                Ok(text) => dc.send_text(now, text.to_owned()),
                Err(e) => {
                    set_last_error(format!("invalid UTF-8 in text data channel message: {e}"));
                    return RtciStatus::RtciErrInvalidArg;
                }
            }
        } else {
            dc.send(now, BytesMut::from(payload))
        };

        match send_result {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("send_data failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Feeds an inbound UDP datagram received by the application into `pc`.
///
/// - `now_us`: caller's monotonic timestamp in microseconds.
/// - `src_ip`, `src_port`: remote sender address.
/// - `dst_ip`, `dst_port`: concrete local socket address that received the datagram (must match
///   the local host candidate address, not `0.0.0.0`).
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - If `len > 0`, `data` must be non-null and valid for reading `len` bytes.
/// - `src_ip` and `dst_ip` must be valid NUL-terminated UTF-8 IP address strings.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_handle_read(
    pc: *mut RtciPeerConnection,
    now_us: u64,
    data: *const u8,
    len: usize,
    src_ip: *const c_char,
    src_port: u16,
    dst_ip: *const c_char,
    dst_port: u16,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        if len > 0 && data.is_null() {
            set_last_error("null pointer for `data` with non-zero `len`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: Caller guarantees `src_ip` is a valid C string.
        let src_ip_str = match unsafe { read_required_cstr(src_ip, "src_ip") } {
            Ok(s) => s,
            Err(status) => return status,
        };
        // SAFETY: Caller guarantees `dst_ip` is a valid C string.
        let dst_ip_str = match unsafe { read_required_cstr(dst_ip, "dst_ip") } {
            Ok(s) => s,
            Err(status) => return status,
        };

        let peer_ip: IpAddr = match src_ip_str.parse() {
            Ok(ip) => ip,
            Err(e) => {
                set_last_error(format!("invalid `src_ip` `{src_ip_str}`: {e}"));
                return RtciStatus::RtciErrInvalidArg;
            }
        };
        let local_ip: IpAddr = match dst_ip_str.parse() {
            Ok(ip) => ip,
            Err(e) => {
                set_last_error(format!("invalid `dst_ip` `{dst_ip_str}`: {e}"));
                return RtciStatus::RtciErrInvalidArg;
            }
        };

        let payload: &[u8] = if len == 0 {
            &[]
        } else {
            // SAFETY: `data` is non-null and caller guarantees `len` readable bytes.
            unsafe { slice::from_raw_parts(data, len) }
        };

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        let now = conn.advance_time(now_us);

        let msg = TaggedBytesMut {
            now,
            transport: TransportContext {
                local_addr: SocketAddr::new(local_ip, dst_port),
                peer_addr: SocketAddr::new(peer_ip, src_port),
                ecn: None,
                transport_protocol: TransportProtocol::UDP,
            },
            message: BytesMut::from(payload),
        };

        match conn.inner.handle_read(msg) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("handle_read failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Polls the next outbound UDP datagram to transmit on the network.
///
/// Returns [`RtciStatus::RtciErrNoTransmit`] when no packet is pending.
///
/// If `buf` is too small (`cap < packet_len`) or `out_dst_ip` is too small for the destination IP
/// string plus its NUL terminator, `*out_len` is set to the required packet byte length, the
/// packet is retained internally (not dropped), and [`RtciStatus::RtciErrBufferTooSmall`] is
/// returned so the caller can retry with a larger buffer.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `out_len` and `out_dst_port` must be valid writable pointers.
/// - If `buf` is non-null, it must have at least `cap` writable bytes.
/// - If `out_dst_ip` is non-null, it must have at least `dst_ip_cap` writable bytes.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_poll_write(
    pc: *mut RtciPeerConnection,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
    out_dst_ip: *mut c_char,
    dst_ip_cap: usize,
    out_dst_port: *mut u16,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_len.is_null() || out_dst_port.is_null() {
            set_last_error("null pointer for `pc`, `out_len`, or `out_dst_port`");
            return RtciStatus::RtciErrNull;
        }

        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        if conn.pending_write.is_none() {
            conn.pending_write = conn.inner.poll_write();
        }
        let Some(ref msg) = conn.pending_write else {
            return RtciStatus::RtciErrNoTransmit;
        };

        let pkt_len = msg.message.len();
        let dst_ip_str = msg.transport.peer_addr.ip().to_string();
        let dst_port = msg.transport.peer_addr.port();

        // SAFETY: `out_len` was checked non-null and caller guarantees writability.
        unsafe { *out_len = pkt_len };

        if buf.is_null() || cap < pkt_len {
            set_last_error(format!(
                "packet buffer too small: need {pkt_len} bytes, got {cap}"
            ));
            return RtciStatus::RtciErrBufferTooSmall;
        }
        if out_dst_ip.is_null() || dst_ip_cap < dst_ip_str.len() + 1 {
            set_last_error(format!(
                "destination IP buffer too small: need {} bytes, got {dst_ip_cap}",
                dst_ip_str.len() + 1
            ));
            return RtciStatus::RtciErrBufferTooSmall;
        }

        // SAFETY: Buffer lengths were validated above.
        unsafe {
            if pkt_len > 0 {
                ptr::copy_nonoverlapping(msg.message.as_ptr(), buf, pkt_len);
            }
            ptr::copy_nonoverlapping(
                dst_ip_str.as_ptr(),
                out_dst_ip.cast::<u8>(),
                dst_ip_str.len(),
            );
            *out_dst_ip.add(dst_ip_str.len()) = 0;
            *out_dst_port = dst_port;
        }

        conn.pending_write = None;
        clear_last_error();
        RtciStatus::RtciOk
    })
}

/// Polls the next timer deadline (in caller monotonic microseconds).
///
/// Writes the deadline to `*out_timeout_us` and returns [`RtciStatus::RtciOk`], or returns
/// [`RtciStatus::RtciErrNoEvent`] when no timer is currently armed.
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `out_timeout_us` must be a valid writable pointer to `uint64_t`.
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_poll_timeout(
    pc: *mut RtciPeerConnection,
    out_timeout_us: *mut u64,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_timeout_us.is_null() {
            set_last_error("null pointer for `pc` or `out_timeout_us`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        match conn.inner.poll_timeout() {
            Some(deadline) => {
                let ts = conn.instant_to_us(deadline);
                // SAFETY: `out_timeout_us` was checked non-null and caller guarantees writability.
                unsafe { *out_timeout_us = ts };
                clear_last_error();
                RtciStatus::RtciOk
            }
            None => RtciStatus::RtciErrNoEvent,
        }
    })
}

/// Drives internal protocol timers at the caller's monotonic timestamp `now_us` (in microseconds).
///
/// # Safety
///
/// `pc` must be a valid pointer returned by [`rtci_pc_new`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_handle_timeout(
    pc: *mut RtciPeerConnection,
    now_us: u64,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() {
            set_last_error("null pointer for `pc`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };
        let now = conn.advance_time(now_us);
        match conn.inner.handle_timeout(now) {
            Ok(()) => {
                clear_last_error();
                RtciStatus::RtciOk
            }
            Err(e) => {
                set_last_error(format!("handle_timeout failed: {e}"));
                RtciStatus::RtciErrProtocol
            }
        }
    })
}

/// Polls the next application-facing event (connection state change, ICE candidate, or data
/// channel lifecycle / message event).
///
/// Returns [`RtciStatus::RtciErrNoEvent`] when no event is queued. When [`RtciStatus::RtciOk`]
/// is returned, the caller must release any attached payload with [`rtci_event_free_payload`].
///
/// # Safety
///
/// - `pc` must be a valid pointer returned by [`rtci_pc_new`].
/// - `out_event` must be a valid writable pointer to [`RtciEvent`].
// SAFETY: Exported C ABI symbol with a unique `rtci_` prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rtci_pc_poll_event(
    pc: *mut RtciPeerConnection,
    out_event: *mut RtciEvent,
) -> RtciStatus {
    run_ffi(|| {
        if pc.is_null() || out_event.is_null() {
            set_last_error("null pointer for `pc` or `out_event`");
            return RtciStatus::RtciErrNull;
        }
        // SAFETY: `pc` was checked non-null and caller guarantees exclusive access.
        let conn = unsafe { &mut *pc };

        if conn.pending_events.is_empty() {
            conn.pump_inner_events();
        }
        if conn.pending_events.is_empty() {
            conn.pump_inner_reads();
        }
        if let Some(ev) = conn.pending_events.pop_front() {
            let ffi_ev = ev.into_ffi();
            // SAFETY: `out_event` was checked non-null and caller guarantees writability.
            unsafe { *out_event = ffi_ev };
            clear_last_error();
            return RtciStatus::RtciOk;
        }

        RtciStatus::RtciErrNoEvent
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cstr(s: &str) -> CString {
        CString::new(s).expect("test string has no interior NUL")
    }

    #[test]
    fn version_and_error_handling() {
        fn assert_send<T: Send>() {}
        assert_send::<RtciPeerConnection>();
        assert_send::<RtciConfig>();

        let ver_ptr = rtci_version();
        assert!(!ver_ptr.is_null());
        // SAFETY: `rtci_version` returns a static NUL-terminated string.
        let ver = unsafe { CStr::from_ptr(ver_ptr).to_str().unwrap() };
        assert_eq!(ver, env!("CARGO_PKG_VERSION"));
        assert_eq!(rtci_abi_version(), RTCI_ABI_VERSION);
        assert_eq!(
            RtciEvent::default().struct_size,
            std::mem::size_of::<RtciEvent>()
        );
        assert_eq!(RtciEvent::default().reserved, [0; 4]);

        // Panic safety at FFI boundary.
        let panic_status = run_ffi(|| panic!("simulated FFI panic"));
        assert_eq!(panic_status, RtciStatus::RtciErrPanic);

        // Null-safety checks.
        // SAFETY: Testing defined NULL handling of the C API.
        unsafe {
            assert_eq!(rtci_pc_close(ptr::null_mut()), RtciStatus::RtciErrNull);
            let err = CStr::from_ptr(rtci_last_error()).to_str().unwrap();
            assert!(!err.is_empty());

            rtci_config_free(ptr::null_mut());
            rtci_pc_free(ptr::null_mut());
            rtci_bytes_free(ptr::null_mut(), 0);
            rtci_event_free_payload(ptr::null_mut());
        }

        let cfg = rtci_config_new();
        assert!(!cfg.is_null());
        let stun = cstr("stun:127.0.0.1:3478");
        // SAFETY: `cfg` and `stun` are valid pointers.
        unsafe {
            assert_eq!(
                rtci_config_add_ice_server(cfg, stun.as_ptr(), ptr::null(), ptr::null()),
                RtciStatus::RtciOk
            );
            let empty = cstr("");
            assert_eq!(
                rtci_config_add_ice_server(cfg, empty.as_ptr(), ptr::null(), ptr::null()),
                RtciStatus::RtciErrInvalidArg
            );
            rtci_config_free(cfg);
        }
    }

    #[test]
    fn two_peer_datachannel_echo_over_c_api() {
        let mut now_us: u64 = 1_000_000;
        let ip = cstr("127.0.0.1");
        let port_a: u16 = 50001;
        let port_b: u16 = 50002;

        // SAFETY: All pointers are created and freed according to the C API contract.
        unsafe {
            let pc_a = rtci_pc_new(ptr::null(), now_us);
            let pc_b = rtci_pc_new(ptr::null(), now_us);
            assert!(!pc_a.is_null());
            assert!(!pc_b.is_null());

            // Create ordered reliable data channel on A.
            let label = cstr("echo");
            let mut dc_a_id: u64 = 0;
            assert_eq!(
                rtci_pc_create_data_channel(pc_a, label.as_ptr(), true, -1, &mut dc_a_id),
                RtciStatus::RtciOk
            );

            // Add local host candidates + end-of-candidates on A before creating offer.
            assert_eq!(
                rtci_pc_add_local_host_candidate(pc_a, ip.as_ptr(), port_a),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_add_local_candidate(pc_a, ptr::null(), ptr::null(), -1),
                RtciStatus::RtciOk
            );

            // Query offer size first (buffer-too-small contract), then allocate exact buffer.
            let mut offer_len: usize = 0;
            assert_eq!(
                rtci_pc_create_offer(pc_a, ptr::null_mut(), 0, &mut offer_len),
                RtciStatus::RtciErrBufferTooSmall
            );
            assert!(offer_len > 0);
            let mut offer_buf = vec![0 as c_char; offer_len + 1];
            assert_eq!(
                rtci_pc_create_offer(
                    pc_a,
                    offer_buf.as_mut_ptr(),
                    offer_buf.len(),
                    &mut offer_len
                ),
                RtciStatus::RtciOk
            );

            // Apply local offer on A and remote offer on B.
            assert_eq!(
                rtci_pc_set_local_description(pc_a, RtciSdpType::RtciSdpOffer, offer_buf.as_ptr()),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_set_remote_description(pc_b, RtciSdpType::RtciSdpOffer, offer_buf.as_ptr()),
                RtciStatus::RtciOk
            );

            // Add local host candidate + end-of-candidates on B, then create answer.
            assert_eq!(
                rtci_pc_add_local_host_candidate(pc_b, ip.as_ptr(), port_b),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_add_local_candidate(pc_b, ptr::null(), ptr::null(), -1),
                RtciStatus::RtciOk
            );

            let mut answer_len: usize = 0;
            assert_eq!(
                rtci_pc_create_answer(pc_b, ptr::null_mut(), 0, &mut answer_len),
                RtciStatus::RtciErrBufferTooSmall
            );
            let mut answer_buf = vec![0 as c_char; answer_len + 1];
            assert_eq!(
                rtci_pc_create_answer(
                    pc_b,
                    answer_buf.as_mut_ptr(),
                    answer_buf.len(),
                    &mut answer_len
                ),
                RtciStatus::RtciOk
            );

            assert_eq!(
                rtci_pc_set_local_description(
                    pc_b,
                    RtciSdpType::RtciSdpAnswer,
                    answer_buf.as_ptr()
                ),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_set_remote_description(
                    pc_a,
                    RtciSdpType::RtciSdpAnswer,
                    answer_buf.as_ptr()
                ),
                RtciStatus::RtciOk
            );

            // Pump packets & deterministic virtual time between A and B until both text and
            // binary messages have been echoed back to A.
            let mut a_open = false;
            let mut sent_text = false;
            let mut sent_bin = false;
            let mut got_text_echo = false;
            let mut got_bin_echo = false;
            let mut tested_small_write_buf = false;

            let mut pkt_buf = vec![0u8; 65536];
            let mut dst_ip_buf = vec![0 as c_char; 64];

            for _step in 0..400 {
                // Drain outgoing packets from A -> B and B -> A.
                for (src_pc, dst_pc, src_port, dst_port) in
                    [(pc_a, pc_b, port_a, port_b), (pc_b, pc_a, port_b, port_a)]
                {
                    loop {
                        let mut pkt_len: usize = 0;
                        let mut out_port: u16 = 0;

                        if !tested_small_write_buf {
                            let st = rtci_pc_poll_write(
                                src_pc,
                                pkt_buf.as_mut_ptr(),
                                1,
                                &mut pkt_len,
                                dst_ip_buf.as_mut_ptr(),
                                dst_ip_buf.len(),
                                &mut out_port,
                            );
                            if st == RtciStatus::RtciErrBufferTooSmall {
                                assert!(pkt_len > 1);
                                tested_small_write_buf = true;
                            } else if st == RtciStatus::RtciErrNoTransmit {
                                break;
                            }
                        }

                        let st = rtci_pc_poll_write(
                            src_pc,
                            pkt_buf.as_mut_ptr(),
                            pkt_buf.len(),
                            &mut pkt_len,
                            dst_ip_buf.as_mut_ptr(),
                            dst_ip_buf.len(),
                            &mut out_port,
                        );
                        if st == RtciStatus::RtciErrNoTransmit {
                            break;
                        }
                        assert_eq!(st, RtciStatus::RtciOk);
                        assert_eq!(out_port, dst_port);
                        assert_eq!(
                            rtci_pc_handle_read(
                                dst_pc,
                                now_us,
                                pkt_buf.as_ptr(),
                                pkt_len,
                                ip.as_ptr(),
                                src_port,
                                dst_ip_buf.as_ptr(),
                                dst_port,
                            ),
                            RtciStatus::RtciOk
                        );
                    }
                }

                // Poll events on A.
                let mut ev = RtciEvent::default();
                while rtci_pc_poll_event(pc_a, &mut ev) == RtciStatus::RtciOk {
                    match ev.kind {
                        RtciEventKind::RtciEventDataChannelOpen => {
                            assert_eq!(ev.channel_id, dc_a_id);
                            assert!(!ev.data.is_null());
                            let lbl = CStr::from_ptr(ev.data.cast::<c_char>()).to_str().unwrap();
                            assert_eq!(lbl, "echo");
                            a_open = true;
                        }
                        RtciEventKind::RtciEventDataChannelMessage => {
                            let bytes = slice::from_raw_parts(ev.data, ev.len);
                            if ev.is_string && bytes == b"hello-from-c-api" {
                                got_text_echo = true;
                            } else if !ev.is_string && bytes == [0xde, 0xad, 0xbe, 0xef] {
                                got_bin_echo = true;
                            }
                        }
                        _ => {}
                    }
                    rtci_event_free_payload(&mut ev);
                }

                // Poll events on B (echo every received message back to A).
                while rtci_pc_poll_event(pc_b, &mut ev) == RtciStatus::RtciOk {
                    if ev.kind == RtciEventKind::RtciEventDataChannelMessage {
                        assert_eq!(
                            rtci_pc_send_data(pc_b, ev.channel_id, ev.data, ev.len, ev.is_string),
                            RtciStatus::RtciOk
                        );
                    }
                    rtci_event_free_payload(&mut ev);
                }

                if a_open && !sent_text {
                    let msg = b"hello-from-c-api";
                    assert_eq!(
                        rtci_pc_send_data(pc_a, dc_a_id, msg.as_ptr(), msg.len(), true),
                        RtciStatus::RtciOk
                    );
                    sent_text = true;
                }
                if a_open && !sent_bin {
                    let bin = [0xdeu8, 0xad, 0xbe, 0xef];
                    assert_eq!(
                        rtci_pc_send_data(pc_a, dc_a_id, bin.as_ptr(), bin.len(), false),
                        RtciStatus::RtciOk
                    );
                    sent_bin = true;
                }

                if got_text_echo && got_bin_echo {
                    break;
                }

                // Advance virtual clock to the earliest armed timeout (or +20 ms).
                let mut next_us = now_us + 20_000;
                for peer in [pc_a, pc_b] {
                    let mut t: u64 = 0;
                    if rtci_pc_poll_timeout(peer, &mut t) == RtciStatus::RtciOk && t < next_us {
                        next_us = t;
                    }
                }
                now_us = next_us.max(now_us + 5_000);
                assert_eq!(rtci_pc_handle_timeout(pc_a, now_us), RtciStatus::RtciOk);
                assert_eq!(rtci_pc_handle_timeout(pc_b, now_us), RtciStatus::RtciOk);
            }

            assert!(
                tested_small_write_buf,
                "expected poll_write small-buffer test to run"
            );
            assert!(a_open, "data channel never opened on A");
            assert!(got_text_echo, "did not receive text echo");
            assert!(got_bin_echo, "did not receive binary echo");

            assert_eq!(rtci_pc_close(pc_a), RtciStatus::RtciOk);
            assert_eq!(rtci_pc_close(pc_b), RtciStatus::RtciOk);
            rtci_pc_free(pc_a);
            rtci_pc_free(pc_b);
        }
    }

    #[test]
    fn config_add_ice_server_supports_csv_turn_urls() {
        let cfg = rtci_config_new();
        assert!(!cfg.is_null());
        let csv = cstr(
            "stun:stun.example.org:3478, turn:turn.example.org:3478?transport=udp , turns:turn.example.org:5349?transport=tcp",
        );
        let user = cstr("1893456000:alice");
        let cred = cstr("hmac-secret-token");
        let only_commas = cstr(" , , ");
        // SAFETY: All pointers are valid for the duration of the calls.
        unsafe {
            assert_eq!(
                rtci_config_add_ice_server(cfg, csv.as_ptr(), user.as_ptr(), cred.as_ptr()),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_config_add_ice_server(cfg, only_commas.as_ptr(), ptr::null(), ptr::null()),
                RtciStatus::RtciErrInvalidArg
            );
            let inner = &*cfg;
            assert_eq!(inner.ice_servers.len(), 1);
            assert_eq!(
                inner.ice_servers[0].urls,
                vec![
                    "stun:stun.example.org:3478",
                    "turn:turn.example.org:3478?transport=udp",
                    "turns:turn.example.org:5349?transport=tcp",
                ]
            );
            assert_eq!(inner.ice_servers[0].username, "1893456000:alice");
            assert_eq!(inner.ice_servers[0].credential, "hmac-secret-token");
            rtci_config_free(cfg);
        }
    }

    fn extract_ice_ufrag(sdp: &str) -> Option<String> {
        sdp.lines()
            .find_map(|line| line.strip_prefix("a=ice-ufrag:").map(str::to_owned))
    }

    #[test]
    fn two_peer_media_rtp_pli_stats_channel_binding_and_ice_restart() {
        let mut now_us: u64 = 2_000_000;
        let ip = cstr("127.0.0.1");
        let port_a: u16 = 51001;
        let port_b: u16 = 51002;
        let video_ssrc: u32 = 0x1122_3344;

        // SAFETY: All pointers are created and freed according to the C API contract.
        unsafe {
            let pc_a = rtci_pc_new(ptr::null(), now_us);
            let pc_b = rtci_pc_new(ptr::null(), now_us);
            assert!(!pc_a.is_null());
            assert!(!pc_b.is_null());

            // Before handshake, channel_binding returns RTCI_ERR_NO_EVENT.
            let mut binding_a = [0u8; 32];
            assert_eq!(
                rtci_pc_channel_binding(pc_a, binding_a.as_mut_ptr()),
                RtciStatus::RtciErrNoEvent
            );
            assert_eq!(
                rtci_pc_channel_binding(ptr::null(), binding_a.as_mut_ptr()),
                RtciStatus::RtciErrNull
            );

            // Add VP8 video track on A.
            let mime = cstr("video/VP8");
            let track_id = cstr("cam-0");
            let stream_id = cstr("stream-main");
            let mut sender_id: u64 = u64::MAX;
            assert_eq!(
                rtci_pc_add_track(
                    pc_a,
                    RtciMediaKind::RtciMediaVideo,
                    mime.as_ptr(),
                    90000,
                    0,
                    video_ssrc,
                    track_id.as_ptr(),
                    stream_id.as_ptr(),
                    &mut sender_id,
                ),
                RtciStatus::RtciOk
            );
            assert_ne!(sender_id, u64::MAX);

            assert_eq!(
                rtci_pc_add_local_host_candidate(pc_a, ip.as_ptr(), port_a),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_add_local_candidate(pc_a, ptr::null(), ptr::null(), -1),
                RtciStatus::RtciOk
            );

            // Offer / answer negotiation.
            let mut offer_len: usize = 0;
            assert_eq!(
                rtci_pc_create_offer(pc_a, ptr::null_mut(), 0, &mut offer_len),
                RtciStatus::RtciErrBufferTooSmall
            );
            let mut offer_buf = vec![0 as c_char; offer_len + 1];
            assert_eq!(
                rtci_pc_create_offer(
                    pc_a,
                    offer_buf.as_mut_ptr(),
                    offer_buf.len(),
                    &mut offer_len
                ),
                RtciStatus::RtciOk
            );
            let initial_offer_str = CStr::from_ptr(offer_buf.as_ptr())
                .to_str()
                .unwrap()
                .to_owned();
            let initial_ufrag = extract_ice_ufrag(&initial_offer_str).expect("offer has ice-ufrag");

            assert_eq!(
                rtci_pc_set_local_description(pc_a, RtciSdpType::RtciSdpOffer, offer_buf.as_ptr()),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_set_remote_description(pc_b, RtciSdpType::RtciSdpOffer, offer_buf.as_ptr()),
                RtciStatus::RtciOk
            );

            assert_eq!(
                rtci_pc_add_local_host_candidate(pc_b, ip.as_ptr(), port_b),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_add_local_candidate(pc_b, ptr::null(), ptr::null(), -1),
                RtciStatus::RtciOk
            );

            let mut answer_len: usize = 0;
            assert_eq!(
                rtci_pc_create_answer(pc_b, ptr::null_mut(), 0, &mut answer_len),
                RtciStatus::RtciErrBufferTooSmall
            );
            let mut answer_buf = vec![0 as c_char; answer_len + 1];
            assert_eq!(
                rtci_pc_create_answer(
                    pc_b,
                    answer_buf.as_mut_ptr(),
                    answer_buf.len(),
                    &mut answer_len
                ),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_set_local_description(
                    pc_b,
                    RtciSdpType::RtciSdpAnswer,
                    answer_buf.as_ptr()
                ),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_set_remote_description(
                    pc_a,
                    RtciSdpType::RtciSdpAnswer,
                    answer_buf.as_ptr()
                ),
                RtciStatus::RtciOk
            );

            let mut a_connected = false;
            let mut b_connected = false;
            let mut b_received_rtp = false;
            let mut sent_rtp = false;
            let mut sent_pli = false;
            let mut a_got_kfr = false;

            let mut pkt_buf = vec![0u8; 65536];
            let mut rtp_buf = vec![0u8; 2048];
            let mut dst_ip_buf = vec![0 as c_char; 64];

            for _step in 0..400 {
                for (src_pc, dst_pc, src_port, dst_port) in
                    [(pc_a, pc_b, port_a, port_b), (pc_b, pc_a, port_b, port_a)]
                {
                    loop {
                        let mut pkt_len: usize = 0;
                        let mut out_port: u16 = 0;
                        let st = rtci_pc_poll_write(
                            src_pc,
                            pkt_buf.as_mut_ptr(),
                            pkt_buf.len(),
                            &mut pkt_len,
                            dst_ip_buf.as_mut_ptr(),
                            dst_ip_buf.len(),
                            &mut out_port,
                        );
                        if st == RtciStatus::RtciErrNoTransmit {
                            break;
                        }
                        assert_eq!(st, RtciStatus::RtciOk);
                        assert_eq!(out_port, dst_port);
                        assert_eq!(
                            rtci_pc_handle_read(
                                dst_pc,
                                now_us,
                                pkt_buf.as_ptr(),
                                pkt_len,
                                ip.as_ptr(),
                                src_port,
                                dst_ip_buf.as_ptr(),
                                dst_port,
                            ),
                            RtciStatus::RtciOk
                        );
                    }
                }

                let mut ev = RtciEvent::default();
                while rtci_pc_poll_event(pc_a, &mut ev) == RtciStatus::RtciOk {
                    if ev.kind == RtciEventKind::RtciEventConnectionState
                        && ev.connection_state == RtciConnectionState::RtciConnStateConnected
                    {
                        a_connected = true;
                    }
                    rtci_event_free_payload(&mut ev);
                }

                let mut kfr_sender: u64 = u64::MAX;
                while rtci_pc_poll_key_frame_request(pc_a, &mut kfr_sender) == RtciStatus::RtciOk {
                    assert_eq!(kfr_sender, sender_id);
                    a_got_kfr = true;
                }

                while rtci_pc_poll_event(pc_b, &mut ev) == RtciStatus::RtciOk {
                    if ev.kind == RtciEventKind::RtciEventConnectionState
                        && ev.connection_state == RtciConnectionState::RtciConnStateConnected
                    {
                        b_connected = true;
                    }
                    rtci_event_free_payload(&mut ev);
                }

                let mut rx_ssrc: u32 = 0;
                let mut rx_len: usize = 0;
                while rtci_pc_poll_rtp(
                    pc_b,
                    &mut rx_ssrc,
                    rtp_buf.as_mut_ptr(),
                    rtp_buf.len(),
                    &mut rx_len,
                ) == RtciStatus::RtciOk
                {
                    assert_eq!(rx_ssrc, video_ssrc);
                    assert!(rx_len >= 12);
                    let mut raw = &rtp_buf[..rx_len];
                    let parsed = RtpPacket::unmarshal(&mut raw).expect("valid RTP packet");
                    assert_eq!(parsed.header.ssrc, video_ssrc);
                    assert_eq!(parsed.header.sequence_number, 42);
                    assert_eq!(parsed.payload.as_ref(), &[0x10, 0x01, 0x02, 0x03]);
                    b_received_rtp = true;
                }

                if a_connected && b_connected && !sent_rtp {
                    let rtp = RtpPacket {
                        header: rtci::rtp::header::Header {
                            version: 2,
                            payload_type: 96,
                            sequence_number: 42,
                            timestamp: 90000,
                            ssrc: video_ssrc,
                            marker: true,
                            ..Default::default()
                        },
                        payload: bytes::Bytes::from_static(&[0x10, 0x01, 0x02, 0x03]),
                    };
                    let raw = rtp.marshal().expect("marshal test RTP");
                    assert_eq!(
                        rtci_pc_write_rtp(pc_a, sender_id, raw.as_ptr(), raw.len()),
                        RtciStatus::RtciOk
                    );
                    sent_rtp = true;
                }

                if b_received_rtp && !sent_pli {
                    assert_eq!(rtci_pc_send_pli(pc_b, video_ssrc), RtciStatus::RtciOk);
                    sent_pli = true;
                }

                if b_received_rtp && a_got_kfr {
                    break;
                }

                let mut next_us = now_us + 20_000;
                for peer in [pc_a, pc_b] {
                    let mut t: u64 = 0;
                    if rtci_pc_poll_timeout(peer, &mut t) == RtciStatus::RtciOk && t < next_us {
                        next_us = t;
                    }
                }
                now_us = next_us.max(now_us + 5_000);
                assert_eq!(rtci_pc_handle_timeout(pc_a, now_us), RtciStatus::RtciOk);
                assert_eq!(rtci_pc_handle_timeout(pc_b, now_us), RtciStatus::RtciOk);
            }

            assert!(a_connected && b_connected, "peers never connected");
            assert!(b_received_rtp, "B never received RTP packet");
            assert!(a_got_kfr, "A never received PLI key-frame request from B");

            // Verify RFC 9266 DTLS channel binding matches on both connected peers.
            let mut binding_b = [0u8; 32];
            assert_eq!(
                rtci_pc_channel_binding(pc_a, binding_a.as_mut_ptr()),
                RtciStatus::RtciOk
            );
            assert_eq!(
                rtci_pc_channel_binding(pc_b, binding_b.as_mut_ptr()),
                RtciStatus::RtciOk
            );
            assert_eq!(binding_a, binding_b);
            assert_ne!(binding_a, [0u8; 32]);

            // Verify W3C getStats() JSON serialization (size-probe + fetch).
            let mut stats_len: usize = 0;
            assert_eq!(
                rtci_pc_get_stats_json(pc_a, ptr::null_mut(), 0, &mut stats_len),
                RtciStatus::RtciErrBufferTooSmall
            );
            assert!(stats_len > 2);
            let mut stats_buf = vec![0 as c_char; stats_len + 1];
            assert_eq!(
                rtci_pc_get_stats_json(
                    pc_a,
                    stats_buf.as_mut_ptr(),
                    stats_buf.len(),
                    &mut stats_len
                ),
                RtciStatus::RtciOk
            );
            let stats_json = CStr::from_ptr(stats_buf.as_ptr()).to_str().unwrap();
            let parsed_stats: serde_json::Value =
                serde_json::from_str(stats_json).expect("valid stats JSON");
            let obj = parsed_stats.as_object().expect("stats JSON is an object");
            assert!(!obj.is_empty());
            assert!(
                obj.values()
                    .any(|v| v.get("type").and_then(|t| t.as_str()) == Some("outbound-rtp")),
                "expected outbound-rtp entry in stats JSON: {stats_json}"
            );
            assert!(
                obj.values()
                    .any(|v| v.get("type").and_then(|t| t.as_str()) == Some("transport")),
                "expected transport entry in stats JSON: {stats_json}"
            );

            // Verify ICE restart rotates a=ice-ufrag in the next offer.
            assert_eq!(rtci_pc_restart_ice(pc_a), RtciStatus::RtciOk);
            let mut restart_len: usize = 0;
            assert_eq!(
                rtci_pc_create_offer(pc_a, ptr::null_mut(), 0, &mut restart_len),
                RtciStatus::RtciErrBufferTooSmall
            );
            let mut restart_buf = vec![0 as c_char; restart_len + 1];
            assert_eq!(
                rtci_pc_create_offer(
                    pc_a,
                    restart_buf.as_mut_ptr(),
                    restart_buf.len(),
                    &mut restart_len
                ),
                RtciStatus::RtciOk
            );
            let restart_offer_str = CStr::from_ptr(restart_buf.as_ptr()).to_str().unwrap();
            let restarted_ufrag =
                extract_ice_ufrag(restart_offer_str).expect("restarted offer has ice-ufrag");
            assert_ne!(
                initial_ufrag, restarted_ufrag,
                "restart_ice must rotate ice-ufrag"
            );

            assert_eq!(rtci_pc_close(pc_a), RtciStatus::RtciOk);
            assert_eq!(rtci_pc_close(pc_b), RtciStatus::RtciOk);
            rtci_pc_free(pc_a);
            rtci_pc_free(pc_b);
        }
    }
}
