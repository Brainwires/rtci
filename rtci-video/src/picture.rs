//! Decoded and raw pictures: 8-bit I420, 10-bit semi-planar HDR P010, 8-bit 4:4:4 I444,
//! ITU-T H.273 / HDR10 / HLG color space metadata, accurate BT.709 / BT.2020 conversions,
//! PSNR, and a synthetic source.
//!
//! Legacy WebRTC codec paths exchange 8-bit I420 (4:2:0), while HDR10/HLG hardware pipelines
//! pass 10-bit MSB-aligned [`P010Buffer`] end-to-end without 8-bit truncation and high-detail
//! desktop/CAD/medical streams use full-chroma [`I444Buffer`].

use rtp::extension::color_space_extension::{ColorSpaceExtension, HdrMetadata};

/// ITU-T H.273 / ISO/IEC 23091-4 color primaries identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ColorPrimaries {
    /// Rec. ITU-R BT.709-6 / sRGB (`1`).
    #[default]
    Bt709,
    /// Unspecified (`2`).
    Unspecified,
    /// Rec. ITU-R BT.601 / SMPTE 170M (`6`).
    Bt601,
    /// Rec. ITU-R BT.2020-2 / BT.2100 wide color gamut (`9`).
    Bt2020,
    /// Display P3 / SMPTE EG 432-1 (`12`).
    Smpte432,
}

impl ColorPrimaries {
    /// ITU-T H.273 numeric code point.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Bt601 => 6,
            Self::Bt2020 => 9,
            Self::Smpte432 => 12,
        }
    }

    /// Converts an ITU-T H.273 numeric code point to [`ColorPrimaries`].
    #[must_use]
    pub const fn from_u8(code: u8) -> Self {
        match code {
            1 => Self::Bt709,
            5 | 6 => Self::Bt601,
            9 => Self::Bt2020,
            12 => Self::Smpte432,
            _ => Self::Unspecified,
        }
    }
}

/// ITU-T H.273 / ISO/IEC 23091-4 transfer characteristics identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TransferCharacteristics {
    /// Rec. ITU-R BT.709-6 SDR transfer (`1`).
    #[default]
    Bt709,
    /// Unspecified (`2`).
    Unspecified,
    /// IEC 61966-2-1 sRGB transfer (`13`).
    Srgb,
    /// SMPTE ST 2084 Perceptual Quantizer (PQ / HDR10, `16`).
    Pq,
    /// ARIB STD-B67 Hybrid Log-Gamma (HLG, `18`).
    Hlg,
}

impl TransferCharacteristics {
    /// ITU-T H.273 numeric code point.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Srgb => 13,
            Self::Pq => 16,
            Self::Hlg => 18,
        }
    }

    /// Converts an ITU-T H.273 numeric code point to [`TransferCharacteristics`].
    #[must_use]
    pub const fn from_u8(code: u8) -> Self {
        match code {
            1 | 6 | 14 | 15 => Self::Bt709,
            13 => Self::Srgb,
            16 => Self::Pq,
            18 => Self::Hlg,
            _ => Self::Unspecified,
        }
    }

    /// Returns `true` for HDR transfer functions ([`Self::Pq`] or [`Self::Hlg`]).
    #[must_use]
    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Pq | Self::Hlg)
    }
}

/// ITU-T H.273 / ISO/IEC 23091-4 matrix coefficients identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum MatrixCoefficients {
    /// Identity / RGB / GBR (`0`).
    Identity,
    /// Rec. ITU-R BT.709-6 (`1`).
    #[default]
    Bt709,
    /// Unspecified (`2`).
    Unspecified,
    /// Rec. ITU-R BT.601 / SMPTE 170M (`6`).
    Bt601,
    /// Rec. ITU-R BT.2020-2 non-constant luminance (`9`).
    Bt2020Ncl,
}

impl MatrixCoefficients {
    /// ITU-T H.273 numeric code point.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Identity => 0,
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Bt601 => 6,
            Self::Bt2020Ncl => 9,
        }
    }

    /// Converts an ITU-T H.273 numeric code point to [`MatrixCoefficients`].
    #[must_use]
    pub const fn from_u8(code: u8) -> Self {
        match code {
            0 => Self::Identity,
            1 => Self::Bt709,
            5 | 6 => Self::Bt601,
            9 => Self::Bt2020Ncl,
            _ => Self::Unspecified,
        }
    }

    /// Returns `(Kr, Kb)` luma weights for Y'CbCr conversion.
    const fn kr_kb(self) -> (f64, f64) {
        match self {
            Self::Bt2020Ncl => (0.2627, 0.0593),
            Self::Bt601 => (0.299, 0.114),
            Self::Bt709 | Self::Unspecified | Self::Identity => (0.2126, 0.0722),
        }
    }
}

/// Sample value quantization range (studio/limited vs. full swing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ColorRange {
    /// Unspecified (`0`).
    Unspecified,
    /// Limited / studio swing (`16..=235` / `16..=240` for 8-bit, `64..=940` / `64..=960` for 10-bit; `1`).
    #[default]
    Limited,
    /// Full swing (`0..=255` for 8-bit, `0..=1023` for 10-bit; `2`).
    Full,
}

impl ColorRange {
    /// Wire code matching libwebrtc's `ColorSpaceExtension::range` (`0`..=`2`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Unspecified => 0,
            Self::Limited => 1,
            Self::Full => 2,
        }
    }

    /// Converts a wire range code into [`ColorRange`].
    #[must_use]
    pub const fn from_u8(code: u8) -> Self {
        match code {
            1 => Self::Limited,
            2 => Self::Full,
            _ => Self::Unspecified,
        }
    }
}

/// SMPTE ST 2086 mastering display color volume and CTA-861.3 MaxCLL / MaxFALL metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MasteringDisplayMetadata {
    /// Red primary X chromaticity (units of `0.00002`, range `0..=50000`).
    pub primary_r_x: u16,
    /// Red primary Y chromaticity (units of `0.00002`, range `0..=50000`).
    pub primary_r_y: u16,
    /// Green primary X chromaticity (units of `0.00002`, range `0..=50000`).
    pub primary_g_x: u16,
    /// Green primary Y chromaticity (units of `0.00002`, range `0..=50000`).
    pub primary_g_y: u16,
    /// Blue primary X chromaticity (units of `0.00002`, range `0..=50000`).
    pub primary_b_x: u16,
    /// Blue primary Y chromaticity (units of `0.00002`, range `0..=50000`).
    pub primary_b_y: u16,
    /// White point X chromaticity (units of `0.00002`, range `0..=50000`).
    pub white_point_x: u16,
    /// White point Y chromaticity (units of `0.00002`, range `0..=50000`).
    pub white_point_y: u16,
    /// Maximum mastering display luminance (`cd/m^2`).
    pub luminance_max: u16,
    /// Minimum mastering display luminance (units of `0.0001 cd/m^2`).
    pub luminance_min: u16,
    /// Maximum Content Light Level (MaxCLL, `cd/m^2`).
    pub max_content_light_level: u16,
    /// Maximum Frame-Average Light Level (MaxFALL, `cd/m^2`).
    pub max_frame_average_light_level: u16,
}

impl MasteringDisplayMetadata {
    /// Standard HDR10 1000-nit mastering display metadata (Display P3 primaries inside BT.2020
    /// container, D65 white point, `0.005..=1000 cd/m^2`, MaxCLL 1000, MaxFALL 400).
    #[must_use]
    pub const fn hdr10_1000_nits() -> Self {
        Self {
            primary_r_x: 34_000,
            primary_r_y: 16_000,
            primary_g_x: 13_250,
            primary_g_y: 34_500,
            primary_b_x: 7_500,
            primary_b_y: 3_000,
            white_point_x: 15_635,
            white_point_y: 16_450,
            luminance_max: 1_000,
            luminance_min: 50,
            max_content_light_level: 1_000,
            max_frame_average_light_level: 400,
        }
    }

    /// Standard HDR10 4000-nit mastering display metadata (BT.2020 primaries, D65 white point).
    #[must_use]
    pub const fn hdr10_4000_nits() -> Self {
        Self {
            primary_r_x: 35_400,
            primary_r_y: 14_600,
            primary_g_x: 8_500,
            primary_g_y: 39_850,
            primary_b_x: 6_550,
            primary_b_y: 2_300,
            white_point_x: 15_635,
            white_point_y: 16_450,
            luminance_max: 4_000,
            luminance_min: 50,
            max_content_light_level: 4_000,
            max_frame_average_light_level: 1_000,
        }
    }
}

