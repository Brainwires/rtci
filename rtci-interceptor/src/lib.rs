//! RTC Interceptor - Sans-IO interceptor framework for RTP/RTCP processing.
//!
//! This crate provides a composable interceptor framework built on top of the
//! [`sansio::Protocol`] trait. Interceptors can process, modify, or generate
//! RTP/RTCP packets as they flow through the pipeline.
//!
//! # Available Interceptors
//!
//! ## RTCP
//!
//! | Interceptor | Description |
//! |-------------|-------------|
//! | [`RtcpSessionInterceptor`] | The endpoint's RTCP session: one CNAME and reporting identity, SR / RR / SDES / BYE, the timing of RFC 3550 6.3 and RFC 4585 3.5, every outbound RTCP packet in a compound packet (RFC 8108, RFC 5506) |
//! | [`SenderReportInterceptor`] | Sender Reports (SR) for local streams on a fixed timer, for a chain built without the session |
//! | [`ReceiverReportInterceptor`] | Receiver Reports (RR) on a fixed timer, for a chain built without the session |
//! | [`KeyFrameRequestInterceptor`] | Delivers inbound PLI and FIR (each FIR command once; optionally at most one per media SSRC within a minimum interval) to the application |
//!
//! ## NACK (Negative Acknowledgement)
//!
//! | Interceptor | Description |
//! |-------------|-------------|
//! | [`NackGeneratorInterceptor`] | Detects missing RTP packets and generates NACK requests (RFC 4585) |
//! | [`NackResponderInterceptor`] | Buffers sent packets and retransmits on NACK, with optional RTX support (RFC 4588) |
//!
//! ## TWCC (Transport Wide Congestion Control)
//!
//! | Interceptor | Description |
//! |-------------|-------------|
//! | [`TwccSenderInterceptor`] | Adds transport-wide sequence numbers to outgoing RTP packets |
//! | [`TwccReceiverInterceptor`] | Tracks incoming packets and generates TransportLayerCC feedback |
//!
//! ## Congestion control
//!
//! | Interceptor | Description |
//! |-------------|-------------|
//! | [`PacerInterceptor`] | Releases outgoing packets at a target rate rather than in bursts |
//! | [`Rfc8888Interceptor`] | Reports per-packet arrival times back to the sender (RFC 8888) |
//!
//! ## Utility
//!
//! | Interceptor | Description |
//! |-------------|-------------|
//! | [`NoopInterceptor`] | Ends the inbound RTCP path; the last interceptor in a chain |
//!
//! # Design
//!
//! A chain is a flat list of interceptors, each a visitor ([`Interceptor`]). A packet is boxed
//! once when it enters the chain ([`PacketBox`]), and each interceptor interested in it is
//! handed a `&mut` borrow of it ([`Pass`]). Each one can:
//! - read or change a packet passing through, take it to hold it, or discard it
//! - emit packets it made or was holding, which carry on from its place in the chain
//! - act on timeouts, for periodic work like report generation
//! - track stream statistics and state
//!
//! A packet carries [`PacketMeta`], which says what happened to it on the way. No interceptor
//! holds a reference to another; [`Registry`] assembles the list and the [`Chain`] it builds
//! walks it. [`Registry::build`] appends [`NoopInterceptor`] last, so inbound RTCP stops before
//! the application — control traffic the interceptors act on is not media the caller asked for.
//! An interceptor that wants a particular packet delivered anyway sets
//! [`PacketFlags::DELIVER_TO_APPLICATION`] on it.
//!
//! # Direction
//!
//! A chain is a flat list ordered by **distance from the wire**: the first interceptor is closest to the
//! network, the last closest to the application. Direction is a property of the walk, not of the
//! structure:
//!
//! ```text
//! read   (network → application)   forward:  first → … → last
//! write  (application → network)   reverse:  last  → … → first
//! ```
//!
//! What an interceptor emits starts at its own place in the list, so **what an interceptor emits
//! is seen by every interceptor still ahead of it in the walk**. A retransmission emitted
//! mid-chain still gets paced, numbered and recorded, because there is no way out of the chain
//! except through the interceptors that follow.
//!
//! One list serves both directions, so "closest to the wire" means one thing rather than opposite
//! things per direction — which is why the send history and the FEC decoder sit next to each
//! other, one being the last thing on the way out and the other the first on the way in.
//!
//! # Quick Start
//!
//! ```
//! use rtci_interceptor::{
//!     NackGeneratorBuilder, NackResponderBuilder, ReceiverReportBuilder,
//!     Registry, SenderReportBuilder, Slot, TwccReceiverBuilder, TwccSenderBuilder,
//! };
//! use std::time::Duration;
//!
//! // The slot decides the position, not the order of these calls; they are listed
//! // wire-to-application here only because that reads the way the chain runs — forwards on the
//! // read path, and in reverse on the write path.
//! let chain = Registry::new()
//!     .with(Slot::TwccSender, TwccSenderBuilder::new().build())
//!     .with(Slot::NackResponder, NackResponderBuilder::new().build())
//!     .with(Slot::NackGenerator, NackGeneratorBuilder::new().build())
//!     .with(Slot::TwccReceiver, TwccReceiverBuilder::new().build())
//!     .with(Slot::ReceiverReport, ReceiverReportBuilder::new().build())
//!     .with(Slot::SenderReport, SenderReportBuilder::new().with_interval(Duration::from_secs(1)).build())
//!     .build();
//!
//! // `build` appends [`NoopInterceptor`] last, so inbound RTCP — control traffic the interceptors
//! // above act on — stops there rather than arriving mixed in with the application's media. To
//! // receive some of it, add an interceptor that marks those packets `DeliverToApplication`.
//! # let _ = chain;
//! ```
//!
//! # One chain type
//!
//! [`Registry::build`] returns a single concrete type whatever it was built from, so a struct can
//! hold one without a type parameter and two connections with different chains share a collection:
//!
//! ```
//! use rtci_interceptor::{Slot, NackGeneratorBuilder, Registry, SenderReportBuilder};
//!
//! # let nack_enabled = true; // e.g. from configuration, negotiated SDP, …
//! let chain = if nack_enabled {
//!     Registry::new().with(Slot::NackGenerator, NackGeneratorBuilder::new().build()).build()
//! } else {
//!     Registry::new().with(Slot::SenderReport, SenderReportBuilder::new().build()).build()
//! };
//! ```
//!
//! The cost is one virtual call per interceptor per packet, which is nothing beside SRTP.
//!
//! # Stream Binding
//!
//! Before interceptors can process packets for a stream, the stream must be bound:
//!
//! ```
//! use rtci_interceptor::{RTCPFeedback, RTPHeaderExtension, Registry, StreamInfo};
//!
//! let mut chain = Registry::new().build();
//!
//! // Create stream info with NACK and TWCC support
//! let stream_info = StreamInfo {
//!     ssrc: 0x12345678,
//!     clock_rate: 90000,
//!     mime_type: "video/VP8".to_string(),
//!     payload_type: 96,
//!     rtcp_feedback: vec![RTCPFeedback {
//!         typ: "nack".to_string(),
//!         parameter: String::new(),
//!     }],
//!     rtp_header_extensions: vec![RTPHeaderExtension {
//!         uri: "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01".to_string(),
//!         id: 5,
//!     }],
//!     ..Default::default()
//! };
//!
//! // Bind for outgoing streams (sender side)
//! chain.bind_local_stream(&stream_info);
//!
//! // Bind for incoming streams (receiver side)
//! chain.bind_remote_stream(&stream_info);
//! ```
//!
//! # Writing your own
//!
//! Implement [`Interceptor`], whose methods all have defaults, then add it wherever it belongs in
//! the list. A packet you do nothing with goes on:
//!
//! ```
//! use rtci_interceptor::{Context, Interceptor, Interest, Pass, Registry, RtpPacket, Slot};
//!
//! /// Counts packets on their way out.
//! #[derive(Default)]
//! struct Counter {
//!     sent: u64,
//! }
//!
//! impl Interceptor for Counter {
//!     fn interest(&self) -> Interest {
//!         Interest::WRITE_RTP
//!     }
//!     fn write_rtp(&mut self, _packet: Pass<'_, RtpPacket>, _cx: &mut Context<'_>) {
//!         self.sent += 1;
//!     }
//! }
//!
//! let chain = Registry::new().with(Slot::NackGenerator, Counter::default()).build();
//! # let _ = chain;
//! ```
//!
//! [`Pass::take`] a packet to delay it, and hand it on later with the [`Context`]'s `emit_*`
//! methods — from [`handle_timeout`](Interceptor::handle_timeout), say; [`Pass::discard`] it to
//! drop it. What you emit continues through every interceptor ahead of yours.
//!
//! An interceptor written for 0.6 (a `sansio::Protocol` over [`TaggedPacket`]) goes in a chain
//! wrapped in `compat::Legacy`, behind the `compat-0_6` feature; see `docs/migrating-0.7.md`.

