//! Stage 1 native client for the OpenCode v2 HTTP API (checked against the
//! live `/openapi.json` on OpenCode v2.6.7).
//!
//! Only a loopback server is accepted, redirects are never followed, and
//! credentials stay in the request's Basic Authorization header (never in
//! URLs, logs or error messages). Later stages build the event stream,
//! messages, permissions and server lifecycle on top of this client.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value as J;

use super::exec::base64;

/// OpenCode's default `serve` port.
pub const DEFAULT_PORT: u16 = 4096;
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:4096";
pub const DEFAULT_USERNAME: &str = "opencode";
/// Cap API responses so a broken server can't exhaust the app's memory.
const MAX_RESPONSE: u64 = 8 * 1024 * 1024;

/// Authentication for the OpenCode server. `None` for an unauthenticated
/// localhost server; `Basic` when `OPENCODE_SERVER_PASSWORD` is set.
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub enum Auth {
    #[default]
    None,
    Basic {
        username: String,
        password: String,
    },
}

impl Auth {
    /// HTTP Basic with OpenCode's conventional `opencode` username.
    pub fn basic(password: impl Into<String>) -> Self {
        Auth::Basic {
            username: DEFAULT_USERNAME.into(),
            password: password.into(),
        }
    }

    fn header(&self) -> Option<String> {
        match self {
            Auth::None => None,
            Auth::Basic { username, password } => Some(format!(
                "Basic {}",
                base64(format!("{username}:{password}").as_bytes())
            )),
        }
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::None => f.write_str("Auth::None"),
            Auth::Basic { username, .. } => f
                .debug_struct("Auth::Basic")
                .field("username", username)
                .field("password", &"[redacted]")
                .finish(),
        }
    }
}

/// Everything needed to reach one local OpenCode server.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct Config {
    pub base_url: String,
    pub auth: Auth,
    pub timeout: Duration,
    pub max_response_bytes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            base_url: DEFAULT_BASE_URL.into(),
            auth: Auth::None,
            timeout: Duration::from_secs(15),
            max_response_bytes: MAX_RESPONSE,
        }
    }
}

impl Config {
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Self {
        Config {
            base_url: base_url.into(),
            auth,
            ..Default::default()
        }
    }

    /// Allows only plain HTTP on a loopback address: the server must never be
    /// exposed publicly, and Basic credentials must never leave the device.
    pub fn validate(&self) -> Result<(), Error> {
        let rest = self.base_url.strip_prefix("http://").ok_or_else(|| {
            Error::Config(
                "OpenCode server URL must start with http:// on a loopback address".into(),
            )
        })?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty()
            || authority.contains('@')
            || rest.contains('?')
            || rest.contains('#')
        {
            return Err(Error::Config(
                "OpenCode server URL must be a bare loopback http://host:port".into(),
            ));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>()
                    .map_err(|_| Error::Config("Invalid OpenCode server port".into()))?,
            ),
            None => (authority, DEFAULT_PORT),
        };
        if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
            return Err(Error::Config(
                "OpenCode server must be bound to localhost (127.0.0.1)".into(),
            ));
        }
        if port == 0 {
            return Err(Error::Config("OpenCode server port must not be 0".into()));
        }
        Ok(())
    }

    fn root(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }
}

/// Every way talking to OpenCode can fail, with the HTTP details intact.
#[derive(Debug)]
pub enum Error {
    /// Bad or unsafe client configuration (non-loopback URL, bad port, …).
    Config(String),
    /// Server not running, connection lost, timeout, or malformed URL.
    Transport(String),
    /// Non-2xx response; `kind` is OpenCode's `_tag` when it sent one.
    Http {
        status: u16,
        kind: Option<String>,
        message: String,
        field: Option<String>,
    },
    /// A 2xx response did not have the expected JSON shape.
    Decode(String),
    /// The server answered, but its API version is not the v2 API this client speaks.
    UnsupportedVersion(String),
}

