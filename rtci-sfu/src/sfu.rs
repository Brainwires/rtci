//! The SFU itself, sans-I/O: peer connections, the one-port demultiplexer, forwarding and layer
//! selection, driven by the caller's datagrams and clock.
//!
//! * [`Sfu::publish`] and [`Sfu::subscribe`] take a WHIP or WHEP offer and give the answer (with
//!   the one host candidate of the shared port and the end of candidates); [`Sfu::trickle`]
//!   takes the client's candidates; [`Sfu::delete`] ends a session.
//! * [`Sfu::handle_datagram`] takes what arrived on the shared UDP port: `rtci-stream-driver`'s
//!   [`UfragMux`] routes it to its session by the ICE ufrag of the first check from its
//!   address, then by the address. [`Sfu::poll_transmit`] gives what to send.
//! * [`Sfu::handle_timeout`] / [`Sfu::poll_timeout`]: the engine's timers and the layer checks.
//!
//! One publisher at a time. Its audio goes to every subscriber; its video goes to each
//! subscriber as the layer [`crate::layers`] chooses for it, rewritten into one stream
//! ([`crate::rewrite`]). A subscriber's PLI or FIR becomes a PLI to the publisher for the layer
//! that subscriber gets; a switch asks for a key frame of the new layer. NACKs are answered on
//! each leg by the engine: the publisher leg's receiver asks the publisher for what it lost,
//! a subscriber leg's sender answers from its own history (RTX when negotiated).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use rtci::ice::mdns::MulticastDnsMode;
use rtci::interceptor::{
    DelayEstimator, LossBasedEstimator, PacerBuilder, PacerQueueOverflow, PerRtpSession, Registry,
    Slot,
};
use rtci::media_stream::{MediaStreamTrack, MediaStreamTrackId};
use rtci::peer_connection::configuration::interceptor_registry::{
    DefaultInterceptorOptions, register_default_interceptors_with_options,
};
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCDtlsRole, RTCIceCandidate, RTCIceCandidateInit,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtci::rtp;
use rtci::rtp::codec::av1::Av1Depacketizer;
use rtci::rtp::codec::dependency_descriptor::{
    DEPENDENCY_DESCRIPTOR_URI, DecodeTargetSelector, DependencyDescriptor,
    DependencyDescriptorReader,
};
use rtci::rtp::codec::h264::H264Packet;
use rtci::rtp::codec::h265::H265Packet;
use rtci::rtp::codec::vp8::Vp8Packet;
use rtci::rtp::codec::vp9::Vp9Packet;
use rtci::rtp::extension::video_layers_allocation_extension::{
    VIDEO_LAYERS_ALLOCATION_URI, VideoLayersAllocation,
};
use rtci::rtp::packetizer::Depacketizer;
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RTCRtpHeaderExtensionCapability,
    RtpCodecKind,
};
use rtci::rtp_transceiver::{RTCRtpReceiverId, RTCRtpSenderId};
use rtci::sansio::Protocol as _;
use rtci::shared::marshal::{MarshalSize, Unmarshal};
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtci_stream_driver::sockets::UfragMux;
use rtci_whip::etag::EntityTag;
use rtci_whip::sdpfrag::SdpFrag;

use crate::layers::{Decision, Layer, LayerPolicy, LayerRates, SubscriberLayers};
use crate::rewrite::StreamRewriter;

/// The header extensions the SFU negotiates for video, beyond those of the default
/// interceptors (transport-wide congestion control, the dependency descriptor, ...): the
/// BUNDLE and simulcast stream identifiers, and the publisher's layer allocation.
const VIDEO_EXTENSIONS: [&str; 4] = [
    "urn:ietf:params:rtp-hdrext:sdes:mid",
    "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id",
    "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id",
    VIDEO_LAYERS_ALLOCATION_URI,
];

/// Default bounded pacer queue duration for low-latency SFU forwarding.
pub const DEFAULT_PACER_QUEUE_TIME_LIMIT: Duration = Duration::from_millis(400);

/// How the SFU is set up.
#[derive(Debug, Clone)]
pub struct SfuConfig {
    /// The shared UDP port's address: every session's one host candidate, and the local
    /// address of every datagram (RFC 8445 section 5.1.1.1).
    pub local: SocketAddr,
    /// Layer selection.
    pub policy: LayerPolicy,
    /// How often each subscriber's layer is decided again.
    pub layer_interval: Duration,
}

impl SfuConfig {
    /// The defaults on `local`.
    pub fn new(local: SocketAddr) -> Self {
        Self {
            local,
            policy: LayerPolicy::default(),
            layer_interval: Duration::from_millis(200),
        }
    }

    /// Low-latency SFU [`DefaultInterceptorOptions`]: modern Chrome GCC (`Trendline`,
    /// `LossBasedBweV2`, at most one decrease per RTT, recovery probing),
    /// [`PacerQueueOverflow::Drop`], and Safari-compatible SDP (no forced RED/ULPFEC or
    /// FlexFEC).
    pub fn low_latency_interceptor_options() -> DefaultInterceptorOptions {
        let mut options = DefaultInterceptorOptions::default();
        options.gcc_delay_estimator = DelayEstimator::Trendline;
        options.gcc_loss_based_estimator = LossBasedEstimator::LossBasedBweV2;
        options.gcc_one_decrease_per_round_trip = true;
        options.recovery_probing = true;
        options.pacer_queue_overflow = PacerQueueOverflow::Drop;
        options.video_red_ulpfec = false;
        options.video_flexfec = false;
        options
    }
}

pub use crate::error::SfuError;

/// A session the SFU created: its id, its answer, the entity-tag of its ICE session.
#[derive(Debug, Clone)]
pub struct Created {
    /// The session id (the last segment of the session URL).
    pub id: String,
    /// The SDP answer.
    pub answer: String,
    /// The ICE session's entity-tag (RFC 9725 section 4.3.1).
    pub etag: EntityTag,
}

/// What a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The WHIP publisher.
    Publisher,
    /// A WHEP subscriber.
    Subscriber,
}

struct Peer {
    pc: RTCPeerConnection,
    role: Role,
    remote_ufrag: String,
    remote_pwd: String,
    etag: EntityTag,
}

/// A codec the publisher sends and the receiver it arrives on.
#[derive(Debug, Clone)]
struct Media {
    receiver: RTCRtpReceiverId,
    codec: RTCRtpCodec,
}

struct Publisher {
    id: String,
    tracks: HashMap<MediaStreamTrackId, (RTCRtpReceiverId, RtpCodecKind)>,
    video: Option<Media>,
    audio: Option<Media>,
    /// The SSRC each layer (RID) arrives on.
    rid_ssrc: HashMap<String, u32>,
    rates: LayerRates,
    /// The negotiated ids of the layers allocation and dependency descriptor extensions.
    vla_id: Option<u8>,
    dd_id: Option<u8>,
    vla: Option<VideoLayersAllocation>,
    /// The RID of each RTP stream index of the allocation (learnt from the packets that carry
    /// the allocation of their own stream).
    vla_rid: HashMap<u8, String>,
    dd_reader: DependencyDescriptorReader,
    last_pli: HashMap<u32, Instant>,
}

impl Publisher {
    fn new(id: String) -> Self {
        Self {
            id,
            tracks: HashMap::new(),
            video: None,
            audio: None,
            rid_ssrc: HashMap::new(),
            rates: LayerRates::default(),
            vla_id: None,
            dd_id: None,
            vla: None,
            vla_rid: HashMap::new(),
            dd_reader: DependencyDescriptorReader::new(),
            last_pli: HashMap::new(),
        }
    }

    /// The layers that sent within the window, ascending by bitrate: the allocation's target
    /// for the stream when the publisher sends one, else the measured rate.
    fn layers(&mut self, now: Instant, window: Duration) -> Vec<Layer> {
        let mut layers: Vec<Layer> = self
            .rates
            .rates(now, window)
            .into_iter()
            .map(|(rid, measured)| {
                let announced = self.vla.as_ref().and_then(|vla| {
                    let index = self
                        .vla_rid
                        .iter()
                        .find(|(_, r)| **r == rid)
                        .map(|(i, _)| *i)?;
                    vla.stream_bitrate_kbps(index)
                });
                Layer {
                    rid,
                    bitrate_bps: announced.map_or(measured, |kbps| kbps as f64 * 1000.0),
                }
            })
            .collect();
        layers.sort_by(|a, b| {
            a.bitrate_bps
                .total_cmp(&b.bitrate_bps)
                .then_with(|| a.rid.cmp(&b.rid))
        });
        layers
    }
}

