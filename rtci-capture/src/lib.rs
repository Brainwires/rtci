#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

//! Device-independent video, camera, and screen capture for `rtci`.
//!
//! The default build (`synthetic`) is 100% pure Rust with zero OS dependencies and zero unsafe
//! code. Pixel-format conversion (`convert`), SIMD BGRA crop/zoom scaling (`scale`), OS webcam
//! capture (`camera`), and OS screen capture (`screen`) are opt-in Cargo features.

#[cfg(feature = "camera")]
pub mod camera;
mod error;
pub mod frame;
#[cfg(feature = "synthetic")]
pub mod pattern;
#[cfg(feature = "scale")]
pub mod scale;
pub mod screen;
pub mod source;

pub use error::{CaptureError, MediaError};
pub use frame::{I420Frame, VideoFrame};
#[cfg(feature = "scale")]
pub use scale::{CropRect, Scaler};
#[cfg(feature = "synthetic")]
pub use screen::SyntheticScreen;
pub use screen::{
    AudioSink, CaptureConfig, CaptureHandle, CaptureSession, CaptureSource, DisplayInfo, Frame,
    FrameSink, MonitorRect, PixelFormat, TimestampClock, WindowInfo, list_displays, list_windows,
    primary_monitor_rect, start_audio_capture, start_capture, start_window_capture,
};
pub use source::{DeviceInfo, LatestSlot, VideoFormat, VideoSource};
#[cfg(feature = "synthetic")]
pub use source::{PatternPixel, PatternSource};
