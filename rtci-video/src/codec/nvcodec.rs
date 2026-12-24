//! NVIDIA NVENC hardware-accelerated H.264 and HEVC encoder (feature `nvcodec`).
//!
//! Loaded dynamically at runtime via `libloading` (`libcuda.so.1` + `libnvidia-encode.so.1` on
//! Linux; `nvcuda.dll` + `nvEncodeAPI64.dll` on Windows) — zero CUDA SDK, zero NVENC headers,
//! and zero C compiler required at build time.
//!
//! Targets NVENC API 11.1 (`P1` ultra-low-latency tuning, CBR, IPPP with zero B-frames,
//! Annex-B output with SPS/PPS repeated on every IDR), which is backwards-compatible across
//! NVIDIA drivers R470 through R575+ and supports HEVC `Main` (8-bit NV12) and `Main10`
//! (10-bit `NV_ENC_BUFFER_FORMAT_YUV420_10BIT` / P010) with automatic graceful fallback.

use super::hw::{HevcProfile, HwCodec};

/// Codec selected for [`NvEncEncoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NvEncCodec {
    /// H.264 / AVC (Annex-B output).
    H264,
    /// H.265 / HEVC (Main or Main10, Annex-B output).
    Hevc,
    /// AV1 (OBU stream; requires NVENC API 12.0+ on RTX 40-series / Ada — cleanly returns
    /// `InvalidConfig` on NVENC 11.1 sessions so callers fall back to software AV1).
    Av1,
}

/// Configuration for [`NvEncEncoder::with_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct NvEncEncoderConfig {
    /// Target codec (`H264`, `Hevc`, or `Av1`).
    pub codec: NvEncCodec,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Expected frame rate in frames per second.
    pub fps: u32,
    /// Target average bitrate in bits per second.
    pub bitrate_bps: u32,
    /// Requested HEVC profile level (ignored for H.264 and AV1).
    ///
    /// On NVENC API 11.1, [`HevcProfile::Main42210`] falls back gracefully to
    /// [`HevcProfile::Main10`] → [`HevcProfile::Main`].
    pub hevc_profile: HevcProfile,
}

impl NvEncEncoderConfig {
    /// Creates an NVENC encoder configuration with default [`HevcProfile::Main`].
    #[must_use]
    pub const fn new(
        codec: NvEncCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Self {
        Self {
            codec,
            width,
            height,
            fps,
            bitrate_bps,
            hevc_profile: HevcProfile::Main,
        }
    }

    /// Sets the requested HEVC profile level (ignored for H.264 and AV1).
    #[must_use]
    pub const fn with_hevc_profile(mut self, profile: HevcProfile) -> Self {
        self.hevc_profile = profile;
        self
    }
}

#[allow(dead_code)]
const HEVC_REPEAT_SPSPPS_MASK: u32 = 0x0000_0080;
#[allow(dead_code)]
const HEVC_CHROMA_FORMAT_IDC_SHIFT: u32 = 9;
#[allow(dead_code)]
const HEVC_CHROMA_FORMAT_IDC_MASK: u32 = 0x0000_0600;
#[allow(dead_code)]
const HEVC_PIXEL_BIT_DEPTH_MINUS8_SHIFT: u32 = 11;
#[allow(dead_code)]
const HEVC_PIXEL_BIT_DEPTH_MINUS8_MASK: u32 = 0x0000_3800;

/// Returns the ordered NVENC API 11.1 HEVC profile fallback chain for `requested`.
///
/// NVENC API 11.1 supports 4:2:0 `Main` (8-bit) and `Main10` (10-bit); 4:2:2 10-bit HEVC
/// requires NVENC API 13.0+ (Blackwell), so `Main42210` degrades cleanly to `Main10` → `Main`.
#[must_use]
#[allow(dead_code)]
pub(crate) const fn nvenc_hevc_fallback_chain(requested: HevcProfile) -> &'static [HevcProfile] {
    match requested {
        HevcProfile::Main => &[HevcProfile::Main],
        HevcProfile::Main10 | HevcProfile::Main42210 => &[HevcProfile::Main10, HevcProfile::Main],
    }
}

/// Computes the `NV_ENC_CONFIG_HEVC` bitfield word (offset 16 in `NV_ENC_CONFIG_HEVC`)
/// with `repeatSPSPPS = 1`, `chromaFormatIDC`, and `pixelBitDepthMinus8` set for `profile`.
#[must_use]
#[allow(dead_code)]
pub(crate) const fn nvenc_hevc_config_word(base_flags: u32, profile: HevcProfile) -> u32 {
    let chroma_idc = match profile {
        HevcProfile::Main | HevcProfile::Main10 => 1u32, // 4:2:0
        HevcProfile::Main42210 => 2u32,                  // 4:2:2
    };
    let bit_depth_minus8 = match profile {
        HevcProfile::Main => 0u32,
        HevcProfile::Main10 | HevcProfile::Main42210 => 2u32,
    };
    let cleared = base_flags & !(HEVC_CHROMA_FORMAT_IDC_MASK | HEVC_PIXEL_BIT_DEPTH_MINUS8_MASK);
    cleared
        | HEVC_REPEAT_SPSPPS_MASK
        | ((chroma_idc << HEVC_CHROMA_FORMAT_IDC_SHIFT) & HEVC_CHROMA_FORMAT_IDC_MASK)
        | ((bit_depth_minus8 << HEVC_PIXEL_BIT_DEPTH_MINUS8_SHIFT)
            & HEVC_PIXEL_BIT_DEPTH_MINUS8_MASK)
}