impl From<MasteringDisplayMetadata> for HdrMetadata {
    fn from(m: MasteringDisplayMetadata) -> Self {
        Self {
            primary_r_x: m.primary_r_x,
            primary_r_y: m.primary_r_y,
            primary_g_x: m.primary_g_x,
            primary_g_y: m.primary_g_y,
            primary_b_x: m.primary_b_x,
            primary_b_y: m.primary_b_y,
            white_point_x: m.white_point_x,
            white_point_y: m.white_point_y,
            luminance_max: m.luminance_max,
            luminance_min: m.luminance_min,
            max_content_light_level: m.max_content_light_level,
            max_frame_average_light_level: m.max_frame_average_light_level,
        }
    }
}

impl From<HdrMetadata> for MasteringDisplayMetadata {
    fn from(h: HdrMetadata) -> Self {
        Self {
            primary_r_x: h.primary_r_x,
            primary_r_y: h.primary_r_y,
            primary_g_x: h.primary_g_x,
            primary_g_y: h.primary_g_y,
            primary_b_x: h.primary_b_x,
            primary_b_y: h.primary_b_y,
            white_point_x: h.white_point_x,
            white_point_y: h.white_point_y,
            luminance_max: h.luminance_max,
            luminance_min: h.luminance_min,
            max_content_light_level: h.max_content_light_level,
            max_frame_average_light_level: h.max_frame_average_light_level,
        }
    }
}

/// Full video color space description (ITU-T H.273 primaries/transfer/matrix, range, and optional
/// SMPTE ST 2086 + MaxCLL/MaxFALL HDR static metadata), mapping directly onto WebRTC's RTP
/// [`ColorSpaceExtension`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoColorSpace {
    /// Color primaries (e.g. BT.709, BT.2020).
    pub primaries: ColorPrimaries,
    /// Electro-optical transfer characteristics (e.g. BT.709, PQ, HLG).
    pub transfer: TransferCharacteristics,
    /// Luma/chroma matrix coefficients (e.g. BT.709, BT.2020 NCL).
    pub matrix: MatrixCoefficients,
    /// Quantization range (limited vs. full swing).
    pub range: ColorRange,
    /// Optional SMPTE ST 2086 mastering display and MaxCLL/MaxFALL metadata.
    pub mastering_display: Option<MasteringDisplayMetadata>,
}

impl Default for VideoColorSpace {
    fn default() -> Self {
        Self::bt709_sdr()
    }
}

impl VideoColorSpace {
    /// Standard Rec. 709 limited-range SDR color space.
    #[must_use]
    pub const fn bt709_sdr() -> Self {
        Self {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristics::Bt709,
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Limited,
            mastering_display: None,
        }
    }

    /// Rec. 709 full-range color space (ideal for 4:4:4 desktop / IDE / CAD text clarity).
    #[must_use]
    pub const fn bt709_full() -> Self {
        Self {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristics::Srgb,
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Full,
            mastering_display: None,
        }
    }

    /// Rec. 2020 PQ (SMPTE ST 2084) HDR10 color space with optional mastering display metadata.
    #[must_use]
    pub const fn bt2020_hdr10(mastering_display: Option<MasteringDisplayMetadata>) -> Self {
        Self {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferCharacteristics::Pq,
            matrix: MatrixCoefficients::Bt2020Ncl,
            range: ColorRange::Limited,
            mastering_display,
        }
    }

    /// Rec. 2020 Hybrid Log-Gamma (HLG, ARIB STD-B67) HDR color space.
    #[must_use]
    pub const fn bt2020_hlg() -> Self {
        Self {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferCharacteristics::Hlg,
            matrix: MatrixCoefficients::Bt2020Ncl,
            range: ColorRange::Limited,
            mastering_display: None,
        }
    }

    /// Returns `true` when this color space describes an HDR transfer (PQ or HLG) or carries
    /// HDR mastering display metadata.
    #[must_use]
    pub const fn is_hdr(&self) -> bool {
        self.transfer.is_hdr() || self.mastering_display.is_some()
    }

    /// Converts this color space into a WebRTC RTP [`ColorSpaceExtension`].
    #[must_use]
    pub fn to_rtp_extension(&self) -> ColorSpaceExtension {
        ColorSpaceExtension {
            primaries: self.primaries.as_u8(),
            transfer: self.transfer.as_u8(),
            matrix: self.matrix.as_u8(),
            range: self.range.as_u8(),
            chroma_siting_horizontal: 0,
            chroma_siting_vertical: 0,
            hdr_metadata: self.mastering_display.map(HdrMetadata::from),
        }
    }

    /// Constructs a [`VideoColorSpace`] from a decoded WebRTC RTP [`ColorSpaceExtension`].
    #[must_use]
    pub fn from_rtp_extension(ext: &ColorSpaceExtension) -> Self {
        Self {
            primaries: ColorPrimaries::from_u8(ext.primaries),
            transfer: TransferCharacteristics::from_u8(ext.transfer),
            matrix: MatrixCoefficients::from_u8(ext.matrix),
            range: ColorRange::from_u8(ext.range),
            mastering_display: ext.hdr_metadata.map(MasteringDisplayMetadata::from),
        }
    }
}

impl From<VideoColorSpace> for ColorSpaceExtension {
    fn from(cs: VideoColorSpace) -> Self {
        cs.to_rtp_extension()
    }
}

impl From<ColorSpaceExtension> for VideoColorSpace {
    fn from(ext: ColorSpaceExtension) -> Self {
        Self::from_rtp_extension(&ext)
    }
}

/// A borrowed 8-bit I420 picture.
#[derive(Debug, Clone, Copy)]
pub struct I420<'a> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The luma plane; row `r` starts at `r * y_stride`.
    pub y: &'a [u8],
    /// The Cb plane; row `r` starts at `r * uv_stride`.
    pub u: &'a [u8],
    /// The Cr plane; row `r` starts at `r * uv_stride`.
    pub v: &'a [u8],
    /// Bytes between luma rows.
    pub y_stride: usize,
    /// Bytes between chroma rows.
    pub uv_stride: usize,
}

impl I420<'_> {
    /// Width of the chroma planes.
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    /// Height of the chroma planes.
    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    /// Whether the planes hold what the size and strides say.
    pub fn is_valid(&self) -> bool {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (self.chroma_width() as usize, self.chroma_height() as usize);
        let fits = |plane: &[u8], stride: usize, w: usize, h: usize| {
            h == 0 || (stride >= w && plane.len() >= (h - 1) * stride + w)
        };
        fits(self.y, self.y_stride, w, h)
            && fits(self.u, self.uv_stride, cw, ch)
            && fits(self.v, self.uv_stride, cw, ch)
    }

    /// The rows of each plane in order (Y, then U, then V), without stride padding: what the
    /// libvpx tools write for `--i420` and what the WebM test vectors' MD5s are taken over.
    pub fn rows(&self) -> impl Iterator<Item = &[u8]> + '_ {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (self.chroma_width() as usize, self.chroma_height() as usize);
        let y = (0..h).map(move |r| &self.y[r * self.y_stride..r * self.y_stride + w]);
        let u = (0..ch).map(move |r| &self.u[r * self.uv_stride..r * self.uv_stride + cw]);
        let v = (0..ch).map(move |r| &self.v[r * self.uv_stride..r * self.uv_stride + cw]);
        y.chain(u).chain(v)
    }

    /// A packed copy (no stride padding).
    pub fn to_buffer(&self) -> I420Buffer {
        let mut b = I420Buffer::default();
        b.copy_from(self);
        b
    }
}

/// An owned, packed 8-bit I420 picture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct I420Buffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Y, then U, then V, each packed (stride = plane width).
    pub data: Vec<u8>,
}

impl I420Buffer {
    /// A mid-grey picture of `width` x `height`.
    pub fn new(width: u32, height: u32) -> Self {
        let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        Self {
            width,
            height,
            data: vec![128; width as usize * height as usize + 2 * cw * ch],
        }
    }

