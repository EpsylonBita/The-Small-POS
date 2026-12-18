use chrono::{TimeZone, Utc};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

use crate::{db, storage, MODULE_CACHE_FILE};

/// Lowercase hex of `bytes`, e.g. a SHA-256 digest. sha2 0.11 digests are
/// `hybrid_array::Array`s, which do not implement `LowerHex`.
pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn payload_arg0_as_string(
    arg0: Option<serde_json::Value>,
    keys: &[&str],
) -> Option<String> {
    match arg0 {
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Some(serde_json::Value::Object(obj)) => {
            let payload = serde_json::Value::Object(obj);
            crate::value_str(&payload, keys)
        }
        _ => None,
    }
}

pub(crate) fn build_admin_query(path: &str, options: Option<&serde_json::Value>) -> String {
    // Wave 11 Item 7 deferred follow-up: the prior implementation used a
    // hand-rolled `.replace()` chain that only encoded 7 specific characters
    // (`% & = space + ? #`). It missed every other reserved character RFC 3986
    // requires (`< > " ' { }`, etc.) and any non-ASCII UTF-8 byte. Switching
    // to `url::form_urlencoded::Serializer` gives proper application/
    // x-www-form-urlencoded encoding for every byte, including UTF-8.
    //
    // Behavioural delta: spaces are now encoded as `+` (form-encoding
    // standard) instead of `%20`. Both decode to a literal space on any
    // RFC-compliant server (the admin dashboard uses Next.js URL parsing,
    // which handles both). Reserved chars `& = + ?` are still percent-
    // encoded to `%26 %3D %2B %3F` exactly as before.
    let mut query: Vec<(String, String)> = Vec::new();
    if let Some(serde_json::Value::Object(map)) = options {
        for (k, v) in map {
            if v.is_null() {
                continue;
            }
            let sval = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Bool(b) => b.to_string(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => v.to_string(),
            };
            if !sval.is_empty() {
                query.push((k.clone(), sval));
            }
        }
    }
    if query.is_empty() {
        return path.to_string();
    }

    let serialized = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish();

    let mut out = String::from(path);
    out.push('?');
    out.push_str(&serialized);
    out
}

/// Reject any `terminal_id` value that cannot be safely interpolated into
/// a URL path segment.
///
/// Today `terminal_id` is read from the OS keyring and interpolated
/// directly into admin-API paths like `/api/pos/settings/{terminal_id}`
/// (see `commands::api_bridge`, `commands::auth`). If the stored value
/// ever contains `/`, `..`, `?`, `#`, `%2F`, or any control byte, that
/// path can escape the allowlist enforced by `validate_admin_api_path`.
///
/// This validator enforces the canonical UUID shape (8-4-4-4-12 hex
/// digits with hyphens at fixed positions) because that is the only
/// shape the onboarding/provisioning pipeline ever writes. Strict shape
/// check also rejects path-reserved characters implicitly — every
/// disallowed byte fails the hex-digit rule.
///
/// Returns the input slice on success so call sites can thread it into
/// `format!` without an extra borrow.
#[allow(dead_code)] // Added ahead of consumers; see Wave 1 (C2, C3, C15).
pub(crate) fn validate_terminal_id_path_safe(s: &str) -> Result<&str, String> {
    if s.is_empty() {
        return Err("terminal_id must not be empty".into());
    }
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return Err(format!(
            "terminal_id must be a 36-character UUID, got {} chars",
            bytes.len()
        ));
    }
    for (i, &b) in bytes.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if b != b'-' {
                    return Err(format!(
                        "terminal_id: expected '-' at position {i}, found {:?}",
                        b as char
                    ));
                }
            }
            _ => {
                if !b.is_ascii_hexdigit() {
                    return Err(format!(
                        "terminal_id: non-hex char at position {i}: {:?}",
                        b as char
                    ));
                }
            }
        }
    }
    Ok(s)
}

pub(crate) fn validate_admin_api_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Missing API path".into());
    }

    // Reject null bytes, backslashes, and control characters.
    if path.bytes().any(|b| b == 0 || b == b'\\' || b < 0x20) {
        return Err("Invalid characters in API path".into());
    }

    // Decode percent-encoded sequences and re-validate against traversal.
    // Manual decode to avoid adding a crate dependency.
    let decoded = percent_decode_simple(path);

    if decoded.contains("..") {
        return Err("Invalid API path".into());
    }
    if decoded.bytes().any(|b| b == 0 || b == b'\\' || b < 0x20) {
        return Err("Invalid characters in API path (encoded)".into());
    }

    if path.starts_with("http://") || path.starts_with("https://") {
        return Err("Absolute URLs are not allowed".into());
    }
    if !path.starts_with("/api/") {
        return Err("Only /api/* paths are allowed".into());
    }
    let allowed_prefixes = ["/api/pos/", "/api/health", "/api/menu/combos/"];
    if allowed_prefixes.iter().any(|p| path.starts_with(p)) {
        return Ok(());
    }
    Err("Path is outside the POS/admin allowlist".into())
}

