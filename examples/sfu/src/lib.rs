#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! A selective forwarding unit on rtci: one publisher (WHIP), any number of subscribers (WHEP),
//! every peer connection on one UDP port, the video layer each subscriber gets chosen from its
//! bandwidth estimate or set by hand. An example, not a product: one room, one publisher, no
//! recording, no authentication beyond an optional bearer token. `docs/sfu.md` describes how it
//! is built.
//!
//! * [`sfu::Sfu`]: the sans-I/O core (sessions, demultiplexing, forwarding, layer switching).
//! * [`layers`]: which layer a subscriber gets, and when it may switch.
//! * [`rewrite`]: one continuous stream (sequence numbers, timestamps, VP8 PictureIDs) out of
//!   whichever layer is forwarded.
//! * [`http::SfuHttp`]: WHIP and WHEP over any HTTP stack (`rtci-whip`).
//! * [`driver::SfuDriver`]: the UDP port and the clock, on an `rtci-stream-driver` runtime.

pub mod driver;
pub mod http;
pub mod layers;
pub mod rewrite;
pub mod sfu;
pub mod vp8;
