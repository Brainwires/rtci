//! Raw video frames (I420, NV12, YUYV, RGB24, BGR24, MJPEG) and pixel-format conversion.

use crate::MediaError;

/// One picture, I420 (planar Y, U, V; chroma halved both ways), tightly packed.
#[derive(Clone, PartialEq, Eq)]
pub struct I420Frame {
    /// Picture width in pixels.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    data: Vec<u8>,
}

impl std::fmt::Debug for I420Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "I420Frame({}x{})", self.width, self.height)
    }
}

impl I420Frame {
    /// A frame of zeroes (dark green; see [`I420Frame::black`]).
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h) = (width as usize, height as usize);
        let chroma = w.div_ceil(2) * h.div_ceil(2);
        Self {
            width,
            height,
            data: vec![0; w * h + 2 * chroma],
        }
    }

    /// A black picture (limited range: Y 16, chroma 128): what a muted camera sends.
    pub fn black(width: u32, height: u32) -> Self {
        let mut f = Self::new(width, height);
        f.plane_mut(0).fill(16);
        f.plane_mut(1).fill(128);
        f.plane_mut(2).fill(128);
        f
    }

    /// Width and height of the chroma planes.
    pub fn chroma_dims(&self) -> (usize, usize) {
        (
            (self.width as usize).div_ceil(2),
            (self.height as usize).div_ceil(2),
        )
    }

    fn plane_range(&self, plane: usize) -> std::ops::Range<usize> {
        let luma = self.width as usize * self.height as usize;
        let (cw, ch) = self.chroma_dims();
        let chroma = cw * ch;
        match plane {
            0 => 0..luma,
            1 => luma..luma + chroma,
            _ => luma + chroma..luma + 2 * chroma,
        }
    }

    /// Y, U and V planes back to back (what the VP8 encoder takes).
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Plane 0 is Y, 1 is U, 2 is V.
    pub fn plane(&self, plane: usize) -> &[u8] {
        &self.data[self.plane_range(plane)]
    }

    /// Mutable slice for plane `0` (Y), `1` (U), or `2` (V).
    pub fn plane_mut(&mut self, plane: usize) -> &mut [u8] {
        let range = self.plane_range(plane);
        &mut self.data[range]
    }

    /// The three planes, mutable at once.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let (u, v) = (self.plane_range(1), self.plane_range(2));
        let (y, chroma) = self.data.split_at_mut(u.start);
        let (u_plane, v_plane) = chroma.split_at_mut(v.start - u.start);
        (y, u_plane, v_plane)
    }

    /// The luma plane's mean and spread: a cheap "this is a picture, not a flat fill" check.
    pub fn luma_stats(&self) -> (f64, f64) {
        let y = self.plane(0);
        let n = y.len().max(1) as f64;
        let mean = y.iter().map(|&v| v as f64).sum::<f64>() / n;
        let var = y.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / n;
        (mean, var.sqrt())
    }

    /// The same picture as NV12 (what many cameras deliver).
    pub fn to_nv12(&self) -> VideoFrame {
        let mut data = Vec::with_capacity(self.data.len());
        data.extend_from_slice(self.plane(0));
        for (u, v) in self.plane(1).iter().zip(self.plane(2)) {
            data.push(*u);
            data.push(*v);
        }
        VideoFrame::Nv12 {
            width: self.width,
            height: self.height,
            data,
        }
    }

    /// The same picture as packed 4:2:2 YUYV (what most USB cameras deliver); each chroma
    /// row is used for two picture rows.
    pub fn to_yuyv(&self) -> VideoFrame {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, _) = self.chroma_dims();
        let (y, u, v) = (self.plane(0), self.plane(1), self.plane(2));
        let mut data = Vec::with_capacity(cw * 4 * h);
        for row in 0..h {
            let chroma = (row / 2) * cw;
            for pair in 0..cw {
                let x = pair * 2;
                data.push(y[row * w + x]);
                data.push(u[chroma + pair]);
                // An odd width repeats its last pixel.
                data.push(y[row * w + (x + 1).min(w - 1)]);
                data.push(v[chroma + pair]);
            }
        }
        VideoFrame::Yuyv {
            width: self.width,
            height: self.height,
            data,
        }
    }

    /// This picture at `width` x `height`: cropped around its centre to the target's aspect
    /// ratio, then scaled (a 2x2 mean for an exact halving, bilinear otherwise). Returns a
    /// clone when the size already matches.
    pub fn scaled_to(&self, width: u32, height: u32) -> I420Frame {
        if (self.width, self.height) == (width, height) || self.width == 0 || self.height == 0 {
            return self.clone();
        }
        let mut out = I420Frame::new(width, height);
        if width == 0 || height == 0 {
            return out;
        }
        // The crop, in luma pixels, kept even so the chroma crop is exact.
        let (sw, sh) = (u64::from(self.width), u64::from(self.height));
        let (tw, th) = (u64::from(width), u64::from(height));
        let (crop_w, crop_h) = if sw * th > sh * tw {
            (((sh * tw / th) & !1).clamp(2.min(sw), sw), sh)
        } else {
            (sw, ((sw * th / tw) & !1).clamp(2.min(sh), sh))
        };
        let x0 = (((sw - crop_w) / 2) & !1) as usize;
        let y0 = (((sh - crop_h) / 2) & !1) as usize;
        let (crop_w, crop_h) = (crop_w as usize, crop_h as usize);

        let (src_cw, _) = self.chroma_dims();
        let (dst_cw, dst_ch) = out.chroma_dims();
        let src_w = self.width as usize;
        let (dw, dh) = (width as usize, height as usize);
        let crop_cw = crop_w.div_ceil(2);
        let crop_ch = crop_h.div_ceil(2);
        let (y, u, v) = out.planes_mut();
        scale_plane(self.plane(0), src_w, (x0, y0, crop_w, crop_h), y, (dw, dh));
        for (plane, dst) in [(1, u), (2, v)] {
            scale_plane(
                self.plane(plane),
                src_cw,
                (x0 / 2, y0 / 2, crop_cw, crop_ch),
                dst,
                (dst_cw, dst_ch),
            );
        }
        out
    }
}

