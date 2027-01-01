use chrono::Utc;
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tauri::{Emitter, Manager};
use tracing::{info, warn};

use crate::database_lock::run_blocking_command;
use crate::{api, db, diagnostics, incident_reporting, sync};

/// Export options from the renderer. `redactSensitive` is accepted for the
/// IPC contract and ignored: every bundle is redacted (review 30/09/2026 —
/// a caller could ask for, or default to, an unredacted export).
fn parse_diagnostics_export_payload(arg0: Option<Value>) -> diagnostics::DiagnosticsExportOptions {
    let mut options = diagnostics::DiagnosticsExportOptions::default();

    match arg0 {
        Some(Value::Bool(include_logs)) => {
            options.include_logs = include_logs;
        }
        Some(Value::Object(obj)) => {
            if let Some(include_logs) = obj
                .get("includeLogs")
                .or_else(|| obj.get("include_logs"))
                .or_else(|| obj.get("logs"))
                .and_then(|v| v.as_bool())
            {
                options.include_logs = include_logs;
            }
        }
        _ => {}
    }

    options.redact_sensitive = true;
    options
}

/// The Health view snapshot the renderer may send with an export
/// (`{ healthView: {...} }`, the shared `buildHealthView` object), written
/// to `health_view.json` (bundle v2). Only an object is a snapshot, as on
/// Android.
fn parse_diagnostics_export_health_view(arg0: &Option<Value>) -> Option<Value> {
    let Some(Value::Object(obj)) = arg0 else {
        return None;
    };
    obj.get("healthView")
        .or_else(|| obj.get("health_view"))
        .filter(|view| view.is_object())
        .cloned()
}

