use serde_json::Value;
use tauri::{Emitter, Manager};

use crate::database_lock::run_blocking_command;
use crate::{api, auth, core_helpers, db, storage};

fn parse_permission_payload(arg0: Option<Value>) -> Option<String> {
    let payload = arg0?;

    match payload {
        Value::String(permission) => {
            let trimmed = permission.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Object(map) => ["permission", "name", "key", "arg0"]
            .iter()
            .find_map(|key| map.get(*key).and_then(|v| v.as_str()))
            .and_then(|permission| {
                let trimmed = permission.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }),
        _ => None,
    }
}

fn parse_permissions_payload(arg0: Option<Value>) -> Vec<String> {
    fn normalize_vec(values: Vec<Value>) -> Vec<String> {
        values
            .into_iter()
            .filter_map(|value| value.as_str().map(|s| s.trim().to_string()))
            .filter(|value| !value.is_empty())
            .collect()
    }

    match arg0 {
        Some(Value::Array(values)) => normalize_vec(values),
        Some(Value::String(permission)) => {
            let trimmed = permission.trim();
            if trimmed.is_empty() {
                vec![]
            } else {
                vec![trimmed.to_string()]
            }
        }
        Some(Value::Object(map)) => {
            if let Some(array) = map
                .get("permissions")
                .or_else(|| map.get("scopes"))
                .or_else(|| map.get("list"))
                .and_then(|v| v.as_array())
            {
                return normalize_vec(array.clone());
            }

            if let Some(permission) = parse_permission_payload(Some(Value::Object(map.clone()))) {
                return vec![permission];
            }

            vec![]
        }
        _ => vec![],
    }
}

#[tauri::command]
pub async fn auth_login(arg0: Option<Value>, app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("auth_login", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<auth::AuthState>();
        let result = auth::login(arg0, &db, &auth_state);
        if result.is_ok() {
            // Refresh the fiscal-active verdict on the next sync pass after a
            // login, like Android's post-login fiscal status check.
            crate::fiscal::status::mark_due();
        }
        result
    })
    .await
}

fn clear_persisted_staff_session() -> Result<(), String> {
    storage::session_clear().inspect_err(|_| {
        let _ = crate::repairs::latch_startup_access_pending();
    })
}

pub(crate) fn logout_staff_session(auth_state: &auth::AuthState) -> Result<(), String> {
    let cleared = clear_persisted_staff_session();
    auth::logout(auth_state);
    cleared
}

#[tauri::command]
pub async fn auth_logout(
    auth_state: tauri::State<'_, auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let actor_clear = logout_staff_session(&auth_state);
    // Remote support no longer acts for anyone on shift here (1.4.143).
    let hosted = crate::main_thread::shared();
    let _ = run_blocking_command("auth_logout_hosted_sessions", move || {
        let db = hosted.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|_| "DB_LOCK".to_string())?;
        crate::hosted_staff_sessions::forget_on_shift(&conn);
        Ok::<_, String>(())
    })
    .await;
    let _ = app.emit("session_timeout", serde_json::json!({ "reason": "logout" }));
    actor_clear
}

// -- Secure session blob (Wave 1 C6) -----------------------------------------
//
// The renderer used to persist the authenticated session (including
// `sessionId`, `staffId`, `branchId`, `organizationId`) to plain
// `localStorage`. That placed a live credential in renderer-accessible
// storage, where any script in the JS context could read it. These three
// commands route the blob through the OS keyring via `storage.rs` so the
// cleartext only exists in the JS heap at the moment of hydration.
//
// The blob is opaque to Rust: the renderer serialises its own shape with
// `JSON.stringify` and re-parses on retrieval. Validation of the session
// (e.g. expiry) is the renderer's job — Rust only guards durability and
// at-rest protection.

#[tauri::command]
pub async fn auth_secure_session_get() -> Result<Option<String>, String> {
    Ok(storage::session_get())
}

#[tauri::command]
pub async fn auth_secure_session_set(arg0: Option<Value>) -> Result<(), String> {
    let payload = arg0.ok_or_else(|| "Missing session payload".to_string())?;
    let raw = match payload {
        Value::String(s) => s,
        // Allow callers that forgot to stringify — serialise on the Rust
        // side. We still store as a string so the get() round-trip is
        // stable.
        other => serde_json::to_string(&other)
            .map_err(|e| format!("session payload serialisation failed: {e}"))?,
    };
    storage::session_set(&raw)
}

#[tauri::command]
pub async fn auth_secure_session_clear() -> Result<(), String> {
    clear_persisted_staff_session()
}

/// The stored sign-in did not outlive the last run of the till: the start-up
/// check found it invalid. Never a sign-out, which is `auth_logout` and
/// `auth_secure_session_clear`.
#[tauri::command]
pub async fn auth_secure_session_expire() -> Result<(), String> {
    run_blocking_command("auth_secure_session_expire", || {
        expire_stored_sign_in(&crate::main_thread::state::<db::DbState>())
    })
    .await
}