#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_pointer_width = "64"
))]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;

    use libloading::Library;

    use super::{
        HevcProfile, HwCodec, NvEncCodec, NvEncEncoderConfig, nvenc_hevc_config_word,
        nvenc_hevc_fallback_chain,
    };
    use crate::codec::hw::pack_i420_to_p010;
    use crate::encoder::{EncodeError, EncodedPicture, VideoEncoder};
    use crate::picture::I420;

    // ---- NVENC API 11.1 constants (verified against NVIDIA nvEncodeAPI.h 11.1) ----

    const NVENCAPI_VERSION: u32 = 0x0100_000B; // major 11, minor 1
    const VER_OPEN_SESSION_EX: u32 = 0x7101_000B;
    const VER_PRESET_CONFIG: u32 = 0xF104_000B;
    const VER_CONFIG: u32 = 0xF107_000B;
    const VER_RC_PARAMS: u32 = 0x7101_000B;
    const VER_INIT_PARAMS: u32 = 0xF105_000B;
    const VER_CREATE_IN: u32 = 0x7101_000B;
    const VER_CREATE_BS: u32 = 0x7101_000B;
    const VER_LOCK_IN: u32 = 0x7101_000B;
    const VER_PIC_PARAMS: u32 = 0xF104_000B;
    const VER_LOCK_BS: u32 = 0x7101_000B;
    const VER_RECONFIG: u32 = 0xF101_000B;
    const VER_FN_LIST: u32 = 0x7102_000B;

    const NV_ENC_SUCCESS: u32 = 0;
    const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
    const NV_ENC_BUFFER_FORMAT_NV12: u32 = 1;
    const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x0001_0000;
    const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
    const NV_ENC_PIC_TYPE_I: u32 = 2;
    const NV_ENC_PIC_TYPE_IDR: u32 = 3;
    const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
    const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
    const NV_ENC_PARAMS_RC_CBR: u32 = 0x2;
    const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
    const NV_ENC_MULTI_PASS_DISABLED: u32 = 0;
    const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

    const RC_ZERO_REORDER_DELAY_MASK: u32 = 0x0000_0200;
    const H264_REPEAT_SPSPPS_MASK: u32 = 0x0000_1000;
    const H264_DISABLE_SPSPPS_MASK: u32 = 0x0000_0080;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const NV_ENC_CODEC_H264_GUID: Guid = Guid {
        data1: 0x6bc8_2762,
        data2: 0x4e63,
        data3: 0x4ca4,
        data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
    };
    const NV_ENC_CODEC_HEVC_GUID: Guid = Guid {
        data1: 0x790c_dc88,
        data2: 0x4522,
        data3: 0x4d7b,
        data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
    };
    const NV_ENC_PRESET_P1_GUID: Guid = Guid {
        data1: 0xfc0a_8d3e,
        data2: 0x45f8,
        data3: 0x4cf8,
        data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
    };
    const NV_ENC_H264_PROFILE_CONSTRAINED_HIGH_GUID: Guid = Guid {
        data1: 0xaec1_bd87,
        data2: 0xe85b,
        data3: 0x48f2,
        data4: [0x84, 0xc3, 0x98, 0xbc, 0xa6, 0x28, 0x50, 0x72],
    };
    const NV_ENC_HEVC_PROFILE_MAIN_GUID: Guid = Guid {
        data1: 0xb514_c39a,
        data2: 0xb55b,
        data3: 0x40fa,
        data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
    };
    const NV_ENC_HEVC_PROFILE_MAIN10_GUID: Guid = Guid {
        data1: 0xfa4d_2b6c,
        data2: 0x3a5b,
        data3: 0x411a,
        data4: [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
    };

    /// 8-byte aligned raw ABI buffer for NVENC C structs.
    #[repr(C, align(8))]
    #[derive(Clone)]
    struct AbiBuf<const N: usize>([u8; N]);

    impl<const N: usize> AbiBuf<N> {
        fn zeroed() -> Self {
            Self([0u8; N])
        }
        fn as_mut_ptr(&mut self) -> *mut c_void {
            self.0.as_mut_ptr().cast()
        }
        fn write_u32(&mut self, offset: usize, val: u32) {
            self.0[offset..offset + 4].copy_from_slice(&val.to_ne_bytes());
        }
        fn read_u32(&self, offset: usize) -> u32 {
            u32::from_ne_bytes([
                self.0[offset],
                self.0[offset + 1],
                self.0[offset + 2],
                self.0[offset + 3],
            ])
        }
        fn write_u64(&mut self, offset: usize, val: u64) {
            self.0[offset..offset + 8].copy_from_slice(&val.to_ne_bytes());
        }
        fn write_ptr(&mut self, offset: usize, ptr: *mut c_void) {
            self.write_u64(offset, ptr as usize as u64);
        }
        fn read_ptr(&self, offset: usize) -> *mut c_void {
            let v = u64::from_ne_bytes([
                self.0[offset],
                self.0[offset + 1],
                self.0[offset + 2],
                self.0[offset + 3],
                self.0[offset + 4],
                self.0[offset + 5],
                self.0[offset + 6],
                self.0[offset + 7],
            ]);
            v as usize as *mut c_void
        }
        fn write_guid(&mut self, offset: usize, g: Guid) {
            self.0[offset..offset + 4].copy_from_slice(&g.data1.to_ne_bytes());
            self.0[offset + 4..offset + 6].copy_from_slice(&g.data2.to_ne_bytes());
            self.0[offset + 6..offset + 8].copy_from_slice(&g.data3.to_ne_bytes());
            self.0[offset + 8..offset + 16].copy_from_slice(&g.data4);
        }
    }

    type CuInitFn = unsafe extern "C" fn(u32) -> i32;
    type CuDeviceGetFn = unsafe extern "C" fn(*mut i32, i32) -> i32;
    type CuDevicePrimaryCtxRetainFn = unsafe extern "C" fn(*mut *mut c_void, i32) -> i32;
    type CuDevicePrimaryCtxReleaseFn = unsafe extern "C" fn(i32) -> i32;
    type CuCtxPushCurrentFn = unsafe extern "C" fn(*mut c_void) -> i32;
    type CuCtxPopCurrentFn = unsafe extern "C" fn(*mut *mut c_void) -> i32;

    type NvEncMaxVersionFn = unsafe extern "C" fn(*mut u32) -> u32;
    type NvEncCreateInstanceFn = unsafe extern "C" fn(*mut c_void) -> u32;

    type NvEncOpenSessionExFn = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> u32;
    type NvEncGetPresetConfigExFn =
        unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut c_void) -> u32;
    type NvEncUnaryFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
    type NvEncDestroyFn = unsafe extern "C" fn(*mut c_void) -> u32;

    struct NvApi {
        _cuda_lib: Library,
        _nvenc_lib: Library,
        cu_init: CuInitFn,
        cu_device_get: CuDeviceGetFn,
        cu_primary_retain: CuDevicePrimaryCtxRetainFn,
        cu_primary_release: CuDevicePrimaryCtxReleaseFn,
        cu_ctx_push: CuCtxPushCurrentFn,
        cu_ctx_pop: CuCtxPopCurrentFn,
        open_session_ex: NvEncOpenSessionExFn,
        get_preset_config_ex: NvEncGetPresetConfigExFn,
        initialize: NvEncUnaryFn,
        create_input_buf: NvEncUnaryFn,
        destroy_input_buf: NvEncUnaryFn,
        create_bs_buf: NvEncUnaryFn,
        destroy_bs_buf: NvEncUnaryFn,
        lock_input_buf: NvEncUnaryFn,
        unlock_input_buf: NvEncUnaryFn,
        encode_picture: NvEncUnaryFn,
        lock_bitstream: NvEncUnaryFn,
        unlock_bitstream: NvEncUnaryFn,
        reconfigure: NvEncUnaryFn,
        destroy_encoder: NvEncDestroyFn,
    }

    // SAFETY: `NvApi` holds immutable leaked/static library handles and C function pointers
    // safe to invoke from any thread with an active CUDA context.
    unsafe impl Send for NvApi {}
    // SAFETY: All fields are immutable function pointers and loaded library handles.
    unsafe impl Sync for NvApi {}

    static NV_API: OnceLock<Result<NvApi, String>> = OnceLock::new();

    fn load_api() -> Result<&'static NvApi, String> {
        NV_API
            .get_or_init(|| {
                let cuda_names: &[&str] = if cfg!(target_os = "windows") {
                    &["nvcuda.dll"]
                } else {
                    &["libcuda.so.1", "libcuda.so"]
                };
                let nvenc_names: &[&str] = if cfg!(target_os = "windows") {
                    &["nvEncodeAPI64.dll", "nvEncodeAPI.dll"]
                } else {
                    &["libnvidia-encode.so.1", "libnvidia-encode.so"]
                };

                // SAFETY: Dynamically loads the installed NVIDIA CUDA and NVENC driver
                // libraries via `dlopen`/`LoadLibrary` and resolves documented entry points.
                unsafe {
                    let cuda_lib = cuda_names
                        .iter()
                        .find_map(|n| Library::new(*n).ok())
                        .ok_or_else(|| "NVIDIA CUDA driver library not found".to_string())?;
                    let nvenc_lib = nvenc_names
                        .iter()
                        .find_map(|n| Library::new(*n).ok())
                        .ok_or_else(|| "NVIDIA NVENC library not found".to_string())?;

                    let cu_init: CuInitFn = *cuda_lib
                        .get(b"cuInit\0")
                        .map_err(|e| format!("cuInit: {e}"))?;
                    let cu_device_get: CuDeviceGetFn = *cuda_lib
                        .get(b"cuDeviceGet\0")
                        .map_err(|e| format!("cuDeviceGet: {e}"))?;
                    let cu_primary_retain: CuDevicePrimaryCtxRetainFn = *cuda_lib
                        .get(b"cuDevicePrimaryCtxRetain\0")
                        .map_err(|e| format!("cuDevicePrimaryCtxRetain: {e}"))?;
                    let cu_primary_release: CuDevicePrimaryCtxReleaseFn = *cuda_lib
                        .get(b"cuDevicePrimaryCtxRelease_v2\0")
                        .or_else(|_| cuda_lib.get(b"cuDevicePrimaryCtxRelease\0"))
                        .map_err(|e| format!("cuDevicePrimaryCtxRelease: {e}"))?;
                    let cu_ctx_push: CuCtxPushCurrentFn = *cuda_lib
                        .get(b"cuCtxPushCurrent_v2\0")
                        .or_else(|_| cuda_lib.get(b"cuCtxPushCurrent\0"))
                        .map_err(|e| format!("cuCtxPushCurrent: {e}"))?;
                    let cu_ctx_pop: CuCtxPopCurrentFn = *cuda_lib
                        .get(b"cuCtxPopCurrent_v2\0")
                        .or_else(|_| cuda_lib.get(b"cuCtxPopCurrent\0"))
                        .map_err(|e| format!("cuCtxPopCurrent: {e}"))?;

                    let max_ver_fn: NvEncMaxVersionFn = *nvenc_lib
                        .get(b"NvEncodeAPIGetMaxSupportedVersion\0")
                        .map_err(|e| format!("NvEncodeAPIGetMaxSupportedVersion: {e}"))?;
                    let create_inst_fn: NvEncCreateInstanceFn = *nvenc_lib
                        .get(b"NvEncodeAPICreateInstance\0")
                        .map_err(|e| format!("NvEncodeAPICreateInstance: {e}"))?;

                    let mut max_ver = 0u32;
                    let st = max_ver_fn(&mut max_ver);
                    if st != NV_ENC_SUCCESS {
                        return Err(format!("NvEncodeAPIGetMaxSupportedVersion failed: {st}"));
                    }
                    let major = max_ver >> 4;
                    if major < 11 {
                        return Err(format!("NVENC driver API {major} < 11"));
                    }

                    let mut fn_list = AbiBuf::<2552>::zeroed();
                    fn_list.write_u32(0, VER_FN_LIST);
                    let st = create_inst_fn(fn_list.as_mut_ptr());
                    if st != NV_ENC_SUCCESS {
                        return Err(format!("NvEncodeAPICreateInstance failed: {st}"));
                    }

                    let fn_ptr = |off: usize, name: &str| -> Result<*mut c_void, String> {
                        let p = fn_list.read_ptr(off);
                        if p.is_null() {
                            Err(format!("NVENC missing {name}"))
                        } else {
                            Ok(p)
                        }
                    };

                    Ok(NvApi {
                        _cuda_lib: cuda_lib,
                        _nvenc_lib: nvenc_lib,
                        cu_init,
                        cu_device_get,
                        cu_primary_retain,
                        cu_primary_release,
                        cu_ctx_push,
                        cu_ctx_pop,
                        open_session_ex: std::mem::transmute::<*mut c_void, NvEncOpenSessionExFn>(
                            fn_ptr(240, "nvEncOpenEncodeSessionEx")?,
                        ),
                        get_preset_config_ex: std::mem::transmute::<
                            *mut c_void,
                            NvEncGetPresetConfigExFn,
                        >(fn_ptr(
                            320,
                            "nvEncGetEncodePresetConfigEx",
                        )?),
                        initialize: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            96,
                            "nvEncInitializeEncoder",
                        )?),
                        create_input_buf: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            104,
                            "nvEncCreateInputBuffer",
                        )?),
                        destroy_input_buf: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(
                            fn_ptr(112, "nvEncDestroyInputBuffer")?,
                        ),
                        create_bs_buf: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            120,
                            "nvEncCreateBitstreamBuffer",
                        )?),
                        destroy_bs_buf: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            128,
                            "nvEncDestroyBitstreamBuffer",
                        )?),
                        encode_picture: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            136,
                            "nvEncEncodePicture",
                        )?),
                        lock_bitstream: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            144,
                            "nvEncLockBitstream",
                        )?),
                        unlock_bitstream: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            152,
                            "nvEncUnlockBitstream",
                        )?),
                        lock_input_buf: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            160,
                            "nvEncLockInputBuffer",
                        )?),
                        unlock_input_buf: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            168,
                            "nvEncUnlockInputBuffer",
                        )?),
                        destroy_encoder: std::mem::transmute::<*mut c_void, NvEncDestroyFn>(
                            fn_ptr(224, "nvEncDestroyEncoder")?,
                        ),
                        reconfigure: std::mem::transmute::<*mut c_void, NvEncUnaryFn>(fn_ptr(
                            264,
                            "nvEncReconfigureEncoder",
                        )?),
                    })
                }
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// NVIDIA NVENC hardware video encoder (H.264 / HEVC Main & Main10, ultra-low-latency IPPP).
    pub struct NvEncEncoder {
        api: &'static NvApi,
        codec: NvEncCodec,
        active_hevc_profile: Option<HevcProfile>,
        buffer_format: u32,
        cu_device: i32,
        cu_ctx: *mut c_void,
        encoder: *mut c_void,
        input_buf: *mut c_void,
        bs_buf: *mut c_void,
        encode_cfg: Box<AbiBuf<3584>>,
        init_params: Box<AbiBuf<1808>>,
        width: u32,
        height: u32,
        fps: u32,
        frames_in: u64,
    }

    // SAFETY: `NvEncEncoder` owns its NVENC session handle and CUDA primary-context reference
    // exclusively and pushes/pops its CUDA context on every call.
    unsafe impl Send for NvEncEncoder {}

    impl NvEncEncoder {
        /// Creates an NVIDIA NVENC ultra-low-latency hardware encoder (`P1` preset, CBR,
        /// zero B-frames, Annex-B output).
        ///
        /// # Errors
        ///
        /// [`EncodeError::InvalidConfig`] when no NVIDIA CUDA/NVENC GPU is present or the
        /// driver rejects the configuration.
        pub fn new(
            codec: NvEncCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
        ) -> Result<Self, EncodeError> {
            Self::with_config(NvEncEncoderConfig::new(
                codec,
                width,
                height,
                fps,
                bitrate_bps,
            ))
        }

        /// Creates an NVIDIA NVENC hardware encoder from a full [`NvEncEncoderConfig`],
        /// supporting [`HevcProfile::Main`] and [`HevcProfile::Main10`] with graceful fallback
        /// when the GPU or driver lacks 10-bit HEVC support.
        ///
        /// # Errors
        ///
        /// [`EncodeError::InvalidConfig`] when no NVIDIA CUDA/NVENC GPU is present, `Av1` is
        /// requested on an NVENC 11.1 session, or the driver rejects the configuration.
        pub fn with_config(cfg: NvEncEncoderConfig) -> Result<Self, EncodeError> {
            if cfg.width == 0 || cfg.height == 0 {
                return Err(EncodeError::InvalidConfig("zero dimensions".into()));
            }
            if cfg.codec == NvEncCodec::Av1 {
                return Err(EncodeError::InvalidConfig(
                    "NVENC AV1 encoding requires NVENC API 12.0+ (RTX 40-series / Ada); fall back to software AV1".into(),
                ));
            }
            let api = load_api().map_err(EncodeError::InvalidConfig)?;
            let fps = cfg.fps.max(1);
            let bitrate = cfg.bitrate_bps.max(100_000);

            // SAFETY: Initializes CUDA device 0 primary context, opens an NVENC 11.1 session,
            // queries the P1 ultra-low-latency preset, allocates NV12/P010 input + bitstream buffers.
            unsafe {
                let rc = (api.cu_init)(0);
                if rc != 0 {
                    return Err(EncodeError::InvalidConfig(format!("cuInit failed: {rc}")));
                }
                let mut cu_device = 0i32;
                let rc = (api.cu_device_get)(&mut cu_device, 0);
                if rc != 0 {
                    return Err(EncodeError::InvalidConfig(format!(
                        "cuDeviceGet(0) failed: {rc}"
                    )));
                }
                let mut cu_ctx: *mut c_void = null_mut();
                let rc = (api.cu_primary_retain)(&mut cu_ctx, cu_device);
                if rc != 0 || cu_ctx.is_null() {
                    return Err(EncodeError::InvalidConfig(format!(
                        "cuDevicePrimaryCtxRetain failed: {rc}"
                    )));
                }

                let _ = (api.cu_ctx_push)(cu_ctx);
                let result = match cfg.codec {
                    NvEncCodec::H264 => Self::init_with_ctx(
                        api, cfg.codec, None, cu_device, cu_ctx, cfg.width, cfg.height, fps,
                        bitrate,
                    ),
                    NvEncCodec::Hevc => {
                        let mut last_err =
                            EncodeError::InvalidConfig("NVENC HEVC initialization failed".into());
                        let mut ok_enc = None;
                        for &profile in nvenc_hevc_fallback_chain(cfg.hevc_profile) {
                            match Self::init_with_ctx(
                                api,
                                cfg.codec,
                                Some(profile),
                                cu_device,
                                cu_ctx,
                                cfg.width,
                                cfg.height,
                                fps,
                                bitrate,
                            ) {
                                Ok(enc) => {
                                    ok_enc = Some(enc);
                                    break;
                                }
                                Err(e) => last_err = e,
                            }
                        }
                        ok_enc.ok_or(last_err)
                    }
                    NvEncCodec::Av1 => Err(EncodeError::InvalidConfig(
                        "NVENC AV1 encoding requires NVENC API 12.0+; fall back to software AV1"
                            .into(),
                    )),
                };
                let mut popped: *mut c_void = null_mut();
                let _ = (api.cu_ctx_pop)(&mut popped);

                if result.is_err() {
                    let _ = (api.cu_primary_release)(cu_device);
                }
                result
            }
        }

        /// Active HEVC profile accepted by the NVIDIA driver (or `None` for non-HEVC sessions).
        #[must_use]
        pub fn active_hevc_profile(&self) -> Option<HevcProfile> {
            self.active_hevc_profile
        }

        /// # Safety
        /// Caller must have pushed `cu_ctx` onto the current thread's CUDA context stack.
        #[allow(clippy::too_many_arguments)]
        unsafe fn init_with_ctx(
            api: &'static NvApi,
            codec: NvEncCodec,
            hevc_profile: Option<HevcProfile>,
            cu_device: i32,
            cu_ctx: *mut c_void,
            width: u32,
            height: u32,
            fps: u32,
            bitrate: u32,
        ) -> Result<Self, EncodeError> {
            let mut open = AbiBuf::<1552>::zeroed();
            open.write_u32(0, VER_OPEN_SESSION_EX);
            open.write_u32(4, NV_ENC_DEVICE_TYPE_CUDA);
            open.write_ptr(8, cu_ctx);
            open.write_u32(24, NVENCAPI_VERSION);

            let mut encoder: *mut c_void = null_mut();
            // SAFETY: `open` matches `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS` 11.1 layout.
            let st = unsafe { (api.open_session_ex)(open.as_mut_ptr(), &mut encoder) };
            if st != NV_ENC_SUCCESS || encoder.is_null() {
                return Err(EncodeError::InvalidConfig(format!(
                    "nvEncOpenEncodeSessionEx failed: {st}"
                )));
            }

            let codec_guid = match codec {
                NvEncCodec::H264 => NV_ENC_CODEC_H264_GUID,
                NvEncCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
                NvEncCodec::Av1 => {
                    // SAFETY: Tears down opened session before returning error.
                    unsafe {
                        let _ = (api.destroy_encoder)(encoder);
                    }
                    return Err(EncodeError::InvalidConfig(
                        "NVENC AV1 requires API 12.0+".into(),
                    ));
                }
            };
            let active_hevc = match codec {
                NvEncCodec::Hevc => Some(hevc_profile.unwrap_or(HevcProfile::Main)),
                NvEncCodec::H264 | NvEncCodec::Av1 => None,
            };
            let (profile_guid, buffer_format) = match (codec, active_hevc) {
                (NvEncCodec::H264, _) => (
                    NV_ENC_H264_PROFILE_CONSTRAINED_HIGH_GUID,
                    NV_ENC_BUFFER_FORMAT_NV12,
                ),
                (NvEncCodec::Hevc, Some(HevcProfile::Main10)) => (
                    NV_ENC_HEVC_PROFILE_MAIN10_GUID,
                    NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
                ),
                (NvEncCodec::Hevc, _) => (NV_ENC_HEVC_PROFILE_MAIN_GUID, NV_ENC_BUFFER_FORMAT_NV12),
                (NvEncCodec::Av1, _) => unreachable!(),
            };

            let mut preset_cfg = Box::new(AbiBuf::<5128>::zeroed());
            preset_cfg.write_u32(0, VER_PRESET_CONFIG);
            preset_cfg.write_u32(8, VER_CONFIG);
            // SAFETY: `preset_cfg` matches `NV_ENC_PRESET_CONFIG` 11.1 layout (5128 bytes).
            let st = unsafe {
                (api.get_preset_config_ex)(
                    encoder,
                    codec_guid,
                    NV_ENC_PRESET_P1_GUID,
                    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    preset_cfg.as_mut_ptr(),
                )
            };
            if st != NV_ENC_SUCCESS {
                // SAFETY: Tears down opened session before returning error.
                unsafe {
                    let _ = (api.destroy_encoder)(encoder);
                }
                return Err(EncodeError::InvalidConfig(format!(
                    "nvEncGetEncodePresetConfigEx failed: {st}"
                )));
            }

            let mut encode_cfg = Box::new(AbiBuf::<3584>::zeroed());
            encode_cfg.0.copy_from_slice(&preset_cfg.0[8..8 + 3584]);
            encode_cfg.write_u32(0, VER_CONFIG);
            encode_cfg.write_guid(4, profile_guid);
            encode_cfg.write_u32(20, NVENC_INFINITE_GOPLENGTH);
            encode_cfg.write_u32(24, 1); // frameIntervalP = 1 (IPPP, zero B-frames)

            // rcParams sits at offset 40 in NV_ENC_CONFIG.
            encode_cfg.write_u32(40, VER_RC_PARAMS);
            encode_cfg.write_u32(40 + 4, NV_ENC_PARAMS_RC_CBR);
            encode_cfg.write_u32(40 + 20, bitrate);
            encode_cfg.write_u32(40 + 24, bitrate);
            encode_cfg.write_u32(40 + 28, bitrate / fps.max(1) * 2); // tight 2-frame VBV
            encode_cfg.write_u32(40 + 32, bitrate / fps.max(1));
            let rc_flags = encode_cfg.read_u32(40 + 36) | RC_ZERO_REORDER_DELAY_MASK;
            encode_cfg.write_u32(40 + 36, rc_flags);
            encode_cfg.write_u32(40 + 100, NV_ENC_MULTI_PASS_DISABLED);

            // encodeCodecConfig union sits at offset 168.
            match codec {
                NvEncCodec::H264 => {
                    let f = (encode_cfg.read_u32(168) | H264_REPEAT_SPSPPS_MASK)
                        & !H264_DISABLE_SPSPPS_MASK;
                    encode_cfg.write_u32(168, f);
                    encode_cfg.write_u32(168 + 8, NVENC_INFINITE_GOPLENGTH);
                }
                NvEncCodec::Hevc => {
                    let profile = active_hevc.unwrap_or(HevcProfile::Main);
                    let f = nvenc_hevc_config_word(encode_cfg.read_u32(168 + 16), profile);
                    encode_cfg.write_u32(168 + 16, f);
                    encode_cfg.write_u32(168 + 20, NVENC_INFINITE_GOPLENGTH);
                }
                NvEncCodec::Av1 => {}
            }

            let mut init_params = Box::new(AbiBuf::<1808>::zeroed());
            init_params.write_u32(0, VER_INIT_PARAMS);
            init_params.write_guid(4, codec_guid);
            init_params.write_guid(20, NV_ENC_PRESET_P1_GUID);
            init_params.write_u32(36, width);
            init_params.write_u32(40, height);
            init_params.write_u32(44, width);
            init_params.write_u32(48, height);
            init_params.write_u32(52, fps);
            init_params.write_u32(56, 1);
            init_params.write_u32(64, 1); // enablePTD = 1
            init_params.write_ptr(88, encode_cfg.as_mut_ptr());
            init_params.write_u32(96, width);
            init_params.write_u32(100, height);
            init_params.write_u32(136, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);

            // SAFETY: `init_params` matches `NV_ENC_INITIALIZE_PARAMS` 11.1 layout and
            // `encode_cfg` remains pinned in its Box for the lifetime of the call.
            let st = unsafe { (api.initialize)(encoder, init_params.as_mut_ptr()) };
            if st != NV_ENC_SUCCESS {
                // SAFETY: Tears down opened session before returning error.
                unsafe {
                    let _ = (api.destroy_encoder)(encoder);
                }
                return Err(EncodeError::InvalidConfig(format!(
                    "nvEncInitializeEncoder failed: {st}"
                )));
            }

            let mut create_in = AbiBuf::<776>::zeroed();
            create_in.write_u32(0, VER_CREATE_IN);
            create_in.write_u32(4, width);
            create_in.write_u32(8, height);
            create_in.write_u32(16, buffer_format);
            // SAFETY: `create_in` matches `NV_ENC_CREATE_INPUT_BUFFER` 11.1 layout.
            let st = unsafe { (api.create_input_buf)(encoder, create_in.as_mut_ptr()) };
            let input_buf = create_in.read_ptr(24);
            if st != NV_ENC_SUCCESS || input_buf.is_null() {
                // SAFETY: Tears down opened session before returning error.
                unsafe {
                    let _ = (api.destroy_encoder)(encoder);
                }
                return Err(EncodeError::InvalidConfig(format!(
                    "nvEncCreateInputBuffer failed: {st}"
                )));
            }

            let mut create_bs = AbiBuf::<776>::zeroed();
            create_bs.write_u32(0, VER_CREATE_BS);
            // SAFETY: `create_bs` matches `NV_ENC_CREATE_BITSTREAM_BUFFER` 11.1 layout.
            let st = unsafe { (api.create_bs_buf)(encoder, create_bs.as_mut_ptr()) };
            let bs_buf = create_bs.read_ptr(16);
            if st != NV_ENC_SUCCESS || bs_buf.is_null() {
                // SAFETY: Frees allocated input buffer and encoder session.
                unsafe {
                    let _ = (api.destroy_input_buf)(encoder, input_buf);
                    let _ = (api.destroy_encoder)(encoder);
                }
                return Err(EncodeError::InvalidConfig(format!(
                    "nvEncCreateBitstreamBuffer failed: {st}"
                )));
            }

            Ok(Self {
                api,
                codec,
                active_hevc_profile: active_hevc,
                buffer_format,
                cu_device,
                cu_ctx,
                encoder,
                input_buf,
                bs_buf,
                encode_cfg,
                init_params,
                width,
                height,
                fps,
                frames_in: 0,
            })
        }
    }

    impl VideoEncoder for NvEncEncoder {
        fn encode(
            &mut self,
            picture: &I420<'_>,
            keyframe: bool,
        ) -> Result<Option<EncodedPicture>, EncodeError> {
            if picture.width != self.width || picture.height != self.height || !picture.is_valid() {
                return Err(EncodeError::InvalidPicture("dimension mismatch".into()));
            }
            let source_index = self.frames_in;
            self.frames_in += 1;

            // SAFETY: Pushes the session's CUDA context, locks the NVENC NV12 input surface,
            // writes I420 -> NV12, encodes synchronously, reads the Annex-B bitstream, and pops
            // the CUDA context on every exit path.
            unsafe {
                let _ = (self.api.cu_ctx_push)(self.cu_ctx);
                let res = (|| -> Result<Option<EncodedPicture>, EncodeError> {
                    let mut lock_in = AbiBuf::<1544>::zeroed();
                    lock_in.write_u32(0, VER_LOCK_IN);
                    lock_in.write_ptr(8, self.input_buf);
                    let st = (self.api.lock_input_buf)(self.encoder, lock_in.as_mut_ptr());
                    if st != NV_ENC_SUCCESS {
                        return Err(EncodeError::Failed(format!(
                            "nvEncLockInputBuffer failed: {st}"
                        )));
                    }

                    let dst_ptr = lock_in.read_ptr(16).cast::<u8>();
                    let min_pitch = if self.buffer_format == NV_ENC_BUFFER_FORMAT_YUV420_10BIT {
                        (self.width as usize) * 2
                    } else {
                        self.width as usize
                    };
                    let pitch = (lock_in.read_u32(24) as usize).max(min_pitch);
                    let w = self.width as usize;
                    let h = self.height as usize;
                    let cw = picture.chroma_width() as usize;
                    let ch = picture.chroma_height() as usize;
                    if !dst_ptr.is_null() {
                        let dst_y = std::slice::from_raw_parts_mut(dst_ptr, pitch * h);
                        let dst_uv =
                            std::slice::from_raw_parts_mut(dst_ptr.add(pitch * h), pitch * ch);
                        if self.buffer_format == NV_ENC_BUFFER_FORMAT_YUV420_10BIT {
                            pack_i420_to_p010(picture, dst_y, pitch, dst_uv, pitch);
                        } else {
                            for r in 0..h {
                                dst_y[r * pitch..r * pitch + w].copy_from_slice(
                                    &picture.y[r * picture.y_stride..r * picture.y_stride + w],
                                );
                            }
                            for r in 0..ch {
                                let u_row =
                                    &picture.u[r * picture.uv_stride..r * picture.uv_stride + cw];
                                let v_row =
                                    &picture.v[r * picture.uv_stride..r * picture.uv_stride + cw];
                                let row = &mut dst_uv[r * pitch..r * pitch + cw * 2];
                                for c in 0..cw {
                                    row[c * 2] = u_row[c];
                                    row[c * 2 + 1] = v_row[c];
                                }
                            }
                        }
                    }
                    let _ = (self.api.unlock_input_buf)(self.encoder, self.input_buf);

                    let mut pic = AbiBuf::<3344>::zeroed();
                    pic.write_u32(0, VER_PIC_PARAMS);
                    pic.write_u32(4, self.width);
                    pic.write_u32(8, self.height);
                    pic.write_u32(12, pitch as u32);
                    let flags = if keyframe || source_index == 0 {
                        NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
                    } else {
                        0
                    };
                    pic.write_u32(16, flags);
                    pic.write_u32(20, source_index as u32);
                    pic.write_u64(24, source_index);
                    pic.write_u64(32, 1);
                    pic.write_ptr(40, self.input_buf);
                    pic.write_ptr(48, self.bs_buf);
                    pic.write_u32(64, self.buffer_format);
                    pic.write_u32(68, NV_ENC_PIC_STRUCT_FRAME);
                    let st = (self.api.encode_picture)(self.encoder, pic.as_mut_ptr());
                    if st != NV_ENC_SUCCESS {
                        return Err(EncodeError::Failed(format!(
                            "nvEncEncodePicture failed: {st}"
                        )));
                    }

                    let mut lock_bs = AbiBuf::<1544>::zeroed();
                    lock_bs.write_u32(0, VER_LOCK_BS);
                    lock_bs.write_ptr(8, self.bs_buf);
                    let st = (self.api.lock_bitstream)(self.encoder, lock_bs.as_mut_ptr());
                    if st != NV_ENC_SUCCESS {
                        return Err(EncodeError::Failed(format!(
                            "nvEncLockBitstream failed: {st}"
                        )));
                    }
                    let bs_len = lock_bs.read_u32(36) as usize;
                    let bs_ptr = lock_bs.read_ptr(56).cast::<u8>();
                    let pic_type = lock_bs.read_u32(64);
                    let data = if !bs_ptr.is_null() && bs_len > 0 {
                        std::slice::from_raw_parts(bs_ptr, bs_len).to_vec()
                    } else {
                        Vec::new()
                    };
                    let _ = (self.api.unlock_bitstream)(self.encoder, self.bs_buf);

                    if data.is_empty() {
                        return Ok(None);
                    }
                    Ok(Some(EncodedPicture {
                        data,
                        keyframe: pic_type == NV_ENC_PIC_TYPE_IDR
                            || pic_type == NV_ENC_PIC_TYPE_I
                            || source_index == 0,
                        temporal_id: 0,
                        qp: None,
                        source_index,
                    }))
                })();
                let mut popped: *mut c_void = null_mut();
                let _ = (self.api.cu_ctx_pop)(&mut popped);
                res
            }
        }

        fn set_bitrate(&mut self, bitrate_bps: u32) {
            let bitrate = bitrate_bps.max(100_000);
            self.encode_cfg.write_u32(40 + 20, bitrate);
            self.encode_cfg.write_u32(40 + 24, bitrate);
            self.encode_cfg
                .write_u32(40 + 28, bitrate / self.fps.max(1) * 2);
            self.encode_cfg
                .write_u32(40 + 32, bitrate / self.fps.max(1));
            self.init_params.write_ptr(88, self.encode_cfg.as_mut_ptr());

            let mut reconf = AbiBuf::<1824>::zeroed();
            reconf.write_u32(0, VER_RECONFIG);
            reconf.0[8..8 + 1808].copy_from_slice(&self.init_params.0);

            // SAFETY: Reconfigures bitrate live on the active NVENC session under its CUDA context.
            unsafe {
                let _ = (self.api.cu_ctx_push)(self.cu_ctx);
                let _ = (self.api.reconfigure)(self.encoder, reconf.as_mut_ptr());
                let mut popped: *mut c_void = null_mut();
                let _ = (self.api.cu_ctx_pop)(&mut popped);
            }
        }

        fn implementation_name(&self) -> &str {
            match (self.codec, self.active_hevc_profile) {
                (NvEncCodec::H264, _) => "NVENC H.264 (HW)",
                (NvEncCodec::Hevc, Some(HevcProfile::Main10)) => "NVENC HEVC Main10 (HW)",
                (NvEncCodec::Hevc, _) => "NVENC HEVC (HW)",
                (NvEncCodec::Av1, _) => "NVENC AV1 (HW)",
            }
        }
    }

    pub(crate) fn probe_capabilities() -> (Vec<HwCodec>, Vec<HwCodec>, Vec<HevcProfile>) {
        if load_api().is_ok() {
            (
                vec![HwCodec::H264, HwCodec::Hevc],
                Vec::new(),
                vec![HevcProfile::Main, HevcProfile::Main10],
            )
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        }
    }

    impl Drop for NvEncEncoder {
        fn drop(&mut self) {
            // SAFETY: Releases NVENC buffers, destroys encoder session, pops context, and
            // releases the CUDA primary context retain count.
            unsafe {
                let _ = (self.api.cu_ctx_push)(self.cu_ctx);
                if !self.bs_buf.is_null() {
                    let _ = (self.api.destroy_bs_buf)(self.encoder, self.bs_buf);
                }
                if !self.input_buf.is_null() {
                    let _ = (self.api.destroy_input_buf)(self.encoder, self.input_buf);
                }
                if !self.encoder.is_null() {
                    let _ = (self.api.destroy_encoder)(self.encoder);
                }
                let mut popped: *mut c_void = null_mut();
                let _ = (self.api.cu_ctx_pop)(&mut popped);
                let _ = (self.api.cu_primary_release)(self.cu_device);
                let _ = null::<u8>();
            }
        }
    }
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "windows"),
    target_pointer_width = "64"
)))]
mod stub {
    use super::{HevcProfile, HwCodec, NvEncCodec, NvEncEncoderConfig};
    use crate::encoder::{EncodeError, EncodedPicture, VideoEncoder};
    use crate::picture::I420;