    /// Resizes this buffer to `width` x `height` in place, reusing its existing allocation.
    pub fn resize(&mut self, width: u32, height: u32) {
        let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        self.width = width;
        self.height = height;
        let len = width as usize * height as usize + 2 * cw * ch;
        self.data.resize(len, 128);
    }

    /// Replaces the contents with a packed copy of `picture` (reusing the allocation).
    pub fn copy_from(&mut self, picture: &I420<'_>) {
        self.width = picture.width;
        self.height = picture.height;
        self.data.clear();
        for row in picture.rows() {
            self.data.extend_from_slice(row);
        }
    }

    /// The view of this buffer.
    pub fn view(&self) -> I420<'_> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (
            self.width.div_ceil(2) as usize,
            self.height.div_ceil(2) as usize,
        );
        let (y, rest) = self.data.split_at(w * h);
        let (u, v) = rest.split_at(cw * ch);
        I420 {
            width: self.width,
            height: self.height,
            y,
            u,
            v,
            y_stride: w,
            uv_stride: cw,
        }
    }
}

/// A borrowed 10-bit 4:2:0 semi-planar `P010` picture.
///
/// Each sample is stored in the top 10 bits of a `u16` (`sample_10bit << 6`, low 6 bits zero),
/// matching Apple VideoToolbox (`kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange` / `x420`),
/// NVIDIA NVENC (`NV_ENC_BUFFER_FORMAT_YUV420_10BIT`), Linux VA-API (`VA_FOURCC_P010`), and
/// Windows Media Foundation (`MFVideoFormat_P010`).
#[derive(Debug, Clone, Copy)]
pub struct P010<'a> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Luma plane in `u16` samples; row `r` starts at `r * y_stride`.
    pub y: &'a [u16],
    /// Interleaved Cb/Cr plane (`[U, V, U, V, ...]`) in `u16` samples; row `r` starts at `r * uv_stride`.
    pub uv: &'a [u16],
    /// `u16` elements between luma rows (`>= width`).
    pub y_stride: usize,
    /// `u16` elements between chroma rows (`>= chroma_width * 2`).
    pub uv_stride: usize,
    /// Associated HDR / SDR color space metadata.
    pub color_space: VideoColorSpace,
}

impl P010<'_> {
    /// Width of the chroma plane in chroma sample pairs.
    #[must_use]
    pub const fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    /// Height of the chroma plane in rows.
    #[must_use]
    pub const fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    /// Whether both planes hold what the dimensions and strides claim.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw2, ch) = (
            self.chroma_width() as usize * 2,
            self.chroma_height() as usize,
        );
        let fits = |plane: &[u16], stride: usize, row_elems: usize, rows: usize| {
            rows == 0 || (stride >= row_elems && plane.len() >= (rows - 1) * stride + row_elems)
        };
        fits(self.y, self.y_stride, w, h) && fits(self.uv, self.uv_stride, cw2, ch)
    }

    /// Returns a packed owned copy with no stride padding.
    #[must_use]
    pub fn to_buffer(&self) -> P010Buffer {
        let mut out = P010Buffer::default();
        out.copy_from(self);
        out
    }
}

/// An owned, packed 10-bit 4:2:0 semi-planar `P010` picture (`u16` MSB-aligned samples).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct P010Buffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Packed luma plane (`width * height` `u16` samples, MSB-aligned 10-bit).
    pub y: Vec<u16>,
    /// Packed interleaved UV plane (`chroma_width * 2 * chroma_height` `u16` samples, MSB-aligned 10-bit).
    pub uv: Vec<u16>,
    /// Associated color space metadata (default BT.709 SDR; use [`Self::with_color_space`] for HDR10/HLG).
    pub color_space: VideoColorSpace,
}

impl P010Buffer {
    /// Creates a mid-grey 10-bit `P010Buffer` (`Y = 512 << 6`, `U = V = 512 << 6`).
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        let mid: u16 = 512 << 6;
        Self {
            width,
            height,
            y: vec![mid; w * h],
            uv: vec![mid; cw * 2 * ch],
            color_space: VideoColorSpace::bt2020_hdr10(None),
        }
    }

    /// Attaches [`VideoColorSpace`] metadata to this buffer.
    #[must_use]
    pub const fn with_color_space(mut self, color_space: VideoColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Width of the chroma plane in sample pairs.
    #[must_use]
    pub const fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    /// Height of the chroma plane in rows.
    #[must_use]
    pub const fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    /// Returns the 10-bit luma sample (`0..=1023`) at `(x, y)`.
    #[must_use]
    pub fn y_sample(&self, x: u32, y: u32) -> u16 {
        self.y[y as usize * self.width as usize + x as usize] >> 6
    }

    /// Sets the 10-bit luma sample (`0..=1023`, clamped) at `(x, y)` in MSB-aligned P010 layout.
    pub fn set_y_sample(&mut self, x: u32, y: u32, value_10bit: u16) {
        self.y[y as usize * self.width as usize + x as usize] = value_10bit.min(1023) << 6;
    }

    /// Returns the 10-bit `(U, V)` chroma sample pair (`0..=1023`) at chroma coordinates `(cx, cy)`.
    #[must_use]
    pub fn uv_sample(&self, cx: u32, cy: u32) -> (u16, u16) {
        let cw = self.chroma_width() as usize;
        let idx = (cy as usize * cw + cx as usize) * 2;
        (self.uv[idx] >> 6, self.uv[idx + 1] >> 6)
    }

    /// Sets the 10-bit `(U, V)` chroma sample pair (`0..=1023`, clamped) at chroma coordinates `(cx, cy)`.
    pub fn set_uv_sample(&mut self, cx: u32, cy: u32, u_10bit: u16, v_10bit: u16) {
        let cw = self.chroma_width() as usize;
        let idx = (cy as usize * cw + cx as usize) * 2;
        self.uv[idx] = u_10bit.min(1023) << 6;
        self.uv[idx + 1] = v_10bit.min(1023) << 6;
    }

    /// Copies from a borrowed [`P010`] view, reusing existing allocations.
    pub fn copy_from(&mut self, picture: &P010<'_>) {
        let (w, h) = (picture.width as usize, picture.height as usize);
        let (cw2, ch) = (
            picture.chroma_width() as usize * 2,
            picture.chroma_height() as usize,
        );
        self.width = picture.width;
        self.height = picture.height;
        self.color_space = picture.color_space;
        self.y.clear();
        self.y.reserve(w * h);
        for r in 0..h {
            self.y
                .extend_from_slice(&picture.y[r * picture.y_stride..r * picture.y_stride + w]);
        }
        self.uv.clear();
        self.uv.reserve(cw2 * ch);
        for r in 0..ch {
            self.uv
                .extend_from_slice(&picture.uv[r * picture.uv_stride..r * picture.uv_stride + cw2]);
        }
    }

    /// Borrows this buffer as a [`P010`] view.
    #[must_use]
    pub fn view(&self) -> P010<'_> {
        let w = self.width as usize;
        let cw2 = self.chroma_width() as usize * 2;
        P010 {
            width: self.width,
            height: self.height,
            y: &self.y,
            uv: &self.uv,
            y_stride: w,
            uv_stride: cw2,
            color_space: self.color_space,
        }
    }
}

/// Losslessly packs a 10-bit [`P010`] picture into strided little-endian hardware surface byte
/// buffers (VideoToolbox `x420`, NVENC `YUV420_10BIT`, VA-API `P010`, Media Foundation `P010`).
///
/// Every 10-bit sample (all 16 bits of each MSB-aligned `u16`) is preserved without truncation.
pub fn pack_p010_into_bytes(
    src: &P010<'_>,
    dst_y: &mut [u8],
    y_pitch_bytes: usize,
    dst_uv: &mut [u8],
    uv_pitch_bytes: usize,
) {
    let w = src.width as usize;
    let h = src.height as usize;
    let cw2 = src.chroma_width() as usize * 2;
    let ch = src.chroma_height() as usize;

    for r in 0..h {
        let s_row = &src.y[r * src.y_stride..r * src.y_stride + w];
        let d_row = &mut dst_y[r * y_pitch_bytes..r * y_pitch_bytes + w * 2];
        for (c, &sample) in s_row.iter().enumerate() {
            let le = sample.to_le_bytes();
            d_row[c * 2] = le[0];
            d_row[c * 2 + 1] = le[1];
        }
    }

    for r in 0..ch {
        let s_row = &src.uv[r * src.uv_stride..r * src.uv_stride + cw2];
        let d_row = &mut dst_uv[r * uv_pitch_bytes..r * uv_pitch_bytes + cw2 * 2];
        for (c, &sample) in s_row.iter().enumerate() {
            let le = sample.to_le_bytes();
            d_row[c * 2] = le[0];
            d_row[c * 2 + 1] = le[1];
        }
    }
}

