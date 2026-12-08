//! Discord Social SDK Rich Presence + Android OAuth2 PKCE integration
//! (`RustudioAndroid - <Place Name>`).
//!
//! On Android, dynamically loads `libdiscord_partner_sdk.so` (bundled from the
//! Discord Social SDK AAR) via `dlopen`/`dlsym` using the exact C ABI from
//! `cdiscord.h`, so desktop builds and `cargo check` have zero link-time
//! dependency on the proprietary binary.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Public Discord Application ID for Rustudio Android.
pub const DISCORD_APP_ID: u64 = 1579421691728363603;

const CALLBACK_POLL_ACTIVE: Duration = Duration::from_millis(75);
const CALLBACK_POLL_IDLE: Duration = Duration::from_millis(250);
const REPAINT_INTERVAL_ACTIVE: Duration = Duration::from_millis(80);
const REPAINT_INTERVAL_IDLE: Duration = Duration::from_millis(500);
const RP_RETRY_COOLDOWN: Duration = Duration::from_secs(3);

/// Fast post-connect verification delay: if the initial `UpdateRichPresence` call
/// right after `STATUS_READY` has not been acknowledged (e.g. silent Gateway drop
/// before the mobile session finishes binding), re-send after 3s instead of 60s.
pub const POST_CONNECT_VERIFY_DELAY: Duration = Duration::from_secs(3);

/// Maximum fast unconfirmed verification retries before falling back to the 60s
/// periodic refresh cadence.
pub const MAX_UNCONFIRMED_RP_RETRIES: u32 = 2;

/// Re-broadcast cached Rich Presence periodically while Ready (55s) so Discord never
/// drops presence during long 24/7 background stays or silent session resets.
pub const PRESENCE_REFRESH_INTERVAL: Duration = Duration::from_secs(55);

/// Maximum time to wait for an ACK on a Rich Presence / keepalive push while the SDK
/// still reports `STATUS_READY` before treating the socket as a zombie and forcing a
/// clean reconnect (works 24/7 in steady background as well as post-resume).
pub const HEARTBEAT_ACK_TIMEOUT: Duration = Duration::from_secs(12);

/// If consecutive `tick()` calls are separated by at least this gap (e.g. Android
/// backgrounding or Doze), treat it as an app resume and immediately re-push
/// presence / wake any pending reconnect timer.
pub const RESUME_GAP_THRESHOLD: Duration = Duration::from_secs(10);

/// Watchdog timeout for a stuck `Connecting` attempt (half-open TCP / NAT drop).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

/// Watchdog timeout for a stuck `RefreshingToken` / `UpdatingToken` SDK call.
pub const TOKEN_OP_TIMEOUT: Duration = Duration::from_secs(20);

/// How often to check token expiry while connected to proactively refresh before expiry.
pub const TOKEN_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Consecutive `UpdateRichPresence` failures while SDK reports Ready before forcing
/// a clean disconnect + reconnect (breaks zombie sessions).
pub const MAX_CONSECUTIVE_RP_FAILURES: u32 = 3;

/// Capped exponential backoff schedule (seconds) for auto-reconnect.
/// Retries indefinitely at the cap (30s) while Discord RPC is enabled and tokens exist.
pub const RECONNECT_BACKOFF_SECS: &[u64] = &[2, 4, 8, 15, 30];

/// Maximum time to wait in `AuthState::Authorizing` before assuming the user
/// dismissed Custom Tabs / Discord without completing authorization.
pub const AUTH_TIMEOUT: Duration = Duration::from_secs(120);

/// Proactively refresh OAuth2 access tokens well before nominal expiry (10 minutes)
/// so 24/7 background sessions survive Android Doze and brief network drops without expiring.
pub const TOKEN_EXPIRY_MARGIN_SECS: u64 = 600;

/// Discord `Discord_Client_Status` enum values from `cdiscord.h`.
pub const STATUS_DISCONNECTED: i32 = 0;
pub const STATUS_CONNECTING: i32 = 1;
pub const STATUS_CONNECTED: i32 = 2;
pub const STATUS_READY: i32 = 3;
pub const STATUS_RECONNECTING: i32 = 4;
pub const STATUS_DISCONNECTING: i32 = 5;
pub const STATUS_HTTP_WAIT: i32 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthState {
    NotConnected,
    Authorizing,
    ExchangingToken,
    RefreshingToken,
    UpdatingToken,
    Connecting,
    Connected,
    Error(String),
}

impl AuthState {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            AuthState::Authorizing
                | AuthState::ExchangingToken
                | AuthState::RefreshingToken
                | AuthState::UpdatingToken
                | AuthState::Connecting
        )
    }

    pub fn label(&self) -> String {
        match self {
            AuthState::Connected => "Connected".to_string(),
            AuthState::Authorizing | AuthState::ExchangingToken => "Authorizing...".to_string(),
            AuthState::RefreshingToken | AuthState::UpdatingToken | AuthState::Connecting => {
                "Connecting...".to_string()
            }
            AuthState::NotConnected => "Not connected".to_string(),
            AuthState::Error(msg) => {
                if msg.is_empty() {
                    "Connection error".to_string()
                } else {
                    format!("Error: {msg}")
                }
            }
        }
    }

    pub fn poll_interval(&self) -> Duration {
        if self.is_busy() {
            CALLBACK_POLL_ACTIVE
        } else {
            CALLBACK_POLL_IDLE
        }
    }
}

/// Returns `true` if `access_token` is non-empty and still has at least
/// `TOKEN_EXPIRY_MARGIN_SECS` remaining before `expires_at` (UNIX seconds).
pub fn is_token_valid(access_token: &str, expires_at: u64, now_secs: u64) -> bool {
    !access_token.is_empty() && expires_at > now_secs.saturating_add(TOKEN_EXPIRY_MARGIN_SECS)
}

/// Computes the absolute UNIX-seconds expiry timestamp from an OAuth `expires_in`.
pub fn compute_expires_at(now_secs: u64, expires_in: i32) -> u64 {
    if expires_in <= 0 {
        0
    } else {
        now_secs.saturating_add(expires_in as u64)
    }
}

/// Computes the capped exponential backoff delay for auto-reconnect attempt `attempt`
/// (0-indexed: `2s -> 4s -> 8s -> 15s -> 30s`, capped at 30s indefinitely).
pub fn reconnect_backoff(attempt: u32) -> Duration {
    let idx = (attempt as usize).min(RECONNECT_BACKOFF_SECS.len() - 1);
    Duration::from_secs(RECONNECT_BACKOFF_SECS[idx])
}

/// Returns `true` when an OAuth / token error indicates permanently revoked or
/// invalid credentials (requiring user re-authorization), as opposed to a transient
/// network, DNS, TLS, timeout, or 5xx error where saved tokens must be preserved.
pub fn is_permanent_token_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("invalid_grant")
        || lower.contains("invalid_token")
        || lower.contains("unauthorized")
        || lower.contains("revoked")
        || lower.contains("invalid_client")
        || lower.contains("invalid refresh")
        || lower.contains("code 401")
        || lower.contains("http 401")
}

/// Reconnect strategy derived from a Discord Gateway close code or SDK error detail.
///
/// The background worker never permanently exits on Gateway close codes while a
/// refresh token is available; auth close codes (`4004` / HTTP `401`) immediately
/// force an OAuth2 refresh before reconnecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayCloseAction {
    /// Transient transport/network drop or resumable close code: reconnect with `RESUME`.
    ResumeReconnect,
    /// Non-resumable session close code (e.g. `4007`, `4009`, `4010..=4014`):
    /// perform a clean fresh `IDENTIFY` reconnect without giving up.
    FreshReconnect,
    /// Authentication failure (`4004` / `401`): force an immediate OAuth2 token refresh
    /// and reconnect (only permanent refresh-token revocation stops retries).
    ForceTokenRefreshAndReconnect,
}

/// Classifies a Discord Gateway close code / SDK error detail into its 24/7 recovery policy.
pub fn classify_gateway_close_code(close_code: i32) -> GatewayCloseAction {
    match close_code {
        4004 | 401 => GatewayCloseAction::ForceTokenRefreshAndReconnect,
        4007 | 4009 | 4010..=4014 => GatewayCloseAction::FreshReconnect,
        _ => GatewayCloseAction::ResumeReconnect,
    }
}

fn has_saved_tokens(tokens: &rustudio_core::rustudio_settings::DiscordTokens) -> bool {
    !tokens.discord_access_token.is_empty() || !tokens.discord_refresh_token.is_empty()
}

/// Formats a Discord username (and display name when distinct) for storage and UI.
pub fn format_connected_user(username: &str, display_name: &str) -> Option<String> {
    let u = username.trim().trim_start_matches('@');
    let d = display_name.trim();
    if u.is_empty() {
        if d.is_empty() {
            None
        } else {
            Some(d.to_string())
        }
    } else if !d.is_empty() && !d.eq_ignore_ascii_case(u) {
        Some(format!("{d} (@{u})"))
    } else {
        Some(u.to_string())
    }
}

fn format_user_mention(user: &str) -> String {
    if user.starts_with('@') || user.contains("(@") {
        user.to_string()
    } else {
        format!("@{user}")
    }
}

#[cfg(target_os = "android")]
fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum TokenExchangeOutcome {
    Ok {
        access_token: String,
        refresh_token: String,
        expires_in: i32,
    },
    Err(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum SdkAction {
    UpdateToken(String),
    RefreshToken(String),
    Connect,
    Disconnect,
    ExchangeCode {
        code: String,
        redirect_uri: String,
        verifier: String,
    },
    PushPresence {
        details: String,
        state: String,
        start_ms: u64,
    },
    QueryCurrentUser,
}

#[allow(dead_code)]
#[derive(Default)]
struct SharedState {
    #[cfg(target_os = "android")]
    result_fns: Option<ffi::ResultFns>,
    sdk_status: i32,
    last_sdk_error: Option<String>,
    last_sdk_error_detail: i32,
    /// Set by `on_status_changed` whenever SDK status changes, so fast internal
    /// reconnects between UI ticks still trigger an immediate Rich Presence re-push.
    status_transitioned: bool,
    /// Set by `on_status_changed` whenever SDK enters `STATUS_DISCONNECTED`.
    saw_disconnected: bool,
    pending_auth: Option<Result<(String, String), String>>,
    pending_token: Option<TokenExchangeOutcome>,
    pending_update_token: Option<Result<(), String>>,
    rp_failed: bool,
    rp_succeeded: bool,
}

static GLOBAL_RESUME_EPOCH: AtomicU64 = AtomicU64::new(0);
#[allow(dead_code)]
static ANDROID_SERVICE_ACTIVE: AtomicBool = AtomicBool::new(false);
static WORKER_WAKE: OnceLock<Mutex<Option<Arc<(Mutex<WorkerShared>, Condvar)>>>> = OnceLock::new();

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct WorkerSnapshot {
    state: AuthState,
    connected_user: Option<String>,
    active: bool,
    rp_confirmed: bool,
    bootstrapped_tokens: bool,
    next_reconnect_at: Option<Instant>,
}

impl Default for WorkerSnapshot {
    fn default() -> Self {
        Self {
            state: AuthState::NotConnected,
            connected_user: None,
            active: false,
            rp_confirmed: false,
            bootstrapped_tokens: false,
            next_reconnect_at: None,
        }
    }
}

#[allow(dead_code)]
struct WorkerShared {
    enabled: bool,
    details: String,
    state_text: String,
    session_start_ms: u64,
    input_dirty: bool,
    resume_requested: bool,
    pending_authorize: bool,
    pending_clear: bool,
    shutdown: bool,
    snapshot: WorkerSnapshot,
    notices: VecDeque<(bool, String)>,
}

#[cfg(target_os = "android")]
struct WorkerHandle {
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Global hook callable from Android JNI lifecycle (`onResume`) to immediately
/// nudge the Discord RPC background worker to verify socket liveness and
/// re-assert Rich Presence without waiting for the UI render loop.
pub fn notify_app_resumed_global() {
    GLOBAL_RESUME_EPOCH.fetch_add(1, Ordering::SeqCst);
    if let Some(lock) = WORKER_WAKE.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(pair) = guard.as_ref() {
                if let Ok(mut w) = pair.0.lock() {
                    w.resume_requested = true;
                }
                pair.1.notify_all();
            }
        }
    }
}

/// Global hook callable from Android `ConnectivityManager.NetworkCallback` JNI
/// whenever Wi-Fi ↔ cellular switches or connectivity recovers. Immediately wakes
/// the background worker, cancels any long reconnect backoff, and probes socket
/// liveness so the 24/7 Gateway session recovers without waiting for timeouts.
pub fn notify_network_changed_global() {
    notify_app_resumed_global();
}

/// Stop presence when the user removes the app task, without signing out.
pub fn notify_app_closed_global() {
    if let Some(lock) = WORKER_WAKE.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(pair) = guard.as_ref() {
                if let Ok(mut w) = pair.0.lock() {
                    w.enabled = false;
                    w.pending_authorize = false;
                    w.pending_clear = true;
                    w.input_dirty = true;
                }
                pair.1.notify_all();
            }
        }
    }
}


#[cfg(target_os = "android")]
mod ffi {
    use super::{SharedState, TokenExchangeOutcome};
    use std::ffi::{c_char, c_void};
    use std::sync::{Arc, Mutex};

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordString {
        pub ptr: *mut u8,
        pub size: usize,
    }

    impl DiscordString {
        pub fn from_bytes(bytes: &mut [u8]) -> Self {
            Self {
                ptr: bytes.as_mut_ptr(),
                size: bytes.len(),
            }
        }

        pub fn empty() -> Self {
            Self {
                ptr: std::ptr::null_mut(),
                size: 0,
            }
        }

