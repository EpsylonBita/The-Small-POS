use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tauri::{Emitter, Manager};
use uuid::Uuid;

use crate::database_lock::run_blocking_command;
use crate::{db, menu, read_local_setting, storage, sync_queue, value_str};

use super::api_bridge::{
    cache_admin_get_response, list_cached_admin_get_paths, read_cached_admin_get_response,
};

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

/// Complete unresolved inventory overlays; unlike the queue UI this has no 500-row cap.
// On the blocking pool, never the window thread or a runtime worker: it reads
// the main connection and the terminal credentials (field incident, see
// database_lock.rs).
#[tauri::command]
pub async fn inventory_snapshot_overlays(app: tauri::AppHandle) -> Result<Value, String> {
    run_blocking_command("inventory_snapshot_overlays", move || {
        let db = app.state::<db::DbState>();
        let org = organization_id(&db, &json!({}));
        let branch = branch_id(&db, &json!({}));
        let conn = db
            .lock_traced("inventory_snapshot_overlays")
            .map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT table_name, record_id, data FROM parity_sync_queue
         WHERE organization_id = ?1 AND table_name IN ('products', 'inventory_adjustments')
         AND status IN ('pending', 'processing', 'failed', 'conflict') ORDER BY created_at, rowid",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![org], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut overlays = Vec::new();
        for row in rows {
            let (table, id, payload) = row.map_err(|e| e.to_string())?;
            let data: Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
            if data
                .get("branch_id")
                .and_then(Value::as_str)
                .is_some_and(|id| id != branch)
            {
                continue;
            }
            overlays.push(json!({ "table": table, "id": id, "data": data }));
        }
        Ok(json!(overlays))
    })
    .await
}

fn object_payload(arg0: Option<Value>, arg1: Option<Value>) -> Result<Value, String> {
    let payload = crate::parse_channel_payload(arg0, arg1);
    if payload.is_object() {
        Ok(payload)
    } else {
        Err("Expected object payload".to_string())
    }
}

fn read_string(payload: &Value, keys: &[&str]) -> Option<String> {
    value_str(payload, keys).map(|value| value.trim().to_string())
}

fn read_bool(payload: &Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(value) = payload.get(*key) {
            if let Some(boolean) = value.as_bool() {
                return Some(boolean);
            }
            if let Some(text) = value.as_str() {
                let trimmed = text.trim();
                if trimmed.eq_ignore_ascii_case("true") {
                    return Some(true);
                }
                if trimmed.eq_ignore_ascii_case("false") {
                    return Some(false);
                }
            }
        }
    }
    None
}

