//! Admin dashboard API client.
//!
//! Provides authenticated HTTP communication with the admin dashboard, used
//! for connectivity testing, menu sync, order sync, and module fetches.

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use reqwest::{Client, Method, StatusCode};
use serde_json::Value;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Default timeout for API requests (30 seconds).
///
/// Callers whose server-side work legitimately outlasts this (today: the
/// invoice OCR recognition step, which on a cold serverless start creates a
/// recognition worker and fetches language packs before it can answer) must
/// pass their own budget through [`fetch_from_admin_detailed_with_timeout`]
/// instead of inheriting this one.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const POS_CLIENT_VERSION_HEADER: &str = "x-pos-client-version";
const POS_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Capabilities this terminal declares on `POST /api/pos/payments`, as a
/// comma-separated list so later tokens can join it.
///
/// `platform-held-refusal-v1` (item D, founder decision 30/09/2026): the
/// server may refuse a new cash/card row on money the delivery platform holds
/// with `409 PLATFORM_HELD_ORDER`, and this terminal sets such a payment aside
/// for review instead of parking it as a sync conflict. A client that does
/// not declare it still gets a `200` and a non-counting server row.
pub(crate) const POS_CAPABILITIES_HEADER: &str = "x-pos-capabilities";
pub(crate) const POS_CAPABILITIES: &str = "platform-held-refusal-v1";

/// The capability this Main declares on `POST /api/pos/z-report/submit`.
///
/// `unit-shifts-z-gate-v1` (founder rule 13/10/2026: phones hand over to the
/// Main, and no Z runs while a phone shift of the unit is open): the server
/// may refuse the Z with `409 Z_REPORT_UNIT_SHIFTS_OPEN`, naming the open
/// phone shifts, and this terminal keeps its queued Z waiting until they
/// close instead of parking it as a conflict. A till that does not declare it
/// is never refused for phone shifts.
pub(crate) const UNIT_SHIFTS_Z_GATE_CAPABILITY: &str = "unit-shifts-z-gate-v1";

/// The capabilities to declare on one request, if it is one that reads them.
pub(crate) fn pos_capabilities_for(method: &str, path: &str) -> Option<&'static str> {
    if !method.eq_ignore_ascii_case("POST") {
        return None;
    }
    match path.split('?').next().unwrap_or(path).trim_end_matches('/') {
        "/api/pos/payments" => Some(POS_CAPABILITIES),
        "/api/pos/z-report/submit" => Some(UNIT_SHIFTS_Z_GATE_CAPABILITY),
        _ => None,
    }
}

/// Shared reqwest::Client â€” holds a connection pool, TLS session cache,
/// and DNS cache. Previously a fresh Client was built on every call to
/// `fetch_from_admin` and `test_connectivity`, which defeated keep-alive,
/// forced a TLS handshake per request, and could leak file descriptors
/// under load. `reqwest::Client` is cheap to clone (internally Arc-based),
/// but referencing the singleton directly avoids even that overhead. Each
/// caller sets its own timeout via `RequestBuilder::timeout()` rather
/// than the client-level default.
/// Wave 9 H2: the shared HTTP client's builder can fail â€” rarely (typically
/// only when the system TLS certificate store is unavailable on the very
/// first call), but a `.expect()` here used to panic the entire process
/// inside a Tauri command, which is uniformly worse than any API error.
///
/// The cell now stores a `Result<Client, String>`: init runs exactly once,
/// and every subsequent caller sees either `Ok(&Client)` (the cached
/// build-once client) or the same `Err` message repeated. Callers
/// propagate the error instead of panicking.
static HTTP_CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();

#[derive(Default)]
struct AccountNotice {
    received: Option<Instant>,
    state: Option<&'static str>,
}

impl AccountNotice {
    fn observe(&mut self, received: Instant, status: u16, code: Option<&str>) -> bool {
        // A slow denial body must not undo a later acceptance.
        if self.received.is_some_and(|last| last > received) {
            return false;
        }
        let state = match (status, code) {
            (401, Some("organization_pending_deletion")) => Some("closed"),
            (401, Some("organization_inactive")) => Some("inactive"),
            (200..=299, _) => None,
            _ => return false,
        };
        self.received = Some(received);
        let changed = self.state != state;
        self.state = state;
        changed
    }
}

static ACCOUNT: std::sync::Mutex<AccountNotice> = std::sync::Mutex::new(AccountNotice {
    received: None,
    state: None,
});

pub(crate) fn business_account() -> Option<&'static str> {
    ACCOUNT.lock().ok()?.state
}

pub(crate) fn observe_account_reply(received: Instant, status: u16, code: Option<&str>) {
    if let Ok(mut account) = ACCOUNT.lock() {
        if account.observe(received, status, code) {
            let _ = crate::main_thread::emit("business_account_changed", account.state);
        }
    }
}

// These callers discard failures but still need the body on success.
pub(crate) async fn observe_account_response(response: &mut reqwest::Response) {
    let received = Instant::now();
    let status = response.status().as_u16();
    if status == 401 {
        let body = read_capped_error_body(response).await;
        observe_account_body(received, status, body.as_bytes());
    } else {
        observe_account_reply(received, status, None);
    }
}

pub(crate) fn observe_account_body(received: Instant, status: u16, body: &[u8]) {
    let denial = (status == 401)
        .then(|| serde_json::from_slice::<Value>(body).ok())
        .flatten();
    observe_account_reply(
        received,
        status,
        denial.as_ref().and_then(|v| v["code"].as_str()),
    );
}

/// Unix milliseconds of the latest reply from the admin server (any HTTP
/// status below 500), process-wide; 0 until the first one.
///
/// A reply proves the terminal was online at that moment, so the incident
/// reporter never calls an outage across it. field incident: the till
/// paged "offline" from two failed `/api/health` probes while its order sync
/// was answered every 16 seconds (`incident_reporting::advance_network_outage`).
static LAST_SERVER_REPLY_MS: AtomicI64 = AtomicI64::new(0);

