//! Runtime-probed hardware video codec backends (opt-in features `videotoolbox`, `vaapi`,
//! `nvcodec`, `mediafoundation`) and unified hardware-first encoder/decoder factories.
//!
//! Every hardware backend probes and loads its OS / driver shared library at runtime via
//! `libloading` (`dlopen` / `LoadLibrary`) so building with `--all-features` requires zero
//! proprietary SDK headers, zero C compiler, and preserves MSRV `1.89` across Linux, macOS,
//! and Windows.

use crate::decoder::{DecodeError, VideoDecoder};
use crate::encoder::{EncodeError, VideoEncoder};
use crate::picture::{I420, VideoColorSpace};

/// Hardware video acceleration backend supported by `rtci-video`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HwBackend {
    /// Apple VideoToolbox (`VideoToolbox.framework` on macOS/iOS).
    VideoToolbox,
    /// Linux VA-API (`libva.so.2`).
    VaApi,
    /// NVIDIA NVENC / NVDEC (`libnvidia-encode.so.1` / `nvEncodeAPI64.dll`).
    NvCodec,
    /// Windows Media Foundation (`mfplat.dll`).
    MediaFoundation,
}

/// Video codec requested from [`open_hardware_encoder`], [`open_hardware_encoder_with_config`],
/// or [`open_hardware_decoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HwCodec {
    /// H.264 / AVC (Annex-B).
    H264,
    /// H.265 / HEVC (Annex-B).
    Hevc,
    /// AV1 (OBU stream; hardware decode/encode where supported by the GPU driver, cleanly
    /// returning `InvalidConfig` / `Corrupt` so callers fall back to `dav1d` / `rav1e`).
    Av1,
}

impl HwCodec {
    /// Human-readable short name for diagnostics and capability reports.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// HEVC / H.265 profile level shared across all hardware video backends
/// (Apple VideoToolbox, NVIDIA NVENC, Linux VA-API, and Windows Media Foundation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum HevcProfile {
    /// HEVC Main Profile (8-bit 4:2:0, ITU-T H.265 `general_profile_idc = 1`) — widest browser
    /// and hardware decode interoperability (default).
    #[default]
    Main,
    /// HEVC Main10 Profile (10-bit 4:2:0 HDR, `general_profile_idc = 2`), falling back to
    /// [`Self::Main`] when the active driver or GPU does not expose 10-bit HEVC encoding.
    Main10,
    /// HEVC Main 4:2:2 10-bit Profile (10-bit 4:2:2 HDR, Format Range Extensions
    /// `general_profile_idc = 4`), falling back to [`Self::Main10`] → [`Self::Main`] when
    /// unavailable on the active GPU.
    Main42210,
    /// HEVC Main 4:4:4 Profile (8-bit 4:4:4 full-chroma for sharp IDE/CAD/medical text,
    /// `general_profile_idc = 4`), falling back to [`Self::Main`] when unavailable.
    Main444,
    /// HEVC Main 4:4:4 10-bit Profile (10-bit 4:4:4 HDR + full-chroma,
    /// `general_profile_idc = 4`), falling back to [`Self::Main42210`] → [`Self::Main10`] →
    /// [`Self::Main`] when unavailable.
    Main44410,
}

impl HevcProfile {
    /// Sample bit depth in bits per component (`8` or `10`).
    #[must_use]
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Main | Self::Main444 => 8,
            Self::Main10 | Self::Main42210 | Self::Main44410 => 10,
        }
    }

    /// Whether this profile carries 10-bit precision suitable for HDR10 / HLG workflows.
    #[must_use]
    pub const fn is_hdr_capable(self) -> bool {
        self.bit_depth() >= 10
    }

    /// Chroma subsampling notation (`"4:2:0"`, `"4:2:2"`, or `"4:4:4"`).
    #[must_use]
    pub const fn chroma_subsampling(self) -> &'static str {
        match self {
            Self::Main | Self::Main10 => "4:2:0",
            Self::Main42210 => "4:2:2",
            Self::Main444 | Self::Main44410 => "4:4:4",
        }
    }

    /// ITU-T H.265 `general_profile_idc` value (`1` = Main, `2` = Main10, `4` = RExt).
    #[must_use]
    pub const fn general_profile_idc(self) -> u8 {
        match self {
            Self::Main => 1,
            Self::Main10 => 2,
            Self::Main42210 | Self::Main444 | Self::Main44410 => 4,
        }
    }

    /// Ordered graceful-degradation profile chain starting with `self`.
    #[must_use]
    pub const fn fallback_chain(self) -> &'static [Self] {
        match self {
            Self::Main => &[Self::Main],
            Self::Main10 => &[Self::Main10, Self::Main],
            Self::Main42210 => &[Self::Main42210, Self::Main10, Self::Main],
            Self::Main444 => &[Self::Main444, Self::Main],
            Self::Main44410 => &[Self::Main44410, Self::Main42210, Self::Main10, Self::Main],
        }
    }
}