fn parse_diagnostics_open_export_dir_payload(arg0: Option<Value>) -> Result<String, String> {
    crate::payload_arg0_as_string(arg0, &["path", "exportPath", "export_path", "value"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Missing diagnostics export path".to_string())
}

fn open_directory(dir: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let _ = dir;
        Err("Opening diagnostics folder is not supported on this platform".into())
    }
}

fn parse_diagnostic_fix_driver_payload(arg0: Option<Value>) -> Result<String, String> {
    crate::payload_arg0_as_string(arg0, &["driverId", "driver_id", "id", "value"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Missing driverId".to_string())
}

pub(crate) async fn build_system_health_payload(
    db: &db::DbState,
    sync_state: &sync::SyncState,
) -> Result<Value, String> {
    let mut health = local_system_health_payload(db, sync_state)?;

    // Augment with live online/offline status
    let network = sync::check_network_status().await;
    let is_online = network
        .get("isOnline")
        .or_else(|| network.get("online"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    health["isOnline"] = serde_json::json!(is_online);
    Ok(health)
}

/// Health from this till alone: no server call and no wait for the internet.
/// `isOnline` is null, meaning not asked; the screen keeps the last answer.
fn local_system_health_payload(
    db: &db::DbState,
    sync_state: &sync::SyncState,
) -> Result<Value, String> {
    let mut health = diagnostics::get_system_health(db)?;

    // Last sync time from sync state
    let last_sync = sync_state.last_sync.lock().ok().and_then(|g| g.clone());

    if let Some(obj) = health.as_object_mut() {
        obj.insert("isOnline".into(), Value::Null);
        obj.insert("lastSyncTime".into(), serde_json::json!(last_sync));
    }

    Ok(health)
}

fn read_terminal_id_for_incident(db: &db::DbState) -> Option<String> {
    let conn = db.conn.lock().ok()?;
    db::get_setting(&conn, "terminal", "terminal_id")
}

pub fn start_remote_incident_reporter(
    db: Arc<db::DbState>,
    sync_state: Arc<sync::SyncState>,
    interval_secs: u64,
    cancel: tokio_util::sync::CancellationToken,
) {
    let cadence = Duration::from_secs(interval_secs.clamp(30, 60));
    crate::order_notice_auto::start(db.clone(), sync_state.clone(), cancel.clone());
    if let Ok(root) = crate::main_thread::shared().path().app_data_dir() {
        crate::diagnostics_outbox::start(root, db.db_path.clone(), cancel.clone());
    }
    tauri::async_runtime::spawn(async move {
        info!(
            interval_secs = cadence.as_secs(),
            "Remote incident reporter started"
        );
        loop {
            match build_system_health_payload(db.as_ref(), sync_state.as_ref()).await {
                Ok(mut health) => {
                    if let Err(error) = incident_reporting::flush_recipe_telemetry(
                        db.clone(),
                        health["isOnline"] == true,
                    )
                    .await
                    {
                        warn!(error = %error, "Recipe telemetry remains buffered");
                    }
                    let observed_at = Utc::now();
                    incident_reporting::track_network_outage(
                        db.as_ref(),
                        &mut health,
                        api::last_server_reply_at(),
                        observed_at,
                    );
                    let candidates = incident_reporting::classify_incidents(&health);
                    let cleared = incident_reporting::note_observation(
                        db.as_ref(),
                        &health,
                        &candidates,
                        observed_at,
                    );
                    let mut reached_server = false;
                    for candidate in candidates {
                        if !incident_reporting::should_send_candidate(
                            db.as_ref(),
                            &candidate,
                            false,
                        ) {
                            continue;
                        }

                        match incident_reporting::send_candidate_report(
                            db.as_ref(),
                            &candidate,
                            &health,
                        )
                        .await
                        {
                            Ok(response) => {
                                reached_server = true;
                                incident_reporting::note_reported(
                                    db.as_ref(),
                                    &candidate.fingerprint,
                                    Utc::now(),
                                );
                                let _ = crate::main_thread::emit(
                                    "incident_reporting_update",
                                    serde_json::json!({
                                        "success": true,
                                        "candidate": candidate,
                                        "response": response,
                                        "lastSentAt": Utc::now().to_rfc3339(),
                                    }),
                                );
                                info!(
                                    issue_code = %candidate.issue_code,
                                    fingerprint = %candidate.fingerprint,
                                    "Remote incident report sent"
                                );
                            }
                            Err(error) => {
                                let _ = crate::main_thread::emit(
                                    "incident_reporting_update",
                                    serde_json::json!({
                                        "success": false,
                                        "candidate": candidate,
                                        "error": error,
                                        "lastAttemptAt": Utc::now().to_rfc3339(),
                                    }),
                                );
                                warn!(
                                    issue_code = %candidate.issue_code,
                                    error = %error,
                                    "Remote incident report failed"
                                );
                            }
                        }
                    }
                    if reached_server {
                        // A report reached the server: the till is online now,
                        // and an outage it was in is over.
                        incident_reporting::note_reached_server(db.as_ref(), Utc::now());
                    }

                    // The one report of a real outage, once it is over. No
                    // "online now" check: it describes a past outage, and the
                    // server stores it already resolved.
                    let terminal_id = health
                        .pointer("/terminalContext/terminalId")
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or("unknown-terminal")
                        .to_string();
                    if let Some(report) =
                        incident_reporting::due_outage_report(db.as_ref(), &terminal_id, Utc::now())
                    {
                        let sent = incident_reporting::send_candidate_report(
                            db.as_ref(),
                            &report,
                            &health,
                        )
                        .await;
                        incident_reporting::record_outage_report_outcome(
                            db.as_ref(),
                            sent.is_ok(),
                            Utc::now(),
                        );
                        match sent {
                            Ok(_) => {
                                incident_reporting::note_reached_server(db.as_ref(), Utc::now());
                                info!(
                                    summary = %report.summary,
                                    "Reported a network outage after it ended"
                                );
                            }
                            Err(error) => warn!(
                                error = %error,
                                "Post-outage report failed; will retry"
                            ),
                        }
                    }

                    if !cleared.is_empty() {
                        match incident_reporting::report_cleared_incidents(db.as_ref(), &cleared)
                            .await
                        {
                            Ok(_) => info!(
                                count = cleared.len(),
                                "Reported incidents cleared to the server"
                            ),
                            Err(error) => warn!(
                                count = cleared.len(),
                                error = %error,
                                "Incident clearance report failed; will retry"
                            ),
                        }
                    }
                }
                Err(error) => {
                    let candidate = incident_reporting::health_monitor_failed_candidate(
                        read_terminal_id_for_incident(db.as_ref()),
                        &error,
                    );
                    incident_reporting::note_failed_observation(
                        db.as_ref(),
                        &candidate.fingerprint,
                    );
                    if incident_reporting::should_send_candidate(db.as_ref(), &candidate, false) {
                        match incident_reporting::send_candidate_report(
                            db.as_ref(),
                            &candidate,
                            &serde_json::json!({
                                "healthMonitor": "failed",
                                "errorClass": "system_health_payload_failed"
                            }),
                        )
                        .await
                        {
                            Ok(_) => incident_reporting::note_reported(
                                db.as_ref(),
                                &candidate.fingerprint,
                                Utc::now(),
                            ),
                            Err(report_error) => warn!(
                                error = %report_error,
                                health_error = %error,
                                "Failed to report health monitor incident"
                            ),
                        }
                    }
                    warn!(error = %error, "Remote incident reporter health read failed");
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(cadence) => {}
                _ = cancel.cancelled() => {
                    info!("Remote incident reporter cancelled");
                    break;
                }
            }
        }
    });
}

pub fn start_system_health_monitor(
    db: Arc<db::DbState>,
    sync_state: Arc<sync::SyncState>,
    interval_secs: u64,
    cancel: tokio_util::sync::CancellationToken,
) {
    let cadence = Duration::from_secs(interval_secs.max(10));
    tauri::async_runtime::spawn(async move {
        info!(
            interval_secs = cadence.as_secs(),
            "System health monitor started"
        );
        loop {
            match build_system_health_payload(db.as_ref(), sync_state.as_ref()).await {
                Ok(payload) => {
                    let _ = crate::main_thread::emit("database_health_update", payload);
                }
                Err(error) => {
                    warn!(error = %error, "System health monitor iteration failed");
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(cadence) => {}
                _ = cancel.cancelled() => {
                    info!("System health monitor cancelled");
                    break;
                }
            }
        }
    });
}

#[tauri::command]
pub async fn database_health_check(app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("database_health_check", move || {
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        // Verify core tables exist
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .map_err(|e| e.to_string())?;
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();
        let payload = serde_json::json!({
            "success": true,
            "data": { "status": "ok", "tables": tables }
        });
        let _ = app.emit("database_health_update", payload.clone());
        Ok(payload)
    })
    .await
}

#[tauri::command]
pub async fn database_get_stats(app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("database_get_stats", move || {
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let total_orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap_or(0);
        let pending_sync: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_queue WHERE status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let active_sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_sessions WHERE is_active = 1",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        Ok(serde_json::json!({
            "totalOrders": total_orders,
            "pendingSync": pending_sync,
            "activeSessions": active_sessions,
        }))
    })
    .await
}

async fn check_before_lan_reset() -> Result<(), String> {
    run_blocking_command("check_before_lan_reset", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::core_helpers::ensure_no_unsent_money(&conn)
    })
    .await
}

#[tauri::command]
pub async fn database_reset(
    app: tauri::AppHandle,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
) -> Result<Value, crate::auth::GuardedCommandError> {
    // Gap review 2026-07-10 P0: this wipes the entire parity_sync_queue plus
    // all orders/payments — the same destruction class as settings_factory_reset
    // (which requires SystemControl). The webview is the trust boundary; gate it.
    crate::auth::authorize_privileged_action(
        crate::auth::PrivilegedActionScope::SystemControl,
        &db,
        &auth_state,
    )?;
    check_before_lan_reset().await?;
    crate::lan_transport::prepare_reset(&app).await?;
    let (result, refused) = run_diagnostic_clear().await?;
    if refused
        && crate::lan_transport::resume_after_refused_reset(&app)
            .await
            .is_err()
    {
        tracing::warn!("LAN receiver could not resume after a refused clear");
    }
    result.map_err(Into::into)
}

async fn run_diagnostic_clear() -> Result<(Result<Value, String>, bool), String> {
    run_blocking_command("database_clear_operational_data", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let result = crate::clear_operational_data_inner(&db);
        let refused = result.is_err()
            && !crate::commands::settings::terminal_connection_rebind_pending_fail_closed_public(
                &db,
            );
        Ok((result, refused))
    })
    .await
}

#[cfg(test)]
fn database_reset_inner_with_recovery<F>(
    db: &db::DbState,
    recovery_preflight: F,
) -> Result<Value, String>
where
    F: FnOnce(
        &db::DbState,
        crate::recovery::RecoveryPointKind,
    ) -> Result<crate::recovery::DestructiveSnapshotDecision, String>,
{
    let (repair_transition, _recovery_decision) =
        crate::core_helpers::prepare_operational_clear_with_recovery(
            db,
            crate::recovery::RecoveryPointKind::PreClearOperationalData,
            recovery_preflight,
        )?;
    crate::core_helpers::commit_operational_clear(db, repair_transition)
}

#[tauri::command]
pub async fn database_clear_operational_data(
    app: tauri::AppHandle,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
) -> Result<Value, crate::auth::GuardedCommandError> {
    // Gap review 2026-07-10 P0: see database_reset — same wipe, same gate.
    crate::auth::authorize_privileged_action(
        crate::auth::PrivilegedActionScope::SystemControl,
        &db,
        &auth_state,
    )?;
    check_before_lan_reset().await?;
    crate::lan_transport::prepare_reset(&app).await?;
    let (result, refused) = run_diagnostic_clear().await?;
    if refused
        && crate::lan_transport::resume_after_refused_reset(&app)
            .await
            .is_err()
    {
        tracing::warn!("LAN receiver could not resume after a refused clear");
    }
    result.map_err(Into::into)
}

#[cfg(test)]
fn database_clear_operational_data_inner_with_recovery<F>(
    db: &db::DbState,
    recovery_preflight: F,
) -> Result<Value, String>
where
    F: FnOnce(
        &db::DbState,
        crate::recovery::RecoveryPointKind,
    ) -> Result<crate::recovery::DestructiveSnapshotDecision, String>,
{
    let (repair_transition, _recovery_decision) =
        crate::core_helpers::prepare_operational_clear_with_recovery(
            db,
            crate::recovery::RecoveryPointKind::PreClearOperationalData,
            recovery_preflight,
        )?;
    crate::core_helpers::commit_operational_clear(db, repair_transition)
}

#[tauri::command]
pub async fn diagnostic_check_delivered_orders(app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("diagnostic_check_delivered_orders", move || {
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;

        let mut delivered_stmt = conn
            .prepare(
                "SELECT id, order_number, status, driver_id, created_at
             FROM orders
             WHERE LOWER(COALESCE(order_type, '')) = 'delivery'
               AND LOWER(COALESCE(status, '')) IN ('delivered', 'completed')
             ORDER BY created_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let delivered_rows = delivered_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        type Row = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let delivered: Vec<Row> = delivered_rows.filter_map(|r| r.ok()).collect();

        let mut with_driver = 0usize;
        let mut orders_without_driver = Vec::new();
        for (id, order_number, status, driver_id, created_at) in &delivered {
            let has_driver = driver_id
                .as_ref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false);
            if has_driver {
                with_driver += 1;
            } else {
                orders_without_driver.push(serde_json::json!({
                    "id": id,
                    "orderNumber": order_number.clone().unwrap_or_default(),
                    "status": status.clone().unwrap_or_default(),
                    "createdAt": created_at.clone().unwrap_or_default(),
                }));
            }
        }

        let earnings_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row.get(0))
            .unwrap_or(0);

        let mut shifts_stmt = conn
            .prepare(
                "SELECT id, staff_id, status, check_in_time, check_out_time
             FROM staff_shifts
             WHERE role_type = 'driver'
             ORDER BY check_in_time DESC
             LIMIT 5",
            )
            .map_err(|e| e.to_string())?;
        let shifts_rows = shifts_stmt
            .query_map([], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "staff_id": row.get::<_, String>(1)?,
                    "status": row.get::<_, String>(2)?,
                    "check_in_time": row.get::<_, String>(3)?,
                    "check_out_time": row.get::<_, Option<String>>(4)?,
                }))
            })
            .map_err(|e| e.to_string())?;
        let recent_driver_shifts: Vec<serde_json::Value> =
            shifts_rows.filter_map(|r| r.ok()).collect();

        Ok(serde_json::json!({
            "success": true,
            "data": {
                "total": delivered.len(),
                "withDriver": with_driver,
                "withoutDriver": delivered.len().saturating_sub(with_driver),
                "earningsCount": earnings_count,
                "ordersWithoutDriver": orders_without_driver,
                "recentDriverShifts": recent_driver_shifts,
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn diagnostic_fix_missing_driver_ids(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("diagnostic_fix_missing_driver_ids", move || {
        let db = app.state::<db::DbState>();
        let driver_id = parse_diagnostic_fix_driver_payload(arg0)?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        fix_missing_driver_ids_in_connection(&conn, &driver_id)
    })
    .await
}

/// Attach delivered delivery orders that carry no driver to `driver_id` and
/// give each a courier earning, whose money comes only from the order's
/// completed payment rows.
pub(crate) fn fix_missing_driver_ids_in_connection(
    conn: &rusqlite::Connection,
    driver_id: &str,
) -> Result<Value, String> {
    let driver_shift_id: Option<String> = conn
        .query_row(
            "SELECT id FROM staff_shifts
             WHERE staff_id = ?1 AND role_type = 'driver'
             ORDER BY check_in_time DESC
             LIMIT 1",
            rusqlite::params![driver_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    let Some(driver_shift_id) = driver_shift_id else {
        return Ok(serde_json::json!({
            "success": false,
            "error": "Driver not found or has no shifts",
        }));
    };

    // Fetch the order ids first (so we don't hold `orders_stmt` open while
    // reading each order's payment rows below).
    let mut orders_stmt = conn
        .prepare(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT id,
                    COALESCE(tip_amount_cents, CAST(ROUND(tip_amount * 100) AS INTEGER), 0),
                    COALESCE(branch_id, '')
             FROM orders
             WHERE LOWER(COALESCE(order_type, '')) = 'delivery'
               AND LOWER(COALESCE(status, '')) IN ('delivered', 'completed')
               AND (driver_id IS NULL OR TRIM(driver_id) = '')",
        )
        .map_err(|e| e.to_string())?;
    let orders: Vec<(String, f64, String)> = orders_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                crate::money::Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();
    drop(orders_stmt);

    if orders.is_empty() {
        return Ok(serde_json::json!({
            "success": true,
            "fixed": 0,
            "earningsCreated": 0,
            "message": "No orders to fix",
        }));
    }

    let mut fixed = 0i64;
    let mut earnings_created = 0i64;

    for (order_id, tip_amount, branch_id) in orders {
        let now = Utc::now().to_rfc3339();
        let updated = conn
            .execute(
                "UPDATE orders SET driver_id = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![driver_id, now, order_id],
            )
            .unwrap_or(0);
        if updated > 0 {
            fixed += 1;
        }

        // Founder's rule (30/09/2026): a courier's money comes only from the
        // order's completed payment rows. The amounts used to be the order's
        // whole total under the derived tender, so a 5.00 cash part-payment
        // charged the courier the full order.
        let (earning_payment_method, cash_collected, card_amount, _) =
            match crate::order_ownership::get_order_payment_totals(conn, &order_id) {
                Ok(totals) => totals,
                Err(_) => ("cash".to_string(), 0.0, 0.0, 0.0),
            };

        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO driver_earnings (
                    id, driver_id, staff_shift_id, order_id, branch_id,
                    delivery_fee, tip_amount, total_earning,
                    payment_method, cash_collected, card_amount, cash_to_return,
                    order_details, settled, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, ?14, ?15)",
                rusqlite::params![
                    format!("de-fix-{}", uuid::Uuid::new_v4()),
                    driver_id,
                    driver_shift_id,
                    order_id,
                    branch_id,
                    0.0f64,
                    tip_amount,
                    tip_amount,
                    earning_payment_method,
                    cash_collected,
                    card_amount,
                    cash_collected,
                    Option::<String>::None,
                    now,
                    now,
                ],
            )
            .unwrap_or(0);

        if inserted > 0 {
            earnings_created += 1;
        }
    }

    Ok(serde_json::json!({
        "success": true,
        "fixed": fixed,
        "earningsCreated": earnings_created,
        "message": format!("Updated {fixed} orders and created {earnings_created} driver earnings"),
    }))
}

#[tauri::command]
pub async fn diagnostics_get_about() -> Result<Value, String> {
    Ok(diagnostics::get_about_info())
}

#[tauri::command]
pub async fn diagnostics_get_system_health(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, Arc<sync::SyncState>>,
) -> Result<Value, String> {
    // A refresh after a change on the till reads the till only.
    if arg0.is_some_and(|options| options["localOnly"] == true) {
        return run_blocking_command("diagnostics_get_system_health", move || {
            let db = crate::main_thread::state::<db::DbState>();
            let sync_state = crate::main_thread::state::<Arc<sync::SyncState>>();
            local_system_health_payload(&db, &sync_state)
        })
        .await;
    }
    build_system_health_payload(&db, &sync_state).await
}

#[tauri::command]
pub async fn diagnostics_export(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("diagnostics_export", move || {
        let db = app.state::<db::DbState>();
        use tauri::Manager;
        let options = parse_diagnostics_export_payload(arg0.clone());
        let health_view = parse_diagnostics_export_health_view(&arg0);
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| format!("app data dir: {e}"))?;
        let zip_path = if arg0.is_none() {
            diagnostics::export_diagnostics(&db, &data_dir)?
        } else {
            diagnostics::export_diagnostics_bundle(&db, &data_dir, options, health_view)?
        };
        Ok(serde_json::json!({
            "success": true,
            "path": zip_path,
            "options": {
                "includeLogs": options.include_logs,
                "redactSensitive": options.redact_sensitive,
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn diagnostics_send_remote_incident(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("diagnostics_send_remote_incident", move || {
        let db = app.state::<db::DbState>();
        let root = app.path().app_data_dir().map_err(|e| e.to_string())?;
        crate::diagnostics_outbox::save_report(
            &db,
            &root,
            parse_diagnostics_export_health_view(&arg0),
        )
    })
    .await
}

#[tauri::command]
pub async fn diagnostics_list_reports(app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("diagnostics_list_reports", move || {
        let db = app.state::<db::DbState>();
        let root = app.path().app_data_dir().map_err(|e| e.to_string())?;
        crate::diagnostics_outbox::list_reports(&root, &db.db_path)
    })
    .await
}

#[tauri::command]
pub async fn diagnostics_open_export_dir(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("diagnostics_open_export_dir", move || {
        use tauri::Manager;

        let export_path = parse_diagnostics_open_export_dir_payload(arg0)?;
        let canonical_export_path = std::fs::canonicalize(&export_path)
            .map_err(|e| format!("Invalid diagnostics export path: {e}"))?;

        let export_parent = canonical_export_path
            .parent()
            .ok_or_else(|| "Diagnostics export directory could not be resolved".to_string())?;

        let app_data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| format!("app data dir: {e}"))?;
        let canonical_app_data_dir = std::fs::canonicalize(&app_data_dir).unwrap_or(app_data_dir);

        if !export_parent.starts_with(&canonical_app_data_dir) {
            return Err("Diagnostics export path is outside the app data directory".into());
        }

        open_directory(export_parent)?;

        Ok(serde_json::json!({
            "success": true,
            "path": export_parent.to_string_lossy(),
        }))
    })
    .await
}

/// The request of [`recovery_z_gate_set_aside`].
#[derive(Debug, Default, PartialEq, Eq)]
struct ZGateSetAsideRequest {
    action: String,
    queue_id: Option<String>,
}

fn parse_z_gate_set_aside_payload(arg0: Option<Value>) -> Result<ZGateSetAsideRequest, String> {
    let payload = arg0.unwrap_or_else(|| serde_json::json!({}));
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("list")
        .to_string();
    if !matches!(action.as_str(), "list" | "set_aside" | "undo") {
        return Err(format!("Unknown set-aside action: {action}"));
    }
    let queue_id = ["queueId", "queue_id"].iter().find_map(|key| {
        payload
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .map(ToString::to_string)
    });
    if action != "list" && queue_id.is_none() {
        return Err("A queue row id is required to set a row aside".to_string());
    }
    Ok(ZGateSetAsideRequest { action, queue_id })
}

/// Health (offline week Ω3/Ω4, founder 21/10/2026). `list` (the default):
/// the Zs closed on this till still waiting for the server and what each
/// waits for, and every row the server refused for good that holds a Z gate,
/// with its code and the server's sentence (`zreport::local_z_health`).
/// `set_aside` / `undo` `{queueId}`: the row is checked first, so a refusal
/// never consumes an approval; then a holder of the void-payments right
/// approves (the 1.4.135 checkout set-aside primitive,
/// `auth::authorize_permitted_money_action`: the staff member on shift whose
/// role grants it with a fresh PIN, else that right holder's own PIN), and
/// the queue sets the row aside (`sync_queue::set_aside_queue_row`) or brings
/// it back (`sync_queue::undo_set_aside`), each in one transaction with its
/// `recovery_action_log` entry. The record and its queue row are never
/// deleted; the "not on the server" list of every waiting Z is refreshed.
#[tauri::command]
pub async fn recovery_z_gate_set_aside(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("recovery_z_gate_set_aside", move || {
        let db = app.state::<db::DbState>();
        let auth = app.state::<crate::auth::AuthState>();
        let request = parse_z_gate_set_aside_payload(arg0)?;
        if request.action == "list" {
            let conn = db
                .lock_traced("z_gate_set_aside")
                .map_err(|e| e.to_string())?;
            return crate::zreport::local_z_health(&conn);
        }
        let queue_id = request.queue_id.unwrap_or_default();
        let undo = request.action == "undo";
        {
            let conn = db
                .lock_traced("z_gate_set_aside")
                .map_err(|e| e.to_string())?;
            crate::zreport::set_aside_candidate(&conn, &queue_id, undo)?;
        }
        let operation = if undo {
            crate::auth::MoneyOperation::RestoreRefusedRecord
        } else {
            crate::auth::MoneyOperation::SetAsideRefusedRecord
        };
        let approver = crate::auth::authorize_money_operation(operation, &db, &auth)
            .map_err(|error| serde_json::to_string(&error).unwrap_or_else(|_| error.to_string()))?;
        let staff_id = approver
            .manager_staff_id
            .ok_or_else(|| "AUTH_PERMISSION_REQUIRED".to_string())?;
        let _snapshot = crate::recovery::create_health_pre_action_snapshot(&db)?;
        let conn = db
            .lock_traced("z_gate_set_aside")
            .map_err(|e| e.to_string())?;
        let health = apply_z_gate_set_aside(&conn, &queue_id, &staff_id, undo)?;
        info!(
            queue_id = %queue_id,
            action = %request.action,
            via = approver.via,
            "Z-gate row set-aside action applied"
        );
        Ok(health)
    })
    .await
}

/// The set-aside (or its undo) once the approval is given: the core of
/// [`recovery_z_gate_set_aside`], with no `AppHandle` (the offline-week tests
/// drive it). The row is checked again on `conn`, since the queue may have
/// moved while the approval was asked; the reason is the row's own leading
/// error code. Then the queue writes the listing (or removes it) with its
/// `recovery_action_log` entry, the "not on the server" list of every
/// waiting Z is refreshed, and the fresh Health list is answered with
/// `applied` and `queueId`.
pub(crate) fn apply_z_gate_set_aside(
    conn: &rusqlite::Connection,
    queue_id: &str,
    staff_id: &str,
    undo: bool,
) -> Result<Value, String> {
    let (_table_name, reason) = crate::zreport::set_aside_candidate(conn, queue_id, undo)?;
    if undo {
        crate::sync_queue::undo_set_aside(conn, queue_id, staff_id)?;
    } else {
        crate::sync_queue::set_aside_queue_row(conn, queue_id, staff_id, &reason)?;
    }
    if let Err(error) = crate::zreport::refresh_not_on_server_for_unconfirmed_zs(conn) {
        warn!(error = %error, "Could not refresh the set-aside list of the waiting Zs");
    }
    let mut health = crate::zreport::local_z_health(conn)?;
    if let Some(object) = health.as_object_mut() {
        let applied = if undo { "undo" } else { "set_aside" };
        object.insert("applied".to_string(), Value::String(applied.to_string()));
        object.insert("queueId".to_string(), Value::String(queue_id.to_string()));
    }
    Ok(health)
}

/// Gap review 2026-07-10 P0: static audit that every renderer-callable
/// full-wipe command carries the SystemControl privileged-action gate. These
/// commands DELETE the entire sync_queue / parity_sync_queue / orders from the
/// webview trust boundary; an ungated one silently discards unsynced financial
/// rows. A full Tauri command harness is not available in unit tests, so this
/// pins the gate at the source level (like the module-gating static audits).
#[cfg(test)]
mod destructive_command_auth_audit {
    fn command_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("command `{signature}` not found — did it get renamed?"));
        // Slice to the next `#[tauri::command]` (or EOF) — enough to cover the body.
        let rest = &source[start..];
        let end = rest[1..]
            .find("#[tauri::command]")
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        &rest[..end]
    }

    fn assert_gated(source: &str, signature: &str) {
        let body = command_body(source, signature);
        assert!(
            body.contains("authorize_privileged_action")
                && body.contains("PrivilegedActionScope::SystemControl"),
            "destructive command `{signature}` must call \
             authorize_privileged_action(SystemControl, ...) before wiping data",
        );
    }

    #[test]
    fn explicit_wipes_check_money_before_reset_or_deletion() {
        for command in ["database_reset", "database_clear_operational_data"] {
            let signature = format!("pub async fn {command}(");
            let body = command_body(include_str!("diagnostics.rs"), &signature);
            let check = body.find("check_before_lan_reset(").unwrap();
            assert!(check < body.find("prepare_reset(").unwrap(), "{command}");
            assert!(body.contains("resume_after_refused_reset("), "{command}");
            assert!(
                !body.contains("resume_after_refused_reset(&app).await?"),
                "{command}"
            );
        }
        for (source, command, deletion) in [
            (
                include_str!("sync.rs"),
                "sync_clear_all",
                "DELETE FROM sync_queue",
            ),
            (
                include_str!("sync.rs"),
                "sync_clear_all_orders",
                "DELETE FROM sync_queue",
            ),
            (
                include_str!("sync.rs"),
                "sync_clear_failed",
                "clear_failed_disposable_sync_rows(",
            ),
            (
                include_str!("sync.rs"),
                "sync_clear_old_orders",
                "clear_old_orders_before(",
            ),
            (
                include_str!("orders.rs"),
                "orders_clear_all",
                "DELETE FROM orders",
            ),
            (
                include_str!("sync_queue.rs"),
                "sync_queue_clear",
                "renderer_clear(",
            ),
        ] {
            let signature = format!("pub async fn {command}(");
            let body = command_body(source, &signature);
            let tx = body.find("checked_clear_transaction(").unwrap();
            assert!(body.find("snapshot_before_destructive_action(").unwrap() < tx);
            let deletion = body[tx..].find(deletion).unwrap();
            assert!(
                deletion < body[tx..].find(".commit()").unwrap(),
                "{command}"
            );
        }
    }

    #[test]
    fn all_full_wipe_commands_require_system_control() {
        let diagnostics = include_str!("diagnostics.rs");
        assert_gated(diagnostics, "pub async fn database_reset(");
        assert_gated(diagnostics, "pub async fn database_clear_operational_data(");

        let sync = include_str!("sync.rs");
        assert_gated(sync, "pub async fn sync_clear_all(");
        assert_gated(sync, "pub async fn sync_clear_all_orders(");
        // Round 2: the sibling side doors the adversarial review surfaced.
        assert_gated(sync, "pub async fn sync_clear_old_orders(");
        assert_gated(sync, "pub async fn sync_clear_failed(");

        let orders = include_str!("orders.rs");
        assert_gated(orders, "pub async fn orders_clear_all(");

        // Round 2: the canonical parity outbox wipe.
        let sync_queue = include_str!("sync_queue.rs");
        assert_gated(sync_queue, "pub async fn sync_queue_clear(");
    }
}

/// field incident (1.4.133): the till window froze for 7–15 minutes and
/// "Complete order" did nothing, with no refusal in the support bundle. Tauri 2
/// runs a plain synchronous `#[tauri::command] fn` on the MAIN thread, the one
/// that pumps the window. The checkout draft save was such a command: it waited
/// there for the SQLite connection mutex while another holder kept it, and the
/// whole window stopped responding. Marking a synchronous `fn`
/// `#[tauri::command(async)]` is no cure: tauri-macros then runs its body on a
/// Tokio runtime worker, and a few such waits park every worker. Every command
/// must therefore be an `async fn`, with a blocking body on the blocking pool
/// (`database_lock::run_blocking_command`). This parses every source file with
/// `syn`, so neither attribute spacing nor line breaks hide a command.
///
/// An `async fn` command that locks `DbState.conn` in its own body, outside the
/// closure of `run_blocking_command` or `spawn_blocking`, waits on a runtime
/// worker too (21/10/2026). Only `RUNTIME_LOCK_ALLOWLIST` may still do so.
#[cfg(test)]
mod main_thread_command_audit {
    use proc_macro2::TokenTree;
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use syn::spanned::Spanned;
    use syn::visit::{self, Visit};
    use syn::{
        Attribute, Block, Expr, ExprAwait, ExprCall, ExprMethodCall, ImplItem, Item, Member, Meta,
        Signature,
    };

    const MAIN_THREAD: &str = "runs on the main thread";
    const RUNTIME_WORKER: &str = "is marked (async) and runs on a Tokio runtime worker";

    /// Calls whose closure argument runs on Tokio's blocking pool.
    const BLOCKING_POOL: [&str; 2] = ["run_blocking_command", "spawn_blocking"];

    /// Plain async fns that run a command's whole body on the command's own
    /// runtime worker (extracted so a test can call it without Tauri state):
    /// (helper, command). Their locks count as the command's.
    const COMMAND_BODY_HELPERS: &[(&str, &str)] =
        &[("save_remote_order", "order_save_from_remote")];

    /// Commands that still lock `DbState.conn` on a runtime worker because they
    /// await between their database steps; moving them needs a split by hand.
    const RUNTIME_LOCK_ALLOWLIST: &[(&str, &str)] = &[
        (
            "api_fetch_from_admin",
            "awaits the admin HTTP fetch between cache reads and writes",
        ),
        (
            "capture_attach_rendered_pages",
            "awaits files::write_page between its DB steps",
        ),
        (
            "capture_scanner_acquire",
            "awaits the WIA scan (on spawn_blocking) between DB steps",
        ),
        (
            "customer_lookup_by_phone",
            "awaits two server fetches before its cache read",
        ),
        (
            "ecr_connect_device",
            "awaits connect_device_offloaded between its DB steps",
        ),
        (
            "ecr_discover_devices",
            "awaits network terminal discovery after its DB read",
        ),
        ("ecr_fiscal_print", "awaits device I/O between six DB steps"),
        (
            "ecr_get_device_admission",
            "awaits device_admission::refresh before its DB read",
        ),
        (
            "ecr_process_payment",
            "awaits the card exchange between its DB steps",
        ),
        (
            "ecr_process_refund",
            "awaits process_transaction_offloaded between DB steps",
        ),
        (
            "ecr_test_connection",
            "awaits test_connection_offloaded after its DB read",
        ),
        (
            "ecr_test_print",
            "awaits the device print and X report after its DB read",
        ),
        (
            "ecr_void_transaction",
            "awaits process_transaction_offloaded after its DB read",
        ),
        (
            "loyalty_sync_customers",
            "awaits admin fetches and snapshot versions between DB writes",
        ),
        (
            "loyalty_sync_settings",
            "awaits the admin fetch before its DB write",
        ),
        (
            "order_approve",
            "awaits the room-charge and box confirmations before its DB step",
        ),
        (
            "order_cancel_manual_refund",
            "awaits fetch_return_evidence between DB steps",
        ),
        (
            "order_cancel_with_approval",
            "awaits server reads and writes between seven DB steps",
        ),
        (
            "order_prepare_manual_cancel",
            "awaits staff and server reads between five DB steps",
        ),
        (
            "offline_reservation_create",
            "awaits the online reservation POST before its offline DB write",
        ),
        (
            "offline_reservation_update",
            "awaits the online reservation PATCH before its offline DB write",
        ),
        (
            "order_process_retry_queue",
            "awaits the parity queue run between two DB reads",
        ),
        (
            "order_save_from_remote",
            "awaits the payment mirror repair between its DB steps",
        ),
        (
            "order_update_customer_info",
            "awaits prepare_header_edit_preflight between DB steps",
        ),
        (
            "order_update_financials",
            "awaits the payment ledger restore before its DB step",
        ),
        (
            "order_update_items",
            "awaits the preflight, a server PATCH and table recovery",
        ),
        (
            "orders_apply_edit_settlement",
            "awaits the payment ledger restore before its DB step",
        ),
        (
            "orders_preview_edit_settlement",
            "awaits the ledger restore, preflight and server call",
        ),
        (
            "payment_record",
            "awaits payment saves and fiscal steps between eight DB steps",
        ),
        (
            "repairs_enqueue_print",
            "awaits the server read before its DB step",
        ),
        (
            "repairs_execute_command",
            "awaits the producer guard and server call between DB steps",
        ),
        (
            "repairs_list",
            "awaits the server read (read_disposition) before its DB steps",
        ),
        (
            "repairs_resolve_conflict",
            "awaits acquire_renderer_producer_guard before its DB step",
        ),
        (
            "repairs_settings",
            "awaits the server read (read_disposition) before its DB steps",
        ),
        (
            "repairs_stage_attachment",
            "awaits acquire_renderer_producer_guard before its DB step",
        ),
        (
            "repairs_workspace",
            "awaits the server read (read_disposition) before its DB steps",
        ),
        (
            "report_submit_z_report",
            "records the closeout attempt after awaiting the Z stages",
        ),
        (
            "shift_satellite_handover_recovery",
            "awaits close_without_handover_at after DB reads",
        ),
        (
            "sync_cleanup_deleted_orders",
            "awaits the server order list before its DB write",
        ),
        (
            "sync_clear_all",
            "awaits emit_sync_status_snapshot after its DB write",
        ),
        (
            "sync_clear_all_orders",
            "awaits emit_sync_status_snapshot after its DB write",
        ),
        (
            "sync_clear_failed",
            "awaits emit_sync_status_snapshot after its DB write",
        ),
        (
            "sync_clear_old_orders",
            "awaits emit_sync_status_snapshot after its DB write",
        ),
        (
            "sync_get_inter_terminal_status",
            "awaits api::test_connectivity after its DB read",
        ),
        (
            "sync_retry_all_failed_financial",
            "awaits emit_sync_status_snapshot after DB writes",
        ),
    ];

    #[derive(Default)]
    struct Audit {
        /// Every `#[tauri::command]` fn.
        commands: usize,
        /// `file:line: fn name ...` of every command that is not an `async fn`.
        offenders: Vec<String>,
        /// `(name, "file:line: fn name ...")` of every command that locks
        /// `DbState.conn` outside the blocking pool.
        runtime_locks: Vec<(String, String)>,
    }

    /// Lines where a command body locks `DbState.conn` (`.conn.lock()` or
    /// `lock_traced`) on the thread that polls the command: anywhere but inside
    /// the arguments of a `BLOCKING_POOL` call. A spawned task or a closure run
    /// in place counts, nested items do not.
    #[derive(Default)]
    struct RuntimeLocks {
        pool_depth: usize,
        /// Method calls that are `.await`ed: an async mutex, not `DbState.conn`.
        awaited: HashSet<usize>,
        lines: Vec<usize>,
    }

    impl<'ast> Visit<'ast> for RuntimeLocks {
        fn visit_item(&mut self, _item: &'ast Item) {}

        fn visit_expr_await(&mut self, node: &'ast ExprAwait) {
            if let Expr::MethodCall(call) = &*node.base {
                self.awaited.insert(call as *const ExprMethodCall as usize);
            }
            visit::visit_expr_await(self, node);
        }

        fn visit_expr_call(&mut self, node: &'ast ExprCall) {
            let pool = matches!(&*node.func, Expr::Path(path)
            if path.path.segments.last().is_some_and(|segment| {
                BLOCKING_POOL.iter().any(|name| segment.ident == name)
            }));
            if !pool {
                return visit::visit_expr_call(self, node);
            }
            self.visit_expr(&node.func);
            self.pool_depth += 1;
            for argument in &node.args {
                self.visit_expr(argument);
            }
            self.pool_depth -= 1;
        }

        fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
            let conn_lock = node.method == "lock"
                && node.args.is_empty()
                && matches!(&*node.receiver, Expr::Field(field)
                    if matches!(&field.member, Member::Named(name) if name == "conn"))
                && !self
                    .awaited
                    .contains(&(node as *const ExprMethodCall as usize));
            if self.pool_depth == 0 && (conn_lock || node.method == "lock_traced") {
                self.lines.push(node.method.span().start().line);
            }
            visit::visit_expr_method_call(self, node);
        }
    }

    /// The `#[tauri::command]` attribute, whatever its spacing or line breaks.
    fn command_attribute(attrs: &[Attribute]) -> Option<&Attribute> {
        attrs.iter().find(|attr| {
            let segments = &attr.path().segments;
            segments.len() == 2 && segments[0].ident == "tauri" && segments[1].ident == "command"
        })
    }

    /// `#[tauri::command(.., async, ..)]`: an `async` among the arguments.
    fn marked_async(attr: &Attribute) -> bool {
        match &attr.meta {
            Meta::List(list) => list
                .tokens
                .clone()
                .into_iter()
                .any(|token| matches!(token, TokenTree::Ident(ident) if ident == "async")),
            Meta::Path(_) | Meta::NameValue(_) => false,
        }
    }

    fn check(
        path: &Path,
        attrs: &[Attribute],
        signature: &Signature,
        body: &Block,
        audit: &mut Audit,
    ) {
        let Some(attr) = command_attribute(attrs) else {
            if signature.asyncness.is_some() {
                if let Some((_, command)) = COMMAND_BODY_HELPERS
                    .iter()
                    .find(|(helper, _)| signature.ident == helper)
                {
                    record_runtime_locks(
                        path,
                        signature.ident.span().start().line,
                        command,
                        &format!("{} (the body of {command})", signature.ident),
                        body,
                        audit,
                    );
                }
            }
            return;
        };
        audit.commands += 1;
        if signature.asyncness.is_none() {
            audit.offenders.push(format!(
                "{}:{}: fn {} {}",
                path.display(),
                attr.span().start().line,
                signature.ident,
                if marked_async(attr) {
                    RUNTIME_WORKER
                } else {
                    MAIN_THREAD
                }
            ));
            return;
        }
        let name = signature.ident.to_string();
        record_runtime_locks(path, attr.span().start().line, &name, &name, body, audit);
    }

    fn record_runtime_locks(
        path: &Path,
        line: usize,
        command: &str,
        shown: &str,
        body: &Block,
        audit: &mut Audit,
    ) {
        let mut locks = RuntimeLocks::default();
        locks.visit_block(body);
        if !locks.lines.is_empty() {
            let lines: Vec<String> = locks.lines.iter().map(usize::to_string).collect();
            audit.runtime_locks.push((
                command.to_string(),
                format!(
                    "{}:{}: fn {} locks DbState.conn on a runtime worker (line {})",
                    path.display(),
                    line,
                    shown,
                    lines.join(", ")
                ),
            ));
        }
    }

    /// Free fns, the contents of inline modules and impl-block fns.
    fn walk(path: &Path, items: &[Item], audit: &mut Audit) {
        for item in items {
            match item {
                Item::Fn(function) => {
                    check(path, &function.attrs, &function.sig, &function.block, audit)
                }
                Item::Mod(module) => {
                    if let Some((_, items)) = &module.content {
                        walk(path, items, audit);
                    }
                }
                Item::Impl(block) => {
                    for item in &block.items {
                        if let ImplItem::Fn(function) = item {
                            check(path, &function.attrs, &function.sig, &function.block, audit);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn audit_source(path: &Path, source: &str) -> Audit {
        let file = syn::parse_file(source).unwrap_or_else(|error| {
            let at = error.span().start();
            panic!("{}:{}: cannot parse: {error}", path.display(), at.line)
        });
        let mut audit = Audit::default();
        walk(path, &file.items, &mut audit);
        audit
    }

    fn rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).expect("read source directory") {
            let path = entry.expect("source directory entry").path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    /// Every `src/**/*.rs` file of the crate.
    fn audit_crate() -> Audit {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&root, &mut files);
        let mut audit = Audit::default();
        for path in files {
            let source = std::fs::read_to_string(&path).expect("read source file");
            let found = audit_source(&path, &source);
            audit.commands += found.commands;
            audit.offenders.extend(found.offenders);
            audit.runtime_locks.extend(found.runtime_locks);
        }
        audit
    }

    #[test]
    fn no_tauri_command_is_a_synchronous_fn() {
        let audit = audit_crate();
        // The scan must see the command surface (518 commands on 20/10/2026).
        assert!(
            audit.commands > 400,
            "only {} commands found",
            audit.commands
        );
        assert!(
            audit.offenders.is_empty(),
            "these Tauri commands are synchronous fns: on the main thread a wait \
             freezes the window, on a runtime worker it stalls the runtime; make \
             them `async fn` and run a blocking body through \
             `database_lock::run_blocking_command`:\n{}",
            audit.offenders.join("\n")
        );
    }

    #[test]
    fn no_async_command_locks_the_database_on_a_runtime_worker() {
        let audit = audit_crate();
        let allowed = |name: &str| {
            RUNTIME_LOCK_ALLOWLIST
                .iter()
                .any(|(entry, _)| *entry == name)
        };
        let unexpected: Vec<&str> = audit
            .runtime_locks
            .iter()
            .filter(|(name, _)| !allowed(name))
            .map(|(_, offence)| offence.as_str())
            .collect();
        assert!(
            unexpected.is_empty(),
            "these async Tauri commands lock DbState.conn on a Tokio runtime worker, \
             where a long hold elsewhere parks the worker and, with a few more such \
             waits, stalls HTTP, timers and every other command; run the body through \
             `database_lock::run_blocking_command` with the state re-acquired from an \
             `AppHandle`:\n{}",
            unexpected.join("\n")
        );
        let stale: Vec<&str> = RUNTIME_LOCK_ALLOWLIST
            .iter()
            .map(|(entry, _)| *entry)
            .filter(|entry| !audit.runtime_locks.iter().any(|(name, _)| name == entry))
            .collect();
        assert!(
            stale.is_empty(),
            "these RUNTIME_LOCK_ALLOWLIST commands no longer lock DbState.conn on a \
             runtime worker (or no longer exist); remove them from the list: {stale:?}"
        );
        let unique: HashSet<&str> = RUNTIME_LOCK_ALLOWLIST
            .iter()
            .map(|(entry, _)| *entry)
            .collect();
        assert_eq!(
            unique.len(),
            RUNTIME_LOCK_ALLOWLIST.len(),
            "duplicate allowlist entry"
        );
        assert!(
            RUNTIME_LOCK_ALLOWLIST
                .iter()
                .all(|(_, reason)| !reason.trim().is_empty()),
            "every allowlist entry gives its reason"
        );
    }

    #[test]
    fn the_audit_flags_database_locks_outside_the_blocking_pool() {
        let path = Path::new("example.rs");
        let locks = |text: &str| -> Vec<String> {
            audit_source(path, &source(text))
                .runtime_locks
                .into_iter()
                .map(|(_, offence)| offence)
                .collect()
        };
        let flagged = |name: &str, lines: &str| {
            vec![format!(
                "example.rs:1: fn {name} locks DbState.conn on a runtime worker (line {lines})"
            )]
        };
        for (text, expected) in [
            (
                "#[cmd]\npub async fn direct(db: State<'_, DbState>) -> Result<(), String> {\n    let conn = db.conn.lock().map_err(|e| e.to_string())?;\n    Ok(())\n}\n",
                flagged("direct", "3"),
            ),
            (
                "#[cmd]\npub async fn traced(db: State<'_, DbState>) {\n    let _conn = db.traced_lock(\"traced\");\n}\n",
                flagged("traced", "3"),
            ),
            // After an await, in a closure run in place and in a spawned task:
            // all still on a runtime worker.
            (
                "#[cmd]\npub async fn after_await(db: State<'_, DbState>) {\n    fetch().await;\n    let _ = db.conn.lock();\n}\n",
                flagged("after_await", "4"),
            ),
            (
                "#[cmd]\npub async fn in_closure(db: State<'_, DbState>) {\n    let read = || db.conn.lock().map(|_| ());\n    read();\n}\n",
                flagged("in_closure", "3"),
            ),
            (
                "#[cmd]\npub async fn spawned(app: AppHandle) {\n    tauri::async_runtime::spawn(async move {\n        let db = app.state::<DbState>();\n        let _ = db.conn.lock();\n    });\n}\n",
                flagged("spawned", "5"),
            ),
            (
                "#[cmd]\npub async fn half(app: AppHandle) {\n    run_blocking_command(\"half\", move || Ok::<_, String>(())).await;\n    let db = app.state::<DbState>();\n    let _ = db.conn.lock();\n    let _ = db.inner().conn.lock();\n}\n",
                flagged("half", "5, 6"),
            ),
        ] {
            assert_eq!(locks(text), expected, "{text}");
        }
        for text in [
            // The 26 freeze-fix commands' shape.
            "#[cmd]\npub async fn pooled(app: AppHandle) -> Result<(), String> {\n    run_blocking_command(\"pooled\", move || {\n        let db = app.state::<DbState>();\n        let _conn = db.traced_lock(\"pooled\");\n        Ok(())\n    })\n    .await\n}\n",
            "#[cmd]\npub async fn turbofish(app: AppHandle) {\n    crate::database_lock::run_blocking_command::<_, String, _>(\"t\", move || {\n        let _ = app.state::<DbState>().conn.lock();\n        Ok(())\n    })\n    .await;\n}\n",
            "#[cmd]\npub async fn tokio_pool(app: AppHandle) {\n    tokio::task::spawn_blocking(move || {\n        let _ = app.state::<DbState>().conn.lock();\n    })\n    .await;\n}\n",
            // An async mutex, a try-lock, another field and a helper are not
            // `DbState.conn` waits this rule can see.
            "#[cmd]\npub async fn other(state: State<'_, Other>, db: State<'_, DbState>) {\n    let _ = state.conn.lock().await;\n    let _ = db.conn.try_lock();\n    let _ = state.queue.lock();\n    let _ = read_settings(&db);\n}\n",
            // A nested item and a non-command fn are not the command body.
            "#[cmd]\npub async fn nested() {\n    fn helper(db: &DbState) {\n        let _ = db.conn.lock();\n    }\n}\n",
            "pub async fn helper(db: &DbState) {\n    let _ = db.conn.lock();\n}\n",
        ] {
            assert!(locks(text).is_empty(), "{text}: {:?}", locks(text));
        }
    }

    /// Spells `#[tauri::command` from `#[cmd` and the traced lock call from
    /// `traced_lock(`, so that the text searches for commands
    /// (`grep '#\[tauri::command'`) and for traced lock sites
    /// (`database_lock_every_site_uses_a_listed_literal_label`) never hit
    /// this test.
    fn source(text: &str) -> String {
        text.replace("#[cmd", concat!("#[tauri", "::command"))
            .replace("traced_lock(", concat!("lock", "_traced("))
    }

    #[test]
    fn the_audit_flags_every_synchronous_command_spelling_and_accepts_async_fns() {
        let path = Path::new("example.rs");
        let audit = |text: &str| audit_source(path, &source(text));
        let flagged = |line: usize, name: &str, why: &str| {
            vec![format!("example.rs:{line}: fn {name} {why}")]
        };
        for (text, expected) in [
            (
                "#[cmd]\npub fn checkout_draft_put(db: State<'_, DbState>) -> Result<(), String> {}\n",
                flagged(1, "checkout_draft_put", MAIN_THREAD),
            ),
            ("# [tauri::command] pub fn spaced() {}\n", flagged(1, "spaced", MAIN_THREAD)),
            (
                "#[tauri :: command] pub fn spaced_path() {}\n",
                flagged(1, "spaced_path", MAIN_THREAD),
            ),
            (
                "#[\n    tauri::command\n] pub fn split() {}\n",
                flagged(1, "split", MAIN_THREAD),
            ),
            (
                "#[cmd(rename_all = \"snake_case\")]\n/// docs\n#[allow(clippy::too_many_arguments)]\n\npub(crate) fn plain() {}\n",
                flagged(1, "plain", MAIN_THREAD),
            ),
            (
                "mod inner {\n    #[cmd]\n    pub fn nested() {}\n}\n",
                flagged(2, "nested", MAIN_THREAD),
            ),
            (
                "impl Example {\n    #[cmd]\n    pub fn method(&self) {}\n}\n",
                flagged(2, "method", MAIN_THREAD),
            ),
            // `(async)` is recognised, also split across lines, and still
            // rejected: the body would park a runtime worker.
            (
                "#[cmd(async)]\npub fn moved() -> Result<(), String> {}\n",
                flagged(1, "moved", RUNTIME_WORKER),
            ),
            (
                "#[cmd(rename_all = \"snake_case\", async)]\npub fn moved() {}\n",
                flagged(1, "moved", RUNTIME_WORKER),
            ),
            (
                "#[cmd(\n    async\n)]\npub fn moved() {}\n",
                flagged(1, "moved", RUNTIME_WORKER),
            ),
        ] {
            let found = audit(text);
            assert_eq!(found.offenders, expected, "{text}");
            assert_eq!(found.commands, 1, "{text}");
        }
        for (text, commands) in [
            (
                "#[cmd]\npub async fn already() -> Result<(), String> {}\n",
                1,
            ),
            ("#[cmd]\n// note\npub(crate) async fn already() {}\n", 1),
            ("#[cmd(async)]\npub async fn redundant() {}\n", 1),
            ("// #[cmd]\npub fn helper() {}\n", 0),
            ("/* #[cmd] */\npub fn helper() {}\n", 0),
            ("const TEXT: &str = \"#[cmd]\";\npub fn helper() {}\n", 0),
        ] {
            let found = audit(text);
            assert!(found.offenders.is_empty(), "{text}: {:?}", found.offenders);
            assert_eq!(found.commands, commands, "{text}");
        }
    }
}

#[cfg(test)]
mod destructive_recovery_ordering_tests {
    use super::{
        database_clear_operational_data_inner_with_recovery, database_reset_inner_with_recovery,
    };

    const DIAGNOSTIC_REPAIR_AES_KEY: &str = "diagnostic-preserved-aes-key";
    const DIAGNOSTIC_REPAIR_ENTITLEMENT: &str = "diagnostic-preserved-entitlement";

    fn install_configured_repair_scope() -> crate::tests::fake_keyring::Guard {
        let scope = serde_json::json!({
            "version": 1,
            "organization_id": "11111111-1111-4111-8111-111111111111",
            "branch_id": "22222222-2222-4222-8222-222222222222",
            "terminal_id": "diagnostic-terminal",
            "scope_token": "33333333-3333-4333-8333-333333333333",
            "scope_epoch": 4,
            "transition_pending": false,
            "reset_pending": false,
            "offline_terminal_token": null,
            "offline_sequence_lease_start": null,
            "offline_sequence_lease_end": null
        });
        crate::tests::fake_keyring::install_seeded([
            ("organization_id", "11111111-1111-4111-8111-111111111111"),
            ("branch_id", "22222222-2222-4222-8222-222222222222"),
            ("terminal_id", "diagnostic-terminal"),
            (
                crate::storage::KEY_REPAIR_SCOPE_V1,
                scope.to_string().as_str(),
            ),
            (
                crate::storage::KEY_REPAIR_QUEUE_AES_KEY_V1,
                DIAGNOSTIC_REPAIR_AES_KEY,
            ),
            (
                crate::storage::KEY_REPAIR_ENTITLEMENT_V1,
                DIAGNOSTIC_REPAIR_ENTITLEMENT,
            ),
        ])
    }

    fn seeded_destructive_database() -> crate::tests::harness::TestDb {
        let database = crate::tests::harness::TestDb::open();
        let connection = database
            .state
            .conn
            .lock()
            .expect("lock diagnostic clear fixture");
        connection
            .execute_batch(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status,
                     sync_status, created_at, updated_at
                 ) VALUES (
                     'diagnostic-order', '[]', 2.0, 200, 'pending', 'pending',
                     datetime('now'), datetime('now')
                 );
                 INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, retry_delay_ms, module_type, conflict_strategy,
                     version, repair_aggregate_id, status
                 ) VALUES (
                     'diagnostic-repair-operation', 'repairs', 'diagnostic-repair',
                     'INSERT', 'opaque', '11111111-1111-4111-8111-111111111111',
                     datetime('now'), 1000,
                     'repairs', 'manual', 0, 'diagnostic-repair', 'pending'
                 );",
            )
            .expect("seed diagnostic destructive rows");
        drop(connection);
        database
    }

    fn assert_destructive_rows_preserved(database: &crate::tests::harness::TestDb) {
        let connection = database
            .state
            .conn
            .lock()
            .expect("inspect diagnostic clear fixture");
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM orders", [], |row| row
                    .get::<_, i64>(0))
                .expect("count diagnostic orders"),
            1
        );
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("count diagnostic repair queue"),
            1
        );
        drop(connection);
        assert_eq!(
            crate::storage::get_credential(crate::storage::KEY_REPAIR_QUEUE_AES_KEY_V1).as_deref(),
            Some(DIAGNOSTIC_REPAIR_AES_KEY)
        );
        assert_eq!(
            crate::storage::get_credential(crate::storage::KEY_REPAIR_ENTITLEMENT_V1).as_deref(),
            Some(DIAGNOSTIC_REPAIR_ENTITLEMENT)
        );
    }

    #[test]
    #[serial_test::serial]
    fn diagnostic_snapshot_precedes_repair_arming_and_skips_cannot_clear() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = install_configured_repair_scope();
        let database = seeded_destructive_database();
        database
            .state
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE orders SET sync_status='synced'", [])
            .unwrap();
        let error = database_reset_inner_with_recovery(&database.state, |_, _| {
            assert!(!crate::repairs::operational_clear_transition_pending().unwrap());
            Ok(crate::recovery::DestructiveSnapshotDecision::SkippedNativeRepairState)
        })
        .unwrap_err();
        assert_eq!(error, "SNAPSHOT_FAILED");
        assert_destructive_rows_preserved(&database);
        assert!(!crate::repairs::operational_clear_transition_pending().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn late_money_cancels_diagnostic_clear_and_reopens_the_binding() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = install_configured_repair_scope();
        crate::repairs::latch_startup_repair_maintenance_failure();
        let database = seeded_destructive_database();
        let db = &database.state;
        db.conn
            .lock()
            .unwrap()
            .execute("UPDATE orders SET sync_status = 'synced'", [])
            .unwrap();
        let error = database_clear_operational_data_inner_with_recovery(db, |_, _| {
            crate::db::BEFORE_WRITE_ADMISSION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(|conn| {
                    conn.execute("UPDATE orders SET sync_status = 'pending'", [])
                        .unwrap();
                }));
            });
            Ok(crate::recovery::DestructiveSnapshotDecision::Created)
        })
        .unwrap_err();
        assert_eq!(error, "UNSYNCED_QUEUE");
        assert_destructive_rows_preserved(&database);
        assert!(!crate::repairs::operational_clear_transition_pending().unwrap());
        drop(crate::repairs::acquire_terminal_binding_lease().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn failed_clear_undo_still_reports_unsent_money() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = install_configured_repair_scope();
        let database = seeded_destructive_database();
        let error = database_reset_inner_with_recovery(&database.state, |_, _| {
            crate::tests::fake_keyring::after_next_write(
                crate::storage::KEY_REPAIR_SCOPE_V1,
                || {
                    crate::tests::fake_keyring::fail_writes_for(
                        crate::storage::KEY_REPAIR_SCOPE_V1,
                        "scope restore failed",
                    );
                },
            );
            Ok(crate::recovery::DestructiveSnapshotDecision::Created)
        })
        .unwrap_err();
        assert_eq!(error, "UNSYNCED_QUEUE");
        assert_destructive_rows_preserved(&database);
        assert!(crate::repairs::operational_clear_transition_pending().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn diagnostic_sql_failure_rolls_back_repairs_and_the_binding_together() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = install_configured_repair_scope();
        let database = seeded_destructive_database();
        database
            .state
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "UPDATE orders SET sync_status = 'synced';
                 CREATE TRIGGER refuse_clear BEFORE DELETE ON orders
                 BEGIN SELECT RAISE(ABORT, 'injected order clear failure'); END;",
            )
            .unwrap();
        let error = database_reset_inner_with_recovery(&database.state, |_, _| {
            Ok(crate::recovery::DestructiveSnapshotDecision::Created)
        })
        .unwrap_err();
        assert!(error.contains("injected order clear failure"));
        assert_destructive_rows_preserved(&database);
        assert!(!crate::repairs::operational_clear_transition_pending().unwrap());
        drop(crate::repairs::acquire_terminal_binding_lease().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn database_reset_stops_before_any_purge_when_recovery_preflight_fails() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = install_configured_repair_scope();
        let database = seeded_destructive_database();

        let error = database_reset_inner_with_recovery(&database.state, |_, _| {
            Err("injected diagnostic reset snapshot failure".to_string())
        })
        .expect_err("diagnostic reset must fail before purge");

        assert!(error.contains("injected diagnostic reset snapshot failure"));
        assert_destructive_rows_preserved(&database);
    }

    #[test]
    #[serial_test::serial]
    fn database_clear_operational_data_stops_before_any_purge_when_recovery_preflight_fails() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = install_configured_repair_scope();
        let database = seeded_destructive_database();

        let error = database_clear_operational_data_inner_with_recovery(&database.state, |_, _| {
            Err("injected diagnostic clear snapshot failure".to_string())
        })
        .expect_err("diagnostic clear must fail before purge");

        assert!(error.contains("injected diagnostic clear snapshot failure"));
        assert_destructive_rows_preserved(&database);
    }
}

#[cfg(test)]
mod dto_tests {
    use super::{
        parse_diagnostic_fix_driver_payload, parse_diagnostics_export_health_view,
        parse_diagnostics_export_payload, parse_diagnostics_open_export_dir_payload,
    };

    #[test]
    fn parse_diagnostics_export_health_view_reads_the_optional_snapshot() {
        let view =
            serde_json::json!({ "state": "needs_attention", "issues": ["fiscal_queue_not_empty"] });
        assert_eq!(
            parse_diagnostics_export_health_view(&Some(serde_json::json!({
                "redactSensitive": true,
                "healthView": view.clone(),
            }))),
            Some(view)
        );
        assert_eq!(
            parse_diagnostics_export_health_view(&Some(
                serde_json::json!({ "redactSensitive": true })
            )),
            None
        );
        assert_eq!(
            parse_diagnostics_export_health_view(&Some(serde_json::json!({ "healthView": null }))),
            None
        );
        assert_eq!(
            parse_diagnostics_export_health_view(&Some(serde_json::json!(true))),
            None
        );
        assert_eq!(parse_diagnostics_export_health_view(&None), None);
        // Only an object is a snapshot (Android keeps only records too).
        for not_a_snapshot in [
            serde_json::json!("needs_attention"),
            serde_json::json!(["fiscal_queue_not_empty"]),
            serde_json::json!(42),
        ] {
            assert_eq!(
                parse_diagnostics_export_health_view(&Some(serde_json::json!({
                    "healthView": not_a_snapshot,
                }))),
                None
            );
        }
    }

    /// The payload the renderer's Health view export sends (ipc-adapter
    /// buildDiagnosticsExportArgs): both options and the snapshot come out of
    /// the same `arg0`, so health_view.json gets what the operator saw.
    #[test]
    fn the_health_view_export_payload_carries_options_and_the_snapshot() {
        let view = serde_json::json!({
            "format": "thesmall-pos-health-view-v1",
            "platform": "windows",
            "source": "health_modal",
            "availability": "ready",
            "state": "attention",
            "issues": [{ "code": "fiscal_queue_not_empty", "severity": "critical", "status": "blocking" }],
            "closeout": { "status": "not_collected" },
            "counts": { "parityPending": 2 },
        });
        let arg0 = Some(serde_json::json!({
            "includeLogs": true,
            "redactSensitive": true,
            "healthView": view.clone(),
        }));

        let options = parse_diagnostics_export_payload(arg0.clone());
        assert!(options.include_logs);
        assert!(options.redact_sensitive);
        assert_eq!(parse_diagnostics_export_health_view(&arg0), Some(view));
    }

    #[test]
    fn parse_diagnostics_export_payload_supports_defaults_and_bool_legacy_form() {
        let defaults = parse_diagnostics_export_payload(None);
        let from_bool = parse_diagnostics_export_payload(Some(serde_json::json!(false)));

        assert!(defaults.include_logs);
        assert!(defaults.redact_sensitive);
        assert!(!from_bool.include_logs);
        assert!(from_bool.redact_sensitive);
    }

    #[test]
    fn parse_diagnostics_export_payload_supports_object_aliases() {
        let parsed = parse_diagnostics_export_payload(Some(serde_json::json!({
            "includeLogs": false,
            "redactSensitive": true
        })));

        assert!(!parsed.include_logs);
        assert!(parsed.redact_sensitive);
    }

    /// Review 30/09/2026: the export command could be asked for (and
    /// defaulted to) an unredacted bundle.
    #[test]
    fn the_export_command_never_turns_redaction_off() {
        for arg0 in [
            None,
            Some(serde_json::json!(true)),
            Some(serde_json::json!({ "redactSensitive": false })),
            Some(serde_json::json!({ "redact_sensitive": false, "includeLogs": true })),
            Some(serde_json::json!({ "redacted": false })),
        ] {
            assert!(
                parse_diagnostics_export_payload(arg0.clone()).redact_sensitive,
                "{arg0:?}"
            );
        }
    }

    #[test]
    fn parse_diagnostics_open_export_dir_payload_supports_string_and_object() {
        let from_string = parse_diagnostics_open_export_dir_payload(Some(serde_json::json!(
            "C:/app/diag/bundle.zip"
        )))
        .expect("string path should parse");
        let from_object = parse_diagnostics_open_export_dir_payload(Some(serde_json::json!({
            "path": "C:/app/diag/bundle.zip"
        })))
        .expect("object path should parse");

        assert_eq!(from_string, "C:/app/diag/bundle.zip");
        assert_eq!(from_object, "C:/app/diag/bundle.zip");
    }

    #[test]
    fn parse_diagnostics_open_export_dir_payload_rejects_missing() {
        let err = parse_diagnostics_open_export_dir_payload(Some(serde_json::json!({})))
            .expect_err("missing path should fail");
        assert!(err.contains("Missing diagnostics export path"));
    }

    #[test]
    fn parse_diagnostic_fix_driver_payload_supports_string_and_object() {
        let from_string = parse_diagnostic_fix_driver_payload(Some(serde_json::json!("driver-1")))
            .expect("string payload should parse");
        let from_object = parse_diagnostic_fix_driver_payload(Some(serde_json::json!({
            "driverId": "driver-2"
        })))
        .expect("object payload should parse");

        assert_eq!(from_string, "driver-1");
        assert_eq!(from_object, "driver-2");
    }
}
