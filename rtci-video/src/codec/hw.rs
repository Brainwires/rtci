//! Runtime-probed hardware video codec backends (opt-in features `videotoolbox`, `vaapi`,
//! `nvcodec`, `mediafoundation`).
//!
//! Every hardware backend probes and loads its OS / driver shared library at runtime via
//! `libloading` (`dlopen` / `LoadLibrary`) so building with `--all-features` requires zero
//! proprietary SDK headers, zero C compiler, and preserves MSRV `1.89` across Linux, macOS,
//! and Windows.

/// Hardware video acceleration backend supported by `rtci-video`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    #[test]
    fn hardware_probe_never_panics() {
        let results = probe_hardware_backends();
        #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
        {
            let vt = results
                .iter()
                .find(|r| r.backend == HwBackend::VideoToolbox)
                .unwrap();
            assert!(vt.available, "VideoToolbox.framework present on macOS");
        }
        let _ = results;
    }
}