/// Record a reply from the admin server. Statuses of 500 and above (and
/// transport failures, which never get here) prove nothing.
pub fn note_server_reply(status: StatusCode) {
    if status.as_u16() < 500 {
        LAST_SERVER_REPLY_MS.fetch_max(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
    }
}

/// The latest reply from the admin server since this process started.
pub fn last_server_reply_at() -> Option<chrono::DateTime<chrono::Utc>> {
    match LAST_SERVER_REPLY_MS.load(Ordering::Relaxed) {
        0 => None,
        millis => chrono::DateTime::from_timestamp_millis(millis),
    }
}

fn shared_client() -> Result<&'static Client, String> {
    HTTP_CLIENT
        .get_or_init(|| {
            // Wave 11 L: explicit connect timeout prevents a stalled TCP
            // handshake (e.g. dead admin-dashboard IP, captive-portal
            // sinkhole) from hanging the shared pool indefinitely. The
            // per-request timeout (`.timeout()`) still governs the
            // overall request deadline; `connect_timeout` bounds just
            // the handshake phase.
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| format!("build shared reqwest Client: {e}"))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

// Support never follows redirects, including same-origin ones. A redirect is
// an unavailable support service, never authority to forward terminal headers.
fn support_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .build()
                .map_err(|_| "SUPPORT_TRANSPORT_UNAVAILABLE".to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}
fn client_for_admin_path(path: &str) -> Result<&'static Client, String> {
    if path.starts_with("/api/pos/support/") || path == "/api/pos/support" {
        support_client()
    } else if path == "/api/pos/incidents/report" {
        // After an ambiguous POST, only the report owner may decide whether
        // the exact ZIP can be retried. Do not resubmit it in the HTTP layer.
        static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
        CLIENT
            .get_or_init(|| {
                Client::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .map_err(|_| "INCIDENT_TRANSPORT_UNAVAILABLE".into())
            })
            .as_ref()
            .map_err(Clone::clone)
    } else {
        shared_client()
    }
}

fn pos_request(client: &Client, method: Method, url: &str) -> reqwest::RequestBuilder {
    client
        .request(method, url)
        .header(POS_CLIENT_VERSION_HEADER, POS_CLIENT_VERSION)
}

fn is_local_plain_http_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Timeout used specifically for the lightweight connectivity test.
const CONNECTIVITY_TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// URL normalisation
// ---------------------------------------------------------------------------

/// Normalise the admin dashboard URL:
/// - strip trailing slashes
/// - strip a trailing `/api` segment
/// - ensure a scheme is present (https, or http for localhost)
pub fn normalize_admin_url(url: &str) -> String {
    let raw = url.trim();
    if raw.is_empty() {
        return String::new();
    }

    let lower_raw = raw.to_ascii_lowercase();
    let mut url = raw.to_string();

    // Ensure scheme
    if !lower_raw.starts_with("http://") && !lower_raw.starts_with("https://") {
        if lower_raw.starts_with("localhost") || lower_raw.starts_with("127.0.0.1") {
            url = format!("http://{url}");
        } else {
            url = format!("https://{url}");
        }
    }

    // Strip trailing slashes
    while url.ends_with('/') {
        url.pop();
    }

    // Strip trailing /api
    if url.ends_with("/api") {
        url.truncate(url.len() - 4);
    }

    // Strip trailing slashes again (in case "/api/" was present)
    while url.ends_with('/') {
        url.pop();
    }

    let Ok(parsed) = url::Url::parse(&url) else {
        return String::new();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return String::new();
    }
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    if host.eq_ignore_ascii_case("http") || host.eq_ignore_ascii_case("https") {
        return String::new();
    }

    url
}

fn decode_connection_string_payload(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed).ok();
    }

    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.starts_with('{') {
        return serde_json::from_str::<Value>(&compact).ok();
    }
    if compact.len() < 20 {
        return None;
    }

    let base64 = compact.replace('-', "+").replace('_', "/");
    let padded = format!(
        "{}{}",
        base64,
        "=".repeat((4usize.wrapping_sub(base64.len() % 4)) % 4)
    );
    let decoded = BASE64_STANDARD.decode(padded).ok()?;
    serde_json::from_slice::<Value>(&decoded).ok()
}