fn read_i64(payload: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(value) = payload.get(*key) {
            if let Some(number) = value.as_i64() {
                return Some(number);
            }
            if let Some(number) = value.as_u64() {
                return Some(number as i64);
            }
            if let Some(text) = value.as_str() {
                if let Ok(parsed) = text.trim().parse::<i64>() {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn read_f64(payload: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(value) = payload.get(*key) {
            if let Some(number) = value.as_f64() {
                return Some(number);
            }
            if let Some(text) = value.as_str() {
                if let Ok(parsed) = text.trim().parse::<f64>() {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn temp_id(prefix: &str) -> String {
    format!("local-{prefix}-{}", Uuid::new_v4())
}

fn organization_id(db: &db::DbState, payload: &Value) -> String {
    read_string(payload, &["organization_id", "organizationId"])
        .or_else(|| storage::get_credential("organization_id"))
        .or_else(|| read_local_setting(db, "terminal", "organization_id"))
        .unwrap_or_else(|| "pending-org".to_string())
}

fn branch_id(db: &db::DbState, payload: &Value) -> String {
    read_string(payload, &["branch_id", "branchId"])
        .or_else(|| storage::get_credential("branch_id"))
        .or_else(|| read_local_setting(db, "terminal", "branch_id"))
        .unwrap_or_default()
}

/// Remember the server-origin `updated_at` of a cached row the first time it is
/// changed offline, so the queued replay can carry it as `expected_updated_at`
/// and the server can refuse to clobber a newer row (409 `STALE_WRITE`; module
/// audit closure, 2026-09-16). Returns that stamp only on the first change: a
/// row that already carries `server_updated_at` has a replay of this terminal's
/// own earlier change ahead of it, and that replay must not make the next one
/// look stale. The marker disappears when the cache is next rewritten from the
/// server.
pub(crate) fn capture_server_updated_at(object: &mut Map<String, Value>) -> Option<String> {
    if object
        .get("server_updated_at")
        .and_then(Value::as_str)
        .is_some()
    {
        return None;
    }
    let stamp = object
        .get("updated_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)?;
    object.insert(
        "server_updated_at".to_string(),
        Value::String(stamp.clone()),
    );
    Some(stamp)
}

fn set_object_field(object: &mut Map<String, Value>, key: &str, value: Value) {
    object.insert(key.to_string(), value);
}

fn enqueue_parity_item(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    operation: &str,
    payload: &Value,
    module_type: &str,
    conflict_strategy: &str,
) -> Result<String, String> {
    sync_queue::enqueue_payload_item(
        conn,
        table_name,
        record_id,
        operation,
        payload,
        Some(0),
        Some(module_type),
        Some(conflict_strategy),
        Some(1),
    )
}

fn emit_queue_hint(app: &tauri::AppHandle, module_type: &str) {
    let _ = app.emit(
        "sync:status",
        json!({
            "queuedRemote": 1,
            "moduleType": module_type,
        }),
    );
}

fn get_array_mut_path<'a>(root: &'a mut Value, path: &[&str]) -> Option<&'a mut Vec<Value>> {
    let mut current = root;
    for segment in path {
        current = current.get_mut(*segment)?;
    }
    current.as_array_mut()
}

fn upsert_array_record(items: &mut Vec<Value>, record: &Value) -> Value {
    let record_id = record
        .get("id")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();

    if !record_id.is_empty() {
        for item in items.iter_mut() {
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .map(|value| value.trim().to_string())
                .unwrap_or_default();
            if item_id == record_id {
                *item = record.clone();
                return record.clone();
            }
        }
    }

    items.push(record.clone());
    record.clone()
}

fn update_array_record<F>(items: &mut [Value], record_id: &str, mut updater: F) -> Option<Value>
where
    F: FnMut(&mut Map<String, Value>),
{
    for item in items.iter_mut() {
        let item_id = item
            .get("id")
            .or_else(|| item.get("product_id"))
            .and_then(Value::as_str)
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        if item_id != record_id {
            continue;
        }
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        updater(object);
        return Some(Value::Object(object.clone()));
    }
    None
}

fn patch_cached_admin_paths<F>(db: &db::DbState, prefix: &str, mut patcher: F) -> Result<(), String>
where
    F: FnMut(&str, &mut Value) -> Result<bool, String>,
{
    let mut paths = list_cached_admin_get_paths(db, &[prefix.to_string()])?;
    if paths.iter().all(|path| path != prefix) {
        paths.push(prefix.to_string());
    }
    paths.sort();
    paths.dedup();

    for path in paths {
        let Some((mut cached, _)) = read_cached_admin_get_response(db, &path) else {
            continue;
        };
        if patcher(&path, &mut cached)? {
            cache_admin_get_response(db, &path, &cached)?;
        }
    }

    Ok(())
}

// Flag edits replace an entire section. Recheck both the terminal binding and
// section version after serialization, without holding the database lock while
// processing the catalogue. Legacy snapshots have no store identity yet.
fn menu_patch_version(conn: &Connection, section: &str) -> Result<String, String> {
    if super::settings::read_terminal_connection_rebind_markers(conn)? {
        return Err("TERMINAL_REBIND_PENDING".into());
    }
    conn.query_row(
        "SELECT json_array(version,
            (SELECT data FROM menu_cache WHERE cache_key = ?2),
            (SELECT setting_value FROM local_settings WHERE setting_category = 'terminal' AND setting_key = 'organization_id'),
            (SELECT setting_value FROM local_settings WHERE setting_category = 'terminal' AND setting_key = 'branch_id'),
            (SELECT setting_value FROM local_settings WHERE setting_category = 'terminal' AND setting_key = 'terminal_id'))
         FROM menu_cache WHERE cache_key = ?1",
        params![section, menu::MENU_IDENTITY_KEY],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| format!("read menu patch version: {error}"))?
    .ok_or_else(|| "Menu cache item not found locally".to_string())
}

fn write_menu_section(
    db: &db::DbState,
    section: &str,
    payload: &[Value],
    expected: &str,
) -> Result<(), String> {
    let json_str = serde_json::to_string(payload)
        .map_err(|e| format!("serialize menu section {section}: {e}"))?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    db::with_immediate_admission(&conn, || {
        if menu_patch_version(&conn, section)? != expected {
            return Err("Menu changed during offline edit".into());
        }
        update_cached_section(&conn, section, &json_str)
    })
}

fn update_cached_section(conn: &Connection, section: &str, data: &str) -> Result<(), String> {
    let changed = conn
        .execute(
            "UPDATE menu_cache SET data=?1, version=?2, updated_at=datetime('now')
             WHERE cache_key=?3",
            params![data, format!("offline:{}", Uuid::new_v4()), section],
        )
        .map_err(|e| format!("update menu cache {section}: {e}"))?;
    if changed != 1 {
        return Err("Menu cache item not found locally".into());
    }
    Ok(())
}

pub(crate) fn patch_menu_flag(
    db: &db::DbState,
    section: &str,
    item_id: &str,
    field: &str,
    value: bool,
) -> Result<Value, String> {
    let version = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        menu_patch_version(&conn, section)?
    };
    let mut items = match section {
        "categories" => menu::get_categories(db),
        "subcategories" => menu::get_subcategories(db),
        "ingredients" => menu::get_ingredients(db),
        "combos" => menu::get_combos(db),
        _ => Vec::new(),
    };
    let updated = edit_menu_flag(&mut items, item_id, field, value)?;
    write_menu_section(db, section, &items, &version)?;
    Ok(updated)
}

// The caller owns the transaction, including the scope check and queue entry.
// Support and staff may only edit existing sections of the current catalogue.
pub(crate) fn patch_menu_flag_in_connection(
    conn: &Connection,
    section: &str,
    mut items: Vec<Value>,
    item_id: &str,
    field: &str,
    value: bool,
) -> Result<Value, String> {
    if super::settings::read_terminal_connection_rebind_markers(conn)? {
        return Err("TERMINAL_REBIND_PENDING".into());
    }
    let updated = edit_menu_flag(&mut items, item_id, field, value)?;
    let data = serde_json::to_string(&items).map_err(|e| e.to_string())?;
    update_cached_section(conn, section, &data)?;
    Ok(updated)
}

fn edit_menu_flag(
    items: &mut [Value],
    item_id: &str,
    field: &str,
    value: bool,
) -> Result<Value, String> {
    let now = now_rfc3339();
    let updated = update_array_record(items, item_id, |object| {
        set_object_field(object, field, Value::Bool(value));
        set_object_field(object, "updated_at", Value::String(now.clone()));
        set_object_field(object, "updatedAt", Value::String(now.clone()));
    })
    .ok_or_else(|| "Menu cache item not found locally".to_string())?;
    Ok(updated)
}

#[cfg(test)]
mod menu_patch_tests {
    use super::*;

    #[test]
    fn stale_offline_flag_cannot_replace_a_new_catalogue_or_cross_a_rebind() {
        let database = crate::tests::harness::TestDb::open();
        let db = &database.state;
        let original = {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO menu_cache (id, cache_key, data, version)
                 VALUES ('section', 'categories', '[]', 'v1')",
                [],
            )
            .unwrap();
            menu_patch_version(&conn, "categories").unwrap()
        };
        let fresh = [json!({"id": "fresh"})];
        write_menu_section(db, "categories", &fresh, &original).unwrap();
        assert!(write_menu_section(db, "categories", &[], &original).is_err());
        let before_rebind = {
            let conn = db.conn.lock().unwrap();
            let version = menu_patch_version(&conn, "categories").unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "new-branch").unwrap();
            version
        };
        assert!(write_menu_section(db, "categories", &[], &before_rebind).is_err());
        let conn = db.conn.lock().unwrap();
        let data: String = conn
            .query_row(
                "SELECT data FROM menu_cache WHERE cache_key = 'categories'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(data, serde_json::to_string(&fresh).unwrap());
        db::set_setting(
            &conn,
            "sync",
            crate::commands::settings::TERMINAL_CONNECTION_REBIND_PENDING_KEY,
            "1",
        )
        .unwrap();
        assert_eq!(
            menu_patch_version(&conn, "categories").unwrap_err(),
            "TERMINAL_REBIND_PENDING"
        );
    }
}

fn patch_inventory_cache(
    db: &db::DbState,
    product_id: &str,
    adjustment: f64,
) -> Result<Option<Value>, String> {
    let mut updated: Option<Value> = None;
    patch_cached_admin_paths(db, "/api/pos/inventory", |_path, data| {
        let items = if let Some(items) = get_array_mut_path(data, &["inventory"]) {
            items
        } else if let Some(items) = get_array_mut_path(data, &["data"]) {
            items
        } else {
            return Ok(false);
        };
        let now = now_rfc3339();
        let result = update_array_record(items, product_id, |object| {
            // Module audit 2026-09-16: quantities are numeric (2.5 kg); reading them as i64
            // turned a fractional stock into 0 before applying the adjustment.
            let current = object
                .get("stock_quantity")
                .or_else(|| object.get("quantity"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let next_quantity = ((current + adjustment) * 1000.0).round() / 1000.0;
            set_object_field(object, "stock_quantity", Value::from(next_quantity));
            set_object_field(object, "quantity", Value::from(next_quantity));
            set_object_field(object, "updated_at", Value::String(now.clone()));
        });
        if let Some(value) = result {
            updated = Some(value);
            return Ok(true);
        }
        Ok(false)
    })?;
    Ok(updated)
}

fn patch_coupon_caches(db: &db::DbState, record: &Value) -> Result<(), String> {
    patch_cached_admin_paths(db, "/api/pos/coupons", |_path, data| {
        let Some(items) = get_array_mut_path(data, &["coupons"]) else {
            return Ok(false);
        };
        upsert_array_record(items, record);
        Ok(true)
    })
}

fn patch_coupon_active_state(
    db: &db::DbState,
    coupon_id: &str,
    is_active: bool,
) -> Result<Option<Value>, String> {
    let mut updated: Option<Value> = None;
    patch_cached_admin_paths(db, "/api/pos/coupons", |_path, data| {
        let Some(items) = get_array_mut_path(data, &["coupons"]) else {
            return Ok(false);
        };
        let result = update_array_record(items, coupon_id, |object| {
            set_object_field(object, "is_active", Value::Bool(is_active));
            set_object_field(object, "updated_at", Value::String(now_rfc3339()));
        });
        if let Some(value) = result {
            updated = Some(value);
            return Ok(true);
        }
        Ok(false)
    })?;
    Ok(updated)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InventoryAdjustPayload {
    #[serde(alias = "product_id", alias = "id")]
    product_id: String,
    adjustment: f64,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    notes: Option<String>,
}

#[tauri::command]
pub async fn offline_inventory_adjust(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_inventory_adjust", move || {
        let db = app.state::<db::DbState>();
        let payload_value = object_payload(arg0, arg1)?;
        let payload: InventoryAdjustPayload = serde_json::from_value(payload_value.clone())
            .map_err(|e| format!("Invalid inventory adjustment payload: {e}"))?;
        let product_id = payload.product_id.trim().to_string();
        if product_id.is_empty() {
            return Err("Missing product_id".to_string());
        }

        let _ = patch_inventory_cache(&db, &product_id, payload.adjustment)?;
        // One idempotency key per queued adjustment (module audit 2026-09-16): a replay after a
        // lost acknowledgement must not apply the delta twice.
        let queue_payload = json!({
            "product_id": product_id,
            "adjustment": payload.adjustment,
            "reason": payload.reason.unwrap_or_else(|| "count".to_string()),
            "notes": payload.notes,
            "idempotency_key": format!("tauri-inventory-{}", Uuid::new_v4()),
            "organization_id": organization_id(&db, &payload_value),
            "branch_id": branch_id(&db, &payload_value),
        });

        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "inventory_adjustments",
                queue_payload
                    .get("product_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "inventory",
                "manual",
            )?
        };

        let _ = app.emit(
            "inventory_adjusted",
            json!({
                "productId": queue_payload.get("product_id"),
                "adjustment": queue_payload.get("adjustment"),
                "queued": true,
                "queueId": queue_id,
            }),
        );
        emit_queue_hint(&app, "inventory");

        Ok(json!({
            "success": true,
            "data": {
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn offline_coupon_upsert(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_coupon_upsert", move || {
        let db = app.state::<db::DbState>();
        let mut payload = object_payload(arg0, arg1)?;
        let now = now_rfc3339();
        let operation = if read_string(&payload, &["id"]).is_some() {
            "UPDATE"
        } else {
            "INSERT"
        };
        let coupon_id = read_string(&payload, &["id"]).unwrap_or_else(|| temp_id("coupon"));
        let resolved_branch_id = branch_id(&db, &payload);
        let resolved_organization_id = organization_id(&db, &payload);
        let Some(object) = payload.as_object_mut() else {
            return Err("Coupon payload must be an object".to_string());
        };
        set_object_field(object, "id", Value::String(coupon_id.clone()));
        set_object_field(object, "updated_at", Value::String(now.clone()));
        if operation == "INSERT" {
            set_object_field(object, "created_at", Value::String(now.clone()));
            object
                .entry("usage_count".to_string())
                .or_insert(Value::from(0));
        }
        object
            .entry("branch_id".to_string())
            .or_insert(Value::String(resolved_branch_id));
        object
            .entry("organization_id".to_string())
            .or_insert(Value::String(resolved_organization_id));

        patch_coupon_caches(&db, &payload)?;

        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "coupons",
                &coupon_id,
                operation,
                &payload,
                "promotions",
                "manual",
            )?
        };

        let _ = app.emit(
            "coupon_updated",
            json!({
                "coupon": payload,
                "queued": true,
                "queueId": queue_id,
            }),
        );
        emit_queue_hint(&app, "promotions");

        Ok(json!({
            "success": true,
            "data": {
                "coupon": payload,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn offline_coupon_set_active(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_coupon_set_active", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let coupon_id = read_string(&payload, &["couponId", "coupon_id", "id"])
            .ok_or_else(|| "Missing coupon id".to_string())?;
        let is_active = read_bool(&payload, &["isActive", "is_active"])
            .ok_or_else(|| "Missing coupon active state".to_string())?;
        let updated_coupon = patch_coupon_active_state(&db, &coupon_id, is_active)?;

        let queue_payload = json!({
            "id": coupon_id,
            "is_active": is_active,
            "organization_id": organization_id(&db, &payload),
            "branch_id": branch_id(&db, &payload),
        });

        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "coupons",
                queue_payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "promotions",
                "manual",
            )?
        };

        let _ = app.emit(
            "coupon_updated",
            json!({
                "couponId": queue_payload.get("id"),
                "isActive": is_active,
                "queued": true,
                "queueId": queue_id,
            }),
        );
        emit_queue_hint(&app, "promotions");

        Ok(json!({
            "success": true,
            "data": {
                "coupon": updated_coupon,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

fn build_local_reservation(db: &db::DbState, payload: &Value) -> Value {
    let now = now_rfc3339();
    let reservation_id = read_string(payload, &["id"]).unwrap_or_else(|| temp_id("reservation"));
    let reservation_date = read_string(payload, &["reservationDate", "reservation_date"])
        .unwrap_or_else(|| Utc::now().date_naive().to_string());
    let reservation_time = read_string(payload, &["reservationTime", "reservation_time"])
        .unwrap_or_else(|| "12:00".to_string());
    let reservation_datetime = format!("{reservation_date}T{reservation_time}:00");
    json!({
        "id": reservation_id,
        "organization_id": organization_id(db, payload),
        "branch_id": branch_id(db, payload),
        "reservation_number": read_string(payload, &["reservationNumber", "reservation_number"]).unwrap_or_else(|| format!("RES-{}", &Uuid::new_v4().simple().to_string()[..8].to_uppercase())),
        "customer_id": read_string(payload, &["customerId", "customer_id"]),
        "customer_name": read_string(payload, &["customerName", "customer_name"]).unwrap_or_else(|| "Walk-in".to_string()),
        "customer_phone": read_string(payload, &["customerPhone", "customer_phone"]).unwrap_or_default(),
        "customer_email": read_string(payload, &["customerEmail", "customer_email"]),
        "party_size": read_i64(payload, &["partySize", "party_size"]).unwrap_or(2),
        "table_id": read_string(payload, &["tableId", "table_id"]),
        "room_id": read_string(payload, &["roomId", "room_id"]),
        "room_number": read_string(payload, &["roomNumber", "room_number"]),
        "check_in_date": read_string(payload, &["checkInDate", "check_in_date"]),
        "check_out_date": read_string(payload, &["checkOutDate", "check_out_date"]),
        "reservation_date": reservation_date,
        "reservation_time": reservation_time,
        "reservation_datetime": reservation_datetime,
        "duration_minutes": read_i64(payload, &["durationMinutes", "duration_minutes"]).unwrap_or(90),
        "status": read_string(payload, &["status"]).unwrap_or_else(|| "pending".to_string()),
        "special_requests": read_string(payload, &["specialRequests", "special_requests"]),
        "notes": read_string(payload, &["notes"]),
        "confirmed_at": Value::Null,
        "seated_at": Value::Null,
        "completed_at": Value::Null,
        "cancelled_at": Value::Null,
        "cancellation_reason": read_string(payload, &["cancellation_reason", "cancellationReason"]),
        "created_at": now,
        "updated_at": now,
    })
}

fn patch_reservation_caches(db: &db::DbState, reservation: &Value) -> Result<(), String> {
    let reservation_id = read_string(reservation, &["id"]).unwrap_or_default();
    patch_cached_admin_paths(db, "/api/pos/reservations", |path, data| {
        let mut changed = false;
        if let Some(items) = get_array_mut_path(data, &["reservations"]) {
            upsert_array_record(items, reservation);
            changed = true;
        }
        if !reservation_id.is_empty() && path.ends_with(&format!("/{}", reservation_id)) {
            if let Some(object) = data.as_object_mut() {
                object.insert("reservation".to_string(), reservation.clone());
                changed = true;
            }
        }
        Ok(changed)
    })
}

/// Persist the document and the replay before returning success. The original
/// create and every follow-up keep their own queue identity.
fn persist_reservation_mutation(
    conn: &Connection,
    reservation: &Value,
    payload: &Value,
    operation: &str,
) -> Result<String, String> {
    let id = reservation["id"].as_str().ok_or("Missing reservation id")?;
    let org = reservation["organization_id"]
        .as_str()
        .ok_or("Missing organization")?;
    let branch = reservation["branch_id"].as_str().ok_or("Missing branch")?;
    crate::db::with_immediate_admission(conn, || {
        conn.execute_batch("SAVEPOINT reservation_write")
            .map_err(|e| e.to_string())?;
        let result = (|| {
            let local_id: Option<String> = conn
                .query_row(
                    "SELECT local_id FROM reservation_local_identity WHERE
          (local_id=?1 OR server_id=?1) AND organization_id=?2 AND branch_id=?3",
                    params![id, org, branch],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            conn.execute("INSERT INTO reservation_local_identity(local_id,server_id,organization_id,branch_id,data)
          VALUES(?1,?2,?3,?4,?5) ON CONFLICT(local_id) DO UPDATE SET data=excluded.data",
          params![local_id.as_deref().unwrap_or(id),if operation=="INSERT" {None} else {Some(id)},org,branch,reservation.to_string()]).map_err(|e|e.to_string())?;
            enqueue_parity_item(
                conn,
                "reservations",
                id,
                operation,
                payload,
                "hospitality",
                "manual",
            )
        })();
        if result.is_ok() {
            conn.execute_batch("RELEASE reservation_write")
        } else {
            conn.execute_batch("ROLLBACK TO reservation_write; RELEASE reservation_write")
        }
        .map_err(|e| e.to_string())?;
        result
    })
}

fn reservation_patch(base: &mut Value, payload: &Value) {
    for (snake, camel) in [
        ("customer_name", "customerName"),
        ("customer_phone", "customerPhone"),
        ("customer_email", "customerEmail"),
        ("party_size", "partySize"),
        ("table_id", "tableId"),
        ("reservation_date", "reservationDate"),
        ("reservation_time", "reservationTime"),
        ("duration_minutes", "durationMinutes"),
        ("special_requests", "specialRequests"),
        ("cancellation_reason", "cancellationReason"),
        ("notes", "notes"),
        ("status", "status"),
        ("room_id", "roomId"),
        ("room_number", "roomNumber"),
        ("check_in_date", "checkInDate"),
        ("check_out_date", "checkOutDate"),
    ] {
        if let Some(value) = payload.get(snake).or_else(|| payload.get(camel)) {
            base[snake] = value.clone();
        }
    }
    base["updated_at"] = json!(now_rfc3339());
}

#[tauri::command]
pub async fn offline_reservation_create(
    arg0: Option<Value>,
    arg1: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    let mut payload = object_payload(arg0, arg1)?;
    let org = organization_id(&db, &json!({}));
    let branch = branch_id(&db, &json!({}));
    if org == "pending-org" || branch.is_empty() {
        return Err("RESERVATION_SCOPE_REQUIRED".into());
    }
    payload["organization_id"] = json!(org);
    payload["branch_id"] = json!(branch);
    if read_string(&payload, &["reservationType"]).as_deref() == Some("room")
        || read_string(&payload, &["roomId", "room_id"]).is_some()
    {
        return super::api_bridge::api_fetch_from_admin(
            Some(json!({"path":"/api/pos/reservations","method":"POST","body":payload})),
            None,
            db,
        )
        .await;
    }
    let id = read_string(&payload, &["clientRequestId", "id"])
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    payload["id"] = json!(id);
    payload["clientRequestId"] = json!(id);
    let reservation = build_local_reservation(&db, &payload);
    let queue_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        persist_reservation_mutation(&conn, &reservation, &payload, "INSERT")?
    };
    let _ = patch_reservation_caches(&db, &reservation);
    let _ = app.emit(
        "reservation_updated",
        json!({"reservation":reservation,"queued":true}),
    );
    emit_queue_hint(&app, "hospitality");
    Ok(json!({"success":true,"data":{"reservation":reservation,"queueId":queue_id,"queued":true}}))
}

#[tauri::command]
pub async fn offline_reservation_update(
    arg0: Option<Value>,
    arg1: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    let mut payload = object_payload(arg0, arg1)?;
    if payload.get("status").and_then(Value::as_str) == Some("seated") {
        return Err("RESERVATION_SEATING_REQUIRES_CANONICAL_SESSION".into());
    }
    let id = read_string(&payload, &["reservationId", "reservation_id", "id"])
        .ok_or("Missing reservation id")?;
    let org = organization_id(&db, &json!({}));
    let branch = branch_id(&db, &json!({}));
    let stored = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT data FROM reservation_local_identity WHERE (local_id=?1 OR server_id=?1)
        AND organization_id=?2 AND branch_id=?3",
            params![id, org, branch],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
    };
    let mut reservation = stored.and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if reservation.is_none() {
        for path in list_cached_admin_get_paths(&db, &["/api/pos/reservations".into()])? {
            if let Some((cached, _)) = read_cached_admin_get_response(&db, &path) {
                let candidate = cached
                    .get("reservation")
                    .filter(|v| v["id"] == id)
                    .cloned()
                    .or_else(|| {
                        cached
                            .get("reservations")
                            .and_then(Value::as_array)
                            .and_then(|rows| rows.iter().find(|v| v["id"] == id).cloned())
                    });
                if candidate.is_some() {
                    reservation = candidate;
                    break;
                }
            }
        }
    }
    let mut reservation = reservation.ok_or("RESERVATION_NOT_CACHED")?;
    if reservation["organization_id"] != org || reservation["branch_id"] != branch {
        return Err("RESERVATION_SCOPE_MISMATCH".into());
    }
    if !reservation["room_id"].is_null() {
        return super::api_bridge::api_fetch_from_admin(Some(json!({"path":format!("/api/pos/reservations/{id}"),"method":"PATCH","body":payload})),None,db).await;
    }
    payload["organization_id"] = json!(org);
    payload["branch_id"] = json!(branch);
    reservation_patch(&mut reservation, &payload);
    payload["id"] = json!(id);
    let queue_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        persist_reservation_mutation(&conn, &reservation, &payload, "UPDATE")?
    };
    let _ = patch_reservation_caches(&db, &reservation);
    let _ = app.emit(
        "reservation_updated",
        json!({"reservation":reservation,"queued":true}),
    );
    emit_queue_hint(&app, "hospitality");
    Ok(json!({"success":true,"data":{"reservation":reservation,"queueId":queue_id,"queued":true}}))
}

fn default_end_time(start_time: &str, duration_minutes: i64) -> String {
    let parsed =
        chrono::DateTime::parse_from_rfc3339(start_time).map(|value| value.with_timezone(&Utc));
    match parsed {
        Ok(start) => (start + ChronoDuration::minutes(duration_minutes)).to_rfc3339(),
        Err(_) => start_time.to_string(),
    }
}

fn build_local_appointment(db: &db::DbState, payload: &Value) -> Value {
    let now = now_rfc3339();
    let appointment_id = read_string(payload, &["client_request_id", "id"])
        .unwrap_or_else(|| temp_id("appointment"));
    let start_time = read_string(payload, &["start_time", "startTime"]).unwrap_or_else(now_rfc3339);
    let duration_minutes =
        read_i64(payload, &["total_duration_minutes", "duration_minutes"]).unwrap_or(30);
    let end_time = read_string(payload, &["end_time", "endTime"])
        .unwrap_or_else(|| default_end_time(&start_time, duration_minutes));
    json!({
        "id": appointment_id,
        "client_request_id": appointment_id,
        "organization_id": organization_id(db, payload),
        "branch_id": branch_id(db, payload),
        "customer_id": read_string(payload, &["customer_id", "customerId"]),
        "customer_name": read_string(payload, &["customer_name", "customerName"]),
        "customer_phone": read_string(payload, &["customer_phone", "customerPhone"]),
        "customer_email": read_string(payload, &["customer_email", "customerEmail"]),
        "staff_id": read_string(payload, &["staff_id", "staffId"]),
        "service_id": read_string(payload, &["service_id", "serviceId"]),
        "start_time": start_time,
        "end_time": end_time,
        "status": read_string(payload, &["status"]).unwrap_or_else(|| "scheduled".to_string()),
        "notes": read_string(payload, &["notes"]),
        "created_at": now,
        "updated_at": now,
        "is_multi_service": payload.get("services").and_then(Value::as_array).map(|rows| !rows.is_empty()).unwrap_or(false),
        "total_duration_minutes": duration_minutes,
        "total_price": read_f64(payload, &["total_price", "totalPrice"]),
        "appointment_services": payload.get("services").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
        "appointment_resources": payload.get("resources").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
    })
}

fn patch_appointment_caches(db: &db::DbState, appointment: &Value) -> Result<(), String> {
    let appointment_id = read_string(appointment, &["id"]).unwrap_or_default();
    patch_cached_admin_paths(db, "/api/pos/appointments", |path, data| {
        let mut changed = false;
        if let Some(items) = get_array_mut_path(data, &["appointments"]) {
            upsert_array_record(items, appointment);
            changed = true;
        }
        if !appointment_id.is_empty() && path.ends_with(&format!("/{}", appointment_id)) {
            if let Some(object) = data.as_object_mut() {
                object.insert("appointment".to_string(), appointment.clone());
                changed = true;
            }
        }
        Ok(changed)
    })
}

fn merge_cached_appointment_status(
    db: &db::DbState,
    id: &str,
    status: &str,
    payload: &Value,
) -> Result<Value, String> {
    let org = organization_id(db, payload);
    let branch = branch_id(db, payload);
    let mut updated = None;
    patch_cached_admin_paths(db, "/api/pos/appointments", |_path, data| {
        let patch = |record: &mut Value| -> bool {
            if read_string(record, &["id"]).as_deref() != Some(id)
                || read_string(record, &["organization_id"]).as_deref() != Some(org.as_str())
                || read_string(record, &["branch_id"]).as_deref() != Some(branch.as_str())
            {
                return false;
            }
            record["status"] = json!(status);
            record["updated_at"] = json!(now_rfc3339());
            if status == "in_progress" {
                record["checked_in_at"] = json!(now_rfc3339());
            }
            true
        };
        let mut changed = false;
        if let Some(rows) = data.get_mut("appointments").and_then(Value::as_array_mut) {
            for row in rows {
                if patch(row) {
                    updated = Some(row.clone());
                    changed = true;
                }
            }
        }
        if let Some(row) = data.get_mut("appointment") {
            if patch(row) {
                updated = Some(row.clone());
                changed = true;
            }
        }
        Ok(changed)
    })?;
    updated.ok_or_else(|| "SALON_APPOINTMENT_NOT_CACHED".to_string())
}
#[tauri::command]
pub async fn offline_appointment_create(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_appointment_create", move || {
        let db = app.state::<db::DbState>();
        let mut payload = object_payload(arg0, arg1)?;
        let appointment = build_local_appointment(&db, &payload);
        let appointment_id = read_string(&appointment, &["id"]).unwrap_or_default();
        payload["client_request_id"] = Value::String(appointment_id.clone());
        patch_appointment_caches(&db, &appointment)?;

        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "appointments",
                &appointment_id,
                "INSERT",
                &payload,
                "salon",
                "manual",
            )?
        };

        let _ = app.emit(
            "appointment_updated",
            json!({
                "appointment": appointment,
                "queued": true,
                "queueId": queue_id,
            }),
        );
        emit_queue_hint(&app, "salon");

        Ok(json!({
            "success": true,
            "data": {
                "appointment": appointment,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn offline_appointment_update_status(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_appointment_update_status", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let appointment_id = read_string(&payload, &["appointmentId", "appointment_id", "id"])
            .ok_or_else(|| "Missing appointment id".to_string())?;
        let status = read_string(&payload, &["status"])
            .ok_or_else(|| "Missing appointment status".to_string())?;
        let org = organization_id(&db, &payload);
        let appointment_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            sync_queue::resolve_appointment_id(&conn, &org, &appointment_id)?
        };
        let appointment = merge_cached_appointment_status(&db, &appointment_id, &status, &payload)?;

        let queue_payload = json!({
            "id": appointment_id,
            "status": status,
            "cancellation_reason": read_string(&payload, &["cancellation_reason", "cancellationReason"]),
        });
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "appointments",
                queue_payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "salon",
                "manual",
            )?
        };

        let _ = app.emit(
            "appointment_updated",
            json!({
                "appointment": appointment,
                "queued": true,
                "queueId": queue_id,
            }),
        );
        emit_queue_hint(&app, "salon");

        Ok(json!({
            "success": true,
            "data": {
                "appointment": appointment,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

fn mutate_staff_schedule_locally(
    db: &db::DbState,
    payload: &Value,
    operation: &str,
) -> Result<Value, String> {
    let branch = storage::get_credential("branch_id").unwrap_or_else(|| branch_id(db, payload));
    if branch.trim().is_empty() {
        return Err("Missing branch id".to_string());
    }
    let id =
        read_string(payload, &["shift_id", "id"]).unwrap_or_else(|| Uuid::new_v4().to_string());
    Uuid::parse_str(&id).map_err(|_| {
        "Refresh this schedule before editing it: its server identity is not available".to_string()
    })?;
    let now = now_rfc3339();
    let mut shift = payload.clone();
    let object = shift
        .as_object_mut()
        .ok_or("Shift payload must be an object")?;
    object.insert("id".into(), json!(id));
    object.insert("shift_id".into(), json!(id));
    object.insert("branch_id".into(), json!(branch));
    object.insert(
        "organization_id".into(),
        json!(organization_id(db, &json!({}))),
    );
    object.insert("updated_at".into(), json!(now));
    if operation != "DELETE" {
        let staff = read_string(payload, &["staff_id", "staffId"]).ok_or("Missing staff_id")?;
        let start =
            read_string(payload, &["start_time", "startTime"]).ok_or("Missing start_time")?;
        let end = read_string(payload, &["end_time", "endTime"]).ok_or("Missing end_time")?;
        let start_date =
            chrono::DateTime::parse_from_rfc3339(&start).map_err(|_| "Invalid start time")?;
        let end_date =
            chrono::DateTime::parse_from_rfc3339(&end).map_err(|_| "Invalid end time")?;
        if end_date <= start_date {
            return Err("End time must be after start time".into());
        }
        object.insert("staff_id".into(), json!(staff));
        object.insert("start_time".into(), json!(start));
        object.insert("end_time".into(), json!(end));
        object.insert(
            "status".into(),
            json!(read_string(payload, &["status"]).unwrap_or_else(|| "scheduled".into())),
        );
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    crate::db::with_immediate_admission(&conn, || {
        conn.execute_batch("SAVEPOINT staff_schedule_mutation")
            .map_err(|e| e.to_string())?;
        let result = (|| {
            let queue_id = enqueue_parity_item(
                &conn,
                "salon_staff_shifts",
                &id,
                operation,
                &shift,
                "salon",
                "manual",
            )?;
            let mut statement = conn.prepare("SELECT scope_key, payload_json FROM branch_ops_cache WHERE branch_id = ?1 AND cache_key = 'staff_schedule'").map_err(|e| e.to_string())?;
            let cached = statement
                .query_map(params![branch], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            drop(statement);
            for (scope, encoded) in cached {
                let mut cached_payload: Value =
                    serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
                if let Some(rows) = get_array_mut_path(&mut cached_payload, &["shifts"]) {
                    if operation == "DELETE" {
                        rows.retain(|row| row.get("id").and_then(Value::as_str) != Some(&id));
                    } else {
                        upsert_array_record(rows, &shift);
                    }
                    conn.execute("UPDATE branch_ops_cache SET payload_json = ?1, version = ?2 WHERE branch_id = ?3 AND cache_key = 'staff_schedule' AND scope_key = ?4",
                    params![cached_payload.to_string(), format!("offline:{queue_id}"), branch, scope]).map_err(|e| e.to_string())?;
                }
            }
            Ok(
                json!({ "success": true, "data": { "shift": shift, "queueId": queue_id, "queued": true, "deleted": operation == "DELETE" } }),
            )
        })();
        match result {
            Ok(value) => {
                conn.execute_batch("RELEASE staff_schedule_mutation")
                    .map_err(|e| e.to_string())?;
                Ok(value)
            }
            Err(error) => {
                let _ = conn.execute_batch(
                    "ROLLBACK TO staff_schedule_mutation; RELEASE staff_schedule_mutation",
                );
                Err(error)
            }
        }
    })
}

pub(crate) fn overlay_pending_staff_schedule(
    db: &db::DbState,
    branch: &str,
    payload: &mut Value,
) -> Result<(), String> {
    let organization = organization_id(db, &json!({}));
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let mut statement = conn
        .prepare(
            "SELECT operation, record_id, data FROM parity_sync_queue
        WHERE table_name = 'salon_staff_shifts' AND organization_id = ?1
          AND status IN ('pending', 'processing', 'failed', 'conflict') ORDER BY created_at, rowid",
        )
        .map_err(|e| e.to_string())?;
    let pending = statement
        .query_map(params![organization], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let Some(shifts) = get_array_mut_path(payload, &["data", "shifts"]) else {
        return Ok(());
    };
    for (operation, id, encoded) in pending {
        let mut row: Value = serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
        if read_string(&row, &["branch_id", "branchId"]).as_deref() != Some(branch) {
            continue;
        }
        if operation == "DELETE" {
            shifts.retain(|shift| shift.get("id").and_then(Value::as_str) != Some(id.as_str()));
        } else {
            let object = row
                .as_object_mut()
                .ok_or("Invalid pending staff schedule")?;
            object.insert("id".into(), json!(id));
            object.insert("pending_sync".into(), json!(true));
            upsert_array_record(shifts, &row);
        }
    }
    Ok(())
}

#[cfg(test)]
mod schedule_workflow_tests {
    use super::*;

    fn identity() -> crate::tests::fake_keyring::Guard {
        crate::tests::fake_keyring::install_seeded([
            ("organization_id", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
            ("branch_id", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
            ("terminal_id", "schedule-terminal"),
        ])
    }

    #[test]
    fn schedule_workflow_keeps_uuid_and_pending_edits_after_restart_and_stale_fetch() {
        let _keyring = identity();
        let database = crate::tests::harness::TestDb::open();
        let payload = json!({ "staff_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc", "start_time": "2026-09-08T06:00:00Z", "end_time": "2026-09-08T14:00:00Z" });
        let created = mutate_staff_schedule_locally(&database.state, &payload, "INSERT").unwrap();
        let mut shift = created["data"]["shift"].clone();
        let id = shift["id"].as_str().unwrap().to_string();
        assert!(Uuid::parse_str(&id).is_ok());
        shift["end_time"] = json!("2026-09-08T15:00:00Z");
        mutate_staff_schedule_locally(&database.state, &shift, "UPDATE").unwrap();
        let restarted = database.restart();
        let mut stale =
            json!({ "success": true, "data": { "shifts": [created["data"]["shift"]] } });
        overlay_pending_staff_schedule(
            &restarted.state,
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            &mut stale,
        )
        .unwrap();
        assert_eq!(stale["data"]["shifts"].as_array().unwrap().len(), 1);
        assert_eq!(stale["data"]["shifts"][0]["id"], id);
        assert_eq!(
            stale["data"]["shifts"][0]["end_time"],
            "2026-09-08T15:00:00Z"
        );
        mutate_staff_schedule_locally(&restarted.state, &json!({"shift_id": id}), "DELETE")
            .unwrap();
        overlay_pending_staff_schedule(
            &restarted.state,
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            &mut stale,
        )
        .unwrap();
        assert_eq!(stale["data"]["shifts"], json!([]));
        let conn = restarted.state.conn.lock().unwrap();
        let ids: Vec<String> = conn
            .prepare(
                "SELECT record_id FROM parity_sync_queue WHERE table_name = 'salon_staff_shifts'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|queued_id| queued_id == &id));
    }

    #[test]
    fn schedule_workflow_cache_failure_rolls_back_queued_mutation() {
        let _keyring = identity();
        let database = crate::tests::harness::TestDb::open();
        database.state.conn.lock().unwrap().execute("INSERT INTO branch_ops_cache (branch_id, cache_key, scope_key, synced_at, payload_json)
            VALUES ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 'staff_schedule', 'week', '2026-09-08', 'invalid-json')", []).unwrap();
        let result = mutate_staff_schedule_locally(
            &database.state,
            &json!({ "staff_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc", "start_time": "2026-09-08T06:00:00Z", "end_time": "2026-09-08T14:00:00Z" }),
            "INSERT",
        );
        assert!(result.is_err());
        let count: i64 = database
            .state
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
}

fn emit_staff_schedule_mutation(app: &tauri::AppHandle, result: &Value) {
    let _ = app.emit(
        "staff_schedule_updated",
        result.get("data").cloned().unwrap_or(Value::Null),
    );
    emit_queue_hint(app, "salon");
}

#[tauri::command]
pub async fn offline_staff_shift_create(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_staff_shift_create", move || {
        let db = app.state::<db::DbState>();
        let result = mutate_staff_schedule_locally(&db, &object_payload(arg0, arg1)?, "INSERT")?;
        emit_staff_schedule_mutation(&app, &result);
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn offline_staff_shift_update(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_staff_shift_update", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        read_string(&payload, &["shift_id", "id"]).ok_or("Missing shift id")?;
        let result = mutate_staff_schedule_locally(&db, &payload, "UPDATE")?;
        emit_staff_schedule_mutation(&app, &result);
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn offline_staff_shift_delete(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_staff_shift_delete", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        read_string(&payload, &["shift_id", "id"]).ok_or("Missing shift id")?;
        let result = mutate_staff_schedule_locally(&db, &payload, "DELETE")?;
        emit_staff_schedule_mutation(&app, &result);
        Ok(result)
    })
    .await
}

fn patch_drive_thru_cache(
    db: &db::DbState,
    order_id: &str,
    status: &str,
) -> Result<Option<Value>, String> {
    let mut updated: Option<Value> = None;
    patch_cached_admin_paths(db, "/api/pos/drive-through", |_path, data| {
        let Some(items) = get_array_mut_path(data, &["orders"]) else {
            return Ok(false);
        };
        let now = now_rfc3339();
        let result = update_array_record(items, order_id, |object| {
            set_object_field(object, "status", Value::String(status.to_string()));
            set_object_field(object, "updated_at", Value::String(now.clone()));
            if status == "served" {
                set_object_field(object, "served_at", Value::String(now.clone()));
            }
        });
        if let Some(value) = result {
            updated = Some(value);
            return Ok(true);
        }
        Ok(false)
    })?;
    Ok(updated)
}

#[tauri::command]
pub async fn offline_drive_thru_update_status(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_drive_thru_update_status", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let order_id = read_string(
            &payload,
            &[
                "drive_through_order_id",
                "driveThruOrderId",
                "orderId",
                "id",
            ],
        )
        .ok_or_else(|| "Missing drive-through order id".to_string())?;
        let status = read_string(&payload, &["status"])
            .ok_or_else(|| "Missing drive-through status".to_string())?;
        let updated_order = patch_drive_thru_cache(&db, &order_id, &status)?;
        let queue_payload = json!({
            "drive_through_order_id": order_id,
            "status": status,
            "organization_id": organization_id(&db, &payload),
            "branch_id": branch_id(&db, &payload),
        });
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "drive_thru_orders",
                queue_payload
                    .get("drive_through_order_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "fast_food",
                "server-wins",
            )?
        };

        emit_queue_hint(&app, "fast_food");
        Ok(json!({
            "success": true,
            "data": {
                "order": updated_order,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

fn room_status_requires_checkout(room: &Value, next: &str) -> bool {
    next != "occupied"
        && (room.get("status").and_then(Value::as_str) == Some("occupied")
            || room.get("effective_status").and_then(Value::as_str) == Some("occupied")
            || ["active_folio", "activeFolio"]
                .iter()
                .any(|key| room.get(*key).is_some_and(|f| !f.is_null())))
}

fn patch_rooms_cache(
    db: &db::DbState,
    room_id: &str,
    status: &str,
) -> Result<Option<Value>, String> {
    let mut updated: Option<Value> = None;
    patch_cached_admin_paths(db, "/api/pos/rooms", |_path, data| {
        let Some(items) = get_array_mut_path(data, &["rooms"]) else {
            return Ok(false);
        };
        let result = update_array_record(items, room_id, |object| {
            set_object_field(object, "status", Value::String(status.to_string()));
            set_object_field(object, "updated_at", Value::String(now_rfc3339()));
        });
        if let Some(value) = result {
            updated = Some(value);
            return Ok(true);
        }
        Ok(false)
    })?;
    Ok(updated)
}

#[tauri::command]
pub async fn offline_room_update_status(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_room_update_status", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let room_id = read_string(&payload, &["roomId", "room_id", "id"])
            .ok_or_else(|| "Missing room id".to_string())?;
        let status =
            read_string(&payload, &["status"]).ok_or_else(|| "Missing room status".to_string())?;
        for path in list_cached_admin_get_paths(&db, &["/api/pos/rooms".into()])? {
            if let Some((cached, _)) = read_cached_admin_get_response(&db, &path) {
                if let Some(rooms) = cached.get("rooms").and_then(Value::as_array) {
                    if rooms.iter().any(|room| {
                        room.get("id").and_then(Value::as_str) == Some(&room_id)
                            && room_status_requires_checkout(room, &status)
                    }) {
                        return Err("ROOM_CHECKOUT_REQUIRED".into());
                    }
                }
            }
        }
        let updated_room = patch_rooms_cache(&db, &room_id, &status)?;
        let queue_payload = json!({
            "room_id": room_id,
            "status": status,
            "organization_id": organization_id(&db, &payload),
            "branch_id": branch_id(&db, &payload),
        });
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "rooms",
                queue_payload
                    .get("room_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "hospitality",
                "manual",
            )?
        };

        emit_queue_hint(&app, "hospitality");
        Ok(json!({
            "success": true,
            "data": {
                "room": updated_room,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

/// Capture an offline room check-in: patch the cached `/api/pos/rooms`
/// entry to `occupied` and enqueue a `room_checkins` parity item whose
/// `record_id` is the exactly-once replay key (`client_request_id`).
///
/// The replay key is generated at capture time when the caller did not
/// supply one and is persisted inside the queued payload so it survives
/// restarts — the server's `POST /api/pos/rooms/{roomId}/checkin` keys
/// idempotent replay on `clientRequestId`.
fn capture_room_checkin(db: &db::DbState, payload: &Value) -> Result<Value, String> {
    let room_id = read_string(payload, &["roomId", "room_id"])
        .ok_or_else(|| "Missing room id".to_string())?;
    let guest_name = read_string(payload, &["guestName", "guest_name"])
        .ok_or_else(|| "Missing guest name".to_string())?;
    let check_in_date = read_string(payload, &["checkInDate", "check_in_date"])
        .ok_or_else(|| "Missing check-in date".to_string())?;
    let check_out_date = read_string(payload, &["checkOutDate", "check_out_date"])
        .ok_or_else(|| "Missing check-out date".to_string())?;
    let client_request_id = read_string(payload, &["clientRequestId", "client_request_id"])
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let expected_reservation_id = match payload
        .get("expectedReservationId")
        .or_else(|| payload.get("expected_reservation_id"))
        .filter(|value| !value.is_null())
    {
        Some(value) => {
            let id = value
                .as_str()
                .ok_or_else(|| "Invalid expected reservation id".to_string())?;
            Uuid::parse_str(id).map_err(|_| "Invalid expected reservation id".to_string())?;
            Some(id.to_string())
        }
        None => None,
    };

    let updated_room = patch_rooms_cache(db, &room_id, "occupied")?;

    let queue_payload = json!({
        "room_id": room_id,
        "guest_name": guest_name,
        "guest_phone": read_string(payload, &["guestPhone", "guest_phone"]),
        "guest_email": read_string(payload, &["guestEmail", "guest_email"]),
        "check_in_date": check_in_date,
        "check_out_date": check_out_date,
        "party_size": read_i64(payload, &["partySize", "party_size"]),
        "notes": read_string(payload, &["notes"]),
        "client_request_id": client_request_id.clone(),
        "created_at": read_string(payload, &["createdAt", "created_at"]),
        "expected_reservation_id": expected_reservation_id,
        "organization_id": organization_id(db, payload),
        "branch_id": branch_id(db, payload),
    });

    let queue_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        enqueue_parity_item(
            &conn,
            "room_checkins",
            &client_request_id,
            "INSERT",
            &queue_payload,
            "hospitality",
            "manual",
        )?
    };

    Ok(json!({
        "success": true,
        "data": {
            "room": updated_room,
            "clientRequestId": client_request_id,
            "queueId": queue_id,
            "queued": true,
        }
    }))
}

#[tauri::command]
pub async fn offline_room_checkin(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_room_checkin", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let response = capture_room_checkin(&db, &payload)?;
        emit_queue_hint(&app, "hospitality");
        Ok(response)
    })
    .await
}

/// Capture an offline goods receipt against a purchase order
/// (procurement-loop Task 10.3) and enqueue a `po_receipts` parity item
/// whose `record_id` is the exactly-once replay key (the capture-time
/// `idempotency_key`).
///
/// The idempotency key (UUID) and `recorded_at` are generated AT CAPTURE
/// when the caller did not supply them and are persisted inside the queued
/// payload so they survive restarts — replay sends the stored key as the
/// `Idempotency-Key` header (see `sync_queue::prepare_po_receipt_request`)
/// so crash-retry duplicates collapse server-side to one effect
/// [R11.2, R11.3, R11.4].
///
/// No local cache is patched here: the pending-sync overlay derives from
/// the queue row itself (renderer `po-receipt-queue.ts`), so the cached
/// PO snapshot stays a faithful mirror of the server and the optimistic
/// adjustment can never double-count after replay.
fn capture_po_receipt(db: &db::DbState, payload: &Value) -> Result<Value, String> {
    let purchase_order_id = read_string(payload, &["purchaseOrderId", "purchase_order_id"])
        .ok_or_else(|| "Missing purchase order id".to_string())?;
    let staff_id = read_string(payload, &["staffId", "staff_id"])
        .ok_or_else(|| "Missing staff id".to_string())?;
    let lines = payload
        .get("lines")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if lines.is_empty() {
        return Err("Missing receipt lines".to_string());
    }
    for line in &lines {
        let quantity = read_f64(line, &["quantityReceived", "quantity_received"]);
        if !matches!(quantity, Some(value) if value != 0.0) {
            return Err("Receipt lines must carry a non-zero quantityReceived".to_string());
        }
        let has_target = read_string(line, &["purchaseOrderItemId", "purchase_order_item_id"])
            .is_some()
            || line.get("unplanned").map(Value::is_object).unwrap_or(false);
        if !has_target {
            return Err(
                "Receipt lines must reference a purchase order item or an unplanned catalog item"
                    .to_string(),
            );
        }
    }
    let idempotency_key = read_string(payload, &["idempotencyKey", "idempotency_key"])
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let recorded_at =
        read_string(payload, &["recordedAt", "recorded_at"]).unwrap_or_else(now_rfc3339);
    let kind = read_string(payload, &["kind"]).unwrap_or_else(|| "delivery".to_string());

    let queue_payload = json!({
        "purchase_order_id": purchase_order_id,
        "idempotency_key": idempotency_key.clone(),
        "recorded_at": recorded_at.clone(),
        "staff_id": staff_id,
        "source": "pos_desktop",
        "kind": kind,
        "notes": read_string(payload, &["notes"]),
        // Kept in the shared camelCase ReceiptCommitRequest line shape;
        // replay passes them through to the server untouched.
        "lines": lines,
        "organization_id": organization_id(db, payload),
        "branch_id": branch_id(db, payload),
    });

    let queue_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        enqueue_parity_item(
            &conn,
            "po_receipts",
            &idempotency_key,
            "INSERT",
            &queue_payload,
            "suppliers",
            "manual",
        )?
    };

    Ok(json!({
        "success": true,
        "data": {
            "idempotencyKey": idempotency_key,
            "recordedAt": recorded_at,
            "queueId": queue_id,
            "queued": true,
        }
    }))
}

#[tauri::command]
pub async fn offline_po_receipt(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_po_receipt", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let response = capture_po_receipt(&db, &payload)?;
        let _ = app.emit(
            "po_receipt_queued",
            json!({
                "purchaseOrderId": read_string(&payload, &["purchaseOrderId", "purchase_order_id"]),
                "queueId": response
                    .get("data")
                    .and_then(|data| data.get("queueId"))
                    .cloned(),
                "queued": true,
            }),
        );
        emit_queue_hint(&app, "suppliers");
        Ok(response)
    })
    .await
}

/// Queue a reviewed scanned invoice for replay when the connection drops at the
/// Save moment (invoice-scan-capture Task 11.3, design surface D-Rust5).
///
/// Built on the `po_receipt` precedent, with one difference that matters: the
/// replay key is **not** minted here. It is the capture id — the id the pages
/// were staged under and the id the server's commit claim is keyed on — so the
/// same document committed twice (crash, lost ack, impatient retry) converges on
/// one invoice and one stock effect no matter which path got there first [R9.5].
///
/// `recorded_at` and `staff_id` are likewise captured HERE, at Save time, and
/// persisted inside the queued payload: replay must record who saved the invoice
/// and when they saved it, not who happened to be signed in when the queue
/// finally drained [R13.2].
///
/// The three blocks the server reads (`draft`, `capture`, `poLinkage`) are stored
/// in their camelCase wire shape and replayed untouched — the renderer built them
/// for the online call, and the offline path must not be a second, divergent
/// serializer of the same invoice.
fn capture_supplier_import_commit(db: &db::DbState, payload: &Value) -> Result<Value, String> {
    let draft = payload
        .get("draft")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| "Missing import draft".to_string())?;

    let capture = payload
        .get("capture")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| "Missing capture details".to_string())?;
    let mut capture = capture;

    let capture_value = Value::Object(capture.clone());
    let capture_id = read_string(&capture_value, &["captureId", "capture_id"])
        .or_else(|| read_string(payload, &["captureId", "capture_id"]))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Missing capture id".to_string())?;
    let source_kind = read_string(&capture_value, &["sourceKind", "source_kind"])
        .ok_or_else(|| "Missing capture source".to_string())?;
    let captured_at = read_string(&capture_value, &["capturedAt", "captured_at"])
        .ok_or_else(|| "Missing capture time".to_string())?;

    let staff_id = read_string(payload, &["staffId", "staff_id"])
        .or_else(|| {
            read_string(
                &capture_value,
                &["committedByStaffId", "committed_by_staff_id"],
            )
        })
        .ok_or_else(|| "Missing staff id".to_string())?;
    // Save time, not drain time [R13.2].
    let recorded_at =
        read_string(payload, &["recordedAt", "recorded_at"]).unwrap_or_else(now_rfc3339);

    capture.insert("captureId".to_string(), Value::String(capture_id.clone()));
    capture.insert("sourceKind".to_string(), Value::String(source_kind));
    capture.insert("capturedAt".to_string(), Value::String(captured_at));
    capture
        .entry("committedByStaffId".to_string())
        .or_insert_with(|| Value::String(staff_id.clone()));

    let po_linkage = payload
        .get("poLinkage")
        .or_else(|| payload.get("po_linkage"))
        .and_then(Value::as_object)
        .cloned();
    if let Some(linkage) = po_linkage.as_ref() {
        let linkage_value = Value::Object(linkage.clone());
        let purchase_order_id =
            read_string(&linkage_value, &["purchaseOrderId", "purchase_order_id"])
                .ok_or_else(|| "Missing purchase order id".to_string())?;
        if Uuid::parse_str(&purchase_order_id).is_err() {
            return Err("Purchase order id must be a uuid".to_string());
        }
        let mode = read_string(&linkage_value, &["mode"]).unwrap_or_default();
        if mode != "confirm_existing" && mode != "record_delivery" {
            return Err("Unsupported purchase order linkage mode".to_string());
        }
    }

    let queue_payload = json!({
        // The capture id IS the replay key; both spellings are stored so the
        // queue's generic header lookup and the request builder read the same
        // value even if one of them is refactored.
        "capture_id": capture_id.clone(),
        "idempotency_key": capture_id.clone(),
        "recorded_at": recorded_at.clone(),
        "staff_id": staff_id,
        "source": "pos_desktop",
        // Kept in the shared camelCase commit-request shape; replay passes them
        // to the server untouched.
        "draft": draft,
        "capture": Value::Object(capture),
        "po_linkage": po_linkage.map(Value::Object).unwrap_or(Value::Null),
        "organization_id": organization_id(db, payload),
        "branch_id": branch_id(db, payload),
    });

    let queue_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        enqueue_parity_item(
            &conn,
            "supplier_import_commits",
            &capture_id,
            "INSERT",
            &queue_payload,
            "suppliers",
            "manual",
        )?
    };

    Ok(json!({
        "success": true,
        "data": {
            "captureId": capture_id,
            "idempotencyKey": capture_id,
            "recordedAt": recorded_at,
            "queueId": queue_id,
            "queued": true,
        }
    }))
}

#[tauri::command]
pub async fn offline_supplier_import_commit(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_supplier_import_commit", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let response = capture_supplier_import_commit(&db, &payload)?;
        emit_queue_hint(&app, "suppliers");
        Ok(response)
    })
    .await
}

/// Patch one field of a cached housekeeping task. The second value is the
/// `expected_updated_at` the queued replay should carry: the server stamp the
/// row had before its first offline change, `None` once a replay is already
/// pending for it (see [`capture_server_updated_at`]).
fn patch_housekeeping_cache(
    db: &db::DbState,
    task_id: &str,
    field: &str,
    value: Value,
) -> Result<(Option<Value>, Option<String>), String> {
    let mut updated: Option<Value> = None;
    let mut captured: Option<String> = None;
    let mut already_pending = false;
    patch_cached_admin_paths(db, "/api/pos/housekeeping", |_path, data| {
        let Some(items) = get_array_mut_path(data, &["tasks"]) else {
            return Ok(false);
        };
        let result = update_array_record(items, task_id, |object| {
            let was_dirty = object
                .get("server_updated_at")
                .and_then(Value::as_str)
                .is_some();
            let stamp = capture_server_updated_at(object);
            if was_dirty {
                already_pending = true;
            } else if captured.is_none() {
                captured = stamp;
            }
            set_object_field(object, field, value.clone());
            set_object_field(object, "updated_at", Value::String(now_rfc3339()));
        });
        if let Some(value) = result {
            updated = Some(value);
            return Ok(true);
        }
        Ok(false)
    })?;
    let expected_updated_at = if already_pending { None } else { captured };
    Ok((updated, expected_updated_at))
}

#[tauri::command]
pub async fn offline_housekeeping_update_status(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_housekeeping_update_status", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let task_id = read_string(&payload, &["taskId", "task_id", "id"])
            .ok_or_else(|| "Missing housekeeping task id".to_string())?;
        let status = read_string(&payload, &["status"])
            .ok_or_else(|| "Missing housekeeping status".to_string())?;
        let (updated_task, expected_updated_at) =
            patch_housekeeping_cache(&db, &task_id, "status", Value::String(status.clone()))?;
        let mut queue_payload = json!({
            "task_id": task_id,
            "status": status,
            "organization_id": organization_id(&db, &payload),
            "branch_id": branch_id(&db, &payload),
        });
        if let (Some(object), Some(stamp)) = (queue_payload.as_object_mut(), expected_updated_at) {
            object.insert("expected_updated_at".to_string(), Value::String(stamp));
        }
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "housekeeping_tasks",
                queue_payload
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "hospitality",
                "manual",
            )?
        };

        emit_queue_hint(&app, "hospitality");
        Ok(json!({
            "success": true,
            "data": {
                "task": updated_task,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn offline_housekeeping_assign_staff(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_housekeeping_assign_staff", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let task_id = read_string(&payload, &["taskId", "task_id", "id"])
            .ok_or_else(|| "Missing housekeeping task id".to_string())?;
        let staff_id = payload
            .get("assigned_staff_id")
            .or_else(|| payload.get("assignedStaffId"))
            .cloned()
            .unwrap_or(Value::Null);
        let (updated_task, expected_updated_at) =
            patch_housekeeping_cache(&db, &task_id, "assigned_staff_id", staff_id.clone())?;
        let mut queue_payload = json!({
            "id": task_id,
            "assigned_staff_id": staff_id,
            "organization_id": organization_id(&db, &payload),
            "branch_id": branch_id(&db, &payload),
        });
        if let (Some(object), Some(stamp)) = (queue_payload.as_object_mut(), expected_updated_at) {
            object.insert("expected_updated_at".to_string(), Value::String(stamp));
        }
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "housekeeping_tasks",
                queue_payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "UPDATE",
                &queue_payload,
                "hospitality",
                "manual",
            )?
        };

        emit_queue_hint(&app, "hospitality");
        Ok(json!({
            "success": true,
            "data": {
                "task": updated_task,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

fn patch_products_cache(
    db: &db::DbState,
    product_id: &str,
    quantity: i64,
) -> Result<Option<Value>, String> {
    let mut updated: Option<Value> = None;
    for prefix in ["/api/pos/products", "/api/pos/products/low-stock"] {
        patch_cached_admin_paths(db, prefix, |_path, data| {
            let Some(items) = get_array_mut_path(data, &["products"]) else {
                return Ok(false);
            };
            let result = update_array_record(items, product_id, |object| {
                set_object_field(object, "quantity", Value::from(quantity));
                set_object_field(object, "updated_at", Value::String(now_rfc3339()));
            });
            if let Some(value) = result {
                updated = Some(value);
                return Ok(true);
            }
            Ok(false)
        })?;
    }
    Ok(updated)
}

#[tauri::command]
pub async fn offline_product_update_quantity(
    arg0: Option<Value>,
    arg1: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("offline_product_update_quantity", move || {
        let db = app.state::<db::DbState>();
        let payload = object_payload(arg0, arg1)?;
        let product_id = read_string(&payload, &["productId", "product_id", "id"])
            .ok_or_else(|| "Missing product id".to_string())?;
        let quantity =
            read_i64(&payload, &["quantity"]).ok_or_else(|| "Missing quantity".to_string())?;
        let updated_product = patch_products_cache(&db, &product_id, quantity)?;
        let queue_payload = json!({
            "quantity": quantity,
            "organization_id": organization_id(&db, &payload),
            "branch_id": branch_id(&db, &payload),
        });
        let queue_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            enqueue_parity_item(
                &conn,
                "products",
                &product_id,
                "UPDATE",
                &queue_payload,
                "inventory",
                "manual",
            )?
        };

        emit_queue_hint(&app, "inventory");
        Ok(json!({
            "success": true,
            "data": {
                "product": updated_product,
                "queueId": queue_id,
                "queued": true,
            }
        }))
    })
    .await
}

#[cfg(test)]
mod offline_room_checkin_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Real schema via the production migration chain + the parity queue
    /// DDL (`sync_queue::create_tables`) — never inline fake schemas.
    fn test_db_state() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        sync_queue::create_tables(&conn).expect("create parity queue tables");
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    #[test]
    fn salon_status_merge_keeps_service_customer_staff_and_time() {
        let db = test_db_state();
        let original = json!({"id":"appt","organization_id":"org","branch_id":"branch","customer_id":"customer","staff_id":"stylist","service_id":"haircut","start_time":"2026-10-21T07:00:00Z","end_time":"2026-10-21T08:00:00Z","appointment_services":[{"service_id":"haircut","price":25}],"status":"scheduled"});
        cache_admin_get_response(
            &db,
            "/api/pos/appointments",
            &json!({"appointments":[original]}),
        )
        .unwrap();
        let updated = merge_cached_appointment_status(
            &db,
            "appt",
            "in_progress",
            &json!({"organization_id":"org","branch_id":"branch"}),
        )
        .unwrap();
        assert_eq!(updated["status"], "in_progress");
        for field in [
            "customer_id",
            "staff_id",
            "service_id",
            "start_time",
            "end_time",
            "appointment_services",
        ] {
            assert_eq!(updated[field], original[field], "{field}");
        }
        assert!(merge_cached_appointment_status(
            &db,
            "appt",
            "cancelled",
            &json!({"organization_id":"other","branch_id":"branch"})
        )
        .is_err());
        assert!(merge_cached_appointment_status(
            &db,
            "missing",
            "in_progress",
            &json!({"organization_id":"org","branch_id":"branch"})
        )
        .is_err());
    }

    fn seed_rooms_cache(db: &db::DbState, path: &str) {
        let response = json!({
            "success": true,
            "rooms": [
                {
                    "id": "room-1",
                    "room_number": "101",
                    "status": "available",
                    "updated_at": "2026-01-01T00:00:00Z",
                },
                {
                    "id": "room-2",
                    "room_number": "102",
                    "status": "available",
                    "updated_at": "2026-01-01T00:00:00Z",
                },
            ],
        });
        cache_admin_get_response(db, path, &response).expect("seed rooms cache");
    }

    /// Org + branch included inline so the helpers never fall through to
    /// the OS keyring (`storage::get_credential`) during tests.
    fn base_payload() -> Value {
        json!({
            "room_id": "room-1",
            "guest_name": "Maria Papadopoulou",
            "check_in_date": "2026-06-12",
            "check_out_date": "2026-06-14",
            "organization_id": "org-room-checkin",
            "branch_id": "branch-room-checkin",
        })
    }

    fn read_queue_row(
        db: &db::DbState,
    ) -> (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    ) {
        let conn = db.conn.lock().expect("db lock");
        conn.query_row(
            "SELECT table_name, record_id, operation, data, organization_id,
                    module_type, conflict_strategy, status
             FROM parity_sync_queue",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .expect("exactly one parity queue row")
    }

    fn room_status(cached: &Value, room_id: &str) -> String {
        cached
            .get("rooms")
            .and_then(Value::as_array)
            .and_then(|rooms| {
                rooms
                    .iter()
                    .find(|room| room.get("id").and_then(Value::as_str) == Some(room_id))
            })
            .and_then(|room| room.get("status"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn room_checkin_patches_all_cached_rooms_paths_to_occupied() {
        let db = test_db_state();
        seed_rooms_cache(&db, "/api/pos/rooms");
        seed_rooms_cache(&db, "/api/pos/rooms?branch_id=branch-room-checkin");

        let response = capture_room_checkin(&db, &base_payload()).expect("capture check-in");

        for path in [
            "/api/pos/rooms",
            "/api/pos/rooms?branch_id=branch-room-checkin",
        ] {
            let (cached, _) =
                read_cached_admin_get_response(&db, path).expect("rooms cache present");
            assert_eq!(room_status(&cached, "room-1"), "occupied");
            assert_eq!(room_status(&cached, "room-2"), "available");
        }

        assert_eq!(response.get("success").and_then(Value::as_bool), Some(true));
        let data = response.get("data").expect("data envelope");
        assert_eq!(
            data.get("room")
                .and_then(|room| room.get("status"))
                .and_then(Value::as_str),
            Some("occupied")
        );
        assert_eq!(data.get("queued").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn room_checkin_enqueue_row_shape_with_generated_client_request_id() {
        let db = test_db_state();
        seed_rooms_cache(&db, "/api/pos/rooms");

        let response = capture_room_checkin(&db, &base_payload()).expect("capture check-in");
        let generated = response
            .get("data")
            .and_then(|data| data.get("clientRequestId"))
            .and_then(Value::as_str)
            .expect("clientRequestId in response")
            .to_string();
        Uuid::parse_str(&generated).expect("generated client_request_id must be a uuid");

        let (
            table_name,
            record_id,
            operation,
            data,
            organization_id,
            module_type,
            conflict_strategy,
            status,
        ) = read_queue_row(&db);
        assert_eq!(table_name, "room_checkins");
        assert_eq!(record_id, generated);
        assert_eq!(operation, "INSERT");
        assert_eq!(organization_id, "org-room-checkin");
        assert_eq!(module_type, "hospitality");
        assert_eq!(conflict_strategy, "manual");
        assert_eq!(status, "pending");

        // Payload round-trip: the replay key is persisted in the queued
        // payload (must survive restarts), alongside the capture fields.
        let queued: Value = serde_json::from_str(&data).expect("queued payload parses");
        assert_eq!(
            queued.get("client_request_id").and_then(Value::as_str),
            Some(generated.as_str())
        );
        assert_eq!(
            queued.get("room_id").and_then(Value::as_str),
            Some("room-1")
        );
        assert_eq!(
            queued.get("guest_name").and_then(Value::as_str),
            Some("Maria Papadopoulou")
        );
        assert_eq!(
            queued.get("check_in_date").and_then(Value::as_str),
            Some("2026-06-12")
        );
        assert_eq!(
            queued.get("check_out_date").and_then(Value::as_str),
            Some("2026-06-14")
        );
        assert_eq!(
            queued.get("branch_id").and_then(Value::as_str),
            Some("branch-room-checkin")
        );
        // Optional capture fields are present as explicit nulls.
        assert_eq!(queued.get("guest_phone"), Some(&Value::Null));
        assert_eq!(queued.get("guest_email"), Some(&Value::Null));
        assert_eq!(queued.get("party_size"), Some(&Value::Null));
        assert_eq!(queued.get("notes"), Some(&Value::Null));
    }

    #[test]
    fn room_checkin_preserves_caller_client_request_id_and_optionals() {
        let db = test_db_state();
        seed_rooms_cache(&db, "/api/pos/rooms");

        let mut payload = base_payload();
        let object = payload.as_object_mut().expect("payload object");
        object.insert(
            "client_request_id".to_string(),
            json!("5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b"),
        );
        object.insert("guest_phone".to_string(), json!("+30 694 000 0000"));
        object.insert("guest_email".to_string(), json!("maria@example.com"));
        object.insert("party_size".to_string(), json!(3));
        object.insert("createdAt".to_string(), json!("2026-06-12T16:22:33Z"));
        object.insert("notes".to_string(), json!("Late arrival"));

        let response = capture_room_checkin(&db, &payload).expect("capture check-in");
        assert_eq!(
            response
                .get("data")
                .and_then(|data| data.get("clientRequestId"))
                .and_then(Value::as_str),
            Some("5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b")
        );

        let (_, record_id, _, data, _, _, _, _) = read_queue_row(&db);
        assert_eq!(record_id, "5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b");

        let queued: Value = serde_json::from_str(&data).expect("queued payload parses");
        assert_eq!(
            queued.get("client_request_id").and_then(Value::as_str),
            Some("5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b")
        );
        assert_eq!(queued["created_at"], "2026-06-12T16:22:33Z");
        assert_eq!(
            queued.get("guest_phone").and_then(Value::as_str),
            Some("+30 694 000 0000")
        );
        assert_eq!(
            queued.get("guest_email").and_then(Value::as_str),
            Some("maria@example.com")
        );
        assert_eq!(queued.get("party_size").and_then(Value::as_i64), Some(3));
        assert_eq!(
            queued.get("notes").and_then(Value::as_str),
            Some("Late arrival")
        );
    }

    #[test]
    fn room_checkin_enqueues_even_when_rooms_cache_is_cold() {
        let db = test_db_state();

        let response = capture_room_checkin(&db, &base_payload()).expect("capture check-in");
        let data = response.get("data").expect("data envelope");
        assert_eq!(data.get("room"), Some(&Value::Null));
        assert_eq!(data.get("queued").and_then(Value::as_bool), Some(true));

        let (table_name, _, operation, _, _, _, _, status) = read_queue_row(&db);
        assert_eq!(table_name, "room_checkins");
        assert_eq!(operation, "INSERT");
        assert_eq!(status, "pending");
    }

    #[test]
    fn room_checkin_preserves_expected_reservation_identity_for_both_aliases() {
        let reservation_id = "5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b";
        for field in ["expectedReservationId", "expected_reservation_id"] {
            let db = test_db_state();
            let mut payload = base_payload();
            payload[field] = json!(reservation_id);
            payload["client_request_id"] = json!(reservation_id);

            capture_room_checkin(&db, &payload).expect("capture intended booking");

            let (_, record_id, _, data, _, _, _, _) = read_queue_row(&db);
            let queued: Value = serde_json::from_str(&data).expect("persistent payload");
            assert_eq!(record_id, reservation_id);
            assert_eq!(queued["expected_reservation_id"], reservation_id);
            assert_eq!(queued["client_request_id"], reservation_id);
        }
    }

    #[test]
    fn room_checkin_rejects_invalid_expected_identity_before_cache_or_queue_changes() {
        let db = test_db_state();
        seed_rooms_cache(&db, "/api/pos/rooms");
        for invalid in [json!(""), json!("not-a-uuid"), json!(42)] {
            let mut payload = base_payload();
            payload["expectedReservationId"] = invalid;
            assert_eq!(
                capture_room_checkin(&db, &payload).expect_err("invalid identity must fail"),
                "Invalid expected reservation id"
            );
        }
        let (cached, _) =
            read_cached_admin_get_response(&db, "/api/pos/rooms").expect("existing rooms cache");
        assert_eq!(room_status(&cached, "room-1"), "available");
        let conn = db.conn.lock().expect("db lock");
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .expect("count queue rows");
        assert_eq!(queued, 0);
    }

    #[test]
    fn room_checkin_validates_required_fields() {
        let db = test_db_state();

        let cases: [(&str, &str); 4] = [
            ("room_id", "Missing room id"),
            ("guest_name", "Missing guest name"),
            ("check_in_date", "Missing check-in date"),
            ("check_out_date", "Missing check-out date"),
        ];
        for (field, expected_error) in cases {
            let mut payload = base_payload();
            payload
                .as_object_mut()
                .expect("payload object")
                .remove(field);
            let error =
                capture_room_checkin(&db, &payload).expect_err("missing required field must fail");
            assert!(
                error.contains(expected_error),
                "expected '{expected_error}' in '{error}'"
            );
        }

        let conn = db.conn.lock().expect("db lock");
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .expect("count queue rows");
        assert_eq!(queued, 0, "validation failures must not enqueue");
    }
}

#[cfg(test)]
mod offline_po_receipt_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Real schema via the production migration chain + the parity queue
    /// DDL (`sync_queue::create_tables`) — never inline fake schemas.
    fn test_db_state() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        sync_queue::create_tables(&conn).expect("create parity queue tables");
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    /// Org + branch included inline so the helpers never fall through to
    /// the OS keyring (`storage::get_credential`) during tests. Lines use
    /// the shared camelCase ReceiptCommitRequest shape the renderer sends.
    fn base_payload() -> Value {
        json!({
            "purchaseOrderId": "33333333-3333-4333-8333-333333333333",
            "staffId": "44444444-4444-4444-8444-444444444444",
            "lines": [
                {
                    "purchaseOrderItemId": "55555555-5555-4555-8555-555555555555",
                    "quantityReceived": 6,
                    "unitCost": 2.4,
                },
            ],
            "notes": "Back-door delivery",
            "organization_id": "org-po-receipt",
            "branch_id": "branch-po-receipt",
        })
    }

    fn read_queue_row(
        db: &db::DbState,
    ) -> (String, String, String, String, String, String, String) {
        let conn = db.conn.lock().expect("db lock");
        conn.query_row(
            "SELECT table_name, record_id, operation, data, organization_id,
                    module_type, conflict_strategy
             FROM parity_sync_queue",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .expect("exactly one parity queue row")
    }

    #[test]
    fn po_receipt_enqueue_row_shape_with_capture_time_key_and_recorded_at() {
        let db = test_db_state();

        let response = capture_po_receipt(&db, &base_payload()).expect("capture receipt");
        let data = response.get("data").expect("data envelope");
        let generated_key = data
            .get("idempotencyKey")
            .and_then(Value::as_str)
            .expect("idempotencyKey in response")
            .to_string();
        Uuid::parse_str(&generated_key).expect("generated idempotency_key must be a uuid");
        let recorded_at = data
            .get("recordedAt")
            .and_then(Value::as_str)
            .expect("recordedAt in response")
            .to_string();
        chrono::DateTime::parse_from_rfc3339(&recorded_at)
            .expect("capture-time recorded_at must be RFC3339");
        assert_eq!(data.get("queued").and_then(Value::as_bool), Some(true));

        let (table_name, record_id, operation, queued_data, organization_id, module_type, strategy) =
            read_queue_row(&db);
        assert_eq!(table_name, "po_receipts");
        assert_eq!(record_id, generated_key, "record_id mirrors the replay key");
        assert_eq!(operation, "INSERT");
        assert_eq!(organization_id, "org-po-receipt");
        assert_eq!(module_type, "suppliers");
        assert_eq!(
            strategy, "manual",
            "409 PO_STATE_CONFLICT must reach staff review, never auto-resolve"
        );

        // Durability round-trip: key + recorded_at + lines live ON THE
        // QUEUE ROW so they survive app restarts [R11.2, R11.3].
        let queued: Value = serde_json::from_str(&queued_data).expect("queued payload parses");
        assert_eq!(
            queued.get("idempotency_key").and_then(Value::as_str),
            Some(generated_key.as_str())
        );
        assert_eq!(
            queued.get("recorded_at").and_then(Value::as_str),
            Some(recorded_at.as_str())
        );
        assert_eq!(
            queued.get("purchase_order_id").and_then(Value::as_str),
            Some("33333333-3333-4333-8333-333333333333")
        );
        assert_eq!(
            queued.get("staff_id").and_then(Value::as_str),
            Some("44444444-4444-4444-8444-444444444444")
        );
        assert_eq!(
            queued.get("source").and_then(Value::as_str),
            Some("pos_desktop")
        );
        assert_eq!(queued.get("kind").and_then(Value::as_str), Some("delivery"));
        assert_eq!(
            queued["lines"][0]["purchaseOrderItemId"],
            json!("55555555-5555-4555-8555-555555555555")
        );
        assert_eq!(queued["lines"][0]["quantityReceived"], json!(6));
    }

    #[test]
    fn po_receipt_preserves_caller_supplied_key_and_capture_time() {
        // The receive dialog generates key + recorded_at at capture and the
        // online path may have already sent them; re-queuing after a network
        // failure must reuse them so the server collapses the duplicate.
        let db = test_db_state();

        let mut payload = base_payload();
        let object = payload.as_object_mut().expect("payload object");
        object.insert(
            "idempotencyKey".to_string(),
            json!("7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d"),
        );
        object.insert("recordedAt".to_string(), json!("2026-08-05T10:15:00+00:00"));
        object.insert("kind".to_string(), json!("correction"));

        let response = capture_po_receipt(&db, &payload).expect("capture receipt");
        let data = response.get("data").expect("data envelope");
        assert_eq!(
            data.get("idempotencyKey").and_then(Value::as_str),
            Some("7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d")
        );
        assert_eq!(
            data.get("recordedAt").and_then(Value::as_str),
            Some("2026-08-05T10:15:00+00:00")
        );

        let (_, record_id, _, queued_data, _, _, _) = read_queue_row(&db);
        assert_eq!(record_id, "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d");
        let queued: Value = serde_json::from_str(&queued_data).expect("queued payload parses");
        assert_eq!(
            queued.get("recorded_at").and_then(Value::as_str),
            Some("2026-08-05T10:15:00+00:00")
        );
        assert_eq!(
            queued.get("kind").and_then(Value::as_str),
            Some("correction")
        );
    }

    #[test]
    fn po_receipt_validates_required_fields_without_enqueueing() {
        let db = test_db_state();

        // Missing purchase order / staff.
        for (field, expected_error) in [
            ("purchaseOrderId", "Missing purchase order id"),
            ("staffId", "Missing staff id"),
            ("lines", "Missing receipt lines"),
        ] {
            let mut payload = base_payload();
            payload
                .as_object_mut()
                .expect("payload object")
                .remove(field);
            let error =
                capture_po_receipt(&db, &payload).expect_err("missing required field must fail");
            assert!(
                error.contains(expected_error),
                "expected '{expected_error}' in '{error}'"
            );
        }

        // Zero-quantity and targetless lines are refused at capture.
        let mut zero_quantity = base_payload();
        zero_quantity["lines"][0]["quantityReceived"] = json!(0);
        let error = capture_po_receipt(&db, &zero_quantity).expect_err("zero quantity must fail");
        assert!(error.contains("non-zero"), "unexpected error: {error}");

        let mut targetless = base_payload();
        targetless["lines"] = json!([{ "quantityReceived": 2 }]);
        let error = capture_po_receipt(&db, &targetless).expect_err("targetless line must fail");
        assert!(
            error.contains("purchase order item"),
            "unexpected error: {error}"
        );

        let conn = db.conn.lock().expect("db lock");
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .expect("count queue rows");
        assert_eq!(queued, 0, "validation failures must not enqueue");
    }
}

#[cfg(test)]
mod offline_supplier_import_commit_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const CAPTURE_ID: &str = "8b2c1d4e-5f60-4a7b-9c8d-0e1f2a3b4c5d";
    const PO_ID: &str = "66666666-6666-4666-8666-666666666666";
    const STAFF_ID: &str = "77777777-7777-4777-8777-777777777777";

    /// Real schema via the production migration chain + the parity queue
    /// DDL (`sync_queue::create_tables`) — never inline fake schemas.
    fn test_db_state() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        sync_queue::create_tables(&conn).expect("create parity queue tables");
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    /// Org + branch inline so the helpers never fall through to the OS
    /// keyring during tests. `draft`, `capture` and `poLinkage` are the exact
    /// blocks the online commit call sends.
    fn base_payload() -> Value {
        json!({
            "draft": {
                "supplierName": "Fresh Produce Ltd",
                "invoiceNumber": "INV-2026-118",
                "rows": [
                    { "rowNumber": 1, "name": "Tomatoes", "quantity": 6, "unitCost": 1.25 }
                ],
            },
            "capture": {
                "captureId": CAPTURE_ID,
                "sourceKind": "watched_folder",
                "sourceName": "Back office scans",
                "capturedAt": "2026-08-05T18:02:00+00:00",
                "capturedByStaffId": STAFF_ID,
                "storageKeys": ["org-capture/branch-capture/captures/x/page-000.png"],
            },
            "poLinkage": {
                "purchaseOrderId": PO_ID,
                "mode": "confirm_existing",
            },
            "staffId": STAFF_ID,
            "organization_id": "org-capture",
            "branch_id": "branch-capture",
        })
    }

    fn read_queue_row(
        db: &db::DbState,
    ) -> (String, String, String, String, String, String, String) {
        let conn = db.conn.lock().expect("db lock");
        conn.query_row(
            "SELECT table_name, record_id, operation, data, organization_id,
                    module_type, conflict_strategy
             FROM parity_sync_queue",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .expect("exactly one parity queue row")
    }

    #[test]
    fn supplier_import_commit_enqueues_under_the_capture_id_as_its_replay_key() {
        let db = test_db_state();

        let response =
            capture_supplier_import_commit(&db, &base_payload()).expect("capture commit");
        let data = response.get("data").expect("data envelope");
        assert_eq!(
            data.get("captureId").and_then(Value::as_str),
            Some(CAPTURE_ID)
        );
        // The replay key is NOT minted here — it IS the capture id, which is
        // what the server commit claim is keyed on [R9.5].
        assert_eq!(
            data.get("idempotencyKey").and_then(Value::as_str),
            Some(CAPTURE_ID),
        );
        let recorded_at = data
            .get("recordedAt")
            .and_then(Value::as_str)
            .expect("recordedAt in response");
        chrono::DateTime::parse_from_rfc3339(recorded_at)
            .expect("capture-time recorded_at must be RFC3339");
        assert_eq!(data.get("queued").and_then(Value::as_bool), Some(true));

        let (table_name, record_id, operation, queued_data, organization_id, module_type, strategy) =
            read_queue_row(&db);
        assert_eq!(table_name, "supplier_import_commits");
        assert_eq!(record_id, CAPTURE_ID, "record_id mirrors the replay key");
        assert_eq!(operation, "INSERT");
        assert_eq!(organization_id, "org-capture");
        assert_eq!(module_type, "suppliers");
        assert_eq!(
            strategy, "manual",
            "a rejected invoice must reach staff review, never auto-resolve"
        );

        // Durability round-trip: the invoice, its provenance and the linkage
        // live ON THE QUEUE ROW so they survive app restarts [R11.6, R17.3].
        let queued: Value = serde_json::from_str(&queued_data).expect("queued payload parses");
        assert_eq!(
            queued.get("capture_id").and_then(Value::as_str),
            Some(CAPTURE_ID)
        );
        assert_eq!(
            queued.get("idempotency_key").and_then(Value::as_str),
            Some(CAPTURE_ID)
        );
        assert_eq!(
            queued.get("recorded_at").and_then(Value::as_str),
            Some(recorded_at)
        );
        assert_eq!(
            queued.get("staff_id").and_then(Value::as_str),
            Some(STAFF_ID)
        );
        assert_eq!(queued["draft"]["rows"][0]["name"], json!("Tomatoes"));
        assert_eq!(queued["capture"]["sourceKind"], json!("watched_folder"));
        assert_eq!(
            queued["capture"]["capturedAt"],
            json!("2026-08-05T18:02:00+00:00")
        );
        // Who pressed Save is recorded at Save time, not at drain time [R13.2].
        assert_eq!(queued["capture"]["committedByStaffId"], json!(STAFF_ID));
        assert_eq!(queued["po_linkage"]["purchaseOrderId"], json!(PO_ID));
    }

    #[test]
    fn supplier_import_commit_preserves_a_caller_supplied_save_time_and_saver() {
        let db = test_db_state();

        let mut payload = base_payload();
        payload["recordedAt"] = json!("2026-08-05T18:30:00+00:00");
        payload["capture"]["committedByStaffId"] = json!("99999999-9999-4999-8999-999999999999");

        capture_supplier_import_commit(&db, &payload).expect("capture commit");
        let (_, _, _, queued_data, _, _, _) = read_queue_row(&db);
        let queued: Value = serde_json::from_str(&queued_data).expect("queued payload parses");
        assert_eq!(
            queued.get("recorded_at").and_then(Value::as_str),
            Some("2026-08-05T18:30:00+00:00"),
        );
        assert_eq!(
            queued["capture"]["committedByStaffId"],
            json!("99999999-9999-4999-8999-999999999999"),
            "an explicitly named saver is never overwritten",
        );
    }

    #[test]
    fn a_commit_without_a_purchase_order_is_queued_unlinked() {
        let db = test_db_state();

        let mut payload = base_payload();
        payload
            .as_object_mut()
            .expect("payload object")
            .remove("poLinkage");

        capture_supplier_import_commit(&db, &payload).expect("capture unlinked commit");
        let (_, _, _, queued_data, _, _, _) = read_queue_row(&db);
        let queued: Value = serde_json::from_str(&queued_data).expect("queued payload parses");
        assert_eq!(
            queued.get("po_linkage"),
            Some(&Value::Null),
            "PO linkage is optional — declining it must not block Save",
        );
    }

    #[test]
    fn supplier_import_commit_validation_failures_never_enqueue() {
        let db = test_db_state();

        for (field, expected_error) in [("draft", "draft"), ("capture", "capture")] {
            let mut payload = base_payload();
            payload
                .as_object_mut()
                .expect("payload object")
                .remove(field);
            let error = capture_supplier_import_commit(&db, &payload)
                .expect_err("missing required field must fail");
            assert!(
                error.contains(expected_error),
                "expected '{expected_error}' in '{error}'"
            );
        }

        // Provenance the server enum would reject, and a PO id that would
        // reach a procurement RPC, are refused at capture rather than queued
        // to dead-letter later.
        let mut without_capture_time = base_payload();
        without_capture_time["capture"]
            .as_object_mut()
            .expect("capture object")
            .remove("capturedAt");
        let error = capture_supplier_import_commit(&db, &without_capture_time)
            .expect_err("missing capture time must fail");
        assert!(error.contains("capture time"), "unexpected error: {error}");

        let mut without_staff = base_payload();
        without_staff
            .as_object_mut()
            .expect("payload object")
            .remove("staffId");
        without_staff["capture"]
            .as_object_mut()
            .expect("capture object")
            .remove("committedByStaffId");
        let error = capture_supplier_import_commit(&db, &without_staff)
            .expect_err("missing staff id must fail");
        assert!(error.contains("staff id"), "unexpected error: {error}");

        let mut bad_po = base_payload();
        bad_po["poLinkage"]["purchaseOrderId"] = json!("../escape");
        let error = capture_supplier_import_commit(&db, &bad_po).expect_err("bad PO id must fail");
        assert!(error.contains("uuid"), "unexpected error: {error}");

        let mut bad_mode = base_payload();
        bad_mode["poLinkage"]["mode"] = json!("just_link_it");
        let error = capture_supplier_import_commit(&db, &bad_mode).expect_err("bad mode must fail");
        assert!(error.contains("linkage mode"), "unexpected error: {error}");

        let conn = db.conn.lock().expect("db lock");
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .expect("count queue rows");
        assert_eq!(queued, 0, "validation failures must not enqueue");
    }
}

#[cfg(test)]
mod inventory_cache_tests {
    use super::*;
    use crate::commands::api_bridge::cache_admin_get_response;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn test_db_state() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        sync_queue::create_tables(&conn).expect("create parity queue tables");
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    /// Module audit 2026-09-16: fractional stock (2.5 kg) used to be read as 0 before the
    /// delta was applied, so the offline cache showed `adjustment` instead of
    /// `stock + adjustment`, and a fractional delta was rejected outright.
    #[test]
    fn patch_inventory_cache_keeps_fractional_quantities() {
        let database = test_db_state();
        let response = json!({
            "success": true,
            "inventory": [{
                "id": "item-1",
                "product_id": "item-1",
                "stock_quantity": 2.5,
                "quantity": 2.5,
                "updated_at": "2026-01-01T00:00:00Z"
            }]
        });
        cache_admin_get_response(&database, "/api/pos/inventory", &response)
            .expect("seed inventory cache");

        let updated = patch_inventory_cache(&database, "item-1", -0.75)
            .expect("patch cache")
            .expect("item found in cache");

        assert_eq!(updated["stock_quantity"], json!(1.75));
        assert_eq!(updated["quantity"], json!(1.75));
    }

    #[test]
    fn inventory_adjust_payload_accepts_fractional_deltas() {
        let payload: InventoryAdjustPayload =
            serde_json::from_value(json!({ "product_id": "item-1", "adjustment": 0.5 }))
                .expect("fractional adjustment deserializes");
        assert_eq!(payload.adjustment, 0.5);
    }
}

#[cfg(test)]
mod stale_write_capture_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn row(updated_at: Option<&str>) -> Map<String, Value> {
        let mut object = Map::new();
        object.insert("id".into(), json!("task-1"));
        object.insert("status".into(), json!("pending"));
        if let Some(stamp) = updated_at {
            object.insert("updated_at".into(), json!(stamp));
        }
        object
    }

    /// Real schema via the production migration chain + the parity queue DDL.
    fn test_db_state() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        sync_queue::create_tables(&conn).expect("create parity queue tables");
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    #[test]
    fn first_offline_change_captures_the_server_stamp_and_marks_the_row() {
        let mut object = row(Some("2026-09-16T10:00:00Z"));
        assert_eq!(
            capture_server_updated_at(&mut object).as_deref(),
            Some("2026-09-16T10:00:00Z")
        );
        assert_eq!(
            object.get("server_updated_at").and_then(Value::as_str),
            Some("2026-09-16T10:00:00Z")
        );
    }

    #[test]
    fn a_second_offline_change_sends_no_expectation() {
        let mut object = row(Some("2026-09-16T10:00:00Z"));
        capture_server_updated_at(&mut object).expect("first capture");
        object.insert("updated_at".into(), json!("2026-09-16T10:05:00Z"));
        assert_eq!(capture_server_updated_at(&mut object), None);
        assert_eq!(
            object.get("server_updated_at").and_then(Value::as_str),
            Some("2026-09-16T10:00:00Z")
        );
    }

    #[test]
    fn a_row_without_a_server_stamp_sends_no_expectation() {
        let mut object = row(None);
        assert_eq!(capture_server_updated_at(&mut object), None);
        assert!(!object.contains_key("server_updated_at"));
        let mut blank = row(Some("  "));
        assert_eq!(capture_server_updated_at(&mut blank), None);
    }

    #[test]
    fn housekeeping_cache_patch_returns_the_expectation_once() {
        let db = test_db_state();
        cache_admin_get_response(
            &db,
            "/api/pos/housekeeping",
            &json!({
                "success": true,
                "tasks": [
                    { "id": "task-1", "status": "pending", "updated_at": "2026-09-16T10:00:00Z" },
                    { "id": "task-2", "status": "pending" }
                ]
            }),
        )
        .expect("seed housekeeping cache");

        let (updated, expected) =
            patch_housekeeping_cache(&db, "task-1", "status", json!("in_progress"))
                .expect("first patch");
        assert_eq!(expected.as_deref(), Some("2026-09-16T10:00:00Z"));
        let updated = updated.expect("patched task");
        assert_eq!(
            updated.get("status").and_then(Value::as_str),
            Some("in_progress")
        );
        assert_eq!(
            updated.get("server_updated_at").and_then(Value::as_str),
            Some("2026-09-16T10:00:00Z")
        );

        let (_, expected_again) =
            patch_housekeeping_cache(&db, "task-1", "status", json!("completed"))
                .expect("second patch");
        assert_eq!(expected_again, None);

        let (_, never_seen) =
            patch_housekeeping_cache(&db, "task-2", "status", json!("in_progress"))
                .expect("patch of a row without a server stamp");
        assert_eq!(never_seen, None);
    }
}

#[cfg(test)]
mod reservation_durability_tests {
    use super::*;
    #[test]
    fn reservation_patch_preserves_customer_and_only_changes_requested_fields() {
        let mut row = json!({"id":"booking","customer_name":"Ada","party_size":4,"table_id":"table-1","status":"pending"});
        reservation_patch(
            &mut row,
            &json!({"status":"cancelled","cancellation_reason":"Called"}),
        );
        assert_eq!(row["customer_name"], "Ada");
        assert_eq!(row["party_size"], 4);
        assert_eq!(row["table_id"], "table-1");
        assert_eq!(row["cancellation_reason"], "Called");
    }
    #[test]
    fn reservation_document_and_outbox_roll_back_together_on_queue_failure() {
        let conn = Connection::open_in_memory().unwrap();
        db::run_migrations_for_test(&conn);
        sync_queue::create_tables(&conn).unwrap();
        let row = json!({"id":"local-res","organization_id":"org-1","branch_id":"branch-1","customer_name":"Ada"});
        conn.execute_batch("CREATE TRIGGER refuse_reservation BEFORE INSERT ON parity_sync_queue WHEN NEW.table_name='reservations' BEGIN SELECT RAISE(ABORT,'disk full'); END;").unwrap();
        assert!(persist_reservation_mutation(&conn, &row, &row, "INSERT").is_err());
        let count: i64 = conn
            .query_row("SELECT count(*) FROM reservation_local_identity", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[cfg(test)]
mod hotel_departure_tests {
    use super::*;
    #[test]
    fn hotel_room_status_never_frees_occupied_or_active_folio() {
        for room in [
            json!({"status":"occupied"}),
            json!({"status":"available","active_folio":{"id":"folio"}}),
            json!({"effective_status":"occupied"}),
        ] {
            for next in ["available", "cleaning", "maintenance", "reserved"] {
                assert!(room_status_requires_checkout(&room, next));
            }
            assert!(!room_status_requires_checkout(&room, "occupied"));
        }
        assert!(!room_status_requires_checkout(
            &json!({"status":"cleaning","active_folio":null}),
            "available"
        ));
    }
}