/// Scale the `(x, y, w, h)` region of a plane (`stride` bytes per row) into `dst` (`dw` x `dh`,
/// tightly packed).
fn scale_plane(
    src: &[u8],
    stride: usize,
    (x0, y0, w, h): (usize, usize, usize, usize),
    dst: &mut [u8],
    (dw, dh): (usize, usize),
) {
    if w == 0 || h == 0 || dw == 0 || dh == 0 {
        return;
    }
    if w == dw && h == dh {
        for row in 0..dh {
            let s = (y0 + row) * stride + x0;
            dst[row * dw..(row + 1) * dw].copy_from_slice(&src[s..s + dw]);
        }
        return;
    }
    if w == dw * 2 && h == dh * 2 {
        for row in 0..dh {
            let a = (y0 + row * 2) * stride + x0;
            let b = a + stride;
            let out = &mut dst[row * dw..(row + 1) * dw];
            for (col, o) in out.iter_mut().enumerate() {
                let i = col * 2;
                let sum = u16::from(src[a + i])
                    + u16::from(src[a + i + 1])
                    + u16::from(src[b + i])
                    + u16::from(src[b + i + 1]);
                *o = ((sum + 2) / 4) as u8;
            }
        }
        return;
    }
    // Bilinear, 16.16 fixed point, sampling at pixel centres.
    let x_step = ((w as u64) << 16) / dw as u64;
    let y_step = ((h as u64) << 16) / dh as u64;
    for row in 0..dh {
        let sy = ((row as u64 * y_step + y_step / 2).saturating_sub(1 << 15))
            .min(((h - 1) as u64) << 16);
        let (iy, fy) = ((sy >> 16) as usize, (sy & 0xffff) as u32);
        let iy1 = (iy + 1).min(h - 1);
        let top = (y0 + iy) * stride + x0;
        let bottom = (y0 + iy1) * stride + x0;
        let out = &mut dst[row * dw..(row + 1) * dw];
        for (col, o) in out.iter_mut().enumerate() {
            let sx = ((col as u64 * x_step + x_step / 2).saturating_sub(1 << 15))
                .min(((w - 1) as u64) << 16);
            let (ix, fx) = ((sx >> 16) as usize, (sx & 0xffff) as u32);
            let ix1 = (ix + 1).min(w - 1);
            let lerp = |a: u8, b: u8, f: u32| (u32::from(a) * (65_536 - f) + u32::from(b) * f) >> 8;
            let t = lerp(src[top + ix], src[top + ix1], fx);
            let b = lerp(src[bottom + ix], src[bottom + ix1], fx);
            // t and b carry 8 fractional bits.
            let value =
                (u64::from(t) * u64::from(65_536 - fy) + u64::from(b) * u64::from(fy) + (1 << 23))
                    >> 24;
            *o = value.min(255) as u8;
        }
    }
}