#![warn(rust_2018_idioms)]
#![warn(missing_docs)]
#![forbid(unsafe_code)]
#![allow(dead_code)]

/// Queues `item` on an interceptor's queue. An empty queue's first place is made alone: the
/// chain hands an interceptor one packet at a time, and a queue growing from nothing takes four
/// places (about 900 bytes of packets), which every queue a control message passed through
/// would then keep for the life of the connection. A queue that holds more grows as before.
pub(crate) fn enqueue<T>(queue: &mut std::collections::VecDeque<T>, item: T) {
    if queue.capacity() == 0 {
        queue.reserve_exact(1);
    }
    queue.push_back(item);
}

#[cfg(test)]
pub(crate) mod belt;
pub(crate) mod chain;
pub(crate) mod control;
pub(crate) mod legacy;
pub(crate) mod noop;
pub(crate) mod pass_through;
pub(crate) mod registry;
pub(crate) mod stage;

pub(crate) mod adaptive_jitter_buffer;
pub(crate) mod audio_red;
pub(crate) mod cc;
pub(crate) mod circuit_breaker;
pub(crate) mod fec_layer;
pub(crate) mod fec_sent;
pub(crate) mod fec_session;
pub(crate) mod first_transmission;
pub(crate) mod flexfec;
pub(crate) mod gcc;
pub(crate) mod intervalpli;
pub(crate) mod jitterbuffer;
pub(crate) mod keyframe;
pub(crate) mod nack;
pub(crate) mod never_sent;
pub(crate) mod ntp_timestamp;
pub(crate) mod pacing;
pub(crate) mod packet;
pub(crate) mod pause_resume;
pub(crate) mod report;
pub(crate) mod rfc8888;
pub(crate) mod rtcp_session;
pub(crate) mod rtp_session;
pub(crate) mod rtpfb;
pub(crate) mod stream_info;
pub(crate) mod tst;
pub(crate) mod twcc;
pub(crate) mod ulpfec;
pub(crate) mod wire_image;
pub(crate) mod xr;