/// One outgoing stream of a subscriber.
struct Leg {
    sender: RTCRtpSenderId,
    ssrc: u32,
    codec: RTCRtpCodec,
    payload_type: Option<u8>,
    dd_id: Option<u8>,
    rewriter: StreamRewriter,
}

impl Leg {
    fn new(sender: RTCRtpSenderId, ssrc: u32, codec: RTCRtpCodec) -> Self {
        let vp8 = codec.mime_type.eq_ignore_ascii_case("video/VP8");
        Self {
            sender,
            ssrc,
            rewriter: StreamRewriter::new(codec.clock_rate, vp8),
            codec,
            payload_type: None,
            dd_id: None,
        }
    }

    /// Sends `packet` (already rewritten) on this leg: the leg's SSRC and negotiated payload
    /// type, the publisher's header extensions removed (their ids are the publisher leg's) and,
    /// for SVC, the dependency descriptor under this leg's id.
    fn write(
        &mut self,
        pc: &mut RTCPeerConnection,
        now: Instant,
        mut packet: rtp::Packet,
        dependency_descriptor: Option<Bytes>,
    ) {
        let Some(mut sender) = pc.rtp_sender(self.sender) else {
            return;
        };
        if self.payload_type.is_none() {
            let parameters = sender.get_parameters();
            self.payload_type = parameters
                .rtp_parameters
                .codecs
                .iter()
                .find(|c| {
                    c.rtp_codec
                        .mime_type
                        .eq_ignore_ascii_case(&self.codec.mime_type)
                })
                .map(|c| c.payload_type);
            self.dd_id = parameters
                .rtp_parameters
                .header_extensions
                .iter()
                .find(|e| e.uri == DEPENDENCY_DESCRIPTOR_URI)
                .and_then(|e| u8::try_from(e.id).ok());
        }
        packet.header.ssrc = self.ssrc;
        if let Some(pt) = self.payload_type {
            packet.header.payload_type = pt;
        }
        packet.header.extension = false;
        packet.header.extensions.clear();
        packet.header.extensions_padding = 0;
        if let (Some(id), Some(dd)) = (self.dd_id, dependency_descriptor) {
            let _ = packet.header.set_extension_upgrading(id, dd);
        }
        if let Err(e) = sender.write_rtp(now, packet) {
            log::debug!("forwarding to sender {:?}: {e}", self.sender);
        }
    }
}

/// State transition from inspecting a subscriber video sender's target bitrate for
/// `PacerPause` (`0` bps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PacerPauseTransition {
    /// No pause/resume transition occurred.
    Unchanged,
    /// Pacer signalled `0` bps: video forwarding paused.
    Paused,
    /// BWE recovered (`> 0` bps) after a pause: video forwarding resumed and needs a recovery PLI.
    Resumed,
}

struct Subscriber {
    video: Option<Leg>,
    audio: Option<Leg>,
    layers: SubscriberLayers,
    /// SVC (one stream with the dependency descriptor): which frames this subscriber gets.
    svc: Option<DecodeTargetSelector>,
    manual_svc: Option<(u8, u8)>,
    /// `true` while the video sender's pacer signals pause (`target_bitrates()` sums to `0`).
    pacer_paused: bool,
}

impl Subscriber {
    /// Updates pacer-pause state from the video sender's target bitrate (`Some(0.0)` means
    /// `PacerPause`; `Some(bps > 0.0)` means BWE recovered).
    fn update_pacer_pause(&mut self, estimate_bps: Option<f64>) -> PacerPauseTransition {
        match estimate_bps {
            Some(bps) if bps <= 0.0 => {
                if !self.pacer_paused {
                    self.pacer_paused = true;
                    PacerPauseTransition::Paused
                } else {
                    PacerPauseTransition::Unchanged
                }
            }
            Some(_) => {
                if self.pacer_paused {
                    self.pacer_paused = false;
                    self.layers.reset();
                    self.svc = None;
                    if let Some(leg) = &mut self.video {
                        leg.rewriter.reset_source();
                    }
                    PacerPauseTransition::Resumed
                } else {
                    PacerPauseTransition::Unchanged
                }
            }
            None => PacerPauseTransition::Unchanged,
        }
    }
    /// Decides whether to forward `packet` (whose publisher extensions have already been
    /// stripped) for this subscriber and rewrites it only when forwarding.
    ///
    /// Returns `None` without cloning `packet` when the subscriber is paused by the pacer,
    /// when layer selection returns [`Decision::Drop`], or when SVC drops the frame.
    #[allow(clippy::too_many_arguments)]
    fn prepare_video_packet(
        &mut self,
        id: &str,
        now: Instant,
        rid: &str,
        keyframe: bool,
        packet: &rtp::Packet,
        descriptor: Option<&DependencyDescriptor>,
        dd_reader: &DependencyDescriptorReader,
    ) -> Option<rtp::Packet> {
        if self.pacer_paused {
            return None;
        }
        let leg = self.video.as_mut()?;
        // Check Decision::Drop BEFORE cloning packet buffers/extensions.
        let decision = self.layers.on_packet(rid, keyframe);
        if decision == Decision::Drop {
            return None;
        }
        // SVC: the selector sees every descriptor of the active stream in order and says
        // which frames this subscriber gets; it exists once the subscriber's leg negotiated
        // the descriptor.
        let mut svc_forward = true;
        if let Some(descriptor) = descriptor {
            if self.svc.is_none() && leg.dd_id.is_some() {
                self.svc = Some(DecodeTargetSelector::new(u8::MAX, u8::MAX));
            }
            if let Some(selector) = &mut self.svc {
                svc_forward = selector.forward(descriptor, dd_reader);
            }
        }
        match decision {
            Decision::Switch => {
                log::info!("[{id}] now forwarding layer {rid:?}");
                let mut out = packet.clone();
                leg.rewriter.switch(now, &mut out);
                Some(out)
            }
            Decision::Forward if svc_forward => {
                let mut out = packet.clone();
                leg.rewriter.rewrite(now, &mut out).then_some(out)
            }
            Decision::Forward => {
                leg.rewriter.skip(packet);
                None
            }
            Decision::Drop => unreachable!(),
        }
    }
}

/// Round-robin queue of peer IDs that may have outbound datagrams ready in `poll_write()`.
///
/// Deduplicates IDs so flushing `N` ready peers is `O(N)` instead of rescanning from index 0
/// on every outbound packet (`O(N^2)`).
#[derive(Debug, Default)]
struct ReadyPeers {
    queue: VecDeque<String>,
    queued: HashSet<String>,
}

impl ReadyPeers {
    fn mark_ready(&mut self, id: &str) {
        if self.queued.insert(id.to_owned()) {
            self.queue.push_back(id.to_owned());
        }
    }

    fn remove(&mut self, id: &str) {
        self.queued.remove(id);
    }

    fn pop_next(&mut self) -> Option<String> {
        while let Some(id) = self.queue.pop_front() {
            if self.queued.remove(&id) {
                return Some(id);
            }
        }
        None
    }

    fn requeue(&mut self, id: String) {
        if self.queued.insert(id.clone()) {
            self.queue.push_back(id);
        }
    }
}

fn video_target_bitrate(pc: &mut RTCPeerConnection, sender: RTCRtpSenderId) -> Option<f64> {
    let sender = pc.rtp_sender(sender)?;
    let targets = sender.target_bitrates();
    (!targets.is_empty()).then(|| targets.iter().map(|(_, bps)| bps).sum::<f64>())
}

/// The SFU (module documentation).
pub struct Sfu {
    config: SfuConfig,
    interceptor_options: DefaultInterceptorOptions,
    pacer_queue_time_limit: Option<Duration>,
    mdns_mode: MulticastDnsMode,
    peers: HashMap<String, Peer>,
    tx_ready: ReadyPeers,
    mux: UfragMux<String>,
    /// Remote addresses a session sent to before any check from them routed them (the
    /// answer to its own check can come first).
    sent_to: HashMap<SocketAddr, String>,
    publisher: Option<Publisher>,
    subscribers: HashMap<String, Subscriber>,
    outbox: VecDeque<(SocketAddr, BytesMut)>,
    next_id: u64,
    next_layer_check: Option<Instant>,
}