/// Simple percent-decode: replaces `%XX` sequences with the decoded byte.
/// Does not handle `+` as space (not needed for path validation).
fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn normalize_status_for_storage(status: &str) -> String {
    match status.trim().to_lowercase().as_str() {
        "approved" => "confirmed".to_string(),
        "declined" | "rejected" => "cancelled".to_string(),
        "canceled" => "cancelled".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn can_transition_locally(from_status: &str, to_status: &str) -> bool {
    let from = normalize_status_for_storage(from_status);
    let to = normalize_status_for_storage(to_status);

    if from.is_empty() || to.is_empty() {
        return false;
    }

    if from == to {
        return true;
    }

    match from.as_str() {
        "pending" => matches!(
            to.as_str(),
            "confirmed"
                | "preparing"
                | "ready"
                | "out_for_delivery"
                | "delivered"
                | "completed"
                | "cancelled"
        ),
        "confirmed" => matches!(
            to.as_str(),
            "preparing" | "ready" | "out_for_delivery" | "delivered" | "completed" | "cancelled"
        ),
        "preparing" => matches!(
            to.as_str(),
            "ready" | "out_for_delivery" | "delivered" | "completed" | "cancelled"
        ),
        "ready" => matches!(
            to.as_str(),
            "out_for_delivery" | "delivered" | "completed" | "cancelled"
        ),
        "out_for_delivery" => matches!(to.as_str(), "delivered" | "completed" | "cancelled"),
        // A supervisor RESET is an explicit correction path: it reopens the
        // order in the active queue and the dedicated reset command also
        // removes any driver ownership/earning atomically.
        "delivered" => matches!(
            to.as_str(),
            "pending" | "completed" | "cancelled" | "refunded"
        ),
        // Completion history supports explicit return-and-cancel corrections.
        // The mutation layer still requires original money to be returned first.
        "completed" => matches!(to.as_str(), "pending" | "cancelled" | "refunded"),
        "cancelled" => to == "pending",
        _ => false,
    }
}

fn module_cache_path(db: &db::DbState) -> PathBuf {
    module_cache_path_for_identity(
        &db.db_path,
        &crate::commands::modules::current_module_identity(db),
    )
}

fn module_cache_path_for_identity(
    db_path: &std::path::Path,
    identity: &(String, String, String, String),
) -> PathBuf {
    let digest = Sha256::digest(serde_json::to_vec(identity).unwrap_or_default());
    let filename = format!("store-v3-{}-{MODULE_CACHE_FILE}", lower_hex(&digest));
    db_path
        .parent()
        .map(|p| p.join(&filename))
        .unwrap_or_else(|| PathBuf::from(&filename))
}

fn read_module_cache_file(path: &std::path::Path) -> Result<serde_json::Value, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read module cache: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse module cache: {e}"))
}

pub(crate) fn read_module_cache(db: &db::DbState) -> Result<serde_json::Value, String> {
    let identity = crate::commands::modules::current_module_identity(db);
    let path = module_cache_path_for_identity(&db.db_path, &identity);
    let cache = read_module_cache_file(&path)?;
    if crate::commands::modules::current_module_identity(db) != identity {
        return Err("MODULE_SCOPE_CHANGED".to_string());
    }
    let (org, branch, terminal, origin) = identity;
    if !crate::commands::modules::cache_identity_matches(&cache, &org, &branch, &terminal, &origin)
    {
        return Err("MODULE_AUTHORITATIVE_SYNC_REQUIRED".to_string());
    }
    Ok(cache)
}

/// Read the cache named by the terminal scope and the support transport's origin.
pub(crate) fn read_module_cache_for_support(
    db_path: &std::path::Path,
    organization_id: &str,
    branch_id: &str,
    terminal_id: &str,
    admin_origin: &str,
) -> Option<serde_json::Value> {
    let identity = (
        organization_id.to_owned(),
        branch_id.to_owned(),
        terminal_id.to_owned(),
        admin_origin.to_owned(),
    );
    let cache = read_module_cache_file(&module_cache_path_for_identity(db_path, &identity)).ok()?;
    crate::commands::modules::cache_identity_matches(
        &cache,
        organization_id,
        branch_id,
        terminal_id,
        admin_origin,
    )
    .then_some(cache)
}

pub(crate) fn invalidate_module_cache(db: &db::DbState) -> Result<(), String> {
    match std::fs::remove_file(module_cache_path(db)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("invalidate module cache: {error}")),
    }
}

pub(crate) fn write_module_cache(
    db: &db::DbState,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let identity = crate::commands::modules::current_module_identity(db);
    let (org, branch, terminal, origin) = &identity;
    if !crate::commands::modules::cache_identity_matches(payload, &org, &branch, &terminal, &origin)
    {
        return Err("MODULE_SCOPE_CHANGED".to_string());
    }
    let path = module_cache_path_for_identity(&db.db_path, &identity);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create cache dir: {e}"))?;
    }
    let text =
        serde_json::to_string_pretty(payload).map_err(|e| format!("serialize cache: {e}"))?;
    std::fs::write(path, text).map_err(|e| format!("write module cache: {e}"))
}

pub(crate) fn prepare_operational_clear(
    db: &db::DbState,
) -> Result<
    (
        crate::repairs::RepairTransitionGuard,
        crate::recovery::DestructiveSnapshotDecision,
    ),
    String,
> {
    prepare_operational_clear_with_recovery(
        db,
        crate::recovery::RecoveryPointKind::PreClearOperationalData,
        crate::recovery::preflight_snapshot_before_destructive_action,
    )
}

pub(crate) fn prepare_operational_clear_with_recovery<F>(
    db: &db::DbState,
    kind: crate::recovery::RecoveryPointKind,
    recovery_preflight: F,
) -> Result<
    (
        crate::repairs::RepairTransitionGuard,
        crate::recovery::DestructiveSnapshotDecision,
    ),
    String,
