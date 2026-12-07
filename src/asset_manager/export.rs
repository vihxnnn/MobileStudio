//! Export accessible assets referenced by the current place using the
//! existing authenticated delivery API. Do not bypass delivery refusals.
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use super::AssetManager;

#[derive(Default)]
struct Progress {
    done: usize,
    total: usize,
    saved: usize,
    finished: bool,
    message: String,
}

pub(super) struct ExportJob {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for ExportJob {
    fn drop(&mut self) { self.cancel.store(true, Ordering::Relaxed); }
}

fn extension(kind: u32, bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    match kind {
        10 if bytes.starts_with(b"<roblox!") => Some(("rbxm", "application/octet-stream")),
        10 | 13 if bytes.starts_with(b"<roblox") => Some(("rbxmx", "application/xml")),
        13 if bytes.starts_with(b"<roblox!") => Some(("rbxm", "application/octet-stream")),
        1 | 13 if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Some(("png", "image/png")),
        1 | 13 if bytes.starts_with(b"\xff\xd8\xff") => Some(("jpg", "image/jpeg")),
        1 | 13 if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(&b"WEBP"[..]) => Some(("webp", "image/webp")),
        4 | 40 if bytes.starts_with(b"version ") => Some(("mesh", "application/octet-stream")),
        _ => None,
    }
}

fn save(folder: &str, name: &str, mime: &str, bytes: &[u8]) -> Result<String, String> {
    #[cfg(target_os = "android")]
    { crate::android::crash_export::save_bytes_to_downloads(&format!("Download/Rustudio/{folder}"), name, mime, bytes).map_err(|e| e.to_string()) }
    #[cfg(not(target_os = "android"))]
    {
        let _ = mime;
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).ok_or("Home directory unavailable")?;
        let dir = std::path::PathBuf::from(home).join("Downloads").join("Rustudio").join(folder);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(name);
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    }
}

impl AssetManager {
    pub(super) fn start_bulk_export(&mut self) {
        if self.export_job.is_some() || !self.signed_in { return; }
        let Some(session) = self.session.as_ref().map(|s| s.downloader()) else { return; };
        let http = self.http.clone();
        let mut ids: Vec<_> = self.experience_assets.iter().map(|a| a.id).filter(|id| *id != 0).collect();
        ids.sort_unstable(); ids.dedup();
        if ids.is_empty() { return; }
        let progress = Arc::new(Mutex::new(Progress { total: ids.len(), message: "Preparing asset export...".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        self.export_job = Some(ExportJob { progress: progress.clone(), cancel: cancel.clone() });
        std::thread::spawn(move || {
            let folder = format!("asset-export-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S-%f"));
            let mut report = String::from("Asset ID\tResult\tFile or reason\n");
            for chunk in ids.chunks(30) {
                if cancel.load(Ordering::Relaxed) { break; }
                let details = crate::toolbox::api::fetch_details(http.as_ref(), chunk, &|| cancel.load(Ordering::Relaxed)).unwrap_or_default();
                for &id in chunk {
                    if cancel.load(Ordering::Relaxed) { break; }
                    let result = (|| -> Result<String, String> {
                        let asset = details.iter().find(|a| a.id == id).ok_or("Asset metadata unavailable")?;
                        if !matches!(asset.type_id, 1 | 4 | 10 | 13 | 40) { return Err("Unsupported asset type".into()); }
                        let bytes = session.download_asset(id, None).map_err(|_| "Roblox delivery refused or failed")?;
                        if cancel.load(Ordering::Relaxed) { return Err("Cancelled".into()); }
                        let (ext, mime) = extension(asset.type_id, &bytes).ok_or("Unrecognized asset format")?;
                        save(&folder, &format!("{id}.{ext}"), mime, &bytes)
                    })();
                    let mut p = progress.lock().unwrap();
                    p.done += 1;
                    match result {
                        Ok(path) => { p.saved += 1; report.push_str(&format!("{id}\tSaved\t{path}\n")); }
                        Err(reason) => { report.push_str(&format!("{id}\tSkipped/failed\t{}\n", reason.replace(['\n', '\r', '\t'], " "))); }
                    }
                    p.message = format!("Checked {} / {} — {} saved", p.done, p.total, p.saved);
                }
            }
            let stopped = cancel.load(Ordering::Relaxed);
            if stopped { report.push_str("Export cancelled; remaining IDs were not processed.\n"); }
            let report_result = save(&folder, "export-report.tsv", "text/tab-separated-values", report.as_bytes());
            let mut p = progress.lock().unwrap();
            p.finished = true;
            p.message = format!("{}: {} saved, {} checked of {}. {}", if stopped { "Cancelled" } else { "Finished" }, p.saved, p.done, p.total, match report_result { Ok(path) => format!("Report: {path}"), Err(e) => format!("Report write failed: {e}") });
        });
    }

    pub(super) fn bulk_export_ui(&mut self, ui: &mut egui::Ui) {
        if let Some(job) = self.export_job.as_ref() {
            let p = job.progress.lock().unwrap();
            ui.label(&p.message);
            ui.add(egui::ProgressBar::new(p.done as f32 / p.total.max(1) as f32));
            let finished = p.finished;
            drop(p);
            if finished {
                if ui.button("Dismiss").clicked() { self.export_job = None; }
            } else {
                if ui.button("Cancel export").clicked() { job.cancel.store(true, Ordering::Relaxed); }
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            }
        } else if ui.add_enabled(self.signed_in && !self.experience_assets.is_empty(), egui::Button::new("Export All Assets")).on_hover_text("Export accessible models, meshes and images referenced by this place. Roblox delivery refusals and unsupported formats are skipped.").clicked() {
            self.start_bulk_export();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::extension;
    #[test]
    fn recognize_formats_without_guessing() {
        assert_eq!(extension(10, b"<roblox!" ).unwrap().0, "rbxm");
        assert_eq!(extension(1, b"\x89PNG\r\n\x1a\n").unwrap().0, "png");
        assert!(extension(1, b"{\"errors\":[]}").is_none());
        assert!(extension(9, b"<roblox!").is_none());
    }
}