/// One picture as a camera or a decoder delivers it. Every variant is tightly packed (no row
/// padding) at `width` x `height`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum VideoFrame {
    /// Planar 4:2:0.
    I420(I420Frame),
    /// The Y plane, then one plane of interleaved U and V at half size both ways.
    Nv12 {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed NV12 bytes.
        data: Vec<u8>,
    },
    /// Packed 4:2:2, `Y0 U Y1 V` per two pixels (YUY2).
    Yuyv {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed YUYV bytes.
        data: Vec<u8>,
    },
    /// Three bytes per pixel, red first.
    Rgb24 {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed RGB24 bytes.
        data: Vec<u8>,
    },
    /// Three bytes per pixel, blue first.
    Bgr24 {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed BGR24 bytes.
        data: Vec<u8>,
    },
    /// One JPEG image (motion JPEG from a USB camera).
    Mjpeg {
        /// Announced width in pixels.
        width: u32,
        /// Announced height in pixels.
        height: u32,
        /// Raw JPEG bytes.
        data: Vec<u8>,
    },
    /// 10-bit packed `R10G10B10A2` (little-endian `u32` per pixel: `R` bits 0..10, `G` bits
    /// 10..20, `B` bits 20..30, `A` bits 30..32) for HDR10 / HLG capture pipelines.
    Rgba1010102 {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed 4-byte-per-pixel `R10G10B10A2` bytes.
        data: Vec<u8>,
    },
    /// 10-bit 4:2:0 semi-planar `P010` (MSB-aligned little-endian `u16` Y plane followed by
    /// interleaved `u16` UV plane) for zero-truncation 10-bit HDR capture.
    P010 {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed `P010` bytes (`(w * h + 2 * cw * ch) * 2`).
        data: Vec<u8>,
    },
    /// 8-bit 4:4:4 planar Y, U, V at full chroma resolution for crisp text/CAD capture.
    I444 {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Tightly-packed Y, U, V planes (`3 * width * height` bytes).
        data: Vec<u8>,
    },
}

impl VideoFrame {
    /// The picture's size (for MJPEG: what the camera announced).
    pub fn size(&self) -> (u32, u32) {
        match self {
            VideoFrame::I420(f) => (f.width, f.height),
            VideoFrame::Nv12 { width, height, .. }
            | VideoFrame::Yuyv { width, height, .. }
            | VideoFrame::Rgb24 { width, height, .. }
            | VideoFrame::Bgr24 { width, height, .. }
            | VideoFrame::Mjpeg { width, height, .. }
            | VideoFrame::Rgba1010102 { width, height, .. }
            | VideoFrame::P010 { width, height, .. }
            | VideoFrame::I444 { width, height, .. } => (*width, *height),
        }
    }

    /// The format's name, for logs.
    pub fn format_name(&self) -> &'static str {
        match self {
            VideoFrame::I420(_) => "I420",
            VideoFrame::Nv12 { .. } => "NV12",
            VideoFrame::Yuyv { .. } => "YUYV",
            VideoFrame::Rgb24 { .. } => "RGB24",
            VideoFrame::Bgr24 { .. } => "BGR24",
            VideoFrame::Mjpeg { .. } => "MJPEG",
            VideoFrame::Rgba1010102 { .. } => "RGBA1010102",
            VideoFrame::P010 { .. } => "P010",
            VideoFrame::I444 { .. } => "I444",
        }
    }

    /// Convert to I420 (BT.601 limited range for 8-bit RGB formats; BT.709 limited range for
    /// 10-bit `Rgba1010102`; YUV formats keep their levels with proper rounding for `P010` and
    /// 2x2 chroma averaging for `I444`). `I420`, `NV12`, `Rgba1010102`, `P010`, and `I444` need
    /// no feature; the others need `convert`.
    pub fn into_i420(self) -> Result<I420Frame, MediaError> {
        match self {
            VideoFrame::I420(f) => Ok(f),
            VideoFrame::Nv12 {
                width,
                height,
                data,
            } => nv12_to_i420(width, height, &data),
            VideoFrame::P010 {
                width,
                height,
                data,
            } => p010_bytes_to_i420(width, height, &data),
            VideoFrame::I444 {
                width,
                height,
                data,
            } => i444_bytes_to_i420(width, height, &data),
            VideoFrame::Rgba1010102 {
                width,
                height,
                data,
            } => rgba1010102_to_i420(width, height, &data),
            #[cfg(feature = "convert")]
            other => convert::to_i420(other),
            #[cfg(not(feature = "convert"))]
            other => Err(MediaError::Format(format!(
                "{} needs the `convert` feature",
                other.format_name()
            ))),
        }
    }
}