    /// NVIDIA NVENC encoder stub on unsupported targets (e.g. macOS or 32-bit).
    pub struct NvEncEncoder {
        _private: (),
    }

    impl NvEncEncoder {
        /// Unavailable on this target platform.
        ///
        /// # Errors
        ///
        /// Always returns [`EncodeError::InvalidConfig`].
        pub fn new(
            codec: NvEncCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
        ) -> Result<Self, EncodeError> {
            Self::with_config(NvEncEncoderConfig::new(
                codec,
                width,
                height,
                fps,
                bitrate_bps,
            ))
        }

        /// Unavailable on this target platform.
        ///
        /// # Errors
        ///
        /// Always returns [`EncodeError::InvalidConfig`].
        pub fn with_config(_cfg: NvEncEncoderConfig) -> Result<Self, EncodeError> {
            Err(EncodeError::InvalidConfig(
                "NVIDIA NVENC is only available on 64-bit Linux and Windows".into(),
            ))
        }

        /// Always `None` on unsupported targets.
        #[must_use]
        pub fn active_hevc_profile(&self) -> Option<HevcProfile> {
            None
        }
    }

    impl VideoEncoder for NvEncEncoder {
        fn encode(
            &mut self,
            _picture: &I420<'_>,
            _keyframe: bool,
        ) -> Result<Option<EncodedPicture>, EncodeError> {
            Err(EncodeError::Failed("NVENC unavailable".into()))
        }