impl Error {
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Http { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Error::Http { status: 401, .. })
    }

    pub fn is_transport(&self) -> bool {
        matches!(self, Error::Transport(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(m) => write!(f, "OpenCode configuration: {m}"),
            Error::Transport(m) => write!(f, "OpenCode server unreachable: {m}"),
            Error::Http {
                status,
                kind,
                message,
                field,
            } => {
                write!(f, "OpenCode HTTP {status}")?;
                if let Some(kind) = kind {
                    write!(f, " ({kind})")?;
                }
                write!(f, ": {message}")?;
                if let Some(field) = field {
                    write!(f, " [{field}]")?;
                }
                Ok(())
            }
            Error::Decode(m) => write!(f, "OpenCode response: {m}"),
            Error::UnsupportedVersion(v) => {
                write!(
                    f,
                    "Unsupported OpenCode API version {v}; this client speaks the v2 API"
                )
            }
        }
    }
}

impl std::error::Error for Error {}

/// `GET /api/info` (flat `ServerInfo`, not wrapped in `{data: …}`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct ServerInfo {
    pub version: String,
    pub pid: u64,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub paths: ServerPaths,
    #[serde(default)]
    pub capabilities: Option<ServerCapabilities>,
}

impl ServerInfo {
    /// Major version of the server's version string (`"2.6.7"` → `2`).
    pub fn major_version(&self) -> Option<u32> {
        self.version.split(['.', '-', '+']).next()?.parse().ok()
    }

    /// OpenCode v2's `/api/*` routes are what this client implements.
    pub fn supports_v2_api(&self) -> bool {
        self.major_version() == Some(2)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct ServerPaths {
    #[serde(default)]
    pub tmp: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    #[serde(default)]
    pub persistent_pty: Option<bool>,
}

/// `GET /api/session` filters and pagination.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionList {
    /// Newest `limit` sessions (server default: 50).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<Order>,
    /// Case-insensitive title match (`%` and `_` are wildcards).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(rename = "parentID", skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
    /// Opaque cursor from a previous page; carries that page's filters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    Asc,
    Desc,
}

/// `parentID` query value: a session id, or `"null"` for root sessions only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParentFilter {
    Id(String),
    Root,
}

impl Serialize for ParentFilter {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            ParentFilter::Id(id) => s.serialize_str(id),
            ParentFilter::Root => s.serialize_str("null"),
        }
    }
}

/// Body of `POST /api/session`. An empty body creates a session in the
/// server's working directory.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSession {
    /// If a session with this id already exists, it is returned unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "parentID", skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<J>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<J>,
}

impl CreateSession {
    /// Scopes the new session to an absolute project directory.
    pub fn in_directory(directory: impl Into<String>) -> Self {
        CreateSession {
            location: Some(Location {
                directory: directory.into(),
            }),
            ..Default::default()
        }
    }
}

/// One page of `GET /api/session`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SessionPage {
    pub data: Vec<SessionInfo>,
    #[serde(default)]
    pub cursor: Option<PageCursor>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct PageCursor {
    #[serde(default)]
    pub previous: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
}