// Fork additions kept over upstream (see FORK.md): the TWCC-driven GCC interceptor with its
// shared bitrate handle, and the adaptive (RFC 3550 jitter + playout-delay extension) jitter buffer.
pub use adaptive_jitter_buffer::{
    JitterBufferBuilder as AdaptiveJitterBufferBuilder, JitterBufferControl,
    JitterBufferInterceptor as AdaptiveJitterBufferInterceptor,
};
pub use audio_red::{
    AudioRedundancy, RED_AUDIO_DEFAULT_MAX_PAYLOAD_SIZE, RED_AUDIO_DEFAULT_REDUNDANCY,
    RED_AUDIO_LOSS_ON, RedAudioBuilder, RedAudioInterceptor, RedundantEncoding,
};
pub use cc::estimator::{BandwidthEstimator, ConstantBitrate, EstimatorStats, FlowCodepoints};
pub use cc::fec_rate::{
    FEC_DEFAULT_LATENCY_BUDGET, FecRate, LossPattern as FecLossPattern, MIN_LOSS as FEC_MIN_LOSS,
};
pub use cc::feedback::{CongestionFeedbackFormat, negotiated_congestion_feedback};
pub use cc::feedback_cadence::{
    CongestionFeedbackCadence, PER_FRAME_INTERVAL, PER_FRAME_MAX_INTERVAL,
    STABLE_JITTER as STABLE_FEEDBACK_JITTER, STABLE_MAX_INTERVAL as STABLE_FEEDBACK_MAX_INTERVAL,
    STABLE_QUEUE as STABLE_FEEDBACK_QUEUE, STABLE_REPORTS as STABLE_FEEDBACK_REPORTS,
    STABLE_STRETCH as STABLE_FEEDBACK_STRETCH,
};
pub use cc::interceptor::{
    CongestionControlBuilder, CongestionControlHandle, CongestionControlInterceptor,
    DEFAULT_PRUNE_HORIZON as CONGESTION_CONTROL_DEFAULT_PRUNE_HORIZON, REMB_TIMEOUT, SendEstimate,
};
pub use cc::probe::{
    AfterDropProbe, PROBE_AFTER_DROP_TIMEOUT, PROBE_APPLICATION_LIMITED_INTERVAL,
    PROBE_DROP_MEMORY, PROBE_MAX_OCTETS, PROBE_MIN_DURATION, PROBE_MIN_PACKETS,
    PROBE_RECOVERY_INTERVAL, PROBE_RESULT_TIMEOUT, ProbeController, ProbeFill, ProbeRequest,
    burst_estimate, probe_estimate,
};
pub use cc::tmmbr::{TMMBR_OWNER_TIMEOUT, TmmbEntry};
pub use cc::tmmbr_request::{TMMBR_REPEAT_INTERVAL, TmmbrControl};
pub use chain::{Chain, ChainOut};
pub use circuit_breaker::{
    CircuitBreakerBuilder, CircuitBreakerHandle, CircuitBreakerInterceptor, CircuitBreakerNotice,
    CircuitBreakerReason, CircuitBreakerState,
    DEFAULT_NON_REPORTING_THRESHOLD as CIRCUIT_BREAKER_NON_REPORTING_THRESHOLD,
    DEFAULT_RTCP_INTERVAL as CIRCUIT_BREAKER_RTCP_INTERVAL, MediaUsability,
    PacketSize as CircuitBreakerPacketSize,
};
pub use control::{ChainEvent, Control, ControlMsg, Leg, SessionId};
pub use fec_sent::FecSent;
pub use fec_session::FecSessionSsrcMap;
pub use flexfec::bit_array::BitArray;
pub use flexfec::coverage::{MAX_FEC_PACKETS, MAX_MEDIA_PACKETS, ProtectionCoverage};
pub use flexfec::draft03::decoder::{FlexFec03Decoder, ParseError as FlexFecParseError};
pub use flexfec::draft03::encoder::FlexFec03Encoder;
pub use flexfec::draft03::encoder::{
    DRAFT03_MAX_MEDIA_PACKETS as FLEXFEC03_MAX_MEDIA_PACKETS,
    DRAFT03_MAX_REPAIR_PACKET_SIZE as FLEXFEC03_MAX_REPAIR_PACKET_SIZE,
};
pub use flexfec::draft03::receiver::{FlexFec03ReceiveBuilder, FlexFec03ReceiveInterceptor};
pub use flexfec::draft03::sender::{
    DEFAULT_NUM_FEC_PACKETS, DEFAULT_NUM_MEDIA_PACKETS, FlexFec03SendBuilder,
    FlexFec03SendInterceptor,
};
pub use flexfec::rfc8627::decoder::{
    FLEXFEC_DEFAULT_REPAIR_WINDOW, FlexFecDecoder, FlexFecDecoderConfig, FlexFecDecoderStats,
};
pub use flexfec::rfc8627::encoder::{
    FlexFecEncodeError, FlexFecEncoder, FlexFecLayout, FlexFecProtection,
};
pub use flexfec::rfc8627::header::{
    FLEXFEC_MAX_MASK_BITS, FLEXFEC_MAX_PROTECTED_SSRCS, FLEXFEC_RECOVERY_SIZE, FlexFecBlock,
    FlexFecHeader, FlexFecHeaderError, FlexFecProtected,
};
pub use flexfec::rfc8627::params::FlexFecParameters;
pub use flexfec::rfc8627::receiver::{
    FLEXFEC_MAX_REPAIR_WINDOW, FlexFecReceiveBuilder, FlexFecReceiveInterceptor,
};
pub use flexfec::rfc8627::sender::{
    FLEXFEC_DEFAULT_PROTECTION, FlexFecSendBuilder, FlexFecSendInterceptor,
};
pub use gcc::arrival_group::{
    ArrivalGroup, ArrivalGroupAccumulator, DEFAULT_BURST_INTERVAL as GCC_DEFAULT_BURST_INTERVAL,
    InterGroupDelay,
};
pub use gcc::estimator::{
    APPLICATION_LIMITED_SHARE as GCC_APPLICATION_LIMITED_SHARE,
    DEFAULT_INITIAL_BITRATE as GCC_INITIAL_BITRATE, DEFAULT_MAX_BITRATE as GCC_MAX_BITRATE,
    DEFAULT_MIN_BITRATE as GCC_MIN_BITRATE, Gcc,
};
pub use gcc::kalman::Kalman;
pub use gcc::loss::{
    DEFAULT_HIGH_LOSS as GCC_HIGH_LOSS, DEFAULT_LOSS_INTERVAL as GCC_LOSS_INTERVAL,
    DEFAULT_LOW_LOSS as GCC_LOW_LOSS, LossController,
};
pub use gcc::loss_based_v2::{
    LossBasedBweV2, LossBasedBweV2Config, LossBasedEstimator, LossBasedState,
};
pub use gcc::overuse::{DEFAULT_OVERUSE_TIME as GCC_DEFAULT_OVERUSE_TIME, OveruseDetector, Usage};
pub use gcc::queue_limit::{
    QUEUE_AT_LIMIT_MIN_DELAY, QUEUE_AT_LIMIT_SHARE, QUEUE_BASE_WINDOW, QUEUE_HIGH_WINDOW,
    QueueLimitDetector,
};
pub use gcc::rate_calc::{DEFAULT_WINDOW as GCC_RATE_WINDOW, RateCalculator};
pub use gcc::rate_control::{
    DEFAULT_DECREASE_FACTOR as GCC_DECREASE_FACTOR, DEFAULT_INCREASE_FACTOR as GCC_INCREASE_FACTOR,
    DEFAULT_RATE_CONTROL_INTERVAL as GCC_RATE_CONTROL_INTERVAL, RateController, ReceivedRateBound,
};
pub use gcc::remb::{
    ABS_SEND_TIME_SLOT, ABS_SEND_TIME_URI, AbsSendTimeInterceptor, GOOG_REMB,
    REMB_DECREASE_TRIGGER, REMB_GENERATOR_SLOT, REMB_INITIALIZATION_TIME, REMB_MAX_INTERVAL,
    REMB_UPDATE_INTERVAL, RembGeneratorBuilder, RembGeneratorInterceptor,
};
pub use gcc::slope::{DelayTrend, SlopeEstimator};
pub use gcc::state::RateControlState;
pub use gcc::threshold::{
    AdaptiveThreshold, DEFAULT_INITIAL_MS as GCC_THRESHOLD_INITIAL_MS, ThresholdTimeBase,
};
pub use gcc::twcc_gcc::{GccHandle, GccInterceptor, GccInterceptorBuilder, GccShared};
/// Derive macros for nested (`#[next]`-field) interceptors.
pub use interceptor_derive::{Interceptor, interceptor};
pub use intervalpli::generator::{
    DEFAULT_INTERVAL as INTERVAL_PLI_DEFAULT_INTERVAL, IntervalPliInterceptor,
};
pub use jitterbuffer::buffer::{
    JitterBuffer, JitterBufferStats, Rejected, State as JitterBufferState,
};
pub use jitterbuffer::discards::JitterBufferDiscards;
pub use jitterbuffer::receiver::{
    DEFAULT_CAPACITY as JITTER_BUFFER_DEFAULT_CAPACITY,
    DEFAULT_DEPTH as JITTER_BUFFER_DEFAULT_DEPTH, JitterBufferBuilder, JitterBufferInterceptor,
};
pub use keyframe::{FirCommands, KeyFrameRequestInterceptor, LocalKeyFrameRequest};
pub use nack::NackControl;
pub use nack::generator::{
    DEFAULT_INTERVAL as NACK_DEFAULT_INTERVAL,
    DEFAULT_REPEAT_INTERVAL as NACK_DEFAULT_REPEAT_INTERVAL,
    DEFAULT_ROUND_TRIP_TIME as NACK_DEFAULT_ROUND_TRIP_TIME, NackGeneratorBuilder,
    NackGeneratorInterceptor,
    SUGGESTED_MAX_NACKS_PER_PACKET as NACK_SUGGESTED_MAX_NACKS_PER_PACKET,
    SUGGESTED_MAX_PACKET_AGE as NACK_SUGGESTED_MAX_PACKET_AGE,
};
pub use nack::responder::{
    MAX_REPAIR_AGE as NACK_MAX_REPAIR_AGE, MAX_RETRANSMISSION_RESERVE, MinimumTarget,
    NackResponderBuilder, NackResponderInterceptor, PENDING_REQUEST_LIFETIME, PROBE_PADDING_OCTETS,
    REPAIR_BACKLOG_BOUND as NACK_REPAIR_BACKLOG_BOUND, RETRANSMISSION_RATE_WINDOW,
    RetransmissionRateLimit, RetransmissionReserve,
};
pub use noop::NoopInterceptor;
pub use ntp_timestamp::{
    NTP_TIMESTAMP_INITIAL_WINDOW, NTP_TIMESTAMP_INTERVAL, NTP_TIMESTAMP_SLOT, NtpTimestampBuilder,
    NtpTimestampInterceptor,
};
pub use pacing::pacer::{
    BURST_TIME as PACER_BURST_TIME, MIN_BURST_BITS as PACER_MIN_BURST_BITS, Pacer,
};
pub use pacing::sender::{
    Backlog as PacerBacklog, DEFAULT_BITRATE as PACER_DEFAULT_BITRATE,
    DEFAULT_QUEUE_LIMIT as PACER_DEFAULT_QUEUE_LIMIT,
    DEFAULT_QUEUE_TIME_LIMIT as PACER_DEFAULT_QUEUE_TIME_LIMIT, PacerBuilder, PacerDiscard,
    PacerFlush, PacerInterceptor, PacerPause, PacerPriorities, QueueOverflow as PacerQueueOverflow,
    RetransmissionsLeft, StreamsNotSending,
};
pub use packet::{
    AttributedPacket, Extra, Extras, Packet, PacketFlags, PacketMeta, Retransmitted, TaggedPacket,
    TargetBitrateChanged,
};
pub use pass_through::PassThroughInterceptor;
pub use pause_resume::{
    PAUSE_DEFAULT_REPORT_INTERVAL, PAUSE_DEFAULT_ROUND_TRIP_TIME, PAUSE_MEDIA_BOUNDARY_MAX_WAIT,
    PAUSED_REPETITIONS, PauseCapability, PauseResumeBuilder, PauseResumeControl, PauseResumeHandle,
    PauseResumeInterceptor, PauseState, RTCP_FB_CCM_PAUSE, RemotePauseState, pause_config_answer,
};
pub use registry::{Registry, Slot};
pub use report::receiver::{RTCP_FB_RRTR, ReceiverReportBuilder, ReceiverReportInterceptor};
pub use report::sender::{SenderReportBuilder, SenderReportInterceptor};
pub use rfc8888::ecn::{
    CONFIRMATIONS as ECN_CONFIRMATIONS, DEFAULT_RETRY_AFTER as ECN_DEFAULT_RETRY_AFTER, EcnFailure,
    EcnInitiation, EcnMarking, EcnState, EcnValidation, EctPreference,
    PROBE_INTERVAL as ECN_PROBE_INTERVAL, PROBE_SPACING as ECN_PROBE_SPACING,
};
pub use rfc8888::recorder::CcFeedbackRecorder;
pub use rfc8888::sender::{
    DEFAULT_INTERVAL as RFC8888_DEFAULT_INTERVAL,
    DEFAULT_MAX_REPORT_SIZE as RFC8888_DEFAULT_MAX_REPORT_SIZE, Rfc8888Builder, Rfc8888Interceptor,
};
pub use rtcp_session::identity::{RtcpRandom, generate_rtcp_cname};
pub use rtcp_session::{
    RTCP_SESSION_DEFAULT_MTU, RTCP_SESSION_DEFAULT_T_RR_INTERVAL, RTCP_SESSION_MIN_BANDWIDTH,
    RTCP_SESSION_NOMINAL_AUDIO_BANDWIDTH, RTCP_SESSION_NOMINAL_VIDEO_BANDWIDTH,
    RepeatInRegularReports, RtcpBandwidth, RtcpBandwidthShare, RtcpProfile, RtcpReportingInterval,
    RtcpSessionBuilder, RtcpSessionControl, RtcpSessionEvent, RtcpSessionInterceptor,
};
pub use rtp_session::{PathChanged, PerRtpSession, RtpSession, RtpSessionAssignment};
pub use rtpfb::acknowledgement::{Acknowledgement, PacketReport, Report};
pub use rtpfb::convert::{FeedbackTimeline, convert_ccfb, convert_twcc};
pub use rtpfb::history::History;
pub use stage::{
    Context, ControlPass, Interceptor, Interest, IntoInterceptor, PacketBox, Pass, RtcpCompound,
    RtpPacket,
};
pub use stream_info::{FecSessionStream, RTCPFeedback, RTPHeaderExtension, StreamInfo};
pub use tst::{TstnResponderBuilder, TstnResponderInterceptor, TstrCommands, VbcmCommands};
pub use twcc::receiver::{TwccReceiverBuilder, TwccReceiverInterceptor};
pub use twcc::sender::{
    RETRANSMISSION_REPORT_HORIZON, ReportedRetransmission, RetransmissionsReported,
    TwccSenderBuilder, TwccSenderInterceptor,
};
pub use ulpfec::decoder::{ULPFEC_MAX_HELD_FEC, ULPFEC_MEDIA_WINDOW};
pub use ulpfec::sender::{
    ULPFEC_DEFAULT_NUM_FEC_PACKETS, ULPFEC_DEFAULT_NUM_MEDIA_PACKETS, ULPFEC_MAX_HELD_FEC_PACKETS,
};
pub use ulpfec::{
    FEC_HEADER_LENGTH as ULPFEC_HEADER_LENGTH, FecSessionPacket,
    LONG_MASK_BITS as ULPFEC_LONG_MASK_BITS, MAX_LEVELS as ULPFEC_MAX_LEVELS,
    ProtectionLevel as UlpfecProtectionLevel, RedFecPayload, RedPlacement,
    SHORT_MASK_BITS as ULPFEC_SHORT_MASK_BITS, UlpfecDecoder, UlpfecDecoderStats, UlpfecEncoder,
    UlpfecError, UlpfecLevel, UlpfecPacket, UlpfecReceiveBuilder, UlpfecReceiveInterceptor,
    UlpfecReceiveStats, UlpfecSendBuilder, UlpfecSendInterceptor, UlpfecStreamPacketizer,
    depacketize_red as depacketize_red_for_ulpfec,
    one_level_only_from_fmtp as ulpfec_one_level_only_from_fmtp,
    validate_scheme as validate_ulpfec_scheme,
};
pub use wire_image::{MAX_HELD_WIRE_IMAGES, WireImageTap, WireImages, wire_image_tap};
pub use xr::{
    CallQuality, DEFAULT_GMIN as XR_DEFAULT_GMIN, DEFAULT_INTERVAL as XR_DEFAULT_INTERVAL,
    DEFAULT_MAX_BLOCK_SIZE as XR_DEFAULT_MAX_BLOCK_SIZE, JitterBufferMetrics, RTCP_FB_NACK_ECN,
    RTCP_FB_XR, RTCP_XR_ECN_SUMMARY, XrReportBuilder, XrReportHandle, XrReportInterceptor,
};

