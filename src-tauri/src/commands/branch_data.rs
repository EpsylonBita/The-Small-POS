use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{Emitter, Manager};

use crate::database_lock::run_blocking_command;
use crate::money::{discount_cents, Cents};
use crate::{db, read_local_json, read_local_setting, read_module_cache, storage};

const CACHE_KEY_TABLES: &str = "tables";
const CACHE_KEY_STAFF_SCHEDULE: &str = "staff_schedule";
const CACHE_KEY_DELIVERY_ZONES: &str = "delivery_zones";
const CACHE_KEY_COUPONS: &str = "coupons";
const CACHE_KEY_CATALOG_OFFERS: &str = "catalog_offers";
const DELIVERY_ZONES_LOCAL_KEY: &str = "delivery_zones_cache_v1";
const STAFF_AUTH_CACHE_CATEGORY: &str = "staff_auth_cache";
const ADMIN_API_CACHE_PREFIX: &str = "admin_api_get::";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BranchScopedPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StaffSchedulePayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default, alias = "start_date")]
    start_date: Option<String>,
    #[serde(default, alias = "end_date")]
    end_date: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CouponValidatePayload {
    #[serde(default)]
    code: Option<String>,
    #[serde(default, alias = "order_total")]
    order_total: Option<f64>,
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogOffersPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default, alias = "catalog_type")]
    catalog_type: Option<String>,
    #[serde(default, alias = "include_inactive")]
    include_inactive: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TableStatusUpdatePayload {
    #[serde(default, alias = "table_id")]
    table_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
}

#[derive(Debug)]
struct CacheEntry {
    synced_at: String,
    version: Option<String>,
    payload: Value,
}

#[derive(Debug, Clone)]
struct DatasetStatus {
    cache_key: String,
    scope_key: String,
    synced_at: Option<String>,
    available: bool,
    source: &'static str,
    item_count: Option<usize>,
}

fn admin_api_cache_key(path: &str) -> String {
    format!("{ADMIN_API_CACHE_PREFIX}{path}")
}

fn trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_branch_id(db: &db::DbState, explicit: Option<String>) -> Result<String, String> {
    trimmed(explicit)
        .or_else(|| storage::get_credential("branch_id"))
        .or_else(|| read_local_setting(db, "terminal", "branch_id"))
        .ok_or_else(|| {
            "Branch is not configured locally yet. Connect once to download local branch data."
                .to_string()
        })
}

fn resolve_terminal_id(db: &db::DbState) -> Option<String> {
    trimmed(
        storage::get_credential("terminal_id")
            .or_else(|| read_local_setting(db, "terminal", "terminal_id")),
    )
}

fn resolve_organization_id(db: &db::DbState) -> String {
    storage::get_credential("organization_id")
        .or_else(|| read_local_setting(db, "terminal", "organization_id"))
        .unwrap_or_else(|| "pending-org".to_string())
}

fn normalize_scope_key(values: &[Option<&str>]) -> String {
    let parts: Vec<&str> = values
        .iter()
        .copied()
        .flatten()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    if parts.is_empty() {
        "default".to_string()
    } else {
        parts.join("::")
    }
}

fn estimate_payload_item_count(payload: &Value) -> Option<usize> {
    if let Some(array) = payload.as_array() {
        return Some(array.len());
    }

    for key in [
        "rows",
        "zones",
        "orders",
        "customers",
        "integrations",
        "terminals",
        "devices",
        "items",
        "offers",
        "heatmapPoints",
        "zonePerformance",
    ] {
        if let Some(array) = payload.get(key).and_then(Value::as_array) {
            return Some(array.len());
        }
    }

    payload.as_object().map(|object| object.len().max(1))
}

fn extract_payload(response: Value) -> Value {
    response.get("data").cloned().unwrap_or(response)
}

fn payload_version(payload: &Value) -> Option<String> {
    payload
        .get("version")
        .or_else(|| payload.get("timestamp"))
        .or_else(|| payload.get("updated_at"))
        .or_else(|| payload.get("updatedAt"))
        .or_else(|| payload.get("sync_timestamp"))
        .and_then(Value::as_str)
        .map(|value| value.to_string())
}

/// Patch a cached table's status. The second value is the `expected_updated_at`
/// the queued replay should carry: the server stamp the row had before its first
/// offline change, `None` once a replay is already pending for it (see
/// `offline_mutations::capture_server_updated_at`).
fn update_tables_cached_payload(
    payload: &mut Value,
    table_id: &str,
    status: &str,
    updated_at: &str,
) -> Result<(Value, Option<String>), String> {
    let tables = if let Some(arr) = payload.as_array_mut() {
        arr
    } else if let Some(arr) = payload.get_mut("tables").and_then(Value::as_array_mut) {
        arr
    } else {
        return Err("Cached tables payload is not in a supported format".into());
    };

    for table in tables.iter_mut() {
        let id = table
            .get("id")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        if id != table_id {
            continue;
        }

        if let Some(obj) = table.as_object_mut() {
            let expected_updated_at = super::offline_mutations::capture_server_updated_at(obj);
            obj.insert("status".to_string(), json!(status));
            obj.insert("updated_at".to_string(), json!(updated_at));
            obj.insert("updatedAt".to_string(), json!(updated_at));
            return Ok((Value::Object(obj.clone()), expected_updated_at));
        }
    }

    Err("Table not found in local cache".into())
}

// Keep the large catalogue serialized across IPC and SQLite.
fn product_catalog_scope(
    conn: &rusqlite::Connection,
    arg: &Value,
) -> Result<(String, String), String> {
    let current = crate::table_session_cache::current_scope(conn)?;
    let scope = json!([current.organization, current.branch, current.terminal]).to_string();
    if arg["scope"].as_str() != Some(scope.as_str()) {
        return Err("Catalogue scope changed".into());
    }
    Ok((current.branch, scope))
}