/// `Session.Info` from the OpenCode API.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(rename = "projectID")]
    pub project_id: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<ModelRef>,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub tokens: TokenUsage,
    #[serde(default)]
    pub outcome: Option<String>,
    pub time: SessionTime,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(default)]
    pub location: Location,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    pub id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(default)]
    pub variant: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Location {
    pub directory: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct TokenUsage {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub reasoning: f64,
    #[serde(default)]
    pub cache: TokenCache,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct TokenCache {
    #[serde(default)]
    pub read: f64,
    #[serde(default)]
    pub write: f64,
}

/// Timestamps in Unix milliseconds.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SessionTime {
    pub created: f64,
    pub updated: f64,
    #[serde(default)]
    pub busy: Option<f64>,
    #[serde(default)]
    pub idle: Option<f64>,
    #[serde(default)]
    pub viewed: Option<f64>,
    #[serde(default)]
    pub archived: Option<f64>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct DataEnvelope<T> {
    data: T,
}

/// Synchronous HTTP client for the local OpenCode v2 server.
#[derive(Clone, Debug)]
pub struct Client {
    config: Config,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(config: Config) -> Result<Self, Error> {
        config.validate()?;
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Client { config, agent })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// `GET /api/info`. Use `check_supported` to reject older API versions.
    pub fn info(&self) -> Result<ServerInfo, Error> {
        self.get_json("/api/info")
    }

    /// `GET /api/info`, plus a v2 API version check.
    pub fn check_supported(&self) -> Result<ServerInfo, Error> {
        let info = self.info()?;
        if !info.supports_v2_api() {
            return Err(Error::UnsupportedVersion(info.version));
        }
        Ok(info)
    }

    /// `GET /api/session`. Pass `SessionList::default()` for the newest 50.
    pub fn list_sessions(&self, query: &SessionList) -> Result<SessionPage, Error> {
        let qs = serde_urlencode(query)?;
        let path = if qs.is_empty() {
            "/api/session".into()
        } else {
            format!("/api/session?{qs}")
        };
        self.get_json(&path)
    }

    /// `POST /api/session` → `Session.Info` (unwrapped from `{data: …}`).
    pub fn create_session(&self, params: &CreateSession) -> Result<SessionInfo, Error> {
        let body = serde_json::to_vec(params).map_err(|e| Error::Config(e.to_string()))?;
        let bytes = self.send("POST", "/api/session", Some(body))?;
        let envelope: DataEnvelope<SessionInfo> = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Decode(format!("session.create: {e}")))?;
        Ok(envelope.data)
    }

    /// Sends a prompt to an existing OpenCode session.
    /// `POST /api/session/{sessionID}/prompt`
    pub fn prompt(&self, session_id: &str, text: &str) -> Result<J, Error> {
        if session_id.is_empty() || text.trim().is_empty() {
            return Err(Error::Config("Session ID and prompt text must not be empty".into()));
        }

        let id: String = session_id.bytes().map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        }).collect();

        let body = serde_json::to_vec(&serde_json::json!({ "text": text }))
            .map_err(|e| Error::Config(e.to_string()))?;
        let path = format!("/api/session/{id}/prompt");
        let bytes = self.send("POST", &path, Some(body))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| Error::Decode(format!("session.prompt: {e}")))
    }

    fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let bytes = self.send("GET", path, None)?;
        serde_json::from_slice(&bytes).map_err(|e| Error::Decode(format!("{path}: {e}")))
    }

    fn send(&self, method: &str, path: &str, body: Option<Vec<u8>>) -> Result<Vec<u8>, Error> {
        let url = format!("{}{path}", self.config.root());
        let auth = self.config.auth.header();

        let mut response = match method {
            "GET" => {
                let mut req = self.agent.get(&url);
                if let Some(header) = auth.as_deref() {
                    req = req.header("Authorization", header);
                }
                req.call()
            }
            "POST" => {
                let mut req = self.agent.post(&url);
                if let Some(header) = auth.as_deref() {
                    req = req.header("Authorization", header);
                }
                req = req.header("Content-Type", "application/json");
                match body {
                    Some(payload) => req.send(payload),
                    None => req.send_empty(),
                }
            }
            other => return Err(Error::Config(format!("Unsupported HTTP method {other}"))),
        }
        .map_err(|e| Error::Transport(format!("{method} {path}: {e}")))?;

        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(self.config.max_response_bytes)
            .read_to_vec()
            .map_err(|e| Error::Transport(format!("{method} {path}: reading response: {e}")))?;

        if !(200..300).contains(&status) {
            return Err(api_error(status, &bytes));
        }
        Ok(bytes)
    }
}

