//! Cross-platform screen capture (`CaptureSession`, `Frame`, `DisplayInfo`, `MonitorRect`)
//! plus a deterministic [`SyntheticScreen`] for headless tests.

use std::sync::Arc;
#[cfg(feature = "synthetic")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
#[cfg(feature = "synthetic")]
use std::thread::JoinHandle;
#[cfg(feature = "synthetic")]
use std::time::Duration;

use bytes::Bytes;

use crate::CaptureError;

#[cfg(all(feature = "screen", target_os = "linux"))]
pub mod linux;
#[cfg(all(feature = "screen", target_os = "macos"))]
pub mod mac;
#[cfg(all(feature = "screen", target_os = "linux"))]
pub mod mutter;
#[cfg(all(feature = "screen", target_os = "linux"))]
pub mod wayland;
#[cfg(all(feature = "screen", target_os = "windows"))]
pub mod windows;
#[cfg(all(feature = "screen", target_os = "linux"))]
pub mod x11_session;

/// Pixel layout of a captured screen [`Frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PixelFormat {
    /// 32-bit BGRA, 8 bits per channel (`kCVPixelFormatType_32BGRA` on macOS).
    Bgra,
    /// 10-bit packed `R10G10B10A2` (little-endian `u32` per pixel, HDR10 / HLG capture).
    Rgba1010102,
    /// 10-bit 4:2:0 semi-planar `P010` (MSB-aligned little-endian `u16` Y + interleaved UV).
    P010,
    /// 8-bit 4:4:4 planar `I444` (full-resolution Y, U, V planes for crisp text / CAD).
    I444,
}

/// A capturable OS window, as enumerated by [`list_windows`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// Platform window identifier (`CGWindowID` on macOS, X11 `Window` XID on Linux, `HWND` on Windows).
    pub id: u64,
    /// Window title text (may be empty for untitled windows).
    pub title: String,
    /// Owning application or executable name.
    pub app_name: String,
    /// Window width in pixels (or logical points on macOS).
    pub width: u32,
    /// Window height in pixels (or logical points on macOS).
    pub height: u32,
    /// Optional 0-based display index hosting the window.
    pub display_id: Option<u32>,
}

/// Owned handle to a running display, window, or audio capture session.
pub type CaptureHandle = Box<dyn CaptureSession>;

/// A capturable display, as enumerated by [`list_displays`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    /// 0-based enumeration order; pass to [`start_capture`] as `display_index`.
    pub index: usize,
    /// Pixel width of the display.
    pub width: u32,
    /// Pixel height of the display.
    pub height: u32,
}

/// Captured output placement within the full desktop bounding box (logical pixels), used for
/// multi-monitor absolute pointer coordinate translation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorRect {
    /// Captured output origin X within the desktop bounding box.
    pub ox: f64,
    /// Captured output origin Y within the desktop bounding box.
    pub oy: f64,
    /// Captured output width.
    pub mw: f64,
    /// Captured output height.
    pub mh: f64,
    /// Full desktop bounding-box width.
    pub dw: f64,
    /// Full desktop bounding-box height.
    pub dh: f64,
}

/// Which Wayland desktop-portal source to capture. Ignored on X11 and macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CaptureSource {
    /// Capture the real physical monitor.
    #[default]
    Monitor,
    /// Ask the compositor for a virtual headless monitor.
    Virtual,
}