        fn set_bitrate(&mut self, _bitrate_bps: u32) {}

        fn implementation_name(&self) -> &str {
            "NVENC (unavailable)"
        }
    }

    pub(crate) fn probe_capabilities() -> (Vec<HwCodec>, Vec<HwCodec>, Vec<HevcProfile>) {
        (Vec::new(), Vec::new(), Vec::new())
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_pointer_width = "64"
))]
pub use imp::NvEncEncoder;
#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_pointer_width = "64"
))]
pub(crate) use imp::probe_capabilities;
#[cfg(not(all(
    any(target_os = "linux", target_os = "windows"),
    target_pointer_width = "64"
)))]
pub use stub::NvEncEncoder;
#[cfg(not(all(
    any(target_os = "linux", target_os = "windows"),
    target_pointer_width = "64"
)))]
pub(crate) use stub::probe_capabilities;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvenc_config_and_hevc_bitfield_layout() {
        let cfg = NvEncEncoderConfig::new(NvEncCodec::Hevc, 1920, 1080, 60, 6_000_000)
            .with_hevc_profile(HevcProfile::Main10);
        assert_eq!(cfg.codec, NvEncCodec::Hevc);
        assert_eq!(cfg.hevc_profile, HevcProfile::Main10);

        assert_eq!(
            nvenc_hevc_fallback_chain(HevcProfile::Main),
            &[HevcProfile::Main]
        );
        assert_eq!(
            nvenc_hevc_fallback_chain(HevcProfile::Main10),
            &[HevcProfile::Main10, HevcProfile::Main]
        );
        assert_eq!(
            nvenc_hevc_fallback_chain(HevcProfile::Main42210),
            &[HevcProfile::Main10, HevcProfile::Main]
        );

        let main_word = nvenc_hevc_config_word(0, HevcProfile::Main);
        assert_ne!(main_word & HEVC_REPEAT_SPSPPS_MASK, 0);
        assert_eq!(
            (main_word & HEVC_CHROMA_FORMAT_IDC_MASK) >> HEVC_CHROMA_FORMAT_IDC_SHIFT,
            1
        );
        assert_eq!(
            (main_word & HEVC_PIXEL_BIT_DEPTH_MINUS8_MASK) >> HEVC_PIXEL_BIT_DEPTH_MINUS8_SHIFT,
            0
        );

        let main10_word = nvenc_hevc_config_word(main_word, HevcProfile::Main10);
        assert_ne!(main10_word & HEVC_REPEAT_SPSPPS_MASK, 0);
        assert_eq!(
            (main10_word & HEVC_CHROMA_FORMAT_IDC_MASK) >> HEVC_CHROMA_FORMAT_IDC_SHIFT,
            1
        );
        assert_eq!(
            (main10_word & HEVC_PIXEL_BIT_DEPTH_MINUS8_MASK) >> HEVC_PIXEL_BIT_DEPTH_MINUS8_SHIFT,
            2
        );
    }

    #[test]
    fn nvenc_av1_cleanly_returns_invalid_config() {
        let res = NvEncEncoder::new(NvEncCodec::Av1, 640, 360, 30, 1_000_000);
        assert!(matches!(
            res,
            Err(crate::encoder::EncodeError::InvalidConfig(_))
        ));
    }
}