impl std::fmt::Debug for Sfu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sfu")
            .field("local", &self.config.local)
            .field("sessions", &self.peers.len())
            .field("publisher", &self.publisher.as_ref().map(|p| &p.id))
            .field("subscribers", &self.subscribers.len())
            .finish()
    }
}

/// The value of the first `a=<name>:` line of an SDP description.
pub fn sdp_attribute<'a>(sdp: &'a str, name: &str) -> Option<&'a str> {
    sdp.lines().find_map(|l| {
        l.trim()
            .strip_prefix("a=")?
            .strip_prefix(name)?
            .strip_prefix(':')
    })
}

/// Whether `payload` (of a codec of MIME type `mime`) starts a key frame.
pub fn is_keyframe_start(mime: &str, payload: &Bytes) -> bool {
    match mime.to_ascii_lowercase().as_str() {
        "video/vp8" => Vp8Packet::default().is_key_frame_start(payload),
        "video/vp9" => Vp9Packet::default().is_key_frame_start(payload),
        "video/h264" => H264Packet::default().is_key_frame_start(payload),
        "video/h265" => H265Packet::default().is_key_frame_start(payload),
        "video/av1" => Av1Depacketizer::default().is_key_frame_start(payload),
        _ => false,
    }
}

impl Sfu {
    /// An SFU whose sessions share the UDP port at `config.local`, using low-latency server
    /// defaults (Chrome GCC `Trendline` + `LossBasedBweV2` + `recovery_probing`, a 400 ms
    /// `Drop` pacer queue, Safari-compatible SDP, and [`MulticastDnsMode::Disabled`]).
    pub fn new(config: SfuConfig) -> Self {
        Self {
            config,
            interceptor_options: SfuConfig::low_latency_interceptor_options(),
            pacer_queue_time_limit: Some(DEFAULT_PACER_QUEUE_TIME_LIMIT),
            mdns_mode: MulticastDnsMode::Disabled,
            peers: HashMap::new(),
            tx_ready: ReadyPeers::default(),
            mux: UfragMux::new(),
            sent_to: HashMap::new(),
            publisher: None,
            subscribers: HashMap::new(),
            outbox: VecDeque::new(),
            next_id: 1,
            next_layer_check: None,
        }
    }

    /// Override the [`DefaultInterceptorOptions`] used for newly created peer connections.
    pub fn with_interceptor_options(mut self, options: DefaultInterceptorOptions) -> Self {
        self.interceptor_options = options;
        self
    }

    /// Override the maximum time a packet may wait in a peer connection's pacer queue before
    /// `pacer_queue_overflow` triggers (`None` leaves the engine's default 2 s bound).
    pub fn with_pacer_queue_time_limit(mut self, limit: Option<Duration>) -> Self {
        self.pacer_queue_time_limit = limit;
        self
    }

    /// Override the [`MulticastDnsMode`] used for server peer connections.
    pub fn with_mdns_mode(mut self, mode: MulticastDnsMode) -> Self {
        self.mdns_mode = mode;
        self
    }

    /// Interceptor options used for newly created peer connections.
    pub fn interceptor_options(&self) -> &DefaultInterceptorOptions {
        &self.interceptor_options
    }

    /// Maximum pacer queue duration configured for newly created peer connections.
    pub fn pacer_queue_time_limit(&self) -> Option<Duration> {
        self.pacer_queue_time_limit
    }

    /// mDNS mode configured for server peer connections.
    pub fn mdns_mode(&self) -> MulticastDnsMode {
        self.mdns_mode
    }

    /// The shared port's address.
    pub fn local(&self) -> SocketAddr {
        self.config.local
    }

    /// The role of session `id`.
    pub fn role(&self, id: &str) -> Option<Role> {
        self.peers.get(id).map(|p| p.role)
    }

    /// The remote ICE credentials and the entity-tag of session `id`'s ICE session.
    pub fn ice_session(&self, id: &str) -> Option<(&str, &str, &EntityTag)> {
        self.peers
            .get(id)
            .map(|p| (p.remote_ufrag.as_str(), p.remote_pwd.as_str(), &p.etag))
    }

    /// The publisher's session id.
    pub fn publisher(&self) -> Option<&str> {
        self.publisher.as_ref().map(|p| p.id.as_str())
    }

    /// The publisher's layers now, ascending by bitrate.
    pub fn layers(&mut self, now: Instant) -> Vec<Layer> {
        let window = self.config.policy.window;
        self.publisher
            .as_mut()
            .map(|p| p.layers(now, window))
            .unwrap_or_default()
    }

    /// Subscriber `id`'s (current, target) layer.
    pub fn subscriber_layers(&self, id: &str) -> Option<(Option<String>, Option<String>)> {
        self.subscribers.get(id).map(|s| {
            (
                s.layers.current().map(str::to_owned),
                s.layers.target().map(str::to_owned),
            )
        })
    }

    /// Whether subscriber `id`'s video forwarding is currently paused due to `PacerPause`.
    pub fn subscriber_pacer_paused(&self, id: &str) -> Option<bool> {
        self.subscribers.get(id).map(|s| s.pacer_paused)
    }

    /// Every subscriber with its (current, target) layer, by session id.
    pub fn subscriber_list(&self) -> Vec<(String, Option<String>, Option<String>)> {
        let mut out: Vec<_> = self
            .subscribers
            .iter()
            .map(|(id, s)| {
                (
                    id.clone(),
                    s.layers.current().map(str::to_owned),
                    s.layers.target().map(str::to_owned),
                )
            })
            .collect();
        out.sort();
        out
    }

    /// The knob: subscriber `id` gets layer `rid` (`None`: as its estimate allows). Takes effect
    /// at the next layer check, which this brings forward to now.
    pub fn set_manual_layer(&mut self, now: Instant, id: &str, rid: Option<String>) -> bool {
        let Some(s) = self.subscribers.get_mut(id) else {
            return false;
        };
        s.layers.set_manual(rid);
        self.next_layer_check = Some(now);
        true
    }

    /// The SVC knob: subscriber `id` gets spatial layer `s` and temporal layers up to `t`
    /// (`None`: as its estimate allows).
    pub fn set_manual_svc(&mut self, now: Instant, id: &str, layers: Option<(u8, u8)>) -> bool {
        let Some(s) = self.subscribers.get_mut(id) else {
            return false;
        };
        s.manual_svc = layers;
        self.next_layer_check = Some(now);
        true
    }

