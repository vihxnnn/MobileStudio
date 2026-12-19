//! Public MCP without an inbound tunnel. A single background worker makes
//! authenticated HTTPS requests to the Vercel relay and forwards claimed jobs
//! only to this window's authenticated loopback MCP listener. The relay never
//! supplies a target URL, local bearer token, or permission override.
use serde_json::{json, Value as J};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use super::settings::{new_token, normalize_relay_url};

const MAX_ENVELOPE: usize = 1_500_000;
const POLL_IDLE: Duration = Duration::from_secs(2);
const POLL_RECENT: Duration = Duration::from_millis(500);
const RECENT_WINDOW: Duration = Duration::from_secs(30);
const POLL_BUSY: Duration = Duration::from_secs(4);
const BACKOFF: [u64; 6] = [2, 4, 8, 15, 30, 60];

#[derive(Clone, Debug, Default)]
pub struct TunnelState {
    pub running: bool,
    pub connecting: bool,
    pub public_url: Option<String>, // legacy UI field: deliberately always None
    pub error: Option<String>,
    pub permanent_url: Option<String>,
    pub relay_registered: bool,
    pub relay_error: Option<String>,
}
#[derive(Clone, PartialEq, Eq)]
struct RelayConfig {
    relay_url: String,
    connect_code: String,
    bearer_token: String,
    device_secret: String,
    enrollment: String,
}
impl RelayConfig {
    fn new(relay_url: String, connect_code: String, bearer_token: String, device_secret: String, enrollment: String) -> Self {
        Self { relay_url: normalize_relay_url(&relay_url), connect_code, bearer_token, device_secret, enrollment }
    }
    fn permanent_url(&self) -> String { format!("{}/api/mcp/{}", self.relay_url, self.connect_code) }
}
pub struct PublicTunnel {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<TunnelState>>,
    relay: Arc<Mutex<RelayConfig>>,
    local_port: u16,
}
impl PublicTunnel {
    pub fn start(local_port: u16, relay_url: String, connect_code: String, bearer_token: String, device_secret: String, enrollment: String) -> Self {
        let cfg = RelayConfig::new(relay_url, connect_code, bearer_token, device_secret, enrollment);
        let state = Arc::new(Mutex::new(TunnelState { running: true, connecting: true, permanent_url: Some(cfg.permanent_url()), ..Default::default() }));
        let relay = Arc::new(Mutex::new(cfg));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, r, flag) = (state.clone(), relay.clone(), stop.clone());
        let spawned = thread::Builder::new().name("mcp-vercel-relay".into()).spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(local_port, &flag, &s, &r)));
            if let Ok(mut g) = s.lock() {
                g.running = false; g.connecting = false; g.relay_registered = false;
                if !flag.load(Ordering::Acquire) { g.error = Some("Relay worker exited; restarting".into()); }
            };
        });
        if spawned.is_err() { if let Ok(mut g) = state.lock() { g.running = false; g.connecting = false; g.error = Some("Could not start relay worker".into()); } }
        Self { stop, state, relay, local_port }
    }
    pub fn local_port(&self) -> u16 { self.local_port }
    pub fn snapshot(&self) -> TunnelState { self.state.lock().map(|s| s.clone()).unwrap_or_default() }
    pub fn update_relay(&self, relay_url: String, connect_code: String, bearer_token: String, device_secret: String, enrollment: String) {
        let cfg = RelayConfig::new(relay_url, connect_code, bearer_token, device_secret, enrollment);
        if let Ok(mut r) = self.relay.lock() { if *r == cfg { return; } *r = cfg.clone(); }
        if let Ok(mut s) = self.state.lock() { s.permanent_url = Some(cfg.permanent_url()); s.relay_registered = false; s.connecting = true; s.relay_error = None; }
    }
    pub fn stop_for_recovery(&self) { self.stop(); }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut s) = self.state.lock() { s.running = false; s.connecting = false; s.relay_registered = false; }
    }
}
impl Drop for PublicTunnel { fn drop(&mut self) { self.stop(); } }

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).max_redirects(0).http_status_as_error(false).build().into()
}
fn post_device(agent: &ureq::Agent, cfg: &RelayConfig, worker: &str, mut body: J) -> Result<J, String> {
    // Never transmit device credentials over HTTP, or follow redirects.
    if !cfg.relay_url.starts_with("https://") || cfg.relay_url.contains('?') || cfg.relay_url.contains('#') || cfg.relay_url.contains('@') {
        return Err("Relay URL must be a trusted HTTPS deployment base URL".into());
    }
    if cfg.enrollment.trim().len() < 32 { return Err("Set the Relay enrollment token in MCP Settings".into()); }
    body["key"] = json!(cfg.connect_code);
    body["secret"] = json!(cfg.device_secret);
    body["worker"] = json!(worker);
    let payload = body.to_string();
    if payload.len() > MAX_ENVELOPE + 4096 { return Err("Relay envelope too large".into()); }
    let mut response = agent.post(&format!("{}/api/device", cfg.relay_url))
        .header("Authorization", &format!("Bearer {}", cfg.enrollment.trim()))
        .header("Content-Type", "application/json").send(payload)
        .map_err(|_| "Vercel relay unreachable; retrying".to_string())?;
    let status = response.status().as_u16();
    let bytes = response.body_mut().with_config().limit((MAX_ENVELOPE + 4096) as u64).read_to_vec()
        .map_err(|_| format!("Relay HTTP {status}: invalid or oversized response"))?;
    let reply: J = serde_json::from_slice(&bytes).map_err(|_| format!("Relay HTTP {status}: non-JSON response (check deployment protection and v1.0.9 deployment)"))?;
    if status != 200 || reply["ok"].as_bool() != Some(true) {
        let detail = reply["error"].as_str().unwrap_or("Unexpected response");
        return Err(format!("Relay HTTP {status}: {}", detail.chars().take(180).collect::<String>()));
    }
    Ok(reply)
}
fn failure(id: J, message: &str) -> J {
    json!({"status": 502, "headers":{"content-type":"application/json"},"body":json!({"jsonrpc":"2.0","id":id,"error":{"code":-32002,"message":message}}).to_string()})
}
fn local_call(port: u16, cfg: &RelayConfig, request: &J) -> J {
    let body = request["body"].as_str().unwrap_or("");
    let id = serde_json::from_str::<J>(body).ok().and_then(|v| v.get("id").cloned()).unwrap_or(J::Null);
    let result = (|| -> Result<J, String> {
        if body.len() > MAX_ENVELOPE { return Err("MCP request too large".into()); }
        let url = format!("http://127.0.0.1:{port}/mcp");
        // Keep the one local worker occupied until the editor answers, even
        // if the cloud client has timed out. Never retry a tool call.
        let local = agent(Duration::from_secs(20 * 60 + 5));
        let method = request["method"].as_str().unwrap_or("");
        let mut response = match method {
            "POST" => {
                let mut req = local.post(&url).header("Authorization", &format!("Bearer {}", cfg.bearer_token)).header("Content-Type", "application/json");
                for name in ["accept", "mcp-session-id", "mcp-protocol-version", "last-event-id"] {
                    if let Some(v) = request["headers"][name].as_str() { if v.len() <= 4096 && !v.contains('\r') && !v.contains('\n') { req = req.header(name, v); } }
                }
                req.send(body)
            }
            "DELETE" => {
                let mut req = local.delete(&url).header("Authorization", &format!("Bearer {}", cfg.bearer_token));
                if let Some(v) = request["headers"]["mcp-session-id"].as_str() { if v.len() <= 4096 && !v.contains('\r') && !v.contains('\n') { req = req.header("Mcp-Session-Id", v); } }
                req.call()
            }
            _ => return Err("Unsupported relay method".into()),
        }.map_err(|_| "Local MCP call failed; verify its outcome before retrying".to_string())?;
        let status = response.status().as_u16();
        let mut headers = serde_json::Map::new();
        for name in ["content-type", "mcp-session-id", "mcp-protocol-version", "allow"] {
            if let Some(v) = response.headers().get(name).and_then(|v| v.to_str().ok()) { headers.insert(name.into(), json!(v)); }
        }
        let bytes = response.body_mut().with_config().limit(MAX_ENVELOPE as u64).read_to_vec().map_err(|_| "MCP reply exceeds relay limit or was interrupted; verify the tool outcome".to_string())?;
        let body = String::from_utf8(bytes).map_err(|_| "Local MCP returned invalid UTF-8".to_string())?;
        let reply = json!({"status":status,"headers":headers,"body":body});
        if reply.to_string().len() > MAX_ENVELOPE { return Err("MCP reply exceeds relay limit; request a smaller result".into()); }
        Ok(reply)
    })();
    result.unwrap_or_else(|e| failure(id, &e))
}
fn pause(stop: &AtomicBool, relay: &Mutex<RelayConfig>, current: &RelayConfig, d: Duration) {
    let end = Instant::now() + d;
    while !stop.load(Ordering::Acquire) && Instant::now() < end {
        if relay.lock().map_or(true, |r| *r != *current) { break; }
        thread::sleep(Duration::from_millis(100));
    }
}
fn run(port: u16, stop: &AtomicBool, state: &Mutex<TunnelState>, relay: &Mutex<RelayConfig>) {
    let remote = agent(Duration::from_secs(12));
    let mut worker = new_token();
    let mut current = match relay.lock() { Ok(r) => r.clone(), Err(_) => return };
    let mut failures = 0usize;
    let mut active: Option<(String, thread::JoinHandle<J>)> = None;
    let mut finished: Option<(String, J, Instant)> = None;
    let mut cleanup_at = Instant::now();
    let mut recent_until = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let next = match relay.lock() { Ok(r) => r.clone(), Err(_) => break };
        if next != current {
            // Do not drop an in-flight editor call or execute a second one
            // after a settings change. Finish it first; do not claim more.
            if active.as_ref().is_some_and(|(_, h)| !h.is_finished()) {
                thread::sleep(Duration::from_millis(200)); continue;
            }
            if let Some((id, h)) = active.take() { if let Ok(reply) = h.join() { let _ = post_device(&remote, &current, &worker, json!({"action":"finish","id":id,"reply":reply})); } }
            if let Some((id, reply, _)) = finished.take() { let _ = post_device(&remote, &current, &worker, json!({"action":"finish","id":id,"reply":reply})); }
            let _ = post_device(&remote, &current, &worker, json!({"action":"stop"}));
            current = next; worker = new_token(); failures = 0; cleanup_at = Instant::now(); recent_until = Instant::now();
        }
        if active.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            if let Some((id, handle)) = active.take() {
                let reply = handle.join().unwrap_or_else(|_| failure(J::Null, "Relay local worker panicked; verify tool outcome"));
                finished = Some((id, reply, Instant::now() + Duration::from_secs(100)));
            }
        }
        if let Some((id, reply, expires)) = finished.as_ref() {
            if Instant::now() >= *expires || post_device(&remote, &current, &worker, json!({"action":"finish","id":id,"reply":reply})).is_ok() { finished = None; }
        }
        let cleanup = Instant::now() >= cleanup_at;
        let claim = active.is_none() && finished.is_none();
        match post_device(&remote, &current, &worker, json!({"action":"poll","claim":claim,"cleanup":cleanup})) {
            Ok(response) => {
                failures = 0;
                if cleanup { cleanup_at = Instant::now() + Duration::from_secs(60); }
                let unchanged = relay.lock().is_ok_and(|r| *r == current);
                if stop.load(Ordering::Acquire) || !unchanged { continue; }
                if let Ok(mut s) = state.lock() { s.connecting = false; s.relay_registered = true; s.error = None; s.relay_error = None; }
                let job = &response["job"];
                if claim && !job.is_null() {
                    recent_until = Instant::now() + RECENT_WINDOW;
                    if let Some(id) = job["id"].as_str() {
                        let id = id.to_owned();
                        if job["remainingMs"].as_u64().unwrap_or(0) > 1000 {
                            let request = job["request"].clone(); let cfg = current.clone();
                            match thread::Builder::new().name("mcp-relay-call".into()).spawn(move || local_call(port, &cfg, &request)) {
                                Ok(handle) => active = Some((id, handle)),
                                Err(_) => finished = Some((id, failure(J::Null, "Could not start local MCP worker"), Instant::now()+Duration::from_secs(100))),
                            }
                        }
                    }
                }
                pause(stop, relay, &current, if active.is_some() { Duration::from_millis(100) } else if finished.is_some() || Instant::now() < recent_until { POLL_RECENT } else { POLL_IDLE });
                // Keep checking the local worker without polling Vercel 2.5 times/s.
                if active.is_some() {
                    let end = Instant::now() + POLL_BUSY;
                    while Instant::now() < end && active.as_ref().is_some_and(|(_, h)| !h.is_finished()) && !stop.load(Ordering::Acquire) {
                        if relay.lock().map_or(true, |r| *r != current) { break; }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            Err(error) => {
                if let Ok(mut s) = state.lock() { s.connecting = false; s.relay_registered = false; s.relay_error = Some(error); }
                let secs = BACKOFF[failures.min(BACKOFF.len()-1)]; failures = failures.saturating_add(1);
                pause(stop, relay, &current, Duration::from_secs(secs));
            }
        }
    }
    // Stop is best effort; the lease expires even if the phone is killed.
    let _ = post_device(&remote, &current, &worker, json!({"action":"stop"}));
}