/// Reads the shift before the session lock, which is never taken under `conn`.
pub(crate) fn expire_stored_sign_in(db: &db::DbState) -> Result<(), String> {
    let on_shift = match db.conn.lock() {
        Ok(conn) => super::repairs::repair_right_holder_on_shift_in(&conn),
        Err(_) => None,
    };
    storage::session_expire(on_shift.as_deref()).inspect_err(|_| {
        let _ = crate::repairs::latch_startup_access_pending();
    })
}

#[tauri::command]
pub async fn auth_get_current_session(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<Value, String> {
    Ok(auth::get_session_json(&auth_state, &db))
}

#[tauri::command]
pub async fn auth_validate_session(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<Value, String> {
    Ok(auth::validate_session(&auth_state, &db))
}

#[tauri::command]
pub async fn auth_has_permission(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<bool, String> {
    let permission = parse_permission_payload(arg0);
    Ok(auth::has_permission(
        &auth_state,
        &db,
        permission.as_deref(),
    ))
}

#[tauri::command]
pub async fn auth_get_session_stats(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<Value, String> {
    Ok(auth::get_session_stats(&auth_state, &db))
}

#[tauri::command]
pub async fn auth_manager_approval_available(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    refresh_approval_directory(&db).await;
    auth::manager_approval_availability(arg0, &db)
}

/// Both the prompt and confirmation use the current directory when reachable;
/// offline, use its stored copy. Neither waits more than five seconds to refresh.
async fn refresh_approval_directory(db: &db::DbState) {
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        auth::refresh_staff_auth_directory(db, None),
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::debug!(error = %error, "Staff directory refresh before a manager approval failed")
        }
        Err(_) => tracing::debug!("Staff directory refresh before a manager approval timed out"),
    }
}

#[tauri::command]
pub async fn auth_confirm_privileged_action(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<Value, auth::PrivilegedActionError> {
    // A manager's approval is checked against the store's current staff
    // permissions when the till is online (as Android does); offline, the
    // last synced directory decides. Bounded: never holds the approval up.
    if auth::confirmation_asks_manager_approval(arg0.as_ref()) {
        refresh_approval_directory(&db).await;
    }
    let result = auth::confirm_privileged_action(arg0, &db, &auth_state)?;
    if let Some(expires_at) = result["sessionRenewedUntil"].as_str() {
        let _ = app.emit(
            "app-login-renewed",
            serde_json::json!({
                "sessionId": result["sessionId"], "expiresAt": expires_at
            }),
        );
    }
    Ok(result)
}

#[tauri::command]
pub async fn auth_setup_pin(arg0: Option<Value>, app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("auth_setup_pin", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<auth::AuthState>();
        // Security hardening: once an admin PIN is set, require an active admin
        // session before allowing PIN reset/overwrite — UNLESS the admin has
        // remotely triggered a PIN reset (pin_reset_required flag). In that case
        // the user is on the login screen with no session and must be allowed to
        // set a new PIN to break the deadlock.
        let (has_admin_pin, pin_reset_required) = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let has_pin = db::get_setting(&conn, "staff", "admin_pin_hash").is_some();
            let reset_flag = db::get_setting(&conn, "terminal", "pin_reset_required")
                .map(|v| v == "true")
                .unwrap_or(false);
            (has_pin, reset_flag)
        };
        if has_admin_pin && !pin_reset_required {
            let session = auth::get_session_json(&auth_state, &db);
            let role_name = session
                .get("role")
                .and_then(|r| r.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if role_name != "admin" {
                return Err("Unauthorized: active admin session required to change PIN".into());
            }
        }
        let result = auth::setup_pin(arg0, &db)?;

        // Fire-and-forget: acknowledge PIN reset to admin server so the remote
        // pos_configurations flag doesn't re-sync as true on next settings fetch.
        tokio::spawn(async move {
            let Some(api_key) = storage::get_credential("pos_api_key") else {
                return;
            };
            let Some(admin_url) = storage::get_credential("admin_dashboard_url") else {
                return;
            };
            let Some(terminal_id) = storage::get_credential("terminal_id") else {
                return;
            };

            // Wave 1 C3: validate terminal_id shape before path interpolation.
            // Same rationale as commands/api_bridge.rs (C2). Because this runs
            // in a detached fire-and-forget tokio::spawn, a validation failure
            // is logged at warn! and the ack is skipped — the server will
            // re-send the pin_reset_required flag on the next settings fetch,
            // giving us another chance if the keyring is later repaired.
            let Ok(terminal_id) = core_helpers::validate_terminal_id_path_safe(&terminal_id) else {
                tracing::warn!(
                    "Skipping PIN-reset ack: terminal_id in keyring failed UUID validation"
                );
                return;
            };
            let path = format!("/api/pos/settings/{terminal_id}");
            let body = serde_json::json!({
                "settings": { "terminal": { "pin_reset_required": false } }
            });
            match api::fetch_from_admin(&admin_url, &api_key, &path, "POST", Some(body)).await {
                Ok(_) => tracing::info!("PIN reset acknowledged to admin server"),
                Err(e) => tracing::warn!("Failed to ack PIN reset to admin (non-fatal): {e}"),
            }
        });

        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn staff_auth_authenticate_pin(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("staff_auth_authenticate_pin", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<auth::AuthState>();
        // staff_auth:authenticate-pin uses the same login logic
        auth::login(arg0, &db, &auth_state)
    })
    .await
}

#[tauri::command]
pub async fn staff_auth_verify_check_in_pin(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    // The server decides; this till checks the PIN only when it cannot be
    // reached (auth::verify_staff_check_in_pin).
    auth::verify_staff_check_in_pin(arg0, &db).await
}

/// staff-auth:refresh-directory — fetch the staff directory (with
/// currentShift data) from the admin dashboard and persist it into the
/// local staff_auth_cache. Caller can optionally override branch_id via
/// `{ branchId: "..." }`; otherwise it's resolved from the keyring.
#[tauri::command]
pub async fn staff_auth_refresh_directory(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    let branch_override = arg0
        .as_ref()
        .and_then(|v| v.get("branchId").or_else(|| v.get("branch_id")))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    auth::refresh_staff_auth_directory(&db, branch_override.as_deref()).await
}

#[tauri::command]
pub async fn staff_auth_get_session(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<Value, String> {
    Ok(auth::get_session_json(&auth_state, &db))
}

#[tauri::command]
pub async fn staff_auth_get_current(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<Value, String> {
    Ok(auth::get_current_user(&auth_state, &db))
}

#[tauri::command]
pub async fn staff_auth_has_permission(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<bool, String> {
    let permission = parse_permission_payload(arg0);
    Ok(auth::has_permission(
        &auth_state,
        &db,
        permission.as_deref(),
    ))
}

#[tauri::command]
pub async fn staff_auth_has_any_permission(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<bool, String> {
    let permissions = parse_permissions_payload(arg0);
    let permissions_ref = if permissions.is_empty() {
        None
    } else {
        Some(permissions.as_slice())
    };
    Ok(auth::has_any_permission(&auth_state, &db, permissions_ref))
}

#[tauri::command]
pub async fn staff_auth_logout(
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<(), String> {
    logout_staff_session(&auth_state)
}

#[tauri::command]
pub async fn staff_auth_validate_session(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<Value, String> {
    Ok(auth::validate_session(&auth_state, &db))
}

#[tauri::command]
pub async fn staff_auth_track_activity(
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, auth::AuthState>,
) -> Result<(), String> {
    auth::track_activity(&auth_state, &db);
    Ok(())
}

#[cfg(test)]
mod dto_tests {
    use super::{parse_permission_payload, parse_permissions_payload};

    #[test]
    fn parse_permission_payload_supports_string_and_object() {
        let from_string = parse_permission_payload(Some(serde_json::json!("orders.view")));
        let from_object = parse_permission_payload(Some(serde_json::json!({
            "permission": "orders.edit"
        })));
        let from_alias = parse_permission_payload(Some(serde_json::json!({
            "name": "reports.view"
        })));

        assert_eq!(from_string.as_deref(), Some("orders.view"));
        assert_eq!(from_object.as_deref(), Some("orders.edit"));
        assert_eq!(from_alias.as_deref(), Some("reports.view"));
    }

    #[test]
    fn parse_permissions_payload_supports_array_and_object_aliases() {
        let from_array = parse_permissions_payload(Some(serde_json::json!([
            "orders.view",
            "  ",
            "orders.edit"
        ])));
        let from_object = parse_permissions_payload(Some(serde_json::json!({
            "permissions": ["inventory.view", "inventory.edit"]
        })));
        let from_single = parse_permissions_payload(Some(serde_json::json!({
            "permission": "shifts.view"
        })));

        assert_eq!(from_array, vec!["orders.view", "orders.edit"]);
        assert_eq!(from_object, vec!["inventory.view", "inventory.edit"]);
        assert_eq!(from_single, vec!["shifts.view"]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn secure_session_clear_removes_native_repair_actor() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            (
                crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1,
                "native-actor-sentinel",
            ),
            ("pos_session", "renderer-session-sentinel"),
        ]);

        super::auth_secure_session_clear()
            .await
            .expect("secure clear is fail-closed and complete");
        assert!(
            crate::storage::get_credential(crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1,)
                .is_none()
        );
        assert!(crate::storage::session_get_strict().unwrap().is_none());
    }
}
