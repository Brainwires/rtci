//! Codec backends behind features: each implements [`crate::decoder::VideoDecoder`]
//! and [`VideoEncoder`](crate::encoder::VideoEncoder) on 8-bit I420.
//!
//! | Feature | Decode | Encode | Pure Rust |
//! |---|---|---|---|
//! | `vp8` (opt-in) | VP8 (`vp8-decoder`) | VP8 (`vp8-encoder`) | yes |
//! | `av1` (opt-in) | AV1 (`rav1d`, no assembly; **a hostile frame aborts the process**) | AV1 (`rav1e`, no assembly; not real time) | yes |
//! | `libvpx` (opt-in) | VP8, VP9 (libvpx, loaded at run time) | VP8, VP9 | no: C, loaded at run time |
//! | `dav1d` (opt-in) | AV1 (libdav1d, loaded at run time) | - | no: C, loaded at run time |
//! | `openh264` (opt-in) | H.264 (Cisco's OpenH264 binary, loaded at run time) | H.264 | no: Cisco's binary |
//! | `videotoolbox` / `vaapi` / `nvcodec` / `mediafoundation` (opt-in) | runtime probe (`hw`) | runtime probe (`hw`) | no: OS/driver library, loaded at run time |
//! | `isolation` (opt-in) | any decoder above, in a child process (`isolated`) | - | yes |
//!
//! The default build has no codec: it receives, assembles and times every payload format and
//! decodes nothing until the application enables a codec or registers its own decoder.
//!
//! docs/video-pipeline.md section 4 lists the opt-in backends that link system libraries
//! (libvpx, dav1d, OpenH264) and the licensing of H.264.

#[cfg(any(feature = "av1", feature = "av1-encode"))]
#[allow(unsafe_code)]
pub mod av1;
#[cfg(feature = "dav1d")]
#[allow(unsafe_code)]
pub mod dav1d;
#[cfg(any(
    feature = "videotoolbox",
    feature = "vaapi",
    feature = "nvcodec",
    feature = "mediafoundation"
))]
#[allow(unsafe_code)]
pub mod hw;
#[cfg(feature = "isolation")]
pub mod isolated;
#[cfg(feature = "libvpx")]
#[allow(unsafe_code)]
pub mod libvpx;
#[cfg(feature = "mediafoundation")]
#[allow(unsafe_code)]
pub mod mediafoundation;
#[cfg(feature = "nvcodec")]
#[allow(unsafe_code)]
pub mod nvcodec;
#[cfg(feature = "openh264")]
pub mod openh264;
#[cfg(feature = "vaapi")]
#[allow(unsafe_code)]
pub mod vaapi;
#[cfg(feature = "videotoolbox")]
#[allow(unsafe_code)]
pub mod videotoolbox;
#[cfg(feature = "vp8")]
pub mod vp8;

use crate::decoder::VideoDecoder;
use crate::frame::Codec;

/// A decoder for `codec` from the backends compiled in, `None` when none decodes it.
pub fn decoder_for(codec: Codec) -> Option<Box<dyn VideoDecoder>> {
    match codec {
        #[cfg(feature = "vp8")]
        Codec::Vp8 => Some(Box::new(vp8::Vp8Decoder::new())),
        #[cfg(feature = "av1")]
        Codec::Av1 => av1::Av1Decoder::new()
            .ok()
            .map(|d| Box::new(d) as Box<dyn VideoDecoder>),
        _ => None,
    }
}