/// Losslessly unpacks a strided little-endian 10-bit `P010` hardware surface into `out`
/// without truncating any of the 10-bit sample precision.
pub fn unpack_p010_from_bytes(
    src_y: &[u8],
    y_pitch_bytes: usize,
    src_uv: &[u8],
    uv_pitch_bytes: usize,
    width: u32,
    height: u32,
    out: &mut P010Buffer,
) {
    let w = width as usize;
    let h = height as usize;
    let cw2 = width.div_ceil(2) as usize * 2;
    let ch = height.div_ceil(2) as usize;
    out.width = width;
    out.height = height;
    out.y.resize(w * h, 0);
    out.uv.resize(cw2 * ch, 0);

    for r in 0..h {
        let s_row = &src_y[r * y_pitch_bytes..r * y_pitch_bytes + w * 2];
        let d_row = &mut out.y[r * w..(r + 1) * w];
        for (c, dst) in d_row.iter_mut().enumerate() {
            *dst = u16::from_le_bytes([s_row[c * 2], s_row[c * 2 + 1]]);
        }
    }

    for r in 0..ch {
        let s_row = &src_uv[r * uv_pitch_bytes..r * uv_pitch_bytes + cw2 * 2];
        let d_row = &mut out.uv[r * cw2..(r + 1) * cw2];
        for (c, dst) in d_row.iter_mut().enumerate() {
            *dst = u16::from_le_bytes([s_row[c * 2], s_row[c * 2 + 1]]);
        }
    }
}

/// A borrowed 8-bit 4:4:4 planar `I444` picture (full-resolution chroma for crisp colored text
/// in IDE, CAD, and medical remote-desktop workflows).
#[derive(Debug, Clone, Copy)]
pub struct I444<'a> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Luma plane; row `r` starts at `r * y_stride`.
    pub y: &'a [u8],
    /// Full-resolution Cb plane; row `r` starts at `r * u_stride`.
    pub u: &'a [u8],
    /// Full-resolution Cr plane; row `r` starts at `r * v_stride`.
    pub v: &'a [u8],
    /// Bytes between luma rows.
    pub y_stride: usize,
    /// Bytes between Cb rows.
    pub u_stride: usize,
    /// Bytes between Cr rows.
    pub v_stride: usize,
    /// Associated color space metadata.
    pub color_space: VideoColorSpace,
}

impl I444<'_> {
    /// Whether all three planes hold what the dimensions and strides claim.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let (w, h) = (self.width as usize, self.height as usize);
        let fits = |plane: &[u8], stride: usize| {
            h == 0 || (stride >= w && plane.len() >= (h - 1) * stride + w)
        };
        fits(self.y, self.y_stride) && fits(self.u, self.u_stride) && fits(self.v, self.v_stride)
    }

    /// Returns a packed owned copy (no stride padding).
    #[must_use]
    pub fn to_buffer(&self) -> I444Buffer {
        let mut out = I444Buffer::default();
        out.copy_from(self);
        out
    }
}

/// An owned, packed 8-bit 4:4:4 planar `I444` picture (Y, U, V back to back at full resolution).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct I444Buffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Packed Y, U, V planes (`3 * width * height` bytes).
    pub data: Vec<u8>,
    /// Associated color space metadata.
    pub color_space: VideoColorSpace,
}

impl I444Buffer {
    /// Creates a mid-grey 4:4:4 buffer of `width` x `height`.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let plane = width as usize * height as usize;
        Self {
            width,
            height,
            data: vec![128; plane * 3],
            color_space: VideoColorSpace::bt709_full(),
        }
    }

    /// Attaches [`VideoColorSpace`] metadata to this buffer.
    #[must_use]
    pub const fn with_color_space(mut self, color_space: VideoColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Copies from a borrowed [`I444`] view, reusing the allocation.
    pub fn copy_from(&mut self, picture: &I444<'_>) {
        let (w, h) = (picture.width as usize, picture.height as usize);
        self.width = picture.width;
        self.height = picture.height;
        self.color_space = picture.color_space;
        self.data.clear();
        self.data.reserve(w * h * 3);
        for r in 0..h {
            self.data
                .extend_from_slice(&picture.y[r * picture.y_stride..r * picture.y_stride + w]);
        }
        for r in 0..h {
            self.data
                .extend_from_slice(&picture.u[r * picture.u_stride..r * picture.u_stride + w]);
        }
        for r in 0..h {
            self.data
                .extend_from_slice(&picture.v[r * picture.v_stride..r * picture.v_stride + w]);
        }
    }

    /// Luma plane slice.
    #[must_use]
    pub fn y_plane(&self) -> &[u8] {
        let n = self.width as usize * self.height as usize;
        &self.data[..n]
    }

    /// Cb plane slice.
    #[must_use]
    pub fn u_plane(&self) -> &[u8] {
        let n = self.width as usize * self.height as usize;
        &self.data[n..2 * n]
    }

    /// Cr plane slice.
    #[must_use]
    pub fn v_plane(&self) -> &[u8] {
        let n = self.width as usize * self.height as usize;
        &self.data[2 * n..3 * n]
    }

    /// All three planes mutably at once.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let n = self.width as usize * self.height as usize;
        let (y, rest) = self.data.split_at_mut(n);
        let (u, v) = rest.split_at_mut(n);
        (y, u, v)
    }

    /// Borrows this buffer as an [`I444`] view.
    #[must_use]
    pub fn view(&self) -> I444<'_> {
        let w = self.width as usize;
        I444 {
            width: self.width,
            height: self.height,
            y: self.y_plane(),
            u: self.u_plane(),
            v: self.v_plane(),
            y_stride: w,
            u_stride: w,
            v_stride: w,
            color_space: self.color_space,
        }
    }
}

/// Owned video picture carrying its native bit depth and chroma subsampling.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PictureFrame {
    /// 8-bit 4:2:0 planar (`I420`).
    I420(I420Buffer),
    /// 10-bit 4:2:0 semi-planar (`P010`, HDR10 / HLG).
    P010(P010Buffer),
    /// 8-bit 4:4:4 planar (`I444`, full chroma resolution).
    I444(I444Buffer),
}

impl PictureFrame {
    /// Width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        match self {
            Self::I420(b) => b.width,
            Self::P010(b) => b.width,
            Self::I444(b) => b.width,
        }
    }

    /// Height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        match self {
            Self::I420(b) => b.height,
            Self::P010(b) => b.height,
            Self::I444(b) => b.height,
        }
    }

    /// Bit depth per component (`8` or `10`).
    #[must_use]
    pub const fn bit_depth(&self) -> u8 {
        match self {
            Self::I420(_) | Self::I444(_) => 8,
            Self::P010(_) => 10,
        }
    }

    /// Returns `true` when this picture carries unsubsampled 4:4:4 chroma.
    #[must_use]
    pub const fn is_444(&self) -> bool {
        matches!(self, Self::I444(_))
    }

    /// Converts to 8-bit 4:2:0 [`I420Buffer`] (with proper rounding for `P010` and 2x2 chroma
    /// averaging for `I444`).
    #[must_use]
    pub fn to_i420(&self) -> I420Buffer {
        match self {
            Self::I420(b) => b.clone(),
            Self::P010(b) => p010_to_i420(&b.view()),
            Self::I444(b) => i444_to_i420(&b.view()),
        }
    }
}

