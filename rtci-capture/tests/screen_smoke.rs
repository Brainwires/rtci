//! Headless-safe smoke tests for `rtci-capture` covering both default (`synthetic`) builds
//! and `--features screen` OS screen/window enumeration & capture builder APIs.
//!
//! Designed to pass reliably in headless CI environments (Linux without X11/Wayland, macOS
//! without Screen Recording TCC permission, headless Windows sessions): OS queries must either
//! return valid metadata OR return a clean structured error without panicking, hanging, or
//! crashing.

use std::sync::mpsc;

use rtci_capture::{
    CaptureConfig, CaptureError, CaptureSource, PixelFormat, list_displays, list_windows,
    primary_monitor_rect, start_audio_capture, start_capture, start_window_capture,
};

#[cfg(feature = "synthetic")]
#[test]
fn synthetic_screen_and_pattern_source_smoke() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use rtci_capture::{
        PatternPixel, PatternSource, SyntheticScreen, VideoFormat, VideoFrame, VideoSource,
    };

    // Builder + custom deterministic timestamp clock.
    let tick = Arc::new(AtomicU64::new(100));
    let tick_clone = Arc::clone(&tick);
    let cfg = CaptureConfig {
        width: 32,
        height: 16,
        fps: 120,
        show_cursor: false,
        capture_source: CaptureSource::Virtual,
        restore_token: Some("test-token".to_owned()),
        clock: None,
    }
    .with_clock(move || tick_clone.fetch_add(1_000, Ordering::Relaxed));

    // Debug formatting redacts restore_token and does not panic.
    let dbg = format!("{cfg:?}");
    assert!(dbg.contains("CaptureConfig"));
    assert!(!dbg.contains("test-token"));

    // Synthetic window enumeration & nonexistent window rejection.
    let windows = SyntheticScreen::list_windows();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].id, SyntheticScreen::SYNTHETIC_WINDOW_ID);
    let (bad_tx, _bad_rx) = mpsc::channel();
    assert!(matches!(
        SyntheticScreen::start_window(cfg.clone(), u64::MAX, bad_tx),
        Err(CaptureError::NoSuchWindow(u64::MAX))
    ));

    // Exercise all PixelFormat variants cleanly and stop immediately after first frame.
    for fmt in [
        PixelFormat::Bgra,
        PixelFormat::Rgba1010102,
        PixelFormat::P010,
        PixelFormat::I444,
    ] {
        let (tx, rx) = mpsc::channel();
        let session = SyntheticScreen::start_with_format(cfg.clone(), fmt, tx);
        let frame = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("synthetic frame delivered");
        assert_eq!(frame.width, 32);
        assert_eq!(frame.height, 16);
        assert_eq!(frame.format, fmt);
        assert!(!frame.data.is_empty());
        assert!(frame.capture_ts_micros >= 100);
        assert!(session.restore_token().is_none());
        session.stop();
    }

    // Synthetic PatternSource produces valid I420 frames with zero OS dependencies.
    let mut pattern = PatternSource::with_pixel(
        VideoFormat {
            width: 64,
            height: 48,
            fps: 30,
        },
        PatternPixel::I420,
    );
    let frame = pattern
        .next_frame(Duration::from_millis(50))
        .expect("next_frame ok")
        .expect("frame produced");
    match frame {
        VideoFrame::I420(i420) => {
            assert_eq!(i420.width, 64);
            assert_eq!(i420.height, 48);
        }
        other => panic!("expected I420 frame, got {other:?}"),
    }
}

#[cfg(not(feature = "screen"))]
#[test]
fn screen_apis_report_unsupported_when_feature_disabled() {
    assert!(primary_monitor_rect().is_none());

    let err = list_displays().expect_err("list_displays without screen feature");
    assert!(matches!(
        err.downcast_ref::<CaptureError>(),
        Some(CaptureError::Unsupported)
    ));
    assert!(matches!(list_windows(), Err(CaptureError::Unsupported)));

    let (ftx, _frx) = mpsc::channel();
    let cap_err = start_capture(CaptureConfig::default(), 0, ftx)
        .err()
        .expect("start_capture without screen feature");
    assert!(matches!(
        cap_err.downcast_ref::<CaptureError>(),
        Some(CaptureError::Unsupported)
    ));

    let (wtx, _wrx) = mpsc::channel();
    assert!(matches!(
        start_window_capture(CaptureConfig::default(), 0, wtx),
        Err(CaptureError::Unsupported)
    ));

    let (atx, _arx) = mpsc::channel();
    let audio_err = start_audio_capture(0, atx)
        .err()
        .expect("start_audio_capture without screen feature");
    assert!(matches!(
        audio_err.downcast_ref::<CaptureError>(),
        Some(CaptureError::Unsupported)
    ));
}

#[cfg(feature = "screen")]
#[test]
fn screen_enumeration_and_invalid_targets_are_headless_safe() {
    // 1. primary_monitor_rect() must never panic; if present, dimensions must be finite.
    if let Some(rect) = primary_monitor_rect() {
        assert!(rect.mw.is_finite() && rect.mh.is_finite());
        assert!(rect.dw.is_finite() && rect.dh.is_finite());
        assert!(rect.mw >= 0.0 && rect.mh >= 0.0);
    }

    // 2. Display enumeration: either succeeds with valid display geometry OR returns a clean
    //    error on headless runners / without Screen Recording permission.
    match list_displays() {
        Ok(displays) => {
            for (expected_idx, display) in displays.iter().enumerate() {
                assert_eq!(display.index, expected_idx);
                assert!(display.width > 0, "display {expected_idx} had 0 width");
                assert!(display.height > 0, "display {expected_idx} had 0 height");
            }
        }
        Err(err) => {
            assert!(
                !err.to_string().is_empty(),
                "headless list_displays error must carry a diagnostic message"
            );
        }
    }

    // 3. Window enumeration: either succeeds with valid windows OR returns a structured error.
    match list_windows() {
        Ok(windows) => {
            for w in &windows {
                assert!(
                    w.width > 0 && w.height > 0,
                    "invalid window geometry: {w:?}"
                );
            }
        }
        Err(err) => {
            assert!(
                !err.to_string().is_empty(),
                "headless list_windows error must carry a diagnostic message"
            );
        }
    }

    // 4. Out-of-bounds display index must fail cleanly (NoSuchDisplay or Backend error),
    //    never panic or hang.
    let cfg = CaptureConfig {
        width: 320,
        height: 240,
        fps: 15,
        show_cursor: false,
        capture_source: CaptureSource::Monitor,
        restore_token: None,
        clock: None,
    };
    let (ftx, _frx) = mpsc::channel();
    let display_err = start_capture(cfg.clone(), usize::MAX, ftx)
        .err()
        .expect("usize::MAX display index must return an error");
    assert!(!display_err.to_string().is_empty());

    // 5. Nonexistent window ID must fail cleanly (NoSuchWindow or Backend error).
    let (wtx, _wrx) = mpsc::channel();
    let window_err = start_window_capture(cfg, u64::MAX, wtx)
        .err()
        .expect("u64::MAX window id must return an error");
    assert!(!window_err.to_string().is_empty());

    // 6. Out-of-bounds audio display index must fail cleanly or open safely (if opened on a
    //    desktop with audio backend ignoring display_index, stop it immediately).
    let (atx, _arx) = mpsc::channel();
    match start_audio_capture(usize::MAX, atx) {
        Ok(session) => session.stop(),
        Err(err) => assert!(!err.to_string().is_empty()),
    }
}