>
where
    F: FnOnce(
        &db::DbState,
        crate::recovery::RecoveryPointKind,
    ) -> Result<crate::recovery::DestructiveSnapshotDecision, String>,
{
    let repair_transition = crate::repairs::arm_operational_clear()?;
    let recovery_decision = recovery_preflight(db, kind)?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    crate::repairs::complete_operational_clear(&conn, &repair_transition)?;
    drop(conn);
    Ok((repair_transition, recovery_decision))
}

pub(crate) fn ensure_no_unsent_money(conn: &rusqlite::Connection) -> Result<(), String> {
    // A rebind wipes every window, including orphaned and set-aside rows that
    // the closing-window Z selector deliberately leaves in place.
    let pending: bool = conn.query_row(
        "WITH financial_tables(table_name, legacy_entity_type) AS (VALUES
             ('orders', 'order'), ('payments', 'payment'),
             ('order_payments', 'order_payment'), ('payment_adjustments', 'payment_adjustment'),
             ('staff_shifts', 'shift'), ('staff_shifts', 'staff_shift'),
             ('cash_drawer_sessions', 'cash_drawer_session'), ('cash_drawer_sessions', 'cash_drawer'),
             ('shift_expenses', 'shift_expense'), ('staff_payments', 'staff_payment'),
             ('driver_earnings', 'driver_earnings'), ('driver_earning', 'driver_earning'),
             ('staff_order_cash_returns', 'staff_order_cash_return'),
             ('cash_drawer_events', 'cash_drawer_event'), ('z_reports', 'z_report'),
             ('financial_openings', 'financial_opening'),
             ('gift_card_financial_closings', 'gift_card_financial_closing'),
             ('loyalty_transactions', 'loyalty_transaction'),
             ('customer_loyalty_points', 'customer_loyalty_point'),
             ('coupons', 'coupon'), ('coupon_usage', 'coupon_usage'))
         SELECT EXISTS(SELECT 1 FROM sync_queue
                       WHERE COALESCE(status, '') NOT IN ('synced', 'applied')
                         AND (entity_type IN (SELECT table_name FROM financial_tables)
                              OR entity_type IN (SELECT legacy_entity_type FROM financial_tables)))
         OR EXISTS(SELECT 1 FROM parity_sync_queue
                   WHERE COALESCE(status, '') NOT IN ('synced', 'applied')
                     AND (module_type = 'financial'
                          OR table_name IN (SELECT table_name FROM financial_tables)))
         OR EXISTS(SELECT 1 FROM order_payments
                   WHERE COALESCE(sync_status, '') <> 'synced'
                      OR COALESCE(sync_state, '') <> 'applied')
         OR EXISTS(SELECT 1 FROM payment_adjustments
                   WHERE COALESCE(sync_state, '') <> 'applied')",
        [],
        |row| row.get(0),
    ).map_err(|_| "UNSYNCED_QUEUE".to_string())?;
    if pending {
        return Err("UNSYNCED_QUEUE".to_string());
    }
    Ok(())
}

pub(crate) fn clear_generic_operational_data_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<(), String> {
    clear_operational_tables(transaction, false)
}

pub(crate) fn clear_rebind_operational_data_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<(), String> {
    clear_operational_tables(transaction, true)
}

fn clear_operational_tables(
    transaction: &rusqlite::Transaction<'_>,
    retain_shared: bool,
) -> Result<(), String> {
    if retain_shared {
        transaction.execute_batch("DELETE FROM parity_sync_queue WHERE table_name NOT IN ('customers','customer_addresses','loyalty_transactions','coupons','suppliers'); DELETE FROM sync_queue WHERE entity_type NOT IN ('customer','customer_address','loyalty_transaction','coupon','supplier'); DELETE FROM local_settings WHERE setting_category='terminal' AND substr(setting_key,1,6)='group_';").map_err(|e|e.to_string())?;
    } else {
        transaction
            .execute_batch("DELETE FROM parity_sync_queue; DELETE FROM sync_queue;")
            .map_err(|e| e.to_string())?;
    }
    transaction
        .execute_batch(
            "
        DELETE FROM payment_adjustments;
        DELETE FROM order_payments;
        DELETE FROM shift_expenses;
        DELETE FROM cash_drawer_sessions;
        DELETE FROM staff_shifts;
        DELETE FROM print_jobs;
        DELETE FROM z_reports;
        DELETE FROM recovery_action_log;
        DELETE FROM conflict_audit_log;
        DELETE FROM caller_id_log;
        DELETE FROM orders;
        DELETE FROM local_settings WHERE setting_category = 'fiscal_admission_owed';
        ",
        )
        .map_err(|e| format!("clear operational data: {e}"))?;
    // These tables are created lazily, so older terminals may not have them.
    // Their snapshots and pending mutation identities belong to the wiped
    // orders and must disappear in the same transaction.
    for table in [
        "table_session_snapshots_v1",
        "table_cancel_attempts_v1",
        "order_item_edit_attempts_v1",
        "table_order_history_v1",
        "table_attempt_recovery_v1",
        "table_attempt_recovery_audit_v1",
        "sync_retry_schedule_audit_v1",
    ] {
        let exists: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|error| format!("inspect table operational cache: {error}"))?;
        if exists {
            transaction
                .execute(&format!("DELETE FROM {table}"), [])
                .map_err(|error| format!("clear table operational cache: {error}"))?;
        }
    }
    let drafts_exist:bool=transaction.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='checkout_drafts_v1')",[],|row|row.get(0)).map_err(|error|error.to_string())?;
    if drafts_exist {
        transaction.execute("UPDATE checkout_drafts_v1 SET draft_json=NULL,generation=generation+1,updated_at=?1",[chrono::Utc::now().to_rfc3339()]).map_err(|error|error.to_string())?;
    }
    db::set_setting(
        transaction,
        "sync",
        "bootstrap_mode",
        "bootstrap_remote_rebuild",
    )?;
    db::set_setting(
        transaction,
        "sync",
        "orders_since",
        "1970-01-01T00:00:00.000Z",
    )?;
    db::set_setting(
        transaction,
        "sync",
        "payments_since",
        "1970-01-01T00:00:00.000Z",
    )?;
    Ok(())
}

