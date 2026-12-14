//! Independent frame progress diagnostics; never holds a lock across editor work.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

struct Progress {
    completed: Instant,
    stage: &'static str,
    pending: String,
    active: bool,
    stage_started: Instant,
    last_slow_stage: String,
}

impl Progress {
    fn finish_stage(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.stage_started);
        if self.active && elapsed >= Duration::from_millis(100) {
            self.last_slow_stage = format!("{}: {} ms", self.pending, elapsed.as_millis());
        }
        self.stage_started = now;
    }
}
impl Progress {
    fn stalled(&self, now: Instant) -> bool {
        self.active && now.saturating_duration_since(self.completed) > Duration::from_secs(5)
    }
}
pub struct Watchdog {
    state: Arc<Mutex<Progress>>,
    stop: Arc<AtomicBool>,
}
impl Watchdog {
    pub fn new(ctx: egui::Context) -> Self {
        let state = Arc::new(Mutex::new(Progress {
            completed: Instant::now(),
            stage: "startup",
            pending: String::new(),
            active: false,
            stage_started: Instant::now(),
            last_slow_stage: String::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, done) = (state.clone(), stop.clone());
        std::thread::Builder::new().name("frame watchdog".into()).spawn(move || {
            let mut reported = false;
            #[cfg(target_os = "android")]
            let mut samples = std::collections::VecDeque::<String>::new();
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let p = s.lock().unwrap();
                let stalled = p.stalled(Instant::now());
                let line = (stalled && !reported).then(|| format!("MobileStudio frame stall: {:.1}s since completed frame; last completed stage={}; pending waits={}", p.completed.elapsed().as_secs_f32(), p.stage, p.pending));
                #[cfg(target_os = "android")]
                let sample = format!("{} active={} last_frame_ms={} phase={} phase_ms={} last_slow={}",
                    chrono::Utc::now(), p.active, p.completed.elapsed().as_millis(),
                    p.pending, p.stage_started.elapsed().as_millis(), p.last_slow_stage);
                drop(p);
                #[cfg(target_os = "android")]
                {
                    crate::android::memory::sample_guard();
                    let rss = crate::android::memory::resident_mb().unwrap_or(0);
                    let available = std::fs::read_to_string("/proc/meminfo").ok()
                        .and_then(|s| s.lines().find(|l| l.starts_with("MemAvailable:"))
                            .and_then(|l| l.split_whitespace().nth(1))
                            .and_then(|v| v.parse::<u64>().ok())).unwrap_or(0) / 1024;
                    samples.push_back(format!("{sample} rss_mb={rss} device_available_mb={available}"));
                    while samples.len() > 60 { samples.pop_front(); }
                    let dir = rustudio_core::android_dirs::files_dir().join("crashes");
                    if std::fs::create_dir_all(&dir).is_ok() {
                        let tmp = dir.join("last-performance.tmp");
                        let text = samples.iter().cloned().collect::<Vec<_>>().join("\n");
                        if std::fs::write(&tmp, text).is_ok() {
                            let _ = std::fs::rename(tmp, dir.join("last-performance.txt"));
                        }
                    }
                }
                if let Some(line) = line {
                    eprintln!("{line}");
                    log::warn!("{line}");
                    rustudio_core::crash::note(line.clone());
                    #[cfg(target_os = "android")]
                    {
                        let dir = rustudio_core::android_dirs::data_dir().join("diagnostics");
                        let _ = std::fs::create_dir_all(&dir);
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("frame-stalls.log")) {
                            use std::io::Write;
                            let _ = writeln!(f, "{} {line}", chrono::Utc::now());
                        }
                    }
                    dump_waits();
                }
                reported = stalled;
                // A fresh cross-thread repaint event recovers an event loop whose
                // previous redraw was consumed without delivering another frame.
                #[cfg(target_os = "android")]
                let bg = crate::android::lifecycle::is_backgrounded();
                #[cfg(not(target_os = "android"))]
                let bg = false;
                if !bg && (stalled || cfg!(target_os = "android")) { ctx.request_repaint(); }
            }
        }).expect("frame watchdog");
        Self { state, stop }
    }
    pub fn stage(&self, stage: &'static str, pending: &str) {
        let mut p = self.state.lock().unwrap();
        p.finish_stage(Instant::now());
        p.stage = stage;
        p.pending = pending.into();
    }
    pub fn begin(&self, active: bool) {
        let mut p = self.state.lock().unwrap();
        if !p.active { p.completed = Instant::now(); }
        p.stage_started = Instant::now();
        p.active = active;
        p.stage = "previous frame";
        p.pending = "asset polling".into();
    }
    /// The compositor isn't drawing the window (app.rs hidden_tick): no
    /// frames are expected until it shows again, when `begin` re-arms this.
    pub fn hidden(&self) {
        self.state.lock().unwrap().active = false;
    }
    pub fn complete(&self) {
        let mut p = self.state.lock().unwrap();
        p.finish_stage(Instant::now());
        p.completed = Instant::now();
        if cfg!(target_os = "android") { p.active = false; }
        p.stage = "UI frame";
        p.pending = "eframe GPU submission/presentation or next redraw event".into();
    }
}
/// Linux exposes wait channels without ptrace, even when attaching is restricted.
fn dump_waits() {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return;
    };
    for task in tasks.flatten() {
        let path = task.path();
        let name = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        let wait = std::fs::read_to_string(path.join("wchan")).unwrap_or_default();
        let line = format!(
            "rustudio pending wait: tid={} thread={} wchan={}",
            task.file_name().to_string_lossy(), name.trim(), wait.trim()
        );
        eprintln!("{line}");
        #[cfg(target_os = "android")]
        {
            use std::io::Write;
            let path = rustudio_core::android_dirs::data_dir().join("diagnostics").join("frame-stalls.log");
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_stall_only_when_frames_are_expected() {
        let now = Instant::now();
        let mut p = Progress {
            completed: now,
            stage: "UI frame",
            pending: String::new(),
            active: true,
            stage_started: now,
            last_slow_stage: String::new(),
        };
        assert!(!p.stalled(now + Duration::from_secs(5)));
        assert!(p.stalled(now + Duration::from_secs(6)));
        p.active = false;
        assert!(!p.stalled(now + Duration::from_secs(60)));
        p.active = true;
        p.completed = now + Duration::from_secs(60);
        assert!(!p.stalled(now + Duration::from_secs(60)));
    }
}