fn short_buffer(what: &str, width: u32, height: u32, got: usize, want: usize) -> MediaError {
    MediaError::Format(format!(
        "{what} {width}x{height}: {got} bytes, expected {want}"
    ))
}

fn nv12_to_i420(width: u32, height: u32, data: &[u8]) -> Result<I420Frame, MediaError> {
    let mut out = I420Frame::new(width, height);
    let luma = width as usize * height as usize;
    let (cw, ch) = out.chroma_dims();
    let want = luma + 2 * cw * ch;
    if data.len() < want {
        return Err(short_buffer("NV12", width, height, data.len(), want));
    }
    let (y, u, v) = out.planes_mut();
    y.copy_from_slice(&data[..luma]);
    for ((pair, u), v) in data[luma..want]
        .as_chunks::<2>()
        .0
        .iter()
        .zip(u.iter_mut())
        .zip(v.iter_mut())
    {
        *u = pair[0];
        *v = pair[1];
    }
    Ok(out)
}

fn p010_bytes_to_i420(width: u32, height: u32, data: &[u8]) -> Result<I420Frame, MediaError> {
    let mut out = I420Frame::new(width, height);
    let luma_samples = width as usize * height as usize;
    let (cw, ch) = out.chroma_dims();
    let y_bytes = luma_samples * 2;
    let uv_bytes = cw * ch * 4;
    let want = y_bytes + uv_bytes;
    if data.len() < want {
        return Err(short_buffer("P010", width, height, data.len(), want));
    }
    let (y, u, v) = out.planes_mut();
    for (i, dst) in y.iter_mut().enumerate() {
        let sample = u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]);
        *dst = ((u32::from(sample) + 128) >> 8).min(255) as u8;
    }
    let uv = &data[y_bytes..want];
    for i in 0..(cw * ch) {
        let su = u16::from_le_bytes([uv[i * 4], uv[i * 4 + 1]]);
        let sv = u16::from_le_bytes([uv[i * 4 + 2], uv[i * 4 + 3]]);
        u[i] = ((u32::from(su) + 128) >> 8).min(255) as u8;
        v[i] = ((u32::from(sv) + 128) >> 8).min(255) as u8;
    }
    Ok(out)
}

fn i444_bytes_to_i420(width: u32, height: u32, data: &[u8]) -> Result<I420Frame, MediaError> {
    let w = width as usize;
    let h = height as usize;
    let plane = w * h;
    let want = plane * 3;
    if data.len() < want {
        return Err(short_buffer("I444", width, height, data.len(), want));
    }
    let mut out = I420Frame::new(width, height);
    let (cw, ch) = out.chroma_dims();
    let (y, u, v) = out.planes_mut();
    y.copy_from_slice(&data[..plane]);
    let src_u = &data[plane..2 * plane];
    let src_v = &data[2 * plane..3 * plane];
    for cy in 0..ch {
        let y0 = cy * 2;
        let y1 = (y0 + 1).min(h.saturating_sub(1));
        for cx in 0..cw {
            let x0 = cx * 2;
            let x1 = (x0 + 1).min(w.saturating_sub(1));
            let su = u16::from(src_u[y0 * w + x0])
                + u16::from(src_u[y0 * w + x1])
                + u16::from(src_u[y1 * w + x0])
                + u16::from(src_u[y1 * w + x1]);
            let sv = u16::from(src_v[y0 * w + x0])
                + u16::from(src_v[y0 * w + x1])
                + u16::from(src_v[y1 * w + x0])
                + u16::from(src_v[y1 * w + x1]);
            u[cy * cw + cx] = ((su + 2) / 4) as u8;
            v[cy * cw + cx] = ((sv + 2) / 4) as u8;
        }
    }
    Ok(out)
}

