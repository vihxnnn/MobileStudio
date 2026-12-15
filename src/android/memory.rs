//! The process's memory, in logcat. A phone gives no warning before the
//! kernel or `lmkd` ends a process that has grown too far, and a run
//! that ends that way leaves nothing but `dumpsys activity exit-info`
//! (`pss=5.3GB`). While the app runs, [`tick`] reads the resident size
//! (`/proc/self/statm`) once a second and logs each 256 MB it grows past
//! (and each 512 MB it falls back under), with the place being opened, so
//! `adb logcat -s rustudio` tells what the memory went into and when:
//!
//! ```text
//! memory: 1280 MB resident (+256 MB in 2.1 s), opening Game.rbxl
//! ```
//!
//! The first line also tells the device's memory (`ActivityManager
//! .getMemoryInfo`: total, available now, and the level under which the
//! system starts ending background processes). When the system sends the
//! low-memory notice (`Activity.onLowMemory`, hooked in lifecycle.rs) the
//! free heap pages go back at once (`heap::trim`) and a line says so.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often the size is read.
const EVERY: Duration = Duration::from_secs(1);
/// A line each time the size passes another of these going up.
const STEP_UP_MB: u64 = 256;
/// ... and when it has fallen this far below the last line's size.
const STEP_DOWN_MB: u64 = 512;

struct Watch {
    read: Instant,
    /// The size the last line reported, and when.
    logged: Option<(u64, Instant)>,
    device_read: Option<Instant>,
    device: Option<DeviceMemory>,
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
static PRESSURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static CRITICAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn memory_fields() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let read = |key: &str| -> Option<u64> {
        text.lines().find(|line| line.starts_with(key))?
            .split_whitespace().nth(1)?.parse::<u64>().ok().map(|kb| kb / 1024)
    };
    Some((read("MemTotal:")?, read("MemAvailable:")?))
}

/// Higher editor allowance on larger phones, capped at 8 GiB. Values are MiB.
/// The independent system-available-memory reserve still applies.
fn editor_rss_limit(total: u64) -> u64 {
    (total.saturating_mul(3) / 4).min(8192)
}

/// Leave a reserve for Android and System UI. These are conservative admission
/// thresholds, not a guarantee about GPU memory or future allocator behaviour.
fn pressure_decision(total: u64, available: u64, rss: u64, paused: bool) -> bool {
    let reserve = (total / 8).clamp(768, 1536);
    let rss_limit = editor_rss_limit(total);
    if paused {
        available < reserve.saturating_add(384) || rss >= rss_limit.saturating_sub(256)
    } else {
        available < reserve || rss >= rss_limit
    }
}

/// Called by the independent watchdog, including when the UI is blocked.
pub fn sample_guard() {
    use std::sync::atomic::Ordering;
    let (Some((total, available)), Some(rss)) = (memory_fields(), resident_mb()) else { return };
    let old = CRITICAL.load(Ordering::Acquire);
    let next = pressure_decision(total, available, rss, old);
    CRITICAL.store(next, Ordering::Release);
    if next && !old {
        log::warn!("MobileStudio safety pause: rss={rss} MiB (limit={} MiB), system available={available} MiB / {total} MiB (reserve={} MiB)", editor_rss_limit(total), (total / 8).clamp(768, 1536));
    }
}

/// Display the two independent pause thresholds, including recovery hysteresis.
pub fn guard_status() -> Option<String> {
    let (total, available) = memory_fields()?;
    let rss = resident_mb()?;
    let reserve = (total / 8).clamp(768, 1536);
    let limit = editor_rss_limit(total);
    let reason = match (rss >= limit, available < reserve) {
        (true, true) => "App limit and low system memory",
        (true, false) => "App resident-memory limit",
        (false, true) => "Low system available memory",
        (false, false) => "Waiting for recovery headroom",
    };
    Some(format!("{reason}\nApp RAM: {rss} / {limit} MiB\nSystem available: {available} / {total} MiB (minimum {reserve} MiB)\nResume below {} MiB app RAM and at least {} MiB available", limit.saturating_sub(256), reserve.saturating_add(384)))
}

