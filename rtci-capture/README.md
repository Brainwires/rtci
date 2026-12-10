# rtci-capture

Device-independent video, camera, and screen capture for [`rtci`](https://crates.io/crates/rtci).

## Features

- **`synthetic`** (default, pure Rust): deterministic SMPTE-style moving test pattern (`PatternSource`, `TestPattern`) and headless synthetic screen capture (`SyntheticScreen`).
- **`convert`** (pure Rust): pixel-format conversion (`NV12` / `YUYV` / `RGB` / `BGRA` / `RGBA` / `MJPEG` <-> `I420`) via `yuv` + `zune-jpeg`.
- **`scale`** (pure Rust SIMD): reusable BGRA crop + resize `Scaler` & `CropRect` via `fast_image_resize`.
- **`camera`**: OS webcam capture (`nokhwa`: AVFoundation, Media Foundation, V4L2).
- **`screen`**: OS screen capture:
  - macOS: ScreenCaptureKit video + desktop audio (`objc2` bindings, zero Swift/Metal build step).
  - Linux: X11 (`x11rb` with self-contained SSH/systemd display discovery), GNOME Wayland (`org.gnome.Mutter.ScreenCast` + PipeWire), and generic Wayland (`xdg-desktop-portal` + PipeWire).

## License

Dual-licensed under MIT or Apache-2.0, at your option.