fn clear_generic_operational_data(db: &db::DbState) -> Result<(), String> {
    let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("clear operational data: {e}"))?;
    clear_generic_operational_data_in_transaction(&transaction)?;
    transaction
        .commit()
        .map_err(|e| format!("clear operational data: {e}"))?;
    Ok(())
}

/// Finalize a terminal rebind while holding the only in-process SQLite writer
/// mutex across the last generic clear, replacement repair-scope publication,
/// and durable marker deletion. The keyring is not SQLite-transactional, so a
/// pending replacement scope is published first; any later failure restores
/// that pending scope and leaves the marker set for a fail-closed retry.
pub(crate) fn finalize_operational_rebind<F, G>(
    db: &db::DbState,
    repair_transition: &crate::repairs::RepairTransitionGuard,
    marker_category: &str,
    marker_key: &str,
    candidate_key: &str,
    before_clear: F,
    after_clear_before_scope_publication: G,
) -> Result<(), String>
where
    F: FnOnce(&rusqlite::Connection) -> Result<(), String>,
    G: FnOnce(),
{
    let mut conn = db.conn.lock().map_err(|error| error.to_string())?;
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| format!("clear operational data: {error}"))?;
    before_clear(&transaction)?;
    clear_rebind_operational_data_in_transaction(&transaction)?;
    transaction
        .commit()
        .map_err(|error| format!("clear operational data: {error}"))?;

    after_clear_before_scope_publication();

    let mut publication =
        crate::repairs::prepare_operational_clear_publication(&conn, repair_transition)?;
    crate::repairs::activate_operational_clear_publication(&mut publication)?;
    let candidate_before_clear = db::get_setting(&conn, marker_category, candidate_key);

    let clear_journal = (|| {
        let transaction = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("clear terminal rebind journal: {error}"))?;
        db::delete_setting(&transaction, marker_category, candidate_key)?;
        db::delete_setting(&transaction, marker_category, marker_key)?;
        transaction
            .commit()
            .map_err(|error| format!("clear terminal rebind journal: {error}"))
    })();
    if let Err(marker_error) = clear_journal {
        let reblock_error =
            crate::repairs::reblock_operational_clear_publication(&mut publication).err();
        return Err(match reblock_error {
            Some(reblock_error) => {
                format!("{marker_error}; failed to restore pending repair scope: {reblock_error}")
            }
            None => marker_error,
        });
    }

    if let Err(finalize_error) = crate::repairs::finish_operational_clear_publication(&publication)
    {
        let marker_restore_error = db::set_setting(&conn, marker_category, marker_key, "1").err();
        let candidate_restore_error = candidate_before_clear.as_deref().and_then(|candidate| {
            db::set_setting(&conn, marker_category, candidate_key, candidate).err()
        });
        let reblock_error =
            crate::repairs::reblock_operational_clear_publication(&mut publication).err();
        let mut error = finalize_error;
        if let Some(marker_restore_error) = marker_restore_error {
            error.push_str(&format!(
                "; failed to restore durable rebind marker: {marker_restore_error}"
            ));
        }
        if let Some(candidate_restore_error) = candidate_restore_error {
            error.push_str(&format!(
                "; failed to restore durable rebind candidate: {candidate_restore_error}"
            ));
        }
        if let Some(reblock_error) = reblock_error {
            error.push_str(&format!(
                "; failed to restore pending repair scope: {reblock_error}"
            ));
        }
        return Err(error);
    }

    Ok(())
}

/// Clear the generic operational ledger while the caller still owns the
/// repair lifecycle transition. A terminal switch uses this boundary so the
/// old tenant is gone before any identity credential can change, while repair
/// IPC remains blocked until the replacement scope is published.
pub(crate) fn clear_operational_data_while_repair_blocked(
    db: &db::DbState,
    _repair_transition: &crate::repairs::RepairTransitionGuard,
) -> Result<serde_json::Value, String> {
    clear_generic_operational_data(db)?;
    Ok(serde_json::json!({
        "success": true
    }))
}

pub(crate) fn clear_operational_data_after_repair_purge(
    db: &db::DbState,
    repair_transition: crate::repairs::RepairTransitionGuard,
) -> Result<serde_json::Value, String> {
    clear_generic_operational_data(db)?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    crate::repairs::finish_operational_clear(&conn, &repair_transition)?;

    Ok(serde_json::json!({
        "success": true
    }))
}

pub(crate) fn clear_operational_data_inner(db: &db::DbState) -> Result<serde_json::Value, String> {
    let (repair_transition, _recovery_decision) = prepare_operational_clear(db)?;
    clear_operational_data_after_repair_purge(db, repair_transition)
}