pub fn critical() -> bool {
    CRITICAL.load(std::sync::atomic::Ordering::Acquire)
}

/// A snapshot can duplicate the DOM and serializer buffers. Require extra
/// headroom before starting it; never overwrite the last successful recovery
/// merely because the current revision could not be saved safely.
pub fn snapshot_allowed(instances: usize) -> bool {
    if critical() { return false; }
    if instances < 20_000 { return true; }
    let (Some((total, available)), Some(rss)) = (memory_fields(), resident_mb()) else { return false };
    let reserve = (total / 8).clamp(768, 1536);
    let rss_limit = editor_rss_limit(total);
    // Estimate only; shared strings and property density vary by map.
    let extra = 256u64.max((instances as u64).saturating_mul(4096) / (1024 * 1024));
    available >= reserve.saturating_add(extra) && rss.saturating_add(extra) < rss_limit
}

pub fn take_pressure() -> bool {
    PRESSURE.swap(false, std::sync::atomic::Ordering::Relaxed)
}

fn checkpoint(mb: u64, doing: &str, device: Option<DeviceMemory>) {
    let dir = super::files_dir().join("crashes");
    if std::fs::create_dir_all(&dir).is_err() { return; }
    let text = format!("Resident MB: {mb}\nActivity: {doing}\nDevice memory: {device:?}\n");
    let tmp = dir.join("last_memory.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(tmp, dir.join("last_memory.txt"));
    }
}

/// Resident set size in MB, from `/proc/self/statm` (pages).
pub fn resident_mb() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = if page > 0 { page as u64 } else { 4096 };
    Some(pages * page / (1024 * 1024))
}

/// The device's memory as `ActivityManager.getMemoryInfo` tells it, in MB.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceMemory {
    pub total_mb: u64,
    pub available_mb: u64,
    /// `MemoryInfo.threshold`: available memory under which the system
    /// starts ending background processes.
    pub threshold_mb: u64,
    pub low: bool,
}

/// `ActivityManager.getMemoryInfo`, when the Activity is at hand.
pub fn device_memory() -> Option<DeviceMemory> {
    use jni::objects::JValue;
    use jni::{jni_sig, jni_str};
    super::jni::with_activity(|env, activity| {
        let am = super::jni::system_service(env, activity, "activity")?;
        if am.is_null() {
            return Ok(None);
        }
        let info = env.new_object(jni_str!("android/app/ActivityManager$MemoryInfo"), jni_sig!("()V"), &[])?;
        env.call_method(
            &am,
            jni_str!("getMemoryInfo"),
            jni_sig!("(Landroid/app/ActivityManager$MemoryInfo;)V"),
            &[JValue::Object(&info)],
        )?;
        let mb = |v: i64| (v.max(0) as u64) / (1024 * 1024);
        Ok(Some(DeviceMemory {
            total_mb: mb(env.get_field(&info, jni_str!("totalMem"), jni_sig!("J"))?.j()?),
            available_mb: mb(env.get_field(&info, jni_str!("availMem"), jni_sig!("J"))?.j()?),
            threshold_mb: mb(env.get_field(&info, jni_str!("threshold"), jni_sig!("J"))?.j()?),
            low: env.get_field(&info, jni_str!("lowMemory"), jni_sig!("Z"))?.z()?,
        }))
    })
    .unwrap_or_else(|e| {
        log::warn!("memory: {e}");
        None
    })
}

fn device_line() -> String {
    match device_memory() {
        Some(d) => format!(
            "; device: {} MB, {} MB available, low under {} MB{}",
            d.total_mb,
            d.available_mb,
            d.threshold_mb,
            if d.low { " (low now)" } else { "" }
        ),
        None => String::new(),
    }
}