fn rgba1010102_to_i420(width: u32, height: u32, data: &[u8]) -> Result<I420Frame, MediaError> {
    let w = width as usize;
    let h = height as usize;
    let want = w * h * 4;
    if data.len() < want {
        return Err(short_buffer("RGBA1010102", width, height, data.len(), want));
    }
    let mut out = I420Frame::new(width, height);
    let (cw, ch) = out.chroma_dims();
    let (y_dst, u_dst, v_dst) = out.planes_mut();
    let mut cb_sum = vec![0.0f64; cw * ch];
    let mut cr_sum = vec![0.0f64; cw * ch];
    let mut cnt = vec![0u32; cw * ch];
    // BT.709 limited-range conversion from 10-bit RGB samples.
    const KR: f64 = 0.2126;
    const KB: f64 = 0.0722;
    const KG: f64 = 1.0 - KR - KB;
    for row in 0..h {
        let cy = row / 2;
        for col in 0..w {
            let off = (row * w + col) * 4;
            let word = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
            let r = (word & 0x3FF) as f64 / 1023.0;
            let g = ((word >> 10) & 0x3FF) as f64 / 1023.0;
            let b = ((word >> 20) & 0x3FF) as f64 / 1023.0;
            let yp = KR * r + KG * g + KB * b;
            y_dst[row * w + col] = (yp * 219.0 + 16.0).round().clamp(16.0, 235.0) as u8;
            let cidx = cy * cw + (col / 2);
            cb_sum[cidx] += (b - yp) / (2.0 * (1.0 - KB));
            cr_sum[cidx] += (r - yp) / (2.0 * (1.0 - KR));
            cnt[cidx] += 1;
        }
    }
    for i in 0..(cw * ch) {
        let n = f64::from(cnt[i].max(1));
        u_dst[i] = ((cb_sum[i] / n) * 224.0 + 128.0).round().clamp(16.0, 240.0) as u8;
        v_dst[i] = ((cr_sum[i] / n) * 224.0 + 128.0).round().clamp(16.0, 240.0) as u8;
    }
    Ok(out)
}

#[cfg(feature = "convert")]
mod convert {
    use yuv::{
        BufferStoreMut, YuvConversionMode, YuvPackedImage, YuvPlanarImage, YuvPlanarImageMut,
        YuvRange, YuvStandardMatrix,
    };

    use super::{I420Frame, VideoFrame, short_buffer};
    use crate::MediaError;

    fn err(e: impl std::fmt::Display) -> MediaError {
        MediaError::Format(e.to_string())
    }