pub(crate) async fn fetch_supabase_rows(
    path: &str,
    params: &[(&str, String)],
) -> Result<serde_json::Value, String> {
    let supabase_url =
        storage::get_credential("supabase_url").ok_or("Supabase not configured: missing URL")?;
    let supabase_key = storage::get_credential("supabase_anon_key")
        .ok_or("Supabase not configured: missing anon key")?;

    let base = supabase_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}/rest/v1/{path}"))
        .map_err(|e| format!("Invalid Supabase URL: {e}"))?;
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in params {
            qp.append_pair(k, v);
        }
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let mut request = client
        .get(url)
        .header("apikey", &supabase_key)
        .header("Authorization", format!("Bearer {supabase_key}"))
        .header("Content-Type", "application/json");

    if let Some(terminal_id) = storage::get_credential("terminal_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        request = request.header("x-terminal-id", terminal_id);
    }
    if let Some(api_key) = storage::get_credential("pos_api_key")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        request = request.header("x-pos-api-key", api_key);
    }

    let resp = request
        .send()
        .await
        .map_err(|e| format!("Supabase request failed: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        // Wave 9 H4: surface body-read errors instead of collapsing them to
        // an empty string. A truncated body (e.g. network dropped mid-read)
        // used to be indistinguishable from a legitimately empty error
        // body, hiding the real cause. The fallback message keeps the
        // status code visible so the caller still has actionable info.
        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read body: {e}>"));
        return Err(format!("Supabase error ({status}): {body}"));
    }
    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| format!("Supabase JSON parse error: {e}"))
}

fn default_update_state() -> serde_json::Value {
    serde_json::json!({
        "checking": false,
        "available": false,
        "downloading": false,
        "ready": false,
        "error": serde_json::Value::Null,
        "progress": 0,
        "updateInfo": serde_json::Value::Null,
        "downloadedVersion": serde_json::Value::Null,
        "downloadedArtifactPath": serde_json::Value::Null,
        "installPending": false,
        "installingVersion": serde_json::Value::Null,
    })
}

pub(crate) fn normalize_update_state(state: &serde_json::Value) -> serde_json::Value {
    let mut normalized = default_update_state();

    if let (Some(source), Some(target)) = (state.as_object(), normalized.as_object_mut()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }

    let downloaded_version = normalized
        .get("downloadedVersion")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    if normalized
        .get("updateInfo")
        .and_then(|value| value.get("version"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none()
    {
        if let Some(version) = downloaded_version {
            if let Some(target) = normalized.as_object_mut() {
                target.insert(
                    "updateInfo".to_string(),
                    serde_json::json!({
                        "version": version,
                    }),
                );
            }
        }
    }

    normalized
}

pub(crate) fn read_update_state(db: &db::DbState) -> Result<serde_json::Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    if let Some(raw) = db::get_setting(&conn, "local", "updater_state") {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) {
            return Ok(normalize_update_state(&parsed));
        }
    }
    Ok(default_update_state())
}

pub(crate) fn write_update_state(
    db: &db::DbState,
    state: &serde_json::Value,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let normalized = normalize_update_state(state);
    db::set_setting(&conn, "local", "updater_state", &normalized.to_string())
}

pub(crate) fn update_info_from_release(update: &tauri_plugin_updater::Update) -> serde_json::Value {
    let release_date = update
        .date
        .as_ref()
        .and_then(|d| {
            Utc.timestamp_opt(d.unix_timestamp(), d.nanosecond())
                .single()
        })
        .map(|d| d.to_rfc3339());

    serde_json::json!({
        "version": update.version.clone(),
        "releaseDate": release_date,
        "releaseNotes": update.body.clone(),
        "releaseName": format!("v{}", update.version),
    })
}