/// AV1 bitstream profile (`seq_profile` in the AV1 Sequence Header OBU).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Av1Profile {
    /// AV1 Main Profile (`seq_profile = 0`: 8-bit or 10-bit 4:2:0 — widest hardware support).
    #[default]
    Main,
    /// AV1 High Profile (`seq_profile = 1`: 8-bit or 10-bit 4:4:4 full chroma for crisp text/CAD).
    High444,
    /// AV1 Professional Profile (`seq_profile = 2`: up to 12-bit 4:2:2 / 4:4:4).
    Professional,
}

impl Av1Profile {
    /// AV1 Sequence Header `seq_profile` value (`0`, `1`, or `2`).
    #[must_use]
    pub const fn seq_profile(self) -> u8 {
        match self {
            Self::Main => 0,
            Self::High444 => 1,
            Self::Professional => 2,
        }
    }

    /// Returns `true` when this AV1 profile carries full 4:4:4 chroma.
    #[must_use]
    pub const fn is_444(self) -> bool {
        matches!(self, Self::High444 | Self::Professional)
    }

    /// Ordered graceful-degradation profile chain starting with `self`.
    #[must_use]
    pub const fn fallback_chain(self) -> &'static [Self] {
        match self {
            Self::Main => &[Self::Main],
            Self::High444 => &[Self::High444, Self::Main],
            Self::Professional => &[Self::Professional, Self::High444, Self::Main],
        }
    }
}

/// Configuration for [`open_hardware_encoder_with_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HwEncoderConfig {
    /// Target video codec (`H264`, `Hevc`, or `Av1`).
    pub codec: HwCodec,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Expected frame rate in frames per second.
    pub fps: u32,
    /// Target average bitrate in bits per second.
    pub bitrate_bps: u32,
    /// Requested HEVC profile level (ignored for H.264 and AV1).
    pub hevc_profile: HevcProfile,
    /// Requested AV1 profile level (ignored for H.264 and HEVC).
    pub av1_profile: Av1Profile,
    /// Optional color space / HDR10 / HLG metadata tagged on the hardware bitstream.
    pub color_space: Option<VideoColorSpace>,
}

impl HwEncoderConfig {
    /// Creates an encoder configuration with default [`HevcProfile::Main`] and
    /// [`Av1Profile::Main`].
    #[must_use]
    pub const fn new(codec: HwCodec, width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Self {
        Self {
            codec,
            width,
            height,
            fps,
            bitrate_bps,
            hevc_profile: HevcProfile::Main,
            av1_profile: Av1Profile::Main,
            color_space: None,
        }
    }

    /// Sets the requested HEVC profile level (ignored for H.264 and AV1).
    #[must_use]
    pub const fn with_hevc_profile(mut self, profile: HevcProfile) -> Self {
        self.hevc_profile = profile;
        self
    }

    /// Sets the requested AV1 profile level (ignored for H.264 and HEVC).
    #[must_use]
    pub const fn with_av1_profile(mut self, profile: Av1Profile) -> Self {
        self.av1_profile = profile;
        self
    }

    /// Sets optional color space / HDR10 / HLG metadata for the hardware encoder VUI.
    #[must_use]
    pub const fn with_color_space(mut self, color_space: VideoColorSpace) -> Self {
        self.color_space = Some(color_space);
        self
    }
}

/// Result of runtime probing for a hardware video codec library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwProbeResult {
    /// Backend probed.
    pub backend: HwBackend,
    /// Whether the runtime shared library was successfully loaded.
    pub available: bool,
    /// Library path or soname that succeeded, if any.
    pub library: Option<&'static str>,
}