/// Converts a 32-bit BGRA image (`stride >= width * 4`) to full-chroma 8-bit [`I444Buffer`]
/// using the exact ITU-R matrix (`BT.709`, `BT.2020`, `BT.601`, or `Identity`) and range
/// (`Limited` or `Full`) in `color_space`.
#[must_use]
pub fn bgra_to_i444(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    color_space: VideoColorSpace,
) -> I444Buffer {
    let w = width as usize;
    let h = height as usize;
    let mut out = I444Buffer::new(width, height).with_color_space(color_space);
    let (kr, kb) = color_space.matrix.kr_kb();
    let kg = 1.0 - kr - kb;
    let inv_2_1_kb = 0.5 / (1.0 - kb);
    let inv_2_1_kr = 0.5 / (1.0 - kr);
    let full = color_space.range == ColorRange::Full;
    let identity = color_space.matrix == MatrixCoefficients::Identity;

    let (y_plane, u_plane, v_plane) = out.planes_mut();
    for row in 0..h {
        let src_row = &bgra[row * stride..row * stride + w * 4];
        let dst_off = row * w;
        for col in 0..w {
            let b = src_row[col * 4];
            let g = src_row[col * 4 + 1];
            let r = src_row[col * 4 + 2];
            if identity {
                y_plane[dst_off + col] = g;
                u_plane[dst_off + col] = b;
                v_plane[dst_off + col] = r;
                continue;
            }
            let rf = f64::from(r) / 255.0;
            let gf = f64::from(g) / 255.0;
            let bf = f64::from(b) / 255.0;
            let yp = kr * rf + kg * gf + kb * bf;
            let cb = (bf - yp) * inv_2_1_kb;
            let cr = (rf - yp) * inv_2_1_kr;
            let (yv, uv, vv) = if full {
                (
                    (yp * 255.0).round().clamp(0.0, 255.0) as u8,
                    (cb * 255.0 + 128.0).round().clamp(0.0, 255.0) as u8,
                    (cr * 255.0 + 128.0).round().clamp(0.0, 255.0) as u8,
                )
            } else {
                (
                    (yp * 219.0 + 16.0).round().clamp(16.0, 235.0) as u8,
                    (cb * 224.0 + 128.0).round().clamp(16.0, 240.0) as u8,
                    (cr * 224.0 + 128.0).round().clamp(16.0, 240.0) as u8,
                )
            };
            y_plane[dst_off + col] = yv;
            u_plane[dst_off + col] = uv;
            v_plane[dst_off + col] = vv;
        }
    }
    out
}

/// Converts a full-chroma 8-bit [`I444`] picture into tightly packed 32-bit BGRA (`A = 255`)
/// using the matrix and range in `color_space`.
#[must_use]
pub fn i444_to_bgra(src: &I444<'_>, color_space: VideoColorSpace) -> Vec<u8> {
    let w = src.width as usize;
    let h = src.height as usize;
    let mut out = vec![0u8; w * h * 4];
    let (kr, kb) = color_space.matrix.kr_kb();
    let kg = 1.0 - kr - kb;
    let r_cr = 2.0 * (1.0 - kr);
    let b_cb = 2.0 * (1.0 - kb);
    let g_cr = 2.0 * kr * (1.0 - kr) / kg;
    let g_cb = 2.0 * kb * (1.0 - kb) / kg;
    let full = color_space.range == ColorRange::Full;
    let identity = color_space.matrix == MatrixCoefficients::Identity;

    for row in 0..h {
        let y_row = &src.y[row * src.y_stride..row * src.y_stride + w];
        let u_row = &src.u[row * src.u_stride..row * src.u_stride + w];
        let v_row = &src.v[row * src.v_stride..row * src.v_stride + w];
        let dst_row = &mut out[row * w * 4..(row + 1) * w * 4];
        for col in 0..w {
            if identity {
                dst_row[col * 4] = u_row[col];
                dst_row[col * 4 + 1] = y_row[col];
                dst_row[col * 4 + 2] = v_row[col];
                dst_row[col * 4 + 3] = 255;
                continue;
            }
            let (yp, cb, cr) = if full {
                (
                    f64::from(y_row[col]) / 255.0,
                    (f64::from(u_row[col]) - 128.0) / 255.0,
                    (f64::from(v_row[col]) - 128.0) / 255.0,
                )
            } else {
                (
                    (f64::from(y_row[col]) - 16.0) / 219.0,
                    (f64::from(u_row[col]) - 128.0) / 224.0,
                    (f64::from(v_row[col]) - 128.0) / 224.0,
                )
            };
            let rf = (yp + r_cr * cr).clamp(0.0, 1.0);
            let gf = (yp - g_cr * cr - g_cb * cb).clamp(0.0, 1.0);
            let bf = (yp + b_cb * cb).clamp(0.0, 1.0);
            dst_row[col * 4] = (bf * 255.0).round() as u8;
            dst_row[col * 4 + 1] = (gf * 255.0).round() as u8;
            dst_row[col * 4 + 2] = (rf * 255.0).round() as u8;
            dst_row[col * 4 + 3] = 255;
        }
    }
    out
}

/// Converts a 10-bit packed `R10G10B10A2` image (`u32` little-endian pixels:
/// `R = bits 9..0`, `G = bits 19..10`, `B = bits 29..20`, `A = bits 31..30`) directly into a
/// 10-bit MSB-aligned [`P010Buffer`] using exact BT.2020 / BT.709 matrix math.
///
/// All 10 bits of precision are preserved end-to-end without ever truncating to 8-bit.
#[must_use]
pub fn rgb10a2_to_p010(
    rgb10a2: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    color_space: VideoColorSpace,
) -> P010Buffer {
    let w = width as usize;
    let h = height as usize;
    let cw = width.div_ceil(2) as usize;
    let ch = height.div_ceil(2) as usize;
    let mut out = P010Buffer::new(width, height).with_color_space(color_space);
    let (kr, kb) = color_space.matrix.kr_kb();
    let kg = 1.0 - kr - kb;
    let inv_2_1_kb = 0.5 / (1.0 - kb);
    let inv_2_1_kr = 0.5 / (1.0 - kr);
    let full = color_space.range == ColorRange::Full;

    // Accumulate full-precision Cb/Cr per 2x2 chroma cell so chroma subsampling averages
    // 10-bit linear values rather than dropping samples.
    let mut cb_sum = vec![0.0f64; cw * ch];
    let mut cr_sum = vec![0.0f64; cw * ch];
    let mut c_cnt = vec![0u32; cw * ch];

    for row in 0..h {
        let src_row = &rgb10a2[row * stride..row * stride + w * 4];
        let cy = row / 2;
        for col in 0..w {
            let word = u32::from_le_bytes([
                src_row[col * 4],
                src_row[col * 4 + 1],
                src_row[col * 4 + 2],
                src_row[col * 4 + 3],
            ]);
            let r10 = (word & 0x3FF) as f64 / 1023.0;
            let g10 = ((word >> 10) & 0x3FF) as f64 / 1023.0;
            let b10 = ((word >> 20) & 0x3FF) as f64 / 1023.0;
            let yp = kr * r10 + kg * g10 + kb * b10;
            let cb = (b10 - yp) * inv_2_1_kb;
            let cr = (r10 - yp) * inv_2_1_kr;

            let y10 = if full {
                (yp * 1023.0).round().clamp(0.0, 1023.0) as u16
            } else {
                (yp * 876.0 + 64.0).round().clamp(64.0, 940.0) as u16
            };
            out.y[row * w + col] = y10 << 6;

            let cidx = cy * cw + (col / 2);
            cb_sum[cidx] += cb;
            cr_sum[cidx] += cr;
            c_cnt[cidx] += 1;
        }
    }

    for cidx in 0..(cw * ch) {
        let n = f64::from(c_cnt[cidx].max(1));
        let cb = cb_sum[cidx] / n;
        let cr = cr_sum[cidx] / n;
        let (u10, v10) = if full {
            (
                (cb * 1023.0 + 512.0).round().clamp(0.0, 1023.0) as u16,
                (cr * 1023.0 + 512.0).round().clamp(0.0, 1023.0) as u16,
            )
        } else {
            (
                (cb * 896.0 + 512.0).round().clamp(64.0, 960.0) as u16,
                (cr * 896.0 + 512.0).round().clamp(64.0, 960.0) as u16,
            )
        };
        out.uv[cidx * 2] = u10 << 6;
        out.uv[cidx * 2 + 1] = v10 << 6;
    }

    out
}