// The built-in interceptors not moved to `Interceptor` yet: `Registry::with` drives each through
// `Legacy`.
legacy::legacy_stage!(
    KeyFrameRequestInterceptor,
    PassThroughInterceptor,
    WireImageTap,
    RedAudioInterceptor,
    NtpTimestampInterceptor,
    TstnResponderInterceptor,
    UlpfecReceiveInterceptor,
    UlpfecSendInterceptor,
    CircuitBreakerInterceptor,
    PauseResumeInterceptor,
    Rfc8888Interceptor,
    TwccReceiverInterceptor,
    TwccSenderInterceptor,
    XrReportInterceptor,
    PacerInterceptor,
    RembGeneratorInterceptor,
    AbsSendTimeInterceptor,
    FlexFecSendInterceptor,
    FlexFecReceiveInterceptor,
    FlexFec03ReceiveInterceptor,
    FlexFec03SendInterceptor,
    RtcpSessionInterceptor,
    NackGeneratorInterceptor,
    NackResponderInterceptor,
    SenderReportInterceptor,
    ReceiverReportInterceptor,
    IntervalPliInterceptor,
    JitterBufferInterceptor,
);

impl<E: BandwidthEstimator + 'static> IntoInterceptor for CongestionControlInterceptor<E>
where
    Self: legacy::LegacyInterceptor,
{
    fn into_interceptor(self) -> Box<dyn Interceptor> {
        Box::new(legacy::Legacy::new(self))
    }
}

