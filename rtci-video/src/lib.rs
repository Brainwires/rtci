//! A sans-I/O video pipeline for the `rtci` WebRTC engine.
//!
//! The receive side, codec-agnostic: RTP packets in, frames that a decoder can
//! decode out, in decode order, at the time they are due, with key-frame requests when the
//! picture is lost and the W3C `RTCInboundRtpStreamStats` video members measured on the way.
//!
//! ```text
//!  RTP packets ─▶ assembly::PacketBuffer ─▶ reference::ReferenceFinder ─▶ buffer::FrameBuffer
//!   (per SSRC)     frames from packets        frame ids and references      decodability
//!                                                                              │
//!            keyframe::KeyFramePolicy ◀── receive::ReceivePipeline ◀── timing::Timing
//!             PLI when the chain broke       poll_frame / on_decoded      render time, jitter
//!                                                    │
//!                                          decoder::VideoDecoder (the application's)
//!                                                    │
//!                                          render::RenderStats (freezes, pauses)
//! ```
//!
//! The send side ([`send::SendPipeline`], phase 3): pictures in, RTP packets out, following
//! the engine's congestion signals.
//!
//! ```text
//!  picture ─▶ pause? ─▶ frame-rate step ─▶ scale (resolution step) ─▶ encoder::VideoEncoder ─▶ payloader ─▶ RTP
//!               ▲ target 0      ▲ degradation preference                ▲ rate, key frames
//!               └──── set_target_bitrate (RTCRtpSender::target_bitrates) │
//!                                       request_key_frame (PLI, FIR, OnPacerDiscard; RFC 5104 3.5.1 limit)
//! ```
//!
//! [`engine::VideoReceiver`] and [`engine::VideoSender`] connect the two pipelines to the `rtci`
//! peer connection (feature `engine`).
//!
//! Like the engine, nothing here reads a clock, opens a device or starts a thread: the caller
//! passes the time in. Decoding is the application's: the pipeline hands out
//! [`receive::DecodeRequest`]s and takes the outcome back, so a decoder runs wherever the
//! application wants it.
//!
//! See `docs/video-pipeline.md` in the repository for the design, what each part follows in
//! libwebrtc and the specifications, and the phases.

#![warn(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]
// The only `unsafe` code is the calls into C APIs: rav1d's (`codec::av1`), and libdav1d's,
// libvpx's and hardware codec libraries loaded at run time (`codec::dav1d`, `codec::libvpx`,
// `codec::hw`).
#![deny(unsafe_code)]

pub mod adaptation;
pub mod assembly;
pub mod buffer;
pub mod codec;
pub mod decoder;
pub mod encoder;
#[cfg(feature = "engine")]
pub mod engine;
#[cfg(feature = "engine")]
mod engine_send;
pub mod frame;
/// Entry points for stateful fuzz targets. Gated behind `cfg(fuzzing)`; not part of the
/// supported API.
#[cfg(fuzzing)]
pub mod fuzzing;
pub mod keyframe;
pub mod payload;
pub mod picture;
pub mod receive;
pub mod reference;
pub mod render;
pub mod send;
pub mod seq;
pub mod simulcast;
pub mod stats;
pub mod sync;
pub mod timing;

#[cfg(test)]
#[path = "test_util_test.rs"]
mod test_util;

pub use frame::{Codec, EncodedFrame};
pub use receive::{DecodeOutcome, DecodeRequest, DecodedPicture, ReceiveConfig, ReceivePipeline};
pub use send::{SendConfig, SendPipeline};

/// The RTP clock rate of every video payload format WebRTC uses.
pub const VIDEO_CLOCK_RATE: u32 = 90_000;
