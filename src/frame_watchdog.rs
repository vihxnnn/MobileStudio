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
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, done) = (state.clone(), stop.clone());
        std::thread::Builder::new().name("frame watchdog".into()).spawn(move || {
            let mut reported = false;
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let p = s.lock().unwrap();
                let stalled = p.stalled(Instant::now());
                let line = (stalled && !reported).then(|| format!("MobileStudio frame stall: {:.1}s since completed frame; last completed stage={}; pending waits={}", p.completed.elapsed().as_secs_f32(), p.stage, p.pending));
                drop(p);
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
        p.stage = stage;
        p.pending = pending.into();
    }
    pub fn begin(&self, active: bool) {
        let mut p = self.state.lock().unwrap();
        if !p.active { p.completed = Instant::now(); }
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