pub fn extract_api_key_from_connection_string(raw: &str) -> Option<String> {
    decode_connection_string_payload(raw)
        .and_then(|v| {
            v.get("key")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

pub fn extract_admin_url_from_connection_string(raw: &str) -> Option<String> {
    decode_connection_string_payload(raw)
        .and_then(|v| {
            v.get("url")
                .and_then(Value::as_str)
                .map(normalize_admin_url)
        })
        .filter(|s| !s.is_empty())
}

pub fn extract_terminal_id_from_connection_string(raw: &str) -> Option<String> {
    decode_connection_string_payload(raw)
        .and_then(|v| {
            v.get("tid")
                .or_else(|| v.get("terminalId"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
fn extract_terminal_id_from_body(body: Option<&Value>) -> Option<String> {
    let body = body?;
    let resolved = match body {
        Value::String(raw) => serde_json::from_str::<Value>(raw).ok()?,
        other => other.clone(),
    };

    resolved
        .get("terminal_id")
        .or_else(|| resolved.get("terminalId"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AdminFetchErrorKind {
    Local,
    Transport,
    Http,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminFetchError {
    message: String,
    status: Option<u16>,
    code: Option<String>,
    /// The non-2xx body when it was the admin application's own JSON error
    /// envelope (`{success:false}`, a string `error` or a string `code`).
    /// Platform pages in front of the app (Vercel `DEPLOYMENT_NOT_FOUND`,
    /// firewall challenges, HTML 404s) leave this empty. Callers read typed
    /// fields from it (`app_error_field`), never its display text.
    app_error_body: Option<Value>,
    retry_after_seconds: Option<i64>,
    kind: AdminFetchErrorKind,
    /// A transport failure while opening the connection (refused, DNS, TLS or
    /// connect timeout): the request never left this till, so the server
    /// cannot have acted on it.
    connect_failed: bool,
}

impl AdminFetchError {
    pub fn statusless(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            code: None,
            app_error_body: None,
            retry_after_seconds: None,
            kind: AdminFetchErrorKind::Local,
            connect_failed: false,
        }
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            code: None,
            app_error_body: None,
            retry_after_seconds: None,
            kind: AdminFetchErrorKind::Transport,
            connect_failed: false,
        }
    }

    #[cfg(test)]
    pub fn with_status(message: impl Into<String>, status: u16) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
            code: None,
            app_error_body: None,
            retry_after_seconds: None,
            kind: AdminFetchErrorKind::Http,
            connect_failed: false,
        }
    }

    /// Build the exact typed error a real non-2xx response with this status
    /// and body produces, so callers can test their classification against
    /// server-shaped bodies instead of hand-set fields.
    #[cfg(test)]
    pub(crate) fn from_http_response_for_test(status: u16, body: &str) -> Self {
        admin_http_error_from_body(
            StatusCode::from_u16(status).expect("valid HTTP status for test"),
            body,
        )
    }

    fn with_status_and_code(
        message: impl Into<String>,
        status: u16,
        code: Option<String>,
        app_error_body: Option<Value>,
    ) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
            code,
            app_error_body,
            retry_after_seconds: None,
            kind: AdminFetchErrorKind::Http,
            connect_failed: false,
        }
    }

    pub(crate) fn retry_after_seconds(&self) -> Option<i64> {
        self.retry_after_seconds
    }

    pub(crate) fn with_retry_after(mut self, seconds: Option<i64>) -> Self {
        self.retry_after_seconds = seconds;
        self
    }

    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The transport error of a failed `send()`, flagged when the connection
    /// itself could not be opened.
    fn from_send_error(base: &str, error: &reqwest::Error) -> Self {
        let mut failure = Self::transport(friendly_error(base, error));
        failure.connect_failed = error.is_connect();
        failure
    }

    #[cfg(test)]
    pub(crate) fn connect_failed_for_test(message: impl Into<String>) -> Self {
        let mut failure = Self::transport(message);
        failure.connect_failed = true;
        failure
    }

    /// The request never left this till: its connection could not be opened.
    /// A timeout or a lost reply after sending is a transport failure that
    /// is NOT this; the server may have acted on it (Î©11 loyalty redemption).
    pub fn is_connect_failure(&self) -> bool {
        self.kind == AdminFetchErrorKind::Transport && self.connect_failed
    }

    pub fn is_transport_failure(&self) -> bool {
        self.kind == AdminFetchErrorKind::Transport
    }

    /// Stable, bounded classification for local endpoint-resolution failures.
    /// Callers must never branch on or expose the free-form Display message.
    pub(crate) fn renderer_endpoint_error_code(&self) -> Option<&'static str> {
        if self.kind != AdminFetchErrorKind::Local {
            return None;
        }
        match self.message.as_str() {
            "TERMINAL_CREDENTIAL_READ_FAILED" => Some("PARITY_CREDENTIAL_READ_FAILED"),
            "TERMINAL_MANAGED_TUPLE_MISSING"
            | "Terminal not configured: missing API key"
            | "Terminal not configured: missing admin URL" => {
                Some("PARITY_CREDENTIALS_UNAVAILABLE")
            }
            "TERMINAL_CONNECTION_TUPLE_INVALID" | "TERMINAL_CONNECTION_TUPLE_CONFLICT" => {
                Some("PARITY_CREDENTIAL_TUPLE_CONFLICT")
            }
            "TERMINAL_REBIND_PENDING" => Some("TERMINAL_REBIND_PENDING"),
            _ => None,
        }
    }

    /// The admin application's bounded machine code (`INVALID_PHONE`,
    /// `DUPLICATE`, ...) from a non-2xx JSON body. Never the display text.
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// Whether an HTTP failure carried the admin application's own JSON error
    /// envelope, as opposed to a platform page or an unreadable body.
    pub fn has_app_error_body(&self) -> bool {
        self.kind == AdminFetchErrorKind::Http && self.app_error_body.is_some()
    }

    /// One typed field of the application's JSON error envelope, e.g. the
    /// latest `customer` record a 409 `VERSION_MISMATCH` carries.
    pub fn app_error_field(&self, key: &str) -> Option<&Value> {
        if self.kind != AdminFetchErrorKind::Http {
            return None;
        }
        self.app_error_body.as_ref()?.get(key)
    }
}

impl std::fmt::Display for AdminFetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AdminFetchError {}

impl From<String> for AdminFetchError {
    fn from(message: String) -> Self {
        Self::statusless(message)
    }
}

impl From<&str> for AdminFetchError {
    fn from(message: &str) -> Self {
        Self::statusless(message)
    }
}

/// Convert a `reqwest::Error` into a user-friendly message.
fn friendly_error(url: &str, err: &reqwest::Error) -> String {
    if err.is_connect() {
        return format!("Cannot reach admin dashboard at {url}");
    }
    if err.is_timeout() {
        return format!("Connection to {url} timed out");
    }
    if err.is_builder() {
        return format!("Invalid admin dashboard URL: {url}");
    }
    format!("Network error communicating with {url}: {err}")
}

/// Convert an HTTP status code into a user-friendly message.
fn status_error(status: StatusCode) -> String {
    match status.as_u16() {
        401 => "API key is invalid or expired".to_string(),
        403 => "Terminal not authorized".to_string(),
        404 => "Admin dashboard endpoint not found".to_string(),
        s if s >= 500 => format!("Admin dashboard server error (HTTP {s})"),
        s => format!("Unexpected response from admin dashboard (HTTP {s})"),
    }
}

fn looks_like_html_error_body(body: &str) -> bool {
    let trimmed = body.trim_start().to_ascii_lowercase();
    trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
        || trimmed.contains("__next_data__")
        || trimmed.contains("<body")
}

fn admin_http_error_from_body(status: StatusCode, body_text: &str) -> AdminFetchError {
    let parsed_json = serde_json::from_str::<Value>(body_text).ok();
    let code = parsed_json
        .as_ref()
        .and_then(|json| json.get("code"))
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty() && code.len() <= 120)
        .map(ToOwned::to_owned);
    let app_error_body = parsed_json
        .as_ref()
        .filter(|json| {
            json.as_object().is_some_and(|body| {
                body.get("code").is_some_and(Value::is_string)
                    || body.get("error").is_some_and(Value::is_string)
                    || body.get("success").and_then(Value::as_bool) == Some(false)
            })
        })
        .cloned();
    let detail = if let Some(json) = parsed_json {
        let message = json
            .get("error")
            .or_else(|| json.get("message"))
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .unwrap_or_else(|| status_error(status));
        let details = json.get("details").or_else(|| json.get("errors")).cloned();
        if let Some(details) = details {
            format!("{message} (HTTP {}): {}", status.as_u16(), details)
        } else if !body_text.trim().is_empty() && body_text.trim() != message {
            format!("{message} (HTTP {}): {}", status.as_u16(), body_text.trim())
        } else {
            format!("{message} (HTTP {})", status.as_u16())
        }
    } else if !body_text.trim().is_empty() && !looks_like_html_error_body(body_text) {
        format!(
            "{} (HTTP {}): {}",
            status_error(status),
            status.as_u16(),
            body_text.trim()
        )
    } else {
        format!("{} (HTTP {})", status_error(status), status.as_u16())
    };

    AdminFetchError::with_status_and_code(detail, status.as_u16(), code, app_error_body)
}

// ---------------------------------------------------------------------------
// Connectivity test
// ---------------------------------------------------------------------------

/// Result of a connectivity test.
#[derive(serde::Serialize)]
pub struct ConnectivityResult {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Test connectivity to the admin dashboard with a lightweight health-check.
pub async fn test_connectivity(admin_url: &str, api_key: &str) -> ConnectivityResult {
    let decoded = extract_api_key_from_connection_string(api_key);
    let result = probe_health(admin_url, decoded.as_deref().unwrap_or(api_key)).await;
    if result.success {
        info!(latency_ms = result.latency_ms, "connectivity test passed");
    }
    result
}

/// Both the periodic probe and an explicit connectivity test take a fresh
/// status sample. Pool the transport only, never credentials or health results.
pub(crate) async fn probe_health(admin_url: &str, resolved_api_key: &str) -> ConnectivityResult {
    match shared_client() {
        Ok(client) => health_get(client, admin_url, resolved_api_key).await,
        Err(e) => ConnectivityResult {
            success: false,
            latency_ms: None,
            error: Some(format!("HTTP client init failed: {e}")),
        },
    }
}

// Only a Z uses this probe. Older servers have liveness but no readiness route.
fn closeout_readiness(status: StatusCode, body: &str) -> Option<bool> {
    match status {
        StatusCode::NOT_FOUND => Some(true),
        StatusCode::SERVICE_UNAVAILABLE => Some(false),
        StatusCode::OK => serde_json::from_str::<Value>(body).ok()?["ready"].as_bool(),
        _ => None,
    }
}

pub(crate) async fn probe_closeout_readiness(admin_url: &str) -> Option<bool> {
    let base = resolve_admin_base(admin_url).ok()?;
    let url = format!("{base}/api/health/ready");
    let mut response = pos_request(shared_client().ok()?, Method::GET, &url)
        .timeout(CONNECTIVITY_TIMEOUT)
        .send()
        .await
        .ok()?;
    let status = response.status();
    note_server_reply(status);
    closeout_readiness(status, &read_capped_error_body(&mut response).await)
}

async fn health_get(
    client: &Client,
    admin_url: &str,
    resolved_api_key: &str,
) -> ConnectivityResult {
    let url = normalize_admin_url(admin_url);
    let health_url = format!("{url}/api/health");
    let start = Instant::now();

    let mut resp = match pos_request(client, Method::GET, &health_url)
        .timeout(CONNECTIVITY_TIMEOUT)
        .header("X-POS-API-Key", resolved_api_key)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return ConnectivityResult {
                success: false,
                latency_ms: None,
                error: Some(friendly_error(&url, &e)),
            };
        }
    };

    let latency = start.elapsed().as_millis() as u64;
    let status = resp.status();
    note_server_reply(status);

    // A small GET body must reach EOF to return an HTTP/1 socket to the pool.
    // A slow or oversized response must not hold up sync or change its status.
    let _ = tokio::time::timeout(Duration::from_millis(100), async {
        let mut remaining = 8 * 1024_usize;
        while let Ok(Some(chunk)) = resp.chunk().await {
            remaining = remaining.saturating_sub(chunk.len());
            if remaining == 0 {
                break;
            }
        }
    })
    .await;

    if status.is_success() {
        ConnectivityResult {
            success: true,
            latency_ms: Some(latency),
            error: None,
        }
    } else {
        ConnectivityResult {
            success: false,
            latency_ms: Some(latency),
            error: Some(status_error(status)),
        }
    }
}

// ---------------------------------------------------------------------------
// Generic authenticated fetch
// ---------------------------------------------------------------------------

/// Normalise the admin base URL and refuse non-local plain HTTP.
///
/// Shared by [`fetch_from_admin_detailed`] and
/// [`fetch_raw_from_admin_detailed`] so both transports enforce byte-identical
/// transport-security rules.
pub(crate) fn resolve_admin_base(admin_url: &str) -> Result<String, AdminFetchError> {
    let base = normalize_admin_url(admin_url);
    let parsed = url::Url::parse(&base)
        .map_err(|_| AdminFetchError::statusless("Invalid admin URL origin".to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
    {
        return Err(AdminFetchError::statusless(
            "Invalid admin URL origin".to_string(),
        ));
    }
    if parsed.scheme() == "http" && !is_local_plain_http_url(&base) {
        return Err(AdminFetchError::statusless(
            "Refusing non-local plain HTTP admin URL; use HTTPS or localhost for development"
                .to_string(),
        ));
    }
    Ok(base)
}

/// Resolve the `x-terminal-id` header value required by `verifyPosAuth`.
///
/// Only trusted local/keyring state or the onboarding connection string may
/// supply this identity; never accept a renderer/body-provided fallback.
///
/// Shared by both transports so a raw upload proves the same terminal identity
/// as every JSON call.
fn resolve_terminal_id(api_key: &str) -> Result<String, AdminFetchError> {
    let terminal_id = crate::storage::get_credential_strict("terminal_id")
        .map_err(|_| AdminFetchError::statusless("TERMINAL_CREDENTIAL_READ_FAILED"))?
        .map(|value| value.to_string())
        .unwrap_or_default();
    if let Some(decoded_tid) = extract_terminal_id_from_connection_string(api_key) {
        let existing = terminal_id.trim();
        if existing.is_empty() || existing != decoded_tid {
            warn!("terminal identity tuple conflict detected");
            return Err(AdminFetchError::statusless(
                "TERMINAL_CONNECTION_TUPLE_CONFLICT",
            ));
        }
    }
    if terminal_id.trim().is_empty() {
        return Err(AdminFetchError::statusless(
            "Terminal not configured: missing terminal_id",
        ));
    }
    Ok(terminal_id)
}

/// Validate an unpublished connection tuple against its own settings endpoint.
///
/// Onboarding cannot use the runtime transport: that transport requires an
/// already-published managed terminal ID. Keep this exception limited to one
/// GET, with no credential-store access, arbitrary path/body, or redirects.
/// The caller must verify the returned terminal and tenant binding before
/// publishing anything. Ordinary runtime fetches still use resolve_terminal_id.
pub(crate) async fn fetch_candidate_terminal_settings(
    admin_url: &str,
    api_key: &str,
    terminal_id: &str,
) -> Result<Value, String> {
    let base = resolve_admin_base(admin_url).map_err(|error| error.to_string())?;
    if terminal_id.trim().is_empty() || matches!(terminal_id, "." | "..") {
        return Err("Invalid candidate terminal ID".to_string());
    }
    let mut endpoint = url::Url::parse(&base).map_err(|_| "Invalid admin URL origin")?;
    endpoint
        .path_segments_mut()
        .map_err(|_| "Invalid admin URL origin")?
        .clear()
        .extend(["api", "pos", "settings", terminal_id]);
    // Pairing is rare; its dedicated client prevents a redirect from forwarding
    // the candidate API key to another endpoint or origin.
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("build candidate reqwest Client: {error}"))?;
    let mut response = pos_request(&client, Method::GET, endpoint.as_str())
        .timeout(DEFAULT_TIMEOUT)
        .header("X-POS-API-Key", api_key)
        .header("x-terminal-id", terminal_id)
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|error| friendly_error(&base, &error))?;
    let status = response.status();
    if !status.is_success() {
        let body = read_capped_error_body(&mut response).await;
        return Err(admin_http_error_from_body(status, &body).to_string());
    }
    read_success_json(response)
        .await
        .map_err(|error| error.to_string())
}

/// Read an error response body, capped at 64 KB.
///
/// Preserves validation details for diagnostics and sync queue visibility,
/// while a hostile or misconfigured server returning a huge error payload
/// cannot OOM the terminal.
async fn read_capped_error_body(resp: &mut reqwest::Response) -> String {
    const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
    let mut body_bytes: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body_bytes.len());
                if chunk.len() >= remaining {
                    body_bytes.extend_from_slice(&chunk[..remaining]);
                    break;
                }
                body_bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&body_bytes).into_owned()
}

/// Read a successful response body as JSON, or null for empty 204 responses.
///
/// Wave 6: propagate body-read errors rather than swallowing them
/// with `unwrap_or_default()`. On HEAD a transport error mid-body
/// returned an empty string which was then parsed as a JSON null,
/// indistinguishable from a genuine 204. The caller had no way to
/// tell the two apart.
async fn read_success_json(resp: reqwest::Response) -> Result<Value, AdminFetchError> {
    let body_text = resp.text().await.map_err(|e| {
        AdminFetchError::transport(format!("Failed to read admin response body: {e}"))
    })?;
    if body_text.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body_text)
        .map_err(|e| AdminFetchError::statusless(format!("Invalid JSON from admin dashboard: {e}")))
}

