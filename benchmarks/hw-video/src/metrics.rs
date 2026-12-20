//! Objective luma quality metrics (Y-PSNR and 8×8 windowed Y-SSIM), summary percentiles,
//! and process CPU/RSS measurement helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rtci_video::picture::I420;
use serde::Serialize;

/// Summary percentiles computed from a non-empty list of samples.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct SummaryStats {
    pub samples: usize,
    pub min: f64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl SummaryStats {
    pub fn from_values(mut values: Vec<f64>) -> Self {
        if values.is_empty() {
            return Self {
                samples: 0,
                min: 0.0,
                mean: 0.0,
                p50: 0.0,
                p95: 0.0,
                p99: 0.0,
                max: 0.0,
            };
        }
        values.sort_by(f64::total_cmp);
        let n = values.len();
        let sum: f64 = values.iter().sum();
        let pct = |p: f64| -> f64 {
            let idx = ((n - 1) as f64 * p).round() as usize;
            values[idx.min(n - 1)]
        };
        Self {
            samples: n,
            min: values[0],
            mean: sum / n as f64,
            p50: pct(0.50),
            p95: pct(0.95),
            p99: pct(0.99),
            max: values[n - 1],
        }
    }
}

/// Exact luma-plane (Y) Peak Signal-to-Noise Ratio in dB.
///
/// Returns `100.0` dB for identical luma planes and `None` when dimensions differ or are empty.
pub fn y_psnr(src: &I420<'_>, dec: &I420<'_>) -> Option<f64> {
    if src.width != dec.width || src.height != dec.height || src.width == 0 || src.height == 0 {
        return None;
    }
    let w = src.width as usize;
    let h = src.height as usize;
    let mut sse: u64 = 0;
    for row in 0..h {
        let a = &src.y[row * src.y_stride..row * src.y_stride + w];
        let b = &dec.y[row * dec.y_stride..row * dec.y_stride + w];
        for (&pa, &pb) in a.iter().zip(b.iter()) {
            let d = i32::from(pa) - i32::from(pb);
            sse += (d * d) as u64;
        }
    }
    if sse == 0 {
        return Some(100.0);
    }
    let mse = sse as f64 / (w as f64 * h as f64);
    Some(10.0 * ((255.0 * 255.0) / mse).log10())
}

/// Exact 8×8 windowed luma-plane (Y) Structural Similarity Index (Wang et al., 2004).
///
/// Evaluates non-overlapping 8×8 windows across the Y plane using standard 8-bit stability
/// constants `C1 = (0.01 * 255)^2 = 6.5025` and `C2 = (0.03 * 255)^2 = 58.5225`, returning
/// the mean SSIM in `[0.0, 1.0]` (`1.0` for identical pictures).
pub fn y_ssim(src: &I420<'_>, dec: &I420<'_>) -> Option<f64> {
    if src.width != dec.width || src.height != dec.height {
        return None;
    }
    let w = src.width as usize;
    let h = src.height as usize;
    let blocks_x = w / 8;
    let blocks_y = h / 8;
    if blocks_x == 0 || blocks_y == 0 {
        return None;
    }

    const C1: f64 = 6.5025; // (0.01 * 255)^2
    const C2: f64 = 58.5225; // (0.03 * 255)^2
    const N: f64 = 64.0;
    const N_MINUS_1: f64 = 63.0;

    let mut ssim_sum = 0.0f64;
    let mut blocks = 0usize;

    for by in 0..blocks_y {
        let y0 = by * 8;
        for bx in 0..blocks_x {
            let x0 = bx * 8;
            let mut sum_x: u64 = 0;
            let mut sum_y: u64 = 0;
            let mut sum_xx: u64 = 0;
            let mut sum_yy: u64 = 0;
            let mut sum_xy: u64 = 0;

            for dy in 0..8 {
                let ra = &src.y[(y0 + dy) * src.y_stride + x0..(y0 + dy) * src.y_stride + x0 + 8];
                let rb = &dec.y[(y0 + dy) * dec.y_stride + x0..(y0 + dy) * dec.y_stride + x0 + 8];
                for dx in 0..8 {
                    let vx = u64::from(ra[dx]);
                    let vy = u64::from(rb[dx]);
                    sum_x += vx;
                    sum_y += vy;
                    sum_xx += vx * vx;
                    sum_yy += vy * vy;
                    sum_xy += vx * vy;
                }
            }

            let sx = sum_x as f64;
            let sy = sum_y as f64;
            let mu_x = sx / N;
            let mu_y = sy / N;

            // Unbiased sample variance / covariance over the 8x8 window:
            // (sum(x^2) - (sum x)^2 / N) / (N - 1)
            let var_x = ((sum_xx as f64) - (sx * sx) / N).max(0.0) / N_MINUS_1;
            let var_y = ((sum_yy as f64) - (sy * sy) / N).max(0.0) / N_MINUS_1;
            let cov_xy = ((sum_xy as f64) - (sx * sy) / N) / N_MINUS_1;

            let num = (2.0 * mu_x * mu_y + C1) * (2.0 * cov_xy + C2);
            let den = (mu_x * mu_x + mu_y * mu_y + C1) * (var_x + var_y + C2);
            ssim_sum += num / den;
            blocks += 1;
        }
    }

    Some((ssim_sum / blocks as f64).clamp(0.0, 1.0))
}