    fn new_pc(&self, now: Instant) -> Result<RTCPeerConnection, SfuError> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        for uri in VIDEO_EXTENSIONS {
            media_engine.register_header_extension(
                RTCRtpHeaderExtensionCapability {
                    uri: uri.to_owned(),
                },
                RtpCodecKind::Video,
                None,
            )?;
        }
        media_engine.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: VIDEO_EXTENSIONS[0].to_owned(),
            },
            RtpCodecKind::Audio,
            None,
        )?;
        let options = self.interceptor_options.clone();
        let (mut registry, _handles) = register_default_interceptors_with_options(
            Registry::new(),
            &mut media_engine,
            &options,
        )?;
        if let Some(limit) = self.pacer_queue_time_limit {
            let initial_target = options.congestion_start_bitrate;
            let immediate_release = options.pacer_immediate_release;
            let queue_overflow = options.pacer_queue_overflow;
            let backlog = options.pacer_backlog;
            let audio_in_share = options.pacer_audio_in_share;
            registry = registry.with_per_rtp_session_lazy(Slot::Pacer, true, move || {
                PerRtpSession::lazy(move || {
                    PacerBuilder::new()
                        .with_target_bitrate(initial_target)
                        .with_immediate_release(immediate_release)
                        .with_queue_time_limit(Some(limit))
                        .with_queue_overflow(queue_overflow)
                        .with_backlog(backlog)
                        .with_audio_in_share(audio_in_share)
                        .build()
                })
                .with_idle_until_called(true)
            });
        }
        Ok(RTCPeerConnectionBuilder::new()
            .with_setting_engine(
                SettingEngineBuilder::new()
                    // The server is the DTLS server, as WHIP's example answer has it.
                    .dtls(|s| s.with_answering_role(RTCDtlsRole::Server))
                    // Server peer connections disable mDNS querying by default so `.local`
                    // candidates do not cause a 10 s resolution stall.
                    .mdns(|s| s.with_mode(self.mdns_mode))
                    // Browsers do not signal the end of their candidates.
                    .ice(|s| {
                        s.with_failed_without_end_of_candidates(true)
                            .with_tcp_candidate_gathering(false)
                    })
                    .build(),
            )
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build(now)?)
    }

    fn credentials(offer: &str) -> Result<(String, String), SfuError> {
        match (
            sdp_attribute(offer, "ice-ufrag"),
            sdp_attribute(offer, "ice-pwd"),
        ) {
            (Some(u), Some(p)) => Ok((u.to_owned(), p.to_owned())),
            _ => Err(SfuError::BadOffer("no a=ice-ufrag / a=ice-pwd".to_owned())),
        }
    }

    /// Answers on `pc` (its remote offer set): the shared port's host candidate and the end of
    /// candidates in the answer (RFC 9725 section 4.3.2: "the SDP answer SHALL contain the full
    /// list of ICE candidates of the media server"), the local ufrags routed to the session.
    fn answer(
        &mut self,
        now: Instant,
        mut pc: RTCPeerConnection,
        role: Role,
        (remote_ufrag, remote_pwd): (String, String),
    ) -> Result<Created, SfuError> {
        let local = self.config.local;
        let host = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: local.ip().to_string(),
                port: local.port(),
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()
        .map_err(rtci::Error::from)?;
        pc.add_local_candidate(RTCIceCandidate::from(&host).to_json()?)?;
        pc.add_local_candidate(RTCIceCandidateInit::default())?;
        let answer = pc.create_answer(None)?;
        pc.set_local_description(now, answer)?;
        let answer = pc
            .local_description()
            .map(|d| d.sdp)
            .ok_or_else(|| SfuError::BadOffer("no answer".to_owned()))?;
        let id = format!(
            "{}{}",
            if role == Role::Publisher { "p" } else { "s" },
            self.next_id
        );
        self.next_id += 1;
        for ufrag in pc.ice_username_fragments() {
            self.mux.register(&ufrag, id.clone());
        }
        let etag = EntityTag::new(format!("{id}-1")).expect("an entity-tag");
        self.peers.insert(
            id.clone(),
            Peer {
                pc,
                role,
                remote_ufrag,
                remote_pwd,
                etag: etag.clone(),
            },
        );
        self.tx_ready.mark_ready(&id);
        Ok(Created { id, answer, etag })
    }

    /// WHIP: the publisher's offer.
    ///
    /// # Errors
    ///
    /// [`SfuError::PublisherLive`] while another publisher is; a bad offer; the engine's
    /// refusal.
    pub fn publish(&mut self, now: Instant, offer: &str) -> Result<Created, SfuError> {
        if self.publisher.is_some() {
            return Err(SfuError::PublisherLive);
        }
        let credentials = Self::credentials(offer)?;
        let description = RTCSessionDescription::offer(offer.to_owned())
            .map_err(|e| SfuError::BadOffer(e.to_string()))?;
        let mut pc = self.new_pc(now)?;
        pc.set_remote_description(now, description)?;
        let created = self.answer(now, pc, Role::Publisher, credentials)?;
        self.publisher = Some(Publisher::new(created.id.clone()));
        for s in self.subscribers.values_mut() {
            s.layers.reset();
            s.svc = None;
            for leg in [&mut s.video, &mut s.audio].into_iter().flatten() {
                leg.rewriter.reset_source();
            }
        }
        self.process(now);
        Ok(created)
    }

    /// WHEP: a subscriber's offer. It gets a sender for each kind the publisher sends.
    ///
    /// # Errors
    ///
    /// [`SfuError::NotLive`] until the publisher's media has arrived (its codecs are what the
    /// subscribers are sent); a bad offer; the engine's refusal.
    pub fn subscribe(&mut self, now: Instant, offer: &str) -> Result<Created, SfuError> {
        let Some(publisher) = &self.publisher else {
            return Err(SfuError::NotLive);
        };
        let codecs: Vec<(RtpCodecKind, RTCRtpCodec)> = [
            (RtpCodecKind::Video, &publisher.video),
            (RtpCodecKind::Audio, &publisher.audio),
        ]
        .into_iter()
        .filter_map(|(kind, m)| m.as_ref().map(|m| (kind, m.codec.clone())))
        .collect();
        if codecs.is_empty() {
            return Err(SfuError::NotLive);
        }
        let credentials = Self::credentials(offer)?;
        let description = RTCSessionDescription::offer(offer.to_owned())
            .map_err(|e| SfuError::BadOffer(e.to_string()))?;
        let mut pc = self.new_pc(now)?;
        let mut legs = vec![];
        for (kind, codec) in codecs {
            let ssrc = rand::random::<u32>();
            let name = if kind == RtpCodecKind::Video {
                "video"
            } else {
                "audio"
            };
            let track = MediaStreamTrack::new(
                "sfu".to_owned(),
                format!("sfu-{name}-{}", self.next_id),
                format!("sfu-{name}"),
                kind,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: codec.clone(),
                    ..Default::default()
                }],
            );
            let sender = pc.add_track(track)?;
            legs.push((kind, Leg::new(sender, ssrc, codec)));
        }
        pc.set_remote_description(now, description)?;
        let created = self.answer(now, pc, Role::Subscriber, credentials)?;
        let mut subscriber = Subscriber {
            video: None,
            audio: None,
            layers: SubscriberLayers::default(),
            svc: None,
            manual_svc: None,
            pacer_paused: false,
        };
        for (kind, leg) in legs {
            match kind {
                RtpCodecKind::Video => subscriber.video = Some(leg),
                _ => subscriber.audio = Some(leg),
            }
        }
        self.subscribers.insert(created.id.clone(), subscriber);
        self.next_layer_check = Some(now);
        self.process(now);
        Ok(created)
    }

    /// The client's trickled candidates for session `id` (RFC 9725 section 4.3.2: a candidate
    /// the session cannot use is discarded silently).
    pub fn trickle(&mut self, now: Instant, id: &str, fragment: &SdpFrag) -> bool {
        let Some(peer) = self.peers.get_mut(id) else {
            return false;
        };
        for (mid, candidate) in fragment.candidates() {
            let init = RTCIceCandidateInit {
                candidate: candidate.to_owned(),
                sdp_mid: mid.map(str::to_owned),
                ..Default::default()
            };
            if let Err(e) = peer.pc.add_remote_candidate(init) {
                log::debug!("[{id}] candidate discarded: {e}");
            }
        }
        let ended =
            fragment.end_of_candidates || fragment.media.iter().any(|m| m.end_of_candidates);
        if ended {
            let _ = peer.pc.add_remote_candidate(RTCIceCandidateInit::default());
        }
        self.tx_ready.mark_ready(id);
        self.process(now);
        true
    }

    /// Ends session `id` (a DELETE, or its connection failed or closed).
    pub fn delete(&mut self, now: Instant, id: &str) -> bool {
        let Some(mut peer) = self.peers.remove(id) else {
            return false;
        };
        self.tx_ready.remove(id);
        let _ = peer.pc.close();
        while let Some(m) = peer.pc.poll_write() {
            self.outbox.push_back((m.transport.peer_addr, m.message));
        }
        self.mux.unregister(&id.to_owned());
        self.sent_to.retain(|_, s| s != id);
        self.subscribers.remove(id);
        if self.publisher.as_ref().is_some_and(|p| p.id == id) {
            self.publisher = None;
        }
        log::info!("[{id}] ended");
        let _ = now;
        true
    }

    /// A datagram that arrived on the shared port from `from`.
    pub fn handle_datagram(&mut self, now: Instant, from: SocketAddr, data: &[u8]) {
        let Some(id) = self
            .mux
            .route(from, data)
            .or_else(|| self.sent_to.get(&from).cloned())
        else {
            log::trace!("a datagram from {from} for no session");
            return;
        };
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let read = peer.pc.handle_read(TaggedBytesMut {
            now,
            transport: TransportContext {
                local_addr: self.config.local,
                peer_addr: from,
                ecn: None,
                transport_protocol: TransportProtocol::UDP,
            },
            message: BytesMut::from(data),
        });
        if let Err(e) = read {
            log::debug!("[{id}] {e}");
        }
        self.tx_ready.mark_ready(&id);
        self.process(now);
        if self.subscribers.contains_key(&id) {
            self.sync_subscriber_pacer(now, &id);
        }
    }

    /// The next datagram to send from the shared port: (destination, bytes).
    ///
    /// Drains ready peers in round-robin order so flushing `N` peers is `O(N)` rather than
    /// rescanning from index 0 (`O(N^2)`).
    pub fn poll_transmit(&mut self) -> Option<(SocketAddr, BytesMut)> {
        if let Some(t) = self.outbox.pop_front() {
            return Some(t);
        }
        while let Some(id) = self.tx_ready.pop_next() {
            let Some(peer) = self.peers.get_mut(&id) else {
                continue;
            };
            if let Some(m) = peer.pc.poll_write() {
                let to = m.transport.peer_addr;
                self.sent_to.entry(to).or_insert_with(|| id.clone());
                self.tx_ready.requeue(id);
                return Some((to, m.message));
            }
        }
        None
    }

    /// When [`handle_timeout`](Self::handle_timeout) is next due.
    pub fn poll_timeout(&mut self) -> Option<Instant> {
        self.peers
            .values_mut()
            .filter_map(|p| p.pc.poll_timeout())
            .chain(self.next_layer_check)
            .min()
    }

    /// The clock reached `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        let mut timed_out_subscribers = Vec::new();
        for (id, peer) in &mut self.peers {
            if peer.pc.poll_timeout().is_some_and(|t| t <= now) {
                if let Err(e) = peer.pc.handle_timeout(now) {
                    log::debug!("[{id}] {e}");
                }
                self.tx_ready.mark_ready(id);
                if self.subscribers.contains_key(id) {
                    timed_out_subscribers.push(id.clone());
                }
            }
        }
        let ran_layer_check = if self.next_layer_check.is_some_and(|t| t <= now) {
            self.check_layers(now);
            self.next_layer_check =
                (!self.subscribers.is_empty()).then(|| now + self.config.layer_interval);
            true
        } else {
            false
        };
        if !ran_layer_check {
            for id in timed_out_subscribers {
                self.sync_subscriber_pacer(now, &id);
            }
        }
        self.process(now);
    }

    /// Synchronizes one subscriber's `PacerPause` state from its video sender's
    /// `target_bitrates()`, requesting a recovery PLI when BWE recovers from `0`.
    fn sync_subscriber_pacer(&mut self, now: Instant, id: &str) {
        let estimate = {
            let Some(s) = self.subscribers.get(id) else {
                return;
            };
            let Some(leg) = s.video.as_ref() else {
                return;
            };
            let Some(peer) = self.peers.get_mut(id) else {
                return;
            };
            video_target_bitrate(&mut peer.pc, leg.sender)
        };
        self.apply_subscriber_pacer_estimate(now, id, estimate);
    }

    /// Applies an observed video target bitrate to subscriber `id`, handling `PacerPause`
    /// transitions and requesting a recovery PLI on resume.
    fn apply_subscriber_pacer_estimate(&mut self, now: Instant, id: &str, estimate: Option<f64>) {
        let Some(s) = self.subscribers.get_mut(id) else {
            return;
        };
        match s.update_pacer_pause(estimate) {
            PacerPauseTransition::Unchanged => {}
            PacerPauseTransition::Paused => {
                log::info!("[{id}] pausing video forwarding (pacer pause)");
            }
            PacerPauseTransition::Resumed => {
                log::info!(
                    "[{id}] resuming video forwarding after pacer pause (estimate {:?} bit/s)",
                    estimate.map(|e| e.round())
                );
                let policy = self.config.policy;
                let ssrc = if let Some(publisher) = self.publisher.as_mut() {
                    let layers = publisher.layers(now, policy.window);
                    if !layers.is_empty() {
                        s.layers.update(now, &layers, estimate, &policy);
                    }
                    let rid = s
                        .layers
                        .keyframe_wanted(now, &policy)
                        .or_else(|| s.layers.target().map(str::to_owned))
                        .unwrap_or_default();
                    publisher.rid_ssrc.get(&rid).copied()
                } else {
                    None
                };
                if let Some(ssrc) = ssrc {
                    self.request_keyframe(now, ssrc);
                }
            }
        }
    }

    /// Decides every subscriber's layer again and asks the publisher for the key frames the
    /// switches need.
    fn check_layers(&mut self, now: Instant) {
        let policy = self.config.policy;
        let Some(publisher) = self.publisher.as_mut() else {
            return;
        };
        let layers = publisher.layers(now, policy.window);
        let mut wanted = vec![];
        for (id, s) in &mut self.subscribers {
            let Some(peer) = self.peers.get_mut(id) else {
                continue;
            };
            let estimate = s
                .video
                .as_ref()
                .and_then(|leg| video_target_bitrate(&mut peer.pc, leg.sender));
            match s.update_pacer_pause(estimate) {
                PacerPauseTransition::Paused => {
                    log::info!("[{id}] pausing video forwarding (pacer pause)");
                }
                PacerPauseTransition::Resumed => {
                    log::info!(
                        "[{id}] resuming video forwarding after pacer pause (estimate {:?} bit/s)",
                        estimate.map(|e| e.round())
                    );
                }
                PacerPauseTransition::Unchanged => {}
            }
            if s.pacer_paused {
                continue;
            }
            if s.layers.update(now, &layers, estimate, &policy) {
                log::info!(
                    "[{id}] target layer {:?} (estimate {:?} bit/s)",
                    s.layers.target(),
                    estimate.map(|e| e.round())
                );
            }
            if let Some(rid) = s.layers.keyframe_wanted(now, &policy)
                && let Some(ssrc) = publisher.rid_ssrc.get(&rid)
            {
                wanted.push(*ssrc);
            }
            if let Some(selector) = &mut s.svc {
                let (sid, tid) = s
                    .manual_svc
                    .or_else(|| svc_target(publisher.vla.as_ref(), estimate, policy.headroom))
                    .unwrap_or((u8::MAX, u8::MAX));
                selector.set_target(sid, tid);
                if selector.switch_pending(&publisher.dd_reader)
                    && let Some(ssrc) = publisher.rid_ssrc.get("")
                {
                    wanted.push(*ssrc);
                }
            }
        }
        for ssrc in wanted {
            self.request_keyframe(now, ssrc);
        }
    }

    /// A PLI to the publisher for the stream `ssrc`, at most one per key frame interval.
    /// Returns `true` if a PLI was emitted (not suppressed by cooldown or missing publisher).
    fn request_keyframe(&mut self, now: Instant, ssrc: u32) -> bool {
        let interval = self.config.policy.keyframe_interval;
        let Some(publisher) = self.publisher.as_mut() else {
            return false;
        };
        if publisher
            .last_pli
            .get(&ssrc)
            .is_some_and(|at| now.saturating_duration_since(*at) < interval)
        {
            return false;
        }
        let Some(receiver) = publisher.video.as_ref().map(|m| m.receiver) else {
            return false;
        };
        let publisher_id = publisher.id.clone();
        publisher.last_pli.insert(ssrc, now);
        let Some(peer) = self.peers.get_mut(&publisher_id) else {
            return false;
        };
        if let Some(mut r) = peer.pc.rtp_receiver(receiver) {
            log::debug!("PLI for ssrc {ssrc}");
            let _ = r.write_rtcp(
                now,
                vec![Box::new(PictureLossIndication {
                    sender_ssrc: 0,
                    media_ssrc: ssrc,
                })],
            );
            self.tx_ready.mark_ready(&publisher_id);
            return true;
        }
        false
    }

    fn handle_subscriber_event(
        id: &str,
        event: RTCPeerConnectionEvent,
        subscriber: Option<&Subscriber>,
        keyframes: &mut Vec<String>,
        closed: &mut Vec<String>,
    ) {
        match event {
            RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                log::info!("[{id}] {state}");
                if matches!(
                    state,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    closed.push(id.to_owned());
                }
            }
            RTCPeerConnectionEvent::OnKeyFrameRequest { .. } => {
                // A subscriber lost a key frame: ask the publisher for one of the
                // layer this subscriber gets.
                if let Some(s) = subscriber
                    && let Some(rid) = s.layers.current().or_else(|| s.layers.target())
                {
                    keyframes.push(rid.to_owned());
                }
            }
            RTCPeerConnectionEvent::OnPacerDiscard {
                sender,
                rid,
                frames,
                packets,
                octets,
                target_bitrate,
            } => {
                // Subscriber pacer discarded frames: trigger a rate-limited recovery PLI to
                // the publisher rather than silently dropping the event.
                log::debug!(
                    "[{id}] pacer discarded {frames} frame(s) ({packets} pkts, {octets} B) \
                     on sender {sender:?} (rid {rid:?}, target {target_bitrate:.0} bit/s)"
                );
                if let Some(s) = subscriber
                    && let Some(layer_rid) = s.layers.current().or_else(|| s.layers.target())
                {
                    keyframes.push(layer_rid.to_owned());
                }
            }
            _ => {}
        }
    }

    /// Reads every session's events and the publisher's media, and forwards.
    fn process(&mut self, now: Instant) {
        let mut closed = vec![];
        let mut keyframes = vec![];
        let publisher_id = self.publisher.as_ref().map(|p| p.id.clone());
        let mut media: Vec<(MediaStreamTrackId, rtp::Packet)> = vec![];
        for (id, peer) in &mut self.peers {
            while let Some(event) = peer.pc.poll_event() {
                match event {
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        if let Some(publisher) = self.publisher.as_mut()
                            && publisher.id == *id
                        {
                            let kind = peer
                                .pc
                                .rtp_receiver(init.receiver_id)
                                .map(|r| r.track().kind())
                                .unwrap_or(RtpCodecKind::Unspecified);
                            log::info!("[{id}] {kind} track, rid {:?}", init.rid);
                            publisher
                                .tracks
                                .insert(init.track_id, (init.receiver_id, kind));
                        }
                    }
                    other => Self::handle_subscriber_event(
                        id,
                        other,
                        self.subscribers.get(id),
                        &mut keyframes,
                        &mut closed,
                    ),
                }
            }
            while let Some(read) = peer.pc.poll_read() {
                if Some(id) == publisher_id.as_ref()
                    && let RTCMessage::RtpPacket(track, packet) = read.message
                {
                    media.push((track, packet));
                }
            }
        }
        for (track, packet) in media {
            self.forward(now, &track, packet);
        }
        for rid in keyframes {
            if let Some(ssrc) = self.publisher.as_ref().and_then(|p| p.rid_ssrc.get(&rid)) {
                let ssrc = *ssrc;
                self.request_keyframe(now, ssrc);
            }
        }
        for id in closed {
            self.delete(now, &id);
        }
    }

    /// One packet of the publisher to every subscriber.
    fn forward(&mut self, now: Instant, track: &MediaStreamTrackId, mut packet: rtp::Packet) {
        let Some(publisher) = self.publisher.as_mut() else {
            return;
        };
        let Some(&(receiver, kind)) = publisher.tracks.get(track) else {
            return;
        };
        let Some(peer) = self.peers.get_mut(&publisher.id) else {
            return;
        };
        let ssrc = packet.header.ssrc;
        let (rid, codec, extensions) = {
            let Some(mut r) = peer.pc.rtp_receiver(receiver) else {
                return;
            };
            let rid = r.track().rid(ssrc).cloned().unwrap_or_default();
            let parameters = r.get_parameters();
            let codec = parameters
                .rtp_parameters
                .codecs
                .iter()
                .find(|c| c.payload_type == packet.header.payload_type)
                .map(|c| c.rtp_codec.clone());
            let id_of = |uri: &str| {
                parameters
                    .rtp_parameters
                    .header_extensions
                    .iter()
                    .find(|e| e.uri == uri)
                    .and_then(|e| u8::try_from(e.id).ok())
            };
            (
                rid,
                codec,
                (
                    id_of(VIDEO_LAYERS_ALLOCATION_URI),
                    id_of(DEPENDENCY_DESCRIPTOR_URI),
                ),
            )
        };
        let Some(codec) = codec else {
            return;
        };

        if kind == RtpCodecKind::Audio {
            publisher.audio.get_or_insert(Media { receiver, codec });
            // Strip publisher header extensions once so subscriber clones don't allocate them.
            packet.header.extension = false;
            packet.header.extensions.clear();
            packet.header.extensions_padding = 0;
            for (id, s) in &mut self.subscribers {
                let (Some(leg), Some(peer)) = (s.audio.as_mut(), self.peers.get_mut(id)) else {
                    continue;
                };
                let mut out = packet.clone();
                if leg.rewriter.source() != Some(ssrc) {
                    leg.rewriter.switch(now, &mut out);
                } else if !leg.rewriter.rewrite(now, &mut out) {
                    continue;
                }
                leg.write(&mut peer.pc, now, out, None);
                self.tx_ready.mark_ready(id);
            }
            return;
        }

        if publisher.video.is_none() {
            (publisher.vla_id, publisher.dd_id) = extensions;
        }
        let mime = codec.mime_type.clone();
        publisher.video.get_or_insert(Media { receiver, codec });
        publisher.rid_ssrc.insert(rid.clone(), ssrc);
        // What the layer costs on the wire, near enough: header and payload (SRTP, UDP and IP
        // add a few dozen bytes more per packet).
        publisher.rates.record(
            now,
            &rid,
            packet.header.marshal_size() + packet.payload.len(),
        );
        if let Some(id) = publisher.vla_id
            && let Some(raw) = packet.header.get_extension(id)
            && let Ok(vla) = VideoLayersAllocation::unmarshal(&mut raw.clone())
        {
            publisher.vla_rid.insert(vla.rtp_stream_index, rid.clone());
            publisher.vla = Some(vla);
        }
        let dd_raw = publisher
            .dd_id
            .filter(|_| rid.is_empty())
            .and_then(|id| packet.header.get_extension(id));
        let descriptor: Option<DependencyDescriptor> = dd_raw
            .as_ref()
            .and_then(|raw| publisher.dd_reader.read(raw).ok().flatten());
        let keyframe = is_keyframe_start(&mime, &packet.payload);

        // Strip publisher header extensions once after reading VLA/DD so clones for forwarded
        // subscribers never copy the publisher's `Vec<Extension>`.
        packet.header.extension = false;
        packet.header.extensions.clear();
        packet.header.extensions_padding = 0;

        let mut keyframes = Vec::new();
        let mut closed = Vec::new();
        for (id, s) in &mut self.subscribers {
            let Some(peer) = self.peers.get_mut(id) else {
                continue;
            };
            let Some(out) = s.prepare_video_packet(
                id,
                now,
                &rid,
                keyframe,
                &packet,
                descriptor.as_ref(),
                &publisher.dd_reader,
            ) else {
                continue;
            };
            if let Some(leg) = s.video.as_mut() {
                leg.write(&mut peer.pc, now, out, dd_raw.clone());
                self.tx_ready.mark_ready(id);
                if let Some(est) = video_target_bitrate(&mut peer.pc, leg.sender)
                    && s.update_pacer_pause(Some(est)) == PacerPauseTransition::Paused
                {
                    log::info!("[{id}] pausing video forwarding (pacer pause)");
                }
            }
            while let Some(event) = peer.pc.poll_event() {
                Self::handle_subscriber_event(id, event, Some(s), &mut keyframes, &mut closed);
            }
        }
        for rid in keyframes {
            if let Some(ssrc) = self.publisher.as_ref().and_then(|p| p.rid_ssrc.get(&rid)) {
                let ssrc = *ssrc;
                self.request_keyframe(now, ssrc);
            }
        }
        for id in closed {
            self.delete(now, &id);
        }
    }
}

