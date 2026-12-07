//! Built-in pure-Rust public reverse tunnel + permanent relay registration for
//! the MCP server (no Termux, no external binaries).
//! Uses `https://localtunnel.me/?new` and bridges incoming HTTP/SSE connections
//! straight to `127.0.0.1:<local_port>`, while MCP's Bearer token enforces
//! authentication on every request. Once live, automatically registers the
//! tunnel with the configured permanent relay so Claude and ChatGPT can use a
//! stable URL and Connect Code.

use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::settings::normalize_relay_url;

/// Re-register with the relay every 30 minutes so the mapping TTL never expires.
const RELAY_REREGISTER_INTERVAL: Duration = Duration::from_secs(30 * 60);
const RELAY_TIMEOUT: Duration = Duration::from_secs(10);
const RELAY_DELETE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default)]
pub struct TunnelState {
    pub running: bool,
    pub connecting: bool,
    pub public_url: Option<String>,
    pub error: Option<String>,
    pub permanent_url: Option<String>,
    pub relay_registered: bool,
    pub relay_error: Option<String>,
}

#[derive(Clone, Debug)]
struct RelayConfig {
    relay_url: String,
    connect_code: String,
    bearer_token: String,
}

impl RelayConfig {
    fn permanent_url(&self) -> String {
        let base = normalize_relay_url(&self.relay_url);
        format!("{}/api/mcp/{}", base.trim_end_matches('/'), self.connect_code)
    }

    fn register_endpoint(&self) -> String {
        let base = normalize_relay_url(&self.relay_url);
        format!("{}/api/register", base.trim_end_matches('/'))
    }
}

pub struct PublicTunnel {
    stop: Arc<AtomicBool>,
    unregistered: Arc<AtomicBool>,
    reregister_now: Arc<AtomicBool>,
    state: Arc<Mutex<TunnelState>>,
    relay: Arc<Mutex<RelayConfig>>,
    local_port: u16,
}