/// Detailed codec and HEVC profile capability report for a runtime-probed hardware backend.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HwBackendCapabilities {
    /// Backend probed.
    pub backend: HwBackend,
    /// Whether the runtime shared library was successfully loaded.
    pub library_available: bool,
    /// Library path or soname that loaded, if any.
    pub library: Option<&'static str>,
    /// Codecs supported by this backend's encoder on the current host.
    pub encode_codecs: Vec<HwCodec>,
    /// Codecs supported by this backend's decoder on the current host.
    pub decode_codecs: Vec<HwCodec>,
    /// HEVC profiles advertised by this backend on the current host.
    pub hevc_profiles: Vec<HevcProfile>,
}

impl HwBackendCapabilities {
    /// Returns `true` if `codec` is advertised for hardware encoding on this backend.
    #[must_use]
    pub fn supports_encode(&self, codec: HwCodec) -> bool {
        self.encode_codecs.contains(&codec)
    }

    /// Returns `true` if `codec` is advertised for hardware decoding on this backend.
    #[must_use]
    pub fn supports_decode(&self, codec: HwCodec) -> bool {
        self.decode_codecs.contains(&codec)
    }

    /// Returns `true` if `profile` is advertised for HEVC encoding on this backend.
    #[must_use]
    pub fn supports_hevc_profile(&self, profile: HevcProfile) -> bool {
        self.hevc_profiles.contains(&profile)
    }
}

/// Probes all enabled hardware video codec backends at runtime without aborting or panicking
/// when a library is absent.
#[must_use]
#[allow(clippy::vec_init_then_push)]
pub fn probe_hardware_backends() -> Vec<HwProbeResult> {
    let mut results = Vec::new();
    #[cfg(feature = "videotoolbox")]
    results.push(probe_one(
        HwBackend::VideoToolbox,
        &["/System/Library/Frameworks/VideoToolbox.framework/VideoToolbox"],
    ));
    #[cfg(feature = "vaapi")]
    results.push(probe_one(HwBackend::VaApi, &["libva.so.2", "libva.so"]));
    #[cfg(feature = "nvcodec")]
    results.push(probe_one(
        HwBackend::NvCodec,
        &[
            "libnvidia-encode.so.1",
            "nvEncodeAPI64.dll",
            "nvEncodeAPI.dll",
        ],
    ));
    #[cfg(feature = "mediafoundation")]
    results.push(probe_one(HwBackend::MediaFoundation, &["mfplat.dll"]));
    results
}