/// Perform an authenticated HTTP request to the admin dashboard.
///
/// `path` should include the leading slash, e.g. `/api/pos/menu/sync`.
/// `method` is an HTTP verb string: "GET", "POST", "PUT", "PATCH", "DELETE".
pub async fn fetch_from_admin(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    fetch_from_admin_detailed(admin_url, api_key, path, method, body)
        .await
        .map_err(|error| error.to_string())
}

/// Typed variant for callers that must distinguish authoritative HTTP status
/// from server-controlled display text.
pub async fn fetch_from_admin_detailed(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    body: Option<Value>,
) -> Result<Value, AdminFetchError> {
    fetch_from_admin_detailed_with_timeout(admin_url, api_key, path, method, body, DEFAULT_TIMEOUT)
        .await
}

/// [`fetch_from_admin_detailed`] with a caller-chosen request timeout.
///
/// Exists for the rare request whose server-side work is *expected* to outlast
/// [`DEFAULT_TIMEOUT`]. The OCR recognition call was the proof: the admin
/// side finishes cold starts in ~a minute, but the client gave up at exactly
/// 30s every time â€” the capture then re-queued and repeated the same doomed
/// request forever, so the server did the work and nobody ever received it.
pub async fn fetch_from_admin_detailed_with_timeout(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    body: Option<Value>,
    timeout: Duration,
) -> Result<Value, AdminFetchError> {
    fetch_from_admin_detailed_with_staff_session(
        admin_url, api_key, path, method, body, None, timeout,
    )
    .await
}

