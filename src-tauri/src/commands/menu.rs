use chrono::Utc;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager};
use tracing::{debug, info, warn};

use super::offline_mutations::{patch_menu_flag, patch_menu_flag_in_connection};
use crate::database_lock::run_blocking_command;
use crate::{
    db, handle_invalid_terminal_credentials, hydrate_terminal_credentials_from_local_settings,
    is_terminal_auth_failure, mask_terminal_id, maybe_lazy_warm_menu_cache, menu,
    read_local_setting, storage, sync_queue, value_str,
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MenuSubcategoryPayload {
    #[serde(alias = "subcategory_id", alias = "id")]
    subcategory_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MenuCategoryUpdatePayload {
    #[serde(alias = "categoryId", alias = "category_id")]
    id: String,
    #[serde(alias = "isActive", alias = "is_active")]
    is_active: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MenuSubcategoryUpdatePayload {
    #[serde(alias = "subcategoryId", alias = "subcategory_id")]
    id: String,
    #[serde(alias = "isAvailable", alias = "is_available")]
    is_available: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MenuIngredientUpdatePayload {
    #[serde(alias = "ingredientId", alias = "ingredient_id")]
    id: String,
    #[serde(alias = "isAvailable", alias = "is_available")]
    is_available: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MenuComboUpdatePayload {
    #[serde(alias = "comboId", alias = "combo_id")]
    id: String,
    #[serde(alias = "isActive", alias = "is_active")]
    is_active: bool,
}

const MENU_VERSION_MONITOR_MIN_INTERVAL_SECS: u64 = 10;
/// Upper bound on an admin `Retry-After` the monitor honours, so a bad header
/// cannot stall menu updates for long.
const MENU_MONITOR_MAX_RETRY_AFTER_SECS: u64 = 300;
const MENU_MONITOR_WARN_THROTTLE_SECS: u64 = 300;
const MENU_MONITOR_OFFLINE_LOG_THROTTLE_SECS: u64 = 120;
static MENU_PAYLOAD_WARN_STATE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static MENU_OFFLINE_INFO_STATE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn should_emit_menu_payload_warn() -> bool {
    let now = Instant::now();
    let guard = MENU_PAYLOAD_WARN_STATE
        .get_or_init(|| Mutex::new(None))
        .lock();
    let Ok(mut last_warned_at) = guard else {
        return true;
    };

    match *last_warned_at {
        Some(previous) if previous.elapsed().as_secs() < MENU_MONITOR_WARN_THROTTLE_SECS => false,
        _ => {
            *last_warned_at = Some(now);
            true
        }
    }
}

fn should_emit_menu_offline_info() -> bool {
    let now = Instant::now();
    let guard = MENU_OFFLINE_INFO_STATE
        .get_or_init(|| Mutex::new(None))
        .lock();
    let Ok(mut last_info_at) = guard else {
        return true;
    };

    match *last_info_at {
        Some(previous) if previous.elapsed().as_secs() < MENU_MONITOR_OFFLINE_LOG_THROTTLE_SECS => {
            false
        }
        _ => {
            *last_info_at = Some(now);
            true
        }
    }
}

fn is_menu_payload_shape_error(error: &str) -> bool {
    error.contains("Menu sync response missing menu payload")
        || error.contains(menu::MENU_PAYLOAD_INCOMPLETE)
}

/// The wait before the monitor's next check: its cadence, or the admin's
/// `Retry-After` after a failed sync when that is longer (capped).
fn menu_monitor_wait(cadence: Duration, retry_after_secs: Option<i64>) -> Duration {
    let retry_after = retry_after_secs
        .and_then(|secs| u64::try_from(secs).ok())
        .map(|secs| Duration::from_secs(secs.min(MENU_MONITOR_MAX_RETRY_AFTER_SECS)))
        .unwrap_or_default();
    cadence.max(retry_after)
}

fn is_menu_connectivity_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("cannot reach admin dashboard")
        || lower.contains("network error")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("failed to lookup address")
        || lower.contains("dns")
}

fn menu_sync_snapshot(result: &serde_json::Value) -> (bool, String, serde_json::Value, String) {
    let updated = result
        .get("updated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let version = result
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let counts = result.get("counts").cloned().unwrap_or_else(|| {
        serde_json::json!({
            "categories": 0,
            "subcategories": 0,
            "ingredients": 0,
            "combos": 0
        })
    });
    let timestamp = result
        .get("timestamp")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let timestamp = if timestamp.is_empty() {
        Utc::now().to_rfc3339()
    } else {
        timestamp
    };

    (updated, version, counts, timestamp)
}

fn emit_menu_sync_event(
    _app: &tauri::AppHandle,
    source: &str,
    updated: bool,
    version: &str,
    counts: &serde_json::Value,
    timestamp: &str,
) {
    let _ = crate::main_thread::emit(
        "menu_sync",
        serde_json::json!({
            "source": source,
            "updated": updated,
            "version": version,
            "counts": counts,
            "timestamp": timestamp,
        }),
    );
}

fn emit_menu_version_checked_event(
    _app: &tauri::AppHandle,
    source: &str,
    success: bool,
    updated: bool,
    version: Option<&str>,
    counts: Option<&serde_json::Value>,
    error: Option<&str>,
) {
    let payload = serde_json::json!({
        "source": source,
        "success": success,
        "updated": updated,
        "version": version,
        "counts": counts,
        "error": error,
        "checkedAt": Utc::now().to_rfc3339(),
    });
    let _ = crate::main_thread::emit("menu_version_checked", payload);
}

fn merge_menu_payload_args(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> serde_json::Value {
    match (arg0, arg1) {
        (Some(serde_json::Value::String(id)), Some(serde_json::Value::Object(mut extra))) => {
            extra.insert("id".to_string(), serde_json::Value::String(id));
            serde_json::Value::Object(extra)
        }
        (Some(serde_json::Value::Object(mut base)), Some(serde_json::Value::Object(extra))) => {
            for (k, v) in extra {
                base.insert(k, v);
            }
            serde_json::Value::Object(base)
        }
        (Some(v), _) => v,
        (None, Some(v)) => v,
        _ => serde_json::json!({}),
    }
}

fn parse_menu_subcategory_payload(arg0: Option<serde_json::Value>) -> Result<String, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(subcategory_id)) => serde_json::json!({
            "subcategoryId": subcategory_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };

    let mut parsed: MenuSubcategoryPayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid subcategory payload: {e}"))?;
    parsed.subcategory_id = parsed.subcategory_id.trim().to_string();
    if parsed.subcategory_id.is_empty() {
        return Err("Missing subcategoryId".into());
    }
    Ok(parsed.subcategory_id)
}

fn parse_menu_category_update_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<MenuCategoryUpdatePayload, String> {
    let payload = merge_menu_payload_args(arg0, arg1);
    let mut parsed: MenuCategoryUpdatePayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid category update payload: {e}"))?;
    parsed.id = parsed.id.trim().to_string();
    if parsed.id.is_empty() {
        return Err("Missing category id".into());
    }
    Ok(parsed)
}

fn parse_menu_subcategory_update_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<MenuSubcategoryUpdatePayload, String> {
    let payload = merge_menu_payload_args(arg0, arg1);
    let mut parsed: MenuSubcategoryUpdatePayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid subcategory update payload: {e}"))?;
    parsed.id = parsed.id.trim().to_string();
    if parsed.id.is_empty() {
        return Err("Missing subcategory id".into());
    }
    Ok(parsed)
}

fn parse_menu_ingredient_update_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<MenuIngredientUpdatePayload, String> {
    let payload = merge_menu_payload_args(arg0, arg1);
    let mut parsed: MenuIngredientUpdatePayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid ingredient update payload: {e}"))?;
    parsed.id = parsed.id.trim().to_string();
    if parsed.id.is_empty() {
        return Err("Missing ingredient id".into());
    }
    Ok(parsed)
}

fn parse_menu_combo_update_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<MenuComboUpdatePayload, String> {
    let payload = merge_menu_payload_args(arg0, arg1);
    let mut parsed: MenuComboUpdatePayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid combo update payload: {e}"))?;
    parsed.id = parsed.id.trim().to_string();
    if parsed.id.is_empty() {
        return Err("Missing combo id".into());
    }
    Ok(parsed)
}

fn should_run_menu_sync_for_digest(last_token: Option<&str>, digest_token: &str) -> bool {
    match last_token {
        Some(previous) => previous != digest_token,
        None => true,
    }
}

fn handle_menu_monitor_sync_error(
    app: &tauri::AppHandle,
    db: &db::DbState,
    sync_state: &crate::sync::SyncState,
    failure: menu::MenuSyncFailure,
    source: &str,
    revision: u64,
) {
    let menu_unavailable = failure.is_menu_unavailable();
    let error = failure.message;
    let mut success = false;
    let mut event_error: Option<&str> = Some(error.as_str());

    if is_terminal_auth_failure(&error) {
        handle_invalid_terminal_credentials(db, sync_state, app, source, &error, revision);
    } else if menu_unavailable || is_menu_payload_shape_error(&error) {
        // POS audit S-D-05: the admin could not send the whole menu. The
        // cached menu stays, the digest token is not stored, and the next
        // tick retries.
        if should_emit_menu_payload_warn() {
            warn!(
                error = %error,
                throttle_secs = MENU_MONITOR_WARN_THROTTLE_SECS,
                "Menu version monitor sync payload missing expected sections; keeping cached menu"
            );
        } else {
            debug!(
                error = %error,
                "Menu version monitor payload warning suppressed by throttle"
            );
        }
    } else if is_menu_connectivity_error(&error) {
        if should_emit_menu_offline_info() {
            info!(
                error = %error,
                throttle_secs = MENU_MONITOR_OFFLINE_LOG_THROTTLE_SECS,
                "Menu version monitor offline; continuing with cached menu"
            );
        } else {
            debug!(
                error = %error,
                "Menu version monitor offline log suppressed by throttle"
            );
        }
        success = true;
        event_error = None;
    } else {
        warn!(error = %error, "Menu version monitor sync iteration failed");
    }

    emit_menu_version_checked_event(app, source, success, false, None, None, event_error);
}

pub fn start_menu_version_monitor(
    app: &'static tauri::AppHandle,
    db: Arc<db::DbState>,
    sync_state: Arc<crate::sync::SyncState>,
    interval_secs: u64,
    cancel: tokio_util::sync::CancellationToken,
) {
    let cadence = Duration::from_secs(interval_secs.max(MENU_VERSION_MONITOR_MIN_INTERVAL_SECS));

    tauri::async_runtime::spawn(async move {
        let mut last_digest_token: Option<String> = None;
        info!(
            interval_secs = cadence.as_secs(),
            "Starting menu version monitor"
        );

        loop {
            // The admin's Retry-After from this tick's failed sync, if any.
            let mut retry_after_secs: Option<i64> = None;
            if storage::is_configured() {
                if sync_state.is_remote_auth_paused() {
                    tokio::select! {
                        _ = tokio::time::sleep(cadence) => {}
                        _ = cancel.cancelled() => {
                            info!("Menu version monitor cancelled");
                            break;
                        }
                    }
                    continue;
                }

                hydrate_terminal_credentials_from_local_settings(db.as_ref());

                match menu::fetch_menu_version_digest(db.as_ref()).await {
                    Ok(digest) => {
                        let should_sync = should_run_menu_sync_for_digest(
                            last_digest_token.as_deref(),
                            digest.token.as_str(),
                        );
                        let version_for_event = digest
                            .latest_updated_at
                            .as_deref()
                            .unwrap_or(digest.token.as_str());
                        if !should_sync {
                            emit_menu_version_checked_event(
                                &app,
                                "menu_version_monitor",
                                true,
                                false,
                                Some(version_for_event),
                                Some(&digest.counts),
                                None,
                            );
                        } else {
                            let revision = sync_state.remote_auth_revision();
                            match menu::sync_menu_detailed(db.as_ref()).await {
                                Ok(result) => {
                                    let (updated, version, counts, timestamp) =
                                        menu_sync_snapshot(&result);
                                    emit_menu_version_checked_event(
                                        &app,
                                        "menu_version_monitor",
                                        true,
                                        updated,
                                        Some(&version),
                                        Some(&counts),
                                        None,
                                    );

                                    if updated {
                                        emit_menu_sync_event(
                                            &app,
                                            "menu_version_monitor",
                                            true,
                                            &version,
                                            &counts,
                                            &timestamp,
                                        );
                                    }

                                    last_digest_token = Some(digest.token);
                                }
                                Err(error) => {
                                    retry_after_secs = error.retry_after_secs;
                                    handle_menu_monitor_sync_error(
                                        &app,
                                        db.as_ref(),
                                        sync_state.as_ref(),
                                        error,
                                        "menu_version_monitor",
                                        revision,
                                    );
                                }
                            }
                        }
                    }
                    Err(digest_error) => {
                        if !is_menu_connectivity_error(&digest_error) {
                            warn!(
                                error = %digest_error,
                                "Menu version digest check failed; falling back to direct menu sync"
                            );
                        }

                        let revision = sync_state.remote_auth_revision();
                        match menu::sync_menu_detailed(db.as_ref()).await {
                            Ok(result) => {
                                let (updated, version, counts, timestamp) =
                                    menu_sync_snapshot(&result);
                                emit_menu_version_checked_event(
                                    &app,
                                    "menu_version_monitor",
                                    true,
                                    updated,
                                    Some(&version),
                                    Some(&counts),
                                    None,
                                );

                                if updated {
                                    emit_menu_sync_event(
                                        &app,
                                        "menu_version_monitor",
                                        true,
                                        &version,
                                        &counts,
                                        &timestamp,
                                    );
                                }
                            }
                            Err(error) => {
                                retry_after_secs = error.retry_after_secs;
                                handle_menu_monitor_sync_error(
                                    &app,
                                    db.as_ref(),
                                    sync_state.as_ref(),
                                    error,
                                    "menu_version_monitor",
                                    revision,
                                );
                            }
                        }
                    }
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(menu_monitor_wait(cadence, retry_after_secs)) => {}
                _ = cancel.cancelled() => {
                    info!("Menu version monitor cancelled");
                    break;
                }
            }
        }
    });
}

#[tauri::command]
pub async fn menu_get_categories(
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Vec<serde_json::Value>, String> {
    let mut categories = menu::get_categories(&db);
    let source = if categories.is_empty() {
        maybe_lazy_warm_menu_cache(&db, &app, "menu_get_categories").await;
        categories = menu::get_categories(&db);
        if categories.is_empty() {
            "empty_after_warmup"
        } else {
            "lazy_sync"
        }
    } else {
        "cache"
    };
    info!(source = %source, count = categories.len(), "menu_get_categories");
    Ok(categories)
}

#[tauri::command]
pub async fn menu_get_subcategories(
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Vec<serde_json::Value>, String> {
    // Rows as this branch sells them: its overrides applied (POS audit K4).
    let mut subcategories = menu::get_effective_subcategories(&db);
    let source = if subcategories.is_empty() {
        maybe_lazy_warm_menu_cache(&db, &app, "menu_get_subcategories").await;
        subcategories = menu::get_effective_subcategories(&db);
        if subcategories.is_empty() {
            "empty_after_warmup"
        } else {
            "lazy_sync"
        }
    } else {
        "cache"
    };
    info!(
        source = %source,
        count = subcategories.len(),
        "menu_get_subcategories"
    );
    Ok(subcategories)
}

#[tauri::command]
pub async fn menu_get_ingredients(
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Vec<serde_json::Value>, String> {
    // Rows as this branch sells them: its overrides applied (POS audit K4).
    let mut ingredients = menu::get_effective_ingredients(&db);
    let source = if ingredients.is_empty() {
        maybe_lazy_warm_menu_cache(&db, &app, "menu_get_ingredients").await;
        ingredients = menu::get_effective_ingredients(&db);
        if ingredients.is_empty() {
            "empty_after_warmup"
        } else {
            "lazy_sync"
        }
    } else {
        "cache"
    };
    info!(source = %source, count = ingredients.len(), "menu_get_ingredients");
    Ok(ingredients)
}

#[tauri::command]
pub async fn menu_get_subcategory_ingredients(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let subcategory_id = parse_menu_subcategory_payload(arg0)?;
    let mut ingredients = menu::get_effective_ingredients(&db);
    if ingredients.is_empty() {
        maybe_lazy_warm_menu_cache(&db, &app, "menu_get_subcategory_ingredients").await;
        ingredients = menu::get_effective_ingredients(&db);
    }
    let mut filtered: Vec<serde_json::Value> = ingredients
        .into_iter()
        .filter(|item| {
            value_str(item, &["subcategory_id", "subcategoryId", "subcategory"])
                .map(|v| v == subcategory_id)
                .unwrap_or(false)
        })
        .collect();

    if filtered.is_empty() {
        let mut subcategories = menu::get_subcategories(&db);
        if subcategories.is_empty() {
            maybe_lazy_warm_menu_cache(&db, &app, "menu_get_subcategory_ingredients").await;
            subcategories = menu::get_subcategories(&db);
        }
        for entry in subcategories {
            let sid = value_str(&entry, &["id", "subcategory_id", "subcategoryId"]);
            if sid.as_deref() != Some(subcategory_id.as_str()) {
                continue;
            }
            if let Some(arr) = entry.get("ingredients").and_then(|v| v.as_array()) {
                filtered = menu::apply_ingredient_overrides(&db, arr.clone());
                break;
            }
        }
    }

    info!(
        subcategory_id = %subcategory_id,
        count = filtered.len(),
        "menu_get_subcategory_ingredients"
    );
    Ok(serde_json::json!(filtered))
}

#[tauri::command]
pub async fn menu_get_combos(
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Vec<serde_json::Value>, String> {
    let mut combos = menu::get_combos(&db);
    let source = if combos.is_empty() {
        maybe_lazy_warm_menu_cache(&db, &app, "menu_get_combos").await;
        combos = menu::get_combos(&db);
        if combos.is_empty() {
            "empty_after_warmup"
        } else {
            "lazy_sync"
        }
    } else {
        "cache"
    };
    info!(source = %source, count = combos.len(), "menu_get_combos");
    Ok(combos)
}

#[tauri::command]
pub async fn menu_sync(
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
    sync_state: tauri::State<'_, std::sync::Arc<crate::sync::SyncState>>,
) -> Result<serde_json::Value, String> {
    hydrate_terminal_credentials_from_local_settings(&db);

    let terminal_id = storage::get_credential("terminal_id")
        .or_else(|| read_local_setting(&db, "terminal", "terminal_id"))
        .unwrap_or_default();
    let masked_terminal_id = mask_terminal_id(&terminal_id);

    info!(
        terminal_id = %masked_terminal_id,
        "menu_sync command: starting deterministic backend sync"
    );

    let revision = sync_state.remote_auth_revision();
    match menu::sync_menu(&db).await {
        Ok(result) => {
            if sync_state.is_remote_auth_paused() {
                let state = Arc::clone(sync_state.inner());
                let resumed = run_blocking_command("menu_sync", move || {
                    let db = crate::main_thread::state::<db::DbState>();
                    let conn = db.conn.lock().map_err(|error| error.to_string())?;
                    let scope = crate::support::identity::local(&conn)?;
                    state.resume_paused_terminal(&conn, &scope.organization_id, revision)
                })
                .await;
                if resumed.is_err() {
                    warn!("Menu updated, waiting for the next heartbeat to resume sync");
                }
            }
            let (updated, version, counts, timestamp) = menu_sync_snapshot(&result);

            emit_menu_sync_event(
                &app,
                "menu_sync_command",
                updated,
                &version,
                &counts,
                &timestamp,
            );

            info!(
                terminal_id = %masked_terminal_id,
                updated = updated,
                version = %version,
                "menu_sync command: completed"
            );

            emit_menu_version_checked_event(
                &app,
                "menu_sync_command",
                true,
                updated,
                Some(&version),
                Some(&counts),
                None,
            );

            Ok(serde_json::json!({
                "success": true,
                "updated": updated,
                "version": version,
                "counts": counts,
                "timestamp": timestamp
            }))
        }
        Err(error) => {
            if is_terminal_auth_failure(&error) {
                handle_invalid_terminal_credentials(
                    &db,
                    sync_state.inner().as_ref(),
                    &app,
                    "menu_sync_command",
                    &error,
                    revision,
                );
                let error_code = if crate::sync::terminal_auth_failure_requires_reset(&error) {
                    "invalid_terminal_credentials"
                } else {
                    "terminal_auth_paused"
                };
                emit_menu_version_checked_event(
                    &app,
                    "menu_sync_command",
                    false,
                    false,
                    None,
                    None,
                    Some(error.as_str()),
                );
                return Ok(serde_json::json!({
                    "success": false,
                    "errorCode": error_code,
                    "error": error
                }));
            }

            if is_menu_connectivity_error(&error) {
                if should_emit_menu_offline_info() {
                    info!(
                        terminal_id = %masked_terminal_id,
                        error = %error,
                        "menu_sync command: offline; returning cached-menu status"
                    );
                } else {
                    debug!(
                        terminal_id = %masked_terminal_id,
                        error = %error,
                        "menu_sync command offline log suppressed by throttle"
                    );
                }
                emit_menu_version_checked_event(
                    &app,
                    "menu_sync_command",
                    true,
                    false,
                    None,
                    None,
                    None,
                );
                return Ok(serde_json::json!({
                    "success": true,
                    "updated": false,
                    "offline": true
                }));
            }

            warn!(
                terminal_id = %masked_terminal_id,
                error = %error,
                "menu_sync command: failed"
            );
            emit_menu_version_checked_event(
                &app,
                "menu_sync_command",
                false,
                false,
                None,
                None,
                Some(error.as_str()),
            );
            Ok(serde_json::json!({
                "success": false,
                "errorCode": "menu_sync_failed",
                "error": error
            }))
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MenuAvailabilityTarget {
    pub(crate) section: &'static str,
    pub(crate) flag: &'static str,
    pub(crate) queue_table: &'static str,
    event_table: &'static str,
}

impl MenuAvailabilityTarget {
    pub(crate) const CATEGORY: Self = Self {
        section: "categories",
        flag: "is_active",
        queue_table: "menu_categories",
        event_table: "menu_categories",
    };
    pub(crate) const ITEM: Self = Self {
        section: "subcategories",
        flag: "is_available",
        queue_table: "menu_subcategories",
        event_table: "subcategories",
    };
    pub(crate) const INGREDIENT: Self = Self {
        section: "ingredients",
        flag: "is_available",
        queue_table: "menu_ingredients",
        event_table: "ingredients",
    };

    pub(crate) fn payload(self, id: &str, available: bool) -> Value {
        let mut payload = json!({"id": id});
        payload[self.flag] = json!(available);
        payload
    }
}

pub(crate) fn apply_menu_availability(
    conn: &Connection,
    scope: &Value,
    target: MenuAvailabilityTarget,
    id: &str,
    available: bool,
    support_queue_id: Option<&str>,
) -> Result<(Value, String), String> {
    let mut items = if menu::cache_matches_scope(conn, scope) {
        menu::read_cache_rows(conn, target.section)
    } else {
        Vec::new()
    };
    if target.section == MenuAvailabilityTarget::ITEM.section && support_queue_id.is_none() {
        menu::normalize_subcategory_vat(&mut items);
    }
    let updated =
        patch_menu_flag_in_connection(conn, target.section, items, id, target.flag, available)?;
    let queue_id = sync_queue::enqueue_menu_availability(
        conn,
        target.queue_table,
        id,
        &target.payload(id, available),
        support_queue_id.map(|queue_id| (scope, queue_id)),
    )?;
    Ok((updated, queue_id))
}

pub(crate) fn emit_menu_availability(
    target: MenuAvailabilityTarget,
    id: &str,
    updated: &Value,
    queue_id: &str,
) {
    let _ = crate::main_thread::emit(
        "menu_sync",
        json!({
            "table": target.event_table,
            "action": "update",
            "id": id,
            "queued": true,
            "queueId": queue_id,
            "item": updated,
        }),
    );
    let _ = crate::main_thread::emit(
        "sync:status",
        json!({ "queuedRemote": 1, "moduleType": "catalog" }),
    );
}

fn staff_menu_availability(
    app: &tauri::AppHandle,
    target: MenuAvailabilityTarget,
    id: &str,
    available: bool,
) -> Result<Value, String> {
    let db = app.state::<db::DbState>();
    let scope = menu::current_menu_scope(&db);
    let (updated, queue_id) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        db::with_immediate_admission(&conn, || {
            apply_menu_availability(&conn, &scope, target, id, available, None)
        })?
    };
    emit_menu_availability(target, id, &updated, &queue_id);
    Ok(json!({"success": true, "queued": true, "queueId": queue_id, "data": updated}))
}

#[tauri::command]
pub async fn menu_update_category(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("menu_update_category", move || {
        let payload = parse_menu_category_update_payload(arg0, arg1)?;
        staff_menu_availability(
            &app,
            MenuAvailabilityTarget::CATEGORY,
            &payload.id,
            payload.is_active,
        )
    })
    .await
}

#[tauri::command]
pub async fn menu_update_subcategory(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("menu_update_subcategory", move || {
        let payload = parse_menu_subcategory_update_payload(arg0, arg1)?;
        staff_menu_availability(
            &app,
            MenuAvailabilityTarget::ITEM,
            &payload.id,
            payload.is_available,
        )
    })
    .await
}

#[tauri::command]
pub async fn menu_update_ingredient(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("menu_update_ingredient", move || {
        let payload = parse_menu_ingredient_update_payload(arg0, arg1)?;
        staff_menu_availability(
            &app,
            MenuAvailabilityTarget::INGREDIENT,
            &payload.id,
            payload.is_available,
        )
    })
    .await
}

#[tauri::command]
pub async fn menu_update_combo(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("menu_update_combo", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_menu_combo_update_payload(arg0, arg1)?;
        let id = payload.id;
        let is_active = payload.is_active;
        let updated = patch_menu_flag(&db, "combos", &id, "is_active", is_active)?;
        let queue_payload = serde_json::json!({
            "id": id,
            "is_active": is_active,
        });
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            sync_queue::enqueue_payload_item(
                &conn,
                "menu_combos",
                queue_payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                Some(0),
                Some("catalog"),
                Some("manual"),
                Some(1),
            )?
        };
        let _ = app.emit(
            "menu_sync",
            serde_json::json!({
                "table": "menu_combos",
                "action": "update",
                "id": queue_payload.get("id"),
                "queued": true,
                "queueId": queue_id,
                "item": updated,
            }),
        );
        let _ = app.emit(
            "sync:status",
            serde_json::json!({ "queuedRemote": 1, "moduleType": "catalog" }),
        );

        Ok(serde_json::json!({
            "success": true,
            "queued": true,
            "queueId": queue_id,
            "data": updated,
        }))
    })
    .await
}

#[tauri::command]
pub async fn menu_trigger_check_for_updates(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _ = app.emit(
        "menu_check_for_updates",
        serde_json::json!({ "source": "menu" }),
    );
    Ok(serde_json::json!({ "success": true }))
}

#[cfg(test)]
mod dto_tests {
    use super::*;

    #[test]
    fn parse_menu_subcategory_payload_supports_string_and_object() {
        let from_string = parse_menu_subcategory_payload(Some(serde_json::json!("sub-1")))
            .expect("string payload should parse");
        let from_object = parse_menu_subcategory_payload(Some(serde_json::json!({
            "subcategoryId": "sub-2"
        })))
        .expect("object payload should parse");
        assert_eq!(from_string, "sub-1");
        assert_eq!(from_object, "sub-2");
    }

    #[test]
    fn parse_menu_category_update_payload_supports_legacy_tuple() {
        let parsed = parse_menu_category_update_payload(
            Some(serde_json::json!("cat-1")),
            Some(serde_json::json!({ "isActive": true })),
        )
        .expect("legacy tuple payload should parse");
        assert_eq!(parsed.id, "cat-1");
        assert!(parsed.is_active);
    }

    #[test]
    fn parse_menu_subcategory_update_payload_supports_aliases() {
        let parsed = parse_menu_subcategory_update_payload(
            Some(serde_json::json!({
                "subcategory_id": "sub-3",
                "is_available": false
            })),
            None,
        )
        .expect("alias payload should parse");
        assert_eq!(parsed.id, "sub-3");
        assert!(!parsed.is_available);
    }

    #[test]
    fn parse_menu_ingredient_update_payload_rejects_missing_flag() {
        let err = parse_menu_ingredient_update_payload(
            Some(serde_json::json!({ "ingredientId": "ing-1" })),
            None,
        )
        .expect_err("missing isAvailable should fail");
        assert!(err.contains("Invalid ingredient update payload"));
    }

    #[test]
    fn parse_menu_combo_update_payload_supports_object() {
        let parsed = parse_menu_combo_update_payload(
            Some(serde_json::json!({
                "comboId": "combo-1",
                "isActive": true
            })),
            None,
        )
        .expect("combo payload should parse");
        assert_eq!(parsed.id, "combo-1");
        assert!(parsed.is_active);
    }

    #[test]
    fn menu_sync_snapshot_defaults_missing_fields() {
        let (updated, version, counts, timestamp) = menu_sync_snapshot(&serde_json::json!({}));
        assert!(!updated);
        assert_eq!(version, "unknown");
        assert_eq!(
            counts.get("categories").and_then(|value| value.as_u64()),
            Some(0)
        );
        assert!(!timestamp.trim().is_empty());
    }

    #[test]
    fn should_run_menu_sync_for_digest_when_token_changes() {
        assert!(should_run_menu_sync_for_digest(None, "token-a"));
        assert!(should_run_menu_sync_for_digest(Some("token-a"), "token-b"));
        assert!(!should_run_menu_sync_for_digest(Some("token-a"), "token-a"));
    }

    #[test]
    fn menu_monitor_waits_for_a_longer_retry_after_within_its_cap() {
        let cadence = Duration::from_secs(30);
        assert_eq!(menu_monitor_wait(cadence, None), cadence);
        // The admin's 5 s for a partial menu is inside the cadence already.
        assert_eq!(menu_monitor_wait(cadence, Some(5)), cadence);
        assert_eq!(
            menu_monitor_wait(cadence, Some(120)),
            Duration::from_secs(120)
        );
        assert_eq!(
            menu_monitor_wait(cadence, Some(86_400)),
            Duration::from_secs(MENU_MONITOR_MAX_RETRY_AFTER_SECS)
        );
        assert_eq!(menu_monitor_wait(cadence, Some(-1)), cadence);
    }

    #[test]
    fn incomplete_menu_payloads_are_classified_as_payload_shape_errors() {
        assert!(is_menu_payload_shape_error(&format!(
            "{}: combos",
            menu::MENU_PAYLOAD_INCOMPLETE
        )));
        assert!(is_menu_payload_shape_error(
            "Menu sync response missing menu payload"
        ));
        assert!(!is_menu_payload_shape_error(
            "Admin dashboard server error (HTTP 500)"
        ));
    }
}
