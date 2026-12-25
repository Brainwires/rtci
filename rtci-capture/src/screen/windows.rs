//! Windows screen, window, and system-audio (WASAPI loopback) capture backend.
//!
//! Loaded dynamically at runtime via `libloading` (`user32.dll`, `gdi32.dll`, `kernel32.dll`,
//! `ole32.dll`) — zero Windows SDK headers, zero C compiler, and zero `windows-sys` crate
//! overhead required at build time.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use libloading::Library;

use crate::{
    AudioSink, CaptureConfig, CaptureError, CaptureHandle, CaptureSession, DisplayInfo, Frame,
    FrameSink, PixelFormat, WindowInfo,
};

type Bool = i32;
type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Hbitmap = *mut c_void;
type Hgdiobj = *mut c_void;
type Hmonitor = *mut c_void;
type Hicon = *mut c_void;
type Handle = *mut c_void;
type Lparam = isize;
type Hresult = i32;

const SRCCOPY: u32 = 0x00CC_0020;
const CAPTUREBLT: u32 = 0x4000_0000;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const CURSOR_SHOWING: u32 = 0x0000_0001;
const DI_NORMAL: u32 = 0x0003;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MonitorInfo {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CursorInfo {
    cb_size: u32,
    flags: u32,
    h_cursor: Hicon,
    pt_screen_pos: Point,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IconInfo {
    f_icon: Bool,
    x_hotspot: u32,
    y_hotspot: u32,
    hbm_mask: Hbitmap,
    hbm_color: Hbitmap,
}

type MonitorEnumProc = unsafe extern "system" fn(Hmonitor, Hdc, *mut Rect, Lparam) -> Bool;
type EnumWindowsProc = unsafe extern "system" fn(Hwnd, Lparam) -> Bool;

type EnumDisplayMonitorsFn =
    unsafe extern "system" fn(Hdc, *const Rect, MonitorEnumProc, Lparam) -> Bool;
type GetMonitorInfoWFn = unsafe extern "system" fn(Hmonitor, *mut MonitorInfo) -> Bool;
type GetSystemMetricsFn = unsafe extern "system" fn(i32) -> i32;
type GetDcFn = unsafe extern "system" fn(Hwnd) -> Hdc;
type GetWindowDcFn = unsafe extern "system" fn(Hwnd) -> Hdc;
type ReleaseDcFn = unsafe extern "system" fn(Hwnd, Hdc) -> i32;
type EnumWindowsFn = unsafe extern "system" fn(EnumWindowsProc, Lparam) -> Bool;
type IsWindowFn = unsafe extern "system" fn(Hwnd) -> Bool;
type IsWindowVisibleFn = unsafe extern "system" fn(Hwnd) -> Bool;
type GetWindowTextLengthWFn = unsafe extern "system" fn(Hwnd) -> i32;
type GetWindowTextWFn = unsafe extern "system" fn(Hwnd, *mut u16, i32) -> i32;
type GetWindowRectFn = unsafe extern "system" fn(Hwnd, *mut Rect) -> Bool;
type GetWindowThreadProcessIdFn = unsafe extern "system" fn(Hwnd, *mut u32) -> u32;
type PrintWindowFn = unsafe extern "system" fn(Hwnd, Hdc, u32) -> Bool;
type GetCursorInfoFn = unsafe extern "system" fn(*mut CursorInfo) -> Bool;
type GetIconInfoFn = unsafe extern "system" fn(Hicon, *mut IconInfo) -> Bool;
type DrawIconExFn =
    unsafe extern "system" fn(Hdc, i32, i32, Hicon, i32, i32, u32, Hgdiobj, u32) -> Bool;

type CreateCompatibleDcFn = unsafe extern "system" fn(Hdc) -> Hdc;
type DeleteDcFn = unsafe extern "system" fn(Hdc) -> Bool;
type CreateCompatibleBitmapFn = unsafe extern "system" fn(Hdc, i32, i32) -> Hbitmap;
type SelectObjectFn = unsafe extern "system" fn(Hdc, Hgdiobj) -> Hgdiobj;
type DeleteObjectFn = unsafe extern "system" fn(Hgdiobj) -> Bool;
type BitBltFn = unsafe extern "system" fn(Hdc, i32, i32, i32, i32, Hdc, i32, i32, u32) -> Bool;
type GetDiBitsFn =
    unsafe extern "system" fn(Hdc, Hbitmap, u32, u32, *mut c_void, *mut BitmapInfo, u32) -> i32;

type OpenProcessFn = unsafe extern "system" fn(u32, Bool, u32) -> Handle;
type QueryFullProcessImageNameWFn =
    unsafe extern "system" fn(Handle, u32, *mut u16, *mut u32) -> Bool;
type CloseHandleFn = unsafe extern "system" fn(Handle) -> Bool;

struct WinGdiApi {
    _user32: Library,
    _gdi32: Library,
    _kernel32: Library,
    enum_display_monitors: EnumDisplayMonitorsFn,
    get_monitor_info_w: GetMonitorInfoWFn,
    get_system_metrics: GetSystemMetricsFn,
    get_dc: GetDcFn,
    get_window_dc: GetWindowDcFn,
    release_dc: ReleaseDcFn,
    enum_windows: EnumWindowsFn,
    is_window: IsWindowFn,
    is_window_visible: IsWindowVisibleFn,
    get_window_text_length_w: GetWindowTextLengthWFn,
    get_window_text_w: GetWindowTextWFn,
    get_window_rect: GetWindowRectFn,
    get_window_thread_process_id: GetWindowThreadProcessIdFn,
    print_window: PrintWindowFn,
    get_cursor_info: GetCursorInfoFn,
    get_icon_info: GetIconInfoFn,
    draw_icon_ex: DrawIconExFn,
    create_compatible_dc: CreateCompatibleDcFn,
    delete_dc: DeleteDcFn,
    create_compatible_bitmap: CreateCompatibleBitmapFn,
    select_object: SelectObjectFn,
    delete_object: DeleteObjectFn,
    bit_blt: BitBltFn,
    get_di_bits: GetDiBitsFn,
    open_process: OpenProcessFn,
    query_full_process_image_name_w: QueryFullProcessImageNameWFn,
    close_handle: CloseHandleFn,
}

// SAFETY: Loaded Windows system DLLs and their exported function pointers are immutable and safe
// to call from any thread.
unsafe impl Send for WinGdiApi {}
// SAFETY: All fields are immutable Win32 function pointers.
unsafe impl Sync for WinGdiApi {}

fn load_gdi_api() -> Result<WinGdiApi, CaptureError> {
    // SAFETY: Dynamically loads standard Windows system DLLs and resolves documented Win32 APIs.
    unsafe {
        let user32 = Library::new("user32.dll")
            .map_err(|e| CaptureError::Backend(format!("user32.dll: {e}")))?;
        let gdi32 = Library::new("gdi32.dll")
            .map_err(|e| CaptureError::Backend(format!("gdi32.dll: {e}")))?;
        let kernel32 = Library::new("kernel32.dll")
            .map_err(|e| CaptureError::Backend(format!("kernel32.dll: {e}")))?;

        macro_rules! sym {
            ($lib:expr, $name:literal) => {
                *$lib
                    .get($name)
                    .map_err(|e| CaptureError::Backend(format!("{}: {e}", stringify!($name))))?
            };
        }

        Ok(WinGdiApi {
            enum_display_monitors: sym!(user32, b"EnumDisplayMonitors\0"),
            get_monitor_info_w: sym!(user32, b"GetMonitorInfoW\0"),
            get_system_metrics: sym!(user32, b"GetSystemMetrics\0"),
            get_dc: sym!(user32, b"GetDC\0"),
            get_window_dc: sym!(user32, b"GetWindowDC\0"),
            release_dc: sym!(user32, b"ReleaseDC\0"),
            enum_windows: sym!(user32, b"EnumWindows\0"),
            is_window: sym!(user32, b"IsWindow\0"),
            is_window_visible: sym!(user32, b"IsWindowVisible\0"),
            get_window_text_length_w: sym!(user32, b"GetWindowTextLengthW\0"),
            get_window_text_w: sym!(user32, b"GetWindowTextW\0"),
            get_window_rect: sym!(user32, b"GetWindowRect\0"),
            get_window_thread_process_id: sym!(user32, b"GetWindowThreadProcessId\0"),
            print_window: sym!(user32, b"PrintWindow\0"),
            get_cursor_info: sym!(user32, b"GetCursorInfo\0"),
            get_icon_info: sym!(user32, b"GetIconInfo\0"),
            draw_icon_ex: sym!(user32, b"DrawIconEx\0"),
            create_compatible_dc: sym!(gdi32, b"CreateCompatibleDC\0"),
            delete_dc: sym!(gdi32, b"DeleteDC\0"),
            create_compatible_bitmap: sym!(gdi32, b"CreateCompatibleBitmap\0"),
            select_object: sym!(gdi32, b"SelectObject\0"),
            delete_object: sym!(gdi32, b"DeleteObject\0"),
            bit_blt: sym!(gdi32, b"BitBlt\0"),
            get_di_bits: sym!(gdi32, b"GetDIBits\0"),
            open_process: sym!(kernel32, b"OpenProcess\0"),
            query_full_process_image_name_w: sym!(kernel32, b"QueryFullProcessImageNameW\0"),
            close_handle: sym!(kernel32, b"CloseHandle\0"),
            _user32: user32,
            _gdi32: gdi32,
            _kernel32: kernel32,
        })
    }
}

struct MonitorCollect<'a> {
    api: &'a WinGdiApi,
    rects: Vec<Rect>,
}

/// # Safety
/// Invoked synchronously by `EnumDisplayMonitors` with `lparam` pointing to `MonitorCollect`.
unsafe extern "system" fn enum_monitor_cb(
    hmon: Hmonitor,
    _hdc: Hdc,
    _rect: *mut Rect,
    lparam: Lparam,
) -> Bool {
    if lparam == 0 {
        return 0;
    }
    // SAFETY: `lparam` points to a live `MonitorCollect` on the caller's stack.
    unsafe {
        let ctx = &mut *(lparam as *mut MonitorCollect<'_>);
        let mut info = MonitorInfo {
            cb_size: std::mem::size_of::<MonitorInfo>() as u32,
            rc_monitor: Rect::default(),
            rc_work: Rect::default(),
            dw_flags: 0,
        };
        if (ctx.api.get_monitor_info_w)(hmon, &mut info) != 0 {
            ctx.rects.push(info.rc_monitor);
        }
    }
    1
}

fn enumerate_monitor_rects(api: &WinGdiApi) -> Vec<Rect> {
    let mut ctx = MonitorCollect {
        api,
        rects: Vec::new(),
    };
    // SAFETY: `ctx` lives for the synchronous duration of `EnumDisplayMonitors`.
    unsafe {
        let _ = (api.enum_display_monitors)(
            null_mut(),
            null(),
            enum_monitor_cb,
            (&mut ctx as *mut MonitorCollect<'_>) as Lparam,
        );
    }
    if ctx.rects.is_empty() {
        // SAFETY: Fallback to primary display metrics if enumeration returned none.
        let (w, h) = unsafe {
            (
                (api.get_system_metrics)(SM_CXSCREEN),
                (api.get_system_metrics)(SM_CYSCREEN),
            )
        };
        if w > 0 && h > 0 {
            ctx.rects.push(Rect {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            });
        }
    }
    ctx.rects
}

fn fit_within(src_w: u32, src_h: u32, cap_w: u32, cap_h: u32) -> (u32, u32) {
    if cap_w == 0 || cap_h == 0 || src_w == 0 || src_h == 0 {
        return (src_w, src_h);
    }
    let factor = (cap_w as f64 / src_w as f64)
        .min(cap_h as f64 / src_h as f64)
        .min(1.0);
    (
        ((src_w as f64 * factor).round() as u32).max(1),
        ((src_h as f64 * factor).round() as u32).max(1),
    )
}

fn downscale_bgra(src: &[u8], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> Vec<u8> {
    let mut acc = vec![0u32; dst_w * dst_h * 4];
    let mut cnt = vec![0u32; dst_w * dst_h];
    for sy in 0..src_h {
        let dy = sy * dst_h / src_h;
        let row = &src[sy * src_w * 4..(sy + 1) * src_w * 4];
        for sx in 0..src_w {
            let dx = sx * dst_w / src_w;
            let di = dy * dst_w + dx;
            let s = &row[sx * 4..sx * 4 + 4];
            let a = di * 4;
            acc[a] += u32::from(s[0]);
            acc[a + 1] += u32::from(s[1]);
            acc[a + 2] += u32::from(s[2]);
            acc[a + 3] += u32::from(s[3]);
            cnt[di] += 1;
        }
    }
    let mut out = vec![0u8; dst_w * dst_h * 4];
    for (i, &c) in cnt.iter().enumerate() {
        let d = c.max(1);
        let a = i * 4;
        out[a] = (acc[a] / d) as u8;
        out[a + 1] = (acc[a + 1] / d) as u8;
        out[a + 2] = (acc[a + 2] / d) as u8;
        out[a + 3] = (acc[a + 3] / d) as u8;
    }
    out
}

/// Running Windows capture session; dropping or calling `stop` signals the worker thread to exit.
pub struct WindowsCaptureSession {
    stop: Arc<AtomicBool>,
}

impl CaptureSession for WindowsCaptureSession {
    fn stop(self: Box<Self>) {
        // Dropping signals stop.
    }
}

impl Drop for WindowsCaptureSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Enumerates connected Windows displays via `EnumDisplayMonitors`.
pub fn list_displays() -> anyhow::Result<Vec<DisplayInfo>> {
    let api = load_gdi_api()?;
    let rects = enumerate_monitor_rects(&api);
    Ok(rects
        .into_iter()
        .enumerate()
        .map(|(index, r)| DisplayInfo {
            index,
            width: (r.right - r.left).max(0) as u32,
            height: (r.bottom - r.top).max(0) as u32,
        })
        .collect())
}

/// Starts capturing Windows display `display_index` via GDI `BitBlt` + `GetDIBits`.
pub fn start_capture(
    config: CaptureConfig,
    display_index: usize,
    sink: FrameSink,
) -> anyhow::Result<Box<dyn CaptureSession>> {
    let api = load_gdi_api()?;
    let rects = enumerate_monitor_rects(&api);
    let monitor_rect = *rects
        .get(display_index)
        .ok_or(CaptureError::NoSuchDisplay(display_index))?;
    let w = (monitor_rect.right - monitor_rect.left).max(0) as u32;
    let h = (monitor_rect.bottom - monitor_rect.top).max(0) as u32;
    if w == 0 || h == 0 {
        return Err(CaptureError::NoSuchDisplay(display_index).into());
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let fps = config.fps.max(1);
    let show_cursor = config.show_cursor;
    let cap_w = config.width;
    let cap_h = config.height;
    let clock = config.clock.clone();

    std::thread::Builder::new()
        .name("rtci-win-screen-capture".into())
        .spawn(move || {
            let interval = Duration::from_micros(1_000_000 / u64::from(fps));
            let mut frame_idx = 0u64;
            let mut raw = vec![0u8; (w as usize) * (h as usize) * 4];
            let mut bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: w as i32,
                    bi_height: -(h as i32), // negative => top-down DIB
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0; 3],
            };

            while !stop_thread.load(Ordering::Relaxed) {
                // SAFETY: Acquires virtual-desktop DC, blits `monitor_rect` into a compatible
                // 32-bit DIB, optionally draws cursor, extracts BGRA pixels, and releases GDI handles.
                let ok = unsafe {
                    let screen_dc = (api.get_dc)(null_mut());
                    if screen_dc.is_null() {
                        false
                    } else {
                        let mem_dc = (api.create_compatible_dc)(screen_dc);
                        let bmp = (api.create_compatible_bitmap)(screen_dc, w as i32, h as i32);
                        let mut copied = false;
                        if !mem_dc.is_null() && !bmp.is_null() {
                            let old = (api.select_object)(mem_dc, bmp);
                            if (api.bit_blt)(
                                mem_dc,
                                0,
                                0,
                                w as i32,
                                h as i32,
                                screen_dc,
                                monitor_rect.left,
                                monitor_rect.top,
                                SRCCOPY | CAPTUREBLT,
                            ) != 0
                            {
                                if show_cursor {
                                    draw_cursor_onto_dc(
                                        &api,
                                        mem_dc,
                                        monitor_rect.left,
                                        monitor_rect.top,
                                    );
                                }
                                let lines = (api.get_di_bits)(
                                    mem_dc,
                                    bmp,
                                    0,
                                    h,
                                    raw.as_mut_ptr().cast(),
                                    &mut bmi,
                                    DIB_RGB_COLORS,
                                );
                                copied = lines > 0;
                            }
                            let _ = (api.select_object)(mem_dc, old);
                        }
                        if !bmp.is_null() {
                            let _ = (api.delete_object)(bmp);
                        }
                        if !mem_dc.is_null() {
                            let _ = (api.delete_dc)(mem_dc);
                        }
                        let _ = (api.release_dc)(null_mut(), screen_dc);
                        copied
                    }
                };

                if ok {
                    let ts = super::ts_micros(clock.as_ref(), frame_idx, fps);
                    frame_idx += 1;
                    let (dw, dh) = fit_within(w, h, cap_w, cap_h);
                    let data = if (dw, dh) != (w, h) {
                        Bytes::from(downscale_bgra(
                            &raw,
                            w as usize,
                            h as usize,
                            dw as usize,
                            dh as usize,
                        ))
                    } else {
                        Bytes::copy_from_slice(&raw)
                    };
                    let frame = Frame {
                        width: dw,
                        height: dh,
                        bytes_per_row: dw * 4,
                        format: PixelFormat::Bgra,
                        data,
                        capture_ts_micros: ts,
                    };
                    if sink.send(frame).is_err() {
                        break;
                    }
                }
                std::thread::sleep(interval);
            }
        })?;

    Ok(Box::new(WindowsCaptureSession { stop }))
}

/// # Safety
/// `mem_dc` must be a valid GDI device context for the captured monitor surface.
unsafe fn draw_cursor_onto_dc(api: &WinGdiApi, mem_dc: Hdc, origin_x: i32, origin_y: i32) {
    let mut ci = CursorInfo {
        cb_size: std::mem::size_of::<CursorInfo>() as u32,
        flags: 0,
        h_cursor: null_mut(),
        pt_screen_pos: Point::default(),
    };
    // SAFETY: Queries current cursor icon and draws it offset by `(origin_x, origin_y)`.
    unsafe {
        if (api.get_cursor_info)(&mut ci) != 0
            && (ci.flags & CURSOR_SHOWING) != 0
            && !ci.h_cursor.is_null()
        {
            let mut ii = IconInfo {
                f_icon: 0,
                x_hotspot: 0,
                y_hotspot: 0,
                hbm_mask: null_mut(),
                hbm_color: null_mut(),
            };
            let (hx, hy) = if (api.get_icon_info)(ci.h_cursor, &mut ii) != 0 {
                if !ii.hbm_mask.is_null() {
                    let _ = (api.delete_object)(ii.hbm_mask);
                }
                if !ii.hbm_color.is_null() {
                    let _ = (api.delete_object)(ii.hbm_color);
                }
                (ii.x_hotspot as i32, ii.y_hotspot as i32)
            } else {
                (0, 0)
            };
            let _ = (api.draw_icon_ex)(
                mem_dc,
                ci.pt_screen_pos.x - origin_x - hx,
                ci.pt_screen_pos.y - origin_y - hy,
                ci.h_cursor,
                0,
                0,
                0,
                null_mut(),
                DI_NORMAL,
            );
        }
    }
}

struct WindowCollect<'a> {
    api: &'a WinGdiApi,
    monitors: &'a [Rect],
    windows: Vec<WindowInfo>,
}

/// # Safety
/// Invoked synchronously by `EnumWindows` with `lparam` pointing to `WindowCollect`.
unsafe extern "system" fn enum_window_cb(hwnd: Hwnd, lparam: Lparam) -> Bool {
    if lparam == 0 || hwnd.is_null() {
        return 1;
    }
    // SAFETY: `lparam` points to a live `WindowCollect` on the caller's stack.
    unsafe {
        let ctx = &mut *(lparam as *mut WindowCollect<'_>);
        if (ctx.api.is_window_visible)(hwnd) == 0 {
            return 1;
        }
        let len = (ctx.api.get_window_text_length_w)(hwnd);
        if len <= 0 {
            return 1;
        }
        let mut rect = Rect::default();
        if (ctx.api.get_window_rect)(hwnd, &mut rect) == 0 {
            return 1;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return 1;
        }
        let mut title_buf = vec![0u16; (len as usize) + 1];
        let written =
            (ctx.api.get_window_text_w)(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        let title = if written > 0 {
            String::from_utf16_lossy(&title_buf[..written as usize])
        } else {
            String::new()
        };

        let mut pid = 0u32;
        let _ = (ctx.api.get_window_thread_process_id)(hwnd, &mut pid);
        let app_name = if pid != 0 {
            let proc_handle = (ctx.api.open_process)(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !proc_handle.is_null() {
                let mut path_buf = vec![0u16; 512];
                let mut path_len = path_buf.len() as u32;
                let ok = (ctx.api.query_full_process_image_name_w)(
                    proc_handle,
                    0,
                    path_buf.as_mut_ptr(),
                    &mut path_len,
                );
                let _ = (ctx.api.close_handle)(proc_handle);
                if ok != 0 && path_len > 0 {
                    let full = String::from_utf16_lossy(&path_buf[..path_len as usize]);
                    full.rsplit(['\\', '/']).next().unwrap_or(&full).to_owned()
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let cx = (rect.left + rect.right) / 2;
        let cy = (rect.top + rect.bottom) / 2;
        let display_id = ctx
            .monitors
            .iter()
            .position(|m| cx >= m.left && cx < m.right && cy >= m.top && cy < m.bottom)
            .map(|i| i as u32);

        ctx.windows.push(WindowInfo {
            id: hwnd as usize as u64,
            title,
            app_name,
            width,
            height,
            display_id,
        });
    }
    1
}

/// Enumerates visible titled top-level Windows windows via `EnumWindows`.
pub fn list_windows() -> Result<Vec<WindowInfo>, CaptureError> {
    let api = load_gdi_api()?;
    let monitors = enumerate_monitor_rects(&api);
    let mut ctx = WindowCollect {
        api: &api,
        monitors: &monitors,
        windows: Vec::new(),
    };
    // SAFETY: `ctx` lives for the synchronous duration of `EnumWindows`.
    unsafe {
        let _ = (api.enum_windows)(
            enum_window_cb,
            (&mut ctx as *mut WindowCollect<'_>) as Lparam,
        );
    }
    Ok(ctx.windows)
}

/// Starts capturing a single Windows `HWND` (`window_id`) using `PrintWindow` with a GDI
/// `BitBlt` fallback.
pub fn start_window_capture(
    config: CaptureConfig,
    window_id: u64,
    sink: FrameSink,
) -> Result<CaptureHandle, CaptureError> {
    let api = load_gdi_api()?;
    let hwnd = window_id as usize as Hwnd;
    // SAFETY: Validates that `hwnd` refers to a live window before spawning the capture thread.
    if hwnd.is_null() || unsafe { (api.is_window)(hwnd) } == 0 {
        return Err(CaptureError::NoSuchWindow(window_id));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let fps = config.fps.max(1);
    let cap_w = config.width;
    let cap_h = config.height;
    let clock = config.clock.clone();

    std::thread::Builder::new()
        .name("rtci-win-window-capture".into())
        .spawn(move || {
            let interval = Duration::from_micros(1_000_000 / u64::from(fps));
            let mut frame_idx = 0u64;
            let mut raw = Vec::new();
            while !stop_thread.load(Ordering::Relaxed) {
                let mut rect = Rect::default();
                // SAFETY: Validates `hwnd` and queries its current bounding rectangle.
                let valid = unsafe {
                    (api.is_window)(hwnd) != 0 && (api.get_window_rect)(hwnd, &mut rect) != 0
                };
                if !valid {
                    break;
                }
                let w = (rect.right - rect.left).max(0) as u32;
                let h = (rect.bottom - rect.top).max(0) as u32;
                if w == 0 || h == 0 {
                    std::thread::sleep(interval);
                    continue;
                }
                raw.resize((w as usize) * (h as usize) * 4, 0);
                let mut bmi = BitmapInfo {
                    bmi_header: BitmapInfoHeader {
                        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                        bi_width: w as i32,
                        bi_height: -(h as i32),
                        bi_planes: 1,
                        bi_bit_count: 32,
                        bi_compression: BI_RGB,
                        bi_size_image: 0,
                        bi_x_pels_per_meter: 0,
                        bi_y_pels_per_meter: 0,
                        bi_clr_used: 0,
                        bi_clr_important: 0,
                    },
                    bmi_colors: [0; 3],
                };
                // SAFETY: Captures window contents via `PrintWindow` (with `GetWindowDC` +
                // `BitBlt` fallback), extracts top-down 32-bpp BGRA bytes, and frees GDI objects.
                let copied = unsafe {
                    let win_dc = (api.get_window_dc)(hwnd);
                    if win_dc.is_null() {
                        false
                    } else {
                        let mem_dc = (api.create_compatible_dc)(win_dc);
                        let bmp = (api.create_compatible_bitmap)(win_dc, w as i32, h as i32);
                        let mut ok = false;
                        if !mem_dc.is_null() && !bmp.is_null() {
                            let old = (api.select_object)(mem_dc, bmp);
                            let rendered = (api.print_window)(hwnd, mem_dc, PW_RENDERFULLCONTENT)
                                != 0
                                || (api.bit_blt)(
                                    mem_dc, 0, 0, w as i32, h as i32, win_dc, 0, 0, SRCCOPY,
                                ) != 0;
                            if rendered {
                                ok = (api.get_di_bits)(
                                    mem_dc,
                                    bmp,
                                    0,
                                    h,
                                    raw.as_mut_ptr().cast(),
                                    &mut bmi,
                                    DIB_RGB_COLORS,
                                ) > 0;
                            }
                            let _ = (api.select_object)(mem_dc, old);
                        }
                        if !bmp.is_null() {
                            let _ = (api.delete_object)(bmp);
                        }
                        if !mem_dc.is_null() {
                            let _ = (api.delete_dc)(mem_dc);
                        }
                        let _ = (api.release_dc)(hwnd, win_dc);
                        ok
                    }
                };
                if copied {
                    let ts = super::ts_micros(clock.as_ref(), frame_idx, fps);
                    frame_idx += 1;
                    let (dw, dh) = fit_within(w, h, cap_w, cap_h);
                    let data = if (dw, dh) != (w, h) {
                        Bytes::from(downscale_bgra(
                            &raw,
                            w as usize,
                            h as usize,
                            dw as usize,
                            dh as usize,
                        ))
                    } else {
                        Bytes::copy_from_slice(&raw)
                    };
                    let frame = Frame {
                        width: dw,
                        height: dh,
                        bytes_per_row: dw * 4,
                        format: PixelFormat::Bgra,
                        data,
                        capture_ts_micros: ts,
                    };
                    if sink.send(frame).is_err() {
                        break;
                    }
                }
                std::thread::sleep(interval);
            }
        })
        .map_err(|e| CaptureError::Backend(format!("spawn window capture thread: {e}")))?;

    Ok(Box::new(WindowsCaptureSession { stop }))
}

// ---------------------------------------------------------------------------
// Windows WASAPI system-audio loopback (runtime COM via `ole32.dll`)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

const COINIT_MULTITHREADED: u32 = 0x0;
const CLSCTX_ALL: u32 = 0x17;
const E_RENDER: u32 = 0;
const E_CONSOLE: u32 = 0;
const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid {
    data1: 0xBCDE_0395,
    data2: 0xE52F,
    data3: 0x467C,
    data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};
const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid {
    data1: 0xA956_64D2,
    data2: 0x9614,
    data3: 0x4F35,
    data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};
const IID_IAUDIO_CLIENT: Guid = Guid {
    data1: 0x1CB9_AD4C,
    data2: 0xDBFA,
    data3: 0x4C32,
    data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
};
const IID_IAUDIO_CAPTURE_CLIENT: Guid = Guid {
    data1: 0xC8AD_BD64,
    data2: 0xE71E,
    data3: 0x48A0,
    data4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
};

type CoInitializeExFn = unsafe extern "system" fn(*mut c_void, u32) -> Hresult;
type CoCreateInstanceFn = unsafe extern "system" fn(
    *const Guid,
    *mut c_void,
    u32,
    *const Guid,
    *mut *mut c_void,
) -> Hresult;
type CoTaskMemFreeFn = unsafe extern "system" fn(*mut c_void);

/// # Safety
/// `obj` must be a valid COM interface pointer whose vtable contains a function matching `T` at `slot`.
unsafe fn com_vtbl<T: Copy>(obj: *mut c_void, slot: usize) -> T {
    // SAFETY: Standard Windows COM interface vtable layout.
    unsafe {
        let vtbl = *(obj as *const *const *const c_void);
        let fp = *vtbl.add(slot);
        std::mem::transmute_copy(&fp)
    }
}

/// # Safety
/// `obj` must be an owned COM interface pointer (or null).
unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        // SAFETY: `IUnknown::Release` is always vtable slot 2.
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 = com_vtbl(obj, 2);
            let _ = f(obj);
        }
    }
}

/// Resamples mono `f32` PCM from `src_rate` Hz to 48 000 Hz `i16`.
fn resample_mono_to_48k_i16(mono: &[f32], src_rate: u32) -> Vec<i16> {
    let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16;
    if mono.is_empty() || src_rate == 0 {
        return Vec::new();
    }
    if src_rate == 48_000 {
        return mono.iter().map(|&s| to_i16(s)).collect();
    }
    let out_len = ((mono.len() as u64) * 48_000 / u64::from(src_rate)).max(1) as usize;
    let ratio = src_rate as f64 / 48_000.0;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(mono.len() - 1);
        let next = (idx + 1).min(mono.len() - 1);
        let frac = (pos - idx as f64) as f32;
        let sample = mono[idx] * (1.0 - frac) + mono[next] * frac;
        out.push(to_i16(sample));
    }
    out
}

/// Starts capturing Windows desktop/system audio (mono 48 kHz `i16` PCM) using WASAPI loopback
/// via runtime-loaded `ole32.dll`.
pub fn start_audio_capture(
    _display_index: usize,
    sink: AudioSink,
) -> anyhow::Result<Box<dyn CaptureSession>> {
    // Probe `ole32.dll` synchronously so missing/broken COM surfaces immediately.
    // SAFETY: Dynamically probes whether `ole32.dll` can be loaded on this Windows host.
    let ole32 = unsafe { Library::new("ole32.dll") }
        .map_err(|e| CaptureError::Backend(format!("ole32.dll unavailable: {e}")))?;
    drop(ole32);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();

    std::thread::Builder::new()
        .name("rtci-win-wasapi-loopback".into())
        .spawn(move || {
            // SAFETY: Loads `ole32.dll` for the lifetime of this capture thread.
            let Ok(ole32) = (unsafe { Library::new("ole32.dll") }) else {
                return;
            };
            // SAFETY: Loads COM helpers from `ole32.dll`, initializes WASAPI loopback on the
            // default render endpoint, captures audio packets into `sink`, and releases all COM
            // objects before exit.
            unsafe {
                let Ok(co_init) = ole32.get::<CoInitializeExFn>(b"CoInitializeEx\0") else {
                    return;
                };
                let Ok(co_create) = ole32.get::<CoCreateInstanceFn>(b"CoCreateInstance\0") else {
                    return;
                };
                let Ok(co_free) = ole32.get::<CoTaskMemFreeFn>(b"CoTaskMemFree\0") else {
                    return;
                };

                let _ = co_init(null_mut(), COINIT_MULTITHREADED);

                let mut enumerator: *mut c_void = null_mut();
                if co_create(
                    &CLSID_MM_DEVICE_ENUMERATOR,
                    null_mut(),
                    CLSCTX_ALL,
                    &IID_IMM_DEVICE_ENUMERATOR,
                    &mut enumerator,
                ) < 0
                    || enumerator.is_null()
                {
                    return;
                }

                // IMMDeviceEnumerator::GetDefaultAudioEndpoint (vtable slot 4)
                let get_default: unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    u32,
                    *mut *mut c_void,
                ) -> Hresult = com_vtbl(enumerator, 4);
                let mut device: *mut c_void = null_mut();
                if get_default(enumerator, E_RENDER, E_CONSOLE, &mut device) < 0 || device.is_null()
                {
                    com_release(enumerator);
                    return;
                }

                // IMMDevice::Activate (vtable slot 3)
                let activate: unsafe extern "system" fn(
                    *mut c_void,
                    *const Guid,
                    u32,
                    *mut c_void,
                    *mut *mut c_void,
                ) -> Hresult = com_vtbl(device, 3);
                let mut audio_client: *mut c_void = null_mut();
                if activate(
                    device,
                    &IID_IAUDIO_CLIENT,
                    CLSCTX_ALL,
                    null_mut(),
                    &mut audio_client,
                ) < 0
                    || audio_client.is_null()
                {
                    com_release(device);
                    com_release(enumerator);
                    return;
                }

                // IAudioClient::GetMixFormat (slot 8)
                let get_mix_fmt: unsafe extern "system" fn(
                    *mut c_void,
                    *mut *mut WaveFormatEx,
                ) -> Hresult = com_vtbl(audio_client, 8);
                let mut mix_fmt_ptr: *mut WaveFormatEx = null_mut();
                if get_mix_fmt(audio_client, &mut mix_fmt_ptr) < 0 || mix_fmt_ptr.is_null() {
                    com_release(audio_client);
                    com_release(device);
                    com_release(enumerator);
                    return;
                }
                let mix_fmt = *mix_fmt_ptr;

                // IAudioClient::Initialize (slot 3): 100 ms buffer in 100 ns units = 1_000_000
                let initialize: unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    u32,
                    i64,
                    i64,
                    *const WaveFormatEx,
                    *const Guid,
                ) -> Hresult = com_vtbl(audio_client, 3);
                let hr = initialize(
                    audio_client,
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    1_000_000,
                    0,
                    mix_fmt_ptr,
                    null(),
                );
                co_free(mix_fmt_ptr.cast());
                if hr < 0 {
                    com_release(audio_client);
                    com_release(device);
                    com_release(enumerator);
                    return;
                }

                // IAudioClient::GetService (slot 14)
                let get_service: unsafe extern "system" fn(
                    *mut c_void,
                    *const Guid,
                    *mut *mut c_void,
                ) -> Hresult = com_vtbl(audio_client, 14);
                let mut capture_client: *mut c_void = null_mut();
                if get_service(
                    audio_client,
                    &IID_IAUDIO_CAPTURE_CLIENT,
                    &mut capture_client,
                ) < 0
                    || capture_client.is_null()
                {
                    com_release(audio_client);
                    com_release(device);
                    com_release(enumerator);
                    return;
                }

                // IAudioClient::Start (slot 10) / Stop (slot 11)
                let start: unsafe extern "system" fn(*mut c_void) -> Hresult =
                    com_vtbl(audio_client, 10);
                let stop_client: unsafe extern "system" fn(*mut c_void) -> Hresult =
                    com_vtbl(audio_client, 11);
                if start(audio_client) < 0 {
                    com_release(capture_client);
                    com_release(audio_client);
                    com_release(device);
                    com_release(enumerator);
                    return;
                }

                // IAudioCaptureClient: GetBuffer (slot 3), ReleaseBuffer (slot 4), GetNextPacketSize (slot 5)
                let get_buffer: unsafe extern "system" fn(
                    *mut c_void,
                    *mut *mut u8,
                    *mut u32,
                    *mut u32,
                    *mut u64,
                    *mut u64,
                ) -> Hresult = com_vtbl(capture_client, 3);
                let release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> Hresult =
                    com_vtbl(capture_client, 4);
                let get_next_pkt: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hresult =
                    com_vtbl(capture_client, 5);

                let channels = mix_fmt.n_channels.max(1) as usize;
                let bits = mix_fmt.w_bits_per_sample;
                let is_float = (mix_fmt.w_format_tag == WAVE_FORMAT_IEEE_FLOAT
                    || mix_fmt.w_format_tag == WAVE_FORMAT_EXTENSIBLE)
                    && bits == 32;
                let is_pcm16 = mix_fmt.w_format_tag == WAVE_FORMAT_PCM && bits == 16;

                let mut mono_f32 = Vec::new();
                while !stop_thread.load(Ordering::Relaxed) {
                    let mut pkt_frames = 0u32;
                    if get_next_pkt(capture_client, &mut pkt_frames) < 0 || pkt_frames == 0 {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    let mut data_ptr: *mut u8 = null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    if get_buffer(
                        capture_client,
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        null_mut(),
                        null_mut(),
                    ) < 0
                    {
                        break;
                    }
                    mono_f32.clear();
                    let nf = num_frames as usize;
                    if (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null() {
                        mono_f32.resize(nf, 0.0);
                    } else if is_float {
                        let samples =
                            std::slice::from_raw_parts(data_ptr.cast::<f32>(), nf * channels);
                        mono_f32.extend(
                            samples
                                .chunks_exact(channels)
                                .map(|ch| ch.iter().copied().sum::<f32>() / channels as f32),
                        );
                    } else if is_pcm16 {
                        let samples =
                            std::slice::from_raw_parts(data_ptr.cast::<i16>(), nf * channels);
                        mono_f32.extend(samples.chunks_exact(channels).map(|ch| {
                            ch.iter().map(|&s| f32::from(s) / 32768.0).sum::<f32>()
                                / channels as f32
                        }));
                    }
                    let _ = release_buffer(capture_client, num_frames);
                    if !mono_f32.is_empty() {
                        let pcm48 = resample_mono_to_48k_i16(&mono_f32, mix_fmt.n_samples_per_sec);
                        if !pcm48.is_empty() && sink.send(pcm48).is_err() {
                            break;
                        }
                    }
                }

                let _ = stop_client(audio_client);
                com_release(capture_client);
                com_release(audio_client);
                com_release(device);
                com_release(enumerator);
            }
        })?;

    Ok(Box::new(WindowsCaptureSession { stop }))
}