impl<P: legacy::LegacyInterceptor + 'static> IntoInterceptor for GccInterceptor<P> {
    fn into_interceptor(self) -> Box<dyn Interceptor> {
        Box::new(legacy::Legacy::new(self))
    }
}

impl<P: legacy::LegacyInterceptor + 'static> IntoInterceptor
    for AdaptiveJitterBufferInterceptor<P>
{
    fn into_interceptor(self) -> Box<dyn Interceptor> {
        Box::new(legacy::Legacy::new(self))
    }
}

impl<T: legacy::LegacyInterceptor + 'static> IntoInterceptor for PerRtpSession<T> {
    fn into_interceptor(self) -> Box<dyn Interceptor> {
        Box::new(legacy::Legacy::new(self))
    }
}

/// An interceptor boxed for a chain.
pub type BoxedInterceptor = Box<dyn Interceptor>;

/// What 0.6 code needs to run on 0.7: the 0.6 interceptor interface and the adapters between it
/// and [`Interceptor`]. Behind the `compat-0_6` feature; removed at 1.0.
///
/// | 0.6 | 0.7 |
/// |---|---|
/// | an interceptor (`sansio::Protocol` over `TaggedPacket`) | [`LegacyInterceptor`](compat::LegacyInterceptor); put it in a chain as [`Legacy::new(it)`](compat::Legacy) |
/// | driving one interceptor by hand | [`Solo::new(it)`](compat::Solo) for a 0.7 one |
/// | `Box<dyn Interceptor>` driven through `TaggedPacket`s | `Box<dyn LegacyInterceptor>` (a [`Chain`] is one) |
#[cfg(feature = "compat-0_6")]
pub mod compat {
    pub use crate::chain::Solo;
    pub use crate::legacy::LegacyInterceptor;