/// Optional caller-injected monotonic microsecond clock for screen capture timestamps.
pub type TimestampClock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[cfg(all(
    feature = "screen",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub(crate) fn ts_micros(clock: Option<&TimestampClock>, frame_index: u64, fps: u32) -> u64 {
    if let Some(clk) = clock {
        clk()
    } else {
        frame_index.saturating_mul(1_000_000) / u64::from(fps.max(1))
    }
}

/// Screen capture configuration.
#[derive(Clone)]
pub struct CaptureConfig {
    /// Output frame width in pixels.
    pub width: u32,
    /// Output frame height in pixels.
    pub height: u32,
    /// Target capture frame rate in FPS.
    pub fps: u32,
    /// Whether to include the mouse cursor in captured frames.
    pub show_cursor: bool,
    /// Wayland capture source; ignored on X11 and macOS.
    pub capture_source: CaptureSource,
    /// Optional xdg-desktop-portal restore token from a previous Wayland session.
    pub restore_token: Option<String>,
    /// Optional monotonic microsecond clock callback; when `None`, backends use hardware
    /// presentation timestamps (macOS) or deterministic frame-interval timestamps.
    pub clock: Option<TimestampClock>,
}

impl std::fmt::Debug for CaptureConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureConfig")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("show_cursor", &self.show_cursor)
            .field("capture_source", &self.capture_source)
            .field("restore_token", &self.restore_token.as_ref().map(|_| "..."))
            .field("clock", &self.clock.is_some())
            .finish()
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 30,
            show_cursor: true,
            capture_source: CaptureSource::Monitor,
            restore_token: None,
            clock: None,
        }
    }
}

impl CaptureConfig {
    /// Attaches a monotonic microsecond timestamp clock callback.
    #[must_use]
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        self.clock = Some(Arc::new(clock));
        self
    }
}

/// One captured screen frame: tightly-or-padded BGRA bytes plus geometry and capture timestamp.
pub struct Frame {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Row stride in bytes (`>= width * 4`).
    pub bytes_per_row: u32,
    /// Pixel layout.
    pub format: PixelFormat,
    /// Raw pixel bytes (`data.len() == bytes_per_row * height`).
    pub data: Bytes,
    /// Monotonic capture timestamp in microseconds.
    pub capture_ts_micros: u64,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes_per_row", &self.bytes_per_row)
            .field("format", &self.format)
            .field("data_len", &self.data.len())
            .field("capture_ts_micros", &self.capture_ts_micros)
            .finish()
    }
}

/// Channel sink receiving captured video [`Frame`]s.
pub type FrameSink = Sender<Frame>;

/// Channel sink receiving captured desktop/system audio (mono 48 kHz `i16` PCM chunks).
pub type AudioSink = Sender<Vec<i16>>;

/// A running screen capture session. Dropping or calling [`CaptureSession::stop`] ends capture.
pub trait CaptureSession {
    /// Stops capture and releases underlying OS resources.
    fn stop(self: Box<Self>);

    /// Portal restore token issued for this session (Wayland only).
    fn restore_token(&self) -> Option<String> {
        None
    }
}

#[cfg(all(feature = "screen", target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SessionKind {
    X11,
    GnomeWayland,
    OtherWayland,
}

#[cfg(all(feature = "screen", target_os = "linux"))]
fn session_kind() -> SessionKind {
    if std::env::var_os("RTCI_CAPTURE_FORCE_X11").is_some_and(|v| v == "1")
        || std::env::var_os("RMD_FORCE_X11").is_some_and(|v| v == "1")
    {
        return SessionKind::X11;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return SessionKind::X11;
    }
    let override_val = std::env::var("RTCI_CAPTURE_WAYLAND_BACKEND")
        .or_else(|_| std::env::var("RMD_WAYLAND_BACKEND"))
        .ok();
    match override_val.as_deref() {
        Some("portal") => return SessionKind::OtherWayland,
        Some("mutter") => return SessionKind::GnomeWayland,
        _ => {}
    }
    let is_gnome = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|d| d.eq_ignore_ascii_case("GNOME"));
    if is_gnome {
        SessionKind::GnomeWayland
    } else {
        SessionKind::OtherWayland
    }
}