        pub unsafe fn to_rust_string(self) -> String {
            if self.ptr.is_null() || self.size == 0 {
                return String::new();
            }
            let slice = std::slice::from_raw_parts(self.ptr, self.size);
            String::from_utf8_lossy(slice).into_owned()
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordClient {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordActivity {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordActivityAssets {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordActivityTimestamps {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    pub struct DiscordClientResult {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordAuthorizationCodeChallenge {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordAuthorizationCodeVerifier {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordAuthorizationArgs {
        pub opaque: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DiscordUserHandle {
        pub opaque: *mut c_void,
    }

    pub const ACTIVITY_TYPE_PLAYING: i32 = 0;
    pub const TOKEN_TYPE_BEARER: i32 = 1;
    pub const LOG_SEVERITY_INFO: i32 = 2;

    pub type FreeFn = Option<unsafe extern "C" fn(*mut c_void)>;

    pub type AuthorizationCb = Option<
        unsafe extern "C" fn(
            *mut DiscordClientResult,
            DiscordString,
            DiscordString,
            *mut c_void,
        ),
    >;

    pub type TokenExchangeCb = Option<
        unsafe extern "C" fn(
            *mut DiscordClientResult,
            DiscordString,
            DiscordString,
            i32,
            i32,
            DiscordString,
            *mut c_void,
        ),
    >;

    pub type UpdateTokenCb =
        Option<unsafe extern "C" fn(*mut DiscordClientResult, *mut c_void)>;

    pub type UpdateRichPresenceCb =
        Option<unsafe extern "C" fn(*mut DiscordClientResult, *mut c_void)>;

    pub type LogCb = Option<unsafe extern "C" fn(DiscordString, i32, *mut c_void)>;

    pub type OnStatusChangedCb = Option<unsafe extern "C" fn(i32, i32, i32, *mut c_void)>;

    #[derive(Clone, Copy)]
    pub struct ResultFns {
        pub free: unsafe extern "C" fn(*mut c_void),
        pub result_successful: unsafe extern "C" fn(*mut DiscordClientResult) -> bool,
        pub result_error: unsafe extern "C" fn(*mut DiscordClientResult, *mut DiscordString),
        pub result_error_code: unsafe extern "C" fn(*mut DiscordClientResult) -> i32,
    }

    impl ResultFns {
        pub unsafe fn format_error(self, result: *mut DiscordClientResult) -> String {
            if result.is_null() {
                return "null ClientResult".to_string();
            }
            let code = (self.result_error_code)(result);
            let mut ds = DiscordString::empty();
            (self.result_error)(result, &mut ds);
            let msg = ds.to_rust_string();
            if !ds.ptr.is_null() {
                (self.free)(ds.ptr as *mut c_void);
            }
            if msg.is_empty() {
                format!("error code {code}")
            } else if code != 0 {
                format!("{msg} (code {code})")
            } else {
                msg
            }
        }
    }

    pub struct Lib {
        _handle: *mut c_void,
        pub free: unsafe extern "C" fn(*mut c_void),
        pub run_callbacks: unsafe extern "C" fn(),

        pub client_init: unsafe extern "C" fn(*mut DiscordClient),
        pub client_drop: unsafe extern "C" fn(*mut DiscordClient),
        pub client_set_app_id: unsafe extern "C" fn(*mut DiscordClient, u64),
        pub client_add_log_callback:
            unsafe extern "C" fn(*mut DiscordClient, LogCb, FreeFn, *mut c_void, i32),
        pub client_set_status_changed_callback:
            unsafe extern "C" fn(*mut DiscordClient, OnStatusChangedCb, FreeFn, *mut c_void),
        pub client_get_default_presence_scopes: unsafe extern "C" fn(*mut DiscordString),
        pub client_create_auth_code_verifier:
            unsafe extern "C" fn(*mut DiscordClient, *mut DiscordAuthorizationCodeVerifier),
        pub client_authorize: unsafe extern "C" fn(
            *mut DiscordClient,
            *mut DiscordAuthorizationArgs,
            AuthorizationCb,
            FreeFn,
            *mut c_void,
        ),
        pub client_get_token: unsafe extern "C" fn(
            *mut DiscordClient,
            u64,
            DiscordString,
            DiscordString,
            DiscordString,
            TokenExchangeCb,
            FreeFn,
            *mut c_void,
        ),
        pub client_refresh_token: unsafe extern "C" fn(
            *mut DiscordClient,
            u64,
            DiscordString,
            TokenExchangeCb,
            FreeFn,
            *mut c_void,
        ),
        pub client_update_token: unsafe extern "C" fn(
            *mut DiscordClient,
            i32,
            DiscordString,
            UpdateTokenCb,
            FreeFn,
            *mut c_void,
        ),
        pub client_connect: unsafe extern "C" fn(*mut DiscordClient),
        pub client_disconnect: unsafe extern "C" fn(*mut DiscordClient),
        pub client_get_status: unsafe extern "C" fn(*mut DiscordClient) -> i32,
        pub client_update_rp: unsafe extern "C" fn(
            *mut DiscordClient,
            *mut DiscordActivity,
            UpdateRichPresenceCb,
            FreeFn,
            *mut c_void,
        ),
        pub client_clear_rp: unsafe extern "C" fn(*mut DiscordClient),

        pub auth_args_init: unsafe extern "C" fn(*mut DiscordAuthorizationArgs),
        pub auth_args_drop: unsafe extern "C" fn(*mut DiscordAuthorizationArgs),
        pub auth_args_set_client_id: unsafe extern "C" fn(*mut DiscordAuthorizationArgs, u64),
        pub auth_args_set_scopes:
            unsafe extern "C" fn(*mut DiscordAuthorizationArgs, DiscordString),
        pub auth_args_set_code_challenge: unsafe extern "C" fn(
            *mut DiscordAuthorizationArgs,
            *mut DiscordAuthorizationCodeChallenge,
        ),

        pub verifier_drop: unsafe extern "C" fn(*mut DiscordAuthorizationCodeVerifier),
        pub verifier_challenge: unsafe extern "C" fn(
            *mut DiscordAuthorizationCodeVerifier,
            *mut DiscordAuthorizationCodeChallenge,
        ),
        pub verifier_verifier:
            unsafe extern "C" fn(*mut DiscordAuthorizationCodeVerifier, *mut DiscordString),
        pub challenge_drop: unsafe extern "C" fn(*mut DiscordAuthorizationCodeChallenge),

        pub activity_init: unsafe extern "C" fn(*mut DiscordActivity),
        pub activity_drop: unsafe extern "C" fn(*mut DiscordActivity),
        pub activity_set_type: unsafe extern "C" fn(*mut DiscordActivity, i32),
        pub activity_set_state: unsafe extern "C" fn(*mut DiscordActivity, *mut DiscordString),
        pub activity_set_details: unsafe extern "C" fn(*mut DiscordActivity, *mut DiscordString),
        pub activity_set_timestamps:
            unsafe extern "C" fn(*mut DiscordActivity, *mut DiscordActivityTimestamps),
        pub activity_assets_init: Option<unsafe extern "C" fn(*mut DiscordActivityAssets)>,
        pub activity_assets_drop: Option<unsafe extern "C" fn(*mut DiscordActivityAssets)>,
        pub activity_assets_large_image: Option<unsafe extern "C" fn(*mut DiscordActivityAssets, *mut DiscordString)>,
        pub activity_assets_large_text: Option<unsafe extern "C" fn(*mut DiscordActivityAssets, *mut DiscordString)>,
        pub activity_set_assets: Option<unsafe extern "C" fn(*mut DiscordActivity, *mut DiscordActivityAssets)>,
        pub timestamps_init: unsafe extern "C" fn(*mut DiscordActivityTimestamps),
        pub timestamps_drop: unsafe extern "C" fn(*mut DiscordActivityTimestamps),
        pub timestamps_set_start: unsafe extern "C" fn(*mut DiscordActivityTimestamps, u64),

        // Optional current-user inspection symbols (missing symbols must never fail Lib::load).
        pub client_get_current_user_v2:
            Option<unsafe extern "C" fn(*mut DiscordClient, *mut DiscordUserHandle) -> bool>,
        pub user_handle_username:
            Option<unsafe extern "C" fn(*mut DiscordUserHandle, *mut DiscordString)>,
        pub user_handle_display_name:
            Option<unsafe extern "C" fn(*mut DiscordUserHandle, *mut DiscordString)>,
        pub user_handle_drop: Option<unsafe extern "C" fn(*mut DiscordUserHandle)>,

        pub result_fns: ResultFns,
    }

    // SAFETY: Discord Social SDK client is driven strictly from the UI thread in RustudioApp.
    unsafe impl Send for Lib {}

    unsafe fn sym<T>(handle: *mut c_void, name: &[u8]) -> Option<T> {
        let ptr = libc::dlsym(handle, name.as_ptr() as *const c_char);
        if ptr.is_null() {
            log::warn!(
                "discord_rpc: missing symbol {}",
                String::from_utf8_lossy(&name[..name.len().saturating_sub(1)])
            );
            None
        } else {
            Some(std::mem::transmute_copy(&ptr))
        }
    }

    impl Lib {
        pub fn load() -> Option<Self> {
            unsafe {
                let handle = libc::dlopen(
                    b"libdiscord_partner_sdk.so\0".as_ptr() as *const c_char,
                    libc::RTLD_NOW | libc::RTLD_GLOBAL,
                );
                if handle.is_null() {
                    log::info!("discord_rpc: libdiscord_partner_sdk.so not available");
                    return None;
                }
                let free = sym(handle, b"Discord_Free\0")?;
                let result_successful = sym(handle, b"Discord_ClientResult_Successful\0")?;
                let result_error = sym(handle, b"Discord_ClientResult_Error\0")?;
                let result_error_code = sym(handle, b"Discord_ClientResult_ErrorCode\0")?;
                Some(Self {
                    _handle: handle,
                    free,
                    run_callbacks: sym(handle, b"Discord_RunCallbacks\0")?,
                    client_init: sym(handle, b"Discord_Client_Init\0")?,
                    client_drop: sym(handle, b"Discord_Client_Drop\0")?,
                    client_set_app_id: sym(handle, b"Discord_Client_SetApplicationId\0")?,
                    client_add_log_callback: sym(handle, b"Discord_Client_AddLogCallback\0")?,
                    client_set_status_changed_callback: sym(
                        handle,
                        b"Discord_Client_SetStatusChangedCallback\0",
                    )?,
                    client_get_default_presence_scopes: sym(
                        handle,
                        b"Discord_Client_GetDefaultPresenceScopes\0",
                    )?,
                    client_create_auth_code_verifier: sym(
                        handle,
                        b"Discord_Client_CreateAuthorizationCodeVerifier\0",
                    )?,
                    client_authorize: sym(handle, b"Discord_Client_Authorize\0")?,
                    client_get_token: sym(handle, b"Discord_Client_GetToken\0")?,
                    client_refresh_token: sym(handle, b"Discord_Client_RefreshToken\0")?,
                    client_update_token: sym(handle, b"Discord_Client_UpdateToken\0")?,
                    client_connect: sym(handle, b"Discord_Client_Connect\0")?,
                    client_disconnect: sym(handle, b"Discord_Client_Disconnect\0")?,
                    client_get_status: sym(handle, b"Discord_Client_GetStatus\0")?,
                    client_update_rp: sym(handle, b"Discord_Client_UpdateRichPresence\0")?,
                    client_clear_rp: sym(handle, b"Discord_Client_ClearRichPresence\0")?,
                    auth_args_init: sym(handle, b"Discord_AuthorizationArgs_Init\0")?,
                    auth_args_drop: sym(handle, b"Discord_AuthorizationArgs_Drop\0")?,
                    auth_args_set_client_id: sym(
                        handle,
                        b"Discord_AuthorizationArgs_SetClientId\0",
                    )?,
                    auth_args_set_scopes: sym(handle, b"Discord_AuthorizationArgs_SetScopes\0")?,
                    auth_args_set_code_challenge: sym(
                        handle,
                        b"Discord_AuthorizationArgs_SetCodeChallenge\0",
                    )?,
                    verifier_drop: sym(handle, b"Discord_AuthorizationCodeVerifier_Drop\0")?,
                    verifier_challenge: sym(
                        handle,
                        b"Discord_AuthorizationCodeVerifier_Challenge\0",
                    )?,
                    verifier_verifier: sym(
                        handle,
                        b"Discord_AuthorizationCodeVerifier_Verifier\0",
                    )?,
                    challenge_drop: sym(handle, b"Discord_AuthorizationCodeChallenge_Drop\0")?,
                    activity_init: sym(handle, b"Discord_Activity_Init\0")?,
                    activity_drop: sym(handle, b"Discord_Activity_Drop\0")?,
                    activity_set_type: sym(handle, b"Discord_Activity_SetType\0")?,
                    activity_set_state: sym(handle, b"Discord_Activity_SetState\0")?,
                    activity_set_details: sym(handle, b"Discord_Activity_SetDetails\0")?,
                    activity_set_timestamps: sym(handle, b"Discord_Activity_SetTimestamps\0")?,
                    activity_assets_init: sym(handle, b"Discord_ActivityAssets_Init\0"),
                    activity_assets_drop: sym(handle, b"Discord_ActivityAssets_Drop\0"),
                    activity_assets_large_image: sym(handle, b"Discord_ActivityAssets_SetLargeImage\0"),
                    activity_assets_large_text: sym(handle, b"Discord_ActivityAssets_SetLargeText\0"),
                    activity_set_assets: sym(handle, b"Discord_Activity_SetAssets\0"),
                    timestamps_init: sym(handle, b"Discord_ActivityTimestamps_Init\0")?,
                    timestamps_drop: sym(handle, b"Discord_ActivityTimestamps_Drop\0")?,
                    timestamps_set_start: sym(handle, b"Discord_ActivityTimestamps_SetStart\0")?,
                    client_get_current_user_v2: sym(handle, b"Discord_Client_GetCurrentUserV2\0"),
                    user_handle_username: sym(handle, b"Discord_UserHandle_Username\0"),
                    user_handle_display_name: sym(handle, b"Discord_UserHandle_DisplayName\0"),
                    user_handle_drop: sym(handle, b"Discord_UserHandle_Drop\0"),
                    result_fns: ResultFns {
                        free,
                        result_successful,
                        result_error,
                        result_error_code,
                    },
                })
            }
        }
    }

    pub fn clone_shared_raw(shared: &Arc<Mutex<SharedState>>) -> *mut c_void {
        Arc::into_raw(Arc::clone(shared)) as *mut c_void
    }

    pub unsafe extern "C" fn free_shared_arc(ptr: *mut c_void) {
        if !ptr.is_null() {
            let _ = Arc::from_raw(ptr as *const Mutex<SharedState>);
        }
    }

    unsafe fn with_shared<F: FnOnce(&mut SharedState)>(user_data: *mut c_void, f: F) {
        if user_data.is_null() {
            return;
        }
        let arc_ref = &*(user_data as *const Mutex<SharedState>);
        if let Ok(mut guard) = arc_ref.lock() {
            f(&mut guard);
        }
    }

    pub unsafe extern "C" fn on_log(
        message: DiscordString,
        severity: i32,
        _user_data: *mut c_void,
    ) {
        let msg = message.to_rust_string();
        let trimmed = msg.trim();
        if trimmed.is_empty() {
            return;
        }
        match severity {
            1 => log::debug!("discord_sdk: {trimmed}"),
            2 => log::info!("discord_sdk: {trimmed}"),
            3 => log::warn!("discord_sdk: {trimmed}"),
            4 => log::error!("discord_sdk: {trimmed}"),
            _ => log::debug!("discord_sdk({severity}): {trimmed}"),
        }
    }

    pub unsafe extern "C" fn on_status_changed(
        status: i32,
        error: i32,
        error_detail: i32,
        user_data: *mut c_void,
    ) {
        log::info!(
            "discord_rpc: status changed -> status={status} error={error} detail={error_detail}"
        );
        with_shared(user_data, |st| {
            let prev = st.sdk_status;
            st.sdk_status = status;
            if prev != status {
                st.status_transitioned = true;
            }
            if status == super::STATUS_DISCONNECTED {
                st.saw_disconnected = true;
            }
            if error != 0 || error_detail != 0 {
                st.last_sdk_error = Some(format!("status error {error} (detail {error_detail})"));
                st.last_sdk_error_detail = error_detail;
            } else if status == super::STATUS_READY {
                st.last_sdk_error = None;
                st.last_sdk_error_detail = 0;
            }
        });
    }

    pub unsafe extern "C" fn on_authorize(
        result: *mut DiscordClientResult,
        code: DiscordString,
        redirect_uri: DiscordString,
        user_data: *mut c_void,
    ) {
        let code_s = code.to_rust_string();
        let redirect_s = redirect_uri.to_rust_string();
        with_shared(user_data, |st| {
            let Some(rf) = st.result_fns else {
                st.pending_auth = Some(Err("missing result fns".to_string()));
                return;
            };
            if !result.is_null() && (rf.result_successful)(result) {
                log::info!("discord_rpc: OAuth authorization succeeded, exchanging code");
                st.pending_auth = Some(Ok((code_s, redirect_s)));
            } else {
                let err = rf.format_error(result);
                log::warn!("discord_rpc: OAuth authorization failed: {err}");
                st.pending_auth = Some(Err(err));
            }
        });
    }

    pub unsafe extern "C" fn on_token_exchange(
        result: *mut DiscordClientResult,
        access_token: DiscordString,
        refresh_token: DiscordString,
        _token_type: i32,
        expires_in: i32,
        _scopes: DiscordString,
        user_data: *mut c_void,
    ) {
        let access_s = access_token.to_rust_string();
        let refresh_s = refresh_token.to_rust_string();
        with_shared(user_data, |st| {
            let Some(rf) = st.result_fns else {
                st.pending_token = Some(TokenExchangeOutcome::Err("missing result fns".to_string()));
                return;
            };
            if !result.is_null() && (rf.result_successful)(result) && !access_s.is_empty() {
                log::info!("discord_rpc: token exchange succeeded (expires_in={expires_in}s)");
                st.pending_token = Some(TokenExchangeOutcome::Ok {
                    access_token: access_s,
                    refresh_token: refresh_s,
                    expires_in,
                });
            } else {
                let err = rf.format_error(result);
                log::warn!("discord_rpc: token exchange failed: {err}");
                st.pending_token = Some(TokenExchangeOutcome::Err(err));
            }
        });
    }

    pub unsafe extern "C" fn on_update_token(
        result: *mut DiscordClientResult,
        user_data: *mut c_void,
    ) {
        with_shared(user_data, |st| {
            let Some(rf) = st.result_fns else {
                st.pending_update_token = Some(Err("missing result fns".to_string()));
                return;
            };
            if !result.is_null() && (rf.result_successful)(result) {
                log::info!("discord_rpc: UpdateToken succeeded");
                st.pending_update_token = Some(Ok(()));
            } else {
                let err = rf.format_error(result);
                log::warn!("discord_rpc: UpdateToken failed: {err}");
                st.pending_update_token = Some(Err(err));
            }
        });
    }

    pub unsafe extern "C" fn on_update_rp(
        result: *mut DiscordClientResult,
        user_data: *mut c_void,
    ) {
        with_shared(user_data, |st| {
            let Some(rf) = st.result_fns else {
                return;
            };
            if !result.is_null() && (rf.result_successful)(result) {
                log::debug!("discord_rpc: Rich Presence updated");
                st.rp_succeeded = true;
                st.rp_failed = false;
            } else {
                let err = rf.format_error(result);
                log::warn!("discord_rpc: UpdateRichPresence failed: {err}");
                st.rp_failed = true;
            }
        });
    }
}

pub struct DiscordRpc {
    #[cfg(target_os = "android")]
    lib: Option<ffi::Lib>,
    #[cfg(target_os = "android")]
    client: Option<ffi::DiscordClient>,
    #[cfg(target_os = "android")]
    load_attempted: bool,
    #[allow(dead_code)]
    shared: Arc<Mutex<SharedState>>,
    state: AuthState,
    connected_user: Option<String>,
    #[allow(dead_code)]
    user_queried: bool,
    #[allow(dead_code)]
    notified_connected: bool,
    ever_connected: bool,
    auth_started_at: Option<Instant>,
    state_entered_at: Instant,
    notices: VecDeque<(bool, String)>,
    #[allow(dead_code)]
    pending_code_verifier: Option<String>,
    #[allow(dead_code)]
    bootstrapped_tokens: bool,
    active: bool,
    needs_presence_repush: bool,
    last_details: String,
    last_state: String,
    last_poll: Instant,
    last_tick: Instant,
    last_rp_sent: Option<Instant>,
    unacked_since: Option<Instant>,
    #[allow(dead_code)]
    last_rp_fail: Option<Instant>,
    rp_confirmed: bool,
    unconfirmed_rp_retries: u32,
    consecutive_rp_failures: u32,
    reconnect_attempt: u32,
    next_reconnect_at: Option<Instant>,
    force_token_refresh: bool,
    last_token_check: Instant,
    #[allow(dead_code)]
    session_start_ms: u64,
    resume_requested: bool,
    resume_probe_active: bool,
    last_global_resume_epoch: u64,
    #[cfg(target_os = "android")]
    worker: Option<WorkerHandle>,
}

impl Default for DiscordRpc {
    fn default() -> Self {
        let now = Instant::now();
        let start_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            #[cfg(target_os = "android")]
            lib: None,
            #[cfg(target_os = "android")]
            client: None,
            #[cfg(target_os = "android")]
            load_attempted: false,
            shared: Arc::new(Mutex::new(SharedState::default())),
            state: AuthState::NotConnected,
            connected_user: None,
            user_queried: false,
            notified_connected: false,
            ever_connected: false,
            auth_started_at: None,
            state_entered_at: now,
            notices: VecDeque::new(),
            pending_code_verifier: None,
            bootstrapped_tokens: false,
            active: false,
            needs_presence_repush: false,
            last_details: String::new(),
            last_state: String::new(),
            last_poll: now,
            last_tick: now,
            last_rp_sent: None,
            unacked_since: None,
            last_rp_fail: None,
            rp_confirmed: false,
            unconfirmed_rp_retries: 0,
            consecutive_rp_failures: 0,
            reconnect_attempt: 0,
            next_reconnect_at: None,
            force_token_refresh: false,
            last_token_check: now,
            session_start_ms: start_ms,
            resume_requested: false,
            resume_probe_active: false,
            last_global_resume_epoch: GLOBAL_RESUME_EPOCH.load(Ordering::Acquire),
            #[cfg(target_os = "android")]
            worker: None,
        }
    }
}

impl DiscordRpc {
    /// Human-readable status for Settings / UI (`"Connected as @username"`, `"Connected"`,
    /// `"Authorizing..."`, `"Connecting..."`, `"Not connected"`, or `"Error: ..."`).
    pub fn status_label(&self) -> String {
        if self.state == AuthState::Connected {
            if let Some(user) = self.connected_user.as_deref().filter(|s| !s.is_empty()) {
                return format!("Connected as {}", format_user_mention(user));
            }
        }
        self.state.label()
    }

    pub fn auth_state(&self) -> &AuthState {
        &self.state
    }

    pub fn is_connected(&self) -> bool {
        self.state == AuthState::Connected
    }

    /// Returns `true` when Android's lightweight Foreground Service should run to keep
    /// the background Discord Gateway worker alive (active while enabled and connected
    /// or transiently reconnecting, and stopped cleanly on disable, sign-out, or
    /// permanent credential revocation).
    pub fn should_run_background_service(&self, enabled: bool) -> bool {
        if !enabled || matches!(self.state, AuthState::Error(_)) {
            return false;
        }
        self.state.is_busy()
            || self.state == AuthState::Connected
            || self.ever_connected
            || self.next_reconnect_at.is_some()
    }

    /// Returns the connected Discord username (or `"Display Name (@username)"`) if known.
    pub fn connected_username(&self) -> Option<&str> {
        self.connected_user.as_deref()
    }

    /// Pops the next one-shot `(is_error, message)` status notice for toast/banner display.
    pub fn take_notice(&mut self) -> Option<(bool, String)> {
        self.notices.pop_front()
    }

    /// Returns `true` when authorization failed or was cancelled and no saved OAuth
    /// tokens remain, signaling the UI to toggle `discord_rpc_enabled` back off.
    pub fn auth_failed_without_tokens(&self) -> bool {
        if !matches!(self.state, AuthState::Error(_)) {
            return false;
        }
        let tokens = rustudio_core::rustudio_settings::discord_tokens();
        tokens.discord_access_token.is_empty() && tokens.discord_refresh_token.is_empty()
    }

    /// Fully signs out of Discord: clears persisted tokens and username, disconnects
    /// the SDK client, and resets local state to `NotConnected`.
    pub fn disconnect(&mut self) {
        rustudio_core::rustudio_settings::clear_discord_tokens();
        self.connected_user = None;
        self.clear();
    }

    /// Signals that the app returned to the foreground (e.g. Android `onResume` /
    /// `Event::Resumed`). Immediately wakes the background worker to verify socket
    /// liveness, cancel any long reconnect backoff, and re-assert Rich Presence.
    pub fn notify_app_resumed(&mut self) {
        let now = Instant::now();
        self.resume_requested = true;
        self.needs_presence_repush = true;
        self.resume_probe_active = true;
        if self.next_reconnect_at.is_some() {
            self.reconnect_attempt = 0;
            self.next_reconnect_at = Some(now);
        }
        #[cfg(target_os = "android")]
        if let Some(handle) = self.worker.as_ref() {
            if let Ok(mut w) = handle.shared.0.lock() {
                w.resume_requested = true;
            }
            handle.shared.1.notify_all();
        }
    }

    fn push_notice(&mut self, is_error: bool, message: String) {
        self.notices.push_back((is_error, message));
    }

    fn fail_auth(&mut self, err: String) {
        self.auth_started_at = None;
        self.pending_code_verifier = None;
        self.state = AuthState::Error(err.clone());
        self.push_notice(true, format!("Discord connection failed: {err}"));
    }

    /// Returns how soon the UI loop should tick again to keep `Discord_RunCallbacks`,
    /// reconnect backoff timers, and periodic Rich Presence refreshes alive even while
    /// the editor viewport is idle.
    pub fn next_repaint_interval(&self, enabled: bool) -> Option<Duration> {
        if !enabled {
            return None;
        }
        if self.state.is_busy()
            || !self.bootstrapped_tokens
            || (self.state == AuthState::Connected && !self.rp_confirmed)
        {
            Some(REPAINT_INTERVAL_ACTIVE)
        } else if self.state == AuthState::Connected || self.next_reconnect_at.is_some() {
            Some(REPAINT_INTERVAL_IDLE)
        } else {
            None
        }
    }

    fn schedule_reconnect(&mut self, now: Instant) {
        let delay = reconnect_backoff(self.reconnect_attempt);
        log::info!(
            "discord_rpc: scheduling auto-reconnect attempt {} in {}s",
            self.reconnect_attempt + 1,
            delay.as_secs()
        );
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        self.next_reconnect_at = Some(now + delay);
        self.active = false;
        self.rp_confirmed = false;
        self.unacked_since = None;
        self.unconfirmed_rp_retries = 0;
        self.needs_presence_repush = true;
        self.state = AuthState::Connecting;
        self.state_entered_at = now;
        if let Ok(mut st) = self.shared.lock() {
            st.saw_disconnected = false;
        }
    }

    fn check_auth_timeout(&mut self) {
        self.check_auth_timeout_at(Instant::now());
    }

    fn check_auth_timeout_at(&mut self, now: Instant) {
        if self.state == AuthState::Authorizing
            && self
                .auth_started_at
                .is_some_and(|t| now.saturating_duration_since(t) >= AUTH_TIMEOUT)
        {
            log::warn!(
                "discord_rpc: authorization timed out after {}s",
                AUTH_TIMEOUT.as_secs()
            );
            self.fail_auth("Authorization timed out or was cancelled".to_string());
        }
    }

    /// Starts the Discord Social SDK OAuth2 PKCE flow (Custom Tabs / Discord app).
    /// Callable from the "Connect Discord" modal button and Settings.
    pub fn begin_authorize(&mut self) {
        #[cfg(target_os = "android")]
        {
            self.user_queried = false;
            self.notified_connected = false;
            self.reconnect_attempt = 0;
            self.next_reconnect_at = None;
            self.force_token_refresh = false;
            self.consecutive_rp_failures = 0;
            let now = Instant::now();
            self.auth_started_at = Some(now);
            self.state_entered_at = now;
            self.state = AuthState::Authorizing;
            self.ensure_worker();
            if let Some(handle) = self.worker.as_ref() {
                if let Ok(mut w) = handle.shared.0.lock() {
                    w.enabled = true;
                    w.pending_clear = false;
                    w.pending_authorize = true;
                }
                handle.shared.1.notify_all();
            }
        }

        #[cfg(not(target_os = "android"))]
        {
            self.user_queried = false;
            self.notified_connected = false;
            self.reconnect_attempt = 0;
            self.next_reconnect_at = None;
            self.force_token_refresh = false;
            self.consecutive_rp_failures = 0;
            let now = Instant::now();
            self.auth_started_at = Some(now);
            self.state_entered_at = now;
            self.state = AuthState::Authorizing;
        }
    }

    #[cfg(target_os = "android")]
    fn begin_authorize_local_sdk(&mut self) {
        {
            if !self.ensure_initialized() {
                self.fail_auth("Discord SDK unavailable: this APK lacks a compatible Discord Social SDK. Install an SDK-enabled build.".to_string());
                return;
            }
            let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) else {
                return;
            };
            unsafe {
                let mut verifier = ffi::DiscordAuthorizationCodeVerifier {
                    opaque: std::ptr::null_mut(),
                };
                (lib.client_create_auth_code_verifier)(client, &mut verifier);

                let mut verifier_ds = ffi::DiscordString::empty();
                (lib.verifier_verifier)(&mut verifier, &mut verifier_ds);
                let verifier_str = verifier_ds.to_rust_string();
                if !verifier_ds.ptr.is_null() {
                    (lib.free)(verifier_ds.ptr as *mut std::ffi::c_void);
                }

                let mut challenge = ffi::DiscordAuthorizationCodeChallenge {
                    opaque: std::ptr::null_mut(),
                };
                (lib.verifier_challenge)(&mut verifier, &mut challenge);

                let mut scopes_ds = ffi::DiscordString::empty();
                (lib.client_get_default_presence_scopes)(&mut scopes_ds);
                let scopes_str = scopes_ds.to_rust_string();
                if !scopes_ds.ptr.is_null() {
                    (lib.free)(scopes_ds.ptr as *mut std::ffi::c_void);
                }

                let mut args = ffi::DiscordAuthorizationArgs {
                    opaque: std::ptr::null_mut(),
                };
                (lib.auth_args_init)(&mut args);
                (lib.auth_args_set_client_id)(&mut args, DISCORD_APP_ID);
                let mut scopes_bytes = scopes_str.into_bytes();
                (lib.auth_args_set_scopes)(&mut args, ffi::DiscordString::from_bytes(&mut scopes_bytes));
                (lib.auth_args_set_code_challenge)(&mut args, &mut challenge);

                self.pending_code_verifier = Some(verifier_str);
                self.bootstrapped_tokens = true;
                self.user_queried = false;
                self.notified_connected = false;
                self.reconnect_attempt = 0;
                self.next_reconnect_at = None;
                self.force_token_refresh = false;
                self.consecutive_rp_failures = 0;
                let now = Instant::now();
                self.auth_started_at = Some(now);
                self.state_entered_at = now;
                self.state = AuthState::Authorizing;

                let ud = ffi::clone_shared_raw(&self.shared);
                (lib.client_authorize)(
                    client,
                    &mut args,
                    Some(ffi::on_authorize),
                    Some(ffi::free_shared_arc),
                    ud,
                );

                (lib.auth_args_drop)(&mut args);
                (lib.challenge_drop)(&mut challenge);
                (lib.verifier_drop)(&mut verifier);
            }
            log::info!("discord_rpc: launched OAuth2 PKCE authorization flow");
        }
    }

    #[cfg(target_os = "android")]
    fn ensure_initialized(&mut self) -> bool {
        if !self.load_attempted {
            self.load_attempted = true;
            self.lib = ffi::Lib::load();
        }
        let Some(lib) = self.lib.as_ref() else {
            return false;
        };
        if self.client.is_none() {
            if let Ok(mut st) = self.shared.lock() {
                st.result_fns = Some(lib.result_fns);
            }
            let mut client = ffi::DiscordClient {
                opaque: std::ptr::null_mut(),
            };
            unsafe {
                (lib.client_init)(&mut client);
                (lib.client_set_app_id)(&mut client, DISCORD_APP_ID);
                (lib.client_add_log_callback)(
                    &mut client,
                    Some(ffi::on_log),
                    None,
                    std::ptr::null_mut(),
                    ffi::LOG_SEVERITY_INFO,
                );
                let ud = ffi::clone_shared_raw(&self.shared);
                (lib.client_set_status_changed_callback)(
                    &mut client,
                    Some(ffi::on_status_changed),
                    Some(ffi::free_shared_arc),
                    ud,
                );
            }
            self.client = Some(client);
            self.last_details.clear();
            self.last_state.clear();
            log::info!("discord_rpc: initialized client for app {DISCORD_APP_ID}");
        }
        true
    }

    #[cfg(target_os = "android")]
    fn call_update_token(&mut self, access_token: &str) {
        let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) else {
            return;
        };
        let mut bytes = access_token.as_bytes().to_vec();
        let ud = ffi::clone_shared_raw(&self.shared);
        self.state = AuthState::UpdatingToken;
        unsafe {
            (lib.client_update_token)(
                client,
                ffi::TOKEN_TYPE_BEARER,
                ffi::DiscordString::from_bytes(&mut bytes),
                Some(ffi::on_update_token),
                Some(ffi::free_shared_arc),
                ud,
            );
        }
    }

    #[cfg(target_os = "android")]
    fn call_refresh_token(&mut self, refresh_token: &str) {
        let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) else {
            return;
        };
        let mut bytes = refresh_token.as_bytes().to_vec();
        let ud = ffi::clone_shared_raw(&self.shared);
        self.state = AuthState::RefreshingToken;
        unsafe {
            (lib.client_refresh_token)(
                client,
                DISCORD_APP_ID,
                ffi::DiscordString::from_bytes(&mut bytes),
                Some(ffi::on_token_exchange),
                Some(ffi::free_shared_arc),
                ud,
            );
        }
    }

    #[cfg(target_os = "android")]
    fn query_current_user(&mut self) {
        self.user_queried = true;
        let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) else {
            return;
        };
        let (Some(get_user), Some(get_username)) =
            (lib.client_get_current_user_v2, lib.user_handle_username)
        else {
            return;
        };
        unsafe {
            let mut handle = ffi::DiscordUserHandle {
                opaque: std::ptr::null_mut(),
            };
            if !(get_user)(client, &mut handle) {
                return;
            }
            let mut uname_ds = ffi::DiscordString::empty();
            (get_username)(&mut handle, &mut uname_ds);
            let username = uname_ds.to_rust_string();
            if !uname_ds.ptr.is_null() {
                (lib.free)(uname_ds.ptr as *mut std::ffi::c_void);
            }

            let display_name = if let Some(get_display) = lib.user_handle_display_name {
                let mut dname_ds = ffi::DiscordString::empty();
                (get_display)(&mut handle, &mut dname_ds);
                let dn = dname_ds.to_rust_string();
                if !dname_ds.ptr.is_null() {
                    (lib.free)(dname_ds.ptr as *mut std::ffi::c_void);
                }
                dn
            } else {
                String::new()
            };

            if let Some(drop_fn) = lib.user_handle_drop {
                (drop_fn)(&mut handle);
            }

            if let Some(formatted) = format_connected_user(&username, &display_name) {
                log::info!(
                    "discord_rpc: connected as {}",
                    format_user_mention(&formatted)
                );
                rustudio_core::rustudio_settings::set_discord_username(&formatted);
                self.connected_user = Some(formatted);
            }
        }
    }

    /// Core platform-independent reliability & auto-reconnect state machine.
    ///
    /// Handles token bootstrap, OAuth callbacks, transient vs. permanent error
    /// classification, capped exponential-backoff auto-reconnect (`2s -> 4s -> 8s -> 15s -> 30s`
    /// indefinitely while enabled with saved tokens), stalled-connection watchdogs,
    /// zombie-session detection, Android background/resume gap recovery, proactive
    /// token refresh before expiry, immediate presence re-broadcast after every
    /// reconnect/status transition, and periodic Rich Presence refresh.
    #[allow(dead_code)]
    fn step_state_machine(
        &mut self,
        now: Instant,
        now_unix_secs: u64,
        sdk_status: i32,
        details: &str,
        state: &str,
        tokens: &rustudio_core::rustudio_settings::DiscordTokens,
    ) -> Vec<SdkAction> {
        let mut actions = Vec::new();
        let mut has_tokens = has_saved_tokens(tokens);

        // Detect Android background/Doze resume gaps or explicit onResume signals and wake immediately.
        let global_epoch = GLOBAL_RESUME_EPOCH.load(Ordering::Acquire);
        let global_resumed = global_epoch != self.last_global_resume_epoch;
        if global_resumed {
            self.last_global_resume_epoch = global_epoch;
        }
        let gap_resumed = now.saturating_duration_since(self.last_tick) >= RESUME_GAP_THRESHOLD;
        if gap_resumed || self.resume_requested || global_resumed {
            log::info!(
                "discord_rpc: app resumed (gap={gap_resumed}, explicit={}, global={global_resumed}); verifying connection and re-pushing presence",
                self.resume_requested
            );
            self.resume_requested = false;
            self.needs_presence_repush = true;
            self.resume_probe_active = true;
            if self.next_reconnect_at.is_some() {
                self.reconnect_attempt = 0;
                self.next_reconnect_at = Some(now);
            }
        }
        self.last_tick = now;

        // On first enabled tick with persisted OAuth tokens, restore and connect immediately.
        // Do not latch `bootstrapped_tokens` when `tokens` are still empty (e.g. before
        // Android filesDir/settings load completes), so cold start connects as soon as they appear.
        if !self.bootstrapped_tokens && has_tokens {
            self.bootstrapped_tokens = true;
            if !tokens.discord_username.is_empty() && self.connected_user.is_none() {
                self.connected_user = Some(tokens.discord_username.clone());
            }
            if is_token_valid(
                &tokens.discord_access_token,
                tokens.discord_token_expires_at,
                now_unix_secs,
            ) {
                log::info!("discord_rpc: using saved access token");
                self.state = AuthState::UpdatingToken;
                self.state_entered_at = now;
                actions.push(SdkAction::UpdateToken(tokens.discord_access_token.clone()));
            } else if !tokens.discord_refresh_token.is_empty() {
                log::info!("discord_rpc: saved access token expired; refreshing");
                self.state = AuthState::RefreshingToken;
                self.state_entered_at = now;
                actions.push(SdkAction::RefreshToken(tokens.discord_refresh_token.clone()));
            }
        }

        // Drain callback outcomes pushed by SDK callbacks.
        let (
            pending_auth,
            pending_token,
            pending_update,
            rp_failed,
            rp_succeeded,
            status_transitioned,
            saw_disconnected,
            last_sdk_err,
            last_sdk_err_detail,
        ) = match self.shared.lock() {
            Ok(mut st) => (
                st.pending_auth.take(),
                st.pending_token.take(),
                st.pending_update_token.take(),
                std::mem::take(&mut st.rp_failed),
                std::mem::take(&mut st.rp_succeeded),
                std::mem::take(&mut st.status_transitioned),
                std::mem::take(&mut st.saw_disconnected),
                st.last_sdk_error.clone(),
                std::mem::take(&mut st.last_sdk_error_detail),
            ),
            Err(_) => (None, None, None, false, false, false, false, None, 0),
        };

        // Any SDK status transition (including fast Ready -> Reconnecting -> Ready
        // between ticks) invalidates the remote presence state and requires an immediate re-push.
        if status_transitioned {
            self.active = false;
            self.rp_confirmed = false;
            self.unacked_since = None;
            self.unconfirmed_rp_retries = 0;
            self.needs_presence_repush = true;
        }
        if rp_succeeded {
            self.rp_confirmed = true;
            self.unacked_since = None;
            self.resume_probe_active = false;
            self.unconfirmed_rp_retries = 0;
            self.consecutive_rp_failures = 0;
        }

        if let Some(auth_res) = pending_auth {
            self.auth_started_at = None;
            match auth_res {
                Ok((code, redirect_uri)) => {
                    let verifier = self.pending_code_verifier.take().unwrap_or_default();
                    self.state = AuthState::ExchangingToken;
                    self.state_entered_at = now;
                    actions.push(SdkAction::ExchangeCode {
                        code,
                        redirect_uri,
                        verifier,
                    });
                }
                Err(err) => {
                    self.fail_auth(err);
                }
            }
        }

        self.check_auth_timeout_at(now);

        if let Some(token_res) = pending_token {
            match token_res {
                TokenExchangeOutcome::Ok {
                    access_token,
                    refresh_token,
                    expires_in,
                } => {
                    let expires_at = compute_expires_at(now_unix_secs, expires_in);
                    rustudio_core::rustudio_settings::set_discord_tokens(
                        &access_token,
                        &refresh_token,
                        expires_at,
                    );
                    self.force_token_refresh = false;
                    self.state = AuthState::UpdatingToken;
                    self.state_entered_at = now;
                    actions.push(SdkAction::UpdateToken(access_token));
                }
                TokenExchangeOutcome::Err(err) => {
                    if self.state == AuthState::RefreshingToken {
                        if is_permanent_token_error(&err) {
                            log::warn!(
                                "discord_rpc: refresh token permanently rejected ({err}); clearing saved tokens"
                            );
                            rustudio_core::rustudio_settings::clear_discord_tokens();
                            has_tokens = false;
                            self.connected_user = None;
                            self.ever_connected = false;
                            self.next_reconnect_at = None;
                            self.fail_auth(err);
                        } else {
                            log::warn!(
                                "discord_rpc: transient token refresh error ({err}); keeping tokens and retrying"
                            );
                            self.schedule_reconnect(now);
                        }
                    } else {
                        self.fail_auth(err);
                    }
                }
            }
        }

        let mut just_initiated_connect = false;
        if let Some(update_res) = pending_update {
            match update_res {
                Ok(()) => {
                    self.force_token_refresh = false;
                    if sdk_status == STATUS_READY {
                        // Proactive token refresh while already connected.
                        self.state = AuthState::Connected;
                        self.state_entered_at = now;
                        self.needs_presence_repush = true;
                    } else {
                        self.state = AuthState::Connecting;
                        self.state_entered_at = now;
                        self.next_reconnect_at = None;
                        just_initiated_connect = true;
                        actions.push(SdkAction::Connect);
                    }
                }
                Err(err) => {
                    if !tokens.discord_refresh_token.is_empty() {
                        if is_permanent_token_error(&err) {
                            self.force_token_refresh = true;
                        }
                        log::warn!(
                            "discord_rpc: UpdateToken failed ({err}); scheduling reconnect"
                        );
                        self.schedule_reconnect(now);
                    } else {
                        self.fail_auth(err);
                    }
                }
            }
        }

        if rp_failed {
            self.active = false;
            self.rp_confirmed = false;
            self.needs_presence_repush = true;
            self.last_rp_fail = Some(now);
            self.consecutive_rp_failures = self.consecutive_rp_failures.saturating_add(1);
            if self.consecutive_rp_failures >= MAX_CONSECUTIVE_RP_FAILURES && has_tokens {
                log::warn!(
                    "discord_rpc: {} consecutive Rich Presence failures; forcing clean reconnect",
                    self.consecutive_rp_failures
                );
                self.consecutive_rp_failures = 0;
                actions.push(SdkAction::Disconnect);
                self.schedule_reconnect(now);
            }
        }

        let in_auth_or_token_op = matches!(
            self.state,
            AuthState::Authorizing
                | AuthState::ExchangingToken
                | AuthState::RefreshingToken
                | AuthState::UpdatingToken
        );

        // Reconcile authoritative SDK status.
        if sdk_status == STATUS_READY {
            if !in_auth_or_token_op && self.next_reconnect_at.is_none() {
                if self.state != AuthState::Connected {
                    self.rp_confirmed = false;
                    self.unconfirmed_rp_retries = 0;
                    self.needs_presence_repush = true;
                    self.state = AuthState::Connected;
                    self.state_entered_at = now;
                }
                self.auth_started_at = None;
                self.reconnect_attempt = 0;
                self.next_reconnect_at = None;
                if !self.user_queried {
                    self.user_queried = true;
                    actions.push(SdkAction::QueryCurrentUser);
                }
                if !self.notified_connected && !self.ever_connected {
                    self.notified_connected = true;
                    self.ever_connected = true;
                    let msg = match self.connected_user.as_deref().filter(|s| !s.is_empty()) {
                        Some(u) => format!("Connected to Discord as {}", format_user_mention(u)),
                        None => "Connected to Discord".to_string(),
                    };
                    self.push_notice(false, msg);
                }

                // Proactively refresh the access token before expiry while connected.
                if now.saturating_duration_since(self.last_token_check) >= TOKEN_CHECK_INTERVAL {
                    self.last_token_check = now;
                    if !is_token_valid(
                        &tokens.discord_access_token,
                        tokens.discord_token_expires_at,
                        now_unix_secs,
                    ) && !tokens.discord_refresh_token.is_empty()
                    {
                        log::info!("discord_rpc: access token nearing expiry; proactively refreshing");
                        self.state = AuthState::RefreshingToken;
                        self.state_entered_at = now;
                        actions.push(SdkAction::RefreshToken(
                            tokens.discord_refresh_token.clone(),
                        ));
                    }
                }
            }
        } else if matches!(
            sdk_status,
            STATUS_CONNECTING | STATUS_CONNECTED | STATUS_RECONNECTING | STATUS_HTTP_WAIT
        ) {
            self.active = false;
            self.needs_presence_repush = true;
            if !in_auth_or_token_op && self.state != AuthState::Connecting {
                self.state = AuthState::Connecting;
                self.state_entered_at = now;
            }
        } else if matches!(sdk_status, STATUS_DISCONNECTED | STATUS_DISCONNECTING) {
            let close_action = classify_gateway_close_code(last_sdk_err_detail);
            if close_action == GatewayCloseAction::ForceTokenRefreshAndReconnect && has_tokens {
                log::warn!(
                    "discord_rpc: gateway auth close code {last_sdk_err_detail}; forcing immediate OAuth2 token refresh"
                );
                self.force_token_refresh = true;
            } else if close_action == GatewayCloseAction::FreshReconnect && last_sdk_err_detail != 0 {
                log::warn!(
                    "discord_rpc: non-resumable gateway close code {last_sdk_err_detail}; scheduling fresh reconnect"
                );
            }
            if self.state == AuthState::Connected {
                self.active = false;
                self.needs_presence_repush = true;
                if has_tokens {
                    log::warn!("discord_rpc: disconnected while enabled; auto-reconnecting");
                    self.schedule_reconnect(now);
                } else {
                    self.user_queried = false;
                    self.notified_connected = false;
                    match last_sdk_err {
                        Some(err) => self.fail_auth(err),
                        None => self.state = AuthState::NotConnected,
                    }
                }
            } else if self.state == AuthState::Connecting
                && self.next_reconnect_at.is_none()
                && !just_initiated_connect
                && saw_disconnected
                && has_tokens
            {
                log::warn!("discord_rpc: connect attempt dropped to Disconnected; retrying");
                self.schedule_reconnect(now);
            } else if matches!(self.state, AuthState::NotConnected | AuthState::Error(_))
                && self.next_reconnect_at.is_none()
                && has_tokens
            {
                log::info!("discord_rpc: recovering from idle/error state with saved tokens");
                self.schedule_reconnect(now);
            }
        }

        // Watchdog for stalled active Connecting / RefreshingToken / UpdatingToken operations
        // (e.g. half-open TCP socket or Android Doze freeze without a callback).
        if self.next_reconnect_at.is_none() && has_tokens {
            let elapsed = now.saturating_duration_since(self.state_entered_at);
            if self.state == AuthState::Connecting
                && sdk_status != STATUS_READY
                && elapsed >= CONNECT_TIMEOUT
            {
                log::warn!(
                    "discord_rpc: connect stalled for {}s; disconnecting and retrying",
                    elapsed.as_secs()
                );
                actions.push(SdkAction::Disconnect);
                self.schedule_reconnect(now);
            } else if matches!(
                self.state,
                AuthState::RefreshingToken | AuthState::UpdatingToken
            ) && elapsed >= TOKEN_OP_TIMEOUT
            {
                log::warn!(
                    "discord_rpc: token operation ({:?}) stalled for {}s; disconnecting and retrying",
                    self.state,
                    elapsed.as_secs()
                );
                actions.push(SdkAction::Disconnect);
                self.schedule_reconnect(now);
            }
        }

        // Execute due scheduled reconnect (with capped exponential backoff, forever while enabled).
        if let Some(due) = self.next_reconnect_at {
            if now >= due && sdk_status != STATUS_READY {
                self.next_reconnect_at = None;
                if !has_tokens {
                    self.state = AuthState::NotConnected;
                } else if !self.force_token_refresh
                    && is_token_valid(
                        &tokens.discord_access_token,
                        tokens.discord_token_expires_at,
                        now_unix_secs,
                    )
                {
                    log::info!("discord_rpc: reconnecting with valid saved access token");
                    self.state = AuthState::UpdatingToken;
                    self.state_entered_at = now;
                    actions.push(SdkAction::UpdateToken(tokens.discord_access_token.clone()));
                } else if !tokens.discord_refresh_token.is_empty() {
                    log::info!("discord_rpc: refreshing access token for reconnect");
                    self.force_token_refresh = false;
                    self.state = AuthState::RefreshingToken;
                    self.state_entered_at = now;
                    actions.push(SdkAction::RefreshToken(
                        tokens.discord_refresh_token.clone(),
                    ));
                } else {
                    rustudio_core::rustudio_settings::clear_discord_tokens();
                    self.connected_user = None;
                    self.ever_connected = false;
                    self.fail_auth("Discord session expired; please reconnect".to_string());
                }
            }
        }

        // Push Rich Presence once Ready, outside retry cooldown, and whenever:
        // - not yet active
        // - reconnect/status-transition/resume requested an immediate re-push
        // - periodic refresh interval elapsed (60s)
        // - details or state changed
        let cooldown_ok = self
            .last_rp_fail
            .map_or(true, |t| now.saturating_duration_since(t) >= RP_RETRY_COOLDOWN);
        let periodic_due = self
            .last_rp_sent
            .map_or(true, |t| now.saturating_duration_since(t) >= PRESENCE_REFRESH_INTERVAL);
        let unconfirmed_verify_due = self.active
            && !self.rp_confirmed
            && self.unconfirmed_rp_retries < MAX_UNCONFIRMED_RP_RETRIES
            && self
                .last_rp_sent
                .is_some_and(|t| now.saturating_duration_since(t) >= POST_CONNECT_VERIFY_DELAY);
        // Zombie-socket / heartbeat ACK watchdog: if a Rich Presence or keepalive push
        // goes unacknowledged for HEARTBEAT_ACK_TIMEOUT (12s) while the SDK still claims
        // STATUS_READY — or a post-resume liveness probe exhausts its fast retries —
        // Android Doze / NAT / tower handoff blackholed the TCP socket silently.
        // Immediately disconnect and schedule a clean reconnect.
        let ack_timed_out = self
            .unacked_since
            .is_some_and(|t| now.saturating_duration_since(t) >= HEARTBEAT_ACK_TIMEOUT);
        let resume_probe_exhausted = self.resume_probe_active
            && self.unconfirmed_rp_retries >= MAX_UNCONFIRMED_RP_RETRIES
            && self
                .last_rp_sent
                .is_some_and(|t| now.saturating_duration_since(t) >= POST_CONNECT_VERIFY_DELAY);
        if sdk_status == STATUS_READY
            && self.active
            && !self.rp_confirmed
            && (ack_timed_out || resume_probe_exhausted)
            && has_tokens
            && self.next_reconnect_at.is_none()
        {
            log::warn!(
                "discord_rpc: presence/heartbeat ACK watchdog triggered (ack_timeout={ack_timed_out}, resume_probe={resume_probe_exhausted}); forcing clean reconnect"
            );
            self.resume_probe_active = false;
            self.unacked_since = None;
            self.reconnect_attempt = 0;
            actions.push(SdkAction::Disconnect);
            self.schedule_reconnect(now);
        }

        // The secondary activity line is optional. Editing deliberately has none.
        let has_valid_presence = !details.trim().is_empty();
        if sdk_status == STATUS_READY && cooldown_ok && self.next_reconnect_at.is_none() {
            if !has_valid_presence {
                self.needs_presence_repush = true;
            } else {
                let primary_push_due = !self.active
                    || self.needs_presence_repush
                    || periodic_due
                    || self.last_details != details
                    || self.last_state != state;
                if primary_push_due || unconfirmed_verify_due {
                    if primary_push_due {
                        self.unconfirmed_rp_retries = 0;
                    } else {
                        self.unconfirmed_rp_retries = self.unconfirmed_rp_retries.saturating_add(1);
                        log::info!(
                            "discord_rpc: post-connect verification push #{} (unconfirmed after {}s)",
                            self.unconfirmed_rp_retries,
                            POST_CONNECT_VERIFY_DELAY.as_secs()
                        );
                    }
                    self.last_details = details.to_string();
                    self.last_state = state.to_string();
                    self.active = true;
                    self.rp_confirmed = false;
                    if self.unacked_since.is_none() {
                        self.unacked_since = Some(now);
                    }
                    self.needs_presence_repush = false;
                    self.last_rp_sent = Some(now);
                    actions.push(SdkAction::PushPresence {
                        details: details.to_string(),
                        state: state.to_string(),
                        start_ms: self.session_start_ms,
                    });
                }
            }
        }

        actions
    }

    /// Spawns the dedicated Android background worker thread that owns the Discord
    /// Social SDK FFI client and keeps `Discord_RunCallbacks()`, heartbeats, reconnects,
    /// token refreshes, and Rich Presence alive even while Android pauses the UI loop.
    #[cfg(target_os = "android")]
    fn ensure_worker(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let pair = Arc::new((
            Mutex::new(WorkerShared {
                enabled: false,
                details: String::new(),
                state_text: "MobileStudio".to_string(),
                session_start_ms: self.session_start_ms,
                input_dirty: false,
                resume_requested: self.resume_requested,
                pending_authorize: false,
                pending_clear: false,
                shutdown: false,
                snapshot: WorkerSnapshot::default(),
                notices: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        let wake_lock = WORKER_WAKE.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = wake_lock.lock() {
            *guard = Some(Arc::clone(&pair));
        }
        let thread_pair = Arc::clone(&pair);
        let join = std::thread::Builder::new()
            .name("discord-rpc-worker".to_string())
            .spawn(move || Self::worker_loop(thread_pair))
            .ok();
        self.worker = Some(WorkerHandle { shared: pair, join });
        log::info!("discord_rpc: started dedicated background worker thread");
    }

    #[cfg(target_os = "android")]
    fn worker_loop(pair: Arc<(Mutex<WorkerShared>, Condvar)>) {
        let mut inner = DiscordRpc::default();
        if let Ok(w) = pair.0.lock() {
            inner.session_start_ms = w.session_start_ms;
        }

        loop {
            let (enabled, details, state_text, resume_req, do_auth, do_clear, shutdown) = {
                let Ok(mut w) = pair.0.lock() else { break };
                let r = std::mem::take(&mut w.resume_requested);
                let a = std::mem::take(&mut w.pending_authorize);
                let c = std::mem::take(&mut w.pending_clear);
                w.input_dirty = false;
                (
                    w.enabled,
                    w.details.clone(),
                    w.state_text.clone(),
                    r,
                    a,
                    c,
                    w.shutdown,
                )
            };

            if shutdown {
                break;
            }
            if do_clear {
                inner.clear_local_sdk();
            }
            if do_auth {
                inner.begin_authorize_local_sdk();
            }
            if resume_req {
                inner.resume_requested = true;
            }
            if enabled {
                if !matches!(&inner.state, AuthState::Error(message) if message.contains("SDK unavailable")) {
                    inner.tick_local_sdk(&details, &state_text);
                }
            } else if inner.active
                || inner.state != AuthState::NotConnected
                || inner.next_reconnect_at.is_some()
            {
                inner.clear_local_sdk();
            }
            Self::sync_android_keepalive_service(inner.should_run_background_service(enabled));

            let sleep_dur = if !enabled {
                Duration::from_millis(500)
            } else if inner.state.is_busy()
                || !inner.bootstrapped_tokens
                || (inner.state == AuthState::Connected && !inner.rp_confirmed)
            {
                CALLBACK_POLL_ACTIVE
            } else {
                CALLBACK_POLL_IDLE
            };

            let Ok(mut w) = pair.0.lock() else { break };
            w.snapshot = WorkerSnapshot {
                state: inner.state.clone(),
                connected_user: inner.connected_user.clone(),
                active: inner.active,
                rp_confirmed: inner.rp_confirmed,
                bootstrapped_tokens: inner.bootstrapped_tokens,
                next_reconnect_at: inner.next_reconnect_at,
            };
            while let Some(notice) = inner.notices.pop_front() {
                w.notices.push_back(notice);
            }
            if w.shutdown {
                break;
            }
            if w.resume_requested || w.pending_authorize || w.pending_clear || w.input_dirty {
                continue;
            }
            let _ = pair.1.wait_timeout(w, sleep_dur);
        }

        // Cleanly drop the SDK client and stop the foreground keepalive service.
        inner.clear_local_sdk();
        Self::sync_android_keepalive_service(false);
    }

    #[cfg(target_os = "android")]
    fn sync_android_keepalive_service(should_run: bool) {
        // Recheck occasionally even after success: Android can stop a service independently.
        static LAST_CHECK: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
        let prev = ANDROID_SERVICE_ACTIVE.load(Ordering::Acquire);
        if let Ok(mut last) = LAST_CHECK.get_or_init(|| Mutex::new(None)).lock() {
            if prev == should_run && !should_run { return; }
            if should_run && last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) { return; }
            *last = Some(Instant::now());
        }
        use jni::objects::JValue;
        use jni::{jni_sig, jni_str};
        let res = crate::android::jni::with_activity(|env, activity| {
            env.call_method(
                activity,
                jni_str!("setDiscordPresenceServiceActive"),
                jni_sig!("(Z)Z"),
                &[JValue::Bool(should_run)],
            )?.z()
        });
        match res {
            Ok(true) => { ANDROID_SERVICE_ACTIVE.store(should_run, Ordering::Release); }
            Ok(false) => { ANDROID_SERVICE_ACTIVE.store(false, Ordering::Release); }
            Err(e) => { log::warn!("discord_rpc: keepalive update failed: {e}"); }
        }
    }

    #[cfg(target_os = "android")]
    fn tick_local_sdk(&mut self, details: &str, state: &str) {
        if !self.ensure_initialized() {
            if !matches!(&self.state, AuthState::Error(message) if message.contains("SDK unavailable")) {
                self.fail_auth("Discord SDK unavailable: this APK lacks a compatible Discord Social SDK. Install an SDK-enabled build.".to_string());
            }
            self.bootstrapped_tokens = true;
            return;
        }

        let now = Instant::now();
        let resumed = self.resume_requested
            || GLOBAL_RESUME_EPOCH.load(Ordering::Acquire) != self.last_global_resume_epoch
            || now.saturating_duration_since(self.last_tick) >= RESUME_GAP_THRESHOLD;
        if resumed || self.last_poll.elapsed() >= self.state.poll_interval() {
            self.last_poll = now;
            if let Some(lib) = self.lib.as_ref() {
                unsafe {
                    (lib.run_callbacks)();
                }
            }
        }

        let sdk_status = if let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut())
        {
            unsafe { (lib.client_get_status)(client) }
        } else {
            STATUS_DISCONNECTED
        };

        let tokens = rustudio_core::rustudio_settings::discord_tokens();
        let actions =
            self.step_state_machine(now, unix_now_secs(), sdk_status, details, state, &tokens);

        for action in actions {
            match action {
                SdkAction::UpdateToken(access_token) => {
                    self.call_update_token(&access_token);
                }
                SdkAction::RefreshToken(refresh_token) => {
                    self.call_refresh_token(&refresh_token);
                }
                SdkAction::Connect => {
                    if let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) {
                        unsafe {
                            (lib.client_connect)(client);
                        }
                    }
                }
                SdkAction::Disconnect => {
                    if let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) {
                        unsafe {
                            (lib.client_disconnect)(client);
                        }
                    }
                }
                SdkAction::ExchangeCode {
                    code,
                    redirect_uri,
                    verifier,
                } => {
                    if let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) {
                        let mut code_b = code.into_bytes();
                        let mut ver_b = verifier.into_bytes();
                        let mut redir_b = redirect_uri.into_bytes();
                        let ud = ffi::clone_shared_raw(&self.shared);
                        unsafe {
                            (lib.client_get_token)(
                                client,
                                DISCORD_APP_ID,
                                ffi::DiscordString::from_bytes(&mut code_b),
                                ffi::DiscordString::from_bytes(&mut ver_b),
                                ffi::DiscordString::from_bytes(&mut redir_b),
                                Some(ffi::on_token_exchange),
                                Some(ffi::free_shared_arc),
                                ud,
                            );
                        }
                    }
                }
                SdkAction::QueryCurrentUser => {
                    self.query_current_user();
                }
                SdkAction::PushPresence {
                    details,
                    state,
                    start_ms,
                } => {
                    if let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) {
                        unsafe {
                            let mut act = ffi::DiscordActivity {
                                opaque: std::ptr::null_mut(),
                            };
                            (lib.activity_init)(&mut act);
                            (lib.activity_set_type)(&mut act, ffi::ACTIVITY_TYPE_PLAYING);

                            let mut details_bytes = details.into_bytes();
                            let mut details_str =
                                ffi::DiscordString::from_bytes(&mut details_bytes);
                            (lib.activity_set_details)(&mut act, &mut details_str);

                            // A freshly initialized Activity has no secondary state.
                            // Do not send an empty string through the SDK setter.
                            if !state.trim().is_empty() {
                                let mut state_bytes = state.into_bytes();
                                let mut state_str = ffi::DiscordString::from_bytes(&mut state_bytes);
                                (lib.activity_set_state)(&mut act, &mut state_str);
                            }

                            // Optional symbols: older SDK builds still get text presence.
                            if let (Some(init), Some(drop_assets), Some(image), Some(text), Some(set)) = (
                                lib.activity_assets_init, lib.activity_assets_drop,
                                lib.activity_assets_large_image, lib.activity_assets_large_text,
                                lib.activity_set_assets,
                            ) {
                                let mut assets = ffi::DiscordActivityAssets { opaque: std::ptr::null_mut() };
                                init(&mut assets);
                                let mut key = b"mobilestudio".to_vec();
                                let mut label = b"MobileStudio".to_vec();
                                image(&mut assets, &mut ffi::DiscordString::from_bytes(&mut key));
                                text(&mut assets, &mut ffi::DiscordString::from_bytes(&mut label));
                                set(&mut act, &mut assets);
                                drop_assets(&mut assets);
                            }
                            let mut ts = ffi::DiscordActivityTimestamps {
                                opaque: std::ptr::null_mut(),
                            };
                            (lib.timestamps_init)(&mut ts);
                            (lib.timestamps_set_start)(&mut ts, start_ms);
                            (lib.activity_set_timestamps)(&mut act, &mut ts);
                            (lib.timestamps_drop)(&mut ts);

                            let ud = ffi::clone_shared_raw(&self.shared);
                            (lib.client_update_rp)(
                                client,
                                &mut act,
                                Some(ffi::on_update_rp),
                                Some(ffi::free_shared_arc),
                                ud,
                            );
                            (lib.activity_drop)(&mut act);
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "android")]
    fn clear_local_sdk(&mut self) {
        self.reset_local_fields();
        if let (Some(lib), Some(client)) = (self.lib.as_ref(), self.client.as_mut()) {
            unsafe {
                (lib.client_clear_rp)(client);
                (lib.client_disconnect)(client);
                (lib.run_callbacks)();
            }
        }
    }

    fn reset_local_fields(&mut self) {
        self.active = false;
        self.needs_presence_repush = false;
        self.resume_requested = false;
        self.resume_probe_active = false;
        self.last_details.clear();
        self.last_state.clear();
        self.last_rp_sent = None;
        self.unacked_since = None;
        self.last_rp_fail = None;
        self.rp_confirmed = false;
        self.unconfirmed_rp_retries = 0;
        self.consecutive_rp_failures = 0;
        self.reconnect_attempt = 0;
        self.next_reconnect_at = None;
        self.force_token_refresh = false;
        self.bootstrapped_tokens = false;
        self.pending_code_verifier = None;
        self.user_queried = false;
        self.notified_connected = false;
        self.ever_connected = false;
        self.auth_started_at = None;
        self.state = AuthState::NotConnected;
        self.state_entered_at = Instant::now();
        if let Ok(mut st) = self.shared.lock() {
            st.pending_auth = None;
            st.pending_token = None;
            st.pending_update_token = None;
            st.rp_failed = false;
            st.rp_succeeded = false;
            st.status_transitioned = false;
            st.saw_disconnected = false;
            st.last_sdk_error = None;
            st.last_sdk_error_detail = 0;
        }
    }

    /// Drives the OAuth2 PKCE + connection state machine and syncs UI state with
    /// the background worker (Android) or desktop stub.
    pub fn tick(&mut self, enabled: bool, place_name: Option<&str>) {
        self.tick_with_mode(enabled, place_name, false);
    }

    pub fn tick_with_mode(&mut self, enabled: bool, place_name: Option<&str>, playing: bool) {
        if !enabled {
            if self.active || self.state != AuthState::NotConnected || self.next_reconnect_at.is_some()
            {
                self.clear();
            }
            return;
        }

        #[cfg(target_os = "android")]
        {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(self.last_tick);
            let gap_resumed = elapsed >= RESUME_GAP_THRESHOLD;
            if gap_resumed {
                self.resume_requested = true;
            }
            let trimmed_name = place_name.map(str::trim).filter(|s| !s.is_empty());
            // Throttle idle snapshot polling to 4 Hz when place_name & resume state are unchanged.
            static LAST_NAME_HASH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let name_hash = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                trimmed_name.hash(&mut h);
                playing.hash(&mut h);
                h.finish().max(1)
            };
            let prev_hash = LAST_NAME_HASH.load(std::sync::atomic::Ordering::Relaxed);
            if self.worker.is_some()
                && !self.resume_requested
                && name_hash == prev_hash
                && elapsed < std::time::Duration::from_millis(250)
            {
                return;
            }
            self.last_tick = now;
            LAST_NAME_HASH.store(name_hash, std::sync::atomic::Ordering::Relaxed);

            let details = match trimmed_name {
                Some(name) => {
                    let action = if playing { "Playtesting" } else { "Editing" };
                    let mut s = format!("{action} {name}");
                    if s.len() > 120 {
                        let cut = s.floor_char_boundary(120);
                        s.truncate(cut);
                    }
                    s
                }
                None => "Browsing Start Page".to_string(),
            };
            let state = if playing { "Testing a Roblox experience" } else if place_name.map(str::trim).is_some_and(|s| !s.is_empty()) { "" } else { "Ready to create" }.to_string();

            self.ensure_worker();
            if let Some(handle) = self.worker.as_ref() {
                let mut should_wake = false;
                if let Ok(mut w) = handle.shared.0.lock() {
                    if !w.enabled || w.details != details || w.state_text != state {
                        w.enabled = true;
                        w.details = details;
                        w.state_text = state;
                        w.input_dirty = true;
                        should_wake = true;
                    }
                    if self.resume_requested {
                        self.resume_requested = false;
                        w.resume_requested = true;
                        should_wake = true;
                    }
                    self.state = w.snapshot.state.clone();
                    self.connected_user = w.snapshot.connected_user.clone();
                    self.active = w.snapshot.active;
                    self.rp_confirmed = w.snapshot.rp_confirmed;
                    self.bootstrapped_tokens = w.snapshot.bootstrapped_tokens;
                    self.next_reconnect_at = w.snapshot.next_reconnect_at;
                    while let Some(notice) = w.notices.pop_front() {
                        self.notices.push_back(notice);
                    }
                }
                if should_wake {
                    handle.shared.1.notify_all();
                }
            }
        }

        #[cfg(not(target_os = "android"))]
        {
            let details = match place_name.map(str::trim).filter(|s| !s.is_empty()) {
                Some(name) => {
                    let action = if playing { "Playtesting" } else { "Editing" };
                    let mut s = format!("{action} {name}");
                    if s.len() > 120 {
                        let cut = s.floor_char_boundary(120);
                        s.truncate(cut);
                    }
                    s
                }
                None => "Browsing Start Page".to_string(),
            };
            let state = if playing { "Testing a Roblox experience" } else if place_name.map(str::trim).is_some_and(|s| !s.is_empty()) { "" } else { "Ready to create" }.to_string();
            let now = Instant::now();
            if now.saturating_duration_since(self.last_tick) >= RESUME_GAP_THRESHOLD {
                self.notify_app_resumed();
            }
            self.last_tick = now;
            self.check_auth_timeout();
            if !self.active || self.last_details != details || self.last_state != state {
                self.last_details = details;
                self.last_state = state;
                self.active = true;
            }
            if self.last_poll.elapsed() >= self.state.poll_interval() {
                self.last_poll = Instant::now();
            }
        }
    }

    pub fn clear(&mut self) {
        self.reset_local_fields();
        #[cfg(target_os = "android")]
        if let Some(handle) = self.worker.as_ref() {
            if let Ok(mut w) = handle.shared.0.lock() {
                w.enabled = false;
                w.pending_authorize = false;
                w.pending_clear = true;
                w.resume_requested = false;
                w.notices.clear();
                w.snapshot = WorkerSnapshot::default();
            }
            handle.shared.1.notify_all();
        } else {
            self.clear_local_sdk();
        }
    }
}

impl Drop for DiscordRpc {
    fn drop(&mut self) {
        #[cfg(target_os = "android")]
        if let Some(mut handle) = self.worker.take() {
            if let Ok(mut w) = handle.shared.0.lock() {
                w.enabled = false;
                w.shutdown = true;
            }
            handle.shared.1.notify_all();
            if let Some(lock) = WORKER_WAKE.get() {
                if let Ok(mut guard) = lock.lock() {
                    if guard
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, &handle.shared))
                    {
                        *guard = None;
                    }
                }
            }
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
        }
        #[cfg(target_os = "android")]
        if let (Some(lib), Some(mut client)) = (self.lib.as_ref(), self.client.take()) {
            unsafe {
                if self.active {
                    (lib.client_clear_rp)(&mut client);
                }
                (lib.client_disconnect)(&mut client);
                (lib.client_drop)(&mut client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_expiry_validation() {
        let now = 1_700_000_000u64;
        // Empty token is never valid.
        assert!(!is_token_valid("", now + 3600, now));
        // Zero expiry is treated as expired.
        assert!(!is_token_valid("tok", 0, now));
        // Within safety margin (<= 60s remaining) is treated as expired.
        assert!(!is_token_valid("tok", now + TOKEN_EXPIRY_MARGIN_SECS, now));
        assert!(!is_token_valid("tok", now + 10, now));
        // Beyond safety margin is valid.
        assert!(is_token_valid("tok", now + TOKEN_EXPIRY_MARGIN_SECS + 1, now));
        assert!(is_token_valid("tok", now + 604_800, now));
    }

    #[test]
    fn compute_expires_at_handles_edge_cases() {
        assert_eq!(compute_expires_at(1_000, 0), 0);
        assert_eq!(compute_expires_at(1_000, -5), 0);
        assert_eq!(compute_expires_at(1_000, 3600), 4_600);
    }

    #[test]
    fn status_labels_and_poll_intervals() {
        assert_eq!(AuthState::NotConnected.label(), "Not connected");
        assert_eq!(AuthState::Authorizing.label(), "Authorizing...");
        assert_eq!(AuthState::ExchangingToken.label(), "Authorizing...");
        assert_eq!(AuthState::RefreshingToken.label(), "Connecting...");
        assert_eq!(AuthState::UpdatingToken.label(), "Connecting...");
        assert_eq!(AuthState::Connecting.label(), "Connecting...");
        assert_eq!(AuthState::Connected.label(), "Connected");
        assert_eq!(AuthState::Error("denied".into()).label(), "Error: denied");

        assert_eq!(AuthState::Authorizing.poll_interval(), CALLBACK_POLL_ACTIVE);
        assert_eq!(AuthState::Connecting.poll_interval(), CALLBACK_POLL_ACTIVE);
        assert_eq!(AuthState::Connected.poll_interval(), CALLBACK_POLL_IDLE);
        assert_eq!(AuthState::NotConnected.poll_interval(), CALLBACK_POLL_IDLE);
    }

    #[test]
    fn default_state_and_clear_reset() {
        let mut rpc = DiscordRpc::default();
        assert_eq!(rpc.status_label(), "Not connected");
        assert!(!rpc.is_connected());

        rpc.begin_authorize();
        assert_eq!(rpc.status_label(), "Authorizing...");

        rpc.clear();
        assert_eq!(rpc.status_label(), "Not connected");
        assert!(!rpc.active);
    }

    #[test]
    fn format_connected_user_and_status_label() {
        assert_eq!(format_connected_user("", ""), None);
        assert_eq!(format_connected_user("alice", ""), Some("alice".to_string()));
        assert_eq!(format_connected_user("@alice", "Alice"), Some("alice".to_string()));
        assert_eq!(
            format_connected_user("alice", "Alice Dev"),
            Some("Alice Dev (@alice)".to_string())
        );
        assert_eq!(format_connected_user("", "Alice Dev"), Some("Alice Dev".to_string()));

        let mut rpc = DiscordRpc::default();
        rpc.state = AuthState::Connected;
        assert_eq!(rpc.status_label(), "Connected");
        assert_eq!(rpc.connected_username(), None);

        rpc.connected_user = Some("alice".to_string());
        assert_eq!(rpc.connected_username(), Some("alice"));
        assert_eq!(rpc.status_label(), "Connected as @alice");

        rpc.connected_user = Some("Alice Dev (@alice)".to_string());
        assert_eq!(rpc.status_label(), "Connected as Alice Dev (@alice)");
    }

    #[test]
    fn auth_timeout_emits_error_notice_and_flags_missing_tokens() {
        rustudio_core::rustudio_settings::clear_discord_tokens();

        let mut rpc = DiscordRpc::default();
        rpc.begin_authorize();
        assert_eq!(rpc.state, AuthState::Authorizing);
        assert!(rpc.take_notice().is_none());
        assert!(!rpc.auth_failed_without_tokens());

        // Simulate elapsed time past AUTH_TIMEOUT.
        rpc.auth_started_at = Some(Instant::now() - AUTH_TIMEOUT - Duration::from_secs(1));
        rpc.tick(true, Some("TestPlace"));

        assert_eq!(
            rpc.state,
            AuthState::Error("Authorization timed out or was cancelled".to_string())
        );
        assert!(rpc.auth_failed_without_tokens());
        assert_eq!(
            rpc.take_notice(),
            Some((
                true,
                "Discord connection failed: Authorization timed out or was cancelled".to_string()
            ))
        );
        // Notice queue is one-shot.
        assert!(rpc.take_notice().is_none());

        // If tokens exist, auth_failed_without_tokens returns false.
        rustudio_core::rustudio_settings::set_discord_tokens("acc", "ref", 9_999_999_999);
        assert!(!rpc.auth_failed_without_tokens());
        rustudio_core::rustudio_settings::clear_discord_tokens();
    }

    #[test]
    fn disconnect_clears_tokens_username_and_resets_state() {
        rustudio_core::rustudio_settings::set_discord_tokens("acc", "ref", 9_999_999_999);
        rustudio_core::rustudio_settings::set_discord_username("alice");

        let mut rpc = DiscordRpc::default();
        rpc.state = AuthState::Connected;
        rpc.connected_user = Some("alice".to_string());
        rpc.active = true;

        rpc.disconnect();

        assert_eq!(rpc.state, AuthState::NotConnected);
        assert_eq!(rpc.connected_username(), None);
        assert_eq!(rpc.status_label(), "Not connected");
        assert!(!rpc.active);
        assert_eq!(
            rustudio_core::rustudio_settings::discord_tokens(),
            rustudio_core::rustudio_settings::DiscordTokens::default()
        );
    }

    fn valid_tokens(now_unix: u64) -> rustudio_core::rustudio_settings::DiscordTokens {
        rustudio_core::rustudio_settings::DiscordTokens {
            discord_access_token: "access_ok".to_string(),
            discord_refresh_token: "refresh_ok".to_string(),
            discord_token_expires_at: now_unix + 3600,
            discord_username: "alice".to_string(),
        }
    }

    #[test]
    fn reconnect_backoff_is_exponential_and_capped_indefinitely() {
        assert_eq!(reconnect_backoff(0), Duration::from_secs(2));
        assert_eq!(reconnect_backoff(1), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(2), Duration::from_secs(8));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(15));
        assert_eq!(reconnect_backoff(4), Duration::from_secs(30));
        assert_eq!(reconnect_backoff(10), Duration::from_secs(30));
        assert_eq!(reconnect_backoff(1000), Duration::from_secs(30));
    }

    #[test]
    fn disconnect_triggers_auto_reconnect_and_re_broadcasts_cached_presence() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);

        // Bootstrap with valid token -> UpdateToken.
        let actions = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(actions, vec![SdkAction::UpdateToken("access_ok".to_string())]);
        assert_eq!(rpc.state, AuthState::UpdatingToken);

        // UpdateToken succeeds -> Connect.
        rpc.shared.lock().unwrap().pending_update_token = Some(Ok(()));
        let actions = rpc.step_state_machine(
            t0 + Duration::from_millis(50),
            unix0,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(actions, vec![SdkAction::Connect]);
        assert_eq!(rpc.state, AuthState::Connecting);

        // SDK becomes Ready -> QueryCurrentUser + PushPresence, one-shot connected notice.
        let t_ready = t0 + Duration::from_millis(200);
        let actions = rpc.step_state_machine(
            t_ready,
            unix0,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.state, AuthState::Connected);
        assert!(actions.contains(&SdkAction::QueryCurrentUser));
        assert!(actions.contains(&SdkAction::PushPresence {
            details: "Editing Baseplate".to_string(),
            state: "MobileStudio".to_string(),
            start_ms: rpc.session_start_ms,
        }));
        assert!(rpc.take_notice().is_some());

        // Network drops -> STATUS_DISCONNECTED. Must schedule reconnect with 2s backoff
        // and NOT emit an error notice or drop tokens.
        let t_drop = t_ready + Duration::from_secs(5);
        let actions = rpc.step_state_machine(
            t_drop,
            unix0 + 5,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.is_empty());
        assert_eq!(rpc.state, AuthState::Connecting);
        assert_eq!(rpc.reconnect_attempt, 1);
        assert_eq!(rpc.next_reconnect_at, Some(t_drop + Duration::from_secs(2)));
        assert!(rpc.take_notice().is_none());

        // Before backoff elapses -> still waiting.
        let actions = rpc.step_state_machine(
            t_drop + Duration::from_secs(1),
            unix0 + 6,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.is_empty());

        // Backoff elapses -> immediately retries UpdateToken -> Connect.
        let t_retry = t_drop + Duration::from_secs(2);
        let actions = rpc.step_state_machine(
            t_retry,
            unix0 + 7,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(actions, vec![SdkAction::UpdateToken("access_ok".to_string())]);

        // Reconnect succeeds -> STATUS_READY resets backoff and IMMEDIATELY re-pushes
        // cached presence with original session_start_ms, without spamming notices.
        rpc.shared.lock().unwrap().pending_update_token = Some(Ok(()));
        let _ = rpc.step_state_machine(
            t_retry + Duration::from_millis(50),
            unix0 + 7,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        let actions = rpc.step_state_machine(
            t_retry + Duration::from_millis(200),
            unix0 + 7,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.state, AuthState::Connected);
        assert_eq!(rpc.reconnect_attempt, 0);
        assert_eq!(rpc.next_reconnect_at, None);
        assert!(actions.contains(&SdkAction::PushPresence {
            details: "Editing Baseplate".to_string(),
            state: "MobileStudio".to_string(),
            start_ms: rpc.session_start_ms,
        }));
        assert!(rpc.take_notice().is_none());
    }

    #[test]
    fn editing_presence_without_secondary_line_is_sent_after_mode_change() {
        let mut rpc = DiscordRpc::default();
        let now = Instant::now();
        let unix = 1_700_000_000u64;
        let tokens = valid_tokens(unix);
        rpc.bootstrapped_tokens = true;
        rpc.step_state_machine(now, unix, STATUS_READY, "Playtesting Map Making", "Testing a Roblox experience", &tokens);
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let actions = rpc.step_state_machine(now + Duration::from_secs(1), unix + 1, STATUS_READY, "Editing Map Making", "", &tokens);
        assert!(actions.iter().any(|action| matches!(action, SdkAction::PushPresence { details, state, .. } if details == "Editing Map Making" && state.is_empty())));
    }

    #[test]
    fn fast_internal_sdk_reconnect_and_periodic_refresh_repush_presence() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Initial Ready push.
        let actions = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Obby",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));

        // Steady tick 1s later -> no redundant push.
        let actions = rpc.step_state_machine(
            t0 + Duration::from_secs(1),
            unix0 + 1,
            STATUS_READY,
            "Editing Obby",
            "RustudioAndroid",
            &toks,
        );
        assert!(!actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));

        // Fast internal SDK reconnect (Ready -> Reconnecting -> Ready between ticks):
        // status_transitioned flag MUST force immediate re-broadcast of unchanged presence.
        rpc.shared.lock().unwrap().status_transitioned = true;
        let t_reconn = t0 + Duration::from_secs(2);
        let actions = rpc.step_state_machine(
            t_reconn,
            unix0 + 2,
            STATUS_READY,
            "Editing Obby",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing Obby".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );

        // Simulate SDK ACK for the reconnect push so steady-state periodic refresh is tested.
        rpc.shared.lock().unwrap().rp_succeeded = true;
        // Periodic refresh after PRESENCE_REFRESH_INTERVAL (55s) -> re-broadcasts presence.
        // Keep last_tick advancing in 5s steps so resume-gap detection does not trigger.
        for step in 1..11 {
            let cur = t_reconn + Duration::from_secs(step * 5);
            let a = rpc.step_state_machine(
                cur,
                unix0 + 2 + step * 5,
                STATUS_READY,
                "Editing Obby",
                "RustudioAndroid",
                &toks,
            );
            assert!(!a.iter().any(|x| matches!(x, SdkAction::PushPresence { .. })));
        }
        let t_periodic = t_reconn + PRESENCE_REFRESH_INTERVAL;
        let actions = rpc.step_state_machine(
            t_periodic,
            unix0 + 2 + PRESENCE_REFRESH_INTERVAL.as_secs(),
            STATUS_READY,
            "Editing Obby",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing Obby".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );
    }

    #[test]
    fn zombie_session_rp_failures_and_stalled_connect_watchdog_force_reconnect() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Connected & Ready.
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Arena",
            "RustudioAndroid",
            &toks,
        );

        // Simulate MAX_CONSECUTIVE_RP_FAILURES consecutive UpdateRichPresence failures
        // while SDK still claims STATUS_READY (zombie socket).
        let mut now = t0;
        for i in 1..MAX_CONSECUTIVE_RP_FAILURES {
            now += RP_RETRY_COOLDOWN;
            rpc.shared.lock().unwrap().rp_failed = true;
            let actions = rpc.step_state_machine(
                now,
                unix0 + (i as u64) * 3,
                STATUS_READY,
                "Editing Arena",
                "RustudioAndroid",
                &toks,
            );
            assert!(!actions.contains(&SdkAction::Disconnect));
        }

        // The 3rd consecutive failure forces Disconnect + backoff reconnect.
        now += RP_RETRY_COOLDOWN;
        rpc.shared.lock().unwrap().rp_failed = true;
        let actions = rpc.step_state_machine(
            now,
            unix0 + 12,
            STATUS_READY,
            "Editing Arena",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.contains(&SdkAction::Disconnect));
        assert_eq!(rpc.state, AuthState::Connecting);
        assert!(rpc.next_reconnect_at.is_some());

        // Now test stalled Connecting watchdog (CONNECT_TIMEOUT).
        let mut rpc2 = DiscordRpc::default();
        rpc2.bootstrapped_tokens = true;
        rpc2.state = AuthState::Connecting;
        rpc2.state_entered_at = t0;
        rpc2.last_tick = t0 + CONNECT_TIMEOUT - Duration::from_secs(1);
        let actions = rpc2.step_state_machine(
            t0 + CONNECT_TIMEOUT,
            unix0 + CONNECT_TIMEOUT.as_secs(),
            STATUS_CONNECTING,
            "Editing Arena",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(actions, vec![SdkAction::Disconnect]);
        assert!(rpc2.next_reconnect_at.is_some());
    }

    #[test]
    fn transient_refresh_error_preserves_tokens_while_permanent_error_clears_them() {
        rustudio_core::rustudio_settings::set_discord_tokens("old_acc", "old_ref", 100);
        let unix0 = 1_700_000_000u64;
        let expired_toks = rustudio_core::rustudio_settings::DiscordTokens {
            discord_access_token: "old_acc".to_string(),
            discord_refresh_token: "old_ref".to_string(),
            discord_token_expires_at: 100,
            discord_username: "alice".to_string(),
        };

        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        // Bootstrap sees expired access token -> RefreshToken.
        let actions = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_DISCONNECTED,
            "Editing Map",
            "RustudioAndroid",
            &expired_toks,
        );
        assert_eq!(actions, vec![SdkAction::RefreshToken("old_ref".to_string())]);
        assert_eq!(rpc.state, AuthState::RefreshingToken);

        // Transient network error (DNS/timeout): tokens MUST NOT be cleared; backoff scheduled.
        rpc.shared.lock().unwrap().pending_token =
            Some(TokenExchangeOutcome::Err("network timeout (code 503)".to_string()));
        let t1 = t0 + Duration::from_secs(1);
        let _ = rpc.step_state_machine(
            t1,
            unix0 + 1,
            STATUS_DISCONNECTED,
            "Editing Map",
            "RustudioAndroid",
            &expired_toks,
        );
        assert_eq!(rpc.state, AuthState::Connecting);
        assert!(rpc.next_reconnect_at.is_some());
        assert_eq!(
            rustudio_core::rustudio_settings::discord_tokens().discord_refresh_token,
            "old_ref"
        );
        assert!(!rpc.auth_failed_without_tokens());

        // Permanent revocation error (invalid_grant): tokens MUST be cleared and auth failed.
        rpc.next_reconnect_at = None;
        rpc.state = AuthState::RefreshingToken;
        rpc.shared.lock().unwrap().pending_token =
            Some(TokenExchangeOutcome::Err("invalid_grant (code 400)".to_string()));
        let t2 = t1 + Duration::from_secs(1);
        let _ = rpc.step_state_machine(
            t2,
            unix0 + 2,
            STATUS_DISCONNECTED,
            "Editing Map",
            "RustudioAndroid",
            &expired_toks,
        );
        assert!(matches!(rpc.state, AuthState::Error(_)));
        assert!(rpc.auth_failed_without_tokens());
        assert!(rustudio_core::rustudio_settings::discord_tokens()
            .discord_refresh_token
            .is_empty());
    }

    #[test]
    fn resume_gap_wakes_backoff_and_re_broadcasts_and_repaint_interval_stays_alive() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Connected (before ACK) -> active repaint interval; after ACK -> idle (500ms).
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing City",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.next_repaint_interval(true), Some(REPAINT_INTERVAL_ACTIVE));
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let _ = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_READY,
            "Editing City",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.next_repaint_interval(true), Some(REPAINT_INTERVAL_IDLE));
        assert_eq!(rpc.next_repaint_interval(false), None);

        // Simulate Android background/Doze sleep > RESUME_GAP_THRESHOLD while still Ready.
        let t_resume = t0 + RESUME_GAP_THRESHOLD + Duration::from_secs(5);
        let actions = rpc.step_state_machine(
            t_resume,
            unix0 + 15,
            STATUS_READY,
            "Editing City",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing City".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );

        // Simulate waiting in long 30s backoff then resuming from background -> wakes immediately.
        rpc.state = AuthState::Connecting;
        rpc.reconnect_attempt = 5;
        rpc.next_reconnect_at = Some(t_resume + Duration::from_secs(30));
        rpc.last_tick = t_resume;
        let t_resume2 = t_resume + RESUME_GAP_THRESHOLD + Duration::from_secs(2);
        let actions = rpc.step_state_machine(
            t_resume2,
            unix0 + 27,
            STATUS_DISCONNECTED,
            "Editing City",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.reconnect_attempt, 0);
        assert_eq!(actions, vec![SdkAction::UpdateToken("access_ok".to_string())]);
    }

    #[test]
    fn proactive_token_refresh_while_connected_updates_token_without_dropping() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Initial connection.
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Game",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.state, AuthState::Connected);

        // Simulate SDK confirming the initial presence push before testing proactive token refresh.
        rpc.rp_confirmed = true;

        // Advance time so token is inside TOKEN_EXPIRY_MARGIN_SECS and TOKEN_CHECK_INTERVAL elapsed.
        let nearing_expiry_toks = rustudio_core::rustudio_settings::DiscordTokens {
            discord_access_token: "access_ok".to_string(),
            discord_refresh_token: "refresh_ok".to_string(),
            discord_token_expires_at: unix0 + 30 + TOKEN_EXPIRY_MARGIN_SECS - 5,
            discord_username: "alice".to_string(),
        };
        rpc.last_tick = t0 + TOKEN_CHECK_INTERVAL - Duration::from_secs(1);
        let t_check = t0 + TOKEN_CHECK_INTERVAL;
        let actions = rpc.step_state_machine(
            t_check,
            unix0 + 30,
            STATUS_READY,
            "Editing Game",
            "RustudioAndroid",
            &nearing_expiry_toks,
        );
        assert_eq!(actions, vec![SdkAction::RefreshToken("refresh_ok".to_string())]);
        assert_eq!(rpc.state, AuthState::RefreshingToken);

        // Refresh succeeds -> UpdateToken.
        rpc.shared.lock().unwrap().pending_token = Some(TokenExchangeOutcome::Ok {
            access_token: "fresh_acc".to_string(),
            refresh_token: "fresh_ref".to_string(),
            expires_in: 604_800,
        });
        let actions = rpc.step_state_machine(
            t_check + Duration::from_millis(100),
            unix0 + 30,
            STATUS_READY,
            "Editing Game",
            "RustudioAndroid",
            &nearing_expiry_toks,
        );
        assert_eq!(actions, vec![SdkAction::UpdateToken("fresh_acc".to_string())]);

        // UpdateToken succeeds while still STATUS_READY -> stays Connected and re-pushes presence.
        rpc.shared.lock().unwrap().pending_update_token = Some(Ok(()));
        let actions = rpc.step_state_machine(
            t_check + Duration::from_millis(200),
            unix0 + 30,
            STATUS_READY,
            "Editing Game",
            "RustudioAndroid",
            &nearing_expiry_toks,
        );
        assert_eq!(rpc.state, AuthState::Connected);
        assert!(actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));
        rustudio_core::rustudio_settings::clear_discord_tokens();
    }

    #[test]
    fn cold_start_unconfirmed_presence_retries_fast_at_3s_instead_of_60s() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Initial STATUS_READY push (no ACK arrives — simulates Discord mobile Gateway silent drop).
        let actions = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));
        assert!(!rpc.rp_confirmed);