/// Converts a 10-bit MSB-aligned [`P010`] picture into tightly packed little-endian
/// `R10G10B10A2` pixels (`A = 3`), preserving full 10-bit precision.
#[must_use]
pub fn p010_to_rgb10a2(src: &P010<'_>, color_space: VideoColorSpace) -> Vec<u8> {
    let w = src.width as usize;
    let h = src.height as usize;
    let mut out = vec![0u8; w * h * 4];
    let (kr, kb) = color_space.matrix.kr_kb();
    let kg = 1.0 - kr - kb;
    let r_cr = 2.0 * (1.0 - kr);
    let b_cb = 2.0 * (1.0 - kb);
    let g_cr = 2.0 * kr * (1.0 - kr) / kg;
    let g_cb = 2.0 * kb * (1.0 - kb) / kg;
    let full = color_space.range == ColorRange::Full;

    for row in 0..h {
        let y_row = &src.y[row * src.y_stride..row * src.y_stride + w];
        let uv_row = &src.uv[(row / 2) * src.uv_stride..];
        let dst_row = &mut out[row * w * 4..(row + 1) * w * 4];
        for col in 0..w {
            let y10 = f64::from(y_row[col] >> 6);
            let cx = col / 2;
            let u10 = f64::from(uv_row[cx * 2] >> 6);
            let v10 = f64::from(uv_row[cx * 2 + 1] >> 6);
            let (yp, cb, cr) = if full {
                (y10 / 1023.0, (u10 - 512.0) / 1023.0, (v10 - 512.0) / 1023.0)
            } else {
                (
                    (y10 - 64.0) / 876.0,
                    (u10 - 512.0) / 896.0,
                    (v10 - 512.0) / 896.0,
                )
            };
            let r10 = ((yp + r_cr * cr).clamp(0.0, 1.0) * 1023.0).round() as u32;
            let g10 = ((yp - g_cr * cr - g_cb * cb).clamp(0.0, 1.0) * 1023.0).round() as u32;
            let b10 = ((yp + b_cb * cb).clamp(0.0, 1.0) * 1023.0).round() as u32;
            let word = (r10 & 0x3FF) | ((g10 & 0x3FF) << 10) | ((b10 & 0x3FF) << 20) | (3u32 << 30);
            dst_row[col * 4..col * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    out
}

/// Converts a 10-bit MSB-aligned [`P010`] picture to 8-bit [`I420Buffer`] with round-to-nearest
/// (`((sample + 128) >> 8).min(255)`).
#[must_use]
pub fn p010_to_i420(src: &P010<'_>) -> I420Buffer {
    let w = src.width as usize;
    let h = src.height as usize;
    let cw = src.chroma_width() as usize;
    let ch = src.chroma_height() as usize;
    let mut out = I420Buffer::new(src.width, src.height);
    let (y_dst, rest) = out.data.split_at_mut(w * h);
    let (u_dst, v_dst) = rest.split_at_mut(cw * ch);

    for r in 0..h {
        let s_row = &src.y[r * src.y_stride..r * src.y_stride + w];
        let d_row = &mut y_dst[r * w..(r + 1) * w];
        for (c, dst) in d_row.iter_mut().enumerate() {
            *dst = ((u32::from(s_row[c]) + 128) >> 8).min(255) as u8;
        }
    }

    for r in 0..ch {
        let s_row = &src.uv[r * src.uv_stride..r * src.uv_stride + cw * 2];
        let u_row = &mut u_dst[r * cw..(r + 1) * cw];
        let v_row = &mut v_dst[r * cw..(r + 1) * cw];
        for c in 0..cw {
            u_row[c] = ((u32::from(s_row[c * 2]) + 128) >> 8).min(255) as u8;
            v_row[c] = ((u32::from(s_row[c * 2 + 1]) + 128) >> 8).min(255) as u8;
        }
    }

    out
}

/// Promotes an 8-bit [`I420`] picture to a 10-bit MSB-aligned [`P010Buffer`] (`u16::from(v) << 8`).
#[must_use]
pub fn i420_to_p010(src: &I420<'_>) -> P010Buffer {
    let w = src.width as usize;
    let h = src.height as usize;
    let cw = src.chroma_width() as usize;
    let ch = src.chroma_height() as usize;
    let mut out =
        P010Buffer::new(src.width, src.height).with_color_space(VideoColorSpace::bt709_sdr());

    for r in 0..h {
        let s_row = &src.y[r * src.y_stride..r * src.y_stride + w];
        let d_row = &mut out.y[r * w..(r + 1) * w];
        for (c, &sample) in s_row.iter().enumerate() {
            d_row[c] = u16::from(sample) << 8;
        }
    }

    for r in 0..ch {
        let u_row = &src.u[r * src.uv_stride..r * src.uv_stride + cw];
        let v_row = &src.v[r * src.uv_stride..r * src.uv_stride + cw];
        let d_row = &mut out.uv[r * cw * 2..(r + 1) * cw * 2];
        for c in 0..cw {
            d_row[c * 2] = u16::from(u_row[c]) << 8;
            d_row[c * 2 + 1] = u16::from(v_row[c]) << 8;
        }
    }

    out
}

/// Downsamples an 8-bit 4:4:4 [`I444`] picture to 4:2:0 [`I420Buffer`] using a 2x2 box filter
/// on the Cb and Cr planes.
#[must_use]
pub fn i444_to_i420(src: &I444<'_>) -> I420Buffer {
    let w = src.width as usize;
    let h = src.height as usize;
    let cw = src.width.div_ceil(2) as usize;
    let ch = src.height.div_ceil(2) as usize;
    let mut out = I420Buffer::new(src.width, src.height);
    let (y_dst, rest) = out.data.split_at_mut(w * h);
    let (u_dst, v_dst) = rest.split_at_mut(cw * ch);

    for r in 0..h {
        y_dst[r * w..(r + 1) * w].copy_from_slice(&src.y[r * src.y_stride..r * src.y_stride + w]);
    }
    scale_plane(src.u, src.u_stride, w, h, u_dst, cw, ch);
    scale_plane(src.v, src.v_stride, w, h, v_dst, cw, ch);
    out
}

/// Upsamples an 8-bit 4:2:0 [`I420`] picture to 4:4:4 [`I444Buffer`] by replicating chroma samples.
#[must_use]
pub fn i420_to_i444(src: &I420<'_>) -> I444Buffer {
    let w = src.width as usize;
    let h = src.height as usize;
    let mut out =
        I444Buffer::new(src.width, src.height).with_color_space(VideoColorSpace::bt709_sdr());
    let (y_dst, u_dst, v_dst) = out.planes_mut();
    for r in 0..h {
        y_dst[r * w..(r + 1) * w].copy_from_slice(&src.y[r * src.y_stride..r * src.y_stride + w]);
        let cr = r / 2;
        let u_src = &src.u[cr * src.uv_stride..];
        let v_src = &src.v[cr * src.uv_stride..];
        for c in 0..w {
            u_dst[r * w + c] = u_src[c / 2];
            v_dst[r * w + c] = v_src[c / 2];
        }
    }
    out
}

/// 10-bit PSNR of `b` against `a` over Y and UV planes (peak = `1023.0`), in dB; `None` when
/// dimensions differ. Identical pictures give `100.0` dB.
#[must_use]
pub fn psnr_p010(a: &P010<'_>, b: &P010<'_>) -> Option<f64> {
    if a.width != b.width || a.height != b.height {
        return None;
    }
    let w = a.width as usize;
    let h = a.height as usize;
    let cw2 = a.chroma_width() as usize * 2;
    let ch = a.chroma_height() as usize;
    let (mut sse, mut n) = (0u64, 0u64);
    for r in 0..h {
        let ra = &a.y[r * a.y_stride..r * a.y_stride + w];
        let rb = &b.y[r * b.y_stride..r * b.y_stride + w];
        for (&x, &y) in ra.iter().zip(rb) {
            let d = i64::from(x >> 6) - i64::from(y >> 6);
            sse += (d * d) as u64;
        }
        n += w as u64;
    }
    for r in 0..ch {
        let ra = &a.uv[r * a.uv_stride..r * a.uv_stride + cw2];
        let rb = &b.uv[r * b.uv_stride..r * b.uv_stride + cw2];
        for (&x, &y) in ra.iter().zip(rb) {
            let d = i64::from(x >> 6) - i64::from(y >> 6);
            sse += (d * d) as u64;
        }
        n += cw2 as u64;
    }
    if sse == 0 {
        return Some(100.0);
    }
    let mse = sse as f64 / n as f64;
    Some(10.0 * (1023.0 * 1023.0 / mse).log10())
}

/// 8-bit 4:4:4 PSNR of `b` against `a` over Y, U, and V planes (peak = `255.0`), in dB; `None`
/// when dimensions differ. Identical pictures give `100.0` dB.
#[must_use]
pub fn psnr_i444(a: &I444<'_>, b: &I444<'_>) -> Option<f64> {
    if a.width != b.width || a.height != b.height {
        return None;
    }
    let w = a.width as usize;
    let h = a.height as usize;
    let (mut sse, mut n) = (0u64, 0u64);
    for (pa, sa, pb, sb) in [
        (a.y, a.y_stride, b.y, b.y_stride),
        (a.u, a.u_stride, b.u, b.u_stride),
        (a.v, a.v_stride, b.v, b.v_stride),
    ] {
        for r in 0..h {
            let ra = &pa[r * sa..r * sa + w];
            let rb = &pb[r * sb..r * sb + w];
            for (&x, &y) in ra.iter().zip(rb) {
                let d = i64::from(x) - i64::from(y);
                sse += (d * d) as u64;
            }
            n += w as u64;
        }
    }
    if sse == 0 {
        return Some(100.0);
    }
    let mse = sse as f64 / n as f64;
    Some(10.0 * (255.0 * 255.0 / mse).log10())
}

/// Scales `src` to `width` x `height` into `out` (reusing its allocation): each output sample
/// is the mean of the source samples its area covers (a box filter, exact for the integer
/// ratios and good enough for the send pipeline's resolution steps), nearest sample when
/// enlarging. The send pipeline's resolution degradation uses it.
pub fn scale_into(src: &I420<'_>, width: u32, height: u32, out: &mut I420Buffer) {
    let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
    let (w, h) = (width as usize, height as usize);
    out.width = width;
    out.height = height;
    out.data.clear();
    out.data.resize(w * h + 2 * cw * ch, 0);
    let (y, rest) = out.data.split_at_mut(w * h);
    let (u, v) = rest.split_at_mut(cw * ch);
    let (sw, sh) = (src.width as usize, src.height as usize);
    let (scw, sch) = (src.chroma_width() as usize, src.chroma_height() as usize);
    scale_plane(src.y, src.y_stride, sw, sh, y, w, h);
    scale_plane(src.u, src.uv_stride, scw, sch, u, cw, ch);
    scale_plane(src.v, src.uv_stride, scw, sch, v, cw, ch);
}

fn scale_plane(
    src: &[u8],
    stride: usize,
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    for oy in 0..dh {
        let y0 = oy * sh / dh;
        let y1 = ((oy + 1) * sh / dh).max(y0 + 1).min(sh);
        for ox in 0..dw {
            let x0 = ox * sw / dw;
            let x1 = ((ox + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut sum = 0u32;
            for r in y0..y1 {
                let row = &src[r * stride + x0..r * stride + x1];
                sum += row.iter().map(|&p| u32::from(p)).sum::<u32>();
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            dst[oy * dw + ox] = ((sum + n / 2) / n) as u8;
        }
    }
}

/// The PSNR of `b` against `a` over all three planes (the libvpx / WebRTC convention: the
/// mean squared error of every sample of Y, U and V together), in dB; `None` when the sizes
/// differ. Identical pictures give 100 dB.
pub fn psnr(a: &I420<'_>, b: &I420<'_>) -> Option<f64> {
    if a.width != b.width || a.height != b.height {
        return None;
    }
    let (mut sse, mut n) = (0u64, 0u64);
    for (ra, rb) in a.rows().zip(b.rows()) {
        for (&x, &y) in ra.iter().zip(rb) {
            let d = i64::from(x) - i64::from(y);
            sse += (d * d) as u64;
        }
        n += ra.len() as u64;
    }
    if sse == 0 {
        return Some(100.0);
    }
    let mse = sse as f64 / n as f64;
    Some(10.0 * (255.0 * 255.0 / mse).log10())
}

/// A deterministic synthetic camera-like source: a textured background that pans, a few
/// moving shapes, and a little temporal noise, so that encoders meet motion, detail and
/// noise as they do with a camera. Every test that encodes uses it (no camera runs in CI).
#[derive(Debug, Clone)]
pub struct TestSource {
    width: u32,
    height: u32,
    frame: u32,
    noise: u64,
}

impl TestSource {
    /// A source of `width` x `height`.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame: 0,
            noise: 0x9e37_79b9_7f4a_7c15,
        }
    }

    fn next_noise(&mut self) -> u8 {
        self.noise ^= self.noise << 13;
        self.noise ^= self.noise >> 7;
        self.noise ^= self.noise << 17;
        (self.noise & 7) as u8
    }

    /// The next picture.
    pub fn next_picture(&mut self) -> I420Buffer {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (
            self.width.div_ceil(2) as usize,
            self.height.div_ceil(2) as usize,
        );
        let t = self.frame as usize;
        let mut b = I420Buffer::new(self.width, self.height);
        let pan = t * 2;
        // Shapes: (x speed, y speed, size, luma).
        let shapes = [
            (3usize, 1usize, h / 4, 230u8),
            (2, 3, h / 6, 30),
            (5, 2, h / 8, 180),
        ];
        for y in 0..h {
            for x in 0..w {
                let (px, py) = (x + pan, y + t / 2);
                // A texture of soft stripes and a checker, panning.
                let stripe = ((px / 3 + py / 5) % 32) as u8 * 3;
                let checker = if ((px / 24) + (py / 24)) % 2 == 0 {
                    40
                } else {
                    0
                };
                let mut l = 60u8.saturating_add(stripe).saturating_add(checker);
                for (i, &(sx, sy, size, luma)) in shapes.iter().enumerate() {
                    let cx = (t * sx + i * w / 3) % (w + size);
                    let cy = (t * sy + i * h / 3) % (h + size);
                    if x + size >= cx && x < cx && y + size >= cy && y < cy {
                        l = luma;
                    }
                }
                b.data[y * w + x] = l.saturating_add(self.next_noise());
            }
        }
        let (u, v) = b.data[w * h..].split_at_mut(cw * ch);
        for y in 0..ch {
            for x in 0..cw {
                u[y * cw + x] = (96 + ((x + pan / 2) * 64 / cw.max(1)) as u32 % 64) as u8;
                v[y * cw + x] = (100 + ((y + t / 4) * 64 / ch.max(1)) as u32 % 64) as u8;
            }
        }
        self.frame += 1;
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psnr_of_a_picture_against_itself_is_the_ceiling_and_drops_with_error() {
        let mut s = TestSource::new(64, 48);
        let a = s.next_picture();
        assert_eq!(psnr(&a.view(), &a.view()), Some(100.0));
        let mut b = a.clone();
        for p in b.data.iter_mut().step_by(7) {
            *p = p.wrapping_add(8);
        }
        let v = psnr(&a.view(), &b.view()).expect("same size");
        assert!((20.0..60.0).contains(&v), "{v}");
        assert_eq!(psnr(&a.view(), &I420Buffer::new(32, 32).view()), None);
    }

    #[test]
    fn scaling_halves_by_averaging_and_keeps_the_picture_recognisable() {
        let mut s = TestSource::new(64, 48);
        let a = s.next_picture();
        let mut half = I420Buffer::default();
        scale_into(&a.view(), 32, 24, &mut half);
        assert_eq!((half.width, half.height), (32, 24));
        assert_eq!(half.data.len(), 32 * 24 + 2 * 16 * 12);
        // Each output luma sample is the rounded mean of its 2x2 block.
        let av = a.view();
        let mean = (u32::from(av.y[0])
            + u32::from(av.y[1])
            + u32::from(av.y[64])
            + u32::from(av.y[65])
            + 2)
            / 4;
        assert_eq!(u32::from(half.view().y[0]), mean);
        // Scaled back up (nearest), it is close to the source.
        let mut back = I420Buffer::default();
        scale_into(&half.view(), 64, 48, &mut back);
        let q = psnr(&a.view(), &back.view()).expect("same size");
        assert!(q > 18.0, "{q:.1} dB");
        // The same size is a copy.
        let mut same = I420Buffer::default();
        scale_into(&a.view(), 64, 48, &mut same);
        assert_eq!(same, a);
    }

    #[test]
    fn the_source_moves_and_odd_sizes_round_the_chroma_up() {
        let mut s = TestSource::new(33, 17);
        let a = s.next_picture();
        let b = s.next_picture();
        assert_ne!(a, b);
        assert_eq!(a.data.len(), 33 * 17 + 2 * 17 * 9);
        assert!(a.view().is_valid());
        assert_eq!(a.view().to_buffer(), a);
    }

    #[test]
    fn p010_preserves_all_10_bits_including_low_2_bits_without_8bit_truncation() {
        // 1024x2 ramp covering every single 10-bit code point 0..=1023.
        let (w, h) = (1024u32, 2u32);
        let mut rgb10a2 = vec![0u8; (w * h * 4) as usize];
        for row in 0..h {
            for col in 0..w {
                let v = col; // 0..=1023
                let word = v | (v << 10) | (v << 20) | (3u32 << 30);
                let off = ((row * w + col) * 4) as usize;
                rgb10a2[off..off + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        let full_bt2020 = VideoColorSpace {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferCharacteristics::Pq,
            matrix: MatrixCoefficients::Bt2020Ncl,
            range: ColorRange::Full,
            mastering_display: Some(MasteringDisplayMetadata::hdr10_1000_nits()),
        };
        let p010 = rgb10a2_to_p010(&rgb10a2, w, h, (w * 4) as usize, full_bt2020);
        assert!(p010.view().is_valid());

        // Every single 10-bit value 0..=1023 must survive intact, including low 2 bits 0, 1, 2, 3!
        let mut seen_low2 = [0usize; 4];
        for col in 0..w {
            let y10 = p010.y_sample(col, 0);
            assert_eq!(
                y10, col as u16,
                "10-bit value {col} truncated or shifted (got {y10})"
            );
            seen_low2[(y10 & 3) as usize] += 1;
        }
        assert_eq!(seen_low2, [256, 256, 256, 256]);

        // Lossless stride pack/unpack must preserve all 10 bits identically.
        let y_pitch = (w as usize) * 2 + 32;
        let uv_pitch = (w as usize) * 2 + 64;
        let mut dst_y = vec![0xAAu8; y_pitch * h as usize];
        let mut dst_uv = vec![0x55u8; uv_pitch * (h as usize / 2)];
        pack_p010_into_bytes(&p010.view(), &mut dst_y, y_pitch, &mut dst_uv, uv_pitch);

        let mut unpacked = P010Buffer::default().with_color_space(full_bt2020);
        unpack_p010_from_bytes(&dst_y, y_pitch, &dst_uv, uv_pitch, w, h, &mut unpacked);
        assert_eq!(unpacked.y, p010.y);
        assert_eq!(unpacked.uv, p010.uv);
        assert_eq!(psnr_p010(&p010.view(), &unpacked.view()), Some(100.0));

        // Round-trip back to RGB10A2 preserves all 1024 grey levels exactly.
        let round = p010_to_rgb10a2(&unpacked.view(), full_bt2020);
        assert_eq!(round, rgb10a2);

        // Limited-range BT.2020 PQ also preserves > 870 distinct 10-bit levels across all low2 bits.
        let limited_p010 = rgb10a2_to_p010(
            &rgb10a2,
            w,
            h,
            (w * 4) as usize,
            VideoColorSpace::bt2020_hdr10(None),
        );
        let mut distinct = std::collections::BTreeSet::new();
        let mut low2_hits = [false; 4];
        for col in 0..w {
            let y10 = limited_p010.y_sample(col, 0);
            distinct.insert(y10);
            low2_hits[(y10 & 3) as usize] = true;
        }
        assert!(
            distinct.len() >= 870,
            "got {} distinct levels",
            distinct.len()
        );
        assert_eq!(low2_hits, [true, true, true, true]);

        // p010_to_i420 uses proper rounding (not truncation): 10-bit 514 (0x8080) rounds to 129,
        // 513 (0x8040) rounds to 128, 515 (0x80C0) rounds to 129.
        let mut round_buf = P010Buffer::new(4, 2);
        round_buf.set_y_sample(0, 0, 512);
        round_buf.set_y_sample(1, 0, 513);
        round_buf.set_y_sample(2, 0, 514);
        round_buf.set_y_sample(3, 0, 515);
        let i420 = p010_to_i420(&round_buf.view());
        assert_eq!(&i420.view().y[..4], &[128, 128, 129, 129]);

        // i420 -> p010 -> i420 is exact.
        let promoted = i420_to_p010(&i420.view());
        assert_eq!(p010_to_i420(&promoted.view()), i420);
    }

    #[test]
    fn i444_preserves_1px_colored_text_checkerboard_vs_420() {
        // 1-pixel alternating pure red (255,0,0) and pure cyan (0,255,255) checkerboard:
        // 4:2:0 averages adjacent red+cyan pixels into grey, destroying chroma; 4:4:4 keeps
        // razor-sharp colored pixels!
        let (w, h) = (16u32, 16u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                if (x + y) % 2 == 0 {
                    // Red in BGRA: B=0, G=0, R=255, A=255
                    bgra[off..off + 4].copy_from_slice(&[0, 0, 255, 255]);
                } else {
                    // Cyan in BGRA: B=255, G=255, R=0, A=255
                    bgra[off..off + 4].copy_from_slice(&[255, 255, 0, 255]);
                }
            }
        }
        let cs = VideoColorSpace::bt709_full();
        let i444 = bgra_to_i444(&bgra, w, h, (w * 4) as usize, cs);
        assert!(i444.view().is_valid());
        assert_eq!(psnr_i444(&i444.view(), &i444.view()), Some(100.0));

        // 4:4:4 round-trip to BGRA stays within +/- 2 levels per channel on every 1px checkerboard cell.
        let bgra_444 = i444_to_bgra(&i444.view(), cs);
        let max_err_444 = bgra
            .iter()
            .zip(&bgra_444)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!(
            max_err_444 <= 2,
            "4:4:4 checkerboard max channel error {max_err_444} > 2"
        );

        // Contrast with 4:2:0 downsampling: 2x2 red+cyan chroma cancels out completely.
        let i420 = i444_to_i420(&i444.view());
        let upsampled = i420_to_i444(&i420.view());
        let bgra_420 = i444_to_bgra(&upsampled.view(), cs);
        let max_err_420 = bgra
            .iter()
            .zip(&bgra_420)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!(
            max_err_420 > 100,
            "4:2:0 should lose 1px chroma detail (got max err {max_err_420})"
        );
    }

    #[test]
    fn video_color_space_hdr10_and_hlg_map_cleanly_to_rtp_extension() {
        let sdr = VideoColorSpace::bt709_sdr();
        assert!(!sdr.is_hdr());
        let sdr_ext = sdr.to_rtp_extension();
        assert_eq!(sdr_ext.primaries, 1);
        assert_eq!(sdr_ext.transfer, 1);
        assert_eq!(sdr_ext.matrix, 1);
        assert_eq!(sdr_ext.range, 1);
        assert!(sdr_ext.hdr_metadata.is_none());
        assert_eq!(VideoColorSpace::from_rtp_extension(&sdr_ext), sdr);

        let hdr10 =
            VideoColorSpace::bt2020_hdr10(Some(MasteringDisplayMetadata::hdr10_1000_nits()));
        assert!(hdr10.is_hdr());
        let hdr10_ext = hdr10.to_rtp_extension();
        assert_eq!(hdr10_ext.primaries, 9);
        assert_eq!(hdr10_ext.transfer, 16);
        assert_eq!(hdr10_ext.matrix, 9);
        assert_eq!(hdr10_ext.range, 1);
        let meta = hdr10_ext.hdr_metadata.expect("SMPTE ST 2086 metadata");
        assert_eq!(meta.luminance_max, 1000);
        assert_eq!(meta.max_content_light_level, 1000);
        assert_eq!(meta.max_frame_average_light_level, 400);
        assert_eq!(VideoColorSpace::from_rtp_extension(&hdr10_ext), hdr10);

        let hlg = VideoColorSpace::bt2020_hlg();
        assert!(hlg.is_hdr());
        let hlg_ext: ColorSpaceExtension = hlg.into();
        assert_eq!(hlg_ext.primaries, 9);
        assert_eq!(hlg_ext.transfer, 18);
        assert_eq!(hlg_ext.matrix, 9);
        assert_eq!(VideoColorSpace::from(hlg_ext), hlg);
    }
}