pub(crate) fn stats_for_modules(modules: &[serde_json::Value]) -> serde_json::Value {
    let total_modules = modules.len() as i64;
    let core_modules_count = modules
        .iter()
        .filter(|m| m.get("is_core").and_then(|v| v.as_bool()).unwrap_or(false))
        .count() as i64;
    let purchased_modules_count = modules
        .iter()
        .filter(|m| {
            m.get("is_purchased")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .count() as i64;

    serde_json::json!({
        "total_modules": total_modules,
        "core_modules_count": core_modules_count,
        "purchased_modules_count": purchased_modules_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebind_keeps_original_pending_shared_payload_and_retry_state() {
        let database = crate::tests::harness::TestDb::open();
        let conn = database.state.conn.lock().unwrap();
        conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,status,attempts,claim_generation) VALUES('customer-original','customers','customer','INSERT','{\"phone\":\"210\"}','org','failed',4,8)",[]).unwrap();
        crate::group_scope::record_queue_scope(&conn, "customer-original", "customers", "org")
            .unwrap();
        let tx = crate::db::immediate_transaction(&conn).unwrap();
        ensure_no_unsent_money(&tx).unwrap();
        clear_rebind_operational_data_in_transaction(&tx).unwrap();
        tx.commit().unwrap();
        let held:(String,String,i64,i64)=conn.query_row("SELECT data,status,attempts,claim_generation FROM parity_sync_queue WHERE id='customer-original'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(held, (r#"{"phone":"210"}"#.into(), "failed".into(), 4, 8));
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM shared_queue_scope WHERE queue_id='customer-original'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn completed_orders_can_be_reset_to_pending() {
        assert!(can_transition_locally("delivered", "pending"));
        assert!(can_transition_locally("completed", "pending"));
        assert!(!can_transition_locally("refunded", "pending"));
    }

    #[test]
    #[serial_test::serial]
    fn diagnostics_clear_with_unsent_money_preserves_recovery_snapshot() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let database = crate::tests::harness::TestDb::open();
        let db = &database.state;
        {
            let conn = db.conn.lock().expect("lock operational clear db");
            conn.execute(
                "INSERT INTO parity_sync_queue (
                    id, table_name, record_id, operation, data, organization_id, status, error_message
                 ) VALUES (
                    'queue-old', 'orders', 'order-old', 'UPDATE', '{}', 'org-old', 'failed',
                    'Waiting for parent order sync'
                 )",
                [],
            )
            .expect("seed parity queue");
            conn.execute_batch(
                "INSERT INTO orders (id, items, total_amount, status, created_at, updated_at)
                 VALUES ('order-old', '[]', 1, 'completed', datetime('now'), datetime('now'));
                 INSERT INTO order_payments (id, order_id, method, amount, created_at, updated_at)
                 VALUES ('payment-old', 'order-old', 'cash', 1, datetime('now'), datetime('now'));
                 INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
                 VALUES ('payment', 'payment-old', 'INSERT', '{}', 'payment-old', 'conflict');",
            ).expect("seed unsent payment");
            conn.execute(
                "INSERT INTO conflict_audit_log (
                    id, operation_type, entity_id, entity_type, local_version, server_version,
                    discarded_payload, resolution
                 ) VALUES (
                    'conflict-old', 'UPDATE', 'order-old', 'orders', 1, 2, '{}', 'server-wins'
                 )",
                [],
            )
            .expect("seed conflict audit");
            conn.execute(
                "INSERT INTO recovery_action_log (
                    id, action_id, issue_code, success
                 ) VALUES (
                    'recovery-old', 'repair_order_replay', 'stale_order_update_parent_wait', 1
                 )",
                [],
            )
            .expect("seed recovery log");
            conn.execute(
                "INSERT INTO caller_id_log (id, caller_number, sip_call_id, organization_id, created_at)
                 VALUES ('call-old', '2101234567', 'call-old', 'org', '2026-11-23T10:00:00.000Z')",
                [],
            )
            .expect("seed call record");
            for table in [
                "table_session_snapshots_v1",
                "table_cancel_attempts_v1",
                "order_item_edit_attempts_v1",
                "table_order_history_v1",
                "table_attempt_recovery_v1",
                "table_attempt_recovery_audit_v1",
            ] {
                conn.execute_batch(&format!("CREATE TABLE {table} (id TEXT PRIMARY KEY); INSERT INTO {table}(id) VALUES ('old-table-order');"))
                    .expect("seed lazy table workflow cache");
            }
            // Created by migration v104 (no longer lazily by the queue).
            conn.execute(
                "INSERT INTO sync_retry_schedule_audit_v1 (
                    queue_id, organization_id, before_json, outcome, created_at
                 ) VALUES ('queue-old', 'org', '{}', 'transient', datetime('now'))",
                [],
            )
            .expect("seed retry schedule audit");
            conn.execute_batch("CREATE TABLE checkout_drafts_v1(organization_id TEXT,branch_id TEXT,terminal_id TEXT,generation INTEGER,draft_json TEXT,updated_at TEXT); INSERT INTO checkout_drafts_v1 VALUES('org','branch','terminal',0,'{}','now');").expect("seed draft reset fence");
        }

        clear_operational_data_inner(db).expect("clear operational data");

        let conn = db.conn.lock().expect("lock db");
        for table in [
            "orders",
            "order_payments",
            "parity_sync_queue",
            "conflict_audit_log",
            "recovery_action_log",
            "caller_id_log",
            "sync_queue",
            "table_session_snapshots_v1",
            "table_cancel_attempts_v1",
            "order_item_edit_attempts_v1",
            "table_order_history_v1",
            "table_attempt_recovery_v1",
            "table_attempt_recovery_audit_v1",
            "sync_retry_schedule_audit_v1",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count table");
            assert_eq!(count, 0, "{table} should be empty");
        }
        let tombstone: (i64, Option<String>) = conn
            .query_row(
                "SELECT generation,draft_json FROM checkout_drafts_v1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(tombstone, (1, None));
        drop(conn);
        let points = crate::recovery::list_recovery_points(db)
            .expect("clean operational clear should create a recovery point");
        assert_eq!(points.len(), 1);
        assert_eq!(
            points[0].kind,
            crate::recovery::RecoveryPointKind::PreClearOperationalData
        );
        let snapshot = rusqlite::Connection::open_with_flags(
            &points[0].snapshot_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open diagnostic recovery snapshot");
        for table in [
            "orders",
            "order_payments",
            "sync_queue",
            "parity_sync_queue",
        ] {
            assert_eq!(
                snapshot
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                1,
                "snapshot must retain {table}"
            );
        }
    }

    #[test]
    fn terminal_rebind_money_gate_ignores_stuck_non_financial_queue_rows() {
        let database = crate::tests::harness::TestDb::open();
        let mut conn = database.state.conn.lock().unwrap();
        for status in [
            "pending",
            "processing",
            "failed",
            "conflict",
            "synced",
            "applied",
        ] {
            let tx = conn.transaction().unwrap();
            tx.execute("INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status) VALUES ('menu_cache', 'menu', 'UPDATE', '{}', 'menu', ?1)", [status]).unwrap();
            if !matches!(status, "synced" | "applied") {
                tx.execute("INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, status) VALUES ('menu', 'menu_cache', 'menu', 'UPDATE', '{}', 'org', ?1)", [status]).unwrap();
            }
            ensure_no_unsent_money(&tx).expect("non-financial work must not block a rebind");
        }
    }

    #[test]
    fn terminal_rebind_money_gate_covers_queues_and_unqueued_payments() {
        let database = crate::tests::harness::TestDb::open();
        let mut conn = database.state.conn.lock().unwrap();
        for (table, entity_type) in [
            ("orders", "order"),
            ("payments", "payment"),
            ("order_payments", "order_payment"),
            ("payment_adjustments", "payment_adjustment"),
            ("staff_shifts", "shift"),
            ("staff_shifts", "staff_shift"),
            ("cash_drawer_sessions", "cash_drawer"),
            ("cash_drawer_sessions", "cash_drawer_session"),
            ("shift_expenses", "shift_expense"),
            ("staff_payments", "staff_payment"),
            ("driver_earnings", "driver_earnings"),
            ("driver_earning", "driver_earning"),
            ("cash_drawer_events", "cash_drawer_event"),
            ("staff_order_cash_returns", "staff_order_cash_return"),
            ("z_reports", "z_report"),
            ("financial_openings", "financial_opening"),
            (
                "gift_card_financial_closings",
                "gift_card_financial_closing",
            ),
            ("loyalty_transactions", "loyalty_transaction"),
            ("customer_loyalty_points", "customer_loyalty_point"),
            ("coupons", "coupon"),
            ("coupon_usage", "coupon_usage"),
        ] {
            for status in ["pending", "processing", "failed", "conflict"] {
                let tx = conn.transaction().unwrap();
                tx.execute("INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, status) VALUES ('money-gate', ?1, 'missing-local-record', 'UPDATE', '{}', 'org', ?2)", [table, status]).unwrap();
                assert_eq!(
                    ensure_no_unsent_money(&tx),
                    Err("UNSYNCED_QUEUE".into()),
                    "{table}/{status}"
                );
                tx.execute("DELETE FROM parity_sync_queue", []).unwrap();
                ensure_no_unsent_money(&tx).expect("acknowledged parity row permits rebind");
                for legacy_type in [table, entity_type] {
                    tx.execute("INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status) VALUES (?1, 'money', 'INSERT', '{}', 'legacy-money', ?2)", [legacy_type, status]).unwrap();
                    assert_eq!(
                        ensure_no_unsent_money(&tx),
                        Err("UNSYNCED_QUEUE".into()),
                        "{legacy_type}/{status}"
                    );
                    tx.execute("UPDATE sync_queue SET status='applied'", [])
                        .unwrap();
                    ensure_no_unsent_money(&tx).expect("acknowledged legacy row permits rebind");
                    tx.execute("DELETE FROM sync_queue", []).unwrap();
                }
                tx.execute("INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, status) VALUES ('money-gate', ?1, 'missing-local-record', 'UPDATE', '{}', 'org', ?2)", [table, status]).unwrap();
                clear_generic_operational_data_in_transaction(&tx)
                    .expect("diagnostics clear keeps its snapshot-based admission");
                assert_eq!(
                    tx.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| row
                        .get::<_, i64>(0))
                        .unwrap(),
                    0
                );
            }
        }
        {
            let tx = conn.transaction().unwrap();
            tx.execute("INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, module_type, status) VALUES ('financial-module', 'custom_financial', 'money', 'UPDATE', '{}', 'org', 'financial', 'failed')", []).unwrap();
            assert_eq!(ensure_no_unsent_money(&tx), Err("UNSYNCED_QUEUE".into()));
        }
        conn.execute_batch("INSERT INTO orders (id, items, total_amount, status, created_at, updated_at) VALUES ('unqueued-order', '[]', 1, 'completed', datetime('now'), datetime('now'));
            INSERT INTO order_payments (id, order_id, method, amount, created_at, updated_at) VALUES ('unqueued-payment', 'unqueued-order', 'cash', 1, datetime('now'), datetime('now')); ").unwrap();
        assert_eq!(ensure_no_unsent_money(&conn), Err("UNSYNCED_QUEUE".into()));
        conn.execute(
            "UPDATE order_payments SET sync_status='synced', sync_state='applied'",
            [],
        )
        .unwrap();
        ensure_no_unsent_money(&conn).expect("acknowledged payment permits rebind");
        conn.execute("INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason, created_at, updated_at) VALUES ('unqueued-adjustment', 'unqueued-payment', 'unqueued-order', 'refund', 1, 'test', datetime('now'), datetime('now'))", []).unwrap();
        assert_eq!(ensure_no_unsent_money(&conn), Err("UNSYNCED_QUEUE".into()));
        conn.execute("UPDATE payment_adjustments SET sync_state='applied'", [])
            .unwrap();
        ensure_no_unsent_money(&conn).expect("acknowledged money permits rebind");
        conn.execute_batch("DROP TABLE sync_queue").unwrap();
        assert_eq!(ensure_no_unsent_money(&conn), Err("UNSYNCED_QUEUE".into()));
    }

    #[test]
    #[serial_test::serial]
    fn recovery_detector_failure_blocks_operational_clear_before_any_purge() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let database = crate::tests::harness::TestDb::open();
        let state = &database.state;
        {
            let conn = state.conn.lock().expect("lock detector failure db");
            conn.execute_batch(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status,
                     sync_status, created_at, updated_at
                 ) VALUES ('detector-order', '[]', 3.0, 300, 'pending', 'pending',
                           datetime('now'), datetime('now'));
                 INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, retry_delay_ms, module_type, conflict_strategy,
                     version, repair_aggregate_id, status
                 ) VALUES ('detector-repair-operation', 'repairs', 'detector-repair',
                           'INSERT', 'opaque', 'detector-org', datetime('now'), 1000,
                           'repairs', 'manual', 0, 'detector-repair', 'pending');
                 DROP TABLE repair_cache;
                 CREATE VIEW repair_cache AS SELECT * FROM missing_repair_detector_source;",
            )
            .expect("seed detector failure fixture");
        }

        let error = clear_operational_data_inner(state)
            .expect_err("detector failure must fail closed before operational purge");

        assert!(
            error.contains("could not verify native repair data"),
            "unexpected detector error: {error}"
        );
        {
            let conn = state.conn.lock().expect("inspect detector failure db");
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM orders", [], |row| row
                    .get::<_, i64>(0))
                    .expect("count preserved order"),
                1
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("count preserved repair operation"),
                1
            );
        }
        assert!(
            !crate::recovery::recovery_root_for_db(state).exists(),
            "detector failure created a partial recovery artifact"
        );
    }

    #[test]
    fn validate_terminal_id_accepts_canonical_uuid() {
        let t = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(validate_terminal_id_path_safe(t).unwrap(), t);
    }

    #[test]
    fn validate_terminal_id_accepts_uppercase_hex() {
        let t = "550E8400-E29B-41D4-A716-446655440000";
        assert_eq!(validate_terminal_id_path_safe(t).unwrap(), t);
    }

    #[test]
    fn validate_terminal_id_rejects_empty() {
        assert!(validate_terminal_id_path_safe("").is_err());
    }

    #[test]
    fn validate_terminal_id_rejects_short_and_long() {
        assert!(validate_terminal_id_path_safe("too-short").is_err());
        assert!(
            validate_terminal_id_path_safe("550e8400-e29b-41d4-a716-4466554400001").is_err(),
            "37-char string must be rejected"
        );
    }

    #[test]
    fn validate_terminal_id_rejects_path_traversal_chars() {
        // Each of these is 36 chars total, placing a dangerous character
        // where a hex digit must be.
        let cases = [
            "550e8400-e29b-41d4-a716-44665544/000",
            "550e8400-e29b-41d4-a716-446655.4000.",
            "550e8400-e29b-41d4-a716-446655?40000",
            "550e8400-e29b-41d4-a716-446655#40000",
            "550e8400-e29b-41d4-a716-446655%40000",
            "550e8400-e29b-41d4-a716-446655 40000",
        ];
        for c in cases {
            assert!(
                validate_terminal_id_path_safe(c).is_err(),
                "should reject {c:?}"
            );
        }
    }

    #[test]
    fn validate_terminal_id_rejects_missing_hyphens() {
        // 36 chars but hyphen positions are wrong.
        assert!(validate_terminal_id_path_safe("550e8400xe29bx41d4xa716x446655440000").is_err());
    }

    #[test]
    fn validate_terminal_id_rejects_control_bytes() {
        // null byte embedded at byte offset 32 (the 33rd byte). `\x00`
        // is written as a hex escape to avoid the octal-escape lint.
        let t = "550e8400-e29b-41d4-a716-44665544\x00000";
        assert_eq!(t.len(), 36, "must still be 36 bytes");
        assert!(validate_terminal_id_path_safe(t).is_err());
    }

    /// W11 Item 7 deferred follow-up: verify the URL-encoding swap from the
    /// hand-rolled `enc()` to `url::form_urlencoded::Serializer` preserves
    /// percent-encoding for the documented reserved-character set
    /// (`& = + ? #`) and adds proper handling for UTF-8 multi-byte and
    /// previously-unhandled reserved chars (`< > " ' { }`).
    #[test]
    fn build_admin_query_form_encodes_reserved_chars_and_utf8() {
        let options = serde_json::json!({
            // Reserved chars from the prior implementation's coverage:
            // `&` `=` `+` `?` are documented as targets in the W11 spec.
            "reserved": "a&b=c+d?e",
            // `#` is a fragment delimiter — also previously percent-encoded.
            "frag": "x#y",
            // Spaces switch from `%20` (prior) to `+` (form-encoded). Both
            // decode to a literal space; this test pins the new wire format
            // so a future revert is loud.
            "with_space": "hello world",
            // UTF-8 multi-byte: Greek letter alpha (U+03B1) is two bytes
            // (0xCE 0xB1) and percent-encodes to `%CE%B1`. The prior impl
            // would have left this unencoded — a real bug for anyone
            // sending Greek text in a query value.
            "greek": "α",
            // Previously-unhandled reserved char (curly braces).
            "tmpl": "{x}",
        });
        let actual = build_admin_query("/api/pos/probe", Some(&options));

        // Form-encoding sorts pairs by insertion order from
        // serde_json::Map (which preserves key order). Assert each pair
        // appears with the expected encoded value.
        for expected in [
            "reserved=a%26b%3Dc%2Bd%3Fe",
            "frag=x%23y",
            "with_space=hello+world",
            "greek=%CE%B1",
            "tmpl=%7Bx%7D",
        ] {
            assert!(
                actual.contains(expected),
                "expected `{expected}` in `{actual}`"
            );
        }
        // Path is preserved and `?` separator is added before the pairs.
        assert!(actual.starts_with("/api/pos/probe?"));
    }

    #[test]
    fn build_admin_query_returns_path_unchanged_when_no_options() {
        assert_eq!(
            build_admin_query("/api/pos/orders", None),
            "/api/pos/orders"
        );
        // Empty object also yields no `?` suffix.
        let empty = serde_json::json!({});
        assert_eq!(
            build_admin_query("/api/pos/orders", Some(&empty)),
            "/api/pos/orders"
        );
    }
}