    /// A 0.6 interceptor driven as an [`Interceptor`](crate::Interceptor): see the type it
    /// names.
    #[deprecated(
        since = "0.7.0",
        note = "port the interceptor to `rtci_interceptor::Interceptor`; `Legacy` is removed at 1.0"
    )]
    pub type Legacy<P> = crate::legacy::Legacy<P>;
}

#[cfg(test)]
mod forward_test {
    use super::*;
    use crate::legacy::LegacyInterceptor as Interceptor;

    /// Records which stream calls it received; a move must not arrive as an unbind.
    #[derive(Default)]
    struct Calls {
        moved: usize,
        unbound: usize,
        /// Control messages taken, by leg.
        controls: Vec<Leg>,
        /// Control messages to hand out, with their leg.
        made: std::collections::VecDeque<(Leg, ControlMsg)>,
    }

    impl sansio::Protocol<TaggedPacket, TaggedPacket, ()> for Calls {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Error = shared::error::Error;
        type Time = std::time::Instant;
        fn handle_read(&mut self, _msg: TaggedPacket) -> Result<(), Self::Error> {
            Ok(())
        }
        fn poll_read(&mut self) -> Option<Self::Rout> {
            None
        }
        fn handle_write(&mut self, _msg: TaggedPacket) -> Result<(), Self::Error> {
            Ok(())
        }
        fn poll_write(&mut self) -> Option<Self::Wout> {
            None
        }
    }