/// Customer Messaging transport variant. The only renderer-derived header is
/// a native-validated staff-session UUID; terminal identity and API key remain
/// resolved from the native managed credential tuple.
pub async fn fetch_from_admin_detailed_with_staff_session(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    body: Option<Value>,
    staff_session_id: Option<&str>,
    timeout: Duration,
) -> Result<Value, AdminFetchError> {
    fetch_from_admin_with_retry_after(
        admin_url,
        api_key,
        path,
        method,
        body,
        staff_session_id,
        timeout,
        None,
    )
    .await
    .map(|(body, _)| body)
}

pub(crate) async fn fetch_from_admin_detailed_with_retry_after(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    body: Option<Value>,
) -> Result<(Value, Option<i64>), AdminFetchError> {
    fetch_from_admin_with_retry_after(
        admin_url,
        api_key,
        path,
        method,
        body,
        None,
        DEFAULT_TIMEOUT,
        None,
    )
    .await
}

fn response_retry_after(resp: &reqwest::Response) -> Option<i64> {
    let value = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(seconds) = value.parse::<u32>() {
        return Some(i64::from(seconds).max(1));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        (date.with_timezone(&chrono::Utc) - chrono::Utc::now())
            .num_seconds()
            .saturating_add(1)
            .max(1),
    )
}

async fn fetch_from_admin_with_retry_after(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    body: Option<Value>,
    staff_session_id: Option<&str>,
    timeout: Duration,
    paired_terminal_id: Option<&str>,
) -> Result<(Value, Option<i64>), AdminFetchError> {
    let base = resolve_admin_base(admin_url)?;
    let resolved_api_key =
        extract_api_key_from_connection_string(api_key).unwrap_or_else(|| api_key.to_string());
    let full_url = format!("{base}{path}");

    let http_method: Method = method
        .to_uppercase()
        .parse()
        .map_err(|_| format!("Invalid HTTP method: {method}"))?;

    // Wave 9 H2: propagate client-init failures via the function's
    // `Result<_, String>` return type instead of panicking.
    let client = client_for_admin_path(path)?;

    // Include terminal_id header â€” required by verifyPosAuth on the admin side.
    let terminal_id = match paired_terminal_id {
        Some(terminal_id) => terminal_id.to_string(),
        None => resolve_terminal_id(api_key)?,
    };

    let mut req = pos_request(client, http_method, &full_url)
        .timeout(timeout)
        .header("X-POS-API-Key", resolved_api_key)
        .header("x-terminal-id", &terminal_id)
        .header("Content-Type", "application/json");

    if path == "/api/pos/orders"
        && method == "PATCH"
        && body.as_ref().is_some_and(|data| data["status"].is_string())
    {
        req = req.header(crate::sync_queue::POS_REPLAY_HEADER, "1");
    }
    if let Some(staff_session_id) = staff_session_id {
        req = req.header("x-staff-session-id", staff_session_id);
    }
    if let Some(capabilities) = pos_capabilities_for(method, path) {
        req = req.header(POS_CAPABILITIES_HEADER, capabilities);
    }

    if let Some(b) = body {
        // If the JavaScript frontend pre-serialized the body via JSON.stringify(),
        // it arrives as Value::String containing JSON. Parse it back to avoid
        // double-serialization by reqwest's .json() method.
        let resolved = if let Value::String(ref s) = b {
            serde_json::from_str::<Value>(s).unwrap_or(b)
        } else {
            b
        };
        req = req.json(&resolved);
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| AdminFetchError::from_send_error(&base, &e))?;
    let status = resp.status();
    let received = Instant::now();
    note_server_reply(status);

    if !status.is_success() {
        let retry_after = response_retry_after(&resp);
        let body_text = read_capped_error_body(&mut resp).await;
        let error = admin_http_error_from_body(status, &body_text).with_retry_after(retry_after);
        observe_account_reply(received, status.as_u16(), error.code());
        return Err(error);
    }
    observe_account_reply(received, status.as_u16(), None);

    let retry_after = response_retry_after(&resp);
    read_success_json(resp)
        .await
        .map(|body| (body, retry_after))
}

/// The receptionist bridge has already captured and checked the paired
/// terminal. Keep that header fixed for this bodyless request across a rebind.
pub(crate) async fn fetch_ai_receptionist(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    terminal_id: &str,
    staff_session_id: Option<&str>,
) -> Result<Value, AdminFetchError> {
    fetch_from_admin_with_retry_after(
        admin_url,
        api_key,
        path,
        method,
        None,
        staff_session_id,
        DEFAULT_TIMEOUT,
        Some(terminal_id),
    )
    .await
    .map(|(body, _)| body)
}

/// Status and parsed body of one staff-session JSON POST at any HTTP status.
/// `body` is `None` when the reply is not JSON; `code` is the reply's own
/// error code on a non-2xx status. Nothing is derived from error text.
pub(crate) struct AdminJsonReply {
    pub status: u16,
    pub body: Option<Value>,
    pub code: Option<String>,
}

/// Narrow variant of [`fetch_from_admin_detailed_with_staff_session`] for a
/// caller that must judge a proof carried by a non-2xx reply: the same origin,
/// API key, terminal and staff-session headers, but a non-2xx reply returns
/// its status and capped parsed body instead of an error. Only transport and
/// local failures are errors.
pub(crate) async fn post_admin_json_with_staff_session_reply(
    admin_url: &str,
    api_key: &str,
    path: &str,
    body: &Value,
    staff_session_id: &str,
    timeout: Duration,
) -> Result<AdminJsonReply, AdminFetchError> {
    let base = resolve_admin_base(admin_url)?;
    let resolved_api_key =
        extract_api_key_from_connection_string(api_key).unwrap_or_else(|| api_key.to_string());
    let full_url = format!("{base}{path}");
    let client = shared_client()?;
    let terminal_id = resolve_terminal_id(api_key)?;

    let mut resp = pos_request(client, Method::POST, &full_url)
        .timeout(timeout)
        .header("X-POS-API-Key", resolved_api_key)
        .header("x-terminal-id", &terminal_id)
        .header("Content-Type", "application/json")
        .header("x-staff-session-id", staff_session_id)
        .json(body)
        .send()
        .await
        .map_err(|e| AdminFetchError::from_send_error(&base, &e))?;
    let status = resp.status();
    let received = Instant::now();
    note_server_reply(status);

    if status.is_success() {
        observe_account_reply(received, status.as_u16(), None);
        let body = match read_success_json(resp).await {
            Ok(body) => Some(body),
            Err(error) if error.is_transport_failure() => return Err(error),
            Err(_) => None,
        };
        return Ok(AdminJsonReply {
            status: status.as_u16(),
            body,
            code: None,
        });
    }

    let body_text = read_capped_error_body(&mut resp).await;
    let code = admin_http_error_from_body(status, &body_text).code;
    observe_account_reply(received, status.as_u16(), code.as_deref());
    Ok(AdminJsonReply {
        status: status.as_u16(),
        body: serde_json::from_str::<Value>(&body_text).ok(),
        code,
    })
}

