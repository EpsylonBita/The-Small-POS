#![recursion_limit = "512"]
// Crate-wide clippy allowances for pragmatic patterns that appear frequently
// in POS domain code:
// - `too_many_arguments`: sync and financial paths take wide multi-column
//   payloads (orders, payments, shifts) where threading parameters through
//   helper structs adds noise without separating concerns.
// - `type_complexity`: SQLite row tuples (used for `Vec<(T1, T2, T3, ...)>`)
//   and Rust-level `Vec<(...)>` aggregations hit the default 250-character
//   cap quickly. Introducing named type aliases for each one-off shape costs
//   more than the readability benefit.
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]

//! The Small POS - Tauri v2 Backend
//!
//! This module registers all IPC command handlers that the React frontend
//! calls via `@tauri-apps/api/core::invoke()`. Command names use snake_case
//! derived from the Electron IPC channel names (e.g. `auth:login` -> `auth_login`).

use chrono::Utc;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::Emitter;
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};
use zeroize::Zeroizing;

/// App start time for uptime calculation (epoch seconds).
pub(crate) static APP_START_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Last lazy menu warm-up attempt (unix ms) to throttle cache-miss-triggered syncs.
static MENU_WARMUP_LAST_ATTEMPT_MS: AtomicU64 = AtomicU64::new(0);

const MENU_WARMUP_THROTTLE_MS: u64 = 15_000;

mod ai_receptionist;
mod api;
mod auth;
mod box_slip;
mod business_day;
mod callerid;
/// Invoice capture (scanner/MFP) subsystem â€” see
/// `.claude/specs/invoice-scan-capture/design.md`, surface D-Rust1.
mod capture;
mod checkout_drafts;
mod commands;
mod core_helpers;
mod courier_integrity;
mod customer_display;
mod data_helpers;
mod database_lock;
mod db;
mod delivery_dispatch;
mod device_admission;
mod diagnostics;
mod diagnostics_outbox;
mod dispatch_ready;
mod drawer;
mod driver_collections;
mod ecr;
mod edit_settlement_recovery;
mod escpos;
pub mod fiscal; // pub so integration tests (tests/*.rs) can exercise enqueue_for_order, active_cache, etc.
mod gift_financial_closing;
mod gift_financial_opening;
mod group_scope;
mod hardware_manager;
mod health_changes;
mod hosted_staff_sessions;
mod hotel_folio;
mod idempotency;
mod incident_reporting;
mod kept_tips;
mod lan_transport;
mod legacy_shift_currency;
mod loyalty;
mod main_thread;
mod manual_order_cancellation;
mod memory_trim;
mod menu;
mod money;
mod native_crash;
mod offline_check_in;
mod order_header_preflight;
mod order_notice_auto;
mod order_notice_evidence;
mod order_notice_gate;
mod order_notice_recovery;
mod order_ownership;
mod order_state;
mod panic_hook;
mod payment_integrity;
mod payment_review;
mod payments;
mod platform_cash_assignment;
mod platform_cash_notice;
mod platform_slip_choices;
mod platforms;
mod print;
mod print_dispatch;
mod print_history;
mod print_snapshot;
mod printers;
mod receipt_font;
mod receipt_renderer;
mod recovery;
mod refunds;
mod repair_attachment_cache;
mod repair_right;
mod repair_transport;
pub(crate) mod repairs;
mod reset;
mod satellite_handover;
mod scale;
mod scanner;
mod serial;
mod shifts;
mod sqlite_progress;
mod staff_cash_returns;
mod staff_pin_vault;
mod startup_recovery;
mod storage;
mod store_time;
mod support;
mod sync;
pub mod sync_queue; // pub so integration tests can call create_tables / enqueue_payload_item
mod table_attempt_recovery;
mod table_close_recovery;
mod table_manual_cancellation;
mod table_session_cache;
mod terminal_helpers;
mod unit_shift_readiness;
mod unsaved_payments;
mod webview_recovery;
mod windows_spooler;
mod zreport;

#[cfg(test)]
mod offline_week_tests;
#[cfg(test)]
mod tests;

const MODULE_CACHE_FILE: &str = "module-cache.json";
pub(crate) const MODULE_CACHE_TTL_MS: i64 = 15 * 60 * 1000;
const UPDATER_MANIFEST_URL: &str =
    "https://github.com/EpsylonBita/The-Small-POS/releases/latest/download/latest.json";
const EXTERNAL_URL_MAX_LEN: usize = 2048;
const ALLOWED_EXTERNAL_HOSTS: &[&str] = &[
    "stripe.com",
    "checkout.stripe.com",
    "buy.stripe.com",
    "billing.stripe.com",
    "google.com",
    "www.google.com",
    "maps.google.com",
    "github.com",
    "thesmall.app",
    "admin.thesmall.app",
];
const ALLOWED_EXTERNAL_HOST_SUFFIXES: &[&str] = &[".stripe.com", ".google.com", ".thesmall.app"];

#[derive(Default)]
struct UpdaterRuntimeState {
    pending_update: std::sync::Mutex<Option<tauri_plugin_updater::Update>>,
    downloaded_bytes: std::sync::Mutex<Option<Vec<u8>>>,
}

pub(crate) fn parse_channel_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> serde_json::Value {
    match (arg0, arg1) {
        (Some(serde_json::Value::Object(mut obj0)), Some(serde_json::Value::Object(obj1))) => {
            for (k, v) in obj1 {
                obj0.insert(k, v);
            }
            serde_json::Value::Object(obj0)
        }
        (Some(v), _) => v,
        (None, Some(v)) => v,
        _ => serde_json::json!({}),
    }
}

pub(crate) fn value_str(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = v.get(*key).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub(crate) fn value_f64(v: &serde_json::Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(n) = v.get(*key).and_then(|x| x.as_f64()) {
            return Some(n);
        }
    }
    None
}

pub(crate) fn value_i64(v: &serde_json::Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(n) = v.get(*key).and_then(|x| x.as_i64()) {
            return Some(n);
        }
    }
    None
}

pub(crate) use core_helpers::{
    build_admin_query, can_transition_locally, clear_operational_data_inner, fetch_supabase_rows,
    normalize_status_for_storage, payload_arg0_as_string, prepare_operational_clear,
    read_module_cache, read_update_state, stats_for_modules, update_info_from_release,
    validate_admin_api_path, write_module_cache, write_update_state,
};
pub(crate) use data_helpers::{
    load_orders_for_period, normalize_phone, parse_item_totals, read_local_json,
    read_local_json_array, resolve_order_id, validate_external_url, write_local_json,
};
#[cfg(test)]
pub(crate) use terminal_helpers::clear_derived_terminal_context;
pub(crate) use terminal_helpers::{
    cache_terminal_settings_snapshot, credential_key_for_terminal_setting,
    extract_branch_id_from_terminal_settings_response,
    extract_ghost_mode_feature_from_terminal_settings_response,
    extract_org_id_from_terminal_settings_response, handle_invalid_terminal_credentials,
    hydrate_terminal_credentials_from_local_settings, is_module_required_error,
    is_sensitive_setting_path, is_terminal_auth_failure, mask_terminal_id, read_local_setting,
    scrub_sensitive_local_settings, scrub_sensitive_local_settings_checked,
    terminal_auth_failure_code, terminal_auth_failure_terminal_active,
};

fn handle_lazy_menu_failure(
    sync_state: &sync::SyncState,
    app: &impl terminal_helpers::TerminalEventSink,
    source: &str,
    failure: &menu::MenuSyncFailure,
    expected_revision: u64,
) {
    let Some(code) = failure
        .code
        .as_deref()
        .and_then(repair_transport::ParityTerminalAuthCode::from_wire)
        .filter(|code| code.is_hard())
    else {
        warn!(source = %source, "Lazy menu warm-up failed; keeping cached menu");
        return;
    };
    sync::pause_remote_auth_for_parity(
        sync_state,
        app,
        source,
        repair_transport::ParityTerminalAuthFailure {
            code,
            terminal_active: None,
        },
        expected_revision,
    );
}

pub(crate) async fn maybe_lazy_warm_menu_cache(
    db: &db::DbState,
    app: &tauri::AppHandle,
    source: &str,
) {
    use tauri::Manager;
    let sync_state = app.state::<std::sync::Arc<sync::SyncState>>();
    let revision = sync_state.remote_auth_revision();
    if sync_state.is_remote_auth_paused() {
        return;
    }
    let has_api_key = storage::get_credential("pos_api_key")
        .or_else(|| read_local_setting(db, "terminal", "pos_api_key"))
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if !has_api_key {
        return;
    }

    // Wave 11 L: explicit `u64::try_from` spells out what `.max(0) as u64`
    // implicitly does â€” rejecting negative timestamps by falling back to 0
    // instead of silently wrapping via the `as` cast.
    let now_ms = u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0);
    let last_attempt = MENU_WARMUP_LAST_ATTEMPT_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last_attempt) < MENU_WARMUP_THROTTLE_MS {
        return;
    }
    if MENU_WARMUP_LAST_ATTEMPT_MS
        .compare_exchange(last_attempt, now_ms, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    info!(
        source = %source,
        throttle_ms = MENU_WARMUP_THROTTLE_MS,
        "Menu cache empty, attempting lazy warm-up sync"
    );

    match menu::sync_menu_detailed(db).await {
        Ok(result) => {
            let version = result
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let updated = result
                .get("updated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let counts = result
                .get("counts")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let _ = app.emit(
                "menu_sync",
                serde_json::json!({
                    "source": source,
                    "updated": updated,
                    "version": version,
                    "counts": counts,
                    "timestamp": Utc::now().to_rfc3339(),
                }),
            );
            info!(
                source = %source,
                updated = updated,
                version = %version,
                "Lazy menu warm-up sync completed"
            );
        }
        Err(failure) => {
            handle_lazy_menu_failure(sync_state.inner(), app, source, &failure, revision)
        }
    }
}

async fn admin_fetch(
    db: Option<&db::DbState>,
    path: &str,
    method: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    admin_fetch_detailed(db, path, method, body)
        .await
        .map_err(|error| error.to_string())
}

/// Resolve the terminal's admin endpoint: the normalised dashboard URL and the
/// keyring-held POS API key. Connection strings are parsed only into ephemeral
/// request credentials; publication belongs exclusively to the checked
/// terminal lifecycle.
///
/// Extracted verbatim from `admin_fetch_detailed` so that every transport â€”
/// the JSON [`admin_fetch_detailed`] and the raw-bytes [`admin_fetch_raw`] â€”
/// resolves credentials through exactly the same code path rather than a copy
/// that can drift.
pub(crate) async fn resolve_admin_endpoint(
    db: Option<&db::DbState>,
) -> Result<(String, Zeroizing<String>), api::AdminFetchError> {
    let strict_credential = |key: &str| {
        storage::get_credential_strict(key)
            .map(|value| value.map(|value| value.to_string()))
            .map_err(|_| api::AdminFetchError::statusless("TERMINAL_CREDENTIAL_READ_FAILED"))
    };
    let raw_api_key: Zeroizing<String> = Zeroizing::new(
        strict_credential("pos_api_key")?.ok_or("Terminal not configured: missing API key")?,
    );
    // Wave 9 H1: explicit `Zeroizing<String>` annotation ensures the clone
    // is also wrapped. `Zeroizing<T: Clone>` delegates `Clone` to produce
    // another `Zeroizing<T>` (zeroize crate), but an implicit inference
    // could drift if a future signature change on `Zeroizing` widens the
    // Clone implementation. The annotation pins the wrapping so the cloned
    // copy also zeroes on drop.
    let api_key_source: Zeroizing<String> = raw_api_key.clone();
    let stored_terminal_id = strict_credential("terminal_id")?
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| api::AdminFetchError::statusless("TERMINAL_MANAGED_TUPLE_MISSING"))?;
    let stored_admin_url = strict_credential("admin_dashboard_url")?
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| api::AdminFetchError::statusless("TERMINAL_MANAGED_TUPLE_MISSING"))?;
    if db.is_some_and(commands::settings::terminal_connection_rebind_pending_fail_closed_public) {
        return Err(api::AdminFetchError::statusless("TERMINAL_REBIND_PENDING"));
    }

    let decoded_api_key = api::extract_api_key_from_connection_string(&api_key_source);
    let decoded_terminal_id = api::extract_terminal_id_from_connection_string(&api_key_source);
    let decoded_admin_url = api::extract_admin_url_from_connection_string(&api_key_source);
    let (api_key_value, admin_url) = match decoded_api_key {
        Some(decoded_key) => {
            let decoded_terminal_id = decoded_terminal_id
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    api::AdminFetchError::statusless("TERMINAL_CONNECTION_TUPLE_INVALID")
                })?;
            let decoded_admin_url = decoded_admin_url
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    api::AdminFetchError::statusless("TERMINAL_CONNECTION_TUPLE_INVALID")
                })?;
            if stored_terminal_id.trim() != decoded_terminal_id.trim()
                || api::normalize_admin_url(&stored_admin_url)
                    != api::normalize_admin_url(&decoded_admin_url)
            {
                return Err(api::AdminFetchError::statusless(
                    "TERMINAL_CONNECTION_TUPLE_CONFLICT",
                ));
            }
            (decoded_key, decoded_admin_url)
        }
        None => (raw_api_key.trim().to_string(), stored_admin_url),
    };

    let normalized_admin_url = api::normalize_admin_url(&admin_url);
    if normalized_admin_url.trim().is_empty() {
        return Err(api::AdminFetchError::statusless(
            "Terminal not configured: missing admin URL",
        ));
    }

    let api_key = Zeroizing::new(api_key_value.trim().to_string());
    if api_key.is_empty() {
        return Err(api::AdminFetchError::statusless(
            "Terminal not configured: missing API key",
        ));
    }

    Ok((normalized_admin_url, api_key))
}