    impl Interceptor for Calls {
        fn bind_local_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &StreamInfo) {
            self.unbound += 1;
        }
        fn move_local_stream_out(&mut self, _info: &StreamInfo) {
            self.moved += 1;
        }
        fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
        /// Keeps every control message: one that came back out was not forwarded to here.
        fn handle_control(&mut self, leg: Leg, _msg: ControlMsg) -> Option<ControlMsg> {
            self.controls.push(leg);
            None
        }
        fn poll_control(&mut self, leg: Leg) -> Option<ControlMsg> {
            match self.made.front() {
                Some((made, _)) if *made == leg => self.made.pop_front().map(|(_, msg)| msg),
                _ => None,
            }
        }
    }

    #[derive(Debug, PartialEq)]
    struct Mark(u8);

    /// The control lane's methods reach the interceptor through a `Box` and a `&mut`: a
    /// wrapper that left one to its default would hand every control message past the
    /// interceptor and never ask it for its own.
    #[test]
    fn the_control_lane_reaches_the_interceptor_through_box_and_reference() {
        let now = std::time::Instant::now();
        let mark = |n| ControlMsg::custom(now, Mark(n));
        let check = |interceptor: &mut dyn Interceptor| {
            assert!(interceptor.handle_control(Leg::Read, mark(0)).is_none());
            assert!(interceptor.handle_control(Leg::Write, mark(1)).is_none());
            assert!(interceptor.poll_control(Leg::Write).is_none());
            let made = interceptor.poll_control(Leg::Read).expect("forwarded");
            assert_eq!(made.get::<Mark>(), Some(&Mark(2)));
            let event = interceptor.poll_chain_event().expect("forwarded");
            assert_eq!(event.control().get::<Mark>(), Some(&Mark(3)));
            assert_eq!(
                interceptor
                    .poll_control(Leg::Write)
                    .and_then(|msg| msg.get::<Mark>().map(|m| m.0)),
                Some(4)
            );
        };
        let made = || {
            std::collections::VecDeque::from([
                (Leg::Read, mark(2)),
                (Leg::Read, mark(3)),
                (Leg::Write, mark(4)),
            ])
        };

        let mut boxed: Box<Calls> = Box::default();
        boxed.made = made();
        let mut erased: Box<dyn Interceptor> = boxed;
        check(&mut erased);

        let mut inner = Calls {
            made: made(),
            ..Calls::default()
        };
        {
            let mut by_ref = &mut inner;
            check(&mut by_ref);
        }
        assert_eq!(inner.controls, [Leg::Read, Leg::Write]);
    }

    /// A stream moving out reaches the interceptor as a move through a `Box` and a `&mut`, not
    /// as the default unbind (which would send an RTCP BYE for a stream that did not end).
    #[test]
    fn a_move_reaches_the_interceptor_through_box_and_reference() {
        let info = StreamInfo::default();
        let mut boxed: Box<Calls> = Box::default();
        boxed.move_local_stream_out(&info);
        assert_eq!((boxed.moved, boxed.unbound), (1, 0));
        let mut inner = Calls::default();
        {
            let mut by_ref = &mut inner;
            Interceptor::move_local_stream_out(&mut by_ref, &info);
        }
        assert_eq!((inner.moved, inner.unbound), (1, 0));
    }
}

#[cfg(test)]
mod enqueue_test {
    use super::*;
    use std::collections::VecDeque;
    use std::time::Instant;

    /// A queue that hands on one packet at a time keeps one place (a packet's worth, about
    /// 220 bytes), not the four a growing queue starts with; one that holds more grows.
    #[test]
    fn a_queue_of_one_packet_at_a_time_keeps_one_place() {
        let packet = || TaggedPacket {
            now: Instant::now(),
            transport: shared::TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![])),
        };
        let mut queue = VecDeque::new();
        for _ in 0..3 {
            enqueue(&mut queue, packet());
            assert!(queue.pop_front().is_some());
        }
        assert_eq!(queue.capacity(), 1);
        for _ in 0..5 {
            enqueue(&mut queue, packet());
        }
        assert_eq!(queue.len(), 5, "a queue that holds more grows as before");
    }
}