/// Process CPU time (user + system) and peak RSS (bytes).
#[derive(Debug, Clone, Copy)]
pub struct ProcUsage {
    pub cpu: Duration,
    pub max_rss_bytes: u64,
}

#[cfg(unix)]
pub fn process_usage() -> ProcUsage {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `ru` is a valid writable `libc::rusage` pointer passed to `getrusage(RUSAGE_SELF)`.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()) };
    if rc != 0 {
        return ProcUsage {
            cpu: Duration::ZERO,
            max_rss_bytes: 0,
        };
    }
    // SAFETY: `getrusage` succeeded and initialized `ru`.
    let ru = unsafe { ru.assume_init() };
    let user_us = (ru.ru_utime.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(ru.ru_utime.tv_usec as u64);
    let sys_us = (ru.ru_stime.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(ru.ru_stime.tv_usec as u64);
    // macOS reports ru_maxrss in bytes; Linux reports KiB.
    #[cfg(target_os = "macos")]
    let max_rss_bytes = ru.ru_maxrss as u64;
    #[cfg(not(target_os = "macos"))]
    let max_rss_bytes = (ru.ru_maxrss as u64).saturating_mul(1024);

    ProcUsage {
        cpu: Duration::from_micros(user_us.saturating_add(sys_us)),
        max_rss_bytes,
    }
}

#[cfg(not(unix))]
pub fn process_usage() -> ProcUsage {
    ProcUsage {
        cpu: Duration::ZERO,
        max_rss_bytes: 0,
    }
}

/// One instantaneous GPU / hardware-video engine utilization sample.
#[derive(Debug, Clone, Copy, Default)]
pub struct GpuSample {
    /// Overall GPU / accelerator utilization (0–100%).
    pub gpu_util_pct: Option<f64>,
    /// Dedicated hardware video encoder engine utilization (0–100%, e.g. NVENC).
    pub enc_util_pct: Option<f64>,
    /// Dedicated hardware video decoder engine utilization (0–100%, e.g. NVDEC).
    pub dec_util_pct: Option<f64>,
    /// GPU memory currently in use (MiB).
    pub mem_used_mib: Option<f64>,
}

/// Aggregated GPU / accelerator utilization across one benchmark cell.
#[derive(Debug, Clone, Serialize)]
pub struct GpuSummary {
    /// Telemetry source (`"macos-iokit"`, `"nvidia-smi"`, `"linux-drm"`).
    pub source: &'static str,
    pub samples: usize,
    pub gpu_util_pct: Option<f64>,
    pub gpu_peak_pct: Option<f64>,
    pub enc_util_pct: Option<f64>,
    pub dec_util_pct: Option<f64>,
    pub mem_used_mib: Option<f64>,
}

/// Probe which zero-root GPU telemetry source is available on this host.
pub fn detect_gpu_telemetry_source() -> Option<&'static str> {
    sample_gpu_once().map(|(src, _)| src)
}