        // At +2s (< POST_CONNECT_VERIFY_DELAY): no retry yet.
        let actions = rpc.step_state_machine(
            t0 + Duration::from_secs(2),
            unix0 + 2,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.is_empty());

        // At +3s (POST_CONNECT_VERIFY_DELAY): fast verification push fires automatically!
        let t_verify = t0 + POST_CONNECT_VERIFY_DELAY;
        let actions = rpc.step_state_machine(
            t_verify,
            unix0 + 3,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing Baseplate".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );
        assert_eq!(rpc.unconfirmed_rp_retries, 1);

        // Once SDK ACKs the push, no further verification retries fire.
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let actions = rpc.step_state_machine(
            t_verify + Duration::from_secs(4),
            unix0 + 7,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.is_empty());
        assert!(rpc.rp_confirmed);
        assert_eq!(rpc.unconfirmed_rp_retries, 0);
    }

    #[test]
    fn cold_start_empty_tokens_does_not_latch_bootstrap_and_connects_when_tokens_appear() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let empty = rustudio_core::rustudio_settings::DiscordTokens::default();

        // First tick before settings/tokens are available: must NOT latch bootstrapped_tokens.
        let actions = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_DISCONNECTED,
            "Browsing Start Page",
            "RustudioAndroid",
            &empty,
        );
        assert!(actions.is_empty());
        assert!(!rpc.bootstrapped_tokens);
        assert_eq!(rpc.next_repaint_interval(true), Some(REPAINT_INTERVAL_ACTIVE));

