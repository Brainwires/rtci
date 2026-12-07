//! Process figures: CPU time (`getrusage`, user + system, every thread), resident and
//! proportional set size (`/proc/self/status`, `/proc/self/smaps_rollup`; Linux only, `None`
//! elsewhere) and the peak.

use serde_json::{Value, json};
use std::time::Instant;

/// User plus system CPU time of the whole process so far, seconds.
#[must_use]
pub fn cpu_seconds() -> f64 {
    // SAFETY: `getrusage` writes one `rusage` into the zeroed struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return 0.0;
        }
        usage
    };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(usage.ru_utime) + tv(usage.ru_stime)
}

fn status_field(file: &str, field: &str) -> Option<u64> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines()
        .find(|l| l.starts_with(field))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Resident set size now, KiB (`VmRSS`).
#[must_use]
pub fn rss_kib() -> Option<u64> {
    status_field("/proc/self/status", "VmRSS:")
}

/// Peak resident set size, KiB (`VmHWM`).
#[must_use]
pub fn peak_rss_kib() -> Option<u64> {
    status_field("/proc/self/status", "VmHWM:")
}

/// Proportional set size now, KiB (shared pages divided among the processes sharing them).
#[must_use]
pub fn pss_kib() -> Option<u64> {
    status_field("/proc/self/smaps_rollup", "Pss:")
}

/// Threads of the process now.
#[must_use]
pub fn threads() -> Option<u64> {
    status_field("/proc/self/status", "Threads:")
}

/// The process part of a run's JSON.
#[must_use]
pub fn summary(started: Instant) -> Value {
    json!({
        "wall_s": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "cpu_s": (cpu_seconds() * 1000.0).round() / 1000.0,
        "rss_kib": rss_kib(),
        "pss_kib": pss_kib(),
        "peak_rss_kib": peak_rss_kib(),
        "threads": threads(),
    })
}