/// Header names [`fetch_raw_from_admin_detailed`] owns outright.
///
/// A caller-supplied header must never be able to restate terminal identity,
/// the API key, or the framing of the request it is riding in â€” otherwise a
/// bug (or a value that reached a caller from the renderer) could swap the
/// authenticated terminal out from under the keyring credentials this module
/// just resolved.
#[allow(dead_code)] // Consumed by the capture worker's page uploader (next task in the plan).
const RESERVED_RAW_HEADERS: &[&str] = &[
    "x-pos-api-key",
    "x-terminal-id",
    "content-type",
    "content-length",
    "host",
    POS_CLIENT_VERSION_HEADER,
];

/// Perform an authenticated request whose body is **raw bytes** with a
/// caller-set `Content-Type`.
///
/// Spec: `.claude/specs/invoice-scan-capture/design.md` â€” decision **D11**.
/// Requirement R17.4.
///
/// This is the sibling of [`fetch_from_admin_detailed`] for the one shape that
/// function cannot carry: a page of a captured invoice. `fetch_from_admin_detailed`
/// takes a JSON `serde_json::Value` body, and the vendored `reqwest` is compiled
/// **without** the `multipart` feature (and stays that way â€” no new cargo
/// features), so `POST /api/pos/suppliers/import/attachments` is reached with a
/// single raw `application/octet-stream` page per request instead.
///
/// Everything that makes a request trustworthy is *shared code*, not a copy:
/// the same keyring-resolved API key, the same
/// [`resolve_terminal_id`] identity rule, the same [`resolve_admin_base`]
/// URL normalisation and plain-HTTP refusal, the same shared client and
/// version header, and the same [`admin_http_error_from_body`] /
/// [`read_capped_error_body`] error mapping. The `/api/pos` path allowlist is
/// enforced one level up in `lib.rs::admin_fetch_raw`, exactly as it is for
/// `admin_fetch`. The *only* difference is the body.
///
/// `extra_headers` carries the per-page metadata the route reads outside the
/// body (`x-capture-content-type`, `x-capture-content-hash`); reserved headers
/// are refused rather than silently ignored.
#[allow(dead_code)] // Consumed by the capture worker's page uploader (next task in the plan).
pub async fn fetch_raw_from_admin_detailed(
    admin_url: &str,
    api_key: &str,
    path: &str,
    method: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Result<Value, AdminFetchError> {
    let base = resolve_admin_base(admin_url)?;
    let resolved_api_key =
        extract_api_key_from_connection_string(api_key).unwrap_or_else(|| api_key.to_string());
    let full_url = format!("{base}{path}");

    let http_method: Method = method
        .to_uppercase()
        .parse()
        .map_err(|_| format!("Invalid HTTP method: {method}"))?;

    if content_type.trim().is_empty() {
        return Err(AdminFetchError::statusless(
            "A raw admin request requires an explicit Content-Type",
        ));
    }

    // Validate every caller header before building the request: an invalid
    // name or a value carrying control characters must surface as a typed
    // error here, not as an opaque builder failure at send time.
    for (name, value) in extra_headers {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Err(AdminFetchError::statusless("Empty header name"));
        }
        if RESERVED_RAW_HEADERS.contains(&lower.as_str()) {
            return Err(AdminFetchError::statusless(format!(
                "Header {name} is set by the transport and cannot be overridden"
            )));
        }
        if reqwest::header::HeaderName::from_bytes(lower.as_bytes()).is_err() {
            return Err(AdminFetchError::statusless(format!(
                "Invalid header name: {name}"
            )));
        }
        if reqwest::header::HeaderValue::from_str(value).is_err() {
            return Err(AdminFetchError::statusless(format!(
                "Invalid value for header {name}"
            )));
        }
    }

    let client = shared_client()?;
    let terminal_id = resolve_terminal_id(api_key)?;

    let mut req = pos_request(client, http_method, &full_url)
        .timeout(DEFAULT_TIMEOUT)
        .header("X-POS-API-Key", resolved_api_key)
        .header("x-terminal-id", &terminal_id)
        .header("Content-Type", content_type);

    for (name, value) in extra_headers {
        req = req.header(name.trim().to_ascii_lowercase(), *value);
    }

    let mut resp = req
        .body(body)
        .send()
        .await
        .map_err(|e| AdminFetchError::from_send_error(&base, &e))?;
    let status = resp.status();
    let received = Instant::now();
    note_server_reply(status);

    if !status.is_success() {
        let retry_after = response_retry_after(&resp);
        let body_text = read_capped_error_body(&mut resp).await;
        let error = admin_http_error_from_body(status, &body_text).with_retry_after(retry_after);
        observe_account_reply(received, status.as_u16(), error.code());
        return Err(error);
    }
    observe_account_reply(received, status.as_u16(), None);

    read_success_json(resp).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn business_account_observer_only_consumes_unauthorized_bodies() {
        for status in [401u16, 403, 200] {
            let body = r#"{"code":"organization_inactive"}"#;
            let mut response = reqwest::Response::from(
                tauri::http::Response::builder()
                    .status(status)
                    .body(body)
                    .unwrap(),
            );
            observe_account_response(&mut response).await;
            let remaining = response.text().await.unwrap();
            assert_eq!(remaining, if status == 401 { "" } else { body });
        }
    }

    #[test]
    fn business_account_notice_follows_only_typed_denials_and_later_acceptances() {
        let mut account = AccountNotice::default();
        let first = Instant::now();
        let second = first + Duration::from_secs(1);
        let closed = Some("organization_pending_deletion");
        assert!(account.observe(first, 401, closed));
        assert_eq!(account.state, Some("closed"));
        assert!(!account.observe(first, 403, Some("organization_inactive")));
        assert!(!account.observe(first, 401, Some("terminal_inactive")));
        assert!(!account.observe(first, 503, None));
        assert_eq!(account.state, Some("closed"));
        assert!(account.observe(first, 401, Some("organization_inactive")));
        assert_eq!(account.state, Some("inactive"));
        assert!(account.observe(second, 204, None));
        assert!(!account.observe(first, 401, closed));
        assert_eq!(account.state, None);
    }

    #[tokio::test]
    async fn health_get_reuses_one_socket_with_fresh_keys_and_bounded_body_reads() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/", listener.local_addr().unwrap());
        let client = shared_client().unwrap();
        let server = async {
            // Accept exactly one connection. Split the first reply so a probe
            // dropping the body at the headers cannot reuse the socket.
            let (mut socket, _) = listener.accept().await.unwrap();
            for (key, status) in [("first", "200 OK"), ("second", "403 Forbidden")] {
                let mut reader = BufReader::new(&mut socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
                }
                assert!(request.starts_with("GET /api/health HTTP/1.1\r\n"));
                assert!(request
                    .to_ascii_lowercase()
                    .contains(&format!("x-pos-api-key: {key}\r\n")));
                let headers = format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\n");
                socket.write_all(headers.as_bytes()).await.unwrap();
                if key == "first" {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    socket.write_all(b"{}").await.unwrap();
                }
            }
            // Keep the second response open without a body. Its denial must
            // be visible without waiting for the full 10s request timeout.
            socket
        };
        let probes = async {
            assert!(health_get(client, &url, "first").await.success);
            let second = health_get(client, &url, "second").await;
            assert!(!second.success);
            assert_eq!(second.error.as_deref(), Some("Terminal not authorized"));
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, probes);
        })
        .await
        .expect("two health probes on the same socket");
    }

    #[test]
    fn closeout_readiness_distinguishes_an_outage_from_an_older_server() {
        assert_eq!(
            closeout_readiness(StatusCode::OK, r#"{"ready":true}"#),
            Some(true)
        );
        assert_eq!(
            closeout_readiness(StatusCode::OK, r#"{"ready":false}"#),
            Some(false)
        );
        assert_eq!(
            closeout_readiness(StatusCode::SERVICE_UNAVAILABLE, r#"{"ready":false}"#),
            Some(false)
        );
        assert_eq!(closeout_readiness(StatusCode::NOT_FOUND, ""), Some(true));
        assert_eq!(closeout_readiness(StatusCode::OK, "{}"), None);
    }

    #[test]
    fn periodic_health_probe_resolves_credentials_on_each_runtime_and_fails_closed() {
        let server = crate::tests::fake_http::MockServer::new("{}");
        for key in ["first", "second"] {
            let connection = json!({ "key": key }).to_string();
            let _keyring = crate::tests::fake_keyring::install_seeded([
                ("admin_dashboard_url", server.url.as_str()),
                ("pos_api_key", connection.as_str()),
            ]);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert_eq!(
                runtime.block_on(crate::sync::check_network_status()),
                json!({ "isOnline": true })
            );
        }
        let _keyring = crate::tests::fake_keyring::install_empty();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(
            runtime.block_on(crate::sync::check_network_status()),
            json!({ "isOnline": false })
        );
        let requests = server.recorded();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].header("x-pos-api-key"), Some("first"));
        assert_eq!(requests[1].header("x-pos-api-key"), Some("second"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn onboarding_candidate_does_not_relax_runtime_terminal_authentication() {
        let server = crate::tests::fake_http::MockServer::new("{}");
        {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let error = fetch_from_admin(
                &server.url,
                "fixture-key",
                "/api/pos/settings/new-terminal",
                "GET",
                None,
            )
            .await
            .expect_err("normal runtime fetch still requires managed identity");
            assert_eq!(error, "Terminal not configured: missing terminal_id");
        }
        {
            let _keyring =
                crate::tests::fake_keyring::install_seeded([("terminal_id", "old-terminal")]);
            let connection =
                json!({"key": "fixture-key", "tid": "new-terminal", "url": server.url}).to_string();
            let error = fetch_from_admin(
                &server.url,
                &connection,
                "/api/pos/settings/new-terminal",
                "GET",
                None,
            )
            .await
            .expect_err("normal runtime fetch still rejects conflicting connection tuples");
            assert_eq!(error, "TERMINAL_CONNECTION_TUPLE_CONFLICT");
        }
        assert_eq!(
            server.count(),
            0,
            "runtime authentication failures must occur before HTTP"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn onboarding_candidate_transport_confines_identity_to_one_settings_path_segment() {
        let server = crate::tests::fake_http::MockServer::new("{}");
        fetch_candidate_terminal_settings(&server.url, "fixture-key", "candidate/../other?x#y")
            .await
            .expect("candidate ID must be encoded as one path segment");
        let requests = server.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].path,
            "/api/pos/settings/candidate%2F..%2Fother%3Fx%23y"
        );
        for terminal_id in ["", ".", ".."] {
            assert!(
                fetch_candidate_terminal_settings(&server.url, "fixture-key", terminal_id)
                    .await
                    .is_err()
            );
        }
        let error =
            fetch_candidate_terminal_settings("http://192.0.2.1", "fixture-key", "candidate")
                .await
                .expect_err("candidate transport must retain the HTTPS boundary");
        assert!(error.contains("Refusing non-local plain HTTP"));
        assert_eq!(
            server.count(),
            1,
            "invalid candidate requests must not reach HTTP"
        );
    }

    /// Item D (30/09/2026): every payment post declares that this terminal
    /// takes a `409 PLATFORM_HELD_ORDER`; nothing else carries the header.
    #[test]
    fn payment_posts_declare_the_platform_held_refusal_capability() {
        assert_eq!(POS_CAPABILITIES_HEADER, "x-pos-capabilities");
        for (method, path) in [
            ("POST", "/api/pos/payments"),
            ("post", "/api/pos/payments/"),
            ("POST", "/api/pos/payments?source=queue"),
        ] {
            assert_eq!(
                pos_capabilities_for(method, path),
                Some("platform-held-refusal-v1"),
                "{method} {path}"
            );
        }
        for (method, path) in [
            ("GET", "/api/pos/payments"),
            ("POST", "/api/pos/payments/adjustments"),
            ("PATCH", "/api/pos/orders"),
        ] {
            assert_eq!(pos_capabilities_for(method, path), None, "{method} {path}");
        }
    }

    /// Founder rule 13/10/2026: a Main's Z submission declares that it takes
    /// `409 Z_REPORT_UNIT_SHIFTS_OPEN`; payments keep exactly their own token
    /// and no other request carries the Z one.
    #[test]
    fn z_submissions_declare_the_unit_shifts_z_gate_capability() {
        for (method, path) in [
            ("POST", "/api/pos/z-report/submit"),
            ("post", "/api/pos/z-report/submit/"),
            ("POST", "/api/pos/z-report/submit?source=queue"),
        ] {
            assert_eq!(
                pos_capabilities_for(method, path),
                Some("unit-shifts-z-gate-v1"),
                "{method} {path}"
            );
        }
        assert_eq!(
            pos_capabilities_for("POST", "/api/pos/payments"),
            Some("platform-held-refusal-v1"),
            "payments keep exactly their own capability"
        );
        for (method, path) in [
            ("GET", "/api/pos/z-report/submit"),
            ("GET", "/api/pos/z-report"),
            ("POST", "/api/pos/z-report"),
            ("GET", "/api/pos/shifts/unit-readiness"),
            ("POST", "/api/pos/shifts/remote-checkout"),
        ] {
            assert_eq!(pos_capabilities_for(method, path), None, "{method} {path}");
        }
    }

    #[test]
    fn pos_request_applies_the_packaged_version_header() {
        let client = shared_client().expect("build shared HTTP client");
        let request = pos_request(
            client,
            Method::GET,
            "https://example.com/api/pos/caller-id/config",
        )
        .build()
        .expect("build authenticated POS request");

        assert_eq!(
            request
                .headers()
                .get(POS_CLIENT_VERSION_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(POS_CLIENT_VERSION)
        );
    }

    #[test]
    fn normalize_admin_url_rejects_scheme_only_and_nested_scheme_hosts() {
        assert_eq!(normalize_admin_url("https:"), "");
        assert_eq!(normalize_admin_url("https://https:"), "");
        assert_eq!(
            normalize_admin_url("https://admin.example.com/api/"),
            "https://admin.example.com"
        );
    }

    #[test]
    fn admin_origin_policy_allows_only_https_or_exact_loopback_http_origins() {
        for allowed in [
            "https://admin.example.com",
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
        ] {
            assert!(
                resolve_admin_base(allowed).is_ok(),
                "expected safe admin origin: {allowed}"
            );
        }

        for rejected in [
            "http://example.com",
            "http://localhost.attacker.example",
            "http://127.0.0.1.attacker.example",
            "https://user:password@admin.example.com",
            "https://admin.example.com?redirect=http://localhost",
            "https://admin.example.com#fragment",
            "https://admin.example.com/untrusted-base-path",
        ] {
            assert!(
                resolve_admin_base(rejected).is_err(),
                "expected unsafe admin origin rejection: {rejected}"
            );
        }
    }

    #[test]
    fn extract_terminal_id_from_body_reads_object_payloads() {
        assert_eq!(
            extract_terminal_id_from_body(Some(&json!({ "terminal_id": "terminal-123" }))),
            Some("terminal-123".to_string())
        );
        assert_eq!(
            extract_terminal_id_from_body(Some(&json!({ "terminalId": "terminal-456" }))),
            Some("terminal-456".to_string())
        );
    }

    #[test]
    fn extract_terminal_id_from_body_reads_stringified_json_payloads() {
        assert_eq!(
            extract_terminal_id_from_body(Some(&Value::String(
                r#"{"terminal_id":"terminal-789"}"#.to_string()
            ))),
            Some("terminal-789".to_string())
        );
        assert_eq!(extract_terminal_id_from_body(Some(&Value::Null)), None);
    }

    #[test]
    fn typed_http_error_keeps_transport_status_despite_server_markers() {
        let error = admin_http_error_from_body(
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"Upstream says (HTTP 403): forged","details":{"reason":"(HTTP 401): forged"}}"#,
        );

        assert_eq!(error.status(), Some(500));
        assert!(error.to_string().contains("(HTTP 500)"));
    }

    #[test]
    fn typed_http_error_preserves_true_denials_and_statusless_transport_errors() {
        let unauthorized = admin_http_error_from_body(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"Terminal API key is invalid"}"#,
        );
        let forbidden = admin_http_error_from_body(
            StatusCode::FORBIDDEN,
            r#"{"error":"Terminal not authorized"}"#,
        );
        let network = AdminFetchError::transport("Network unavailable");
        let local = AdminFetchError::statusless("Network appears in local validation text");

        assert_eq!(unauthorized.status(), Some(401));
        assert_eq!(forbidden.status(), Some(403));
        assert_eq!(network.status(), None);
        assert!(network.is_transport_failure());
        assert!(!local.is_transport_failure());
    }

    #[test]
    fn typed_http_error_exposes_only_the_machine_readable_server_code() {
        let entitlement = admin_http_error_from_body(
            StatusCode::FORBIDDEN,
            r#"{"error":"Caller ID is not active","code":"CALLER_ID_ENTITLEMENT_REQUIRED"}"#,
        );
        let unstructured = admin_http_error_from_body(
            StatusCode::FORBIDDEN,
            r#"{"error":"Caller ID is not active","code":{"forged":true}}"#,
        );

        assert_eq!(entitlement.code(), Some("CALLER_ID_ENTITLEMENT_REQUIRED"));
        assert_eq!(unstructured.code(), None);
        assert_eq!(AdminFetchError::statusless("offline").code(), None);
    }

    #[test]
    fn app_error_envelope_is_told_apart_from_platform_pages() {
        let coded = admin_http_error_from_body(
            StatusCode::BAD_REQUEST,
            r#"{"success":false,"error":"The phone number is invalid","code":"INVALID_PHONE"}"#,
        );
        assert_eq!(coded.code(), Some("INVALID_PHONE"));
        assert!(coded.has_app_error_body());

        let uncoded_app_error = admin_http_error_from_body(
            StatusCode::BAD_REQUEST,
            r#"{"success":false,"error":"Missing phone or name"}"#,
        );
        assert_eq!(uncoded_app_error.code(), None);
        assert!(uncoded_app_error.has_app_error_body());

        // Vercel platform failures are plain text or HTML, and its JSON form
        // nests the code under `error`; none of them is the app's envelope.
        for platform_body in [
            "The deployment could not be found on Vercel.\n\nDEPLOYMENT_NOT_FOUND\n",
            "<!DOCTYPE html><html><body>404: This page could not be found</body></html>",
            r#"{"error":{"code":"DEPLOYMENT_DISABLED","message":"Payment required"}}"#,
            "",
        ] {
            let platform = admin_http_error_from_body(StatusCode::NOT_FOUND, platform_body);
            assert_eq!(platform.code(), None, "{platform_body}");
            assert!(!platform.has_app_error_body(), "{platform_body}");
        }

        assert!(!AdminFetchError::transport("offline").has_app_error_body());
        assert!(!AdminFetchError::statusless("local").has_app_error_body());
    }

    #[test]
    fn app_error_fields_are_read_from_the_application_envelope_only() {
        let conflict = admin_http_error_from_body(
            StatusCode::CONFLICT,
            r#"{"success":false,"error":"Customer version mismatch","code":"VERSION_MISMATCH","customer":{"id":"c-1","version":4},"expected_version":4}"#,
        );
        assert_eq!(conflict.code(), Some("VERSION_MISMATCH"));
        assert_eq!(
            conflict.app_error_field("customer"),
            Some(&serde_json::json!({ "id": "c-1", "version": 4 }))
        );
        assert_eq!(
            conflict.app_error_field("expected_version"),
            Some(&serde_json::json!(4))
        );
        assert_eq!(conflict.app_error_field("missing"), None);

        let platform = admin_http_error_from_body(
            StatusCode::CONFLICT,
            r#"{"error":{"code":"DEPLOYMENT_DISABLED","customer":{"id":"c-1"}}}"#,
        );
        assert_eq!(platform.app_error_field("customer"), None);
        assert_eq!(
            AdminFetchError::transport("offline").app_error_field("customer"),
            None
        );
    }
}

#[cfg(test)]
mod support_transport_tests {
    use super::*;
    #[tokio::test]
    async fn every_support_route_uses_a_dedicated_client_with_redirects_disabled() {
        let support = support_client().unwrap();
        // Inspect the built reqwest client, without connecting to any service.
        // reqwest's pinned Debug exposes the policy it actually installed.
        assert!(format!("{support:?}").contains("Policy(None)"));
        for path in [
            "/api/pos/support/session",
            "/api/pos/support/heartbeat",
            "/api/pos/support/consent/accept",
        ] {
            assert!(std::ptr::eq(client_for_admin_path(path).unwrap(), support));
        }
        assert!(!std::ptr::eq(support, shared_client().unwrap()));
    }
    #[tokio::test]
    async fn ordinary_app_requests_keep_the_original_client() {
        for path in [
            "/api/pos/orders",
            "/api/pos/payments",
            "/api/pos/modules/enabled",
        ] {
            assert!(std::ptr::eq(
                client_for_admin_path(path).unwrap(),
                shared_client().unwrap()
            ));
        }
    }
}