    fn planar_mut(frame: &mut I420Frame) -> YuvPlanarImageMut<'_, u8> {
        let (width, height) = (frame.width, frame.height);
        let cw = frame.chroma_dims().0 as u32;
        let (y, u, v) = frame.planes_mut();
        YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y),
            y_stride: width,
            u_plane: BufferStoreMut::Borrowed(u),
            u_stride: cw,
            v_plane: BufferStoreMut::Borrowed(v),
            v_stride: cw,
            width,
            height,
        }
    }

    fn planar(frame: &I420Frame) -> YuvPlanarImage<'_, u8> {
        let cw = frame.chroma_dims().0 as u32;
        YuvPlanarImage {
            y_plane: frame.plane(0),
            y_stride: frame.width,
            u_plane: frame.plane(1),
            u_stride: cw,
            v_plane: frame.plane(2),
            v_stride: cw,
            width: frame.width,
            height: frame.height,
        }
    }

    fn rgb_to_i420(
        width: u32,
        height: u32,
        data: &[u8],
        bgr: bool,
    ) -> Result<I420Frame, MediaError> {
        let want = width as usize * height as usize * 3;
        if data.len() < want {
            let what = if bgr { "BGR24" } else { "RGB24" };
            return Err(short_buffer(what, width, height, data.len(), want));
        }
        let mut out = I420Frame::new(width, height);
        let convert = if bgr {
            yuv::bgr_to_yuv420
        } else {
            yuv::rgb_to_yuv420
        };
        convert(
            &mut planar_mut(&mut out),
            &data[..want],
            width * 3,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )
        .map_err(err)?;
        Ok(out)
    }

    pub(super) fn to_i420(frame: VideoFrame) -> Result<I420Frame, MediaError> {
        match frame {
            VideoFrame::Yuyv {
                width,
                height,
                data,
            } => {
                // 4:2:2 pairs: an odd width still carries a whole last pair.
                let stride = (width as usize).div_ceil(2) * 4;
                let want = stride * height as usize;
                if data.len() < want {
                    return Err(short_buffer("YUYV", width, height, data.len(), want));
                }
                let mut out = I420Frame::new(width, height);
                yuv::yuyv422_to_yuv420(
                    &mut planar_mut(&mut out),
                    &YuvPackedImage {
                        yuy: &data[..want],
                        yuy_stride: stride as u32,
                        width,
                        height,
                    },
                )
                .map_err(err)?;
                Ok(out)
            }
            VideoFrame::Rgb24 {
                width,
                height,
                data,
            } => rgb_to_i420(width, height, &data, false),
            VideoFrame::Bgr24 {
                width,
                height,
                data,
            } => rgb_to_i420(width, height, &data, true),
            VideoFrame::Mjpeg { data, .. } => {
                let mut decoder = zune_jpeg::JpegDecoder::new(
                    zune_jpeg::zune_core::bytestream::ZCursor::new(&data),
                );
                let pixels = decoder.decode().map_err(err)?;
                let info = decoder
                    .info()
                    .ok_or_else(|| MediaError::Format("JPEG without a header".into()))?;
                if decoder.output_colorspace()
                    != Some(zune_jpeg::zune_core::colorspace::ColorSpace::RGB)
                {
                    return Err(MediaError::Format("JPEG did not decode to RGB".into()));
                }
                rgb_to_i420(
                    u32::from(info.width),
                    u32::from(info.height),
                    &pixels,
                    false,
                )
            }
            VideoFrame::I420(f) => Ok(f),
            VideoFrame::Nv12 {
                width,
                height,
                data,
            } => super::nv12_to_i420(width, height, &data),
            VideoFrame::P010 {
                width,
                height,
                data,
            } => super::p010_bytes_to_i420(width, height, &data),
            VideoFrame::I444 {
                width,
                height,
                data,
            } => super::i444_bytes_to_i420(width, height, &data),
            VideoFrame::Rgba1010102 {
                width,
                height,
                data,
            } => super::rgba1010102_to_i420(width, height, &data),
        }
    }

    impl I420Frame {
        /// BGRA, 4 bytes per pixel, BT.601 limited range (what browsers' VP8 encoders send).
        pub fn to_bgra(&self) -> Vec<u8> {
            let mut out = vec![0; self.width as usize * self.height as usize * 4];
            // The buffer sizes match the frame, so the conversion cannot fail; a failure
            // would leave the picture black rather than panic.
            let _ = yuv::yuv420_to_bgra(
                &planar(self),
                &mut out,
                self.width * 4,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
            );
            out
        }

        /// RGBA, for writing PNGs.
        pub fn to_rgba(&self) -> Vec<u8> {
            let mut out = vec![0; self.width as usize * self.height as usize * 4];
            let _ = yuv::yuv420_to_rgba(
                &planar(self),
                &mut out,
                self.width * 4,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
            );
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_sizes_round_chroma_up() {
        let frame = I420Frame::new(5, 3);
        assert_eq!(frame.plane(0).len(), 15);
        assert_eq!(frame.plane(1).len(), 6);
        assert_eq!(frame.plane(2).len(), 6);
    }

    #[test]
    fn nv12_deinterleaves_chroma() {
        let data = vec![1, 2, 3, 4, /* uv */ 50, 60];
        let f = VideoFrame::Nv12 {
            width: 2,
            height: 2,
            data,
        }
        .into_i420()
        .unwrap();
        assert_eq!(f.plane(0), [1, 2, 3, 4]);
        assert_eq!(f.plane(1), [50]);
        assert_eq!(f.plane(2), [60]);
        let short = VideoFrame::Nv12 {
            width: 2,
            height: 2,
            data: vec![0; 5],
        };
        assert!(short.into_i420().is_err());
    }

    /// A gradient picture: Y rises left to right, U top to bottom, V constant.
    fn gradient(w: u32, h: u32) -> I420Frame {
        let mut f = I420Frame::new(w, h);
        let (cw, ch) = f.chroma_dims();
        let (y, u, v) = f.planes_mut();
        for (i, p) in y.iter_mut().enumerate() {
            *p = ((i % w as usize) * 255 / (w as usize - 1)) as u8;
        }
        for (i, p) in u.iter_mut().enumerate() {
            *p = ((i / cw) * 255 / (ch - 1)) as u8;
        }
        v.fill(90);
        f
    }

    #[test]
    fn halving_and_bilinear_scaling_keep_the_picture() {
        let src = gradient(1280, 720);
        for (w, h) in [(640u32, 360u32), (320, 180), (854, 480)] {
            let out = src.scaled_to(w, h);
            assert_eq!((out.width, out.height), (w, h));
            let y = out.plane(0);
            let (w, h) = (w as usize, h as usize);
            // Left edge dark, right edge bright, monotonic in between.
            let row = &y[(h / 2) * w..(h / 2 + 1) * w];
            assert!(row[0] < 4 && row[w - 1] > 251, "{} {}", row[0], row[w - 1]);
            assert!(row.windows(2).all(|p| p[0] <= p[1]));
            let (cw, ch) = out.chroma_dims();
            let u = out.plane(1);
            assert!(u[0] < 4 && u[(ch - 1) * cw] > 251);
            assert!(out.plane(2).iter().all(|&p| p == 90));
        }
    }

    #[test]
    fn scaling_crops_to_the_target_aspect() {
        // 4:3 into 16:9: rows are cropped top and bottom, the full width is kept.
        let src = gradient(640, 480);
        let out = src.scaled_to(640, 360);
        assert_eq!(out.plane(0)[0], 0);
        assert_eq!(out.plane(0)[639], 255);
        // U runs top to bottom: the crop starts 60 rows down.
        let first_u = out.plane(1)[0];
        assert!((28..=36).contains(&first_u), "{first_u}");
        // A degenerate target does not panic.
        assert_eq!(src.scaled_to(0, 0).data().len(), 0);
        assert_eq!(I420Frame::new(1, 1).scaled_to(64, 36).width, 64);
    }

    #[test]
    fn nv12_round_trips() {
        let src = gradient(64, 36);
        assert_eq!(src.to_nv12().into_i420().unwrap(), src);
    }

    #[test]
    fn black_is_limited_range_black() {
        let f = I420Frame::black(4, 2);
        assert!(f.plane(0).iter().all(|&p| p == 16));
        assert!(f.plane(1).iter().chain(f.plane(2)).all(|&p| p == 128));
    }

    #[test]
    fn p010_i444_and_rgba1010102_convert_to_i420_and_validate_lengths() {
        // P010: 4x2 with MSB-aligned 10-bit samples 512, 513, 514, 515 (tests rounding to 128/129)
        let mut p010_bytes = Vec::new();
        for s in [512u16, 513, 514, 515, 64, 940, 256, 768] {
            p010_bytes.extend_from_slice(&(s << 6).to_le_bytes());
        }
        // 2x1 chroma pairs: (U=320, V=704) and (U=512, V=512)
        for s in [320u16, 704, 512, 512] {
            p010_bytes.extend_from_slice(&(s << 6).to_le_bytes());
        }
        let p010 = VideoFrame::P010 {
            width: 4,
            height: 2,
            data: p010_bytes,
        };
        assert_eq!(p010.format_name(), "P010");
        assert_eq!(p010.size(), (4, 2));
        let i420 = p010.into_i420().unwrap();
        assert_eq!(i420.plane(0), &[128, 128, 129, 129, 16, 235, 64, 192]);
        assert_eq!(i420.plane(1), &[80, 128]);
        assert_eq!(i420.plane(2), &[176, 128]);
        assert!(
            VideoFrame::P010 {
                width: 4,
                height: 2,
                data: vec![0; 4]
            }
            .into_i420()
            .is_err()
        );

        // I444: 2x2 with Y=[10,20,30,40], U=[60,80,100,120] (avg=90), V=[200,200,200,200]
        let i444 = VideoFrame::I444 {
            width: 2,
            height: 2,
            data: vec![10, 20, 30, 40, 60, 80, 100, 120, 200, 200, 200, 200],
        };
        assert_eq!(i444.format_name(), "I444");
        let i420 = i444.into_i420().unwrap();
        assert_eq!(i420.plane(0), &[10, 20, 30, 40]);
        assert_eq!(i420.plane(1), &[90]);
        assert_eq!(i420.plane(2), &[200]);

        // RGBA1010102: 2x2 white (1023, 1023, 1023, 3) -> limited-range white Y=235, U=V=128
        let white = 1023u32 | (1023u32 << 10) | (1023u32 << 20) | (3u32 << 30);
        let mut rgba10 = Vec::new();
        for _ in 0..4 {
            rgba10.extend_from_slice(&white.to_le_bytes());
        }
        let f10 = VideoFrame::Rgba1010102 {
            width: 2,
            height: 2,
            data: rgba10,
        };
        assert_eq!(f10.format_name(), "RGBA1010102");
        let i420 = f10.into_i420().unwrap();
        assert!(i420.plane(0).iter().all(|&y| y == 235));
        assert_eq!(i420.plane(1), &[128]);
        assert_eq!(i420.plane(2), &[128]);
    }

    #[cfg(feature = "convert")]
    mod convert {
        use super::super::*;

        #[test]
        fn limited_range_white_and_black_convert_to_bgra() {
            let mut frame = I420Frame::new(2, 2);
            frame.plane_mut(0).copy_from_slice(&[235, 235, 16, 16]);
            frame.plane_mut(1).fill(128);
            frame.plane_mut(2).fill(128);
            let bgra = frame.to_bgra();
            assert!(
                bgra[..3].iter().all(|&c| c >= 250),
                "white: {:?}",
                &bgra[..4]
            );
            assert!(
                bgra[8..11].iter().all(|&c| c <= 5),
                "black: {:?}",
                &bgra[8..12]
            );
            assert_eq!(bgra[3], 255);
            let (_, spread) = frame.luma_stats();
            assert!(spread > 100.0);
        }

        #[test]
        fn yuyv_and_rgb_convert_to_i420() {
            // Two rows of two pixels: Y 100, 110 / 120, 130, U 80, V 160.
            let yuyv = VideoFrame::Yuyv {
                width: 2,
                height: 2,
                data: vec![100, 80, 110, 160, 120, 80, 130, 160],
            }
            .into_i420()
            .unwrap();
            assert_eq!(yuyv.plane(0), [100, 110, 120, 130]);
            assert_eq!(yuyv.plane(1), [80]);
            assert_eq!(yuyv.plane(2), [160]);

            // Pure red, 4x2, both byte orders.
            let rgb: Vec<u8> = [255u8, 0, 0].repeat(8);
            let bgr: Vec<u8> = [0u8, 0, 255].repeat(8);
            for frame in [
                VideoFrame::Rgb24 {
                    width: 4,
                    height: 2,
                    data: rgb,
                },
                VideoFrame::Bgr24 {
                    width: 4,
                    height: 2,
                    data: bgr,
                },
            ] {
                let f = frame.into_i420().unwrap();
                // BT.601 limited-range red is about (81, 90, 240).
                assert!(f.plane(0).iter().all(|&y| (79..=83).contains(&y)));
                assert!(f.plane(1).iter().all(|&u| (88..=92).contains(&u)));
                assert!(f.plane(2).iter().all(|&v| (238..=241).contains(&v)));
            }
            let short = VideoFrame::Yuyv {
                width: 4,
                height: 4,
                data: vec![0; 8],
            };
            assert!(short.into_i420().is_err());
            let junk = VideoFrame::Mjpeg {
                width: 4,
                height: 4,
                data: vec![1, 2, 3],
            };
            assert!(junk.into_i420().is_err());
        }

        #[test]
        fn yuyv_round_trips() {
            let mut src = I420Frame::new(8, 4);
            for (i, p) in src.plane_mut(0).iter_mut().enumerate() {
                *p = 16 + i as u8 * 3;
            }
            src.plane_mut(1)
                .copy_from_slice(&[60, 70, 80, 90, 100, 110, 120, 130]);
            src.plane_mut(2)
                .copy_from_slice(&[200, 190, 180, 170, 160, 150, 140, 130]);
            let yuyv = src.to_yuyv();
            assert_eq!(yuyv.format_name(), "YUYV");
            // Both picture rows of a pair carry the same chroma, so 4:2:0 gets it back.
            assert_eq!(yuyv.into_i420().unwrap(), src);
        }

        #[test]
        fn mjpeg_decodes_to_i420() {
            // 16x8, the left half red, the right half blue.
            let jpeg = include_bytes!("../testdata/red_blue_16x8.jpg");
            let f = VideoFrame::Mjpeg {
                // The size comes from the JPEG, not from what the camera announced.
                width: 0,
                height: 0,
                data: jpeg.to_vec(),
            }
            .into_i420()
            .unwrap();
            assert_eq!((f.width, f.height), (16, 8));
            // BT.601 limited range: red is about (81, 90, 240), blue about (41, 240, 110).
            let (y, u, v) = (f.plane(0), f.plane(1), f.plane(2));
            assert!((70..=92).contains(&y[16 * 4 + 2]), "{}", y[16 * 4 + 2]);
            assert!((30..=52).contains(&y[16 * 4 + 13]), "{}", y[16 * 4 + 13]);
            assert!(
                v[8 * 2 + 1] > 215 && u[8 * 2 + 6] > 215,
                "{} {}",
                v[17],
                u[22]
            );
        }
    }
}