/// Returns the captured output's placement within the desktop bounding box, if available
/// (currently GNOME/mutter Wayland via `DisplayConfig.GetCurrentState`).
#[must_use]
pub fn primary_monitor_rect() -> Option<MonitorRect> {
    #[cfg(all(feature = "screen", target_os = "linux"))]
    {
        if session_kind() == SessionKind::GnomeWayland {
            return mutter::primary_monitor_rect_blocking();
        }
        None
    }
    #[cfg(not(all(feature = "screen", target_os = "linux")))]
    {
        None
    }
}

/// Enumerates capturable OS displays (requires the `screen` feature).
///
/// # Errors
///
/// Returns [`CaptureError::Unsupported`] when `screen` is disabled or on unsupported platforms.
pub fn list_displays() -> anyhow::Result<Vec<DisplayInfo>> {
    #[cfg(all(feature = "screen", target_os = "macos"))]
    {
        mac::list_displays()
    }
    #[cfg(all(feature = "screen", target_os = "linux"))]
    {
        match session_kind() {
            SessionKind::X11 => linux::list_displays(),
            SessionKind::GnomeWayland => mutter::list_displays(),
            SessionKind::OtherWayland => wayland::list_displays(),
        }
    }
    #[cfg(all(feature = "screen", target_os = "windows"))]
    {
        windows::list_displays()
    }
    #[cfg(not(all(
        feature = "screen",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        Err(CaptureError::Unsupported.into())
    }
}

/// Starts capturing `display_index` per `config`, delivering BGRA [`Frame`]s to `sink`.
///
/// # Errors
///
/// Returns [`CaptureError::Unsupported`] when `screen` is disabled or on unsupported platforms.
pub fn start_capture(
    config: CaptureConfig,
    display_index: usize,
    sink: FrameSink,
) -> anyhow::Result<Box<dyn CaptureSession>> {
    #[cfg(all(feature = "screen", target_os = "macos"))]
    {
        mac::start_capture(config, display_index, sink)
    }
    #[cfg(all(feature = "screen", target_os = "linux"))]
    {
        match session_kind() {
            SessionKind::X11 => linux::start_capture(config, display_index, sink),
            SessionKind::GnomeWayland => {
                if mutter::screencast_available() {
                    mutter::start_capture(config, display_index, sink)
                } else {
                    log::warn!(
                        "org.gnome.Mutter.ScreenCast unavailable; falling back to \
                         xdg-desktop-portal capture"
                    );
                    wayland::start_capture(config, display_index, sink)
                }
            }
            SessionKind::OtherWayland => wayland::start_capture(config, display_index, sink),
        }
    }
    #[cfg(all(feature = "screen", target_os = "windows"))]
    {
        windows::start_capture(config, display_index, sink)
    }
    #[cfg(not(all(
        feature = "screen",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        let _ = (config, display_index, sink);
        Err(CaptureError::Unsupported.into())
    }
}

/// Enumerates capturable top-level OS windows (requires the `screen` feature).
///
/// - **macOS**: ScreenCaptureKit `SCShareableContent::windows`
/// - **Linux**: X11 `_NET_CLIENT_LIST` (`x11rb`)
/// - **Windows**: Win32 `EnumWindows` (`user32.dll`)
///
/// # Errors
///
/// Returns [`CaptureError::Unsupported`] when `screen` is disabled or on unsupported platforms,
/// or [`CaptureError::Backend`] if the platform compositor cannot be queried.
pub fn list_windows() -> Result<Vec<WindowInfo>, CaptureError> {
    #[cfg(all(feature = "screen", target_os = "macos"))]
    {
        mac::list_windows()
    }
    #[cfg(all(feature = "screen", target_os = "linux"))]
    {
        linux::list_windows()
    }
    #[cfg(all(feature = "screen", target_os = "windows"))]
    {
        windows::list_windows()
    }
    #[cfg(not(all(
        feature = "screen",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        Err(CaptureError::Unsupported)
    }
}