/// The (spatial, temporal) layers of an SVC stream (RTP stream 0 of the allocation) that fit
/// `estimate_bps` with `headroom`: the highest whose target bitrate does, else the lowest.
pub fn svc_target(
    vla: Option<&VideoLayersAllocation>,
    estimate_bps: Option<f64>,
    headroom: f64,
) -> Option<(u8, u8)> {
    let vla = vla?;
    let estimate = estimate_bps?;
    let mut candidates: Vec<(u64, u8, u8)> = vla
        .layers_of_stream(0)
        .flat_map(|l| {
            l.target_bitrate_kbps_per_temporal_layer
                .iter()
                .enumerate()
                .map(move |(t, kbps)| (*kbps, l.spatial_id, t as u8))
        })
        .collect();
    candidates.sort();
    let lowest = candidates.first().map(|(_, s, t)| (*s, *t))?;
    Some(
        candidates
            .iter()
            .rev()
            .find(|(kbps, _, _)| *kbps as f64 * 1000.0 <= estimate * headroom)
            .map_or(lowest, |(_, s, t)| (*s, *t)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtci::rtp::extension::video_layers_allocation_extension::SpatialLayer;

    #[test]
    fn sdp_attributes_and_key_frames() {
        let sdp = "v=0\r\na=ice-ufrag:abcd\r\na=ice-pwd:efgh\r\n";
        assert_eq!(sdp_attribute(sdp, "ice-ufrag"), Some("abcd"));
        assert_eq!(sdp_attribute(sdp, "ice-pwd"), Some("efgh"));
        assert_eq!(sdp_attribute(sdp, "mid"), None);
        // VP8: S = 1, PID = 0, then the payload header with P = 0 (RFC 7741 section 4.3).
        assert!(is_keyframe_start(
            "video/VP8",
            &Bytes::from_static(&[0x10, 0x00])
        ));
        assert!(!is_keyframe_start(
            "video/VP8",
            &Bytes::from_static(&[0x10, 0x01])
        ));
        assert!(!is_keyframe_start(
            "video/VP8",
            &Bytes::from_static(&[0x00, 0x00])
        ));
        assert!(!is_keyframe_start(
            "audio/opus",
            &Bytes::from_static(&[0x10, 0x00])
        ));
    }

    #[test]
    fn the_svc_target_is_the_highest_layer_that_fits() {
        let layer = |sid: u8, kbps: &[u64]| SpatialLayer {
            rtp_stream_index: 0,
            spatial_id: sid,
            target_bitrate_kbps_per_temporal_layer: kbps.to_vec(),
            ..Default::default()
        };
        let vla = VideoLayersAllocation {
            rtp_stream_index: 0,
            resolution_and_frame_rate_is_valid: false,
            active_spatial_layers: vec![layer(0, &[50, 80, 100]), layer(1, &[200, 300, 400])],
        };
        assert_eq!(svc_target(Some(&vla), Some(1_000_000.0), 0.9), Some((1, 2)));
        assert_eq!(svc_target(Some(&vla), Some(340_000.0), 0.9), Some((1, 1)));
        assert_eq!(svc_target(Some(&vla), Some(120_000.0), 0.9), Some((0, 2)));
        assert_eq!(svc_target(Some(&vla), Some(10_000.0), 0.9), Some((0, 0)));
        assert_eq!(svc_target(None, Some(1.0), 0.9), None);
        assert_eq!(svc_target(Some(&vla), None, 0.9), None);
    }

    fn vp8_codec() -> RTCRtpCodec {
        RTCRtpCodec {
            mime_type: "video/VP8".to_owned(),
            clock_rate: 90_000,
            ..Default::default()
        }
    }

    fn test_subscriber(target_rid: Option<&str>) -> Subscriber {
        let mut layers = SubscriberLayers::default();
        if let Some(rid) = target_rid {
            layers.set_manual(Some(rid.to_owned()));
            layers.update(
                Instant::now(),
                &[
                    Layer {
                        rid: "q".to_owned(),
                        bitrate_bps: 150_000.0,
                    },
                    Layer {
                        rid: "h".to_owned(),
                        bitrate_bps: 500_000.0,
                    },
                ],
                Some(1_000_000.0),
                &LayerPolicy::default(),
            );
        }
        Subscriber {
            video: Some(Leg::new(RTCRtpSenderId::from(0), 0xBEEF, vp8_codec())),
            audio: None,
            layers,
            svc: None,
            manual_svc: None,
            pacer_paused: false,
        }
    }

    fn test_video_packet(ssrc: u32, seq: u16, ts: u32, keyframe: bool) -> rtp::Packet {
        let payload = if keyframe {
            Bytes::from_static(&[0x10, 0x00, 0xAA, 0xBB])
        } else {
            Bytes::from_static(&[0x10, 0x01, 0xCC, 0xDD])
        };
        rtp::Packet {
            header: rtp::header::Header {
                ssrc,
                sequence_number: seq,
                timestamp: ts,
                ..Default::default()
            },
            payload,
        }
    }

    #[test]
    fn sfu_config_low_latency_defaults_match_chrome_gcc_and_safari_sdp() {
        let local: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let cfg = SfuConfig::new(local);
        let sfu = Sfu::new(cfg);
        assert_eq!(sfu.mdns_mode(), MulticastDnsMode::Disabled);
        assert_eq!(
            sfu.pacer_queue_time_limit(),
            Some(Duration::from_millis(400))
        );
        let opts = sfu.interceptor_options();
        assert_eq!(opts.gcc_delay_estimator, DelayEstimator::Trendline);
        assert_eq!(
            opts.gcc_loss_based_estimator,
            LossBasedEstimator::LossBasedBweV2
        );
        assert!(opts.gcc_one_decrease_per_round_trip);
        assert!(opts.recovery_probing);
        assert_eq!(opts.pacer_queue_overflow, PacerQueueOverflow::Drop);
        // Safari SDP compatibility: do not force RED/ULPFEC or FlexFEC by default.
        assert!(!opts.video_red_ulpfec);
        assert!(!opts.video_flexfec);

        // Building a server PC with these defaults must succeed cleanly.
        let _pc = sfu.new_pc(Instant::now()).expect("new_pc builds");
    }

    #[test]
    fn decision_drop_exits_early_without_forwarding() {
        let t0 = Instant::now();
        let dd_reader = DependencyDescriptorReader::new();
        let mut sub = test_subscriber(Some("h"));

        // Non-keyframe on target layer "h" before first keyframe -> Decision::Drop.
        let drop_delta = test_video_packet(200, 1, 3000, false);
        assert!(
            sub.prepare_video_packet("s1", t0, "h", false, &drop_delta, None, &dd_reader)
                .is_none()
        );
        assert_eq!(sub.video.as_ref().unwrap().rewriter.source(), None);
        assert_eq!(sub.layers.current(), None);

        // Keyframe on non-target layer "q" -> Decision::Drop.
        let drop_other_layer = test_video_packet(100, 1, 3000, true);
        assert!(
            sub.prepare_video_packet("s1", t0, "q", true, &drop_other_layer, None, &dd_reader)
                .is_none()
        );
        assert_eq!(sub.video.as_ref().unwrap().rewriter.source(), None);

        // Keyframe on target layer "h" -> Decision::Switch and forwards.
        let key_h = test_video_packet(200, 2, 6000, true);
        let forwarded = sub
            .prepare_video_packet("s1", t0, "h", true, &key_h, None, &dd_reader)
            .expect("keyframe on target switches and forwards");
        assert_eq!(forwarded.header.sequence_number, 2);
        assert_eq!(sub.layers.current(), Some("h"));
        assert_eq!(sub.video.as_ref().unwrap().rewriter.source(), Some(200));

        // Subsequent packet on non-current layer "q" -> Decision::Drop, rewriter unchanged.
        let drop_q = test_video_packet(100, 2, 6000, false);
        assert!(
            sub.prepare_video_packet("s1", t0, "q", false, &drop_q, None, &dd_reader)
                .is_none()
        );
        assert_eq!(
            sub.video.as_ref().unwrap().rewriter.last_sequence_number(),
            Some(2)
        );
    }

    #[test]
    fn pacer_pause_halts_video_and_requests_recovery_pli_on_resume() {
        let t0 = Instant::now();
        let local: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let mut sfu = Sfu::new(SfuConfig::new(local));
        let dd_reader = DependencyDescriptorReader::new();

        // Install a real publisher PC with a video receiver so request_keyframe can emit PLIs.
        let mut pub_pc = sfu.new_pc(t0).unwrap();
        let pub_rx = pub_pc
            .add_transceiver_from_kind(
                RtpCodecKind::Video,
                Some(rtci::rtp_transceiver::RTCRtpTransceiverInit::recvonly()),
            )
            .unwrap();
        let pub_receiver_id = rtci::rtp_transceiver::RTCRtpReceiverId::from(pub_rx);
        let pub_id = "p1".to_owned();
        sfu.peers.insert(
            pub_id.clone(),
            Peer {
                pc: pub_pc,
                role: Role::Publisher,
                remote_ufrag: "u".into(),
                remote_pwd: "p".into(),
                etag: EntityTag::new("p1-1").unwrap(),
            },
        );
        let mut publisher = Publisher::new(pub_id.clone());
        publisher.video = Some(Media {
            receiver: pub_receiver_id,
            codec: vp8_codec(),
        });
        publisher.rid_ssrc.insert("h".to_owned(), 200);
        publisher.rates.record(t0, "h", 50_000);
        sfu.publisher = Some(publisher);

        let mut sub = test_subscriber(Some("h"));
        // Establish active video forwarding on layer "h".
        let key = test_video_packet(200, 10, 9000, true);
        assert!(
            sub.prepare_video_packet("s1", t0, "h", true, &key, None, &dd_reader)
                .is_some()
        );
        sfu.subscribers.insert("s1".to_owned(), sub);

        // GCC / pacer signals 0 bps (PacerPause): video forwarding pauses immediately.
        sfu.apply_subscriber_pacer_estimate(t0, "s1", Some(0.0));
        assert_eq!(sfu.subscriber_pacer_paused("s1"), Some(true));

        let delta = test_video_packet(200, 11, 12000, false);
        assert!(
            sfu.subscribers
                .get_mut("s1")
                .unwrap()
                .prepare_video_packet("s1", t0, "h", false, &delta, None, &dd_reader)
                .is_none(),
            "video packets must be dropped while pacer_paused"
        );
        assert!(
            sfu.publisher.as_ref().unwrap().last_pli.is_empty(),
            "pausing must not send a PLI"
        );

        // BWE recovers (> 0 bps): subscriber unpauses, resets to await a keyframe, and
        // requests a recovery PLI to the publisher.
        let t1 = t0 + Duration::from_millis(100);
        sfu.apply_subscriber_pacer_estimate(t1, "s1", Some(800_000.0));
        assert_eq!(sfu.subscriber_pacer_paused("s1"), Some(false));
        assert_eq!(
            sfu.publisher.as_ref().unwrap().last_pli.get(&200),
            Some(&t1),
            "resuming from PacerPause must send a recovery PLI for the target layer SSRC"
        );
        assert_eq!(
            sfu.subscriber_layers("s1"),
            Some((None, Some("h".to_owned()))),
            "after resume, current is reset until recovery keyframe arrives"
        );

        // Delta frame before recovery keyframe is dropped; recovery keyframe resumes smoothly.
        let pre_key_delta = test_video_packet(200, 12, 15000, false);
        assert!(
            sfu.subscribers
                .get_mut("s1")
                .unwrap()
                .prepare_video_packet("s1", t1, "h", false, &pre_key_delta, None, &dd_reader)
                .is_none()
        );
        let recovery_key = test_video_packet(200, 13, 18000, true);
        let resumed = sfu
            .subscribers
            .get_mut("s1")
            .unwrap()
            .prepare_video_packet("s1", t1, "h", true, &recovery_key, None, &dd_reader)
            .expect("recovery keyframe resumes video forwarding");
        // Sequence number continues monotonically from last sent packet (10 -> 11).
        assert_eq!(resumed.header.sequence_number, 11);
    }

    #[test]
    fn on_pacer_discard_triggers_rate_limited_recovery_pli() {
        let t0 = Instant::now();
        let local: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let mut cfg = SfuConfig::new(local);
        cfg.policy.keyframe_interval = Duration::from_millis(500);
        let mut sfu = Sfu::new(cfg);

        let mut pub_pc = sfu.new_pc(t0).unwrap();
        let pub_rx = pub_pc
            .add_transceiver_from_kind(
                RtpCodecKind::Video,
                Some(rtci::rtp_transceiver::RTCRtpTransceiverInit::recvonly()),
            )
            .unwrap();
        let pub_receiver_id = rtci::rtp_transceiver::RTCRtpReceiverId::from(pub_rx);
        sfu.peers.insert(
            "p1".to_owned(),
            Peer {
                pc: pub_pc,
                role: Role::Publisher,
                remote_ufrag: "u".into(),
                remote_pwd: "p".into(),
                etag: EntityTag::new("p1-1").unwrap(),
            },
        );
        let mut publisher = Publisher::new("p1".to_owned());
        publisher.video = Some(Media {
            receiver: pub_receiver_id,
            codec: vp8_codec(),
        });
        publisher.rid_ssrc.insert("h".to_owned(), 777);
        sfu.publisher = Some(publisher);

        let mut sub = test_subscriber(Some("h"));
        let _ = sub.layers.on_packet("h", true);
        sfu.subscribers.insert("s1".to_owned(), sub);

        let discard_event = RTCPeerConnectionEvent::OnPacerDiscard {
            sender: RTCRtpSenderId::from(0),
            rid: None,
            frames: 2,
            packets: 6,
            octets: 6000,
            target_bitrate: 250_000.0,
        };
        let mut keyframes = Vec::new();
        let mut closed = Vec::new();
        Sfu::handle_subscriber_event(
            "s1",
            discard_event,
            sfu.subscribers.get("s1"),
            &mut keyframes,
            &mut closed,
        );
        assert_eq!(keyframes, vec!["h".to_owned()]);
        assert!(closed.is_empty());

        let ssrc = *sfu
            .publisher
            .as_ref()
            .unwrap()
            .rid_ssrc
            .get(&keyframes[0])
            .unwrap();
        assert!(
            sfu.request_keyframe(t0, ssrc),
            "first OnPacerDiscard must emit a recovery PLI"
        );
        assert!(
            !sfu.request_keyframe(t0 + Duration::from_millis(200), ssrc),
            "repeat OnPacerDiscard inside keyframe_interval must be rate-limited"
        );
        assert!(
            sfu.request_keyframe(t0 + Duration::from_millis(500), ssrc),
            "OnPacerDiscard after keyframe_interval may emit another recovery PLI"
        );
    }

    #[test]
    fn poll_transmit_ready_queue_is_round_robin_and_linear_not_quadratic() {
        const N: usize = 100;
        let mut ready = ReadyPeers::default();
        let mut peer_packets: HashMap<String, VecDeque<usize>> = HashMap::new();
        for i in 0..N {
            let id = format!("s{i}");
            ready.mark_ready(&id);
            // Duplicate mark_ready must be deduplicated.
            ready.mark_ready(&id);
            let mut q = VecDeque::new();
            q.push_back(i);
            peer_packets.insert(id, q);
        }

        // Simulate poll_transmit draining all N peers (1 packet each) and count poll attempts.
        let mut poll_checks = 0usize;
        let mut drained = Vec::new();
        loop {
            let mut sent = None;
            while let Some(id) = ready.pop_next() {
                poll_checks += 1;
                if let Some(pkt) = peer_packets.get_mut(&id).and_then(VecDeque::pop_front) {
                    ready.requeue(id);
                    sent = Some(pkt);
                    break;
                }
            }
            match sent {
                Some(pkt) => drained.push(pkt),
                None => break,
            }
        }
        assert_eq!(drained, (0..N).collect::<Vec<_>>());
        // Exactly 2*N checks (1 hit + 1 empty check per peer), O(N) vs N*(N+1)/2 = 5050.
        assert_eq!(poll_checks, 2 * N);
        // Idle poll takes 0 checks (O(1)).
        assert_eq!(ready.pop_next(), None);

        // Multi-packet peers interleave in round-robin order, and removed peers are skipped.
        let mut multi = ReadyPeers::default();
        let mut multi_pkts: HashMap<String, VecDeque<&str>> = HashMap::from([
            ("a".into(), VecDeque::from(["a1", "a2"])),
            ("b".into(), VecDeque::from(["b1", "b2"])),
            ("removed".into(), VecDeque::from(["x1"])),
        ]);
        multi.mark_ready("a");
        multi.mark_ready("removed");
        multi.mark_ready("b");
        multi.remove("removed");

        let mut order = Vec::new();
        while let Some(id) = multi.pop_next() {
            if let Some(pkt) = multi_pkts.get_mut(&id).and_then(VecDeque::pop_front) {
                order.push(pkt);
                multi.requeue(id);
            }
        }
        assert_eq!(order, vec!["a1", "b1", "a2", "b2"]);
    }
}