/// Background sampler polling host GPU / video-engine counters while a cell runs.
///
/// Uses zero-root OS interfaces (`ioreg -c IOAccelerator` on macOS, `nvidia-smi`
/// or `/sys/class/drm/card*/device/gpu_busy_percent` on Linux). Child processes
/// do not affect `getrusage(RUSAGE_SELF)` process CPU accounting.
pub struct GpuSampler {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<(&'static str, Vec<GpuSample>)>>,
}

impl GpuSampler {
    /// Start background sampling if a supported GPU telemetry source is present.
    pub fn start(source: Option<&'static str>) -> Self {
        let Some(src) = source else {
            return Self {
                stop: Arc::new(AtomicBool::new(true)),
                handle: None,
            };
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handle = thread::Builder::new()
            .name("hw-video-gpu-sampler".into())
            .spawn(move || {
                let mut samples = Vec::new();
                loop {
                    if let Some(sample) = sample_gpu_from(src) {
                        samples.push(sample);
                    }
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                (src, samples)
            })
            .ok();
        Self { stop, handle }
    }

    /// Stop background sampling and summarize collected GPU samples.
    pub fn finish(mut self) -> Option<GpuSummary> {
        self.stop.store(true, Ordering::Relaxed);
        let (source, samples) = self.handle.take()?.join().ok()?;
        summarize_gpu_samples(source, &samples)
    }
}

pub fn summarize_gpu_samples(source: &'static str, samples: &[GpuSample]) -> Option<GpuSummary> {
    if samples.is_empty() {
        return None;
    }
    let avg = |f: fn(&GpuSample) -> Option<f64>| -> Option<f64> {
        let (sum, n) = samples
            .iter()
            .filter_map(f)
            .fold((0.0_f64, 0usize), |(s, c), v| (s + v, c + 1));
        (n > 0).then_some(sum / n as f64)
    };
    let gpu_peak_pct = samples
        .iter()
        .filter_map(|s| s.gpu_util_pct)
        .reduce(f64::max);
    Some(GpuSummary {
        source,
        samples: samples.len(),
        gpu_util_pct: avg(|s| s.gpu_util_pct),
        gpu_peak_pct,
        enc_util_pct: avg(|s| s.enc_util_pct),
        dec_util_pct: avg(|s| s.dec_util_pct),
        mem_used_mib: avg(|s| s.mem_used_mib),
    })
}

fn sample_gpu_once() -> Option<(&'static str, GpuSample)> {
    #[cfg(target_os = "macos")]
    if let Some(s) = sample_macos_iokit() {
        return Some(("macos-iokit", s));
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(s) = sample_nvidia_smi() {
            return Some(("nvidia-smi", s));
        }
        if let Some(s) = sample_linux_drm() {
            return Some(("linux-drm", s));
        }
    }
    None
}

fn sample_gpu_from(source: &'static str) -> Option<GpuSample> {
    match source {
        #[cfg(target_os = "macos")]
        "macos-iokit" => sample_macos_iokit(),
        #[cfg(target_os = "linux")]
        "nvidia-smi" => sample_nvidia_smi(),
        #[cfg(target_os = "linux")]
        "linux-drm" => sample_linux_drm(),
        _ => None,
    }
}

/// Parse `"Device Utilization %"=N` and `"In use system memory"=B` from macOS
/// `ioreg -r -d 1 -c IOAccelerator` output.
#[allow(dead_code)]
pub fn parse_macos_ioreg_gpu(output: &str) -> Option<GpuSample> {
    let extract_u64 = |key: &str| -> Option<u64> {
        let needle = format!("\"{key}\"=");
        let idx = output.find(&needle)?;
        let rest = &output[idx + needle.len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    };
    let gpu_util_pct = extract_u64("Device Utilization %").map(|v| v as f64);
    let mem_used_mib = extract_u64("In use system memory").map(|b| b as f64 / (1024.0 * 1024.0));
    if gpu_util_pct.is_none() && mem_used_mib.is_none() {
        return None;
    }
    Some(GpuSample {
        gpu_util_pct,
        enc_util_pct: None,
        dec_util_pct: None,
        mem_used_mib,
    })
}

/// Parse one line of `nvidia-smi --query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used --format=csv,noheader,nounits`.
#[allow(dead_code)]
pub fn parse_nvidia_smi_csv(output: &str) -> Option<GpuSample> {
    let line = output.lines().find(|l| !l.trim().is_empty())?;
    let cols: Vec<&str> = line.split(',').map(str::trim).collect();
    if cols.len() < 4 {
        return None;
    }
    let parse_opt = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite());
    let sample = GpuSample {
        gpu_util_pct: parse_opt(cols[0]),
        enc_util_pct: parse_opt(cols[1]),
        dec_util_pct: parse_opt(cols[2]),
        mem_used_mib: parse_opt(cols[3]),
    };
    (sample.gpu_util_pct.is_some()
        || sample.enc_util_pct.is_some()
        || sample.dec_util_pct.is_some()
        || sample.mem_used_mib.is_some())
    .then_some(sample)
}

#[cfg(target_os = "macos")]
fn sample_macos_iokit() -> Option<GpuSample> {
    let out = std::process::Command::new("ioreg")
        .args(["-r", "-d", "1", "-c", "IOAccelerator"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_macos_ioreg_gpu(&text)
}

#[cfg(target_os = "linux")]
fn sample_nvidia_smi() -> Option<GpuSample> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_nvidia_smi_csv(&text)
}

#[cfg(target_os = "linux")]
fn sample_linux_drm() -> Option<GpuSample> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let busy = entry.path().join("device/gpu_busy_percent");
        if let Ok(raw) = std::fs::read_to_string(busy)
            && let Ok(pct) = raw.trim().parse::<f64>()
        {
            return Some(GpuSample {
                gpu_util_pct: Some(pct),
                enc_util_pct: None,
                dec_util_pct: None,
                mem_used_mib: None,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtci_video::picture::I420Buffer;

    #[test]
    fn identical_frames_give_ceiling_psnr_and_unit_ssim() {
        let mut a = I420Buffer::new(64, 64);
        for (i, px) in a.data[..64 * 64].iter_mut().enumerate() {
            *px = ((i * 7 + (i / 64) * 13) % 256) as u8;
        }
        assert_eq!(y_psnr(&a.view(), &a.view()), Some(100.0));
        let ssim = y_ssim(&a.view(), &a.view()).expect("ssim");
        assert!((ssim - 1.0).abs() < 1e-12, "expected 1.0, got {ssim}");
    }

    #[test]
    fn quality_decreases_monotonically_with_distortion() {
        let mut a = I420Buffer::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                a.data[y * 64 + x] = ((x * 3 + y * 5) % 220 + 16) as u8;
            }
        }
        let mut mild = a.clone();
        let mut strong = a.clone();
        for (i, px) in mild.data[..64 * 64].iter_mut().enumerate() {
            *px = if i % 2 == 0 {
                px.saturating_add(4)
            } else {
                px.saturating_sub(4)
            };
        }
        for (i, px) in strong.data[..64 * 64].iter_mut().enumerate() {
            *px = if i % 2 == 0 {
                px.saturating_add(30)
            } else {
                px.saturating_sub(30)
            };
        }

        let psnr_mild = y_psnr(&a.view(), &mild.view()).unwrap();
        let psnr_strong = y_psnr(&a.view(), &strong.view()).unwrap();
        assert!(psnr_mild > psnr_strong && psnr_strong > 10.0);

        let ssim_mild = y_ssim(&a.view(), &mild.view()).unwrap();
        let ssim_strong = y_ssim(&a.view(), &strong.view()).unwrap();
        assert!(
            ssim_mild > ssim_strong && ssim_mild < 1.0 && ssim_strong > 0.0,
            "mild={ssim_mild}, strong={ssim_strong}"
        );
    }

    #[test]
    fn mismatched_dimensions_return_none() {
        let a = I420Buffer::new(64, 64);
        let b = I420Buffer::new(32, 32);
        assert_eq!(y_psnr(&a.view(), &b.view()), None);
        assert_eq!(y_ssim(&a.view(), &b.view()), None);
    }

    #[test]
    fn parses_macos_ioreg_and_nvidia_smi_gpu_telemetry() {
        let ioreg = r#""PerformanceStatistics" = {"Tiler Utilization %"=4,"Renderer Utilization %"=11,"Device Utilization %"=18,"In use system memory"=524288000}"#;
        let mac = parse_macos_ioreg_gpu(ioreg).expect("mac sample");
        assert_eq!(mac.gpu_util_pct, Some(18.0));
        assert!((mac.mem_used_mib.unwrap() - 500.0).abs() < 1e-6);

        let nv = parse_nvidia_smi_csv("14, 52, 21, 768\n").expect("nvidia sample");
        assert_eq!(nv.gpu_util_pct, Some(14.0));
        assert_eq!(nv.enc_util_pct, Some(52.0));
        assert_eq!(nv.dec_util_pct, Some(21.0));
        assert_eq!(nv.mem_used_mib, Some(768.0));

        let summary = summarize_gpu_samples("nvidia-smi", &[mac, nv]).expect("summary");
        assert_eq!(summary.samples, 2);
        assert_eq!(summary.gpu_util_pct, Some(16.0));
        assert_eq!(summary.gpu_peak_pct, Some(18.0));
        assert_eq!(summary.enc_util_pct, Some(52.0));
    }
}