#[cfg(test)]
mod admin_endpoint_lifecycle_tests {
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn conflicting_connection_tuple_fails_before_json_request() {
        let server_a = crate::tests::fake_http::MockServer::new(r#"{"ok":true}"#);
        let server_b = crate::tests::fake_http::MockServer::new(r#"{"ok":true}"#);
        let connection_string = format!(
            r#"{{"key":"decoded-b-key","tid":"terminal-b","url":"{}"}}"#,
            server_b.url
        );
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("pos_api_key", connection_string.as_str()),
            ("terminal_id", "terminal-a"),
            ("admin_dashboard_url", server_a.url.as_str()),
            ("organization_id", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
            ("branch_id", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
            (crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1, "actor-a"),
            ("pos_session", "session-a"),
        ]);
        let database = crate::tests::harness::TestDb::open();
        {
            let connection = database.state.conn.lock().expect("seed tuple A mirrors");
            for (key, value) in [
                ("terminal_id", "terminal-a"),
                ("admin_dashboard_url", server_a.url.as_str()),
                ("organization_id", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
                ("branch_id", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
            ] {
                crate::db::set_setting(&connection, "terminal", key, value)
                    .expect("seed tuple A mirror");
            }
            crate::db::set_setting(&connection, "orders", "old_tenant_row", "opaque-a")
                .expect("seed operational sentinel");
        }
        let before = {
            let connection = database
                .state
                .conn
                .lock()
                .expect("snapshot before resolver");
            crate::db::get_all_settings(&connection)
        };

        let error = super::admin_fetch_detailed(
            Some(&database.state),
            "/api/pos/modules/enabled",
            "GET",
            None,
        )
        .await
        .expect_err("conflicting endpoint tuple must fail before HTTP");
        let rendered = error.to_string();
        assert!(!rendered.contains("decoded-b-key"));
        assert!(!rendered.contains(&server_a.url));
        assert!(!rendered.contains(&server_b.url));
        assert_eq!(server_a.count(), 0);
        assert_eq!(server_b.count(), 0);

        let after = {
            let connection = database.state.conn.lock().expect("snapshot after resolver");
            crate::db::get_all_settings(&connection)
        };
        assert_eq!(
            after, before,
            "endpoint resolution persisted derived identity"
        );
        assert_eq!(
            crate::storage::get_credential("pos_api_key").as_deref(),
            Some(connection_string.as_str())
        );
        assert_eq!(
            crate::storage::get_credential("terminal_id").as_deref(),
            Some("terminal-a")
        );
        assert_eq!(
            crate::storage::get_credential(crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1)
                .as_deref(),
            Some("actor-a")
        );
        assert_eq!(crate::storage::session_get().as_deref(), Some("session-a"));
        assert!(crate::read_local_setting(&database.state, "terminal", "pos_api_key").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn strict_admin_url_read_failure_never_falls_back_or_requests() {
        let server = crate::tests::fake_http::MockServer::new(r#"{"ok":true}"#);
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("pos_api_key", "plain-api-key"),
            ("terminal_id", "terminal-a"),
            ("admin_dashboard_url", server.url.as_str()),
        ]);
        let database = crate::tests::harness::TestDb::open();
        {
            let connection = database.state.conn.lock().expect("seed stale URL fallback");
            crate::db::set_setting(
                &connection,
                "terminal",
                "admin_dashboard_url",
                server.url.as_str(),
            )
            .expect("seed stale URL fallback");
        }
        crate::tests::fake_keyring::fail_reads_for(
            "admin_dashboard_url",
            "private backend diagnostic",
        );

        let error = super::admin_fetch_detailed(
            Some(&database.state),
            "/api/pos/modules/enabled",
            "GET",
            None,
        )
        .await
        .expect_err("strict keyring failure must stop before SQLite fallback");
        assert_eq!(server.count(), 0);
        assert!(!error.to_string().contains("private backend diagnostic"));
        assert!(!error.to_string().contains("plain-api-key"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn missing_managed_terminal_or_admin_never_adopts_sqlite_or_decoded_tuple() {
        {
            let server = crate::tests::fake_http::MockServer::new(r#"{"ok":true}"#);
            let _keyring = crate::tests::fake_keyring::install_seeded([
                ("pos_api_key", "plain-api-key"),
                ("terminal_id", "managed-terminal"),
            ]);
            let database = crate::tests::harness::TestDb::open();
            {
                let connection = database.state.conn.lock().expect("seed hostile fallback");
                crate::db::set_setting(
                    &connection,
                    "terminal",
                    "admin_dashboard_url",
                    server.url.as_str(),
                )
                .expect("seed hostile URL");
            }
            super::admin_fetch_detailed(
                Some(&database.state),
                "/api/pos/modules/enabled",
                "GET",
                None,
            )
            .await
            .expect_err("missing managed tuple member must fail before fallback or HTTP");
            assert_eq!(server.count(), 0, "missing managed Admin URL reached HTTP");
            assert!(crate::storage::get_credential("admin_dashboard_url").is_none());
        }

        {
            let server = crate::tests::fake_http::MockServer::new(r#"{"ok":true}"#);
            let connection_string = format!(
                r#"{{"key":"decoded-secret","tid":"decoded-terminal","url":"{}"}}"#,
                server.url
            );
            let _keyring = crate::tests::fake_keyring::install_seeded([
                ("pos_api_key", connection_string.as_str()),
                ("admin_dashboard_url", server.url.as_str()),
            ]);
            let database = crate::tests::harness::TestDb::open();
            {
                let connection = database.state.conn.lock().expect("seed matching fallback");
                crate::db::set_setting(&connection, "terminal", "terminal_id", "decoded-terminal")
                    .expect("seed matching decoded terminal");
            }
            let error = super::admin_fetch_detailed(
                Some(&database.state),
                "/api/pos/modules/enabled",
                "GET",
                None,
            )
            .await
            .expect_err("missing managed terminal must not adopt matching decoded/SQLite tuple");
            assert_eq!(server.count(), 0, "missing managed terminal reached HTTP");
            assert!(!error.to_string().contains("decoded-secret"));
            assert!(crate::storage::get_credential("terminal_id").is_none());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn coherent_plain_tuple_reaches_exactly_one_server() {
        let server = crate::tests::fake_http::MockServer::new(r#"{"ok":true}"#);
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("pos_api_key", "plain-api-key"),
            ("terminal_id", "terminal-a"),
            ("admin_dashboard_url", server.url.as_str()),
        ]);
        let response = super::admin_fetch_detailed(None, "/api/pos/modules/enabled", "GET", None)
            .await
            .expect("coherent request tuple remains valid");
        assert_eq!(response, serde_json::json!({"ok": true}));
        assert_eq!(server.count(), 1);
    }
}

async fn admin_fetch_detailed(
    db: Option<&db::DbState>,
    path: &str,
    method: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, api::AdminFetchError> {
    admin_fetch_detailed_with_timeout(db, path, method, body, api::DEFAULT_TIMEOUT).await
}

/// [`admin_fetch_detailed`] with a caller-chosen request timeout, for the
/// rare call whose server-side work is expected to outlast the default â€”
/// see `api::fetch_from_admin_detailed_with_timeout` for why this exists.
async fn admin_fetch_detailed_with_timeout(
    db: Option<&db::DbState>,
    path: &str,
    method: &str,
    body: Option<serde_json::Value>,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, api::AdminFetchError> {
    validate_admin_api_path(path)?;

    let (normalized_admin_url, api_key) = resolve_admin_endpoint(db).await?;

    api::fetch_from_admin_detailed_with_timeout(
        &normalized_admin_url,
        &api_key,
        path,
        method,
        body,
        timeout,
    )
    .await
}

/// [`admin_fetch_detailed`] for a checked-in staff member: their hosted session
/// is a header the renderer never sees.
async fn admin_fetch_detailed_as_staff(
    db: Option<&db::DbState>,
    path: &str,
    method: &str,
    body: Option<serde_json::Value>,
    staff_session_id: Option<&str>,
) -> Result<serde_json::Value, api::AdminFetchError> {
    validate_admin_api_path(path)?;
    let (normalized_admin_url, api_key) = resolve_admin_endpoint(db).await?;
    api::fetch_from_admin_detailed_with_staff_session(
        &normalized_admin_url,
        &api_key,
        path,
        method,
        body,
        staff_session_id,
        api::DEFAULT_TIMEOUT,
    )
    .await
}

/// Send a **raw byte body** to the admin dashboard over the terminal's
/// authenticated channel.
///
/// Spec: `.claude/specs/invoice-scan-capture/design.md` â€” decision **D11**.
/// Requirement R17.4.
///
/// The sibling of [`admin_fetch`] for captured invoice pages, which cannot ride
/// a JSON body and cannot use multipart (the vendored `reqwest` is compiled
/// without that feature, and stays that way). It is deliberately the *same*
/// function as `admin_fetch` in every respect that matters for trust:
///
/// - the identical `/api/pos` allowlist via [`validate_admin_api_path`] â€” a raw
///   upload can no more reach an arbitrary path than a JSON call can;
/// - the identical keyring credential resolution via [`resolve_admin_endpoint`];
/// - the identical base-URL normalisation, terminal-identity header, and typed
///   error mapping inside [`api::fetch_raw_from_admin_detailed`].
///
/// The only difference is that `body` is bytes and the caller names the
/// `content_type`. `extra_headers` carries per-request metadata that rides
/// outside the body (for capture pages: `x-capture-content-type` and the
/// SHA-256 `x-capture-content-hash` the server re-computes and verifies);
/// headers the transport owns are refused, never silently dropped.
#[allow(dead_code)] // Consumed by the capture worker's page uploader (next task in the plan).
async fn admin_fetch_raw(
    db: Option<&db::DbState>,
    path: &str,
    method: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Result<serde_json::Value, api::AdminFetchError> {
    validate_admin_api_path(path)?;

    let (normalized_admin_url, api_key) = resolve_admin_endpoint(db).await?;

    api::fetch_raw_from_admin_detailed(
        &normalized_admin_url,
        &api_key,
        path,
        method,
        content_type,
        extra_headers,
        body,
    )
    .await
}

async fn updater_manifest_is_reachable() -> Result<bool, String> {
    // Hard timeout so a stalled GitHub CDN connection cannot hang the
    // updater check indefinitely. 15s is well above a healthy round-trip
    // and below any reasonable user-facing wait tolerance.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("updater manifest client: {e}"))?;

    let response = match client.head(UPDATER_MANIFEST_URL).send().await {
        Ok(resp) => resp,
        Err(_) => client
            .get(UPDATER_MANIFEST_URL)
            .send()
            .await
            .map_err(|e| format!("updater manifest request: {e}"))?,
    };

    Ok(response.status().is_success())
}

// ============================================================================
// IPC command handlers
//
// Real implementations delegate to their respective modules (storage, api,
// auth, db, menu, sync). Commands still marked "(stubs)" will be replaced
// as additional subsystems are built out.
// ============================================================================

// -- Modules -----------------------------------------------------------------

#[cfg(target_os = "windows")]
pub(crate) fn read_system_clipboard_text(limit: usize) -> Result<String, String> {
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError, HGLOBAL},
        System::{
            DataExchange::{
                CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
            },
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        },
    };

    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: created only after this thread successfully opened the clipboard.
            unsafe { CloseClipboard() };
        }
    }
    struct Locked(HGLOBAL);
    impl Drop for Locked {
        fn drop(&mut self) {
            // SAFETY: every successful lock is released before closing the clipboard.
            unsafe { GlobalUnlock(self.0) };
        }
    }

    // A copy from another app may briefly hold the lock. This runs on a
    // blocking worker and never waits on the WebView event loop.
    for attempt in 0..5 {
        // SAFETY: a null owner is supported for read-only clipboard access.
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(5) {
            return Err("Clipboard access denied".into());
        }
        if attempt == 4 {
            return Err("Clipboard busy".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(12));
    }
    let _open = Open;
    // SAFETY: CF_UNICODETEXT supplies a system-owned, NUL-terminated UTF-16
    // allocation. Read only within GlobalSize and never free the system handle.
    unsafe {
        let format = CF_UNICODETEXT.0.into();
        if IsClipboardFormatAvailable(format) == 0 {
            return Err("No text on clipboard".into());
        }
        SetLastError(0);
        let handle = GetClipboardData(format);
        if handle.is_null() {
            let status = GetLastError();
            #[cfg(debug_assertions)]
            warn!(status, "Windows did not provide clipboard text");
            return Err(clipboard_read_error(status).into());
        }
        let capacity = GlobalSize(handle) / std::mem::size_of::<u16>();
        let ptr = GlobalLock(handle).cast::<u16>();
        if ptr.is_null() {
            return Err("Cannot lock clipboard text".into());
        }
        let _locked = Locked(handle);
        decode_clipboard_text((0..capacity.min(limit + 1)).map(|i| ptr.add(i).read()))
    }
}

#[cfg(any(target_os = "windows", test))]
fn clipboard_read_error(status: u32) -> &'static str {
    // ERROR_ACCESS_DENIED can occur even after a successful OpenClipboard.
    match status {
        5 => "Clipboard access denied",
        _ => "Clipboard text unavailable",
    }
}

#[cfg(any(target_os = "windows", test))]
fn decode_clipboard_text(units: impl Iterator<Item = u16>) -> Result<String, String> {
    let mut text = String::new();
    for ch in char::decode_utf16(units) {
        match ch {
            Ok('\0') => return Ok(text),
            Ok(c) => text.push(c),
            Err(_) => return Err("Invalid clipboard text".into()),
        }
    }
    Err("Clipboard text is oversized or unterminated".into())
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn read_system_clipboard_text(_limit: usize) -> Result<String, String> {
    Err("Clipboard read is not implemented on this platform".into())
}

pub(crate) fn write_system_clipboard_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$text = [Console]::In.ReadToEnd(); Set-Clipboard -Value $text",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("write clipboard spawn: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("write clipboard stdin: {e}"))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("write clipboard wait: {e}"))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(format!("write clipboard failed: {err}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
        Err("Clipboard write is not implemented on this platform".into())
    }
}

// -- Update ------------------------------------------------------------------

// -- API proxy ---------------------------------------------------------------

// ============================================================================
// App entry point
// ============================================================================

/// Transport restoration follows identity recovery and checked maintenance.
/// The callback schedules the existing LAN owner exactly once, before Repairs
/// access recovery can wait on HTTP. Legacy unknown-purpose binding recovery
/// still completes before transport restoration.
///
/// The outer error is the terminal binding: it stays fail-closed and the
/// transport stays down. The inner result is the Repairs staging janitor: a
/// failure there latches Repairs maintenance only, so the waiters' LAN
/// receiver still comes up on a healthy binding.
pub(crate) async fn reconcile_native_startup(
    db: &db::DbState,
    restore_transport: impl FnOnce(),
) -> Result<Result<repairs::RepairStagingJanitorReport, String>, String> {
    let binding = commands::settings::reconcile_startup_terminal_binding_before_access(db).await?;
    if binding.is_none() && commands::settings::terminal_connection_rebind_pending(db)? {
        // An interrupted clear needs the original till's code before maintenance or LAN.
        return Ok(Ok(repairs::RepairStagingJanitorReport::default()));
    }
    let janitor = {
        let connection = db
            .lock_traced("repairs_startup_janitor")
            .map_err(|_| "REPAIR_NATIVE_STATE_UNAVAILABLE")?;
        repairs::run_startup_staging_janitor(&connection)
    };
    if janitor.is_err() {
        repairs::latch_startup_repair_maintenance_failure();
    }
    // The LAN receiver needs a healthy binding: a binding latch set earlier in
    // startup (the protected-settings scrub) keeps it down, as before.
    drop(repairs::acquire_terminal_binding_lease()?);
    {
        let _lease = repairs::acquire_terminal_binding_lease()?;
        let connection = db
            .lock_traced("edit_settlement_startup")
            .map_err(|error| error.to_string())?;
        if edit_settlement_recovery::collapse_proven_chains_on_startup(&connection).is_err() {
            warn!(target: "checkout::order_edit", event_code = "checkout_edit_chain_collapse_failed", "Held edit chain recovery deferred");
        }
    }
    restore_transport();
    commands::settings::reconcile_startup_repair_access(db).await;
    Ok(janitor)
}

// Tokenize Windows browser arguments without rewriting any retained argument.
// Quotes can enclose a switch or its value; names are case insensitive.
fn webview_arguments_for_profile(input: &str, release: bool) -> String {
    if !release {
        return input.to_owned();
    }
    let mut tokens = Vec::new();
    let mut start = None;
    let mut quote = None;
    for (at, c) in input.char_indices() {
        if start.is_none() && !c.is_whitespace() {
            start = Some(at);
        }
        if c == '\'' || c == '"' {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            }
        }
        if c.is_whitespace() && quote.is_none() {
            if let Some(from) = start.take() {
                tokens.push(&input[from..at]);
            }
        }
    }
    if let Some(from) = start {
        tokens.push(&input[from..]);
    }
    let mut kept = Vec::new();
    let mut removed = false;
    let mut skip_value = false;
    for token in tokens {
        let decoded = token.replace(['\'', '"'], "");
        let plain = decoded.as_str();
        if skip_value && !plain.starts_with("--") {
            skip_value = plain == "=";
            continue;
        }
        skip_value = false;
        let name = plain
            .split('=')
            .next()
            .unwrap_or(plain)
            .trim_matches(['\'', '"']);
        if [
            "--remote-debugging-port",
            "--remote-debugging-pipe",
            "--auto-open-devtools-for-tabs",
        ]
        .iter()
        .any(|switch| name.eq_ignore_ascii_case(switch))
        {
            removed = true;
            skip_value = !plain.contains('=');
        } else {
            kept.push(token);
        }
    }
    if removed {
        kept.join(" ")
    } else {
        input.to_owned()
    }
}
static WEBVIEW_DEBUG_ARGUMENT_REMOVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
fn warn_webview_debugging_removed() {
    // Sanitization precedes logging setup as well as WebView creation. Emit
    // once after the file subscriber exists, without retaining argument values.
    WEBVIEW_DEBUG_ARGUMENT_REMOVED.store(true, Ordering::Release);
}
fn strip_release_webview_debugging_port() {
    #[cfg(not(debug_assertions))]
    strip_webview_environment_for_profile(true);
}
#[cfg(any(test, not(debug_assertions)))]
fn strip_webview_environment_for_profile(release: bool) {
    if !release {
        return;
    }
    const KEY: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
    if let Some(original) = std::env::var_os(KEY) {
        let clean = webview_arguments_for_profile(&original.to_string_lossy(), true);
        if original != std::ffi::OsStr::new(&clean) {
            std::env::set_var(KEY, clean);
            warn_webview_debugging_removed();
        }
    }
}
fn strip_webview_windows(windows: &mut [tauri::utils::config::WindowConfig], release: bool) {
    if !release {
        return;
    }
    for window in windows {
        if let Some(arguments) = &mut window.additional_browser_args {
            let clean = webview_arguments_for_profile(arguments, true);
            if *arguments != clean {
                *arguments = clean;
                warn_webview_debugging_removed();
            }
        }
    }
}
fn strip_release_webview_config(context: &mut tauri::Context<tauri::Wry>) {
    strip_webview_windows(
        &mut context.config_mut().app.windows,
        !cfg!(debug_assertions),
    );
}

// The CLI merges the preview config, while the keyring is selected at compile
// time. A partial invocation must never combine one profile with the other.
const PREVIEW_IDENTIFIER: &str = "com.thesmall.pos.onboardingpreview";
const ONBOARDING_PREVIEW: bool = cfg!(all(
    debug_assertions,
    feature = "onboarding-preview",
    not(test)
));

fn preview_configuration_matches(identifier: &str, feature: bool, debug: bool) -> bool {
    if feature {
        debug && identifier == PREVIEW_IDENTIFIER
    } else {
        !identifier.eq_ignore_ascii_case(PREVIEW_IDENTIFIER)
    }
}

pub fn run() {
    strip_release_webview_debugging_port();
    let startup_mode = match startup_recovery::parse_process_startup_mode() {
        Ok(mode) => mode,
        Err(error) => {
            eprintln!("startup rejected: {error}");
            startup_recovery::show_native_startup_failure(
                startup_recovery::NativeStartupFailure::InvalidArguments,
            );
            std::process::exit(2);
        }
    };

    if let startup_recovery::StartupMode::ResetHelper(manifest_path) = startup_mode {
        reset::run_reset_helper_process_with(
            &manifest_path,
            reset::run_reset_helper,
            |code, error| {
                eprintln!("reset helper failed: {error}");
                std::process::exit(code);
            },
        );
        return;
    }

    let mut context = tauri::generate_context!();
    strip_release_webview_config(&mut context);
    let compiled_identifier = context.config().identifier.clone();
    if !preview_configuration_matches(
        &compiled_identifier,
        cfg!(feature = "onboarding-preview"),
        cfg!(debug_assertions),
    ) {
        eprintln!("Invalid setup preview profile. Start the preview with Start-POS-Preview.cmd.");
        std::process::exit(2);
    }
    if startup_mode == startup_recovery::StartupMode::UninstallSummary {
        if startup_recovery::show_uninstall_summary(&compiled_identifier).is_err() {
            std::process::exit(1);
        }
        return;
    }
    let emergency_mode = matches!(
        startup_mode,
        startup_recovery::StartupMode::EmergencyRecovery
    );
    let result = startup_recovery::run_startup_with(
        startup_mode,
        || startup_recovery::acquire_runtime_mutex_for_identifier(&compiled_identifier),
        |_| Err("RESET_HELPER_DISPATCH_ORDER_VIOLATION".to_string()),
        || {
            match startup_recovery::run_native_emergency_recovery(&compiled_identifier)? {
                startup_recovery::EmergencyRecoveryDisposition::Cancelled => {}
                startup_recovery::EmergencyRecoveryDisposition::Accepted(_) => {
                    eprintln!("emergency recovery helper accepted ownership");
                }
                startup_recovery::EmergencyRecoveryDisposition::NotStarted(error) => {
                    eprintln!("emergency recovery helper was not started: {error}");
                    startup_recovery::show_native_startup_failure(
                        startup_recovery::NativeStartupFailure::ResetNotStarted,
                    );
                }
            }
            Ok(())
        },
        || {
            reset::prepare_normal_startup_after_reset()?;
            run_normal(context);
            Ok(())
        },
    );
    if let Err(error) = result {
        if error == "POS_ALREADY_RUNNING" {
            startup_recovery::show_native_already_running();
        } else {
            eprintln!("startup failed: {error}");
            startup_recovery::show_native_startup_failure(if emergency_mode {
                startup_recovery::NativeStartupFailure::EmergencyRecoveryFailed
            } else {
                startup_recovery::NativeStartupFailure::NormalStartupFailed
            });
        }
    }
}

fn run_normal(context: tauri::Context<tauri::Wry>) {
    // Record start time for uptime tracking
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    APP_START_EPOCH.store(epoch, Ordering::Relaxed);

    // Initialize structured logging (console + rolling file)
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,the_small_pos_lib=info"));

    // Prune old log files before setting up the appender
    diagnostics::prune_old_logs();

    // Rolling file appender: creates daily log files in the logs directory
    let log_dir = diagnostics::get_log_dir();
    std::fs::create_dir_all(&log_dir).ok();

    let file_appender = tracing_appender::rolling::daily(&log_dir, "pos");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_target(true);
    let console_layer = fmt::layer().with_target(true);
    tracing_subscriber::registry()
        .with(env_filter)
        .with(console_layer)
        .with(file_layer)
        .init();
    if WEBVIEW_DEBUG_ARGUMENT_REMOVED.swap(false, Ordering::AcqRel) {
        warn!("SUPPORT_RELEASE_WEBVIEW_DEBUG_ARGUMENT_REMOVED");
    }

    // Keep the guard alive for the lifetime of the app â€” dropping it flushes logs.
    // We leak it intentionally since the app runs until process exit.
    std::mem::forget(_guard);

    // Install panic hook now that tracing is ready. Any panic before this point
    // still falls through to Rust's default stderr hook.
    panic_hook::install();
    // A fault that is not a panic (an illegal instruction, an unhandled access violation) left
    // no trace at all: record where it happened before Windows ends the process.
    native_crash::install();

    info!("Starting The Small POS v{}", env!("CARGO_PKG_VERSION"));
    native_crash::log_last_record();

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Native folder picker for the invoice-capture watched-folder source
        // (`.claude/specs/invoice-scan-capture/` D-UI, R3.1). The JS half was
        // already a package.json dependency; without this registration every
        // `open()` call from the renderer failed at runtime. The capability
        // grant is narrowed to `dialog:allow-open` in
        // `capabilities/default.json` â€” picking a folder is the only thing the
        // capture flow asks the user's file system for.
        .plugin(tauri_plugin_dialog::init())
        // Prevent the native window menu at the source instead of racing to
        // remove it after the window is realized.
        //
        // Tauri 2 only auto-generates the default menu (File/Edit/View/Window/
        // Help) on macOS, and only attaches an app-wide menu to a window when
        // `AppHandle::menu()` returns `Some`. Earlier rounds set an EMPTY app
        // menu (`Menu::new`) and then called `app.remove_menu()` /
        // `window.remove_menu()` from `setup()`. That failed live QA because
        // config windows ("main") are built *before* the setup closure runs
        // (tauri `app.rs`: build config windows, then run the setup closure),
        // so the empty menu was already attached to the window via muda's
        // native `SetMenu`/`DrawMenuBar`, and the removal was a deferred
        // `run_on_main_thread` cleanup that raced the already-realized window
        // and its menu-hosting titlebar.
        //
        // Fix: disable the macOS default AND never set an app-wide menu, so
        // `AppHandle::menu()` stays `None`. Every window then gets `None` for
        // its menu at creation time â€” the main window here, plus the
        // runtime-created customer/external display window in
        // `commands::system_ui::display_open_window` (which also inherits the
        // app menu). muda's `SetMenu` is therefore never invoked, so there is
        // no native menu, and no menu-hosting titlebar, to remove. The
        // borderless shell itself comes from `decorations: false` in
        // `tauri.conf.json`; the `setup()` step below re-asserts it on the live
        // window as defense-in-depth. Custom in-app titlebar/window controls
        // are unaffected.
        .enable_macos_default_menu(false)
        .setup(|app| {
            main_thread::install(app.handle());
            use std::sync::Arc;
            use tauri::Manager;

            // Re-assert the borderless shell contract on the live main window.
            // `decorations: false` in tauri.conf.json already creates the window
            // without a native titlebar; this idempotent re-assertion guards the
            // dev/debug/rebuilt exe against any path that could flip it back on.
            // Best-effort: a failure must warn, never abort startup.
            #[cfg(desktop)]
            {
                // `get_window`, not `get_webview_window`: once the efood Partner
                // webview is added as a child, the main window is no longer a
                // single-webview window and the latter lookup returns None.
                if let Some(main_window) = app.get_window("main") {
                    if let Err(error) = main_window.set_decorations(false) {
                        warn!(error = %error, "Startup: failed to keep main window decorations disabled");
                    }
                } else {
                    warn!("Startup: main window not found for shell decorations assertion");
                }

                // Keep full responsiveness while the POS is active; lower
                // WebView2's memory target only while its window is inactive.
                memory_trim::start_activity_policy(app.handle());

                // A lost render process left the window blank white and the till dead on
                // screen: log it and reload the page (capped).
                webview_recovery::install(app.handle());
            }

            let app_data_dir = app.path().app_data_dir().map_err(|e| {
                error!("Failed to get app data dir: {e}");
                e
            })?;

            match app.path().app_cache_dir() {
                Ok(app_cache_dir) => {
                    if let Err(error) = repair_attachment_cache::initialize(&app_cache_dir) {
                        error!(error = %error, "Repair attachment cache startup purge failed closed");
                        repairs::latch_startup_repair_maintenance_failure();
                    }
                }
                Err(error) => {
                    error!(error = %error, "Repair attachment cache path is unavailable");
                    repairs::latch_startup_repair_maintenance_failure();
                }
            }

            if let Err(error) = recovery::ensure_recovery_dirs(&app_data_dir) {
                warn!(error = %error, "Failed to ensure recovery directories");
            }
            if let Err(error) = recovery::maybe_apply_pending_restore(&app_data_dir) {
                error!(error = %error, "Failed to apply pending recovery restore");
            }

            // Main DB connection for Tauri commands
            let db_state = db::init(&app_data_dir).map_err(|e| {
                error!("Failed to initialize database: {e}");
                format!("Failed to initialize database: {e}")
            })?;
            if let Err(error) =
                commands::api_bridge::purge_caller_id_admin_cache(&db_state)
            {
                warn!(error = %error, "Failed to purge legacy Caller ID API cache");
            }
            if let Err(error) = commands::api_bridge::purge_repair_admin_cache(&db_state) {
                warn!(error = %error, "Failed to purge legacy repair API cache");
            }
            if let Err(error) = commands::api_bridge::purge_customer_admin_cache(&db_state) {
                warn!(error = %error, "Failed to purge saved customer API answers");
            }
            if let Err(error) = scrub_sensitive_local_settings_checked(&db_state) {
                // Binding class: the scrub removes terminal credentials and LAN
                // pairing secrets from SQLite, not anything of Repairs.
                error!(error = %error, "Failed to scrub protected local settings");
                repairs::latch_startup_binding_maintenance_failure();
            }
            // Staff PIN hashes move from SQLite to the OS credential store; the
            // SQLite copies are wiped (desktop offline check-in, 14/10/2026).
            match auth::migrate_plaintext_staff_pin_hashes(&db_state) {
                Ok(report) if report.changed() => {
                    info!(?report, "Moved staff PIN hashes out of SQLite")
                }
                Ok(_) => {}
                Err(error) => {
                    error!(error = %error, "Failed to move staff PIN hashes out of SQLite")
                }
            }
            let caller_id_manager = Arc::new(callerid::CallerIdManager::new());
            app.manage(db_state);
            // Names a long hold of the main connection in the support bundle
            // (db_lock_held_long); it only ever try-locks (field incident).
            database_lock::start_watchdog();

            // Auth state
            app.manage(auth::AuthState::new());
            app.manage(lan_transport::LanTransportState::default());
            app.manage(UpdaterRuntimeState::default());
            app.manage(ecr::DeviceManager::new());
            app.manage(Arc::clone(&caller_id_manager));

            tauri::async_runtime::spawn(async move {
                commands::updates::reconcile_update_state_on_startup().await;
            });

            // Sync state (shared between commands and background loop)
            let sync_state = Arc::new(sync::SyncState::new());
            app.manage(sync_state.clone());

            // Cancellation token for graceful shutdown of background tasks
            let cancel_token = tokio_util::sync::CancellationToken::new();
            app.manage(cancel_token.clone());
            {
                let caller_id_manager = Arc::clone(&caller_id_manager);
                let caller_id_cancel = cancel_token.clone();
                let caller_id_startup = commands::callerid::start_grandstream_fxo_runtime(
                    main_thread::shared(),
                    caller_id_manager,
                    caller_id_cancel,
                );
                tauri::async_runtime::spawn(caller_id_startup);
                // The local call record expires whether or not Caller ID runs.
                callerid::call_log::start_purge_worker(cancel_token.clone());
            }

            // Second DB connection for the background sync loop
            let db_for_sync = match db::init(&app_data_dir) {
                Ok(db) => Some(Arc::new(db)),
                Err(e) => {
                    error!("Failed to init sync database: {e} â€” sync worker disabled");
                    None
                }
            };
            let db_for_startup = db_for_sync.clone();
            {
                let db_state = app.state::<db::DbState>();
                match tauri::async_runtime::block_on(reconcile_native_startup(&db_state, || {
                    tauri::async_runtime::spawn(async move {
                        if let Err(error) = lan_transport::restore_startup().await {
                            warn!(error = %error, "Saved LAN receiver could not start; cloud sync remains available");
                        }
                    });
                })) {
                    Ok(Ok(report)) => {
                        if report.cleanup_failures > 0 {
                            warn!(
                                cleaned_terminal_rows = report.cleaned_terminal_rows,
                                deferred_live_queue_rows = report.deferred_live_queue_rows,
                                cleanup_failures = report.cleanup_failures,
                                orphan_part_files_removed = report.orphan_part_files_removed,
                                orphan_bin_files_removed = report.orphan_bin_files_removed,
                                "Repair staging startup janitor completed with deferred cleanup"
                            );
                        } else if report != repairs::RepairStagingJanitorReport::default() {
                            info!(
                                cleaned_terminal_rows = report.cleaned_terminal_rows,
                                deferred_live_queue_rows = report.deferred_live_queue_rows,
                                cleanup_failures = report.cleanup_failures,
                                orphan_part_files_removed = report.orphan_part_files_removed,
                                orphan_bin_files_removed = report.orphan_bin_files_removed,
                                "Repair staging startup janitor completed"
                            );
                        }
                    }
                    Ok(Err(error)) => {
                        error!("Repairs staging maintenance failed at startup; Repairs stays unavailable: {error}");
                    }
                    Err(error) => {
                        error!("Terminal identity or staging reconciliation failed; startup remains blocked: {error}");
                        repairs::latch_startup_binding_maintenance_failure();
                    }
                }
            }

            // Offline week Î©6 (22/10/2026): the saved LAN receiver started
            // only at startup, and an offline boot cannot pass its cloud main
            // authority check. Retry the same restore when the till's own
            // connectivity check turns reachable. Transitions only: the sync
            // loop emits `network_status` every cycle, and a till the server
            // does not accept as a main must not call `pos/lan/validate`
            // every 15 s.
            {
                use tauri::Listener as _;
                let last_online = std::sync::Mutex::new(None::<bool>);
                app.listen("network_status", move |event| {
                    let Some(online) = serde_json::from_str::<serde_json::Value>(event.payload())
                        .ok()
                        .and_then(|payload| {
                            payload.get("isOnline").and_then(serde_json::Value::as_bool)
                        })
                    else {
                        return;
                    };
                    let came_online = match last_online.lock() {
                        Ok(mut last) => {
                            let previous = last.replace(online);
                            online && previous != Some(true)
                        }
                        Err(_) => false,
                    };
                    if came_online {
                        tauri::async_runtime::spawn(support::app_commands::settle_open());
                        tauri::async_runtime::spawn(async move {
                            if let Err(error) = lan_transport::restore_startup().await {
                                warn!(error = %error, "Saved LAN receiver could not restart after reconnection; cloud sync remains available");
                            }
                        });
                    }
                });
            }

            tauri::async_runtime::spawn(support::app_commands::settle_open());

            // Start background sync loop (15s interval)
            if let Some(db_for_sync) = db_for_sync {
                sync::start_sync_loop(
                    db_for_sync,
                    sync_state.clone(),
                    15,
                    cancel_token.clone(),
                );
            }

            match db::init(&app_data_dir) {
                Ok(db) => {
                    sync::start_terminal_heartbeat_loop(
                        Arc::new(db),
                        sync_state.clone(),
                        30,
                        cancel_token.clone(),
                    );
                }
                Err(e) => {
                    error!("Failed to init heartbeat database: {e} â€” terminal heartbeat loop disabled");
                }
            }

            // Third DB connection for the background print worker. This worker is the
            // ONLY periodic driver of print-job retry backoff and stale-'printing'
            // recovery, so a transient init failure (AV file lock, handle/disk
            // exhaustion) must not disable it for the whole process lifetime. Retry
            // with backoff in the background instead of giving up on the first error.
            {
                let print_data_dir = app_data_dir.clone();
                let print_cancel = cancel_token.clone();
                tauri::async_runtime::spawn(async move {
                    const MAX_PRINT_DB_ATTEMPTS: u32 = 10;
                    let mut attempt: u32 = 0;
                    loop {
                        if print_cancel.is_cancelled() {
                            return;
                        }
                        match db::init(&print_data_dir) {
                            Ok(db) => {
                                if attempt > 0 {
                                    info!("Print worker DB initialized after {attempt} retry attempt(s)");
                                }
                                // start_print_worker spawns its own loop and takes ownership.
                                print::start_print_worker(
                                    Arc::new(db),
                                    print_data_dir.clone(),
                                    5,
                                    print_cancel.clone(),
                                );
                                return;
                            }
                            Err(e) => {
                                attempt += 1;
                                if attempt >= MAX_PRINT_DB_ATTEMPTS {
                                    error!("Print worker permanently disabled after {attempt} DB init attempts: {e}");
                                    return;
                                }
                                let backoff_secs = (attempt as u64).min(10);
                                warn!("Print worker DB init attempt {attempt} failed: {e}; retrying in {backoff_secs}s");
                                tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
                            }
                        }
                    }
                });
            }

            // Start background printer status monitor (15s interval)
            match db::init(&app_data_dir) {
                Ok(db) => {
                    let db_for_printer_status = Arc::new(db);
                    commands::print::start_printer_status_monitor(
                        db_for_printer_status,
                        15,
                        cancel_token.clone(),
                    );
                }
                Err(e) => {
                    error!("Failed to init printer status database: {e} â€” printer status monitor disabled");
                }
            }

            // Start background system health monitor (30s interval)
            match db::init(&app_data_dir) {
                Ok(db) => {
                    let db_for_system_health = Arc::new(db);
                    commands::diagnostics::start_system_health_monitor(
                        db_for_system_health,
                        sync_state.clone(),
                        30,
                        cancel_token.clone(),
                    );
                    // ...and at once when the till writes something it shows.
                    health_changes::start(cancel_token.clone());
                }
                Err(e) => {
                    error!("Failed to init system health database: {e} â€” system health monitor disabled");
                }
            }

            // Start safe remote incident reporter (45s interval)
            match db::init(&app_data_dir) {
                Ok(db) => {
                    let db_for_incident_reporter = Arc::new(db);
                    commands::diagnostics::start_remote_incident_reporter(
                        db_for_incident_reporter,
                        sync_state.clone(),
                        45,
                        cancel_token.clone(),
                    );
                }
                Err(e) => {
                    error!("Failed to init incident reporting database: {e} â€” remote incident reporter disabled");
                }
            }

            match db::init(&app_data_dir) {
                Ok(db) => {
                    recovery::start_snapshot_monitor(Arc::new(db), 15 * 60, cancel_token.clone());
                }
                Err(e) => {
                    error!("Failed to init recovery database: {e} â€” recovery snapshot monitor disabled");
                }
            }

            // Start background menu version monitor (30s interval)
            match db::init(&app_data_dir) {
                Ok(db) => {
                    let db_for_menu_version = Arc::new(db);
                    commands::menu::start_menu_version_monitor(
                        main_thread::shared(),
                        db_for_menu_version,
                        sync_state.clone(),
                        30,
                        cancel_token.clone(),
                    );
                }
                Err(e) => {
                    error!("Failed to init menu monitor database: {e} â€” menu monitor disabled");
                }
            }

            // Start the invoice-capture watched-folder engine (10s poll sweep
            // plus filesystem change notifications). It sweeps every configured
            // folder before watching it, so invoices that arrived while the POS
            // was closed are picked up on startup. A terminal with no watched
            // folder configured does nothing here.
            match db::init(&app_data_dir) {
                Ok(db) => {
                    capture::watcher::start_watched_folder_worker(
                        main_thread::shared(),
                        Arc::new(db),
                        app_data_dir.clone(),
                        capture::watcher::POLL_SWEEP_INTERVAL_SECS,
                        cancel_token.clone(),
                    );
                }
                Err(e) => {
                    error!("Failed to init capture watcher database: {e} â€” watched-folder capture disabled");
                }
            }

            // Start the invoice-capture recognition worker (15s cadence, plus an
            // early wake on a new capture or on connectivity returning). It
            // uploads finished captures page by page, runs recognition, and is
            // the only thing that deletes a committed capture's local files.
            match db::init(&app_data_dir) {
                Ok(db) => {
                    capture::worker::start_capture_worker(
                        main_thread::shared(),
                        Arc::new(db),
                        app_data_dir.clone(),
                        capture::worker::WORKER_INTERVAL_SECS,
                        cancel_token.clone(),
                    );
                }
                Err(e) => {
                    error!("Failed to init capture worker database: {e} â€” invoice recognition disabled");
                }
            }

            // Fetch terminal config (branch_id etc.) from admin on startup
            if storage::is_configured() {
                let startup_app = main_thread::shared();
                let startup_db = db_for_startup;
                let startup_sync_state = sync_state.clone();
                tauri::async_runtime::spawn(async move {
                    let Some(startup_db) = startup_db else {
                        return;
                    };

                    let revision = startup_sync_state.remote_auth_revision();
                    match commands::settings::refresh_terminal_context_from_admin(startup_db.as_ref()).await {
                        Ok(()) => {
                            startup_sync_state.clear_remote_auth_pause_at_revision(revision);
                            if let Err(error) = sync::send_terminal_heartbeat_now(
                                startup_db.as_ref(),
                                startup_sync_state.as_ref(),
                            )
                            .await
                            {
                                warn!("Startup: failed to send terminal heartbeat: {error}");
                            }
                        }
                        Err(error) => {
                            warn!("Startup: failed to fetch terminal config: {error}");
                            if is_terminal_auth_failure(&error) {
                                handle_invalid_terminal_credentials(
                                    startup_db.as_ref(),
                                    startup_sync_state.as_ref(),
                                    startup_app,
                                    "startup_terminal_config_fetch",
                                    &error,
                                    revision,
                                );
                            }
                        }
                    }
                });
            }

            // W6: `orders.payment_method` was dropped in migration v55;
            // stickiness is structurally impossible now (no column to
            // stick). The prior boot-time `repair_sticky_split_payment_methods`
            // hook was removed along with the column.

            info!("Database, auth, sync, and print worker registered");
            Ok(())
        })
        .invoke_handler(|invoke| {
            if !commands::system_ui::display_receiver_command_allowed(
                invoke.message.webview_ref().label(), invoke.message.command(),
            ) {
                invoke.resolver.reject("Command unavailable to connected display receiver");
                return true;
            }
            let handler: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
                checkout_drafts::checkout_draft_get,
                checkout_drafts::checkout_draft_check_admission,
                checkout_drafts::checkout_draft_put,
                checkout_drafts::checkout_draft_delete,
                checkout_drafts::checkout_draft_inspect,
                checkout_drafts::checkout_draft_park,
                checkout_drafts::checkout_draft_set_aside_edit,
                checkout_drafts::checkout_draft_report_failure,
                checkout_drafts::checkout_draft_resume_declined,
                table_attempt_recovery::table_attempt_recovery_status,
                table_attempt_recovery::table_attempt_recovery_confirm_original,
                table_attempt_recovery::table_attempt_recovery_discard_edit,
            // App lifecycle
            support::session::support_request_code,
            support::session::support_actors,
            support::session::support_staff_renew,
            support::session::support_consent_fetch,
            support::session::support_consent_accept,
            support::session::support_consent_decline,
            support::session::support_cancel_code,
            ai_receptionist::ai_receptionist_state,
            commands::api_bridge::ai_receptionist_request,
            support::session::support_banner_state,
            support::session::support_end,
            support::session::support_end_open,
            support::session::support_extend,
            support::session::support_doorbell,
            support::onsite::support_onsite_decision,
            support::remedy_run::till_list_remedies,
            support::remedy_run::support_remedy_result,
            support::matcher::support_matcher_inputs,
            support::device_apply::support_undo_device_apply,
            support::restore::support_list_snapshots,
            support::restore::support_restore_notice,
            support::restore::support_restore_snapshot,
            support::restore::support_list_quarantine,
            support::restore::support_restore_quarantine,
            support::critical_op::support_payment_open,
            support::critical_op::support_payment_closed,
            memory_trim::memory_trim_webview,
            commands::runtime::app_shutdown,
            commands::runtime::app_restart,
            commands::runtime::app_get_version,
            commands::runtime::app_get_shutdown_status,
            commands::runtime::system_get_info,
            commands::runtime::system_open_external_url,
            commands::system_ui::system_open_settings,
            // Auth
            commands::auth::auth_login,
            commands::auth::auth_logout,
            commands::auth::auth_get_current_session,
            commands::auth::auth_validate_session,
            commands::auth::auth_has_permission,
            commands::auth::auth_get_session_stats,
            commands::auth::auth_confirm_privileged_action,
            commands::auth::auth_manager_approval_available,
            commands::auth::auth_setup_pin,
            commands::auth::auth_secure_session_get,
            commands::auth::auth_secure_session_set,
            commands::auth::auth_secure_session_clear,
            commands::auth::auth_secure_session_expire,
            // Staff auth
            commands::auth::staff_auth_authenticate_pin,
            commands::auth::staff_auth_verify_check_in_pin,
            commands::auth::staff_auth_refresh_directory,
            commands::auth::staff_auth_get_session,
            commands::auth::staff_auth_get_current,
            commands::auth::staff_auth_has_permission,
            commands::auth::staff_auth_has_any_permission,
            commands::auth::staff_auth_logout,
            commands::auth::staff_auth_validate_session,
            commands::auth::staff_auth_track_activity,
            // Settings
            commands::settings::get_settings,
            commands::settings::settings_is_configured,
            commands::settings::settings_get,
            commands::settings::settings_get_local,
            commands::settings::settings_get_reset_status,
            commands::settings::settings_set,
            commands::settings::settings_update_local,
            commands::settings::settings_factory_reset,
            commands::settings::settings_update_terminal_credentials,
            commands::settings::settings_get_admin_url,
            commands::settings::settings_clear_connection,
            commands::settings::settings_get_discount_max,
            commands::settings::settings_set_discount_max,
            commands::settings::settings_get_tax_rate,
            commands::settings::settings_set_tax_rate,
            commands::settings::settings_get_language,
            commands::settings::settings_set_language,
            commands::settings::update_settings,
            commands::settings::settings_get_pos_api_key,
            commands::settings::settings_get_credential_status,
            // Terminal config
            commands::settings::terminal_config_get_settings,
            commands::settings::terminal_config_get_setting,
            commands::settings::terminal_config_get_branch_id,
            commands::settings::terminal_config_get_terminal_id,
            commands::settings::terminal_config_get_organization_id,
            commands::settings::terminal_config_get_business_type,
            commands::settings::terminal_config_get_full_config,
            commands::settings::terminal_config_sync_from_admin,
            commands::settings::terminal_config_refresh,
            // Orders
            commands::orders::order_get_all,
            commands::orders::order_get_by_id,
            commands::orders::order_get_by_customer_phone,
            commands::orders::order_create,
            commands::orders::order_create_with_initial_payment,
            commands::orders::order_update_status,
            manual_order_cancellation::order_prepare_manual_cancel,
            manual_order_cancellation::order_cancel_manual_refund,
            commands::orders::order_update_customer_info,
            commands::orders::order_convert_pickup_to_delivery,
            commands::orders::order_update_items,
            commands::orders::orders_preview_edit_settlement,
            commands::orders::orders_refresh_from_server,
            commands::orders::orders_report_edit_refusal,
            commands::orders::orders_apply_edit_settlement,
            commands::orders::orders_apply_table_session_snapshot,
            commands::orders::orders_get_table_session_snapshot,
            commands::lan_transport::lan_transport_start,
            commands::lan_transport::lan_transport_stop,
            commands::lan_transport::lan_transport_status,
            commands::lan_transport::lan_transport_pair,
            commands::lan_transport::lan_transport_revoke,
            commands::orders::order_update_financials,
            commands::orders::order_approve,
            commands::orders::order_decline,
            commands::orders::order_assign_driver,
            dispatch_ready::dispatch_ready_state,
            dispatch_ready::dispatch_mark_ready,
            commands::orders::order_change_driver,
            commands::orders::order_cancel_with_approval,
            commands::orders::order_reset_to_active,
            commands::orders::order_delete,
            commands::orders::order_save_from_remote,
            commands::orders::order_fetch_items_from_supabase,
            commands::orders::order_notify_platform_ready,
            commands::orders::order_update_preparation,
            commands::orders::order_update_type,
            commands::orders::order_save_for_retry,
            commands::orders::order_get_retry_queue,
            commands::orders::order_process_retry_queue,
            commands::orders::orders_clear_all,
            commands::orders::orders_get_conflicts,
            commands::orders::orders_resolve_conflict,
            commands::orders::orders_force_sync_retry,
            commands::orders::orders_get_retry_info,
            commands::retail_stock::orders_get_unsynced_retail_quantities,
            // Sync
            commands::sync::sync_get_status,
            commands::sync::sync_get_network_status,
            commands::sync::sync_get_inter_terminal_status,
            commands::sync::sync_force,
            commands::sync::sync_validate_pending_orders,
            commands::sync::sync_remove_invalid_orders,
            commands::sync::sync_clear_all,
            commands::sync::sync_clear_failed,
            commands::sync::sync_clear_old_orders,
            commands::sync::sync_get_financial_stats,
            commands::sync::sync_get_failed_financial_items,
            commands::sync::sync_get_financial_queue_items,
            commands::sync::sync_retry_financial_item,
            commands::sync::sync_retry_all_failed_financial,
            commands::sync::sync_get_unsynced_financial_summary,
            commands::sync::sync_validate_financial_integrity,
            commands::sync::sync_requeue_orphaned_financial,
            commands::sync::sync_clear_all_orders,
            commands::sync::sync_cleanup_deleted_orders,
            commands::sync::sync_rediscover_parent,
            commands::sync::sync_fetch_suppliers,
            commands::sync::sync_fetch_analytics,
            commands::sync::sync_fetch_orders,
            commands::sync::sync_fetch_rooms,
            commands::sync::sync_update_room_status,
            commands::sync::sync_fetch_drive_thru,
            commands::sync::sync_update_drive_thru_order_status,
            commands::sync::rooms_get_availability,
            commands::sync::appointments_get_today_metrics,
            // Parity sync queue (offline queue for parity unification)
            commands::sync_queue::sync_queue_enqueue,
            commands::sync_queue::sync_queue_enqueue_table_batch,
            commands::sync_queue::sync_queue_dequeue,
            commands::sync_queue::sync_queue_peek,
            commands::sync_queue::sync_queue_clear,
            commands::sync_queue::sync_queue_length,
            commands::sync_queue::sync_queue_status,
            commands::sync_queue::sync_queue_list_items,
            commands::sync_queue::order_sync_notices,
            commands::sync_queue::order_notice_editing,
            commands::sync_queue::order_notice_employee_attempt,
            commands::sync_queue::sync_queue_retry_item,
            commands::sync_queue::sync_queue_make_due,
            commands::sync_queue::sync_queue_items_by_id,
            commands::sync_queue::sync_queue_retry_module,
            commands::sync_queue::sync_queue_list_conflicts,
            commands::sync_queue::sync_queue_process,
            // Offline mutation queue producers
            commands::offline_mutations::offline_inventory_adjust,
            commands::offline_mutations::offline_coupon_upsert,
            commands::offline_mutations::offline_coupon_set_active,
            commands::offline_mutations::offline_reservation_create,
            commands::offline_mutations::offline_reservation_update,
            commands::offline_mutations::offline_appointment_create,
            commands::offline_mutations::offline_appointment_update_status,
            commands::offline_mutations::offline_staff_shift_create,
            commands::offline_mutations::offline_staff_shift_update,
            commands::offline_mutations::offline_staff_shift_delete,
            commands::offline_mutations::offline_drive_thru_update_status,
            commands::offline_mutations::offline_room_update_status,
            commands::offline_mutations::offline_room_checkin,
            commands::offline_mutations::offline_po_receipt,
            commands::offline_mutations::offline_supplier_import_commit,
            commands::offline_mutations::offline_housekeeping_update_status,
            commands::offline_mutations::offline_housekeeping_assign_staff,
            commands::offline_mutations::offline_product_update_quantity,
            commands::offline_mutations::inventory_snapshot_overlays,
            // Menu
            commands::menu::menu_get_categories,
            commands::menu::menu_get_subcategories,
            commands::menu::menu_get_ingredients,
            commands::menu::menu_get_subcategory_ingredients,
            commands::menu::menu_get_combos,
            commands::menu::menu_sync,
            commands::menu::menu_update_category,
            commands::menu::menu_update_subcategory,
            commands::menu::menu_update_ingredient,
            commands::menu::menu_update_combo,
            commands::menu::menu_trigger_check_for_updates,
            // Shifts
            commands::shifts::shift_open,
            commands::shifts::shift_confirm_legacy_currency,
            commands::shifts::shift_financial_opening_begin,
            commands::shifts::shift_financial_opening_authorize,
            commands::shifts::shift_financial_opening_status,
            commands::shifts::shift_financial_opening_clear_authorization,
            commands::shifts::shift_financial_closing_authorize,
            commands::shifts::shift_financial_closing_list_pending,
            commands::shifts::shift_financial_closing_status,
            commands::shifts::shift_financial_closing_retry,
            commands::shifts::shift_close,
            commands::shifts::shift_get_active,
            commands::shifts::shift_get_active_for_branch,
            commands::shifts::shift_record_satellite_handover,
            satellite_handover::shift_satellite_handover_recovery,
            commands::shifts::shift_get_by_id,
            commands::shifts::shift_can_lend_authority,
            commands::shifts::shift_get_sync_state,
            commands::shifts::shift_get_active_by_terminal,
            commands::shifts::shift_get_active_by_terminal_loose,
            commands::shifts::shift_get_active_cashier_by_terminal,
            commands::shifts::shift_get_check_in_eligibility,
            commands::shifts::shift_get_active_cashier_by_terminal_loose,
            commands::shifts::shift_get_summary,
            commands::shifts::shift_record_expense,
            commands::shifts::shift_delete_expense,
            commands::shifts::shift_get_expenses,
            commands::shifts::shift_record_staff_payment,
            commands::shifts::shift_update_staff_payment,
            commands::shifts::shift_delete_staff_payment,
            commands::shifts::shift_get_staff_payments,
            commands::shifts::shift_get_staff_payments_by_staff,
            commands::shifts::shift_get_staff_payment_total_for_date,
            commands::shifts::shift_get_scheduled_shifts,
            commands::shifts::shift_get_today_scheduled_shifts,
            commands::shifts::shift_backfill_driver_earnings,
            commands::shifts::shift_print_checkout,
            // Gift cards (atomic_v1 order redemption; card number stays in memory)
            commands::gift_cards::gift_card_redeem_for_order,
            commands::gift_cards::gift_card_reconcile_order,
            // Settled gift card fiscal receipt (readiness, finalize, reconcile)
            commands::gift_card_fiscal::gift_card_fiscal_readiness,
            commands::gift_card_fiscal::gift_card_fiscal_finalize,
            commands::gift_card_fiscal::gift_card_fiscal_reconcile,
            // Funded gift cards (gift_funding_v1): stored value, never an order or fiscal receipt
            commands::gift_card_funding::gift_funding_prepare,
            commands::gift_card_funding::gift_funding_begin_collection,
            commands::gift_card_funding::gift_funding_complete,
            commands::gift_card_funding::gift_funding_cancel,
            commands::gift_card_funding::gift_funding_recover,
            commands::gift_card_funding::gift_funding_authorize_manager,
            commands::gift_card_funding::gift_funding_grant,
            commands::gift_card_funding::gift_funding_status,
            commands::gift_card_funding::gift_funding_refresh_drawer,
            commands::gift_card_funding::gift_funding_close_blocker,
            commands::gift_card_funding::gift_funding_availability,
            commands::gift_card_returns::gift_return_authorize,
            commands::gift_card_returns::gift_return_begin,
            commands::gift_card_returns::gift_return_recover,
            commands::gift_card_returns::gift_return_status,
            // Payments
            commands::payments::payment_record,
            commands::payments::payment_register_card_reminders,
            commands::payments::payment_void,
            commands::payments::payment_resolve_set_aside,
            commands::payments::payment_list_unsaved,
            commands::payments::payment_save_unsaved,
            commands::payments::payment_resolve_unsaved,
            commands::payments::payment_update_payment_status,
            commands::payments::payment_update_payment_method,
            commands::payments::payment_get_order_payments,
            commands::payments::payment_get_settlement_snapshot,
            commands::payments::payment_get_receipt_preview,
            commands::payments::payment_get_paid_items,
            commands::payments::payment_print_split_receipt,
            // Refunds / Adjustments
            commands::payments::refund_payment,
            commands::payments::refund_void_payment,
            commands::payments::refund_list_order_adjustments,
            commands::payments::refund_get_payment_balance,
            platform_cash_notice::order_driver_cash_for_notice,
            // Z-Reports
            commands::zreports::zreport_generate,
            commands::zreports::zreport_get,
            commands::zreports::zreport_list,
            commands::zreports::zreport_print,
            commands::zreports::repair_reporting_projection_apply,
            commands::zreports::repair_reporting_projection_invalidate,
            // Print
            commands::print::payment_print_receipt,
            commands::print::kitchen_print_ticket,
            commands::print::print_list_jobs,
            commands::print::print_get_receipt_file,
            commands::print::print_reprint_job,
            commands::print::receipt_sample_preview,
            commands::print::label_print,
            commands::print::label_print_batch,
            // Geolocation
            // Legacy printer manager channels
            commands::print::printer_scan_network,
            commands::print::printer_scan_bluetooth,
            commands::print::printer_discover,
            commands::print::printer_add,
            commands::print::printer_update,
            commands::print::printer_remove,
            commands::print::printer_get_all,
            commands::print::printer_get,
            commands::print::printer_get_status,
            commands::print::printer_get_all_statuses,
            commands::print::printer_submit_job,
            commands::print::printer_cancel_job,
            commands::print::printer_cancel_all_jobs,
            commands::print::printer_pause_queue,
            commands::print::printer_retry_job,
            commands::print::printer_resume_queue,
            commands::print::printer_test,
            commands::print::printer_test_draft,
            commands::print::printer_test_greek_direct,
            commands::print::printer_get_auto_config,
            commands::print::printer_recommend_profile,
            commands::print::printer_diagnostics,
            commands::print::printer_bluetooth_status,
            commands::print::printer_open_cash_drawer,
            // Printer profiles
            commands::print::printer_list_system_printers,
            commands::print::printer_create_profile,
            commands::print::printer_update_profile,
            commands::print::printer_delete_profile,
            commands::print::printer_list_profiles,
            commands::print::printer_get_profile,
            commands::print::printer_set_default_profile,
            commands::print::printer_get_default_profile,
            // ECR
            commands::ecr::ecr_discover_devices,
            commands::ecr::ecr_get_devices,
            commands::ecr::ecr_get_device,
            commands::ecr::ecr_add_device,
            commands::ecr::ecr_update_device,
            commands::ecr::ecr_remove_device,
            commands::ecr::ecr_get_default_terminal,
            commands::ecr::ecr_get_device_admission,
            commands::ecr::ecr_connect_device,
            commands::ecr::ecr_disconnect_device,
            commands::ecr::ecr_get_device_status,
            commands::ecr::ecr_get_all_statuses,
            commands::ecr::ecr_process_payment,
            commands::ecr::ecr_checkout_direct_sale,
            commands::ecr::ecr_process_refund,
            commands::ecr::ecr_void_transaction,
            commands::ecr::ecr_cancel_transaction,
            commands::ecr::ecr_settlement,
            commands::ecr::ecr_get_recent_transactions,
            commands::ecr::ecr_query_transactions,
            commands::ecr::ecr_get_transaction_stats,
            commands::ecr::ecr_get_transaction_for_order,
            commands::ecr::ecr_test_connection,
            commands::ecr::ecr_test_print,
            commands::ecr::ecr_fiscal_print,
            // Caller ID / VoIP
            commands::callerid::callerid_start,
            commands::callerid::callerid_stop,
            commands::callerid::callerid_get_status,
            commands::callerid::callerid_recent_calls,
            commands::callerid::callerid_record_call_action,
            commands::callerid::callerid_save_config,
            commands::callerid::callerid_get_config,
            commands::callerid::callerid_test_connection,
            commands::callerid_firewall::callerid_firewall_status,
            commands::callerid_firewall::callerid_firewall_enable,
            commands::callerid_firewall::callerid_firewall_remove,
            // Cap Driver setup assistance (status + official installer launch)
            commands::cap_setup::ecr_cap_setup,
            commands::cap_discovery::ecr_cap_discover,
            // Invoice capture â€” connected scanner (WIA)
            commands::capture_scanner::capture_scanner_list,
            commands::capture_scanner::capture_scanner_test,
            commands::capture_scanner::capture_scanner_acquire,
            // Cash drawer
            commands::hardware::drawer_open,
            // Serial ports
            commands::hardware::serial_list_ports,
            commands::hardware::serial_open,
            commands::hardware::serial_close,
            commands::hardware::serial_read,
            commands::hardware::serial_write,
            // Scale
            commands::hardware::scale_connect,
            commands::hardware::scale_disconnect,
            commands::hardware::scale_read_weight,
            commands::hardware::scale_tare,
            commands::hardware::scale_get_status,
            // Customer display
            commands::hardware::display_connect,
            commands::hardware::display_disconnect,
            commands::hardware::display_show_line,
            commands::hardware::display_show_item,
            commands::hardware::display_show_total,
            commands::hardware::display_clear,
            commands::hardware::display_get_status,
            // Serial barcode scanner
            commands::hardware::scanner_serial_start,
            commands::hardware::scanner_serial_stop,
            commands::hardware::scanner_serial_status,
            // Loyalty card reader
            commands::hardware::loyalty_reader_start,
            commands::hardware::loyalty_reader_stop,
            commands::hardware::loyalty_process_card,
            commands::hardware::loyalty_reader_status,
            // Loyalty module
            commands::loyalty::loyalty_get_settings,
            commands::loyalty::loyalty_sync_settings,
            commands::loyalty::loyalty_sync_customers,
            commands::loyalty::loyalty_get_customers,
            commands::loyalty::loyalty_get_customer_balance,
            commands::loyalty::loyalty_lookup_by_phone,
            commands::loyalty::loyalty_lookup_by_card,
            commands::loyalty::loyalty_earn_points,
            commands::loyalty::loyalty_redeem_points,
            commands::loyalty::loyalty_release_redemption,
            commands::loyalty::loyalty_get_transactions,
            // Hardware manager
            commands::hardware::hardware_get_status,
            commands::hardware::hardware_reconnect,
            // Dashboard metrics
            commands::analytics::inventory_get_stock_metrics,
            commands::analytics::products_get_catalog_count,
            // Customers
            commands::customers::customer_invalidate_cache,
            commands::customers::customer_get_cache_stats,
            commands::customers::customer_clear_cache,
            commands::customers::customer_lookup_by_phone,
            commands::customers::customer_lookup_by_id,
            commands::customers::customer_search,
            commands::customers::customer_create,
            commands::customers::customer_update,
            commands::customers::customer_update_ban_status,
            commands::customers::customer_add_address,
            commands::customers::customer_update_address,
            commands::customers::customer_delete_address,
            commands::customers::customer_resolve_conflict,
            commands::customers::customer_get_conflicts,
            // Drivers
            commands::analytics::driver_record_earning,
            commands::analytics::driver_get_earnings,
            commands::analytics::driver_get_shift_summary,
            commands::analytics::driver_get_active,
            // Delivery zones
            commands::analytics::delivery_zone_track_validation,
            commands::analytics::delivery_zone_get_analytics,
            commands::analytics::delivery_zone_request_override,
            commands::address_offline::delivery_zone_cache_refresh,
            commands::address_offline::delivery_zone_validate_local,
            commands::address_offline::address_search_local,
            commands::address_offline::address_upsert_local_candidate,
            // Reports
            commands::analytics::report_get_today_statistics,
            commands::analytics::report_get_sales_trend,
            commands::analytics::report_get_top_items,
            commands::analytics::report_get_weekly_top_items,
            commands::analytics::report_get_hourly_sales,
            commands::analytics::report_get_payment_method_breakdown,
            commands::analytics::report_get_order_type_breakdown,
            commands::analytics::report_generate_z_report,
            commands::analytics::report_get_end_of_day_status,
            commands::analytics::report_get_daily_staff_performance,
            commands::analytics::report_print_z_report,
            commands::analytics::report_submit_z_report,
            commands::analytics::report_resolve_payment_blocker,
            // Modules
            commands::modules::modules_fetch_from_admin,
            commands::modules::modules_get_cached,
            commands::modules::modules_save_cache,
            commands::branch_data::product_catalog_snapshot_read,
            commands::branch_data::product_catalog_snapshot_save,
            commands::branch_data::branch_data_get_bundle_status,
            commands::branch_data::branch_data_get_catalog_offers,
            commands::branch_data::branch_data_get_delivery_zones,
            commands::branch_data::branch_data_get_staff_schedule,
            commands::branch_data::branch_data_get_tables,
            commands::branch_data::branch_data_update_table_status,
            commands::branch_data::branch_data_validate_coupon,
            // Utility compatibility
            commands::system_ui::clipboard_read_text,
            commands::system_ui::clipboard_write_text,
            commands::system_ui::show_notification,
            // Window
            commands::system_ui::window_start_drag,
            commands::system_ui::window_get_position,
            commands::system_ui::window_set_position,
            commands::system_ui::window_get_state,
            commands::system_ui::window_minimize,
            commands::system_ui::window_maximize,
            commands::system_ui::window_close,
            commands::system_ui::window_toggle_fullscreen,
            commands::system_ui::window_reload,
            commands::system_ui::window_force_reload,
            commands::system_ui::window_toggle_devtools,
            commands::system_ui::window_zoom_in,
            commands::system_ui::window_zoom_out,
            commands::system_ui::window_zoom_reset,
            commands::system_ui::display_list_monitors,
            commands::system_ui::display_open_window,
            commands::system_ui::display_close_window,
            commands::system_ui::kds_display_publish,
            commands::system_ui::customer_display_publish,
            commands::system_ui::customer_display_snapshot,
            commands::system_ui::kds_display_snapshot,
            commands::system_ui::kds_display_intent,
            // efood Partner (Live Orders) hosted in the POS window
            commands::efood_partner::efood_partner_ensure,
            commands::efood_partner::efood_partner_show,
            commands::efood_partner::efood_partner_park,
            commands::efood_partner::efood_partner_close,
            commands::efood_partner::efood_partner_status,
            commands::efood_partner::efood_partner_navigate,
            commands::efood_partner::efood_partner_set_muted,
            // Database
            commands::diagnostics::database_health_check,
            commands::diagnostics::database_get_stats,
            commands::diagnostics::database_reset,
            commands::diagnostics::database_clear_operational_data,
            commands::diagnostics::diagnostic_check_delivered_orders,
            commands::diagnostics::diagnostic_fix_missing_driver_ids,
            // Diagnostics
            commands::diagnostics::diagnostics_get_about,
            commands::diagnostics::diagnostics_get_system_health,
            commands::diagnostics::diagnostics_export,
            commands::diagnostics::diagnostics_open_export_dir,
            commands::diagnostics::diagnostics_send_remote_incident,
            commands::diagnostics::diagnostics_list_reports,
            commands::diagnostics::recovery_z_gate_set_aside,
            // Recovery
            commands::recovery::recovery_list_points,
            commands::recovery::recovery_create_snapshot,
            commands::recovery::recovery_create_pre_action_snapshot,
            commands::recovery::recovery_record_action_log,
            commands::recovery::recovery_list_action_log,
            commands::recovery::recovery_export_current,
            commands::recovery::recovery_export_point,
            commands::recovery::recovery_restore_point,
            commands::recovery::recovery_open_dir,
            commands::recovery::recovery_execute_action,
            // Updates
            commands::updates::update_get_state,
            commands::updates::update_check,
            commands::updates::update_download,
            commands::updates::update_cancel_download,
            commands::updates::update_install,
            commands::updates::update_schedule_install,
            commands::updates::update_set_channel,
            // API proxy
            commands::api_bridge::api_fetch_from_admin,
            commands::api_bridge::customer_messaging_request,
            commands::api_bridge::api_list_cached_paths,
            commands::api_bridge::sync_test_parent_connection,
            commands::api_bridge::admin_sync_terminal_config,
            // Renderer-safe Repairs IPC. The raw JSON transport remains an
            // internal implementation detail and is deliberately not invoked.
            commands::repairs::repairs_list,
            // #141: the staff member on shift becomes the desktop repair actor.
            commands::repairs::repairs_publish_shift_actor,
            commands::repairs::repairs_ensure_right,
            commands::repairs::repairs_workspace,
            commands::repairs::repairs_settings,
            commands::repairs::repairs_money_request,
            commands::repairs::repairs_search_customers,
            commands::repairs::repairs_customer_devices,
            commands::repairs::repairs_create_customer_device,
            commands::repairs::repairs_execute_command,
            commands::repairs::repairs_stage_attachment,
            commands::repairs::repairs_list_attachments,
            commands::repairs::repairs_open_attachment,
            commands::repairs::repairs_list_conflicts,
            commands::repairs::repairs_resolve_conflict,
            commands::repairs::repairs_print_projection,
            commands::repairs::repairs_enqueue_print,
            // Invoice capture
            capture::watcher::capture_attach_rendered_pages,
            commands::capture_documents::capture_list_documents,
            commands::capture_documents::capture_get_document,
            commands::capture_documents::capture_history,
            commands::capture_documents::capture_page_preview,
            commands::capture_documents::capture_test_preview,
            commands::capture_documents::capture_read_original,
            commands::capture_documents::capture_start_document,
            commands::capture_documents::capture_advance,
            commands::capture_documents::capture_save_draft,
            commands::capture_documents::capture_confirm_commit,
            commands::capture_documents::capture_remove_page,
            commands::capture_documents::capture_reorder_pages,
            ];
            handler(invoke)
        })
        .build(context)
        .expect("error while building The Small POS")
        .run(|app, event| {
            use tauri::Manager;
            if let tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::Destroyed, .. } = &event {
                support::critical_op::clear_payment_signals(Some(label));
                order_notice_auto::clear_window(label);
                if label == "main" { support::session::withdraw_banner(); }
            }
            if let tauri::RunEvent::ExitRequested { .. } = event {
                support::critical_op::clear_payment_signals(None);
                support::session::withdraw_banner();
                // Signal all background tasks to stop gracefully
                if let Some(token) = app.try_state::<tokio_util::sync::CancellationToken>() {
                    info!("Exit requested â€” cancelling background tasks");
                    token.cancel();
                }
                if let Err(error) = repair_attachment_cache::purge_all() {
                    warn!(error = %error, "Failed to purge repair attachment cache on exit");
                }
            }
        });
}

#[cfg(test)]
mod admission_tests;

#[cfg(test)]
mod release_webview_tests {
    #[test]
    fn onboarding_preview_requires_both_debug_feature_and_isolated_config() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../onboarding-preview.json")).unwrap();
        let preview = config["identifier"].as_str().unwrap();
        let production = "com.thesmall.pos";
        assert!(super::preview_configuration_matches(preview, true, true));
        assert!(!super::preview_configuration_matches(preview, true, false));
        assert!(!super::preview_configuration_matches(preview, false, true));
        assert!(!super::preview_configuration_matches(
            production, true, true
        ));
        assert!(super::preview_configuration_matches(
            production, false, false
        ));
        assert!(super::preview_configuration_matches(
            "com.thesmall.pos.sim",
            false,
            true
        ));
    }

    #[test]
    #[serial_test::serial]
    fn release_environment_is_sanitized_and_dev_environment_is_untouched() {
        const KEY: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(value) = &self.0 {
                    std::env::set_var(KEY, value);
                } else {
                    std::env::remove_var(KEY);
                }
            }
        }
        let _restore = Restore(std::env::var_os(KEY));
        let input = "--remote-debugging-port=9222 --disable-gpu";
        std::env::set_var(KEY, input);
        super::strip_webview_environment_for_profile(false);
        assert_eq!(std::env::var(KEY).unwrap(), input);
        super::strip_webview_environment_for_profile(true);
        assert_eq!(std::env::var(KEY).unwrap(), "--disable-gpu");
    }
    #[test]
    fn release_window_configuration_cannot_open_a_debug_port() {
        let mut windows = vec![tauri::utils::config::WindowConfig::default()];
        let input = "--disable-gpu --REMOTE-DEBUGGING-PORT 9222 --lang=el";
        windows[0].additional_browser_args = Some(input.into());
        super::strip_webview_windows(&mut windows, false);
        assert_eq!(windows[0].additional_browser_args.as_deref(), Some(input));
        super::strip_webview_windows(&mut windows, true);
        assert_eq!(
            windows[0].additional_browser_args.as_deref(),
            Some("--disable-gpu --lang=el")
        );
    }
    #[test]
    fn release_strips_debug_switches_but_dev_keeps_the_agent_door() {
        for input in [
            "--remote-debugging-port=9222",
            "--remote-debugging-port = \"9222\" --lang=el",
            "--\"remote-debugging-port\"=9222 --lang=el",
            "--remote-debugging-pipe=true --auto-open-devtools-for-tabs false --disable-gpu",
            "--REMOTE-debugging-PORT 9222 --disable-gpu",
            "\"--remote-debugging-pipe\" --disable-gpu",
            "--auto-open-devtools-for-tabs=true --disable-gpu",
            "--disable-gpu \"--remote-debugging-port=9222\" --lang=el",
            "--remote-debugging-port \"9222\" --remote-debugging-pipe --auto-open-devtools-for-tabs",
        ] {
            let clean = super::webview_arguments_for_profile(input, true);
            assert!(!clean.to_ascii_lowercase().contains("--remote-debugging"), "{clean}");
            assert!(!clean.contains("--auto-open-devtools"), "{clean}");
            assert!(!clean.contains("9222"), "{clean}");
            assert_eq!(super::webview_arguments_for_profile(input, false), input);
        }
        let safe = "--disable-gpu --lang=el --user-agent=\"Store Till\"";
        assert_eq!(super::webview_arguments_for_profile(safe, true), safe);
        assert_eq!(
            super::webview_arguments_for_profile(
                "--disable-gpu --remote-debugging-port=9222 --lang=el",
                true
            ),
            "--disable-gpu --lang=el"
        );
    }
}
