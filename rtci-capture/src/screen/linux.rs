//! Linux X11 screen capture backend.
//!
//! Uses `XGetImage` (via `x11rb`) to grab the root window each frame. This is the
//! simple, universally-available path; `XShm` (MIT-SHM shared memory) is the
//! future optimization to avoid the per-frame copy over the X socket.
//!
//! Capture is at the display's native resolution (the encoder takes its
//! dimensions from the frame, so `config.width/height` are advisory on X11). The
//! server delivers 32-bpp ZPixmap data as **BGRX** on little-endian TrueColor
//! visuals — byte-compatible with our BGRA `Frame` (the codec ignores the 4th
//! byte). Wayland is a separate backend (PipeWire portal) — not this file.

use crate::{
    CaptureConfig, CaptureError, CaptureSession, DisplayInfo, Frame, FrameSink, PixelFormat,
};
use bytes::Bytes;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};

/// Connect to the local X session without mutating the process environment.
fn x_connect() -> Result<(x11rb::rust_connection::RustConnection, usize), CaptureError> {
    super::x11_session::connect().map_err(|e| x_help_error(&e.to_string()))
}

/// Turn a raw X-connection failure into an actionable error that names the usual
/// cause (no desktop session logged in) and both fixes (auto-login or log in).
fn x_help_error(underlying: &str) -> CaptureError {
    let user = std::env::var("USER").unwrap_or_else(|_| "<user>".to_string());
    CaptureError::Backend(format!(
        "X11 screen capture couldn't reach a desktop session ({underlying}).\n\n\
         This almost always means no graphical session is logged in (the machine may be \
         sitting at the login screen), so there's nothing to capture and its X cookie \
         isn't yours. Fix it one of two ways:\n  \
         1. Log in to the desktop as {user} (on the monitor, or via VNC), OR\n  \
         2. Enable auto-login so a session starts at boot — for GDM, in \
            /etc/gdm3/custom.conf set:\n       \
            [daemon]\n       AutomaticLoginEnable=true\n       AutomaticLogin={user}\n       \
            WaylandEnable=false\n     \
            then `sudo reboot`.\n\n  \
         Notes: this X11/XGetImage path needs an Xorg session (hence \
         WaylandEnable=false above). On a normal Wayland session you don't need it — \
         `rmdd` captures the full desktop through the PipeWire/xdg-desktop-portal \
         backend automatically. Started over SSH? `rmdd` auto-detects \
         DISPLAY/XAUTHORITY once a session exists; otherwise set them, or run \
         `xhost +SI:localuser:{user}` in a desktop terminal."
    ))
}

/// Warn when the X11 backend is used on a Wayland session.
fn warn_if_wayland() {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        log::warn!(
            "WAYLAND_DISPLAY is set but the X11 (XWayland) capture backend is in use; \
             native-Wayland surfaces won't be captured."
        );
    }
}

/// Enumerate X screens as displays.
pub fn list_displays() -> anyhow::Result<Vec<DisplayInfo>> {
    warn_if_wayland();
    let (conn, _) = x_connect()?;
    Ok(conn
        .setup()
        .roots
        .iter()
        .enumerate()
        .map(|(index, screen)| DisplayInfo {
            index,
            width: screen.width_in_pixels as u32,
            height: screen.height_in_pixels as u32,
        })
        .collect())
}

/// The root window's *current* width/height via `GetGeometry`, or `None` if the
/// query fails. Unlike `conn.setup().roots[..].width_in_pixels` (a snapshot taken
/// when the client connected), this reflects live resizes — essential under
/// XWayland, where mutter resizes the root after connect and on every RandR change.
fn current_root_size<C: Connection>(
    conn: &C,
    root: x11rb::protocol::xproto::Window,
) -> Option<(u16, u16)> {
    let geom = conn.get_geometry(root).ok()?.reply().ok()?;
    Some((geom.width, geom.height))
}

/// Target size that fits `src` inside the `cap` box, preserving aspect ratio and
/// never upscaling. A zero cap dimension (or zero source) means "no cap" — returns
/// the source size unchanged.
fn fit_within(src_w: u16, src_h: u16, cap_w: u32, cap_h: u32) -> (u16, u16) {
    if cap_w == 0 || cap_h == 0 || src_w == 0 || src_h == 0 {
        return (src_w, src_h);
    }
    let factor = (cap_w as f64 / src_w as f64)
        .min(cap_h as f64 / src_h as f64)
        .min(1.0);
    let w = ((src_w as f64 * factor).round() as u16).max(1);
    let h = ((src_h as f64 * factor).round() as u16).max(1);
    (w, h)
}

/// Area-average downscale of a BGRA image (`src_stride` bytes per row, which may
/// exceed `src_w*4` due to scanline padding) to a tightly-packed `dst_w`x`dst_h`
/// BGRA buffer. `dst` must be `<=` `src` in both dimensions. Averaging (not
/// nearest-neighbour) keeps downscaled text legible. O(src_pixels).
fn downscale_bgra(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let mut acc = vec![0u32; dst_w * dst_h * 4];
    let mut cnt = vec![0u32; dst_w * dst_h];
    for sy in 0..src_h {
        let dy = sy * dst_h / src_h;
        let row = &src[sy * src_stride..sy * src_stride + src_w * 4];
        for sx in 0..src_w {
            let dx = sx * dst_w / src_w;
            let di = dy * dst_w + dx;
            let s = &row[sx * 4..sx * 4 + 4];
            let a = di * 4;
            acc[a] += s[0] as u32;
            acc[a + 1] += s[1] as u32;
            acc[a + 2] += s[2] as u32;
            acc[a + 3] += s[3] as u32;
            cnt[di] += 1;
        }
    }
    let mut out = vec![0u8; dst_w * dst_h * 4];
    for (i, &count) in cnt.iter().enumerate().take(dst_w * dst_h) {
        let c = count.max(1);
        let a = i * 4;
        out[a] = (acc[a] / c) as u8;
        out[a + 1] = (acc[a + 1] / c) as u8;
        out[a + 2] = (acc[a + 2] / c) as u8;
        out[a + 3] = (acc[a + 3] / c) as u8;
    }
    out
}