fn read_product_catalog(
    conn: &rusqlite::Connection,
    arg: &Value,
) -> Result<Option<String>, String> {
    let (branch, scope) = product_catalog_scope(conn, arg)?;
    conn.query_row(
        "SELECT payload_json FROM branch_ops_cache
         WHERE branch_id=?1 AND cache_key='product_catalog' AND scope_key=?2",
        params![branch, scope],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn save_product_catalog(conn: &rusqlite::Connection, arg: &Value) -> Result<(), String> {
    let (branch, scope) = product_catalog_scope(conn, arg)?;
    match arg.get("snapshot") {
        Some(Value::String(snapshot)) => conn.execute(
            "INSERT INTO branch_ops_cache(branch_id,cache_key,scope_key,synced_at,payload_json)
             VALUES(?1,'product_catalog',?2,?3,?4)
             ON CONFLICT(branch_id,cache_key,scope_key) DO UPDATE SET
               synced_at=excluded.synced_at,payload_json=excluded.payload_json",
            params![branch, scope, Utc::now().to_rfc3339(), snapshot],
        ),
        Some(Value::Null) => conn.execute(
            "DELETE FROM branch_ops_cache
             WHERE branch_id=?1 AND cache_key='product_catalog' AND scope_key=?2",
            params![branch, scope],
        ),
        _ => return Err("Missing catalogue snapshot".into()),
    }
    .map(|_| ())
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn product_catalog_snapshot_read(arg0: Value) -> Result<Option<String>, String> {
    run_blocking_command("product_catalog_snapshot_read", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        read_product_catalog(&conn, &arg0)
    })
    .await
}

#[tauri::command]
pub async fn product_catalog_snapshot_save(arg0: Value) -> Result<(), String> {
    run_blocking_command("product_catalog_snapshot_save", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        save_product_catalog(&conn, &arg0)
    })
    .await
}

fn cache_payload(
    conn: &rusqlite::Connection,
    branch_id: &str,
    cache_key: &str,
    scope_key: &str,
    payload: &Value,
) -> Result<String, String> {
    let synced_at = Utc::now().to_rfc3339();
    let payload_json = serde_json::to_string(payload)
        .map_err(|error| format!("serialize cache payload: {error}"))?;
    conn.execute(
        "INSERT INTO branch_ops_cache (branch_id, cache_key, scope_key, version, synced_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(branch_id, cache_key, scope_key) DO UPDATE SET
            version = excluded.version,
            synced_at = excluded.synced_at,
            payload_json = excluded.payload_json",
        params![
            branch_id,
            cache_key,
            scope_key,
            payload_version(payload),
            synced_at,
            payload_json
        ],
    )
    .map_err(|error| format!("save branch ops cache: {error}"))?;
    Ok(synced_at)
}

fn read_cache_entry(
    conn: &rusqlite::Connection,
    branch_id: &str,
    cache_key: &str,
    scope_key: &str,
) -> Result<Option<CacheEntry>, String> {
    let row = conn
        .query_row(
            "SELECT synced_at, version, payload_json
             FROM branch_ops_cache
             WHERE branch_id = ?1 AND cache_key = ?2 AND scope_key = ?3
             LIMIT 1",
            params![branch_id, cache_key, scope_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("read branch ops cache: {error}"))?;

    let Some((synced_at, version, payload_json)) = row else {
        return Ok(None);
    };

    let payload: Value = serde_json::from_str(&payload_json)
        .map_err(|error| format!("parse cached payload: {error}"))?;

    Ok(Some(CacheEntry {
        synced_at,
        version,
        payload,
    }))
}

/// Read the same branch snapshot used by automatic menu offers on the till.
pub(crate) fn cached_menu_offers(
    conn: &rusqlite::Connection,
    branch: &str,
) -> Result<Vec<Value>, String> {
    let key = normalize_scope_key(&[Some("menu"), Some("active")]);
    let cache = read_cache_entry(conn, branch, CACHE_KEY_CATALOG_OFFERS, &key)?;
    match cache.map(|entry| entry.payload) {
        Some(Value::Array(empty)) if empty.is_empty() => Ok(empty), // module unavailable
        Some(mut payload) if payload["branch_id"].as_str().is_none_or(|id| id == branch) => payload
            .get_mut("offers")
            .and_then(|offers| offers.as_array_mut())
            .map(std::mem::take)
            .ok_or_else(|| "Invalid cached menu offers".into()),
        _ => Err("Menu offers snapshot unavailable".into()),
    }
}

fn cache_age_ms(synced_at: &str) -> Option<i64> {
    let parsed = DateTime::parse_from_rfc3339(synced_at).ok()?;
    Some(
        (Utc::now() - parsed.with_timezone(&Utc))
            .num_milliseconds()
            .max(0),
    )
}

fn local_first_success(
    payload: Value,
    source: &str,
    synced_at: Option<String>,
    version: Option<String>,
) -> Value {
    json!({
        "success": true,
        "data": payload,
        "meta": {
            "source": source,
            "syncedAt": synced_at,
            "cacheAgeMs": synced_at.as_deref().and_then(cache_age_ms),
            "version": version,
        }
    })
}

fn cached_dataset_status(
    conn: &rusqlite::Connection,
    branch_id: &str,
    cache_key: &str,
    scope_key: &str,
) -> DatasetStatus {
    match read_cache_entry(conn, branch_id, cache_key, scope_key) {
        Ok(Some(entry)) => DatasetStatus {
            cache_key: cache_key.to_string(),
            scope_key: scope_key.to_string(),
            synced_at: Some(entry.synced_at),
            available: true,
            source: "branch_ops_cache",
            item_count: entry
                .payload
                .as_array()
                .map(|items| items.len())
                .or_else(|| {
                    entry
                        .payload
                        .as_object()
                        .and_then(|object| object.values().find_map(Value::as_array))
                        .map(|items| items.len())
                }),
        },
        _ => DatasetStatus {
            cache_key: cache_key.to_string(),
            scope_key: scope_key.to_string(),
            synced_at: None,
            available: false,
            source: "branch_ops_cache",
            item_count: None,
        },
    }
}

fn cached_dataset_status_latest(
    conn: &rusqlite::Connection,
    branch_id: &str,
    cache_key: &str,
) -> DatasetStatus {
    let row = conn
        .query_row(
            "SELECT scope_key, synced_at, payload_json
             FROM branch_ops_cache
             WHERE branch_id = ?1 AND cache_key = ?2
             ORDER BY synced_at DESC
             LIMIT 1",
            params![branch_id, cache_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional();

    match row {
        Ok(Some((scope_key, synced_at, payload_json))) => {
            let payload = serde_json::from_str::<Value>(&payload_json).unwrap_or(Value::Null);
            DatasetStatus {
                cache_key: cache_key.to_string(),
                scope_key,
                synced_at: Some(synced_at),
                available: !payload.is_null(),
                source: "branch_ops_cache",
                item_count: payload.as_array().map(|items| items.len()).or_else(|| {
                    payload
                        .as_object()
                        .and_then(|object| object.values().find_map(Value::as_array))
                        .map(|items| items.len())
                }),
            }
        }
        _ => DatasetStatus {
            cache_key: cache_key.to_string(),
            scope_key: "latest".to_string(),
            synced_at: None,
            available: false,
            source: "branch_ops_cache",
            item_count: None,
        },
    }
}

fn cached_admin_get_dataset_status(
    db: &db::DbState,
    path: &str,
    cache_key: &str,
    scope_key: &str,
) -> DatasetStatus {
    read_local_json(db, &admin_api_cache_key(path))
        .ok()
        .map(|envelope| {
            let payload = envelope.get("data").cloned().unwrap_or(Value::Null);
            DatasetStatus {
                cache_key: cache_key.to_string(),
                scope_key: scope_key.to_string(),
                synced_at: envelope
                    .get("cachedAt")
                    .or_else(|| envelope.get("updatedAt"))
                    .and_then(Value::as_str)
                    .map(|value| value.to_string()),
                available: !payload.is_null(),
                source: "local_settings",
                item_count: estimate_payload_item_count(&payload),
            }
        })
        .unwrap_or(DatasetStatus {
            cache_key: cache_key.to_string(),
            scope_key: scope_key.to_string(),
            synced_at: None,
            available: false,
            source: "local_settings",
            item_count: None,
        })
}

fn sqlite_table_dataset_status(
    conn: &rusqlite::Connection,
    query: &str,
    cache_key: &str,
    scope_key: &str,
) -> DatasetStatus {
    conn.query_row(query, [], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
    })
    .map(|(synced_at, count)| DatasetStatus {
        cache_key: cache_key.to_string(),
        scope_key: scope_key.to_string(),
        synced_at,
        available: count > 0,
        source: "sqlite",
        item_count: Some(count.max(0) as usize),
    })
    .unwrap_or(DatasetStatus {
        cache_key: cache_key.to_string(),
        scope_key: scope_key.to_string(),
        synced_at: None,
        available: false,
        source: "sqlite",
        item_count: None,
    })
}

async fn fetch_branch_scoped_payload(
    db: &db::DbState,
    branch_id: &str,
    cache_key: &str,
    scope_key: &str,
    path: String,
) -> Result<Value, String> {
    let shared_scope = crate::group_scope::SharedScope::capture(db)?;
    let shared_cache_identity = format!("group:{}", shared_scope.key());
    let branch_id = if cache_key == CACHE_KEY_COUPONS {
        shared_cache_identity.as_str()
    } else {
        branch_id
    };
    match crate::admin_fetch(Some(db), &path, "GET", None).await {
        Ok(response) => {
            shared_scope.ensure(db)?;
            let mut payload = extract_payload(response);
            // The staff schedule carries PIN hashes: neither this cache nor
            // the renderer keeps them (staff_pin_vault.rs).
            crate::staff_pin_vault::redact_pin_hashes(&mut payload);
            let synced_at = {
                let conn = db.conn.lock().map_err(|error| error.to_string())?;
                cache_payload(&conn, branch_id, cache_key, scope_key, &payload)?
            };
            Ok(local_first_success(
                payload,
                "remote",
                Some(synced_at),
                None,
            ))
        }
        Err(remote_error) => {
            // THE-306 gating sweep item 3: a MODULE_REQUIRED denial means the
            // org has not acquired this dataset's vertical module — that is an
            // empty dataset, not an outage. Cache the empty payload so offline
            // reads agree with the acquisition boundary instead of
            // resurrecting stale rows from before the module lapsed.
            if crate::is_module_required_error(&remote_error) {
                let payload = json!([]);
                let synced_at = {
                    let conn = db.conn.lock().map_err(|error| error.to_string())?;
                    cache_payload(&conn, branch_id, cache_key, scope_key, &payload)?
                };
                return Ok(local_first_success(
                    payload,
                    "module_required",
                    Some(synced_at),
                    None,
                ));
            }

            let cached = {
                let conn = db.conn.lock().map_err(|error| error.to_string())?;
                read_cache_entry(&conn, branch_id, cache_key, scope_key)?
            };
            if let Some(mut entry) = cached {
                crate::staff_pin_vault::redact_pin_hashes(&mut entry.payload);
                return Ok(local_first_success(
                    entry.payload,
                    "cache",
                    Some(entry.synced_at),
                    entry.version,
                ));
            }

            Err(format!(
                "{remote_error}. Connect once to download local branch data for offline use."
            ))
        }
    }
}

fn is_coupon_active(coupon: &Value) -> bool {
    coupon
        .get("is_active")
        .or_else(|| coupon.get("isActive"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn is_coupon_expired(coupon: &Value) -> bool {
    coupon
        .get("expires_at")
        .or_else(|| coupon.get("expiresAt"))
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|expires_at| expires_at.with_timezone(&Utc) < Utc::now())
        .unwrap_or(false)
}

fn coupon_usage_exhausted(coupon: &Value) -> bool {
    let usage_limit = coupon
        .get("usage_limit")
        .or_else(|| coupon.get("usageLimit"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if usage_limit <= 0 {
        return false;
    }
    let usage_count = coupon
        .get("usage_count")
        .or_else(|| coupon.get("usageCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    usage_count >= usage_limit
}

fn coupon_min_order_amount(coupon: &Value) -> f64 {
    coupon
        .get("min_order_amount")
        .or_else(|| coupon.get("minOrderAmount"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

fn normalize_coupon_discount(coupon: &Value, order_total: f64) -> f64 {
    let discount_type = coupon
        .get("discount_type")
        .or_else(|| coupon.get("discountType"))
        .and_then(Value::as_str)
        .unwrap_or("fixed");
    let discount_value = coupon
        .get("discount_value")
        .or_else(|| coupon.get("discountValue"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .max(0.0);

    // Integer cents on the one platform rule (`shared/types/money-fixtures.json`): the
    // float version returned 1.0050000000000001 for 10% of EUR 10.05 while the server
    // stored 1.01, so a coupon redeemed here and reported there disagreed by a cent.
    discount_cents(
        discount_type,
        discount_value,
        Cents::round_half_up(order_total),
    )
    .to_f64_dp2()
}

fn coupons_from_payload(payload: &Value) -> Vec<Value> {
    payload
        .get("coupons")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn finishing_tables(conn: &rusqlite::Connection, branch: &str) -> Result<Value, String> {
    let scope = crate::table_session_cache::current_scope(conn)?;
    if scope.branch != branch {
        return Err("Table cache scope changed".into());
    }
    let directory = read_cache_entry(conn, branch, CACHE_KEY_TABLES, "all")?;
    let mut data = json!({"tables":[]});
    let mut since = String::new();
    if let Some(entry) = directory {
        since = entry.synced_at;
        let rows = entry
            .payload
            .as_array()
            .or_else(|| entry.payload["tables"].as_array());
        if let Some(rows) = rows {
            data["tables"] = Value::Array(
                rows.iter()
                    .filter(|row| {
                        row["organization_id"] == scope.organization && row["branch_id"] == branch
                    })
                    .cloned()
                    .collect(),
            );
        }
    }
    // A scoped check snapshot is durable even when no floor plan was downloaded.
    crate::table_session_cache::schema(conn)?;
    let mut stmt = conn
        .prepare(
            "SELECT snapshot_json, captured_at < ?5 FROM table_session_snapshots_v1
         WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND owner_terminal_id=?4
           AND (json_extract(snapshot_json, '$.status') NOT IN ('closed','cancelled','canceled')
                OR session_id IN (SELECT value FROM json_each(?6)))
         ORDER BY captured_at, session_id",
        )
        .map_err(|e| e.to_string())?;
    let linked: Vec<_> = data["tables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|table| table["table_session_id"].as_str())
        .collect();
    let rows = stmt
        .query_map(
            params![
                scope.organization,
                branch,
                scope.terminal,
                scope.owner,
                since,
                json!(linked).to_string()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (raw, older) = row.map_err(|e| e.to_string())?;
        let session: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        apply_open_sessions(&mut data, &[session], older);
    }
    Ok(data)
}

fn apply_open_sessions(data: &mut Value, sessions: &[Value], older: bool) {
    let Some(tables) = data["tables"].as_array_mut() else {
        return;
    };
    for session in sessions {
        let Some(session_id) = session["id"].as_str() else {
            continue;
        };
        let closed = matches!(
            session["status"].as_str(),
            Some("closed" | "cancelled" | "canceled")
        );
        let links = session["tables"].as_array();
        let mut ids: Vec<&str> = links
            .into_iter()
            .flatten()
            .filter(|link| link["released_at"].is_null())
            .filter_map(|link| link["table_id"].as_str())
            .collect();
        if links.is_none() {
            if let Some(id) = session["primary_table_id"].as_str() {
                ids.push(id);
            }
        }
        // Absence from a limited list says nothing about another session.
        for table in tables
            .iter_mut()
            .filter(|table| table["table_session_id"] == session_id)
        {
            if closed || (!older && !ids.iter().any(|id| table["id"] == *id)) {
                table["status"] = json!("available");
                table["released_session_id"] = json!(session_id);
                for key in [
                    "table_session_id",
                    "current_order_id",
                    "occupied_since",
                    "guest_count",
                    "current_waiter_id",
                    "current_waiter_name",
                    "customer_name",
                    "balance",
                    "unpaid_balance",
                    "seat_summary",
                    "balance_unavailable",
                ] {
                    table[key] = Value::Null;
                }
            }
        }
        if closed {
            continue;
        }
        for id in ids {
            let existing = tables.iter().position(|table| table["id"] == id);
            // A partial LAN write can include just the occupied tile, without its check.
            if older
                && existing.is_some_and(|index| {
                    let row = &tables[index];
                    row["status"] != "occupied"
                        || !row["balance"].is_null()
                        || (!row["table_session_id"].is_null()
                            && row["table_session_id"] != session_id)
                })
            {
                continue;
            }
            let index = existing.unwrap_or_else(|| {
                let number = session.get("primary_table_number").or_else(|| session.get("table_number"))
                    .or_else(|| session.pointer("/order/table_display_number"))
                    .or_else(|| session.pointer("/order/table_number"));
                tables.push(json!({
                    "id": id, "organization_id": session["organization_id"], "branch_id": session["branch_id"],
                    "table_number": number, "capacity": session["guest_count"].as_u64().unwrap_or(0),
                    "shape":"rectangle", "position_x":0, "position_y":0
                }));
                tables.len() - 1
            });
            let table = &mut tables[index];
            table["status"] = json!("occupied");
            table["released_session_id"] = Value::Null;
            table["table_session_id"] = json!(session_id);
            table["current_order_id"] = session["active_order_id"].clone();
            table["occupied_since"] = session["opened_at"].clone();
            table["guest_count"] = session["guest_count"].clone();
            table["current_waiter_id"] = session["metadata"]["current_waiter_id"].clone();
            table["current_waiter_name"] = session["metadata"]["current_waiter_name"].clone();
            table["seat_summary"] = session["seat_summary"].clone();
            table["customer_name"] = session["order"]["customer_name"].clone();
            table["balance"] = session["balance"].clone();
            table["unpaid_balance"] = session["balance"]["outstanding_balance"].clone();
            table["balance_unavailable"] = json!(table["unpaid_balance"].is_null());
        }
    }
}

#[tauri::command]
pub async fn branch_data_get_tables(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    let payload: BranchScopedPayload = arg0
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let (branch_id, local) = run_blocking_command("branch_data_get_tables", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let branch_id = resolve_branch_id(&db, payload.branch_id)?;
        let local = if read_module_cache(&db).is_ok_and(|cache| {
            cache["finish_only"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id == "tables"))
        }) {
            let conn = db.conn.lock().map_err(|error| error.to_string())?;
            Some(finishing_tables(&conn, &branch_id)?)
        } else {
            None
        };
        Ok::<_, String>((branch_id, local))
    })
    .await?;
    if let Some(data) = local {
        return Ok(local_first_success(data, "cache", None, None));
    }
    let path = format!("/api/pos/tables?branch_id={branch_id}");
    fetch_branch_scoped_payload(&db, &branch_id, CACHE_KEY_TABLES, "all", path).await
}

#[tauri::command]
pub async fn branch_data_update_table_status(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("branch_data_update_table_status", move || {
        let db = app.state::<db::DbState>();
        let payload: TableStatusUpdatePayload = arg0
            .map(serde_json::from_value)
            .transpose()
            .unwrap_or_default()
            .unwrap_or_default();
        let table_id = trimmed(payload.table_id).ok_or_else(|| "Missing tableId".to_string())?;
        let status = trimmed(payload.status).ok_or_else(|| "Missing status".to_string())?;
        let branch_id = resolve_branch_id(&db, payload.branch_id)?;
        let organization_id = resolve_organization_id(&db);
        let now = Utc::now().to_rfc3339();

        let updated_table = {
            let conn = db.conn.lock().map_err(|error| error.to_string())?;
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(|error| format!("begin table status update: {error}"))?;

            let result = (|| -> Result<Value, String> {
                let mut cached_tables = read_cache_entry(&conn, &branch_id, CACHE_KEY_TABLES, "all")?
                    .ok_or_else(|| {
                        "Local tables cache is missing. Connect once while online before updating tables offline."
                            .to_string()
                    })?;
                let (updated_table, expected_updated_at) =
                    update_tables_cached_payload(&mut cached_tables.payload, &table_id, &status, &now)?;
                cache_payload(
                    &conn,
                    &branch_id,
                    CACHE_KEY_TABLES,
                    "all",
                    &cached_tables.payload,
                )?;

                crate::sync_queue::enqueue(
                    &conn,
                    &crate::sync_queue::EnqueueInput {
                        table_name: "restaurant_tables".to_string(),
                        record_id: table_id.clone(),
                        operation: "UPDATE".to_string(),
                        data: {
                            let mut data = json!({
                                "status": status,
                                "updated_at": now,
                            });
                            if let (Some(object), Some(stamp)) =
                                (data.as_object_mut(), expected_updated_at)
                            {
                                object.insert("expected_updated_at".to_string(), Value::String(stamp));
                            }
                            data.to_string()
                        },
                        organization_id: organization_id.clone(),
                        priority: Some(0),
                        module_type: Some("operations".to_string()),
                        conflict_strategy: Some("server-wins".to_string()),
                        version: Some(1),
                    },
                )?;

                Ok(updated_table)
            })();

            match result {
                Ok(updated_table) => {
                    conn.execute_batch("COMMIT")
                        .map_err(|error| format!("commit table status update: {error}"))?;
                    updated_table
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };

        let event_payload = json!({
            "tableId": table_id,
            "status": status,
            "updatedAt": now,
            "queued": true,
            "table": updated_table,
        });
        let _ = app.emit("table_status_updated", event_payload.clone());
        let _ = app.emit("sync:status", json!({ "queuedRemote": 1 }));

        Ok(json!({
            "success": true,
            "data": event_payload
        }))
    })
    .await
}

#[tauri::command]
pub async fn branch_data_get_staff_schedule(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    let payload: StaffSchedulePayload = arg0
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let branch_id = resolve_branch_id(&db, payload.branch_id)?;
    let role = trimmed(payload.role);
    let scope_key = normalize_scope_key(&[
        payload.start_date.as_deref(),
        payload.end_date.as_deref(),
        role.as_deref(),
    ]);
    let mut query = vec![format!("branch_id={branch_id}")];
    if let Some(start_date) = trimmed(payload.start_date) {
        query.push(format!("start_date={start_date}"));
    }
    if let Some(end_date) = trimmed(payload.end_date) {
        query.push(format!("end_date={end_date}"));
    }
    if let Some(role) = role {
        query.push(format!("role={role}"));
    }
    let path = format!("/api/pos/staff-schedule?{}", query.join("&"));
    let mut response =
        fetch_branch_scoped_payload(&db, &branch_id, CACHE_KEY_STAFF_SCHEDULE, &scope_key, path)
            .await?;
    super::offline_mutations::overlay_pending_staff_schedule(&db, &branch_id, &mut response)?;
    Ok(response)
}

#[tauri::command]
pub async fn branch_data_get_delivery_zones(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    let payload: BranchScopedPayload = arg0
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let branch_id = resolve_branch_id(&db, payload.branch_id)?;
    let path = format!("/api/pos/delivery-zones?branch_id={branch_id}");
    fetch_branch_scoped_payload(&db, &branch_id, CACHE_KEY_DELIVERY_ZONES, "all", path).await
}

#[tauri::command]
pub async fn branch_data_get_catalog_offers(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    let payload: CatalogOffersPayload = arg0
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let branch_id = resolve_branch_id(&db, payload.branch_id)?;
    let catalog_type = trimmed(payload.catalog_type).unwrap_or_else(|| "menu".to_string());
    // Keep the evaluation cache (active/current offers only) isolated from
    // Menu Management's complete dataset. Otherwise opening management could
    // overwrite the cache used by automatic cart evaluation with inactive
    // rules.
    let availability_scope = if payload.include_inactive {
        "all"
    } else {
        "active"
    };
    let scope_key = normalize_scope_key(&[Some(catalog_type.as_str()), Some(availability_scope)]);
    let path = format!(
        "/api/pos/offers?branch_id={branch_id}&catalog_type={catalog_type}&include_inactive={}",
        payload.include_inactive
    );
    fetch_branch_scoped_payload(&db, &branch_id, CACHE_KEY_CATALOG_OFFERS, &scope_key, path).await
}

async fn get_coupons_local_first(db: &db::DbState, branch_id: &str) -> Result<Value, String> {
    fetch_branch_scoped_payload(
        db,
        branch_id,
        CACHE_KEY_COUPONS,
        "all",
        "/api/pos/coupons".to_string(),
    )
    .await
}

#[tauri::command]
pub async fn branch_data_validate_coupon(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<Value, String> {
    let payload: CouponValidatePayload = arg0
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let branch_id = resolve_branch_id(&db, payload.branch_id)?;
    let code = trimmed(payload.code).ok_or_else(|| "Coupon code is required".to_string())?;
    let order_total = payload.order_total.unwrap_or(0.0).max(0.0);
    let coupons_result = get_coupons_local_first(&db, &branch_id).await?;
    let coupons_payload = coupons_result
        .get("data")
        .cloned()
        .unwrap_or_else(|| json!({ "coupons": [] }));
    let coupons = coupons_from_payload(&coupons_payload);

    let matching_coupon = coupons.into_iter().find(|coupon| {
        coupon
            .get("code")
            .and_then(Value::as_str)
            .map(|candidate| candidate.eq_ignore_ascii_case(&code))
            .unwrap_or(false)
    });

    let Some(coupon) = matching_coupon else {
        return Ok(json!({
            "success": true,
            "data": {
                "valid": false,
                "error": "Coupon not found",
            },
            "meta": coupons_result.get("meta").cloned().unwrap_or_else(|| json!({}))
        }));
    };

    if !is_coupon_active(&coupon) {
        return Ok(json!({
            "success": true,
            "data": { "valid": false, "error": "Coupon is inactive" },
            "meta": coupons_result.get("meta").cloned().unwrap_or_else(|| json!({}))
        }));
    }

    if is_coupon_expired(&coupon) {
        return Ok(json!({
            "success": true,
            "data": { "valid": false, "error": "Coupon has expired" },
            "meta": coupons_result.get("meta").cloned().unwrap_or_else(|| json!({}))
        }));
    }

    if coupon_usage_exhausted(&coupon) {
        return Ok(json!({
            "success": true,
            "data": { "valid": false, "error": "Coupon usage limit has been reached" },
            "meta": coupons_result.get("meta").cloned().unwrap_or_else(|| json!({}))
        }));
    }

    let min_order_amount = coupon_min_order_amount(&coupon);
    if order_total + f64::EPSILON < min_order_amount {
        return Ok(json!({
            "success": true,
            "data": {
                "valid": false,
                "error": format!("Minimum order amount is {:.2}", min_order_amount),
            },
            "meta": coupons_result.get("meta").cloned().unwrap_or_else(|| json!({}))
        }));
    }

    let discount_amount = normalize_coupon_discount(&coupon, order_total);

    Ok(json!({
        "success": true,
        "data": {
            "valid": true,
            "coupon": {
                "id": coupon.get("id").cloned().unwrap_or(Value::Null),
                "code": coupon.get("code").cloned().unwrap_or(Value::String(code)),
                "name": coupon.get("name").cloned().unwrap_or(Value::Null),
                "description": coupon.get("description").cloned().unwrap_or(Value::Null),
                "discount_type": coupon.get("discount_type").cloned().or_else(|| coupon.get("discountType").cloned()).unwrap_or_else(|| json!("fixed")),
                "discount_value": coupon.get("discount_value").cloned().or_else(|| coupon.get("discountValue").cloned()).unwrap_or_else(|| json!(0)),
                "min_order_amount": coupon.get("min_order_amount").cloned().or_else(|| coupon.get("minOrderAmount").cloned()).unwrap_or_else(|| json!(0)),
                "usage_limit": coupon.get("usage_limit").cloned().or_else(|| coupon.get("usageLimit").cloned()).unwrap_or(Value::Null),
                "usage_count": coupon.get("usage_count").cloned().or_else(|| coupon.get("usageCount").cloned()).unwrap_or_else(|| json!(0)),
                "expires_at": coupon.get("expires_at").cloned().or_else(|| coupon.get("expiresAt").cloned()).unwrap_or(Value::Null),
                "discount_amount": discount_amount,
            }
        },
        "meta": coupons_result.get("meta").cloned().unwrap_or_else(|| json!({}))
    }))
}

#[tauri::command]
pub async fn branch_data_get_bundle_status(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("branch_data_get_bundle_status", move || {
        let db = app.state::<db::DbState>();
        let payload: BranchScopedPayload = arg0
            .map(serde_json::from_value)
            .transpose()
            .unwrap_or_default()
            .unwrap_or_default();
        let branch_id = resolve_branch_id(&db, payload.branch_id)?;

        let terminal_id = resolve_terminal_id(&db);
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let mut datasets = vec![
            cached_dataset_status(&conn, &branch_id, CACHE_KEY_TABLES, "all"),
            cached_dataset_status_latest(&conn, &branch_id, CACHE_KEY_STAFF_SCHEDULE),
            cached_dataset_status(&conn, &branch_id, CACHE_KEY_DELIVERY_ZONES, "all"),
            cached_dataset_status(&conn, &format!("group:{}",crate::group_scope::SharedScope::read(&conn).key()), CACHE_KEY_COUPONS, "all"),
            cached_dataset_status(&conn, &branch_id, CACHE_KEY_CATALOG_OFFERS, "menu::active"),
        ];
        let mut advisory_datasets = vec![
            sqlite_table_dataset_status(
                &conn,
                "SELECT MAX(last_synced_at), COUNT(*) FROM loyalty_settings WHERE group_id=(SELECT group_key FROM pos_shared_scope) AND cache_terminal_id=(SELECT terminal_id FROM pos_shared_scope)",
                "loyalty_settings",
                "default",
            ),
            sqlite_table_dataset_status(
                &conn,
                "SELECT MAX(last_synced_at), COUNT(*) FROM loyalty_customers WHERE group_id=(SELECT group_key FROM pos_shared_scope) AND cache_terminal_id=(SELECT terminal_id FROM pos_shared_scope)",
                "loyalty_customers",
                "default",
            ),
            sqlite_table_dataset_status(
                &conn,
                "SELECT MAX(updated_at), COUNT(*) FROM ecr_devices WHERE device_type = 'payment_terminal'",
                "payment_terminal_config",
                "default",
            ),
        ];

        let menu_status = conn
            .query_row(
                "SELECT MAX(updated_at), COUNT(*) FROM menu_cache",
                [],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            )
            .map(|(synced_at, count)| DatasetStatus {
                cache_key: "menu_cache".to_string(),
                scope_key: "default".to_string(),
                synced_at,
                available: count > 0,
                source: "sqlite",
                item_count: Some(count.max(0) as usize),
            })
            .unwrap_or(DatasetStatus {
                cache_key: "menu_cache".to_string(),
                scope_key: "default".to_string(),
                synced_at: None,
                available: false,
                source: "sqlite",
                item_count: None,
            });
        datasets.push(menu_status);

        let printer_profile_status = conn
            .query_row(
                "SELECT MAX(updated_at), COUNT(*) FROM printer_profiles",
                [],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            )
            .map(|(synced_at, count)| DatasetStatus {
                cache_key: "printer_profiles".to_string(),
                scope_key: "local".to_string(),
                synced_at,
                available: count > 0,
                source: "sqlite",
                item_count: Some(count.max(0) as usize),
            })
            .unwrap_or(DatasetStatus {
                cache_key: "printer_profiles".to_string(),
                scope_key: "local".to_string(),
                synced_at: None,
                available: false,
                source: "sqlite",
                item_count: None,
            });
        datasets.push(printer_profile_status);

        let staff_auth_status = conn
            .query_row(
                "SELECT setting_value, updated_at
             FROM local_settings
             WHERE setting_category = ?1 AND setting_key = ?2
             LIMIT 1",
                params![
                    STAFF_AUTH_CACHE_CATEGORY,
                    format!("branch_{}", branch_id.trim())
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map(|row| match row {
                Some((raw, synced_at)) => {
                    let payload = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
                    let item_count = payload
                        .get("staff")
                        .and_then(Value::as_array)
                        .map(|staff| staff.len());
                    DatasetStatus {
                        cache_key: "staff_auth_cache".to_string(),
                        scope_key: format!("branch_{}", branch_id.trim()),
                        synced_at,
                        available: item_count.map(|count| count > 0).unwrap_or(false),
                        source: "local_settings",
                        item_count,
                    }
                }
                None => DatasetStatus {
                    cache_key: "staff_auth_cache".to_string(),
                    scope_key: format!("branch_{}", branch_id.trim()),
                    synced_at: None,
                    available: false,
                    source: "local_settings",
                    item_count: None,
                },
            })
            .unwrap_or(DatasetStatus {
                cache_key: "staff_auth_cache".to_string(),
                scope_key: format!("branch_{}", branch_id.trim()),
                synced_at: None,
                available: false,
                source: "local_settings",
                item_count: None,
            });
        datasets.push(staff_auth_status);
        drop(conn);

        let module_status = read_module_cache(&db)
            .ok()
            .map(|payload| DatasetStatus {
                cache_key: "modules".to_string(),
                scope_key: "default".to_string(),
                synced_at: payload
                    .get("apiTimestamp")
                    .and_then(Value::as_str)
                    .map(|value| value.to_string()),
                available: payload
                    .get("apiModules")
                    .and_then(Value::as_array)
                    .map(|items| !items.is_empty())
                    .unwrap_or(false),
                source: "file",
                item_count: payload
                    .get("apiModules")
                    .and_then(Value::as_array)
                    .map(|items| items.len()),
            })
            .unwrap_or(DatasetStatus {
                cache_key: "modules".to_string(),
                scope_key: "default".to_string(),
                synced_at: None,
                available: false,
                source: "file",
                item_count: None,
            });
        datasets.push(module_status);

        let delivery_local_status = read_local_json(&db, DELIVERY_ZONES_LOCAL_KEY)
            .ok()
            .map(|payload| DatasetStatus {
                cache_key: "delivery_zones_local".to_string(),
                scope_key: "default".to_string(),
                synced_at: payload
                    .get("syncedAt")
                    .or_else(|| payload.get("updatedAt"))
                    .and_then(Value::as_str)
                    .map(|value| value.to_string()),
                available: payload
                    .get("zones")
                    .and_then(Value::as_array)
                    .map(|zones| !zones.is_empty())
                    .unwrap_or(false),
                source: "local_settings",
                item_count: payload
                    .get("zones")
                    .and_then(Value::as_array)
                    .map(|zones| zones.len()),
            })
            .unwrap_or(DatasetStatus {
                cache_key: "delivery_zones_local".to_string(),
                scope_key: "default".to_string(),
                synced_at: None,
                available: false,
                source: "local_settings",
                item_count: None,
            });
        datasets.push(delivery_local_status);

        if let Some(terminal_id) = terminal_id.as_deref() {
            advisory_datasets.push(cached_admin_get_dataset_status(
                &db,
                &format!("/api/pos/settings/{terminal_id}"),
                "pos_settings",
                "default",
            ));
            advisory_datasets.push(cached_admin_get_dataset_status(
                &db,
                &format!("/api/pos/settings/{terminal_id}?category=menu"),
                "menu_settings",
                "default",
            ));
        } else {
            advisory_datasets.push(DatasetStatus {
                cache_key: "pos_settings".to_string(),
                scope_key: "default".to_string(),
                synced_at: None,
                available: false,
                source: "local_settings",
                item_count: None,
            });
            advisory_datasets.push(DatasetStatus {
                cache_key: "menu_settings".to_string(),
                scope_key: "default".to_string(),
                synced_at: None,
                available: false,
                source: "local_settings",
                item_count: None,
            });
        }

        advisory_datasets.extend([
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/integrations",
                "integrations_config",
                "default",
            ),
            cached_admin_get_dataset_status(&db, "/api/pos/mydata/config", "mydata_config", "default"),
            cached_admin_get_dataset_status(&db, "/api/pos/kiosk/status", "kiosk_status", "default"),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/kiosk/orders?limit=10",
                "kiosk_orders",
                "default",
            ),
            // The customer display reads only local orders and kitchen stages (no fetch, DB read or provider).
            customer_display_feed_status(),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/analytics?time_range=today",
                "analytics_today",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/analytics?time_range=week",
                "analytics_week",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/analytics?time_range=month",
                "analytics_month",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/delivery-zones",
                "delivery_zones_page",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/map-analytics?time_range=30d",
                "delivery_zone_analytics",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/sync/inventory_items?limit=2000",
                "inventory_items",
                "default",
            ),
            cached_admin_get_dataset_status(&db, "/api/pos/suppliers", "suppliers", "default"),
            cached_admin_get_dataset_status(&db, "/api/pos/coupons", "coupons_page", "default"),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/reservations",
                "reservations_page",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/appointments",
                "appointments_page",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/drive-through",
                "drive_through_page",
                "default",
            ),
            cached_admin_get_dataset_status(&db, "/api/pos/rooms", "rooms_page", "default"),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/housekeeping?status=all",
                "housekeeping_page",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/guest-billing",
                "guest_billing_page",
                "default",
            ),
            cached_admin_get_dataset_status(&db, "/api/pos/products", "products_page", "default"),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/product-categories",
                "product_categories_page",
                "default",
            ),
            cached_admin_get_dataset_status(
                &db,
                "/api/pos/products/low-stock",
                "products_low_stock_page",
                "default",
            ),
        ]);

        let required_missing: Vec<String> = datasets
            .iter()
            .filter(|dataset| {
                matches!(
                    dataset.cache_key.as_str(),
                    "menu_cache"
                        | "tables"
                        | "staff_schedule"
                        | "staff_auth_cache"
                        | "delivery_zones"
                        | "modules"
                ) && !dataset.available
            })
            .map(|dataset| dataset.cache_key.clone())
            .collect();
        let advisory_missing: Vec<String> = advisory_datasets
            .iter()
            .filter(|dataset| advisory_dataset_missing(dataset))
            .map(|dataset| dataset.cache_key.clone())
            .collect();

        Ok(json!({
            "success": true,
            "data": {
                "branchId": branch_id,
                "generatedAt": Utc::now().to_rfc3339(),
                "datasets": datasets.into_iter().map(|dataset| json!({
                    "cacheKey": dataset.cache_key,
                    "scopeKey": dataset.scope_key,
                    "syncedAt": dataset.synced_at,
                    "available": dataset.available,
                    "source": dataset.source,
                    "itemCount": dataset.item_count,
                })).collect::<Vec<Value>>(),
                "advisoryDatasets": advisory_datasets.into_iter().map(|dataset| json!({
                    "cacheKey": dataset.cache_key,
                    "scopeKey": dataset.scope_key,
                    "syncedAt": dataset.synced_at,
                    "available": dataset.available,
                    "source": dataset.source,
                    "itemCount": dataset.item_count,
                })).collect::<Vec<Value>>(),
                "hasRequiredCoreData": required_missing.is_empty(),
                "missingRequiredDatasets": required_missing,
                "missingAdvisoryDatasets": advisory_missing,
            }
        }))
    })
    .await
}

const LOCAL_ONLY_UNSUPPORTED: &str = "local_only_unsupported";

/// Retired native cloud feed: the customer display reads only local orders and
/// kitchen stages, so this status is explicit and never backed by a cache.
fn customer_display_feed_status() -> DatasetStatus {
    DatasetStatus {
        cache_key: "customer_display_feed".to_string(),
        scope_key: "default".to_string(),
        synced_at: None,
        available: false,
        source: LOCAL_ONLY_UNSUPPORTED,
        item_count: None,
    }
}

/// A local-only dataset has no cloud copy, so it is never missing cloud data.
fn advisory_dataset_missing(dataset: &DatasetStatus) -> bool {
    !dataset.available && dataset.source != LOCAL_ONLY_UNSUPPORTED
}

#[cfg(test)]
mod stale_write_tests {
    use super::*;

    #[test]
    fn till_screen_catalogue_is_scoped_and_replaced_atomically() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        for (key, value) in [
            ("organization_id", "org"),
            ("branch_id", "branch"),
            ("terminal_id", "till"),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        let scope = json!(["org", "branch", "till"]).to_string();
        let mut arg =
            json!({"scope":scope, "snapshot":json!({"rows":["a".repeat(6_000_000)]}).to_string()});
        save_product_catalog(&conn, &arg).unwrap();
        assert_eq!(
            read_product_catalog(&conn, &arg).unwrap().unwrap().len(),
            6_000_013
        );
        arg["snapshot"] = json!("new");
        save_product_catalog(&conn, &arg).unwrap();
        assert_eq!(
            read_product_catalog(&conn, &arg).unwrap().as_deref(),
            Some("new")
        );
        db::set_setting(&conn, "terminal", "organization_id", "other").unwrap();
        assert!(read_product_catalog(&conn, &arg).is_err());
        assert!(save_product_catalog(&conn, &arg).is_err());
        db::set_setting(&conn, "terminal", "organization_id", "org").unwrap();
        arg["snapshot"] = Value::Null;
        save_product_catalog(&conn, &arg).unwrap();
        assert!(read_product_catalog(&conn, &arg).unwrap().is_none());
    }

    #[test]
    fn retired_customer_display_feed_is_local_only_and_never_missing_cloud_data() {
        let status = customer_display_feed_status();
        assert_eq!(status.cache_key, "customer_display_feed");
        assert_eq!(status.scope_key, "default");
        assert_eq!(status.synced_at, None);
        assert!(!status.available);
        assert_eq!(status.source, "local_only_unsupported");
        assert_eq!(status.item_count, None);
        assert!(!advisory_dataset_missing(&status));
        // A cloud-backed advisory cache without data is still reported missing.
        let uncached_cloud = DatasetStatus {
            cache_key: "kiosk_status".to_string(),
            scope_key: "default".to_string(),
            synced_at: None,
            available: false,
            source: "local_settings",
            item_count: None,
        };
        assert!(advisory_dataset_missing(&uncached_cloud));
        let cached_cloud = DatasetStatus {
            available: true,
            ..uncached_cloud
        };
        assert!(!advisory_dataset_missing(&cached_cloud));
    }

    fn cached_tables() -> Value {
        json!({
            "success": true,
            "tables": [
                { "id": "table-1", "status": "available", "updated_at": "2026-09-16T10:00:00Z" },
                { "id": "table-2", "status": "available" }
            ]
        })
    }

    #[test]
    fn finish_work_table_refresh_replaces_both_balances_and_releases_closed_checks() {
        let mut data = cached_tables();
        data["tables"][0]["unpaid_balance"] = json!(30);
        for due in [json!(10), json!(0), Value::Null] {
            apply_open_sessions(
                &mut data,
                &[json!({
                    "primary_table_id":"table-1", "id":"open", "active_order_id":"order",
                    "balance":if due.is_null() { Value::Null } else { json!({"outstanding_balance":due}) }
                })],
                false,
            );
            assert_eq!(data["tables"][0]["unpaid_balance"], due);
        }
        apply_open_sessions(
            &mut data,
            &[json!({"primary_table_id":"table-1","id":"open","status":"closed"})],
            false,
        );
        let table = &data["tables"][0];
        assert_eq!(table["status"], "available");
        for key in [
            "current_order_id",
            "table_session_id",
            "balance",
            "unpaid_balance",
            "occupied_since",
            "guest_count",
        ] {
            assert!(table[key].is_null(), "{key}");
        }
    }

    #[test]
    fn finish_work_reopens_scoped_checks_without_a_directory() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        for (key, value) in [
            ("organization_id", "org"),
            ("branch_id", "branch"),
            ("terminal_id", "till"),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        let snapshot = json!({
            "id":"11111111-1111-4111-8111-111111111111","organization_id":"org","branch_id":"branch",
            "active_order_id":"22222222-2222-4222-8222-222222222222","status":"open","snapshot_revision":3,
            "primary_table_id":"table","primary_table_number":"12",
            "order":{"id":"22222222-2222-4222-8222-222222222222","owner_terminal_id":"till","order_items":[]},
            "payments":[],"items":[],"tables":[{"table_id":"table","released_at":null}],
            "balance":{"order_total":40,"outstanding_balance":40,"paid_total":0,"tip_total":0}
        });
        crate::table_session_cache::save(&conn, &snapshot).unwrap();
        let first = finishing_tables(&conn, "branch").unwrap();
        assert_eq!(first["tables"][0]["unpaid_balance"], 40);
        assert_eq!(first, finishing_tables(&conn, "branch").unwrap());
        // A partial directory write for a different table cannot close this one.
        cache_payload(
            &conn,
            "branch",
            CACHE_KEY_TABLES,
            "all",
            &json!({"tables":[
                {"id":"other","organization_id":"org","branch_id":"branch","status":"available"}
            ]}),
        )
        .unwrap();
        conn.execute(
            "UPDATE table_session_snapshots_v1 SET captured_at='2025-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
        let again = finishing_tables(&conn, "branch").unwrap();
        assert_eq!(again["tables"][1]["unpaid_balance"], 40);
        cache_payload(&conn, "branch", CACHE_KEY_TABLES, "all", &json!({"tables":[
            {"id":"table","organization_id":"org","branch_id":"branch","status":"occupied","table_number":"12"}
        ]})).unwrap();
        assert_eq!(
            finishing_tables(&conn, "branch").unwrap()["tables"][0]["unpaid_balance"],
            40
        );
        db::set_setting(&conn, "terminal", "organization_id", "other").unwrap();
        assert_eq!(
            finishing_tables(&conn, "branch").unwrap()["tables"],
            json!([])
        );
    }

    #[test]
    fn finish_work_partial_snapshot_preserves_unseen_tables_and_adds_missing_tiles() {
        let mut data = cached_tables();
        data["tables"][0]["table_session_id"] = json!("unseen");
        apply_open_sessions(
            &mut data,
            &[
                json!({"primary_table_id":"new","id":"session","status":"open",
            "table_number":"12","balance":{"outstanding_balance":40}}),
            ],
            false,
        );
        assert_eq!(data["tables"][0]["table_session_id"], "unseen");
        assert_eq!(data["tables"][2]["table_session_id"], "session");
        assert_eq!(data["tables"][2]["unpaid_balance"], 40);
    }

    #[test]
    fn finish_only_tables_use_saved_geometry_and_live_open_checks() {
        let mut tables = cached_tables();
        tables["tables"][1]["table_session_id"] = json!("closed");
        apply_open_sessions(
            &mut tables,
            &[
                json!({
                    "id":"open", "primary_table_id":"table-1", "active_order_id":"old-order"
                }),
                json!({"id":"closed","status":"closed"}),
            ],
            false,
        );
        assert_eq!(tables["tables"][0]["current_order_id"], "old-order");
        assert_eq!(tables["tables"][0]["table_session_id"], "open");
        assert!(tables["tables"][1]["table_session_id"].is_null());
    }

    #[test]
    fn first_offline_status_change_carries_the_server_stamp() {
        let mut payload = cached_tables();
        let (table, expected) = update_tables_cached_payload(
            &mut payload,
            "table-1",
            "occupied",
            "2026-09-16T10:05:00Z",
        )
        .expect("patch");
        assert_eq!(expected.as_deref(), Some("2026-09-16T10:00:00Z"));
        assert_eq!(
            table.get("status").and_then(Value::as_str),
            Some("occupied")
        );
        assert_eq!(
            table.get("server_updated_at").and_then(Value::as_str),
            Some("2026-09-16T10:00:00Z")
        );
        assert_eq!(
            table.get("updated_at").and_then(Value::as_str),
            Some("2026-09-16T10:05:00Z")
        );
    }

    #[test]
    fn later_offline_changes_to_the_same_row_carry_no_expectation() {
        let mut payload = cached_tables();
        update_tables_cached_payload(&mut payload, "table-1", "occupied", "2026-09-16T10:05:00Z")
            .expect("first");
        let (_, expected) = update_tables_cached_payload(
            &mut payload,
            "table-1",
            "cleaning",
            "2026-09-16T10:06:00Z",
        )
        .expect("second");
        assert_eq!(expected, None);
    }

    #[test]
    fn a_row_never_seen_from_the_server_carries_no_expectation() {
        let mut payload = cached_tables();
        let (_, expected) = update_tables_cached_payload(
            &mut payload,
            "table-2",
            "occupied",
            "2026-09-16T10:05:00Z",
        )
        .expect("patch");
        assert_eq!(expected, None);
        assert!(update_tables_cached_payload(&mut payload, "missing", "occupied", "now").is_err());
    }
}