/// Starts capturing a single window identified by `window_id` (from [`list_windows`]),
/// delivering [`Frame`]s to `sink`.
///
/// - **macOS**: ScreenCaptureKit `SCContentFilter::initWithDesktopIndependentWindow`
/// - **Linux**: X11 window `GetImage` (`x11rb`)
/// - **Windows**: Win32 `PrintWindow` / GDI fallback (`user32.dll` + `gdi32.dll`)
///
/// # Errors
///
/// Returns [`CaptureError::NoSuchWindow`] if `window_id` is not found,
/// [`CaptureError::Unsupported`] when `screen` is disabled or on unsupported platforms, or
/// [`CaptureError::Backend`] on OS errors.
pub fn start_window_capture(
    config: CaptureConfig,
    window_id: u64,
    sink: FrameSink,
) -> Result<CaptureHandle, CaptureError> {
    #[cfg(all(feature = "screen", target_os = "macos"))]
    {
        mac::start_window_capture(config, window_id, sink)
    }
    #[cfg(all(feature = "screen", target_os = "linux"))]
    {
        linux::start_window_capture(config, window_id, sink)
    }
    #[cfg(all(feature = "screen", target_os = "windows"))]
    {
        windows::start_window_capture(config, window_id, sink)
    }
    #[cfg(not(all(
        feature = "screen",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        let _ = (config, window_id, sink);
        Err(CaptureError::Unsupported)
    }
}

/// Starts capturing desktop/system audio (mono 48 kHz `i16` PCM) to `sink`.
///
/// - **macOS**: ScreenCaptureKit system audio
/// - **Linux**: PipeWire / PulseAudio `@DEFAULT_MONITOR@` via runtime `libpulse-simple.so.0`
/// - **Windows**: WASAPI loopback via runtime COM (`ole32.dll` / `IMMDeviceEnumerator`)
///
/// # Errors
///
/// Returns [`CaptureError::Unsupported`] when `screen` is disabled or on unsupported platforms,
/// or [`CaptureError::Backend`] when the audio daemon / endpoint is unavailable.
pub fn start_audio_capture(
    display_index: usize,
    sink: AudioSink,
) -> anyhow::Result<Box<dyn CaptureSession>> {
    #[cfg(all(feature = "screen", target_os = "macos"))]
    {
        mac::start_audio_capture(display_index, sink)
    }
    #[cfg(all(feature = "screen", target_os = "linux"))]
    {
        linux::start_audio_capture(display_index, sink)
    }
    #[cfg(all(feature = "screen", target_os = "windows"))]
    {
        windows::start_audio_capture(display_index, sink)
    }
    #[cfg(not(all(
        feature = "screen",
        any(target_os = "macos", target_os = "linux", target_os = "windows")
    )))]
    {
        let _ = (display_index, sink);
        Err(CaptureError::Unsupported.into())
    }
}

/// Deterministic headless BGRA screen capture session (feature `synthetic`), generating
/// animated color-gradient frames into a [`FrameSink`] without any OS display server.
#[cfg(feature = "synthetic")]
pub struct SyntheticScreen {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

#[cfg(feature = "synthetic")]
impl SyntheticScreen {
    /// Deterministic synthetic window ID exposed by [`Self::list_windows`] and accepted by
    /// [`Self::start_window`].
    pub const SYNTHETIC_WINDOW_ID: u64 = 1;

    /// Returns a deterministic synthetic window list for headless tests.
    #[must_use]
    pub fn list_windows() -> Vec<WindowInfo> {
        vec![WindowInfo {
            id: Self::SYNTHETIC_WINDOW_ID,
            title: "Synthetic Window".to_owned(),
            app_name: "rtci-capture".to_owned(),
            width: 1280,
            height: 720,
            display_id: Some(0),
        }]
    }