        // Next tick once saved tokens are loaded: immediately emits UpdateToken with zero backoff!
        let toks = valid_tokens(unix0);
        let actions = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_DISCONNECTED,
            "Browsing Start Page",
            "RustudioAndroid",
            &toks,
        );
        assert!(rpc.bootstrapped_tokens);
        assert_eq!(actions, vec![SdkAction::UpdateToken("access_ok".to_string())]);
        assert_eq!(rpc.connected_username(), Some("alice"));
    }

    #[test]
    fn cold_start_empty_details_defers_push_until_non_empty() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // STATUS_READY arrives while details is empty -> must not push empty strings.
        let actions = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "   ",
            "RustudioAndroid",
            &toks,
        );
        assert!(!actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));
        assert!(!rpc.active);

        // Once place details arrive -> immediately pushes presence.
        let actions = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing Baseplate".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );
    }

    #[test]
    fn notify_app_resumed_triggers_immediate_repush_and_wakes_backoff() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Connected and confirmed.
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Parkour",
            "RustudioAndroid",
            &toks,
        );
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let _ = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_READY,
            "Editing Parkour",
            "RustudioAndroid",
            &toks,
        );
        assert!(rpc.rp_confirmed);

        // Quick 2-second app switch (< RESUME_GAP_THRESHOLD) with explicit notify_app_resumed():
        // MUST still immediately re-assert Rich Presence!
        rpc.notify_app_resumed();
        let t1 = t0 + Duration::from_secs(2);
        let actions = rpc.step_state_machine(
            t1,
            unix0 + 2,
            STATUS_READY,
            "Editing Parkour",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing Parkour".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );
        assert!(rpc.resume_probe_active);

        // Now test waking a long 30s reconnect backoff immediately on notify_app_resumed().
        rpc.state = AuthState::Connecting;
        rpc.reconnect_attempt = 4;
        rpc.next_reconnect_at = Some(t1 + Duration::from_secs(30));
        rpc.notify_app_resumed();
        assert_eq!(rpc.reconnect_attempt, 0);
        let actions = rpc.step_state_machine(
            t1 + Duration::from_secs(1),
            unix0 + 3,
            STATUS_DISCONNECTED,
            "Editing Parkour",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(actions, vec![SdkAction::UpdateToken("access_ok".to_string())]);
    }

    #[test]
    fn notify_app_resumed_global_signals_state_machine_without_gap() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Lobby",
            "RustudioAndroid",
            &toks,
        );
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let _ = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_READY,
            "Editing Lobby",
            "RustudioAndroid",
            &toks,
        );

        // Simulate Android JNI onResume bumping the global epoch after only 1 second.
        notify_app_resumed_global();
        let actions = rpc.step_state_machine(
            t0 + Duration::from_secs(1),
            unix0 + 1,
            STATUS_READY,
            "Editing Lobby",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(
            actions,
            vec![SdkAction::PushPresence {
                details: "Editing Lobby".to_string(),
                state: "MobileStudio".to_string(),
                start_ms: rpc.session_start_ms,
            }]
        );
    }

    #[test]
    fn unacknowledged_post_resume_probe_forces_clean_reconnect_on_zombie_socket() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Connected & confirmed before backgrounding.
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Tower",
            "RustudioAndroid",
            &toks,
        );
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let _ = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_READY,
            "Editing Tower",
            "RustudioAndroid",
            &toks,
        );

        // App resumes; SDK still claims STATUS_READY, but the TCP socket is frozen/blackholed
        // so UpdateRichPresence ACKs never arrive.
        rpc.notify_app_resumed();
        let mut now = t0 + Duration::from_secs(2);
        let actions = rpc.step_state_machine(
            now,
            unix0 + 2,
            STATUS_READY,
            "Editing Tower",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));

        // Fast retries 1 and 2 fire at +3s intervals without ACK.
        for _ in 0..MAX_UNCONFIRMED_RP_RETRIES {
            now += POST_CONNECT_VERIFY_DELAY;
            let a = rpc.step_state_machine(
                now,
                unix0 + 10,
                STATUS_READY,
                "Editing Tower",
                "RustudioAndroid",
                &toks,
            );
            assert!(a.iter().any(|x| matches!(x, SdkAction::PushPresence { .. })));
        }

        // After all retries remain unacknowledged, zombie-socket recovery MUST emit Disconnect
        // and schedule a clean reconnect!
        now += POST_CONNECT_VERIFY_DELAY;
        let actions = rpc.step_state_machine(
            now,
            unix0 + 20,
            STATUS_READY,
            "Editing Tower",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.contains(&SdkAction::Disconnect));
        assert_eq!(rpc.state, AuthState::Connecting);
        assert!(rpc.next_reconnect_at.is_some());
    }

    #[test]
    fn gateway_close_code_classification_and_4004_forces_proactive_token_refresh() {
        // Transient / resumable close codes -> ResumeReconnect.
        for code in [0, 1000, 1001, 1006, 4000, 4001, 4002, 4003, 4005, 4008] {
            assert_eq!(
                classify_gateway_close_code(code),
                GatewayCloseAction::ResumeReconnect,
                "code {code} should resume reconnect"
            );
        }
        // Non-resumable session close codes -> FreshReconnect (never permanently exit).
        for code in [4007, 4009, 4010, 4011, 4012, 4013, 4014] {
            assert_eq!(
                classify_gateway_close_code(code),
                GatewayCloseAction::FreshReconnect,
                "code {code} should fresh reconnect"
            );
        }
        // Authentication close codes -> ForceTokenRefreshAndReconnect.
        assert_eq!(
            classify_gateway_close_code(4004),
            GatewayCloseAction::ForceTokenRefreshAndReconnect
        );
        assert_eq!(
            classify_gateway_close_code(401),
            GatewayCloseAction::ForceTokenRefreshAndReconnect
        );

        // State machine: Connected with locally "valid" access token, then Gateway closes
        // with 4004 -> MUST force RefreshToken on reconnect instead of reusing stale token!
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Citadel",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.state, AuthState::Connected);

        rpc.shared.lock().unwrap().last_sdk_error_detail = 4004;
        let t_drop = t0 + Duration::from_secs(2);
        let _ = rpc.step_state_machine(
            t_drop,
            unix0 + 2,
            STATUS_DISCONNECTED,
            "Editing Citadel",
            "RustudioAndroid",
            &toks,
        );
        assert!(rpc.force_token_refresh);
        assert_eq!(rpc.state, AuthState::Connecting);
        assert!(rpc.next_reconnect_at.is_some());

        // When backoff elapses, MUST emit RefreshToken (not UpdateToken with stale access token).
        let t_retry = t_drop + Duration::from_secs(2);
        let actions = rpc.step_state_machine(
            t_retry,
            unix0 + 4,
            STATUS_DISCONNECTED,
            "Editing Citadel",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(actions, vec![SdkAction::RefreshToken("refresh_ok".to_string())]);
        assert_eq!(rpc.state, AuthState::RefreshingToken);
    }

    #[test]
    fn steady_background_heartbeat_ack_timeout_12s_recovers_zombie_socket() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Connected & confirmed initially.
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Dungeon",
            "RustudioAndroid",
            &toks,
        );
        rpc.shared.lock().unwrap().rp_succeeded = true;
        let _ = rpc.step_state_machine(
            t0 + Duration::from_millis(100),
            unix0,
            STATUS_READY,
            "Editing Dungeon",
            "RustudioAndroid",
            &toks,
        );
        assert!(rpc.rp_confirmed);
        assert!(!rpc.resume_probe_active);

        // Advance smoothly in 5s steps to trigger the 55s periodic presence keepalive in
        // steady background (resume_probe_active remains false).
        for step in 1..11 {
            let cur = t0 + Duration::from_secs(step * 5);
            let _ = rpc.step_state_machine(
                cur,
                unix0 + step * 5,
                STATUS_READY,
                "Editing Dungeon",
                "RustudioAndroid",
                &toks,
            );
        }
        let t_keepalive = t0 + PRESENCE_REFRESH_INTERVAL;
        let actions = rpc.step_state_machine(
            t_keepalive,
            unix0 + PRESENCE_REFRESH_INTERVAL.as_secs(),
            STATUS_READY,
            "Editing Dungeon",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.iter().any(|a| matches!(a, SdkAction::PushPresence { .. })));
        assert!(!rpc.resume_probe_active);
        assert_eq!(rpc.unacked_since, Some(t_keepalive));

        // Socket is silently blackholed in background (no ACK arrives).
        // Tick smoothly at +5s and +11s (< HEARTBEAT_ACK_TIMEOUT): not yet disconnected.
        for offset in [5u64, 11u64] {
            let actions = rpc.step_state_machine(
                t_keepalive + Duration::from_secs(offset),
                unix0 + PRESENCE_REFRESH_INTERVAL.as_secs() + offset,
                STATUS_READY,
                "Editing Dungeon",
                "RustudioAndroid",
                &toks,
            );
            assert!(!actions.contains(&SdkAction::Disconnect));
        }

        // At +12s (HEARTBEAT_ACK_TIMEOUT): zombie socket MUST trigger Disconnect + reconnect!
        let actions = rpc.step_state_machine(
            t_keepalive + HEARTBEAT_ACK_TIMEOUT,
            unix0 + PRESENCE_REFRESH_INTERVAL.as_secs() + HEARTBEAT_ACK_TIMEOUT.as_secs(),
            STATUS_READY,
            "Editing Dungeon",
            "RustudioAndroid",
            &toks,
        );
        assert!(actions.contains(&SdkAction::Disconnect));
        assert_eq!(rpc.state, AuthState::Connecting);
        assert!(rpc.next_reconnect_at.is_some());
    }

    #[test]
    fn proactive_token_refresh_window_55s_cadence_and_network_switch_wakeup() {
        assert_eq!(PRESENCE_REFRESH_INTERVAL, Duration::from_secs(55));
        assert_eq!(HEARTBEAT_ACK_TIMEOUT, Duration::from_secs(12));
        assert_eq!(TOKEN_EXPIRY_MARGIN_SECS, 600);

        let now_unix = 1_700_000_000u64;
        // Token expiring in 9 minutes (540s < 600s) triggers proactive refresh well ahead of expiry.
        assert!(!is_token_valid("acc", now_unix + 540, now_unix));
        // Token expiring in 11 minutes (660s > 600s) is still valid.
        assert!(is_token_valid("acc", now_unix + 660, now_unix));

        // Network switch hook (Wi-Fi <-> cellular) wakes long 30s backoff immediately.
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let toks = valid_tokens(now_unix);
        rpc.bootstrapped_tokens = true;
        rpc.state = AuthState::Connecting;
        rpc.reconnect_attempt = 4;
        rpc.next_reconnect_at = Some(t0 + Duration::from_secs(30));

        notify_network_changed_global();
        let actions = rpc.step_state_machine(
            t0 + Duration::from_secs(1),
            now_unix + 1,
            STATUS_DISCONNECTED,
            "Editing Harbor",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.reconnect_attempt, 0);
        assert_eq!(actions, vec![SdkAction::UpdateToken("access_ok".to_string())]);
    }

    #[test]
    fn background_service_lifecycle_policy_tracks_connection_and_revocation() {
        let mut rpc = DiscordRpc::default();
        let t0 = Instant::now();
        let unix0 = 1_700_000_000u64;
        let toks = valid_tokens(unix0);
        rpc.bootstrapped_tokens = true;

        // Disabled -> service off.
        assert!(!rpc.should_run_background_service(false));
        // Idle without a connection attempt -> service off.
        assert!(!rpc.should_run_background_service(true));
        // Start the service during authorization, before the user switches apps.
        rpc.state = AuthState::Authorizing;
        assert!(rpc.should_run_background_service(true));
        rpc.state = AuthState::NotConnected;

        // Connected -> service on.
        let _ = rpc.step_state_machine(
            t0,
            unix0,
            STATUS_READY,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(rpc.should_run_background_service(true));
        assert!(!rpc.should_run_background_service(false));

        // Transient disconnect / auto-reconnect -> service MUST stay on so Android doesn't kill worker.
        let _ = rpc.step_state_machine(
            t0 + Duration::from_secs(2),
            unix0 + 2,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert_eq!(rpc.state, AuthState::Connecting);
        assert!(rpc.should_run_background_service(true));

        // Permanent revocation -> service MUST turn off cleanly.
        rpc.next_reconnect_at = None;
        rpc.state = AuthState::RefreshingToken;
        rpc.shared.lock().unwrap().pending_token =
            Some(TokenExchangeOutcome::Err("invalid_grant (code 400)".to_string()));
        let _ = rpc.step_state_machine(
            t0 + Duration::from_secs(4),
            unix0 + 4,
            STATUS_DISCONNECTED,
            "Editing Baseplate",
            "RustudioAndroid",
            &toks,
        );
        assert!(matches!(rpc.state, AuthState::Error(_)));
        assert!(!rpc.should_run_background_service(true));
    }
}