/// `serde_urlencoded` isn't a direct dependency; OpenCode query values are
/// simple strings and numbers, so a small encoder covers `SessionList`.
fn serde_urlencode(query: &SessionList) -> Result<String, Error> {
    let value = serde_json::to_value(query).map_err(|e| Error::Config(e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| Error::Config("query must be an object".into()))?;
    let mut parts = Vec::new();
    for (key, val) in obj {
        let s = match val {
            J::Null => continue,
            J::String(s) => s.clone(),
            J::Bool(b) => b.to_string(),
            J::Number(n) => n.to_string(),
            _ => return Err(Error::Config(format!("Unsupported query value for {key}"))),
        };
        parts.push(format!("{}={}", pct(&key), pct(&s)));
    }
    Ok(parts.join("&"))
}

fn pct(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
    out
}

fn api_error(status: u16, bytes: &[u8]) -> Error {
    let raw = String::from_utf8_lossy(bytes);
    let trimmed = raw.trim();
    let detail: String = trimmed.chars().take(300).collect();
    if let Ok(v) = serde_json::from_slice::<J>(bytes) {
        let kind = v.get("_tag").and_then(|t| t.as_str()).map(str::to_owned);
        let message = v
            .get("message")
            .or_else(|| v.get("error"))
            .and_then(|m| m.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if detail.is_empty() {
                    "Request failed".into()
                } else {
                    detail
                }
            });
        let field = v.get("field").and_then(|f| f.as_str()).map(str::to_owned);
        return Error::Http {
            status,
            kind,
            message,
            field,
        };
    }
    Error::Http {
        status,
        kind: None,
        message: if detail.is_empty() {
            "Request failed".into()
        } else {
            detail
        },
        field: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Minimal single-request HTTP server: no extra test dependencies.
    fn mock_server(
        status: u16,
        body: &'static str,
    ) -> (String, String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let reason = match status {
                200 => "OK",
                401 => "Unauthorized",
                _ => "Error",
            };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            let _ = stream.flush();
            req
        });
        (
            format!("http://{addr}"),
            format!("http://127.0.0.1:{}", addr.port()),
            handle,
        )
    }

    #[test]
    fn config_allows_only_loopback_http() {
        assert!(Config::new("http://127.0.0.1:4096", Auth::None)
            .validate()
            .is_ok());
        assert!(Config::new("http://localhost", Auth::None)
            .validate()
            .is_ok());
        assert!(Config::new("http://[::1]:4096", Auth::None)
            .validate()
            .is_ok());
        assert!(Config::new("https://127.0.0.1:4096", Auth::None)
            .validate()
            .is_err());
        assert!(Config::new("http://192.168.1.5:4096", Auth::None)
            .validate()
            .is_err());
        assert!(Config::new("http://user:pass@127.0.0.1:4096", Auth::None)
            .validate()
            .is_err());
        assert!(Config::new("http://127.0.0.1:4096/evil", Auth::None)
            .validate()
            .is_err());
        assert!(Config::new("http://127.0.0.1:0", Auth::None)
            .validate()
            .is_err());
    }

    #[test]
    fn auth_header_and_debug_redact_password() {
        assert_eq!(Auth::None.header(), None);
        assert_eq!(
            Auth::basic("secret").header().as_deref(),
            Some("Basic b3BlbmNvZGU6c2VjcmV0")
        );
        let dbg = format!("{:?}", Auth::basic("secret"));
        assert!(dbg.contains("[redacted]") && !dbg.contains("secret"));
    }

    #[test]
    fn info_and_session_payloads_parse() {
        let info: ServerInfo = serde_json::from_str(
            r#"{"version":"2.6.7","pid":9252,"hostname":"localhost","urls":["http://127.0.0.1:14196"],"paths":{"tmp":"/tmp"},"capabilities":{"persistentPty":true}}"#,
        ).unwrap();
        assert_eq!(info.version, "2.6.7");
        assert!(info.supports_v2_api());
        assert_eq!(info.capabilities.unwrap().persistent_pty, Some(true));
        assert!(!ServerInfo {
            version: "1.2.3".into(),
            ..Default::default()
        }
        .supports_v2_api());

        let page: SessionPage = serde_json::from_str(
            r#"{"data":[{"id":"ses_1","projectID":"p1","cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1.0,"updated":2.0},"title":" hi ","location":{"directory":"/proj"}}],"cursor":{"next":"abc","previous":null}}"#,
        ).unwrap();
        assert_eq!(page.data.len(), 1);
        assert_eq!(page.data[0].id, "ses_1");
        assert_eq!(page.data[0].title.as_deref(), Some(" hi "));
        assert_eq!(page.cursor.unwrap().next.as_deref(), Some("abc"));

        let envelope: DataEnvelope<SessionInfo> = serde_json::from_str(
            r#"{"data":{"id":"ses_2","projectID":"p1","cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1.0,"updated":1.0},"location":{"directory":"/proj"}}}"#,
        ).unwrap();
        assert_eq!(envelope.data.id, "ses_2");
    }

    #[test]
    fn list_query_uses_opencode_names() {
        let q = SessionList {
            limit: Some(20),
            order: Some(Order::Desc),
            parent: Some(ParentFilter::Root),
            search: Some("a b".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_urlencode(&q).unwrap(),
            "limit=20&order=desc&search=a%20b&parentID=null"
        );
        assert_eq!(serde_urlencode(&SessionList::default()).unwrap(), "");
    }

    #[test]
    fn info_request_sends_basic_auth() {
        let (url, _, handle) = mock_server(
            200,
            r#"{"version":"2.6.7","pid":1,"urls":[],"paths":{"tmp":"/tmp"}}"#,
        );
        let client = Client::new(Config::new(url, Auth::basic("pw"))).unwrap();
        let info = client.check_supported().unwrap();
        assert_eq!(info.version, "2.6.7");
        let req = handle.join().unwrap();
        assert!(req.starts_with("GET /api/info HTTP/1.1"));
        assert!(req.contains("authorization: Basic b3BlbmNvZGU6cHc="));
    }

    #[test]
    fn create_session_sends_body_and_unwraps_data() {
        let body = r#"{"data":{"id":"ses_new","projectID":"p1","cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1.0,"updated":1.0},"location":{"directory":"/proj"}}}"#;
        let (url, _, handle) = mock_server(200, body);
        let client = Client::new(Config::new(url, Auth::basic("pw"))).unwrap();
        let session = client
            .create_session(&CreateSession::in_directory("/proj"))
            .unwrap();
        assert_eq!(session.id, "ses_new");
        assert_eq!(session.location.directory, "/proj");
        let req = handle.join().unwrap();
        assert!(req.starts_with("POST /api/session HTTP/1.1"));
        assert!(req.contains(r#""location":{"directory":"/proj"}"#));
        assert!(req.contains("authorization: Basic "));
    }

    #[test]
    fn list_sessions_sends_query() {
        let (url, _, handle) = mock_server(200, r#"{"data":[],"cursor":{}}"#);
        let client = Client::new(Config::new(&url, Auth::None)).unwrap();
        let q = SessionList {
            limit: Some(5),
            ..Default::default()
        };
        let page = client.list_sessions(&q).unwrap();
        assert!(page.data.is_empty());
        assert!(handle
            .join()
            .unwrap()
            .starts_with("GET /api/session?limit=5 HTTP/1.1"));
    }

    #[test]
    fn typed_http_error_and_unsupported_version() {
        let (url, _, handle) = mock_server(
            401,
            r#"{"_tag":"UnauthorizedError","message":"Invalid password"}"#,
        );
        let client = Client::new(Config::new(url, Auth::basic("bad"))).unwrap();
        let err = client.info().unwrap_err();
        assert!(err.is_unauthorized());
        assert_eq!(err.status(), Some(401));
        assert_eq!(
            err.to_string(),
            "OpenCode HTTP 401 (UnauthorizedError): Invalid password"
        );
        handle.join().unwrap();

        let (url, _, handle) = mock_server(
            200,
            r#"{"version":"1.9.0","pid":1,"urls":[],"paths":{"tmp":"/tmp"}}"#,
        );
        let client = Client::new(Config::new(url, Auth::None)).unwrap();
        assert!(matches!(
            client.check_supported(),
            Err(Error::UnsupportedVersion(_))
        ));
        handle.join().unwrap();
    }
}