    /// Starts capturing the deterministic synthetic window (`id == SYNTHETIC_WINDOW_ID`).
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::NoSuchWindow`] if `window_id != Self::SYNTHETIC_WINDOW_ID`.
    pub fn start_window(
        config: CaptureConfig,
        window_id: u64,
        sink: FrameSink,
    ) -> Result<CaptureHandle, CaptureError> {
        if window_id != Self::SYNTHETIC_WINDOW_ID {
            return Err(CaptureError::NoSuchWindow(window_id));
        }
        Ok(Self::start(config, sink))
    }

    /// Spawns a background thread delivering animated BGRA [`Frame`]s at `config.fps` into
    /// `sink` until stopped or `sink` closes.
    #[must_use]
    pub fn start(config: CaptureConfig, sink: FrameSink) -> Box<dyn CaptureSession> {
        Self::start_with_format(config, PixelFormat::Bgra, sink)
    }

    /// Spawns a background thread delivering animated [`Frame`]s in the requested
    /// [`PixelFormat`] (`Bgra`, `Rgba1010102`, `P010`, or `I444`) at `config.fps` into `sink`.
    #[must_use]
    pub fn start_with_format(
        config: CaptureConfig,
        format: PixelFormat,
        sink: FrameSink,
    ) -> Box<dyn CaptureSession> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop_flag);
        let worker = std::thread::Builder::new()
            .name("rtci-synthetic-screen".into())
            .spawn(move || {
                let w = config.width.max(2);
                let h = config.height.max(2);
                let fps = config.fps.max(1);
                let interval = Duration::from_micros(1_000_000 / u64::from(fps));
                let mut frame_idx: u64 = 0;
                while !flag.load(Ordering::Relaxed) {
                    let (bpr, buf) = match format {
                        PixelFormat::Bgra => {
                            let bpr = w * 4;
                            let mut buf = vec![0u8; (bpr * h) as usize];
                            let shift = (frame_idx * 4) as u8;
                            for y in 0..h {
                                let row = (y * bpr) as usize;
                                for x in 0..w {
                                    let off = row + (x * 4) as usize;
                                    buf[off] = (x as u8).wrapping_add(shift);
                                    buf[off + 1] = (y as u8).wrapping_add(shift);
                                    buf[off + 2] = 0x80;
                                    buf[off + 3] = 0xFF;
                                }
                            }
                            (bpr, buf)
                        }
                        PixelFormat::Rgba1010102 => {
                            let bpr = w * 4;
                            let mut buf = vec![0u8; (bpr * h) as usize];
                            let shift = (frame_idx * 7) as u32;
                            for y in 0..h {
                                let row = (y * bpr) as usize;
                                for x in 0..w {
                                    let r = (x.wrapping_mul(1023) / w.max(1)).wrapping_add(shift)
                                        & 0x3FF;
                                    let g = (y.wrapping_mul(1023) / h.max(1)) & 0x3FF;
                                    let b = 512u32;
                                    let word = r | (g << 10) | (b << 20) | (3u32 << 30);
                                    let off = row + (x * 4) as usize;
                                    buf[off..off + 4].copy_from_slice(&word.to_le_bytes());
                                }
                            }
                            (bpr, buf)
                        }
                        PixelFormat::P010 => {
                            let cw = w.div_ceil(2);
                            let ch = h.div_ceil(2);
                            let bpr = w * 2;
                            let y_bytes = (bpr * h) as usize;
                            let uv_bytes = (cw * 4 * ch) as usize;
                            let mut buf = vec![0u8; y_bytes + uv_bytes];
                            for y in 0..h {
                                for x in 0..w {
                                    let val10 = (64 + ((x + frame_idx as u32 * 3) % 876)) as u16;
                                    let le = (val10 << 6).to_le_bytes();
                                    let off = (y * bpr + x * 2) as usize;
                                    buf[off] = le[0];
                                    buf[off + 1] = le[1];
                                }
                            }
                            let mid = (512u16 << 6).to_le_bytes();
                            for c in buf[y_bytes..].as_chunks_mut::<2>().0 {
                                c[0] = mid[0];
                                c[1] = mid[1];
                            }
                            (bpr, buf)
                        }
                        PixelFormat::I444 => {
                            let plane = (w * h) as usize;
                            let mut buf = vec![128u8; plane * 3];
                            let shift = (frame_idx * 4) as u8;
                            for y in 0..h {
                                for x in 0..w {
                                    let idx = (y * w + x) as usize;
                                    buf[idx] = (x as u8).wrapping_add(shift);
                                    buf[plane + idx] = (y as u8).wrapping_add(64);
                                    buf[2 * plane + idx] = (x as u8).wrapping_add(128);
                                }
                            }
                            (w, buf)
                        }
                    };
                    let ts = config
                        .clock
                        .as_ref()
                        .map_or_else(|| frame_idx * 1_000_000 / u64::from(fps), |clk| clk());
                    let frame = Frame {
                        width: w,
                        height: h,
                        bytes_per_row: bpr,
                        format,
                        data: Bytes::from(buf),
                        capture_ts_micros: ts,
                    };
                    if sink.send(frame).is_err() {
                        break;
                    }
                    frame_idx += 1;
                    std::thread::sleep(interval);
                }
            })
            .ok();
        Box::new(Self { stop_flag, worker })
    }
}

#[cfg(feature = "synthetic")]
impl CaptureSession for SyntheticScreen {
    fn stop(mut self: Box<Self>) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(feature = "synthetic")]
impl Drop for SyntheticScreen {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(all(test, feature = "synthetic"))]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn synthetic_screen_delivers_bgra_frames_and_stops_cleanly() {
        let (tx, rx) = mpsc::channel();
        let cfg = CaptureConfig {
            width: 32,
            height: 16,
            fps: 120,
            ..Default::default()
        };
        let session = SyntheticScreen::start(cfg, tx);
        let f0 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let f1 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(f0.width, 32);
        assert_eq!(f0.height, 16);
        assert_eq!(f0.bytes_per_row, 32 * 4);
        assert_eq!(f0.data.len(), 32 * 16 * 4);
        assert!(f1.capture_ts_micros > f0.capture_ts_micros);
        session.stop();
    }

    #[test]
    fn synthetic_screen_window_enumeration_and_hdr_444_formats() {
        let windows = SyntheticScreen::list_windows();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, SyntheticScreen::SYNTHETIC_WINDOW_ID);
        assert_eq!(windows[0].app_name, "rtci-capture");

        let (tx, _rx) = mpsc::channel();
        assert!(matches!(
            SyntheticScreen::start_window(CaptureConfig::default(), 9999, tx),
            Err(CaptureError::NoSuchWindow(9999))
        ));

        let (tx, rx) = mpsc::channel();
        let win_session = SyntheticScreen::start_window(
            CaptureConfig {
                width: 32,
                height: 16,
                fps: 120,
                ..Default::default()
            },
            SyntheticScreen::SYNTHETIC_WINDOW_ID,
            tx,
        )
        .expect("start synthetic window capture");
        let wf = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            (wf.width, wf.height, wf.format),
            (32, 16, PixelFormat::Bgra)
        );
        win_session.stop();

        for (fmt, expected_bpr, expected_len) in [
            (PixelFormat::Rgba1010102, 32 * 4, 32 * 16 * 4),
            (PixelFormat::P010, 32 * 2, (32 * 16 + 2 * 16 * 8) * 2),
            (PixelFormat::I444, 32, 32 * 16 * 3),
        ] {
            let (tx, rx) = mpsc::channel();
            let cfg = CaptureConfig {
                width: 32,
                height: 16,
                fps: 120,
                ..Default::default()
            };
            let s = SyntheticScreen::start_with_format(cfg, fmt, tx);
            let f = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(f.format, fmt);
            assert_eq!(f.bytes_per_row, expected_bpr);
            assert_eq!(f.data.len(), expected_len);
            s.stop();
        }
    }
}