/// Probes all enabled hardware backends and returns detailed per-backend codec and
/// [`HevcProfile`] capabilities without panicking when drivers or libraries are absent.
#[must_use]
#[allow(clippy::vec_init_then_push)]
pub fn probe_hardware_capabilities() -> Vec<HwBackendCapabilities> {
    let mut caps = Vec::new();

    #[cfg(feature = "videotoolbox")]
    {
        let probe = probe_one(
            HwBackend::VideoToolbox,
            &["/System/Library/Frameworks/VideoToolbox.framework/VideoToolbox"],
        );
        let (encode_codecs, decode_codecs, hevc_profiles) = if probe.available {
            super::videotoolbox::probe_capabilities()
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        caps.push(HwBackendCapabilities {
            backend: HwBackend::VideoToolbox,
            library_available: probe.available,
            library: probe.library,
            encode_codecs,
            decode_codecs,
            hevc_profiles,
        });
    }

    #[cfg(feature = "vaapi")]
    {
        let probe = probe_one(HwBackend::VaApi, &["libva.so.2", "libva.so"]);
        let (encode_codecs, decode_codecs, hevc_profiles) = if probe.available {
            super::vaapi::probe_capabilities()
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        caps.push(HwBackendCapabilities {
            backend: HwBackend::VaApi,
            library_available: probe.available,
            library: probe.library,
            encode_codecs,
            decode_codecs,
            hevc_profiles,
        });
    }

    #[cfg(feature = "nvcodec")]
    {
        let probe = probe_one(
            HwBackend::NvCodec,
            &[
                "libnvidia-encode.so.1",
                "nvEncodeAPI64.dll",
                "nvEncodeAPI.dll",
            ],
        );
        let (encode_codecs, decode_codecs, hevc_profiles) = if probe.available {
            super::nvcodec::probe_capabilities()
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        caps.push(HwBackendCapabilities {
            backend: HwBackend::NvCodec,
            library_available: probe.available,
            library: probe.library,
            encode_codecs,
            decode_codecs,
            hevc_profiles,
        });
    }

    #[cfg(feature = "mediafoundation")]
    {
        let probe = probe_one(HwBackend::MediaFoundation, &["mfplat.dll"]);
        let (encode_codecs, decode_codecs, hevc_profiles) = if probe.available {
            super::mediafoundation::probe_capabilities()
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        caps.push(HwBackendCapabilities {
            backend: HwBackend::MediaFoundation,
            library_available: probe.available,
            library: probe.library,
            encode_codecs,
            decode_codecs,
            hevc_profiles,
        });
    }

    caps
}

/// Opens the best available hardware-accelerated video encoder for the current platform,
/// trying compiled-in hardware backends in platform priority order:
///
/// - **macOS**: Apple VideoToolbox (`videotoolbox`)
/// - **Windows**: Windows Media Foundation (`mediafoundation`) → NVIDIA NVENC (`nvcodec`)
/// - **Linux**: NVIDIA NVENC (`nvcodec`) → VA-API (`vaapi`)
///
/// Returns `Ok((backend, encoder))` on success, or [`EncodeError::InvalidConfig`] when no
/// hardware accelerator is available (for example, on a headless VM), allowing the caller to
/// fall back seamlessly to a software encoder such as OpenH264 or libvpx.
///
/// # Errors
///
/// [`EncodeError::InvalidConfig`] if every enabled hardware backend is unavailable or rejects
/// the requested codec/dimensions.
pub fn open_hardware_encoder(
    codec: HwCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
) -> Result<(HwBackend, Box<dyn VideoEncoder>), EncodeError> {
    open_hardware_encoder_with_config(HwEncoderConfig::new(codec, width, height, fps, bitrate_bps))
}

/// Like [`open_hardware_encoder`], accepting a full [`HwEncoderConfig`] so callers can select
/// [`HevcProfile::Main`], [`HevcProfile::Main10`], or [`HevcProfile::Main42210`] consistently
/// across macOS, Linux, and Windows hardware backends.
///
/// # Errors
///
/// [`EncodeError::InvalidConfig`] if every enabled hardware backend is unavailable or rejects
/// the requested codec/profile/dimensions.
#[allow(unused_variables, unused_mut)]
pub fn open_hardware_encoder_with_config(
    config: HwEncoderConfig,
) -> Result<(HwBackend, Box<dyn VideoEncoder>), EncodeError> {
    if config.width == 0 || config.height == 0 {
        return Err(EncodeError::InvalidConfig("zero dimensions".into()));
    }

    let mut errors: Vec<String> = Vec::new();

    #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
    {
        let vt_codec = match config.codec {
            HwCodec::H264 => super::videotoolbox::VideoToolboxCodec::H264,
            HwCodec::Hevc => super::videotoolbox::VideoToolboxCodec::Hevc,
            HwCodec::Av1 => super::videotoolbox::VideoToolboxCodec::Av1,
        };
        let mut vt_cfg = super::videotoolbox::VideoToolboxEncoderConfig::new(
            vt_codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
        )
        .with_hevc_profile(config.hevc_profile.into());
        if let Some(cs) = config.color_space {
            vt_cfg = vt_cfg.with_color_space(cs);
        }
        match super::videotoolbox::VideoToolboxEncoder::with_config(vt_cfg) {
            Ok(enc) => return Ok((HwBackend::VideoToolbox, Box::new(enc))),
            Err(e) => errors.push(format!("videotoolbox: {e}")),
        }
    }

    #[cfg(all(target_os = "windows", feature = "mediafoundation"))]
    {
        let mf_codec = match config.codec {
            HwCodec::H264 => super::mediafoundation::MediaFoundationCodec::H264,
            HwCodec::Hevc => super::mediafoundation::MediaFoundationCodec::Hevc,
            HwCodec::Av1 => super::mediafoundation::MediaFoundationCodec::Av1,
        };
        let mf_cfg = super::mediafoundation::MediaFoundationEncoderConfig::new(
            mf_codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
        )
        .with_hevc_profile(config.hevc_profile);
        match super::mediafoundation::MediaFoundationEncoder::with_config(mf_cfg) {
            Ok(enc) => return Ok((HwBackend::MediaFoundation, Box::new(enc))),
            Err(e) => errors.push(format!("mediafoundation: {e}")),
        }
    }

    #[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "nvcodec"))]
    {
        let nv_codec = match config.codec {
            HwCodec::H264 => super::nvcodec::NvEncCodec::H264,
            HwCodec::Hevc => super::nvcodec::NvEncCodec::Hevc,
            HwCodec::Av1 => super::nvcodec::NvEncCodec::Av1,
        };
        let nv_cfg = super::nvcodec::NvEncEncoderConfig::new(
            nv_codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
        )
        .with_hevc_profile(config.hevc_profile);
        match super::nvcodec::NvEncEncoder::with_config(nv_cfg) {
            Ok(enc) => return Ok((HwBackend::NvCodec, Box::new(enc))),
            Err(e) => errors.push(format!("nvcodec: {e}")),
        }
    }

    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    {
        let va_codec = match config.codec {
            HwCodec::H264 => super::vaapi::VaApiCodec::H264,
            HwCodec::Hevc => super::vaapi::VaApiCodec::Hevc,
            HwCodec::Av1 => super::vaapi::VaApiCodec::Av1,
        };
        let va_cfg = super::vaapi::VaApiEncoderConfig::new(
            va_codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
        )
        .with_hevc_profile(config.hevc_profile);
        match super::vaapi::VaApiEncoder::with_config(va_cfg) {
            Ok(enc) => return Ok((HwBackend::VaApi, Box::new(enc))),
            Err(e) => errors.push(format!("vaapi: {e}")),
        }
    }

    if errors.is_empty() {
        Err(EncodeError::InvalidConfig(
            "no hardware video encoder backend compiled for this platform".into(),
        ))
    } else {
        Err(EncodeError::InvalidConfig(errors.join("; ")))
    }
}

/// Opens the best available hardware-accelerated video decoder for the current platform:
///
/// - **macOS**: Apple VideoToolbox (`videotoolbox`)
/// - **Windows**: Windows Media Foundation (`mediafoundation`) → NVIDIA NVDEC (`nvcodec`)
/// - **Linux**: NVIDIA NVDEC (`nvcodec`) → VA-API (`vaapi`)
///
/// Returns `Ok((backend, decoder))` on success, or [`DecodeError::Corrupt`] when no hardware
/// decoder is available so the caller can fall back to a software decoder.
///
/// # Errors
///
/// [`DecodeError::Corrupt`] if no enabled hardware decoder is available for `codec`.
#[allow(unused_variables, unused_mut)]
pub fn open_hardware_decoder(
    codec: HwCodec,
) -> Result<(HwBackend, Box<dyn VideoDecoder>), DecodeError> {
    let mut errors: Vec<String> = Vec::new();

    #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
    {
        let vt_codec = match codec {
            HwCodec::H264 => super::videotoolbox::VideoToolboxCodec::H264,
            HwCodec::Hevc => super::videotoolbox::VideoToolboxCodec::Hevc,
            HwCodec::Av1 => super::videotoolbox::VideoToolboxCodec::Av1,
        };
        match super::videotoolbox::VideoToolboxDecoder::new(vt_codec) {
            Ok(dec) => return Ok((HwBackend::VideoToolbox, Box::new(dec))),
            Err(e) => errors.push(format!("videotoolbox: {e}")),
        }
    }

    #[cfg(all(target_os = "windows", feature = "mediafoundation"))]
    {
        let mf_codec = match codec {
            HwCodec::H264 => super::mediafoundation::MediaFoundationCodec::H264,
            HwCodec::Hevc => super::mediafoundation::MediaFoundationCodec::Hevc,
            HwCodec::Av1 => super::mediafoundation::MediaFoundationCodec::Av1,
        };
        match super::mediafoundation::MediaFoundationDecoder::new(mf_codec) {
            Ok(dec) => return Ok((HwBackend::MediaFoundation, Box::new(dec))),
            Err(e) => errors.push(format!("mediafoundation: {e}")),
        }
    }

    #[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "nvcodec"))]
    {
        let nv_codec = match codec {
            HwCodec::H264 => super::nvcodec::NvEncCodec::H264,
            HwCodec::Hevc => super::nvcodec::NvEncCodec::Hevc,
            HwCodec::Av1 => super::nvcodec::NvEncCodec::Av1,
        };
        match super::nvcodec::NvDecDecoder::new(nv_codec) {
            Ok(dec) => return Ok((HwBackend::NvCodec, Box::new(dec))),
            Err(e) => errors.push(format!("nvdec: {e}")),
        }
    }

    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    {
        let va_codec = match codec {
            HwCodec::H264 => super::vaapi::VaApiCodec::H264,
            HwCodec::Hevc => super::vaapi::VaApiCodec::Hevc,
            HwCodec::Av1 => super::vaapi::VaApiCodec::Av1,
        };
        match super::vaapi::VaApiDecoder::new(va_codec) {
            Ok(dec) => return Ok((HwBackend::VaApi, Box::new(dec))),
            Err(e) => errors.push(format!("vaapi: {e}")),
        }
    }

    if errors.is_empty() {
        Err(DecodeError::Corrupt(
            "no hardware video decoder backend compiled for this platform".into(),
        ))
    } else {
        Err(DecodeError::Corrupt(errors.join("; ")))
    }
}

/// Packs an 8-bit planar `I420` picture into MSB-aligned 10-bit semi-planar `P010`
/// (`NV_ENC_BUFFER_FORMAT_YUV420_10BIT` / `MFVideoFormat_P010`), where each sample is a
/// little-endian `u16` with the 8-bit sample shifted into bits `15..8` (`u16::from(v) << 8`).
#[allow(dead_code)]
pub(crate) fn pack_i420_to_p010(
    picture: &I420<'_>,
    dst_y: &mut [u8],
    y_pitch_bytes: usize,
    dst_uv: &mut [u8],
    uv_pitch_bytes: usize,
) {
    let w = picture.width as usize;
    let h = picture.height as usize;
    let cw = picture.chroma_width() as usize;
    let ch = picture.chroma_height() as usize;

    for r in 0..h {
        let src = &picture.y[r * picture.y_stride..r * picture.y_stride + w];
        let dst = &mut dst_y[r * y_pitch_bytes..r * y_pitch_bytes + w * 2];
        for (c, &sample) in src.iter().enumerate() {
            let le = (u16::from(sample) << 8).to_le_bytes();
            dst[c * 2] = le[0];
            dst[c * 2 + 1] = le[1];
        }
    }

    for r in 0..ch {
        let u_row = &picture.u[r * picture.uv_stride..r * picture.uv_stride + cw];
        let v_row = &picture.v[r * picture.uv_stride..r * picture.uv_stride + cw];
        let dst = &mut dst_uv[r * uv_pitch_bytes..r * uv_pitch_bytes + cw * 4];
        for c in 0..cw {
            let u_le = (u16::from(u_row[c]) << 8).to_le_bytes();
            let v_le = (u16::from(v_row[c]) << 8).to_le_bytes();
            dst[c * 4] = u_le[0];
            dst[c * 4 + 1] = u_le[1];
            dst[c * 4 + 2] = v_le[0];
            dst[c * 4 + 3] = v_le[1];
        }
    }
}

/// Unpacks an MSB-aligned 10-bit semi-planar `P010` surface into tightly packed 8-bit `I420`
/// planes by taking the high byte (`sample_u16 >> 8`) of each little-endian `u16` sample.
#[allow(dead_code)]
pub(crate) fn unpack_p010_to_i420(
    src_y: &[u8],
    y_pitch_bytes: usize,
    src_uv: &[u8],
    uv_pitch_bytes: usize,
    width: usize,
    height: usize,
    dst_i420: &mut Vec<u8>,
) {
    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
    dst_i420.resize(width * height + 2 * cw * ch, 0);
    let (y_dst, rest) = dst_i420.split_at_mut(width * height);
    let (u_dst, v_dst) = rest.split_at_mut(cw * ch);

    for r in 0..height {
        let src_row = &src_y[r * y_pitch_bytes..r * y_pitch_bytes + width * 2];
        let dst_row = &mut y_dst[r * width..(r + 1) * width];
        for (c, out) in dst_row.iter_mut().enumerate() {
            let sample = u16::from_le_bytes([src_row[c * 2], src_row[c * 2 + 1]]);
            *out = (sample >> 8) as u8;
        }
    }

    for r in 0..ch {
        let src_row = &src_uv[r * uv_pitch_bytes..r * uv_pitch_bytes + cw * 4];
        let u_row = &mut u_dst[r * cw..(r + 1) * cw];
        let v_row = &mut v_dst[r * cw..(r + 1) * cw];
        for c in 0..cw {
            let u = u16::from_le_bytes([src_row[c * 4], src_row[c * 4 + 1]]);
            let v = u16::from_le_bytes([src_row[c * 4 + 2], src_row[c * 4 + 3]]);
            u_row[c] = (u >> 8) as u8;
            v_row[c] = (v >> 8) as u8;
        }
    }
}

fn probe_one(backend: HwBackend, candidates: &[&'static str]) -> HwProbeResult {
    for &name in candidates {
        // SAFETY: `libloading::Library::new` probes whether the platform shared library can be
        // loaded; the handle is immediately dropped if successful and no symbol is invoked.
        if unsafe { libloading::Library::new(name) }.is_ok() {
            return HwProbeResult {
                backend,
                available: true,
                library: Some(name),
            };
        }
    }
    HwProbeResult {
        backend,
        available: false,
        library: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::I420Buffer;

    #[test]
    fn hevc_profile_metadata_and_fallback_chains() {
        assert_eq!(HevcProfile::default(), HevcProfile::Main);
        assert_eq!(HevcProfile::Main.bit_depth(), 8);
        assert!(!HevcProfile::Main.is_hdr_capable());
        assert_eq!(HevcProfile::Main.chroma_subsampling(), "4:2:0");
        assert_eq!(HevcProfile::Main.general_profile_idc(), 1);
        assert_eq!(HevcProfile::Main.fallback_chain(), &[HevcProfile::Main]);

        assert_eq!(HevcProfile::Main10.bit_depth(), 10);
        assert!(HevcProfile::Main10.is_hdr_capable());
        assert_eq!(HevcProfile::Main10.chroma_subsampling(), "4:2:0");
        assert_eq!(HevcProfile::Main10.general_profile_idc(), 2);
        assert_eq!(
            HevcProfile::Main10.fallback_chain(),
            &[HevcProfile::Main10, HevcProfile::Main]
        );

        assert_eq!(HevcProfile::Main42210.bit_depth(), 10);
        assert!(HevcProfile::Main42210.is_hdr_capable());
        assert_eq!(HevcProfile::Main42210.chroma_subsampling(), "4:2:2");
        assert_eq!(HevcProfile::Main42210.general_profile_idc(), 4);
        assert_eq!(
            HevcProfile::Main42210.fallback_chain(),
            &[
                HevcProfile::Main42210,
                HevcProfile::Main10,
                HevcProfile::Main
            ]
        );

        assert_eq!(HevcProfile::Main444.bit_depth(), 8);
        assert!(!HevcProfile::Main444.is_hdr_capable());
        assert_eq!(HevcProfile::Main444.chroma_subsampling(), "4:4:4");
        assert_eq!(HevcProfile::Main444.general_profile_idc(), 4);
        assert_eq!(
            HevcProfile::Main444.fallback_chain(),
            &[HevcProfile::Main444, HevcProfile::Main]
        );

        assert_eq!(HevcProfile::Main44410.bit_depth(), 10);
        assert!(HevcProfile::Main44410.is_hdr_capable());
        assert_eq!(HevcProfile::Main44410.chroma_subsampling(), "4:4:4");
        assert_eq!(HevcProfile::Main44410.general_profile_idc(), 4);
        assert_eq!(
            HevcProfile::Main44410.fallback_chain(),
            &[
                HevcProfile::Main44410,
                HevcProfile::Main42210,
                HevcProfile::Main10,
                HevcProfile::Main
            ]
        );

        assert_eq!(Av1Profile::default(), Av1Profile::Main);
        assert_eq!(Av1Profile::Main.seq_profile(), 0);
        assert!(!Av1Profile::Main.is_444());
        assert_eq!(Av1Profile::High444.seq_profile(), 1);
        assert!(Av1Profile::High444.is_444());
        assert_eq!(
            Av1Profile::High444.fallback_chain(),
            &[Av1Profile::High444, Av1Profile::Main]
        );
        assert_eq!(Av1Profile::Professional.seq_profile(), 2);
        assert!(Av1Profile::Professional.is_444());
    }

    #[test]
    fn hw_codec_and_encoder_config_builders() {
        assert_eq!(HwCodec::H264.name(), "H.264");
        assert_eq!(HwCodec::Hevc.name(), "HEVC");
        assert_eq!(HwCodec::Av1.name(), "AV1");

        let cs = VideoColorSpace::bt2020_hdr10(None);
        let cfg = HwEncoderConfig::new(HwCodec::Hevc, 1920, 1080, 60, 8_000_000)
            .with_hevc_profile(HevcProfile::Main10)
            .with_av1_profile(Av1Profile::High444)
            .with_color_space(cs);
        assert_eq!(cfg.codec, HwCodec::Hevc);
        assert_eq!(cfg.width, 1920);
        assert_eq!(cfg.height, 1080);
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.bitrate_bps, 8_000_000);
        assert_eq!(cfg.hevc_profile, HevcProfile::Main10);
        assert_eq!(cfg.av1_profile, Av1Profile::High444);
        assert_eq!(cfg.color_space, Some(cs));

        let err = open_hardware_encoder_with_config(HwEncoderConfig::new(
            HwCodec::Hevc,
            0,
            720,
            30,
            1_000_000,
        ));
        assert!(matches!(err, Err(EncodeError::InvalidConfig(_))));
    }

    #[test]
    fn open_hardware_decoder_gracefully_probes_without_panicking() {
        for codec in [HwCodec::H264, HwCodec::Hevc, HwCodec::Av1] {
            let res = open_hardware_decoder(codec);
            if let Ok((_backend, dec)) = res {
                assert!(!dec.implementation_name().is_empty());
            }
        }
    }

    #[test]
    fn p010_pack_unpack_roundtrip_is_exact() {
        let (w, h) = (16u32, 8u32);
        let mut src = I420Buffer::new(w, h);
        for (i, px) in src.data.iter_mut().enumerate() {
            *px = ((i * 19 + 7) & 0xFF) as u8;
        }
        let y_pitch = (w as usize) * 2 + 8; // test non-tight stride
        let uv_pitch = (w as usize) * 2 + 16;
        let mut dst_y = vec![0xAAu8; y_pitch * h as usize];
        let mut dst_uv = vec![0x55u8; uv_pitch * (h as usize / 2)];
        pack_i420_to_p010(&src.view(), &mut dst_y, y_pitch, &mut dst_uv, uv_pitch);

        // Verify MSB alignment of 10-bit P010 samples (low byte is zero, high byte is 8-bit sample).
        assert_eq!(dst_y[0], 0);
        assert_eq!(dst_y[1], src.data[0]);
        assert_eq!(dst_y[2], 0);
        assert_eq!(dst_y[3], src.data[1]);

        let mut unpacked = Vec::new();
        unpack_p010_to_i420(
            &dst_y,
            y_pitch,
            &dst_uv,
            uv_pitch,
            w as usize,
            h as usize,
            &mut unpacked,
        );
        assert_eq!(unpacked, src.data);
    }

    #[test]
    fn hardware_probe_never_panics() {
        let results = probe_hardware_backends();
        let caps = probe_hardware_capabilities();
        assert_eq!(results.len(), caps.len());
        #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
        {
            let vt = results
                .iter()
                .find(|r| r.backend == HwBackend::VideoToolbox)
                .unwrap();
            assert!(vt.available, "VideoToolbox.framework present on macOS");
            let vt_cap = caps
                .iter()
                .find(|c| c.backend == HwBackend::VideoToolbox)
                .unwrap();
            assert!(vt_cap.library_available);
            assert!(vt_cap.supports_encode(HwCodec::H264));
            assert!(vt_cap.supports_encode(HwCodec::Hevc));
            assert!(vt_cap.supports_decode(HwCodec::H264));
            assert!(vt_cap.supports_decode(HwCodec::Hevc));
            assert!(vt_cap.supports_hevc_profile(HevcProfile::Main));
            assert!(vt_cap.supports_hevc_profile(HevcProfile::Main10));
        }
    }

    #[test]
    #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
    fn open_hardware_h264_on_macos() {
        let (backend, _enc) =
            open_hardware_encoder(HwCodec::H264, 320, 240, 30, 500_000).expect("hw enc");
        assert_eq!(backend, HwBackend::VideoToolbox);
        let (dbackend, _dec) = open_hardware_decoder(HwCodec::H264).expect("hw dec");
        assert_eq!(dbackend, HwBackend::VideoToolbox);

        for profile in [
            HevcProfile::Main,
            HevcProfile::Main10,
            HevcProfile::Main42210,
        ] {
            let (b, _hevc_enc) = open_hardware_encoder_with_config(
                HwEncoderConfig::new(HwCodec::Hevc, 320, 240, 30, 800_000)
                    .with_hevc_profile(profile),
            )
            .expect("open VideoToolbox HEVC with profile fallback");
            assert_eq!(b, HwBackend::VideoToolbox);
        }

        // AV1 cleanly returns InvalidConfig / Corrupt on macOS so callers fall back to software.
        assert!(matches!(
            open_hardware_encoder(HwCodec::Av1, 320, 240, 30, 500_000),
            Err(EncodeError::InvalidConfig(_))
        ));
        assert!(matches!(
            open_hardware_decoder(HwCodec::Av1),
            Err(DecodeError::Corrupt(_))
        ));
    }
}