/// Running capture; dropping / [`stop`](CaptureSession::stop) ends the thread.
pub struct LinuxCaptureSession {
    stop: Arc<AtomicBool>,
}

impl CaptureSession for LinuxCaptureSession {
    fn stop(self: Box<Self>) {
        // Dropping signals the capture thread to exit (see `Drop`).
    }
}

impl Drop for LinuxCaptureSession {
    fn drop(&mut self) {
        // Tell the capture thread to stop, so dropping the session actually ends
        // the X11 grab (not just an explicit `stop()` call).
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Start capturing screen `display_index` at `config.fps`.
pub fn start_capture(
    config: CaptureConfig,
    display_index: usize,
    sink: FrameSink,
) -> anyhow::Result<Box<dyn CaptureSession>> {
    // Validate the screen exists up front (surfaces errors to the caller).
    {
        let (conn, _) = x_connect()?;
        if display_index >= conn.setup().roots.len() {
            return Err(CaptureError::NoSuchDisplay(display_index).into());
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let fps = config.fps.max(1);
    // Encode-size cap (A1): honor the configured width/height by area-downscaling
    // captured frames to fit, matching the macOS and Wayland backends (where the
    // configured size already takes effect). A zero or >= native cap means "send
    // native" — we never upscale.
    let cap_w = config.width;
    let cap_h = config.height;
    let clock = config.clock.clone();

    std::thread::Builder::new()
        .name("rtci-x11-capture".into())
        .spawn(move || {
            let (conn, _default_screen) = match x_connect() {
                Ok(c) => c,
                Err(e) => {
                    log::error!("{e}");
                    return;
                }
            };
            let roots = &conn.setup().roots;
            let Some(screen) = roots.get(display_index) else {
                log::error!(
                    "X11 screen {display_index} no longer present (screens={}); aborting capture",
                    roots.len()
                );
                return;
            };
            let root = screen.root;
            let (screen_w, screen_h) = (screen.width_in_pixels, screen.height_in_pixels);
            let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps));

            let (mut width, mut height) =
                current_root_size(&conn, root).unwrap_or((screen_w, screen_h));

            log::info!("X11 capture started: display={display_index} {width}x{height} @ {fps} fps");

            let mut consec_err: u32 = 0;
            let mut frame_idx: u64 = 0;
            const MAX_CONSEC_ERR: u32 = 300;

            while !stop_thread.load(Ordering::Relaxed) {
                let cookie =
                    match conn.get_image(ImageFormat::Z_PIXMAP, root, 0, 0, width, height, !0) {
                        Ok(c) => c,
                        Err(e) => {
                            consec_err += 1;
                            if consec_err >= MAX_CONSEC_ERR {
                                log::error!("XGetImage request failing persistently ({consec_err}): {e}; stopping capture");
                                break;
                            }
                            log::warn!("XGetImage request failed: {e}; dropping frame");
                            std::thread::sleep(frame_interval);
                            continue;
                        }
                    };
                let reply = match cookie.reply() {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some((w, h)) = current_root_size(&conn, root)
                            && (w, h) != (width, height)
                        {
                            log::info!("root geometry changed: {width}x{height} -> {w}x{h}");
                            width = w;
                            height = h;
                        }
                        consec_err += 1;
                        if consec_err >= MAX_CONSEC_ERR {
                            log::error!("XGetImage reply failing persistently ({consec_err}): {e}; stopping capture");
                            break;
                        }
                        log::warn!("XGetImage reply failed ({width}x{height}): {e}; dropping frame");
                        std::thread::sleep(frame_interval);
                        continue;
                    }
                };
                consec_err = 0;

                let h = height as usize;
                let bytes_per_row = reply.data.len().checked_div(h).unwrap_or(0);
                let ts = super::ts_micros(clock.as_ref(), frame_idx, fps);
                frame_idx += 1;

                let (dw, dh) = fit_within(width, height, cap_w, cap_h);
                let frame = if (dw, dh) != (width, height)
                    && bytes_per_row >= width as usize * 4
                    && reply.data.len() >= bytes_per_row * h
                {
                    let scaled = downscale_bgra(
                        &reply.data,
                        width as usize,
                        height as usize,
                        bytes_per_row,
                        dw as usize,
                        dh as usize,
                    );
                    Frame {
                        width: dw as u32,
                        height: dh as u32,
                        bytes_per_row: dw as u32 * 4,
                        format: PixelFormat::Bgra,
                        data: Bytes::from(scaled),
                        capture_ts_micros: ts,
                    }
                } else {
                    Frame {
                        width: width as u32,
                        height: height as u32,
                        bytes_per_row: bytes_per_row as u32,
                        format: PixelFormat::Bgra,
                        data: Bytes::from(reply.data),
                        capture_ts_micros: ts,
                    }
                };
                if sink.send(frame).is_err() {
                    log::debug!("frame sink closed; stopping capture");
                    break;
                }

                std::thread::sleep(frame_interval);
            }
            log::info!("X11 capture stopped");
        })?;

    Ok(Box::new(LinuxCaptureSession { stop }))
}