/// Logs a foreground trim handled via `lifecycle::take_trim_level()` and clears
/// any redundant `LOW_MEMORY` flag from the same event so [`tick`] does not
/// double-trim in the same frame.
pub fn log_trim(level: i32, critical: bool) {
    if level >= 20 {
        let _ = super::lifecycle::take_low_memory();
    }
    log::info!(
        "memory: trimmed caches for onTrimMemory(level={level}, critical={critical}) at {} MB resident",
        resident_mb().unwrap_or(0)
    );
}

/// Once a frame: logs the resident size when it has moved a step (the
/// module comment), and answers the system's low-memory notice. `doing`
/// names what the app is at (the place opening).
pub fn tick(doing: &str) {
    let now = Instant::now();
    if super::lifecycle::take_low_memory() {
        rustudio_core::heap::trim();
        log::warn!(
            "memory: the system is low on memory at {} MB resident{}{}",
            resident_mb().unwrap_or(0),
            device_line(),
            if doing.is_empty() { String::new() } else { format!(", {doing}") }
        );
    }
    let mut w = WATCH.lock().unwrap_or_else(|e| e.into_inner());
    let w = w.get_or_insert_with(|| Watch { read: now - EVERY, logged: None, device_read: None, device: None });
    if now.duration_since(w.read) < EVERY {
        return;
    }
    w.read = now;
    let Some(mb) = resident_mb() else { return };
    if w.device_read.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5)) {
        w.device_read = Some(now);
        w.device = device_memory();
        if w.device.is_some_and(|d| d.low || d.available_mb < d.threshold_mb.saturating_add(256)) {
            PRESSURE.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    checkpoint(mb, doing, w.device);
    let first = w.logged.is_none();
    let line = match w.logged {
        None => true,
        Some((last, _)) => mb >= last + STEP_UP_MB || mb + STEP_DOWN_MB <= last,
    };
    if !line {
        return;
    }
    let change = match w.logged {
        Some((last, when)) => format!(
            " ({}{} MB in {:.1} s)",
            if mb >= last { "+" } else { "-" },
            mb.abs_diff(last),
            now.duration_since(when).as_secs_f32()
        ),
        None => String::new(),
    };
    let doing = if doing.is_empty() { String::new() } else { format!(", {doing}") };
    let device = if first { device_line() } else { String::new() };
    log::info!("memory: {mb} MB resident{change}{doing}{device}");
    w.logged = Some((mb, now));
}

#[cfg(test)]
mod safety_tests {
    use super::{editor_rss_limit, pressure_decision};
    #[test]
    fn low_available_memory_pauses_before_system_exhaustion() {
        assert!(pressure_decision(8192, 700, 1600, false));
        assert!(!pressure_decision(8192, 3500, 1600, false));
    }
    #[test]
    fn resident_limit_and_hysteresis() {
        assert!(!pressure_decision(8192, 4000, 3072, false));
        assert!(!pressure_decision(8192, 3000, 4500, false));
        assert!(!pressure_decision(8192, 1800, 5500, false));
        assert!(pressure_decision(8192, 1800, 6144, false));
        assert!(pressure_decision(12288, 3000, 8192, false));
        assert!(pressure_decision(8192, 1200, 1600, true));
        assert!(!pressure_decision(8192, 2000, 1600, true));
        assert!(pressure_decision(8192, 1800, 5888, true));
        assert!(!pressure_decision(8192, 1800, 5887, true));
    }
    #[test]
    fn adaptive_editor_budget_keeps_system_reserve() {
        assert_eq!(editor_rss_limit(7168), 5376);
        assert_eq!(editor_rss_limit(8192), 6144);
        assert_eq!(editor_rss_limit(12288), 8192);
        assert_eq!(editor_rss_limit(4096), 3072);
        assert!(pressure_decision(12288, 1200, 2500, false));
        assert!(!pressure_decision(12288, 3000, 7500, false));
        assert!(pressure_decision(12288, 1000, 4000, false));
    }
}