impl PublicTunnel {
    pub fn start(
        local_port: u16,
        relay_url: String,
        connect_code: String,
        bearer_token: String,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let unregistered = Arc::new(AtomicBool::new(false));
        let reregister_now = Arc::new(AtomicBool::new(false));
        let cfg = RelayConfig {
            relay_url: normalize_relay_url(&relay_url),
            connect_code,
            bearer_token,
        };
        let permanent_url = Some(cfg.permanent_url());
        let state = Arc::new(Mutex::new(TunnelState {
            running: true,
            connecting: true,
            public_url: None,
            error: None,
            permanent_url,
            relay_registered: false,
            relay_error: None,
        }));
        let relay = Arc::new(Mutex::new(cfg));

        let stop_bg = stop.clone();
        let rereg_bg = reregister_now.clone();
        let state_bg = state.clone();
        let relay_bg = relay.clone();
        thread::Builder::new()
            .name("mcp-public-tunnel".into())
            .spawn(move || run_tunnel(local_port, stop_bg, rereg_bg, state_bg, relay_bg))
            .ok();

        Self {
            stop,
            unregistered,
            reregister_now,
            state,
            relay,
            local_port,
        }
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn snapshot(&self) -> TunnelState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Updates relay configuration (e.g. after regenerating `connect_code`,
    /// editing `relay_url`, or rotating the bearer token) and triggers an
    /// immediate re-registration while keeping the active tunnel running.
    pub fn update_relay(&self, relay_url: String, connect_code: String, bearer_token: String) {
        let new_cfg = RelayConfig {
            relay_url: normalize_relay_url(&relay_url),
            connect_code,
            bearer_token,
        };
        let old_cfg = if let Ok(mut guard) = self.relay.lock() {
            let prev = guard.clone();
            *guard = new_cfg.clone();
            Some(prev)
        } else {
            None
        };

        let was_registered = if let Ok(mut g) = self.state.lock() {
            let prev_reg = g.relay_registered;
            g.permanent_url = Some(new_cfg.permanent_url());
            g.relay_registered = false;
            g.relay_error = None;
            prev_reg
        } else {
            false
        };

        // Best-effort cleanup of the old key if key or relay changed.
        if was_registered {
            if let Some(old) = old_cfg {
                if old.connect_code != new_cfg.connect_code || old.relay_url != new_cfg.relay_url {
                    spawn_unregister(old);
                }
            }
        }

        self.reregister_now.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let was_registered = if let Ok(mut g) = self.state.lock() {
            let prev = g.relay_registered;
            g.running = false;
            g.connecting = false;
            g.relay_registered = false;
            prev
        } else {
            false
        };
        if !self.unregistered.swap(true, Ordering::Relaxed) && was_registered {
            if let Ok(cfg) = self.relay.lock() {
                spawn_unregister(cfg.clone());
            }
        }
    }
}

impl Drop for PublicTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_tunnel(
    local_port: u16,
    stop: Arc<AtomicBool>,
    reregister_now: Arc<AtomicBool>,
    state: Arc<Mutex<TunnelState>>,
    relay: Arc<Mutex<RelayConfig>>,
) {
    let reg = register_tunnel();
    let (host, remote_port, url, max_conn) = match reg {
        Ok(v) => v,
        Err(e) => {
            if let Ok(mut g) = state.lock() {
                g.running = false;
                g.connecting = false;
                g.error = Some(e);
            }
            return;
        }
    };
    let mcp_url = format!("{}/mcp", url.trim_end_matches('/'));
    let perm_url = relay.lock().ok().map(|c| c.permanent_url());
    if let Ok(mut g) = state.lock() {
        g.connecting = false;
        g.public_url = Some(mcp_url.clone());
        g.permanent_url = perm_url;
        g.error = None;
    }

    // Dedicated relay keeper thread: registers immediately, refreshes every
    // 30 minutes so TTL never expires, and re-registers on config updates.
    // Relay errors never tear down the direct localtunnel bridge.
    let stop_relay = stop.clone();
    let rereg_relay = reregister_now.clone();
    let state_relay = state.clone();
    let relay_cfg = relay.clone();
    let mcp_url_relay = mcp_url.clone();
    let relay_handle = thread::Builder::new()
        .name("mcp-relay-keeper".into())
        .spawn(move || {
            run_relay_keeper(&mcp_url_relay, &stop_relay, &rereg_relay, &state_relay, &relay_cfg)
        })
        .ok();

    let pool_size = max_conn.clamp(1, 6);
    let mut workers = Vec::with_capacity(pool_size);
    for _ in 0..pool_size {
        let stop_w = stop.clone();
        let host_w = host.clone();
        workers.push(thread::spawn(move || {
            while !stop_w.load(Ordering::Relaxed) {
                match TcpStream::connect((host_w.as_str(), remote_port)) {
                    Ok(remote) => {
                        let _ = remote.set_nodelay(true);
                        if bridge_once(remote, local_port, &stop_w).is_err() {
                            thread::sleep(Duration::from_millis(250));
                        }
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(600));
                    }
                }
            }
        }));
    }
    for w in workers {
        let _ = w.join();
    }
    if let Some(h) = relay_handle {
        let _ = h.join();
    }
}

fn run_relay_keeper(
    mcp_url: &str,
    stop: &AtomicBool,
    reregister_now: &AtomicBool,
    state: &Mutex<TunnelState>,
    relay: &Mutex<RelayConfig>,
) {
    let mut last_attempt: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let forced = reregister_now.swap(false, Ordering::Relaxed);
        let due = last_attempt.map_or(true, |t| t.elapsed() >= RELAY_REREGISTER_INTERVAL);
        if forced || due {
            let cfg = match relay.lock() {
                Ok(g) => g.clone(),
                Err(_) => break,
            };
            let res = register_with_relay(&cfg, mcp_url);
            last_attempt = Some(Instant::now());
            if !stop.load(Ordering::Relaxed) {
                if let Ok(mut g) = state.lock() {
                    g.permanent_url = Some(cfg.permanent_url());
                    match res {
                        Ok(()) => {
                            g.relay_registered = true;
                            g.relay_error = None;
                        }
                        Err(e) => {
                            g.relay_registered = false;
                            g.relay_error = Some(e);
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn register_with_relay(cfg: &RelayConfig, mcp_url: &str) -> Result<(), String> {
    if cfg.connect_code.is_empty() {
        return Err("Connect code is empty".into());
    }
    let endpoint = cfg.register_endpoint();
    let payload = serde_json::json!({
        "key": cfg.connect_code,
        "tunnelUrl": mcp_url,
        "token": cfg.bearer_token,
    });
    let body = serde_json::to_string(&payload).map_err(|e| format!("JSON encode error: {e}"))?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(RELAY_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let resp = agent
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| format!("Relay unreachable ({endpoint}): {e}"))?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!("Relay returned HTTP {status} ({endpoint})"))
    }
}

fn spawn_unregister(cfg: RelayConfig) {
    if cfg.connect_code.is_empty() {
        return;
    }
    thread::Builder::new()
        .name("mcp-relay-unregister".into())
        .spawn(move || {
            let endpoint = format!("{}?key={}", cfg.register_endpoint(), cfg.connect_code);
            let body = serde_json::json!({ "key": cfg.connect_code }).to_string();
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(RELAY_DELETE_TIMEOUT))
                .http_status_as_error(false)
                .build()
                .into();
            if let Ok(req) = ureq::http::Request::builder()
                .method("DELETE")
                .uri(&endpoint)
                .header("Content-Type", "application/json")
                .body(body)
            {
                let _ = agent.run(req);
            }
        })
        .ok();
}

fn register_tunnel() -> Result<(String, u16, String, usize), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .into();
    let mut last_err = String::new();
    for (host, endpoint) in [
        ("localtunnel.me", "https://localtunnel.me/?new"),
        ("loca.lt", "https://loca.lt/?new"),
    ] {
        match agent.get(endpoint).call() {
            Ok(mut resp) => {
                let body: serde_json::Value = resp
                    .body_mut()
                    .read_json()
                    .map_err(|e| format!("Invalid tunnel response: {e}"))?;
                let url = body
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Tunnel response missing url".to_string())?
                    .to_string();
                let port = body
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .ok_or_else(|| "Tunnel response missing port".to_string())?;
                let max_conn = body
                    .get("max_conn_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(4) as usize;
                return Ok((host.to_string(), port, url, max_conn));
            }
            Err(e) => {
                last_err = format!("{endpoint}: {e}");
            }
        }
    }
    Err(format!("Could not open public tunnel ({last_err})"))
}

fn bridge_once(mut remote: TcpStream, local_port: u16, stop: &AtomicBool) -> io::Result<()> {
    use std::io::{Read, Write};
    // Wait for the first bytes from the remote client before connecting to the local MCP server.
    // Connecting eagerly causes the local HTTP server to time out idle pool sockets and drop the tunnel (503).
    let _ = remote.set_read_timeout(Some(Duration::from_millis(500)));
    let mut first = [0u8; 4096];
    let first_n = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match remote.read(&mut first) {
            Ok(0) => return Ok(()),
            Ok(n) => break n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(e),
        }
    };
    let _ = remote.set_read_timeout(None);
    let mut local = TcpStream::connect(("127.0.0.1", local_port))?;
    let _ = local.set_nodelay(true);
    local.write_all(&first[..first_n])?;
    let mut r_in = remote.try_clone()?;
    let mut l_out = local.try_clone()?;
    let mut l_in = local;
    let mut r_out = remote;
    let t = thread::spawn(move || {
        let _ = io::copy(&mut r_in, &mut l_out);
        let _ = l_out.shutdown(std::net::Shutdown::Write);
    });
    if !stop.load(Ordering::Relaxed) {
        let _ = io::copy(&mut l_in, &mut r_out);
        let _ = r_out.shutdown(std::net::Shutdown::Write);
    }
    let _ = t.join();
    Ok(())
}
