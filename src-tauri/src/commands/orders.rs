use chrono::Utc;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

use crate::database_lock::run_blocking_command;
use crate::edit_settlement_recovery::EditRefusal;
use crate::money::Cents;
use crate::{
    can_transition_locally, db, fetch_supabase_rows, normalize_status_for_storage, order_ownership,
    payload_arg0_as_string, payment_integrity, payments, print, read_local_json_array, refunds,
    resolve_order_id, storage, sync, value_f64, value_i64, value_str, write_local_json,
};

/// Apply authoritative table/check identity and persist its scoped server ledger.
/// Both table snapshot commands run on the blocking pool, never the window
/// thread or a runtime worker (Tomikro 20/10/2026, see database_lock.rs).
#[tauri::command]
pub async fn orders_apply_table_session_snapshot(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("orders_apply_table_session_snapshot", move || {
        let db = app.state::<db::DbState>();
        let payload = arg0.ok_or("Missing table session snapshot")?;
        let result = {
            let conn = db
                .lock_traced("orders_apply_table_session_snapshot")
                .map_err(|error| error.to_string())?;
            let result = crate::sync_queue::apply_table_session_snapshot(&conn, &payload)?;
            if let Some(session) = payload.get("session") {
                // Missing proof prevents offline use; it must not discard an online
                // response or replace it with a reconstructed parent-order check.
                if let Err(error) = crate::table_session_cache::save(&conn, session) {
                    tracing::warn!(error = %error, "Scoped table check could not be cached");
                }
            }
            result
        };
        if result.get("applied").and_then(Value::as_bool) == Some(true) {
            let _ = app.emit("order_realtime_update", &result);
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn orders_get_table_session_snapshot(
    arg0: Option<Value>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    run_blocking_command("orders_get_table_session_snapshot", move || {
        let db = app.state::<db::DbState>();
        let request = arg0.ok_or("Missing table cache request")?;
        let conn = db
            .lock_traced("orders_get_table_session_snapshot")
            .map_err(|error| error.to_string())?;
        crate::table_session_cache::load(&conn, &request)
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderUpdateStatusPayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
    status: String,
    #[serde(default, alias = "estimated_time")]
    estimated_time: Option<i64>,
    /// Reason text supplied when the operator cancels the order. Persisted on
    /// the local row and included in the outbound sync payload so the admin
    /// dashboard can store and display it. Ignored for non-cancellation status
    /// transitions.
    #[serde(
        default,
        alias = "cancellation_reason",
        alias = "cancelReason",
        alias = "cancel_reason",
        alias = "reason"
    )]
    cancellation_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderUpdateItemsRawPayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
    #[serde(default)]
    items: Vec<serde_json::Value>,
    #[serde(
        default,
        alias = "order_notes",
        alias = "notes",
        alias = "special_instructions"
    )]
    order_notes: Option<serde_json::Value>,
    #[serde(default, alias = "expected_version")]
    expected_version: Option<i64>,
    #[serde(default, alias = "table_session_id")]
    table_session_id: Option<String>,
    #[serde(default, alias = "client_event_id")]
    client_event_id: Option<String>,
    #[serde(default)]
    order_updates: Option<EditSettlementOrderUpdatesPayload>,
    #[serde(default)]
    financials: Option<EditSettlementFinancialsPayload>,
}

#[derive(Debug)]
struct OrderUpdateItemsPayload {
    order_id: String,
    items: Vec<serde_json::Value>,
    order_notes: Option<String>,
    expected_version: Option<i64>,
    table_session_id: Option<String>,
    client_event_id: Option<String>,
    order_updates: Option<EditSettlementOrderUpdatesPayload>,
    financials: Option<EditSettlementFinancialsPayload>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderUpdateFinancialsPayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
    #[serde(alias = "total_amount")]
    total_amount: f64,
    #[serde(default)]
    subtotal: Option<f64>,
    #[serde(default, alias = "discount_amount")]
    discount_amount: Option<f64>,
    #[serde(default, alias = "discount_percentage")]
    discount_percentage: Option<f64>,
    #[serde(default, alias = "tax_amount")]
    tax_amount: Option<f64>,
    #[serde(default, alias = "delivery_fee")]
    delivery_fee: Option<f64>,
    #[serde(default, alias = "tip_amount")]
    tip_amount: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderUpdateCustomerInfoPayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
    #[serde(default, alias = "customer_id")]
    customer_id: Option<String>,
    #[serde(alias = "customer_name")]
    customer_name: String,
    #[serde(default, alias = "customer_email")]
    customer_email: Option<String>,
    #[serde(alias = "customer_phone")]
    customer_phone: String,
    #[serde(alias = "delivery_address")]
    #[serde(alias = "address")]
    delivery_address: String,
    #[serde(default, alias = "delivery_address_id")]
    delivery_address_id: Option<String>,
    #[serde(default, alias = "delivery_postal_code")]
    #[serde(alias = "postal_code")]
    #[serde(alias = "postalCode")]
    delivery_postal_code: Option<String>,
    #[serde(default, alias = "delivery_floor")]
    delivery_floor: Option<String>,
    #[serde(default, alias = "delivery_notes")]
    #[serde(alias = "notes")]
    delivery_notes: Option<String>,
    #[serde(default, alias = "name_on_ringer")]
    name_on_ringer: Option<String>,
    #[serde(default, alias = "delivery_latitude")]
    delivery_latitude: Option<f64>,
    #[serde(default, alias = "delivery_longitude")]
    delivery_longitude: Option<f64>,
    #[serde(default, alias = "delivery_address_fingerprint")]
    delivery_address_fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PickupToDeliveryConversionPayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
    #[serde(default, alias = "customer_id")]
    customer_id: Option<String>,
    #[serde(alias = "customer_name")]
    customer_name: String,
    #[serde(alias = "customer_phone")]
    customer_phone: String,
    #[serde(default, alias = "customer_email")]
    customer_email: Option<String>,
    #[serde(alias = "delivery_address")]
    delivery_address: String,
    #[serde(default, alias = "delivery_address_id")]
    delivery_address_id: Option<String>,
    #[serde(default, alias = "delivery_city")]
    delivery_city: Option<String>,
    #[serde(default, alias = "delivery_postal_code")]
    #[serde(alias = "postal_code")]
    #[serde(alias = "postalCode")]
    delivery_postal_code: Option<String>,
    #[serde(default, alias = "delivery_floor")]
    delivery_floor: Option<String>,
    #[serde(default, alias = "delivery_notes")]
    #[serde(alias = "notes")]
    delivery_notes: Option<String>,
    #[serde(default, alias = "name_on_ringer")]
    name_on_ringer: Option<String>,
    #[serde(default, alias = "delivery_latitude")]
    delivery_latitude: Option<f64>,
    #[serde(default, alias = "delivery_longitude")]
    delivery_longitude: Option<f64>,
    #[serde(default, alias = "delivery_address_fingerprint")]
    delivery_address_fingerprint: Option<String>,
    #[serde(default, alias = "delivery_zone_id")]
    delivery_zone_id: Option<String>,
    #[serde(alias = "delivery_fee")]
    delivery_fee: f64,
    #[serde(alias = "total_amount")]
    total_amount: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderDeletePayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
}

fn present_json_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, serde::Serialize, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
struct EditSettlementOrderUpdatesPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    customer_id: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    customer_name: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    customer_phone: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    customer_email: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_address: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_zone_id: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_address_fingerprint: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_longitude: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_latitude: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_address_id: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_city: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_postal_code: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_floor: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    delivery_notes: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    name_on_ringer: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_fee: Option<f64>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    table_number: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    waiter_id: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    driver_id: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    driver_name: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
struct EditSettlementFinancialsPayload {
    #[serde(default, alias = "total_amount")]
    total_amount: Option<f64>,
    #[serde(default)]
    subtotal: Option<f64>,
    #[serde(default, alias = "discount_amount")]
    discount_amount: Option<f64>,
    #[serde(default, alias = "discount_percentage")]
    discount_percentage: Option<f64>,
    #[serde(default, alias = "tax_amount")]
    tax_amount: Option<f64>,
    #[serde(default, alias = "delivery_fee")]
    delivery_fee: Option<f64>,
    #[serde(default, alias = "tip_amount")]
    tip_amount: Option<f64>,
    #[serde(default)]
    quote: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderEditSettlementRawPayload {
    #[serde(alias = "order_id")]
    #[serde(alias = "id")]
    #[serde(alias = "supabaseId")]
    #[serde(alias = "supabase_id")]
    order_id: String,
    #[serde(default)]
    items: Vec<serde_json::Value>,
    #[serde(
        default,
        alias = "order_notes",
        alias = "notes",
        alias = "special_instructions"
    )]
    order_notes: Option<serde_json::Value>,
    #[serde(default, alias = "order_updates")]
    order_updates: Option<EditSettlementOrderUpdatesPayload>,
    #[serde(default)]
    financials: Option<EditSettlementFinancialsPayload>,
    #[serde(default, alias = "client_event_id")]
    client_event_id: Option<String>,
    #[serde(default, alias = "expected_version")]
    expected_version: Option<i64>,
    #[serde(default, alias = "expected_local_version")]
    expected_local_version: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditSettlementPaymentPayload {
    method: String,
    amount: f64,
    #[serde(default, alias = "discount_amount")]
    discount_amount: Option<f64>,
    #[serde(default, alias = "cash_received")]
    cash_received: Option<f64>,
    #[serde(default, alias = "change_given")]
    change_given: Option<f64>,
    #[serde(default, alias = "transaction_ref")]
    transaction_ref: Option<String>,
    #[serde(default, alias = "payment_origin")]
    payment_origin: Option<String>,
    #[serde(default, alias = "terminal_device_id")]
    terminal_device_id: Option<String>,
    #[serde(default, alias = "terminal_approved")]
    terminal_approved: Option<bool>,
    #[serde(default, alias = "staff_id")]
    staff_id: Option<String>,
    #[serde(default, alias = "staff_shift_id")]
    staff_shift_id: Option<String>,
    #[serde(default, alias = "collected_by")]
    collected_by: Option<String>,
    #[serde(default)]
    items: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditSettlementRefundPayload {
    #[serde(alias = "payment_id")]
    payment_id: String,
    amount: f64,
    reason: String,
    #[serde(default, alias = "refund_method")]
    refund_method: Option<String>,
    #[serde(default, alias = "cash_handler")]
    cash_handler: Option<String>,
    #[serde(default, alias = "staff_id")]
    staff_id: Option<String>,
    #[serde(default, alias = "staff_shift_id")]
    staff_shift_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EditSettlementActionPayload {
    None,
    MarkPartial,
    Collect {
        #[serde(default)]
        payments: Vec<EditSettlementPaymentPayload>,
    },
    Refund {
        #[serde(default)]
        refunds: Vec<EditSettlementRefundPayload>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderEditSettlementApplyRawPayload {
    #[serde(flatten)]
    _order: OrderEditSettlementRawPayload,
    action: EditSettlementActionPayload,
}

#[derive(Debug)]
struct OrderEditSettlementPayload {
    order_id: String,
    items: Vec<serde_json::Value>,
    order_notes: Option<String>,
    order_updates: Option<EditSettlementOrderUpdatesPayload>,
    financials: Option<EditSettlementFinancialsPayload>,
    client_event_id: Option<String>,
    expected_version: Option<i64>,
    expected_local_version: Option<i64>,
}

fn parse_order_update_status_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
) -> Result<OrderUpdateStatusPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(mut obj)) => {
            if obj.get("status").is_none() {
                if let Some(status) = arg1 {
                    obj.insert("status".to_string(), serde_json::Value::String(status));
                }
            }
            serde_json::Value::Object(obj)
        }
        Some(serde_json::Value::String(order_id)) => {
            serde_json::json!({ "orderId": order_id, "status": arg1 })
        }
        Some(v) => v,
        None => serde_json::json!({ "status": arg1 }),
    };
    let mut parsed: OrderUpdateStatusPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid order status payload: {e}"))?;
    parsed.order_id = parsed.order_id.trim().to_string();
    parsed.status = parsed.status.trim().to_string();
    if parsed.order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    if parsed.status.is_empty() {
        return Err("Missing status".into());
    }
    Ok(parsed)
}

fn attach_kiosk_payment_method_to_metadata(
    raw_metadata: Option<&Value>,
    payment_method: Option<&str>,
) -> Option<String> {
    let mut metadata = match raw_metadata? {
        Value::Null => return None,
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(parsed) => parsed,
                Err(_) => return Some(trimmed.to_string()),
            }
        }
        value => value.clone(),
    };

    if let Some(method) = payment_method
        .map(str::trim)
        .filter(|method| matches!(*method, "cash" | "card" | "room_charge"))
    {
        if let Some(kiosk) = metadata.get_mut("kiosk").and_then(Value::as_object_mut) {
            kiosk.insert(
                "paymentMethod".to_string(),
                Value::String(method.to_string()),
            );
            kiosk.insert(
                "payment_method".to_string(),
                Value::String(method.to_string()),
            );
        }
    }

    Some(metadata.to_string())
}

fn load_canonical_order_status(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<String, String> {
    conn.query_row(
        "SELECT COALESCE(status, 'pending') FROM orders WHERE id = ?1",
        rusqlite::params![order_id],
        |row| row.get::<_, String>(0),
    )
    .map(|status| normalize_status_for_storage(&status))
    .map_err(|e| format!("load order status: {e}"))
}

fn ensure_order_status_transition_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
    next_status: &str,
) -> Result<String, String> {
    ensure_order_status_transition_with_room_confirmation(conn, order_id, next_status, false)
}

fn ensure_order_status_transition_with_room_confirmation(
    conn: &rusqlite::Connection,
    order_id: &str,
    next_status: &str,
    room_charge_confirmed: bool,
) -> Result<String, String> {
    let previous_status = load_canonical_order_status(conn, order_id)?;
    let next_status = normalize_status_for_storage(next_status);

    if previous_status == "pending"
        && !room_charge_confirmed
        && matches!(
            next_status.as_str(),
            "confirmed" | "preparing" | "ready" | "out_for_delivery" | "delivered" | "completed"
        )
    {
        if order_requests_room_charge(conn, order_id)? {
            return Err(
                "ROOM_CHARGE_UNAVAILABLE: use online approval to confirm the room bill first"
                    .into(),
            );
        }
    }

    if can_transition_locally(&previous_status, &next_status) {
        Ok(previous_status)
    } else {
        Err(format!(
            "Invalid status transition: {previous_status} -> {next_status}"
        ))
    }
}

#[derive(Clone, Copy)]
enum BoxOrderMutation<'a> {
    Generic,
    Accept(Option<i64>),
    Reject(Option<&'a str>),
    NotifyReady,
}

/// Runs before status, drawer, earnings or network side effects. The canonical
/// plugin wins; older platform rows can carry it in ghost metadata instead.
fn is_box_order(conn: &rusqlite::Connection, order_id: &str) -> Result<bool, String> {
    let (plugin, metadata): (String, String) = conn
        .query_row(
            "SELECT COALESCE(plugin, ''), COALESCE(ghost_metadata, '') FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("load BOX order context: {e}"))?;
    let metadata: Value = serde_json::from_str(&metadata).unwrap_or(Value::Null);
    let platform = if plugin.trim().is_empty() {
        metadata
            .pointer("/food_delivery/platform")
            .and_then(Value::as_str)
            .unwrap_or("")
    } else {
        plugin.as_str()
    };
    Ok(matches!(
        platform.trim().to_ascii_lowercase().as_str(),
        "box" | "box_gr" | "boxgr"
    ))
}

fn ensure_box_order_mutation_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
    next_status: &str,
    mutation: BoxOrderMutation<'_>,
) -> Result<(), String> {
    if normalize_status_for_storage(next_status) == "cancelled" {
        ensure_platform_cancellation_allowed(conn, order_id)?;
    }
    if !is_box_order(conn, order_id)? {
        return Ok(());
    }

    let current = load_canonical_order_status(conn, order_id)?;
    let next = normalize_status_for_storage(next_status);
    let allowed = match mutation {
        BoxOrderMutation::Accept(estimate) => {
            current == "pending"
                && next == "confirmed"
                && estimate.is_some_and(|minutes| minutes > 0)
        }
        BoxOrderMutation::Reject(reason) => {
            static REASONS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
            let reasons = REASONS.get_or_init(|| {
                serde_json::from_str(include_str!(
                    "../../../../shared/box-rejection-reasons.json"
                ))
                .expect("shared BOX rejection reasons must be a valid JSON string array")
            });
            current == "pending"
                && next == "cancelled"
                && reason.is_some_and(|value| reasons.iter().any(|official| official == value))
        }
        BoxOrderMutation::NotifyReady => false,
        BoxOrderMutation::Generic => {
            if matches!(current.as_str(), "cancelled" | "rejected") {
                false
            } else if current == "pending" {
                // A decision the server closed takes no accept or decline any
                // more: staff may close the order here, a plain local cancel
                // that never reaches BOX (the server takes it as one).
                next == "pending" || (next == "cancelled" && box_decision_closed(conn, order_id)?)
            } else if next == "cancelled" {
                box_local_cancellation_allowed(conn, order_id, &current)?
            } else {
                !matches!(next.as_str(), "cancelled" | "rejected" | "pending")
            }
        }
    };
    if allowed {
        Ok(())
    } else {
        Err("BOX requires a pending accept with estimate or an exact rejection reason; decisions are final and platform-ready notification is unsupported".into())
    }
}

/// Canonical SQLite disposition only; shared/platforms/order-cancellation.ts owns the UI/server policy.
/// Unknown delivery is refused locally. The server alone resolves connection credentials.
fn ensure_platform_cancellation_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<(), String> {
    let (plugin, status, metadata, order_type): (String, String, String, String) = conn.query_row(
        "SELECT COALESCE(plugin, ''), status, COALESCE(ghost_metadata, ''), COALESCE(order_type, '') FROM orders WHERE id = ?1",
        rusqlite::params![order_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).map_err(|e| format!("load platform cancellation context: {e}"))?;
    if !matches!(
        status.as_str(),
        "confirmed" | "preparing" | "ready" | "out_for_delivery" | "delivered" | "completed"
    ) {
        return Ok(());
    }
    let metadata: Value = serde_json::from_str(&metadata).unwrap_or(Value::Null);
    let empty = Value::Null;
    let food = metadata.get("food_delivery").unwrap_or(&empty);
    let platform = if plugin.trim().is_empty() {
        food.get("platform").and_then(Value::as_str).unwrap_or("")
    } else {
        &plugin
    };
    if !crate::platforms::is_external_delivery_platform(platform) {
        return Ok(());
    }
    let store_delivers = if is_box_order(conn, order_id)? {
        food.get("box_daas")
            .and_then(Value::as_bool)
            .map(|daas| !daas)
            .unwrap_or(
                food.get("delivery_provider").and_then(Value::as_str) == Some("vendor_delivery"),
            )
    } else {
        food.get("delivery_provider").and_then(Value::as_str) == Some("vendor_delivery")
    };
    let pickup = matches!(order_type.as_str(), "pickup" | "takeaway")
        && food
            .get("delivery_provider")
            .and_then(Value::as_str)
            .is_none()
        && food.get("box_daas").and_then(Value::as_bool).is_none();
    if store_delivers || pickup {
        Ok(())
    } else {
        Err("PLATFORM_COURIER_CANCELLATION_ONLY: Only the platform can cancel an accepted order delivered by its courier".into())
    }
}

/// Native mirror of shared/box-order-contract.ts: a local status change, never
/// a BOX decision. Keep money guards in the ordinary cancellation path.
fn box_local_cancellation_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
    status: &str,
) -> Result<bool, String> {
    if !matches!(
        status,
        "confirmed" | "preparing" | "ready" | "out_for_delivery" | "delivered" | "completed"
    ) {
        return Ok(false);
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT ghost_metadata FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("load BOX delivery metadata: {e}"))?;
    let metadata = raw
        .as_deref()
        .and_then(|value| serde_json::from_str::<Value>(value).ok());
    let empty = Value::Null;
    let food = metadata
        .as_ref()
        .and_then(|value| value.get("food_delivery"))
        .unwrap_or(&empty);
    let store_delivers = match food.get("box_daas").and_then(Value::as_bool) {
        Some(daas) => !daas,
        None => food.get("delivery_provider").and_then(Value::as_str) == Some("vendor_delivery"),
    };
    if !store_delivers {
        let order_type: String = conn
            .query_row(
                "SELECT COALESCE(order_type, '') FROM orders WHERE id = ?1",
                [order_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !matches!(order_type.as_str(), "pickup" | "takeaway") {
            return Ok(false);
        }
    }
    if food.get("prepaid").and_then(Value::as_bool) == Some(true)
        || food.get("payment_method").and_then(Value::as_str) == Some("online")
        || food.get("payment_type").and_then(Value::as_str) == Some("card")
    {
        return Err(
            "BOX_PREPAID_LOCAL_CANCEL_UNSUPPORTED: Prepaid orders must be cancelled through BOX"
                .into(),
        );
    }
    Ok(true)
}

/// True when the server closed this BOX order's decision: the local copy of
/// `ghost_metadata._the_small_box_decision` has `state: "closed"` (BOX
/// expired or refused it, or the outcome is unknown and staff check it with
/// BOX; shared/box-order-contract.ts). Missing or unreadable metadata is
/// never read as closed.
fn box_decision_closed(conn: &rusqlite::Connection, order_id: &str) -> Result<bool, String> {
    let metadata: Option<String> = conn
        .query_row(
            "SELECT ghost_metadata FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("load BOX decision state: {e}"))?;
    Ok(metadata
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|metadata| {
            metadata
                .pointer("/_the_small_box_decision/state")
                .and_then(Value::as_str)
                == Some("closed")
        }))
}

fn status_requires_payment_integrity_guard(next_status: &str) -> bool {
    matches!(
        normalize_status_for_storage(next_status).as_str(),
        "completed" | "delivered"
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ForceOrderSyncRetryResult {
    updated: usize,
    inserted_fallback: bool,
    blocked_by_invalid_transition: bool,
}

const REPAIR_SETTLEMENT_ROUTE_REQUIRED: &str = "REPAIR_SETTLEMENT_ROUTE_REQUIRED";

fn ensure_renderer_order_payload_is_not_repair_settlement(payload: &Value) -> Result<(), String> {
    let is_repair_settlement = value_str(payload, &["order_context", "orderContext"])
        .is_some_and(|context| context.trim().eq_ignore_ascii_case("repair_settlement"));
    if is_repair_settlement {
        return Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string());
    }
    if let Some(order_data) = payload.get("orderData") {
        ensure_renderer_order_payload_is_not_repair_settlement(order_data)?;
    }
    Ok(())
}

fn ensure_renderer_order_is_not_repair_settlement(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<(), String> {
    if conn.query_row("SELECT EXISTS(SELECT 1 FROM orders WHERE (id=?1 OR supabase_id=?1) AND order_context='folio_settlement')",[order_id],|r|r.get::<_,bool>(0)).map_err(crate::edit_settlement_recovery::storage_error)? {
        return Err("FOLIO_SETTLEMENT_IMMUTABLE".into());
    }
    let is_repair_settlement = conn
        .query_row(
            "SELECT lower(trim(COALESCE(order_context, ''))) = 'repair_settlement'
             FROM orders
             WHERE id = ?1 OR supabase_id = ?1
             LIMIT 1",
            [order_id],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(crate::edit_settlement_recovery::storage_error)?
        .unwrap_or(false);
    if is_repair_settlement {
        return Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string());
    }
    Ok(())
}

fn order_has_current_table_binding(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<bool, String> {
    conn.query_row("SELECT NULLIF(TRIM(COALESCE(table_id,'')),'') IS NOT NULL OR NULLIF(TRIM(COALESCE(table_session_id,'')),'') IS NOT NULL OR (order_type IN ('dine-in','dine_in') AND NULLIF(TRIM(COALESCE(table_number,'')),'') IS NOT NULL) FROM orders WHERE id=?1",
        [order_id],|row|row.get(0)).map_err(|error|format!("Read canonical table binding before mutation: {error}"))
}

fn ensure_generic_table_cancellation_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<(), String> {
    if order_has_current_table_binding(conn, order_id)? {
        return Err("TABLE_ORDER_CANONICAL_CANCEL_REQUIRED: Open Tables and cancel the bound check with staff approval. The order and table were not changed.".into());
    }
    Ok(())
}

fn ensure_table_history_delete_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<(), String> {
    let refusal="TABLE_ORDER_HISTORY_DELETE_REFUSED: Table order history must be retained. Open Tables to cancel or settle the check; the order was not deleted.";
    if order_has_current_table_binding(conn, order_id)? {
        return Err(refusal.into());
    }
    let (remote,organization,branch,owner):(Option<String>,Option<String>,Option<String>,Option<String>)=conn.query_row("SELECT supabase_id,organization_id,branch_id,owner_terminal_id FROM orders WHERE id=?1",[order_id],
        |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).map_err(|error|error.to_string())?;
    if crate::table_session_cache::has_order_history(
        conn,
        order_id,
        remote.as_deref(),
        organization.as_deref(),
        branch.as_deref(),
        owner.as_deref(),
    )? {
        return Err(refusal.into());
    }
    let exists:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='table_session_snapshots_v1')",[],|row|row.get(0)).map_err(|error|error.to_string())?;
    if !exists {
        return Ok(());
    }
    let mut statement=conn.prepare("SELECT snapshot_json FROM table_session_snapshots_v1 WHERE (?1 IS NULL OR organization_id=?1) AND (?2 IS NULL OR branch_id=?2)").map_err(|error|error.to_string())?;
    let snapshots = statement
        .query_map(rusqlite::params![organization, branch], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| error.to_string())?;
    let matches =
        |id: Option<&str>| id.is_some_and(|id| id == order_id || remote.as_deref() == Some(id));
    for raw in snapshots {
        let snapshot: Value = serde_json::from_str(&raw.map_err(|error| error.to_string())?)
            .map_err(|_| {
                "Table history is unreadable; reconnect and restore it before deleting an order"
            })?;
        if matches(snapshot.get("active_order_id").and_then(Value::as_str))
            || matches(snapshot.pointer("/order/id").and_then(Value::as_str))
            || snapshot
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| matches(item.get("order_id").and_then(Value::as_str)))
                })
        {
            return Err(refusal.into());
        }
    }
    Ok(())
}

fn resolve_renderer_deletable_order_id(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<Option<String>, String> {
    let row = conn
        .query_row(
            "SELECT id, lower(trim(COALESCE(order_context, '')))
             FROM orders
             WHERE id = ?1 OR supabase_id = ?1
             LIMIT 1",
            [order_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| format!("resolve renderer deletable order: {error}"))?;
    match row {
        Some((_, context)) if context == "repair_settlement" => {
            Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string())
        }
        Some((id, _)) => {
            ensure_table_history_delete_allowed(conn, &id)?;
            Ok(Some(id))
        }
        None => Ok(None),
    }
}

fn resolve_renderer_order_id(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
) -> Result<String, String> {
    let row = conn
        .query_row(
            "SELECT id, lower(trim(COALESCE(order_context, '')))
             FROM orders
             WHERE id = ?1 OR supabase_id = ?1
             LIMIT 1",
            [order_id_raw],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    match row {
        Some((_, context)) if context == "repair_settlement" => {
            Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string())
        }
        Some((id, _)) => Ok(id),
        None => Err("PAYMENT_ORDER_NOT_FOUND".to_string()),
    }
}

fn ensure_renderer_payload_does_not_target_existing_repair_settlement(
    conn: &rusqlite::Connection,
    payload: &Value,
) -> Result<(), String> {
    ensure_renderer_order_payload_is_not_repair_settlement(payload)?;

    let mut identities = Vec::new();
    for keys in [
        &["id", "orderId", "order_id", "supabaseId", "supabase_id"][..],
        &[
            "clientRequestId",
            "client_request_id",
            "clientOrderId",
            "client_order_id",
        ][..],
        &[
            "orderNumber",
            "order_number",
            "displayOrderNumber",
            "display_order_number",
        ][..],
    ] {
        push_unique_identity(&mut identities, value_str(payload, keys));
    }

    for identity in identities {
        let targets_repair = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1
                     FROM orders
                     WHERE (id = ?1
                            OR supabase_id = ?1
                            OR client_request_id = ?1
                            OR order_number = ?1
                            OR display_order_number = ?1)
                       AND lower(trim(COALESCE(order_context, ''))) = 'repair_settlement'
                 )",
                [identity],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| format!("check renderer order payload identity: {error}"))?;
        if targets_repair {
            return Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string());
        }
    }

    Ok(())
}

fn force_order_sync_retry_inner(
    db: &db::DbState,
    order_id: &str,
) -> Result<ForceOrderSyncRetryResult, String> {
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_renderer_order_is_not_repair_settlement(&conn, order_id)?;
    }
    sync::cleanup_order_update_queue_rows_for_order(db, Some(order_id))?;

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT id, status, lower(COALESCE(error_message, ''))
             FROM parity_sync_queue
             WHERE table_name = 'orders'
               AND record_id = ?1
               AND operation = 'UPDATE'
               AND COALESCE(module_type, '') <> 'repairs'
               AND table_name NOT IN ('repairs', 'repair_attachments')",
        )
        .map_err(|e| format!("prepare parity order retry query: {e}"))?;
    let queue_rows = stmt
        .query_map(rusqlite::params![order_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("query parity order retry rows: {e}"))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    drop(stmt);

    let blocked_by_invalid_transition = queue_rows.iter().any(|(_, status, error_message)| {
        status == "failed" && error_message.contains("invalid status transition")
    });

    let mut updated = 0usize;
    for (item_id, status, error_message) in &queue_rows {
        if !matches!(
            status.as_str(),
            "pending" | "processing" | "failed" | "conflict"
        ) {
            continue;
        }
        if status == "failed" && error_message.contains("invalid status transition") {
            continue;
        }
        crate::sync_queue::renderer_retry_item(&conn, item_id)?;
        updated += 1;
    }

    let mut inserted_fallback = false;
    if updated == 0 && !blocked_by_invalid_transition {
        let current_status = load_canonical_order_status(&conn, order_id)?;
        if !can_transition_locally(&current_status, &current_status) {
            return Err(format!(
                "Current order status is not eligible for retry: {current_status}"
            ));
        }

        let fallback_payload = serde_json::json!({
            "orderId": order_id,
            "status": current_status
        });
        enqueue_order_sync_payload(&conn, order_id, &fallback_payload)
            .map_err(|e| format!("insert fallback parity order retry: {e}"))?;
        inserted_fallback = true;
    }

    Ok(ForceOrderSyncRetryResult {
        updated,
        inserted_fallback,
        blocked_by_invalid_transition,
    })
}

fn delete_renderer_order_delete_queue_rows(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<usize, String> {
    conn.execute(
        "DELETE FROM parity_sync_queue
         WHERE table_name = 'orders'
           AND operation = 'DELETE'
           AND (record_id = ?1 OR status IN ('pending', 'processing', 'failed', 'conflict'))
           AND COALESCE(module_type, '') <> 'repairs'
           AND table_name NOT IN ('repairs', 'repair_attachments')
           AND NOT EXISTS (
               SELECT 1 FROM orders
               WHERE (orders.id = parity_sync_queue.record_id
                      OR orders.supabase_id = parity_sync_queue.record_id)
                 AND lower(trim(COALESCE(orders.order_context, ''))) = 'repair_settlement'
           )",
        rusqlite::params![order_id],
    )
    .map_err(|e| format!("delete renderer order queue rows: {e}"))
}

fn ensure_renderer_retry_processing_contains_no_repair_settlement_rows(
    conn: &rusqlite::Connection,
) -> Result<(), String> {
    let contains_repair_settlement = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1
                 FROM parity_sync_queue queue
                 JOIN orders
                   ON orders.id = queue.record_id OR orders.supabase_id = queue.record_id
                 WHERE queue.status IN ('pending', 'processing', 'failed', 'conflict')
                   AND queue.table_name = 'orders'
                   AND COALESCE(queue.module_type, '') <> 'repairs'
                   AND lower(trim(COALESCE(orders.order_context, ''))) = 'repair_settlement'
             )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|error| format!("check renderer retry repair settlement rows: {error}"))?;
    if contains_repair_settlement {
        return Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string());
    }
    Ok(())
}

fn enqueue_order_sync_payload(
    conn: &rusqlite::Connection,
    order_id: &str,
    payload: &Value,
) -> Result<(), String> {
    ensure_renderer_order_payload_is_not_repair_settlement(payload)?;
    ensure_renderer_order_is_not_repair_settlement(conn, order_id)?;
    let mut payload = payload.clone();
    order_ownership::add_order_organization(conn, order_id, &mut payload);
    crate::sync_queue::enqueue_payload_item(
        conn,
        "orders",
        order_id,
        "UPDATE",
        &payload,
        Some(0),
        Some("orders"),
        Some("server-wins"),
        Some(1),
    )
    .map(|_| ())
}

fn resolve_order_id_with_remote(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
) -> Result<(String, Option<String>), String> {
    let row = conn
        .query_row(
            "SELECT id, NULLIF(TRIM(COALESCE(supabase_id, '')), ''),
                lower(trim(COALESCE(order_context, '')))
         FROM orders
         WHERE id = ?1 OR supabase_id = ?1
         LIMIT 1",
            rusqlite::params![order_id_raw],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("resolve renderer order with remote identity: {error}"))?;
    match row {
        Some((_, _, context)) if context == "repair_settlement" => {
            Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string())
        }
        Some((id, remote_id, _)) => Ok((id, remote_id)),
        None => Err("Order not found".to_string()),
    }
}

fn push_unique_identity(candidates: &mut Vec<String>, value: Option<String>) {
    let Some(value) = normalize_optional_text(value) else {
        return;
    };
    if !candidates.iter().any(|candidate| candidate == &value) {
        candidates.push(value);
    }
}

fn value_bool_any(source: &Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        let Some(value) = source.get(*key) else {
            continue;
        };
        if let Some(flag) = value.as_bool() {
            return Some(flag);
        }
        if let Some(flag) = value.as_i64() {
            return Some(flag != 0);
        }
        if let Some(raw) = value.as_str() {
            let normalized = raw.trim().to_ascii_lowercase();
            if matches!(normalized.as_str(), "true" | "1" | "yes" | "on") {
                return Some(true);
            }
            if matches!(normalized.as_str(), "false" | "0" | "no" | "off") {
                return Some(false);
            }
        }
    }
    None
}

fn remote_order_client_identity_candidates(order_data: &Value) -> Vec<String> {
    let mut candidates = Vec::new();
    for keys in [
        &["client_order_id", "clientOrderId"][..],
        &["client_request_id", "clientRequestId"][..],
        &["local_order_id", "localOrderId"][..],
    ] {
        push_unique_identity(&mut candidates, value_str(order_data, keys));
    }
    candidates
}

fn remote_order_number_identity_candidates(order_data: &Value) -> Vec<String> {
    let mut candidates = Vec::new();
    for keys in [
        &["order_number", "orderNumber"][..],
        &["display_order_number", "displayOrderNumber"][..],
    ] {
        push_unique_identity(&mut candidates, value_str(order_data, keys));
    }
    candidates
}

fn resolve_existing_local_order_for_remote(
    conn: &rusqlite::Connection,
    remote_id: &str,
    order_data: &Value,
) -> Result<Option<String>, String> {
    if let Some(local_id) = conn
        .query_row(
            "SELECT id FROM orders WHERE supabase_id = ?1 OR id = ?1 LIMIT 1",
            rusqlite::params![remote_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("resolve remote order by remote id: {e}"))?
    {
        return Ok(Some(local_id));
    }

    for client_id in remote_order_client_identity_candidates(order_data) {
        if let Some(local_id) = conn
            .query_row(
                "SELECT id
                 FROM orders
                 WHERE id = ?1 OR client_request_id = ?1
                 LIMIT 1",
                rusqlite::params![client_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("resolve remote order by client identity: {e}"))?
        {
            return Ok(Some(local_id));
        }
    }

    for order_number in remote_order_number_identity_candidates(order_data) {
        if let Some(local_id) = conn
            .query_row(
                "SELECT id
                 FROM orders
                 WHERE order_number = ?1 OR display_order_number = ?1
                 LIMIT 1",
                rusqlite::params![order_number],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("resolve remote order by order number: {e}"))?
        {
            return Ok(Some(local_id));
        }
    }

    Ok(None)
}

fn attach_remote_order_identity_to_local(
    conn: &rusqlite::Connection,
    local_id: &str,
    remote_id: &str,
    order_data: &Value,
    synced_at: &str,
) -> Result<(), String> {
    let client_identity = remote_order_client_identity_candidates(order_data)
        .into_iter()
        .next();
    let terminal_id = value_str(order_data, &["terminal_id", "terminalId"]);
    let owner_terminal_id = value_str(order_data, &["owner_terminal_id", "ownerTerminalId"]);
    let source_terminal_id = value_str(order_data, &["source_terminal_id", "sourceTerminalId"]);
    let branch_id = value_str(order_data, &["branch_id", "branchId"]);
    let integration_environment = value_str(
        order_data,
        &["integration_environment", "integrationEnvironment"],
    )
    .filter(|value| value == "sandbox" || value == "production")
    .unwrap_or_else(|| "production".to_string());
    let is_test = value_bool_any(order_data, &["is_test", "isTest"])
        .unwrap_or(integration_environment == "sandbox");

    let updated = conn
        .execute(
        "UPDATE orders
         SET supabase_id = CASE
                 WHEN NULLIF(TRIM(COALESCE(supabase_id, '')), '') IS NULL THEN ?1
                 ELSE supabase_id
             END,
             client_request_id = CASE
                 WHEN ?2 IS NOT NULL
                  AND NULLIF(TRIM(COALESCE(client_request_id, '')), '') IS NULL THEN ?2
                 ELSE client_request_id
             END,
             terminal_id = CASE
                 WHEN ?3 IS NOT NULL
                  AND NULLIF(TRIM(COALESCE(terminal_id, '')), '') IS NULL THEN ?3
                 ELSE terminal_id
             END,
             owner_terminal_id = CASE
                 WHEN ?4 IS NOT NULL
                  AND NULLIF(TRIM(COALESCE(owner_terminal_id, '')), '') IS NULL THEN ?4
                 ELSE owner_terminal_id
             END,
             source_terminal_id = CASE
                 WHEN ?5 IS NOT NULL
                  AND NULLIF(TRIM(COALESCE(source_terminal_id, '')), '') IS NULL THEN ?5
                 ELSE source_terminal_id
             END,
             branch_id = CASE
                 WHEN ?6 IS NOT NULL
                  AND NULLIF(TRIM(COALESCE(branch_id, '')), '') IS NULL THEN ?6
                 ELSE branch_id
             END,
             integration_environment = ?7,
             is_test = ?8,
             sync_status = CASE
                 WHEN lower(COALESCE(sync_status, '')) IN ('pending', 'processing', 'failed', 'conflict') THEN sync_status
                 ELSE 'synced'
             END,
             last_synced_at = ?9
         WHERE id = ?10
           AND (
                NULLIF(TRIM(COALESCE(supabase_id, '')), '') IS NULL
                OR supabase_id = ?1
           )",
        rusqlite::params![
            remote_id,
            client_identity,
            terminal_id,
            owner_terminal_id,
            source_terminal_id,
            branch_id,
            integration_environment,
            if is_test { 1_i64 } else { 0_i64 },
            synced_at,
            local_id,
        ],
        )
        .map_err(|e| format!("attach remote order identity: {e}"))?;

    if updated == 0 {
        return Err("attach remote order identity: conflicting local supabase_id".to_string());
    }

    Ok(())
}

fn build_order_status_patch_body(
    remote_order_id: &str,
    status: &str,
    estimated_time: Option<i64>,
    cancellation_reason: Option<&str>,
    cancelled_at: Option<&str>,
) -> Value {
    let mut body = serde_json::json!({
        "id": remote_order_id,
        "status": status,
    });

    if let Some(estimated_time) = estimated_time.filter(|value| *value > 0) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("estimated_time".to_string(), Value::from(estimated_time));
            obj.insert("estimatedTime".to_string(), Value::from(estimated_time));
        }
    }

    if status == "cancelled" {
        if let Some(obj) = body.as_object_mut() {
            if let Some(reason) = cancellation_reason
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
            {
                obj.insert(
                    "cancellation_reason".to_string(),
                    Value::String(reason.to_string()),
                );
                obj.insert(
                    "cancellationReason".to_string(),
                    Value::String(reason.to_string()),
                );
            }
            if let Some(cancelled_at) = cancelled_at
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                obj.insert(
                    "cancelled_at".to_string(),
                    Value::String(cancelled_at.to_string()),
                );
                obj.insert(
                    "cancelledAt".to_string(),
                    Value::String(cancelled_at.to_string()),
                );
            }
        }
    }

    body
}

#[derive(Clone)]
struct ImmediateOrderStatusSyncContext {
    admin_url: String,
    api_key: String,
    terminal_id: String,
}

fn normalize_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_immediate_order_status_sync_context(
    db: &db::DbState,
) -> Option<ImmediateOrderStatusSyncContext> {
    crate::hydrate_terminal_credentials_from_local_settings(db);

    let (db_admin_url, db_api_key, db_terminal_id) = match db.conn.lock() {
        Ok(conn) => (
            db::get_setting(&conn, "terminal", "admin_dashboard_url")
                .or_else(|| db::get_setting(&conn, "terminal", "admin_url")),
            db::get_setting(&conn, "terminal", "pos_api_key")
                .or_else(|| db::get_setting(&conn, "terminal", "api_key")),
            db::get_setting(&conn, "terminal", "terminal_id"),
        ),
        Err(error) => {
            tracing::warn!(
                error = %error,
                "Skipping immediate order status sync because terminal settings could not be read"
            );
            (None, None, None)
        }
    };

    let raw_api_key = normalize_non_empty(
        storage::get_credential("pos_api_key")
            .or_else(|| storage::get_credential("api_key"))
            .or(db_api_key),
    )?;
    let api_key = crate::api::extract_api_key_from_connection_string(&raw_api_key)
        .unwrap_or_else(|| raw_api_key.clone());
    let admin_url = normalize_non_empty(
        storage::get_credential("admin_dashboard_url")
            .or_else(|| storage::get_credential("admin_url"))
            .or(db_admin_url)
            .or_else(|| crate::api::extract_admin_url_from_connection_string(&raw_api_key)),
    )?;
    let terminal_id = normalize_non_empty(
        storage::get_credential("terminal_id")
            .or(db_terminal_id)
            .or_else(|| crate::api::extract_terminal_id_from_connection_string(&raw_api_key)),
    )?;

    Some(ImmediateOrderStatusSyncContext {
        admin_url,
        api_key,
        terminal_id,
    })
}

/// Renderer event carrying the server's `platform_ack` for this till's own
/// accept: what the order's platform (efood, …) was told, including a
/// preparation time it took shorter than the one chosen. The renderer tells
/// the cashier (founder decision, 01/10/2026). Only the PATCH right after an
/// accept carries it; a sync-queue replay, the server's retry cron and webhook
/// auto-accepts only log.
const ORDER_PLATFORM_ACK_EVENT: &str = "order_platform_ack";

/// The till's own accept, whose server answer goes back to the renderer.
struct AcceptAnswerListener {
    /// The order id the renderer accepted with, echoed so it can match.
    order_id: String,
}

/// The renderer event for a PATCH answer that relayed the change to a
/// platform; None when the answer carries no `platform_ack` object (released
/// servers, orders from no platform). The app shows only what the server
/// says; it holds no rule about any platform's limits.
fn platform_ack_event_payload(order_id: &str, answer: &Value) -> Option<Value> {
    let platform_ack = answer
        .get("platform_ack")
        .filter(|value| value.is_object())?;
    Some(serde_json::json!({
        "orderId": order_id,
        "platformAck": platform_ack,
    }))
}

fn spawn_immediate_order_status_patch(db: &db::DbState, body: Value) {
    spawn_immediate_order_status_patches(db, vec![body], None);
}

/// The PATCH right after an accept: as `spawn_immediate_order_status_patch`,
/// and the server's answer about the order's platform goes to the renderer.
fn spawn_immediate_order_accept_patch(
    db: &db::DbState,
    body: Value,
    listener: AcceptAnswerListener,
) {
    spawn_immediate_order_status_patches(db, vec![body], Some(listener));
}

#[derive(Debug, PartialEq, Eq)]
enum BoxDecisionConfirmation {
    NotBox,
    PendingLocal,
    AlreadyApplied,
}

fn prepare_box_decision_request(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
    status: &str,
    estimate: Option<i64>,
    reason: Option<&str>,
) -> Result<Option<Value>, String> {
    let (order_id, remote_id) = resolve_order_id_with_remote(conn, order_id_raw)?;
    if !is_box_order(conn, &order_id)? {
        return Ok(None);
    }
    let mutation = if status == "confirmed" {
        BoxOrderMutation::Accept(estimate)
    } else {
        BoxOrderMutation::Reject(reason)
    };
    ensure_box_order_mutation_allowed(conn, &order_id, status, mutation)?;
    if status == "cancelled" {
        // The provider must not see a decline the till's money ledger refuses.
        ensure_no_money_taken_before_cancel(conn, &order_id)?;
    }
    let remote_id = remote_id
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or("BOX decision requires a known remote order; refresh before deciding")?;
    Ok(Some(if status == "confirmed" {
        serde_json::json!({ "id": remote_id, "status": status, "estimated_time": estimate })
    } else {
        serde_json::json!({ "id": remote_id, "status": status, "cancellation_reason": reason })
    }))
}

/// How long the till waits for the server's answer to a BOX accept or
/// decline. The server may spend up to 8 s on BOX itself before it records
/// and broadcasts the decision, so an 8 s wait gave up on decisions that went
/// through. The Android POS waits 30 s as well.
const BOX_DECISION_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

async fn request_box_decision_confirmation(
    context: &ImmediateOrderStatusSyncContext,
    body: &Value,
) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(BOX_DECISION_REQUEST_TIMEOUT)
        .build()
        .map_err(|_| "BOX decision requires an online terminal; refresh or retry".to_string())?;
    let url = format!(
        "{}/api/pos/orders",
        crate::api::normalize_admin_url(&context.admin_url)
    );
    let response = client
        .patch(&url)
        .header("x-pos-api-key", &context.api_key)
        .header("x-terminal-id", &context.terminal_id)
        .header("Content-Type", "application/json")
        .json(body)
        .send()
        .await
        .map_err(|_| {
            "BOX decision is not confirmed; check connection and retry if still pending".to_string()
        })?;
    let status = response.status();
    let payload: Value = response
        .json()
        .await
        .map_err(|_| "BOX decision response is unknown; refresh before retrying".to_string())?;
    if !status.is_success() {
        // Only the server's own typed code says what a refusal means. An
        // untyped failure (404, 403, 5xx) carries no BOX code, so the
        // renderer never reads it as a closed or manual-check BOX decision.
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("HTTP_ERROR");
        return Err(format!(
            "BOX decision refused (HTTP {}, {code}); refresh the order",
            status.as_u16()
        ));
    }
    let order = payload
        .get("data")
        .or_else(|| payload.get("order"))
        .unwrap_or(&Value::Null);
    let marker = order.get("box_decision").unwrap_or(&Value::Null);
    let expected_action = if body.get("status").and_then(Value::as_str) == Some("confirmed") {
        "accepted"
    } else {
        "rejected"
    };
    if status.as_u16() != 200
        || payload.get("success").and_then(Value::as_bool) != Some(true)
        || order.get("id") != body.get("id")
        || order.get("status") != body.get("status")
        || marker.get("state").and_then(Value::as_str) != Some("confirmed")
        || marker.get("provider_confirmed").and_then(Value::as_bool) != Some(true)
        || marker.get("action").and_then(Value::as_str) != Some(expected_action)
    {
        return Err(
            "BOX decision is not confirmed; keep the order pending and refresh or retry".into(),
        );
    }
    Ok(())
}

async fn confirm_box_decision_with_context(
    db: &db::DbState,
    order_id_raw: &str,
    body: &Value,
    context: &ImmediateOrderStatusSyncContext,
) -> Result<BoxDecisionConfirmation, String> {
    request_box_decision_confirmation(context, body).await?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    recheck_confirmed_box_decision(&conn, order_id_raw, body)
}

fn recheck_confirmed_box_decision(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
    body: &Value,
) -> Result<BoxDecisionConfirmation, String> {
    let (order_id, remote_id) = resolve_order_id_with_remote(conn, order_id_raw)?;
    if !is_box_order(conn, &order_id)?
        || remote_id.as_deref() != body.get("id").and_then(Value::as_str)
    {
        return Err("BOX order identity changed; refresh before deciding".into());
    }
    let next = body.get("status").and_then(Value::as_str).unwrap_or("");
    let reason = body.get("cancellation_reason").and_then(Value::as_str);
    let current = load_canonical_order_status(&conn, &order_id)?;
    if current == next {
        if next == "cancelled" {
            let stored: Option<String> = conn
                .query_row(
                    "SELECT cancellation_reason FROM orders WHERE id = ?1",
                    rusqlite::params![order_id],
                    |row| row.get(0),
                )
                .map_err(|e| format!("load BOX decision reason: {e}"))?;
            if stored.as_deref() != reason {
                return Err("BOX order decision changed; refresh before deciding".into());
            }
        }
        return Ok(BoxDecisionConfirmation::AlreadyApplied);
    }
    let mutation = if next == "confirmed" {
        BoxOrderMutation::Accept(body.get("estimated_time").and_then(Value::as_i64))
    } else {
        BoxOrderMutation::Reject(reason)
    };
    ensure_box_order_mutation_allowed(&conn, &order_id, next, mutation)?;
    Ok(BoxDecisionConfirmation::PendingLocal)
}

async fn confirm_box_decision_before_mutation(
    db: &db::DbState,
    order_id_raw: &str,
    status: &str,
    estimate: Option<i64>,
    reason: Option<&str>,
) -> Result<(BoxDecisionConfirmation, Option<Value>), String> {
    let request = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        prepare_box_decision_request(&conn, order_id_raw, status, estimate, reason)?
    };
    let Some(body) = request else {
        return Ok((BoxDecisionConfirmation::NotBox, None));
    };
    let context = resolve_immediate_order_status_sync_context(db)
        .ok_or("BOX decision requires an online authenticated terminal; refresh or retry")?;
    let confirmation = confirm_box_decision_with_context(db, order_id_raw, &body, &context).await?;
    Ok((confirmation, Some(body)))
}

fn room_charge_approval_acknowledged(answer: &Value, remote_id: &str) -> bool {
    let order = answer
        .get("data")
        .or_else(|| answer.get("order"))
        .unwrap_or(&Value::Null);
    answer.get("success").and_then(Value::as_bool) == Some(true)
        && order.get("id").and_then(Value::as_str) == Some(remote_id)
        && matches!(
            order.get("status").and_then(Value::as_str),
            Some("confirmed" | "preparing" | "ready" | "completed")
        )
        && order.get("payment_method").and_then(Value::as_str) == Some("room_charge")
        && matches!(
            order.get("payment_status").and_then(Value::as_str),
            Some("paid" | "completed")
        )
}

#[derive(Debug, PartialEq)]
struct RoomChargeApprovalSnapshot {
    local_id: String,
    remote_id: String,
    total_cents: i64,
    items: Value,
    discount_cents: i64,
    tip_cents: i64,
    order_type: String,
}

struct RoomChargeApprovalConfirmation {
    snapshot: RoomChargeApprovalSnapshot,
    status: String,
}

fn kiosk_metadata_requests_room_charge(raw: &str) -> bool {
    let metadata: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    metadata
        .pointer("/kiosk/paymentMethod")
        .or_else(|| metadata.pointer("/kiosk/payment_method"))
        .and_then(Value::as_str)
        .is_some_and(|method| method.trim().eq_ignore_ascii_case("room_charge"))
}

fn order_requests_room_charge(conn: &rusqlite::Connection, local_id: &str) -> Result<bool, String> {
    // v55 removed orders.payment_method: pending kiosk intent is metadata,
    // while actual settlement is derived from the ledger/folio marker.
    let metadata: String = conn
        .query_row(
            "SELECT COALESCE(ghost_metadata, '') FROM orders WHERE id = ?1",
            rusqlite::params![local_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("read room approval intent: {e}"))?;
    Ok(kiosk_metadata_requests_room_charge(&metadata))
}

/// Read under the SQLite mutex both before HTTP and immediately before writing
/// its acknowledgement. Unsynced edits cannot be charged from the server's old copy.
fn capture_room_charge_approval_snapshot(
    conn: &rusqlite::Connection,
    local_id: &str,
) -> Result<RoomChargeApprovalSnapshot, String> {
    let (
        remote_id,
        metadata,
        sync_status,
        total,
        total_cents,
        items,
        discount_cents,
        tip_cents,
        order_type,
        payment_status,
    ): (
        String,
        String,
        String,
        f64,
        Option<i64>,
        String,
        i64,
        i64,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT COALESCE(supabase_id, ''), COALESCE(ghost_metadata, ''), sync_status,
                total_amount, total_amount_cents, items,
                COALESCE(discount_amount_cents, 0), COALESCE(tip_amount_cents, 0),
                COALESCE(order_type, ''), COALESCE(payment_status, 'pending')
                FROM orders WHERE id = ?1",
            rusqlite::params![local_id],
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
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .map_err(|e| format!("ROOM_CHARGE_UNAVAILABLE: read approval snapshot: {e}"))?;
    let queued: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM parity_sync_queue
                       WHERE table_name = 'orders' AND record_id = ?1
                         AND COALESCE(module_type, '') <> 'repairs'
                         AND status IN ('pending', 'processing', 'failed', 'conflict'))
             OR EXISTS(SELECT 1 FROM sync_queue WHERE entity_type = 'order' AND entity_id = ?1
                       AND status IN ('pending', 'in_progress', 'queued_remote', 'deferred', 'failed'))",
        rusqlite::params![local_id], |row| row.get(0),
    ).map_err(|e| format!("ROOM_CHARGE_UNAVAILABLE: verify local changes: {e}"))?;
    if !kiosk_metadata_requests_room_charge(&metadata)
        || sync_status != "synced"
        || queued
        || matches!(payment_status.as_str(), "refunded" | "partially_refunded")
    {
        return Err(
            "ROOM_CHARGE_UNAVAILABLE: synchronize local changes and refresh before approval".into(),
        );
    }
    let remote_id = remote_id.trim().to_string();
    if uuid::Uuid::parse_str(&remote_id).is_err() || !total.is_finite() || total < 0.0 {
        return Err("ROOM_CHARGE_UNAVAILABLE: refresh the order before approval".into());
    }
    let total_cents = total_cents.unwrap_or_else(|| Cents::round_half_up(total).as_i64());
    if total_cents < 0 || total_cents != Cents::round_half_up(total).as_i64() {
        return Err("ROOM_CHARGE_UNAVAILABLE: refresh the order total before approval".into());
    }
    let items = serde_json::from_str::<Value>(&items)
        .map_err(|_| "ROOM_CHARGE_UNAVAILABLE: refresh the order items before approval")?;
    if !items.is_array() {
        return Err("ROOM_CHARGE_UNAVAILABLE: refresh the order items before approval".into());
    }
    Ok(RoomChargeApprovalSnapshot {
        local_id: local_id.to_string(),
        remote_id,
        total_cents,
        items,
        discount_cents,
        tip_cents,
        order_type,
    })
}

fn acknowledged_room_charge_status(
    answer: &Value,
    snapshot: &RoomChargeApprovalSnapshot,
) -> Result<String, String> {
    let order = answer
        .get("data")
        .or_else(|| answer.get("order"))
        .unwrap_or(&Value::Null);
    let total = order.get("total_amount").and_then(|value| {
        value.as_f64().or_else(|| {
            value
                .as_str()
                .and_then(|raw| raw.trim().parse::<f64>().ok())
        })
    });
    if !room_charge_approval_acknowledged(answer, &snapshot.remote_id)
        || !total.is_some_and(|amount| {
            amount.is_finite()
                && amount >= 0.0
                && Cents::round_half_up(amount).as_i64() == snapshot.total_cents
        })
    {
        return Err("ROOM_CHARGE_UNAVAILABLE: the room bill or total was not confirmed; refresh before approval".into());
    }
    Ok(order
        .get("status")
        .and_then(Value::as_str)
        .unwrap()
        .to_string())
}

fn recheck_room_charge_approval(
    conn: &rusqlite::Connection,
    local_id: &str,
    confirmation: &RoomChargeApprovalConfirmation,
) -> Result<String, String> {
    let current = capture_room_charge_approval_snapshot(conn, local_id)?;
    if current != confirmation.snapshot {
        return Err(
            "ROOM_CHARGE_UNAVAILABLE: the order changed during approval; refresh before continuing"
                .into(),
        );
    }
    let current_status = load_canonical_order_status(conn, local_id)?;
    if !matches!(
        current_status.as_str(),
        "pending"
            | "confirmed"
            | "preparing"
            | "ready"
            | "out_for_delivery"
            | "delivered"
            | "completed"
    ) {
        return Err("ROOM_CHARGE_UNAVAILABLE: the order status changed during approval; refresh before continuing".into());
    }
    if can_transition_locally(&current_status, &confirmation.status) {
        return Ok(confirmation.status.clone());
    }
    if can_transition_locally(&confirmation.status, &current_status) {
        // Realtime backflow may have advanced the same paid order while HTTP waited.
        return Ok(current_status);
    }
    Err("ROOM_CHARGE_UNAVAILABLE: conflicting order status; refresh before continuing".into())
}

/// A room folio lives on the server. An offline status change cannot accept its charge.
/// Keep the local order pending until approval and billing are acknowledged together.
async fn confirm_room_charge_before_approval(
    db: &db::DbState,
    order_id_raw: &str,
    estimate: Option<i64>,
) -> Result<Option<RoomChargeApprovalConfirmation>, String> {
    let snapshot = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let (local_id, _) = resolve_order_id_with_remote(&conn, order_id_raw)?;
        if !order_requests_room_charge(&conn, &local_id)? {
            return Ok(None);
        }
        // Validate the transition before the remote request; no local write occurs here.
        ensure_order_status_transition_with_room_confirmation(&conn, &local_id, "confirmed", true)?;
        capture_room_charge_approval_snapshot(&conn, &local_id)?
    };
    let context = resolve_immediate_order_status_sync_context(db)
        .ok_or("ROOM_CHARGE_UNAVAILABLE: an online authenticated terminal is required")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|_| "ROOM_CHARGE_UNAVAILABLE: could not verify the room bill")?;
    let response = client
        .patch(format!(
            "{}/api/pos/orders",
            crate::api::normalize_admin_url(&context.admin_url)
        ))
        .header("x-pos-api-key", &context.api_key)
        .header("x-terminal-id", &context.terminal_id)
        .json(&build_order_status_patch_body(
            &snapshot.remote_id,
            "confirmed",
            estimate,
            None,
            None,
        ))
        .send()
        .await
        .map_err(|_| "ROOM_CHARGE_UNAVAILABLE: approval is unconfirmed; reconnect and retry")?;
    let status = response.status();
    let answer: Value = response
        .json()
        .await
        .map_err(|_| "ROOM_CHARGE_UNAVAILABLE: approval is unconfirmed; refresh and retry")?;
    if !status.is_success() {
        return Err("ROOM_CHARGE_UNAVAILABLE: the room bill was not confirmed; refresh or choose another payment method".into());
    }
    let status = acknowledged_room_charge_status(&answer, &snapshot)?;
    Ok(Some(RoomChargeApprovalConfirmation { snapshot, status }))
}

pub(crate) fn should_print_box_acceptance_backflow(
    conn: &rusqlite::Connection,
    order_id: &str,
    previous_status: Option<&str>,
    remote_order: &Value,
) -> bool {
    if previous_status != Some("pending")
        || remote_order.get("status").and_then(Value::as_str) != Some("confirmed")
        || !is_box_order(conn, order_id).unwrap_or(false)
    {
        return false;
    }
    // Only the authenticated server snapshot's durable own-ACK proof admits
    // this delayed acceptance print. A pending intent or renderer hint cannot.
    box_has_confirmed_acceptance_proof(remote_order.get("ghost_metadata").unwrap_or(&Value::Null))
}

fn box_has_confirmed_acceptance_proof(raw_metadata: &Value) -> bool {
    let parsed_metadata = raw_metadata
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let metadata = parsed_metadata.as_ref().unwrap_or(raw_metadata);
    let intent = metadata.get("_the_small_box_decision");
    intent.is_some_and(|value| {
        value.get("version").and_then(Value::as_i64) == Some(1)
            && value.get("state").and_then(Value::as_str) == Some("confirmed")
            && value.get("action").and_then(Value::as_str) == Some("accepted")
    })
}

pub(crate) fn skip_unconfirmed_box_arrival_print(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> bool {
    if !is_box_order(conn, order_id).unwrap_or(false) {
        return false;
    }
    let row: Result<(String, String), _> = conn.query_row(
        "SELECT COALESCE(status, ''), COALESCE(ghost_metadata, '') FROM orders WHERE id = ?1",
        rusqlite::params![order_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    );
    let Ok((status, metadata)) = row else {
        return true;
    };
    !matches!(
        status.as_str(),
        "confirmed" | "preparing" | "ready" | "delivered" | "completed"
    ) || !box_has_confirmed_acceptance_proof(&Value::String(metadata))
}

pub(crate) fn enqueue_after_approve_platform_prints(
    db: &db::DbState,
    order_id: &str,
    invalidator: &dyn crate::print::PrintQueueInvalidator,
) {
    let (order_type, is_ghost, plugin, external_order_id, ghost_metadata): (
        String,
        i64,
        String,
        String,
        String,
    ) = {
        let Ok(conn) = db.conn.lock() else {
            return;
        };
        conn.query_row(
            "SELECT COALESCE(order_type, ''), COALESCE(is_ghost, 0), COALESCE(plugin, ''), COALESCE(external_plugin_order_id, ''), COALESCE(ghost_metadata, '') FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).unwrap_or_default()
    };
    let has_food_delivery_metadata = serde_json::from_str::<Value>(&ghost_metadata)
        .ok()
        .and_then(|value| value.get("food_delivery").cloned())
        .is_some();
    let is_platform_order = crate::print::is_food_delivery_plugin(&plugin)
        || !external_order_id.trim().is_empty()
        || has_food_delivery_metadata;
    if is_ghost == 0
        && is_platform_order
        && crate::print::is_print_action_enabled(db, "after_approve")
    {
        for entity_type in crate::print::auto_print_entity_types_for_order_type(&order_type) {
            // A confirmed backflow may win the HTTP await and print before
            // AlreadyApplied returns. Keep BOX automatic acceptance one-time
            // even if that existing job finished during the race.
            let already_printed = db.conn.lock().ok().is_some_and(|conn| {
                is_box_order(&conn, order_id).unwrap_or(false) && conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM print_jobs WHERE entity_type = ?1 AND entity_id = ?2 AND status IN ('pending', 'printing', 'printed', 'dispatched'))",
                    rusqlite::params![entity_type, order_id], |row| row.get::<_, bool>(0),
                ).unwrap_or(false)
            });
            if already_printed {
                continue;
            }
            if let Err(error) =
                crate::print::enqueue_print_job(db, entity_type, order_id, None, invalidator)
            {
                tracing::warn!(order_id = %order_id, entity_type = %entity_type, error = %error, "Failed to enqueue after-approve print job");
            }
        }
    }
}

/// Send several status PATCHes from ONE spawned task, strictly in order. Two
/// independent spawns give no wire ordering — a later status ("delivered")
/// could overtake an earlier one ("ready"), leaving the server on the stale
/// status and syncing the order back into the active grid. A failed PATCH
/// aborts the remainder of the sequence: the sync queue holds the same
/// statuses in order and replays them as the fallback.
fn spawn_immediate_order_status_patches(
    db: &db::DbState,
    bodies: Vec<Value>,
    accept_listener: Option<AcceptAnswerListener>,
) {
    // Every caller queues its ordinary status before coming here. On
    // 11/11/2026 an immediate PATCH overtook that order's queued edit and
    // changed its canonical version, permanently refusing the edit.
    let bodies = match db.conn.lock() {
        Ok(conn) => immediate_order_status_bodies(&conn, bodies),
        Err(error) => {
            tracing::warn!(%error,"Status dependency lock failed; queued replay remains");
            return;
        }
    };
    if bodies.is_empty() {
        return;
    }
    let Some(context) = resolve_immediate_order_status_sync_context(db) else {
        tracing::debug!(
            "Skipping immediate order status sync because terminal credentials are unavailable"
        );
        return;
    };

    tauri::async_runtime::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "Immediate order status sync could not build HTTP client"
                );
                return;
            }
        };
        let url = format!(
            "{}/api/pos/orders",
            crate::api::normalize_admin_url(&context.admin_url)
        );

        for body in bodies {
            let status = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let order_id = body
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();

            let response = client
                .patch(&url)
                .header("x-pos-api-key", context.api_key.clone())
                .header("x-terminal-id", context.terminal_id.clone())
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await;

            match response {
                Ok(response) if response.status().is_success() => {
                    tracing::info!(
                        order_id = %order_id,
                        status = %status,
                        "Immediate order status sync succeeded"
                    );
                    if let Some(listener) = accept_listener.as_ref() {
                        match response.json::<Value>().await {
                            Ok(answer) => {
                                if let Some(payload) =
                                    platform_ack_event_payload(&listener.order_id, &answer)
                                {
                                    let _ =
                                        crate::main_thread::emit(ORDER_PLATFORM_ACK_EVENT, payload);
                                }
                            }
                            Err(error) => {
                                tracing::debug!(
                                    order_id = %order_id,
                                    error = %error,
                                    "Accept answer could not be read; no platform notice"
                                );
                            }
                        }
                    }
                }
                Ok(response) => {
                    let http_status = response.status().as_u16();
                    let body = response.text().await.unwrap_or_default();
                    tracing::warn!(
                        order_id = %order_id,
                        status = %status,
                        http_status,
                        response = %body.chars().take(500).collect::<String>(),
                        "Immediate order status sync failed; queued retry remains pending"
                    );
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        order_id = %order_id,
                        status = %status,
                        error = %error,
                        "Immediate order status sync failed; queued retry remains pending"
                    );
                    return;
                }
            }
        }
    });
}

fn order_status_patch_can_go_immediately(
    conn: &rusqlite::Connection,
    body: &Value,
) -> Result<bool, String> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .ok_or("Status PATCH is missing its order id")?;
    crate::sync_queue::order_status_waits_for_queued_edit(conn, id).map(|waiting| !waiting)
}

fn immediate_order_status_bodies(conn: &rusqlite::Connection, bodies: Vec<Value>) -> Vec<Value> {
    let mut sendable = Vec::new();
    for body in bodies {
        match order_status_patch_can_go_immediately(conn, &body) {
            Ok(true) => sendable.push(body),
            Ok(false) => tracing::debug!("Status stays queued behind the order's edit"),
            Err(error) => {
                tracing::warn!(%error,"Status dependency check failed; queued replay remains")
            }
        }
    }
    sendable
}

fn merge_order_update_items_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> serde_json::Value {
    match (arg0, arg1) {
        // Common invoke shape from typed bridge: (orderId, items[])
        (Some(serde_json::Value::String(order_id)), Some(serde_json::Value::Array(items))) => {
            serde_json::json!({
                "orderId": order_id,
                "items": items
            })
        }
        // Alternate invoke shape: (orderId, { items, orderNotes? })
        (Some(serde_json::Value::String(order_id)), Some(serde_json::Value::Object(mut extra))) => {
            extra.insert("orderId".to_string(), serde_json::Value::String(order_id));
            serde_json::Value::Object(extra)
        }
        // If arg0 is object and arg1 is array, treat arg1 as items override
        (Some(serde_json::Value::Object(mut base)), Some(serde_json::Value::Array(items))) => {
            base.insert("items".to_string(), serde_json::Value::Array(items));
            serde_json::Value::Object(base)
        }
        // Generic object/object merge
        (Some(serde_json::Value::Object(mut base)), Some(serde_json::Value::Object(extra))) => {
            for (k, v) in extra {
                base.insert(k, v);
            }
            serde_json::Value::Object(base)
        }
        (Some(v), None) => v,
        (None, Some(v)) => v,
        _ => serde_json::json!({}),
    }
}

fn parse_order_update_items_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<OrderUpdateItemsPayload, String> {
    let payload = merge_order_update_items_payload(arg0, arg1);
    if let Some(items) = payload.get("items") {
        if !items.is_array() {
            return Err("items must be an array".into());
        }
    }
    let raw: OrderUpdateItemsRawPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid order update payload: {e}"))?;
    let order_id = raw.order_id.trim().to_string();
    if order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    let order_notes = raw
        .order_notes
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    Ok(OrderUpdateItemsPayload {
        order_id,
        items: raw.items,
        order_updates: raw.order_updates,
        financials: validate_edit_settlement_financials(raw.financials)?,
        order_notes,
        expected_version: raw.expected_version,
        table_session_id: raw.table_session_id,
        client_event_id: raw.client_event_id,
    })
}

fn validate_edit_settlement_financials(
    financials: Option<EditSettlementFinancialsPayload>,
) -> Result<Option<EditSettlementFinancialsPayload>, String> {
    let Some(financials) = financials else {
        return Ok(None);
    };

    for (_field, value) in [
        ("financials.totalAmount", financials.total_amount),
        ("financials.subtotal", financials.subtotal),
        ("financials.discountAmount", financials.discount_amount),
        (
            "financials.discountPercentage",
            financials.discount_percentage,
        ),
        ("financials.taxAmount", financials.tax_amount),
        ("financials.deliveryFee", financials.delivery_fee),
        ("financials.tipAmount", financials.tip_amount),
    ] {
        if let Some(value) = value {
            if !value.is_finite() || value < 0.0 {
                return Err("EDIT_INVALID_REQUEST".into());
            }
        }
    }

    Ok(Some(financials))
}

fn parse_order_edit_settlement_payload_value(
    payload: serde_json::Value,
) -> Result<OrderEditSettlementPayload, String> {
    if let Some(items) = payload.get("items") {
        if !items.is_array() {
            return Err("EDIT_INVALID_REQUEST".into());
        }
    }
    let raw: OrderEditSettlementRawPayload =
        serde_json::from_value(payload).map_err(|_| "EDIT_INVALID_REQUEST".to_string())?;
    let order_id = raw.order_id.trim().to_string();
    if order_id.is_empty() {
        return Err("EDIT_INVALID_REQUEST".into());
    }
    let order_notes = raw
        .order_notes
        .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|value| !value.is_empty());
    Ok(OrderEditSettlementPayload {
        order_id,
        items: raw.items,
        order_notes,
        order_updates: raw.order_updates,
        financials: validate_edit_settlement_financials(raw.financials)?,
        client_event_id: raw.client_event_id,
        expected_version: raw.expected_version,
        expected_local_version: raw.expected_local_version,
    })
}

fn parse_order_edit_settlement_preview_payload(
    arg0: Option<serde_json::Value>,
) -> Result<OrderEditSettlementPayload, String> {
    parse_order_edit_settlement_payload_value(arg0.unwrap_or_else(|| serde_json::json!({})))
}

fn parse_order_edit_settlement_apply_payload(
    arg0: Option<serde_json::Value>,
) -> Result<(OrderEditSettlementPayload, EditSettlementActionPayload), String> {
    let payload = arg0.unwrap_or_else(|| serde_json::json!({}));
    let raw: OrderEditSettlementApplyRawPayload =
        serde_json::from_value(payload.clone()).map_err(|_| "EDIT_INVALID_REQUEST".to_string())?;
    let parsed = parse_order_edit_settlement_payload_value(payload)?;
    Ok((parsed, raw.action))
}

fn parse_order_delete_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
) -> Result<OrderDeletePayload, String> {
    let order_id = payload_arg0_as_string(
        arg0,
        &["orderId", "order_id", "id", "supabaseId", "supabase_id"],
    )
    .or(arg1)
    .ok_or("Missing orderId")?;
    let mut payload: OrderDeletePayload = serde_json::from_value(serde_json::json!({
        "orderId": order_id
    }))
    .map_err(|e| format!("Invalid order delete payload: {e}"))?;
    payload.order_id = payload.order_id.trim().to_string();
    if payload.order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    Ok(payload)
}

fn parse_order_update_financials_payload(
    arg0: Option<serde_json::Value>,
) -> Result<OrderUpdateFinancialsPayload, String> {
    let payload = arg0.unwrap_or_else(|| serde_json::json!({}));
    let mut parsed: OrderUpdateFinancialsPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid order financials payload: {e}"))?;
    parsed.order_id = parsed.order_id.trim().to_string();
    if parsed.order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    if !parsed.total_amount.is_finite() || parsed.total_amount < 0.0 {
        return Err("totalAmount must be a non-negative number".into());
    }
    Ok(parsed)
}

fn normalize_optional_text(value: Option<String>) -> Option<String> {
    value
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
}

fn compute_order_items_total(items: &[serde_json::Value]) -> f64 {
    items
        .iter()
        .map(|item| {
            let qty = value_f64(item, &["quantity"]).unwrap_or(1.0);
            if let Some(tp) = value_f64(item, &["total_price", "totalPrice"]) {
                tp
            } else {
                value_f64(item, &["unit_price", "unitPrice", "price"]).unwrap_or(0.0) * qty
            }
        })
        .sum::<f64>()
}

fn item_text_value<'a>(item: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| item.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn meaningful_customizations(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(entries) => !entries.is_empty(),
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            !trimmed.is_empty() && !matches!(trimmed, "null" | "[]" | "{}")
        }
        _ => true,
    }
}

fn item_omits_customizations(item: &serde_json::Value) -> bool {
    match item.get("customizations") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(text)) => text.trim().is_empty(),
        Some(_) => false,
    }
}

fn order_item_line_identity(item: &serde_json::Value) -> Vec<String> {
    let mut identities: Vec<String> = [
        "order_item_id",
        "orderItemId",
        "source_order_item_id",
        "sourceOrderItemId",
        "original_order_item_id",
        "originalOrderItemId",
    ]
    .iter()
    .filter_map(|key| item_text_value(item, &[*key]))
    .map(|value| value.to_ascii_lowercase())
    .collect();

    if let Some(item_id) = item_text_value(item, &["id"]) {
        let id_is_menu_item_id = item_text_value(item, &["menu_item_id", "menuItemId"])
            .map(|menu_item_id| menu_item_id.eq_ignore_ascii_case(item_id))
            .unwrap_or(false);
        if !id_is_menu_item_id {
            identities.push(item_id.to_ascii_lowercase());
        }
    }

    identities
}

fn order_item_identity_matches(existing: &serde_json::Value, incoming: &serde_json::Value) -> bool {
    let incoming_ids = order_item_line_identity(incoming);
    if incoming_ids.is_empty() {
        return false;
    }

    let existing_ids = order_item_line_identity(existing);
    existing_ids.iter().any(|existing_id| {
        incoming_ids
            .iter()
            .any(|incoming_id| incoming_id == existing_id)
    })
}

fn close_money_values(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => (left - right).abs() < 0.0001,
        _ => false,
    }
}

fn order_item_match_score(existing: &serde_json::Value, incoming: &serde_json::Value) -> i32 {
    if order_item_identity_matches(existing, incoming) {
        return 100;
    }

    let mut score = 0;
    let existing_menu_item_id = item_text_value(existing, &["menu_item_id", "menuItemId"]);
    let incoming_menu_item_id = item_text_value(incoming, &["menu_item_id", "menuItemId"]);
    if existing_menu_item_id.is_some()
        && incoming_menu_item_id.is_some()
        && existing_menu_item_id == incoming_menu_item_id
    {
        score += 20;
    }

    let existing_name = item_text_value(existing, &["menu_item_name", "menuItemName", "name"])
        .map(str::to_ascii_lowercase);
    let incoming_name = item_text_value(incoming, &["menu_item_name", "menuItemName", "name"])
        .map(str::to_ascii_lowercase);
    if existing_name.is_some() && incoming_name.is_some() && existing_name == incoming_name {
        score += 8;
    }

    if close_money_values(
        value_f64(existing, &["unit_price", "unitPrice", "price"]),
        value_f64(incoming, &["unit_price", "unitPrice", "price"]),
    ) {
        score += 4;
    }
    if close_money_values(
        value_f64(existing, &["quantity"]),
        value_f64(incoming, &["quantity"]),
    ) {
        score += 2;
    }
    if close_money_values(
        value_f64(existing, &["total_price", "totalPrice"]),
        value_f64(incoming, &["total_price", "totalPrice"]),
    ) {
        score += 2;
    }

    score
}

fn merge_existing_order_item_customizations(
    conn: &rusqlite::Connection,
    order_id: &str,
    incoming_items: &[serde_json::Value],
) -> Result<Vec<serde_json::Value>, String> {
    let current_items_json: String = conn
        .query_row(
            "SELECT COALESCE(items, '[]') FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let current_items: Vec<serde_json::Value> =
        serde_json::from_str(&current_items_json).unwrap_or_default();

    merge_order_item_customizations(&current_items, incoming_items)
}

/// A cart built before the till learned its lines' canonical UUIDs names each
/// line by its former cart id. The mirror keeps that id as `client_line_id`
/// (Tomikro 25–26/10/2026); the line is then edited under its UUID, never
/// sent to the server as a new line.
fn adopt_client_line_identities(current_items: &[Value], incoming_items: &[Value]) -> Vec<Value> {
    let mut claimed = HashSet::new();
    incoming_items
        .iter()
        .map(|incoming| {
            if crate::edit_settlement_recovery::canonical_line_id(incoming).is_some() {
                return incoming.clone();
            }
            let identities = order_item_line_identity(incoming);
            let found = current_items
                .iter()
                .find(|existing| {
                    existing
                        .get("client_line_id")
                        .and_then(Value::as_str)
                        .is_some_and(|former| {
                            identities
                                .iter()
                                .any(|identity| identity.eq_ignore_ascii_case(former.trim()))
                        })
                })
                .and_then(crate::edit_settlement_recovery::canonical_line_id);
            match found {
                Some(id) if claimed.insert(id.clone()) => {
                    let mut next = incoming.clone();
                    next["source_order_item_id"] = Value::String(id);
                    next
                }
                _ => incoming.clone(),
            }
        })
        .collect()
}

fn merge_order_item_customizations(
    current_items: &[Value],
    incoming_items: &[Value],
) -> Result<Vec<Value>, String> {
    let mut used_existing = vec![false; current_items.len()];
    let mut merged = Vec::with_capacity(incoming_items.len());
    let incoming_items = adopt_client_line_identities(current_items, incoming_items);

    for incoming in &incoming_items {
        if !item_omits_customizations(incoming) {
            merged.push(incoming.clone());
            continue;
        }

        let incoming_has_line_identity = !order_item_line_identity(incoming).is_empty();
        let mut best_match: Option<(usize, i32)> = None;
        for (index, existing) in current_items.iter().enumerate() {
            if used_existing[index] {
                continue;
            }
            let Some(existing_customizations) = existing.get("customizations") else {
                continue;
            };
            if !meaningful_customizations(existing_customizations) {
                continue;
            }

            let score = order_item_match_score(existing, incoming);
            if (score == 100 || (!incoming_has_line_identity && score >= 34))
                && best_match.map_or(true, |(_, best_score)| score > best_score)
            {
                best_match = Some((index, score));
            }
        }

        let mut next_item = incoming.clone();
        if let Some((index, _)) = best_match {
            used_existing[index] = true;
            if let Some(existing_customizations) = current_items[index].get("customizations") {
                if let Some(object) = next_item.as_object_mut() {
                    object.insert(
                        "customizations".to_string(),
                        existing_customizations.clone(),
                    );
                }
            }
        }
        merged.push(next_item);
    }

    Ok(merged)
}

fn derive_next_order_totals(
    conn: &rusqlite::Connection,
    order_id: &str,
    next_items: &[serde_json::Value],
) -> Result<(f64, f64), String> {
    let (current_total, current_subtotal, current_items_json): (f64, f64, String) = conn
        .query_row(
            "SELECT
                COALESCE(total_amount, 0),
                COALESCE(subtotal, COALESCE(total_amount, 0)),
                COALESCE(items, '[]')
             FROM orders
             WHERE id = ?1",
            rusqlite::params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    let current_items: Vec<serde_json::Value> =
        serde_json::from_str(&current_items_json).unwrap_or_default();
    let current_items_total = compute_order_items_total(&current_items);
    let next_items_total = compute_order_items_total(next_items);

    let total_offset = current_total - current_items_total;
    let subtotal_offset = current_subtotal - current_items_total;

    Ok((
        (next_items_total + total_offset).max(0.0),
        (next_items_total + subtotal_offset).max(0.0),
    ))
}

fn resolve_edit_settlement_totals(
    conn: &rusqlite::Connection,
    order_id: &str,
    payload: &OrderEditSettlementPayload,
) -> Result<(f64, f64), String> {
    let (derived_total, derived_subtotal) =
        derive_next_order_totals(conn, order_id, &payload.items)?;
    let Some(financials) = payload.financials.as_ref() else {
        return Ok((derived_total, derived_subtotal));
    };

    Ok((
        financials.total_amount.unwrap_or(derived_total).max(0.0),
        financials.subtotal.unwrap_or(derived_subtotal).max(0.0),
    ))
}

fn edit_settlement_financial_sync_fields(
    financials: Option<&EditSettlementFinancialsPayload>,
    subtotal_amount: f64,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    fields.insert("subtotal".to_string(), serde_json::json!(subtotal_amount));
    fields.insert(
        "subtotal_cents".to_string(),
        serde_json::json!(Cents::round_half_even(subtotal_amount).as_i64()),
    );

    let Some(financials) = financials else {
        return fields;
    };

    if let Some(quote) = financials.quote.as_ref() {
        for key in [
            "manual_discount_mode",
            "manual_discount_value",
            "coupon_discount_amount",
            "coupon_id",
            "coupon_code",
            "service_fee",
        ] {
            if let Some(value) = quote.get(key) {
                fields.insert(key.into(), value.clone());
            }
        }
    }
    if let Some(value) = financials.discount_amount {
        fields.insert("discountAmount".to_string(), serde_json::json!(value));
        fields.insert(
            "discount_amount_cents".to_string(),
            serde_json::json!(Cents::round_half_even(value).as_i64()),
        );
    }
    if let Some(value) = financials.discount_percentage {
        fields.insert("discountPercentage".to_string(), serde_json::json!(value));
    }
    if let Some(value) = financials.tax_amount {
        fields.insert("taxAmount".to_string(), serde_json::json!(value));
        fields.insert(
            "tax_amount_cents".to_string(),
            serde_json::json!(Cents::round_half_even(value).as_i64()),
        );
    }
    if let Some(value) = financials.delivery_fee {
        fields.insert("deliveryFee".to_string(), serde_json::json!(value));
        fields.insert(
            "delivery_fee_cents".to_string(),
            serde_json::json!(Cents::round_half_even(value).as_i64()),
        );
    }
    if let Some(value) = financials.tip_amount {
        fields.insert("tipAmount".to_string(), serde_json::json!(value));
        fields.insert(
            "tip_amount_cents".to_string(),
            serde_json::json!(Cents::round_half_even(value).as_i64()),
        );
    }

    fields
}

/// After an edit rewrote an order's lines: the server's quoted VAT stays
/// (it is the canonical one); otherwise the till recomputes the VAT from the
/// new lines (07/10/2026), never keeping a renderer estimate.
fn refresh_edited_order_vat(
    conn: &rusqlite::Connection,
    order_id: &str,
    financials: Option<&EditSettlementFinancialsPayload>,
) {
    if let Some(quote) = financials.and_then(|f| f.quote.as_ref()) {
        let breakdown = quote
            .get("tax_breakdown")
            .or_else(|| quote.get("taxBreakdown"))
            .filter(|v| v.is_array())
            .map(serde_json::Value::to_string);
        if let Err(error) = conn.execute(
            "UPDATE orders SET tax_breakdown=?2 WHERE id=?1",
            rusqlite::params![order_id, breakdown],
        ) {
            tracing::warn!(order_id, %error, "Quoted order VAT breakdown not stored");
        }
        return;
    }
    let stored = conn
        .query_row(
            "SELECT COALESCE(tax_amount_cents, CAST(ROUND(COALESCE(tax_amount, 0) * 100) AS INTEGER))
             FROM orders WHERE id = ?1",
            [order_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0);
    refreshed_local_order_vat_cents(conn, order_id, stored);
}

fn apply_edit_settlement_financial_adjustments(
    conn: &rusqlite::Connection,
    order_id: &str,
    financials: Option<&EditSettlementFinancialsPayload>,
    now: &str,
) -> Result<(), String> {
    use rusqlite::types::Value;

    let Some(financials) = financials else {
        return Ok(());
    };

    let mut set_clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    fn add_money(
        column: &str,
        value: Option<f64>,
        set_clauses: &mut Vec<String>,
        params: &mut Vec<Value>,
    ) {
        if let Some(value) = value {
            set_clauses.push(format!("{column} = ?"));
            params.push(Value::Real(value));
            set_clauses.push(format!("{column}_cents = ?"));
            params.push(Value::Integer(Cents::round_half_even(value).as_i64()));
        }
    }

    add_money(
        "discount_amount",
        financials.discount_amount,
        &mut set_clauses,
        &mut params,
    );
    if let Some(value) = financials.discount_percentage {
        set_clauses.push("discount_percentage = ?".to_string());
        params.push(Value::Real(value));
    }
    add_money(
        "tax_amount",
        financials.tax_amount,
        &mut set_clauses,
        &mut params,
    );
    add_money(
        "delivery_fee",
        financials.delivery_fee,
        &mut set_clauses,
        &mut params,
    );
    add_money(
        "tip_amount",
        financials.tip_amount,
        &mut set_clauses,
        &mut params,
    );

    if set_clauses.is_empty() {
        return Ok(());
    }

    set_clauses.push("sync_status = 'pending'".to_string());
    set_clauses.push("updated_at = ?".to_string());
    params.push(Value::Text(now.to_string()));

    let sql = format!("UPDATE orders SET {} WHERE id = ?", set_clauses.join(", "));
    params.push(Value::Text(order_id.to_string()));
    conn.execute(&sql, rusqlite::params_from_iter(params.iter()))
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    Ok(())
}

fn update_order_items_in_connection(
    conn: &rusqlite::Connection,
    order_id: &str,
    items: &[serde_json::Value],
    order_notes: Option<&str>,
    total_amount: f64,
    subtotal_amount: f64,
    now: &str,
) -> Result<(), String> {
    let items_json =
        serde_json::to_string(items).map_err(|_| "EDIT_INVALID_REQUEST".to_string())?;
    // W4c dual-write: order edit total_amount + subtotal mirror onto cents.
    let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
    let subtotal_amount_cents = Cents::round_half_even(subtotal_amount).as_i64();
    if let Some(notes) = order_notes {
        conn.execute(
            "UPDATE orders
             SET items = ?1,
                 total_amount = ?2, total_amount_cents = ?3,
                 subtotal = ?4, subtotal_cents = ?5,
                 special_instructions = ?6,
                 sync_status = 'pending',
                 updated_at = ?7
             WHERE id = ?8",
            rusqlite::params![
                items_json,
                total_amount,
                total_amount_cents,
                subtotal_amount,
                subtotal_amount_cents,
                notes,
                now,
                order_id
            ],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    } else {
        conn.execute(
            "UPDATE orders
             SET items = ?1,
                 total_amount = ?2, total_amount_cents = ?3,
                 subtotal = ?4, subtotal_cents = ?5,
                 sync_status = 'pending',
                 updated_at = ?6
             WHERE id = ?7",
            rusqlite::params![
                items_json,
                total_amount,
                total_amount_cents,
                subtotal_amount,
                subtotal_amount_cents,
                now,
                order_id
            ],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    }

    Ok(())
}

// Only the suites read it since `capture_proven_payment_coverage` reads label
// coverage (Ω12).
#[cfg(test)]
fn load_net_paid_for_order(conn: &rusqlite::Connection, order_id: &str) -> Result<f64, String> {
    payments::load_net_paid_for_order(conn, order_id)
}

/// The settlement when the local ledger holds everything the order proved
/// (the pre-29/09 arithmetic the regression suites pin).
#[cfg(test)]
fn determine_edit_settlement_required_action(paid_total: f64, next_total: f64) -> &'static str {
    determine_edit_settlement_required_action_for_ledger(paid_total, paid_total, next_total)
}

/// The settlement an edit needs.
///
/// Unpaid/pending orders carry no settlement: a product edit just adjusts the
/// still-open balance, so it must never force an immediate collect/refund
/// prompt (the live "no-op edit opens Extra Payment for the full unpaid total"
/// defect). Only orders that already have money applied (paid / partially
/// paid) settle a delta against what was paid.
///
/// `effective_paid` is everything the order proved (the local ledger plus
/// money its status proved that the local rows do not hold, see
/// [`ProvenPaymentCoverage`]); a collection is measured against it, so a grown
/// paid order is asked only for the difference. `ledger_paid` is the money
/// the LOCAL rows hold; a refund is measured against it, because a refund
/// must name a local payment (review of the 29/09/2026 fixes: a shrunk paid
/// order whose rows were missing — offline, or the restore timed out —
/// demanded a refund of money no local row held, and could not be saved).
/// When only the missing proven money makes the order look overpaid, nothing
/// is due here: it stays `paid` and the server ledger settles it later.
fn determine_edit_settlement_required_action_for_ledger(
    effective_paid: f64,
    ledger_paid: f64,
    next_total: f64,
) -> &'static str {
    if effective_paid <= 0.01 {
        return "none";
    }
    if effective_paid + 0.01 < next_total {
        "collect"
    } else if ledger_paid > next_total + 0.01 {
        "refund"
    } else {
        "none"
    }
}

/// The refund an edit settlement requires: what the local rows hold beyond
/// the new total (never the proven-but-missing money, see
/// [`determine_edit_settlement_required_action_for_ledger`]).
fn edit_settlement_required_refund(ledger_paid: f64, next_total: f64) -> f64 {
    Cents::round_half_even((ledger_paid - next_total).max(0.0)).to_f64_dp2()
}

/// The settlement the edit itself causes, in exact cents (fix 7, 06/10/2026).
///
/// Only the difference this edit causes is collected or returned, exactly as
/// the server's settlement validates it (Android uses the same rule):
/// - the local rows hold more than the new total: return exactly the excess
///   (the server refuses `none` while retained money exceeds the total);
/// - an order that was fully paid and grew: collect exactly the growth;
/// - anything else (unpaid, partly paid, an equal total, a decrease that
///   stays above what was paid): nothing. A partly paid order's open balance
///   stays open for the ordinary payment flow; the settlement contract can
///   only collect the whole outstanding, which would charge the old balance.
/// There is no tolerance: one cent less is a one-cent return and one cent
/// more a one-cent collection (the 0.01 tolerance turned a one-cent decrease
/// into `none`, which the server then refused after the local commit).
fn edit_settlement_action_for_cents(
    original_total_cents: i64,
    effective_paid_cents: i64,
    ledger_paid_cents: i64,
    next_total_cents: i64,
) -> &'static str {
    if effective_paid_cents <= 0 {
        return "none";
    }
    if ledger_paid_cents > next_total_cents {
        return "refund";
    }
    if next_total_cents > original_total_cents
        && effective_paid_cents >= original_total_cents
        && effective_paid_cents < next_total_cents
    {
        return "collect";
    }
    "none"
}

fn resolve_stale_unsynced_overpay_payments_for_order(
    conn: &rusqlite::Connection,
    order_id: &str,
    resolved_at: &str,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT op.id
             FROM order_payments op
             WHERE op.order_id = ?1
               AND op.status = 'completed'
               AND NULLIF(TRIM(COALESCE(op.remote_payment_id, '')), '') IS NULL
               AND (
                    COALESCE(op.sync_status, '') != 'synced'
                    OR COALESCE(op.sync_state, '') != 'applied'
               )
             ORDER BY COALESCE(op.updated_at, op.created_at, '') DESC, op.id DESC",
        )
        .map_err(|e| format!("prepare stale payment cleanup query: {e}"))?;

    let payment_ids: Vec<String> = stmt
        .query_map(rusqlite::params![order_id], |row| row.get(0))
        .map_err(|e| format!("query stale payment cleanup candidates: {e}"))?
        .filter_map(|row| row.ok())
        .collect();
    drop(stmt);

    let mut resolved_ids = Vec::new();
    for payment_id in payment_ids {
        if sync::resolve_stale_local_payment_total_conflict_with_conn(
            conn,
            &payment_id,
            resolved_at,
        )?
        .is_some()
        {
            resolved_ids.push(payment_id);
        }
    }

    Ok(resolved_ids)
}

fn should_resolve_stale_overpay_payments_before_edit_action(
    action: &EditSettlementActionPayload,
) -> bool {
    !matches!(action, EditSettlementActionPayload::Refund { .. })
}

/// Money an order's persisted payment status already proved that the LOCAL
/// payment ledger does not hold.
///
/// Field incident 29/09/2026 (Le Petit Paris, Android POS 1.0.12; this
/// desktop path had the same shape): two card-paid orders had no local
/// `order_payments` row. An item edit recomputed `payment_status` from the
/// local ledger alone, found "no coverage", turned the inherited `paid` into
/// `pending` and pushed it; the Z then listed collected money as unpaid.
///
/// A missing local row is not proof that money is gone: the status was proved
/// when the order became paid. Captured BEFORE a write changes the order, the
/// gap between what the status proves (the whole previous total for `paid`,
/// at least one cent for `partially_paid`) and what the local ledger holds is
/// carried through the write, so an edit keeps `paid`, a grown order honestly
/// becomes `partially_paid`, and money collected by the same write still
/// counts. When the local ledger already backs the status the gap is zero and
/// the ledger alone decides, so an explicit refund or void still changes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ProvenPaymentCoverage {
    /// The order's payment status before this write, normalized.
    prior_status: String,
    /// Cents the prior status proves that the local ledger does not hold.
    missing_cents: i64,
}

impl ProvenPaymentCoverage {
    fn missing_amount(&self) -> f64 {
        Cents::new(self.missing_cents).to_f64_dp2()
    }
}

fn normalized_order_payment_status(raw: &str) -> String {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "" => "pending".to_string(),
        "completed" => "paid".to_string(),
        _ => normalized,
    }
}

/// Read what the order's current payment status proves against its local
/// ledger. Must run before the write mutates the order's total or payments.
fn capture_proven_payment_coverage(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<ProvenPaymentCoverage, String> {
    let (raw_status, total_amount): (String, f64) = conn
        .query_row(
            // Fix 3 (06/10/2026): the cached cents column can be stale after a
            // canonical pull refreshed `total_amount`; the REAL total is the
            // value every edit pre-check verified against the server.
            "SELECT COALESCE(payment_status, 'pending'), COALESCE(total_amount, 0)
             FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let total_cents = Cents::round_half_even(total_amount).as_i64();
    let prior_status = normalized_order_payment_status(&raw_status);
    let proven_cents = match prior_status.as_str() {
        "paid" => total_cents.max(0),
        "partially_paid" => total_cents.clamp(0, 1),
        _ => 0,
    };
    // Ω12: what the label proved is read as the label reads it. A customer
    // return on a receipt that still stands is not a missing local row.
    let ledger_cents = payments::load_label_retained_cents(conn, order_id)?;
    Ok(ProvenPaymentCoverage {
        prior_status,
        missing_cents: (proven_cents - ledger_cents).max(0),
    })
}

/// The payment state an edit leaves on the order.
#[derive(Debug, Clone, PartialEq)]
struct OrderPaymentSnapshot {
    status: String,
    /// Derived from completed payment rows; `None` when the local ledger has
    /// none, so no tender is ever invented.
    derived_method: Option<String>,
    /// Merchandise principal in the local ledger, net of each tip and refund.
    ledger_paid: f64,
    /// `ledger_paid` plus the coverage the prior status proved.
    effective_paid: f64,
}

impl OrderPaymentSnapshot {
    /// Method label for IPC responses, which have always carried a string.
    fn method_label(&self) -> String {
        self.derived_method
            .clone()
            .unwrap_or_else(|| "pending".to_string())
    }
}

fn payment_status_for_amounts(paid: f64, order_total: f64) -> &'static str {
    if paid >= order_total - 0.01 {
        if paid > 0.009 {
            "paid"
        } else {
            "pending"
        }
    } else if paid > 0.009 {
        "partially_paid"
    } else {
        "pending"
    }
}

fn refresh_order_payment_snapshot_with_coverage(
    conn: &rusqlite::Connection,
    order_id: &str,
    now: &str,
    coverage: &ProvenPaymentCoverage,
) -> Result<OrderPaymentSnapshot, String> {
    let order_total: f64 = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0)
             FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    let ledger_paid = payments::load_principal_paid_for_order(conn, order_id)?;
    let effective_paid = ledger_paid + coverage.missing_amount();
    // Ω12: the label reads label coverage (a customer return on a receipt that
    // still stands keeps the order paid); `ledger_paid` and `effective_paid`
    // stay net for the edit math.
    let label_paid = Cents::new(payments::load_label_covered_cents(conn, order_id)?).to_f64_dp2()
        + coverage.missing_amount();
    // A comp (an order whose total is zero) that was settled stays settled.
    // With no money to count the arithmetic reads `pending`, so every edit of
    // a comped order used to turn it `pending` and push that (review of the
    // 29/09/2026 fixes).
    let next_payment_status = if order_total <= 0.0 && coverage.prior_status == "paid" {
        "paid".to_string()
    } else {
        payment_status_for_amounts(label_paid, order_total).to_string()
    };
    if coverage.missing_cents > 0 {
        tracing::warn!(
            order_id = %order_id,
            prior_status = %coverage.prior_status,
            payment_status = %next_payment_status,
            missing_cents = coverage.missing_cents,
            "Local payment rows are missing; kept the payment status the order already proved"
        );
    }

    // W6: `orders.payment_method` was dropped in migration v55. The
    // method is now derived from `order_payments` rows via
    // `payments::derive_payment_method` on every read. This refresh
    // only persists `payment_status`; the derived method is returned for
    // callers that emit it in a sync payload or IPC response.
    let derived_method = crate::payments::derive_payment_method(conn, order_id)?;

    conn.execute(
        "UPDATE orders
         SET payment_status = ?1,
             updated_at = ?2
         WHERE id = ?3",
        rusqlite::params![next_payment_status, now, order_id],
    )
    .map_err(crate::edit_settlement_recovery::storage_error)?;

    Ok(OrderPaymentSnapshot {
        status: next_payment_status,
        derived_method,
        ledger_paid,
        effective_paid,
    })
}

/// Ledger-only refresh (no prior-status proof), as the pre-29/09 edit paths
/// computed it. Kept for the regression suites that pin the ledger arithmetic.
#[cfg(test)]
fn refresh_order_payment_snapshot(
    conn: &rusqlite::Connection,
    order_id: &str,
    now: &str,
) -> Result<(String, String, f64), String> {
    let snapshot = refresh_order_payment_snapshot_with_coverage(
        conn,
        order_id,
        now,
        &ProvenPaymentCoverage::default(),
    )?;
    Ok((
        snapshot.status.clone(),
        snapshot.method_label(),
        snapshot.ledger_paid,
    ))
}

/// Whether a write should carry the order's payment status to the server.
///
/// A status the order merely keeps and that records no money (`pending`) is
/// never pushed: the server may know better (a payment recorded server-first
/// or on another terminal), and overwriting it with the local default is how
/// two paid orders became `pending` on 29/09/2026. A status that records
/// money, and a status this write changed (a collection, or an explicit
/// refund or void against a complete local ledger), are pushed. The server
/// applies its own ledger rule on top (`readOrderPaymentAuthority`).
fn payment_status_to_push<'a>(
    coverage: &ProvenPaymentCoverage,
    snapshot: &'a OrderPaymentSnapshot,
) -> Option<&'a str> {
    let status = snapshot.status.as_str();
    let records_money = matches!(status, "paid" | "partially_paid" | "refunded");
    if records_money || status != coverage.prior_status {
        Some(status)
    } else {
        None
    }
}

/// Bound on the server-ledger check a cashier-facing edit may wait for.
const LEDGER_RESTORE_BEFORE_EDIT_TIMEOUT: Duration = Duration::from_secs(4);

/// How long one restore attempt answers for the same order: the preview and
/// the save of one edit share it instead of waiting on the server twice.
const LEDGER_RESTORE_SHARE_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
enum LedgerRestoreOutcome {
    NotNeeded,
    Restored(usize),
    NothingToRestore,
    Failed(String),
    TimedOut,
}

/// Which step of an edit asks for the restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerRestoreStep {
    /// The settlement preview: its attempt is kept for the save that follows.
    Preview,
    /// The write (save, financial update): reuses a recent preview attempt
    /// and ends the edit's share.
    Write,
}

fn recent_ledger_restores(
) -> &'static std::sync::Mutex<HashMap<String, (Instant, LedgerRestoreOutcome)>> {
    static RECENT: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, (Instant, LedgerRestoreOutcome)>>,
    > = std::sync::OnceLock::new();
    RECENT.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// The outcome of an attempt for this order inside the share window, if any.
/// A write consumes it: the next edit asks the server again.
fn shared_ledger_restore_outcome(
    order_id: &str,
    step: LedgerRestoreStep,
) -> Option<LedgerRestoreOutcome> {
    let mut recent = recent_ledger_restores().lock().ok()?;
    recent.retain(|_, (at, _)| at.elapsed() < LEDGER_RESTORE_SHARE_WINDOW);
    match step {
        LedgerRestoreStep::Preview => recent.get(order_id).map(|(_, outcome)| outcome.clone()),
        LedgerRestoreStep::Write => recent.remove(order_id).map(|(_, outcome)| outcome),
    }
}

fn remember_ledger_restore_outcome(order_id: &str, outcome: &LedgerRestoreOutcome) {
    if let Ok(mut recent) = recent_ledger_restores().lock() {
        recent.insert(order_id.to_string(), (Instant::now(), outcome.clone()));
    }
}

#[cfg(test)]
fn forget_ledger_restores_for_tests() {
    if let Ok(mut recent) = recent_ledger_restores().lock() {
        recent.clear();
    }
}

/// Whether the order claims money its local ledger does not hold while the
/// server holds the order (and so its payment rows).
#[cfg(test)]
fn order_needs_ledger_restore_before_payment_decision(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<bool, String> {
    Ok(ledger_restore_target_before_payment_decision(conn, order_id)?.is_some())
}

/// The server order id to restore the ledger from, when the order claims
/// money its local ledger does not hold and the server holds the order (and
/// so its payment rows): its `supabase_id`, or its own id when that is a
/// server UUID the order was synced under.
fn ledger_restore_target_before_payment_decision(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<Option<String>, String> {
    let row: Option<(String, i64, Option<String>, String, String)> = conn
        .query_row(
            "SELECT COALESCE(payment_status, 'pending'),
                    COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0),
                    NULLIF(TRIM(COALESCE(supabase_id, '')), ''),
                    LOWER(TRIM(COALESCE(sync_status, ''))),
                    LOWER(TRIM(COALESCE(order_context, '')))
             FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("load order for ledger restore check: {e}"))?;
    let Some((raw_status, total_cents, supabase_id, sync_status, order_context)) = row else {
        return Ok(None);
    };
    if order_context == "repair_settlement" || total_cents <= 0 {
        return Ok(None);
    }
    let required_cents = match normalized_order_payment_status(&raw_status).as_str() {
        "paid" => total_cents,
        "partially_paid" => 1,
        _ => return Ok(None),
    };
    let remote_order_id = match supabase_id {
        Some(remote_order_id) => remote_order_id,
        // Only this terminal knows the order (or it has no server id to ask
        // under): the server has no ledger rows for it to restore from.
        None if sync_status == "synced" => {
            match sync::normalize_optional_uuid_str(Some(order_id)) {
                Some(remote_order_id) => remote_order_id,
                None => return Ok(None),
            }
        }
        None => return Ok(None),
    };
    let ledger_cents =
        Cents::round_half_even(payments::load_principal_paid_for_order(conn, order_id)?).as_i64();
    Ok((ledger_cents < required_cents).then_some(remote_order_id))
}

/// Before an edit decides an order's payment status, make sure the local
/// ledger is not simply MISSING rows the server ledger holds: pull them first
/// (bounded, this runs on a cashier path). Best-effort: offline, on a timeout
/// or on any failure the edit proceeds and keeps the status the order already
/// proved (see [`ProvenPaymentCoverage`]).
///
/// Review of the 29/09/2026 fixes:
/// - only `fetch` (the network read) runs under the timeout; the DB work —
///   the need check before, the mirror after — runs outside it, and the
///   production fetch keeps its blocking credential reads off this task (see
///   `sync::fetch_order_payment_ledger_with_stored_credentials`), so the
///   bound is hard;
/// - one attempt serves the preview and the save of the same edit
///   ([`LEDGER_RESTORE_SHARE_WINDOW`]): the cashier never waits twice;
/// - the rows are applied by `sync::apply_order_payment_ledger_before_payment_decision`:
///   completed server money only, nothing reconstructed from the label, and
///   the payment label never lowered.
async fn restore_payment_ledger_before_payment_decision_with<F, Fut>(
    db: &db::DbState,
    order_id_raw: &str,
    step: LedgerRestoreStep,
    timeout: Duration,
    fetch: F,
) -> LedgerRestoreOutcome
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<serde_json::Value>, String>>,
{
    let (order_id, remote_order_id) = {
        let conn = match db.conn.lock() {
            Ok(conn) => conn,
            Err(error) => return LedgerRestoreOutcome::Failed(error.to_string()),
        };
        let Ok(order_id) = resolve_renderer_order_id(&conn, order_id_raw) else {
            return LedgerRestoreOutcome::NotNeeded;
        };
        match ledger_restore_target_before_payment_decision(&conn, &order_id) {
            Ok(Some(remote_order_id)) => (order_id, remote_order_id),
            Ok(None) => return LedgerRestoreOutcome::NotNeeded,
            Err(error) => return LedgerRestoreOutcome::Failed(error),
        }
    };

    if let Some(shared) = shared_ledger_restore_outcome(&order_id, step) {
        tracing::debug!(
            order_id = %order_id,
            outcome = ?shared,
            "Reusing this edit's server ledger check"
        );
        return shared;
    }

    let fetched = tokio::time::timeout(timeout, fetch(remote_order_id.clone())).await;
    let outcome = match fetched {
        Err(_) => LedgerRestoreOutcome::TimedOut,
        Ok(Err(error)) => LedgerRestoreOutcome::Failed(error),
        Ok(Ok(remote_payments)) => match db.conn.lock() {
            Err(error) => LedgerRestoreOutcome::Failed(error.to_string()),
            Ok(conn) => match sync::apply_order_payment_ledger_before_payment_decision(
                &conn,
                &order_id,
                &remote_order_id,
                &remote_payments,
                &Utc::now().to_rfc3339(),
            ) {
                Ok(0) => LedgerRestoreOutcome::NothingToRestore,
                Ok(restored) => LedgerRestoreOutcome::Restored(restored),
                Err(error) => LedgerRestoreOutcome::Failed(error),
            },
        },
    };
    if step == LedgerRestoreStep::Preview {
        remember_ledger_restore_outcome(&order_id, &outcome);
    }
    match &outcome {
        LedgerRestoreOutcome::Restored(restored) => tracing::info!(
            order_id = %order_id,
            restored = *restored,
            "Restored missing payment rows from the server ledger before an edit"
        ),
        LedgerRestoreOutcome::Failed(error) => tracing::warn!(
            order_id = %order_id,
            error = %error,
            "Server ledger check before an edit failed; keeping the proven payment status"
        ),
        LedgerRestoreOutcome::TimedOut => tracing::warn!(
            order_id = %order_id,
            "Server ledger check before an edit timed out; keeping the proven payment status"
        ),
        LedgerRestoreOutcome::NotNeeded | LedgerRestoreOutcome::NothingToRestore => {}
    }
    outcome
}

async fn restore_payment_ledger_before_payment_decision(
    db: &db::DbState,
    order_id_raw: &str,
    step: LedgerRestoreStep,
) -> LedgerRestoreOutcome {
    restore_payment_ledger_before_payment_decision_with(
        db,
        order_id_raw,
        step,
        LEDGER_RESTORE_BEFORE_EDIT_TIMEOUT,
        |remote_order_id| {
            sync::fetch_order_payment_ledger_with_stored_credentials(
                remote_order_id,
                LEDGER_RESTORE_BEFORE_EDIT_TIMEOUT,
            )
        },
    )
    .await
}

/// Convert one of the optional `order_updates` JSON fields into a
/// `(rusqlite Value, serde_json Value)` pair the caller can bind into a
/// dynamically-built UPDATE statement and forward unchanged into the sync
/// payload. Returns `None` when the field is absent, leaving the column
/// untouched. Treats explicit JSON `null` and empty/whitespace strings as
/// "clear the column".
fn normalize_edit_settlement_nullable_text(
    raw: &Option<serde_json::Value>,
) -> Option<(rusqlite::types::Value, serde_json::Value)> {
    match raw.as_ref()? {
        serde_json::Value::Null => Some((rusqlite::types::Value::Null, serde_json::Value::Null)),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some((rusqlite::types::Value::Null, serde_json::Value::Null))
            } else {
                Some((
                    rusqlite::types::Value::Text(trimmed.to_string()),
                    serde_json::Value::String(trimmed.to_string()),
                ))
            }
        }
        _ => None,
    }
}

fn edit_header_wire_fields(
    updates: Option<&EditSettlementOrderUpdatesPayload>,
) -> Result<serde_json::Map<String, Value>, String> {
    let mut fields = serde_json::Map::new();
    let Some(updates) = updates else {
        return Ok(fields);
    };
    let value = serde_json::to_value(updates).map_err(|e| e.to_string())?;
    for (camel, snake) in [
        ("orderType", "order_type"),
        ("customerId", "customer_id"),
        ("customerName", "customer_name"),
        ("customerPhone", "customer_phone"),
        ("customerEmail", "customer_email"),
        ("deliveryAddress", "delivery_address"),
        ("deliveryAddressId", "delivery_address_id"),
        ("deliveryCity", "delivery_city"),
        ("deliveryPostalCode", "delivery_postal_code"),
        ("deliveryFloor", "delivery_floor"),
        ("deliveryNotes", "delivery_notes"),
        ("nameOnRinger", "name_on_ringer"),
        ("deliveryLatitude", "delivery_latitude"),
        ("deliveryLongitude", "delivery_longitude"),
        ("deliveryAddressFingerprint", "delivery_address_fingerprint"),
        ("deliveryZoneId", "delivery_zone_id"),
        ("tableNumber", "table_number"),
        ("waiterId", "waiter_id"),
        ("driverId", "driver_id"),
        ("driverName", "driver_name"),
    ] {
        if let Some(value) = value.get(camel) {
            fields.insert(snake.into(), value.clone());
        }
    }
    Ok(fields)
}

/// Apply the optional `order_updates` payload to the local SQLite `orders`
/// row inside the caller's transaction. Returns a JSON object containing the
/// fields that were actually applied (camelCase keys) so the caller can
/// forward the same values into the sync payload destined for Supabase.
fn apply_edit_settlement_order_updates(
    conn: &rusqlite::Connection,
    order_id: &str,
    updates: &EditSettlementOrderUpdatesPayload,
    now: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    use rusqlite::types::Value;

    let mut set_clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    let mut applied: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();

    fn add_text(
        json_key: &str,
        sql_col: &str,
        raw: &Option<serde_json::Value>,
        set_clauses: &mut Vec<String>,
        params: &mut Vec<rusqlite::types::Value>,
        applied: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        if let Some((sql_val, json_val)) = normalize_edit_settlement_nullable_text(raw) {
            set_clauses.push(format!("{sql_col} = ?"));
            params.push(sql_val);
            applied.insert(json_key.to_string(), json_val);
        }
    }

    for (key, column, raw) in [
        (
            "deliveryAddressId",
            "delivery_address_id",
            &updates.delivery_address_id,
        ),
        (
            "deliveryAddressFingerprint",
            "delivery_address_fingerprint",
            &updates.delivery_address_fingerprint,
        ),
        (
            "deliveryZoneId",
            "delivery_zone_id",
            &updates.delivery_zone_id,
        ),
    ] {
        add_text(
            key,
            column,
            raw,
            &mut set_clauses,
            &mut params,
            &mut applied,
        );
    }
    for (key, column, raw, limit) in [
        (
            "deliveryLatitude",
            "delivery_latitude",
            &updates.delivery_latitude,
            90.0,
        ),
        (
            "deliveryLongitude",
            "delivery_longitude",
            &updates.delivery_longitude,
            180.0,
        ),
    ] {
        if let Some(value) = raw {
            let sql = if value.is_null() {
                Value::Null
            } else {
                let number = value
                    .as_f64()
                    .filter(|number| number.is_finite() && number.abs() <= limit)
                    .ok_or("EDIT_INVALID_DELIVERY_COORDINATES")?;
                Value::Real(number)
            };
            set_clauses.push(format!("{column} = ?"));
            params.push(sql);
            applied.insert(key.into(), value.clone());
        }
    }

    // order_type is required-string-only (no null/clear semantic).
    if let Some(order_type) = updates.order_type.as_deref() {
        let trimmed = order_type.trim();
        if !matches!(trimmed, "pickup" | "delivery" | "dine-in" | "service") {
            return Err("EDIT_INVALID_ORDER_TYPE".into());
        }
        if !trimmed.is_empty() {
            set_clauses.push("order_type = ?".to_string());
            params.push(Value::Text(trimmed.to_string()));
            applied.insert(
                "orderType".to_string(),
                serde_json::Value::String(trimmed.to_string()),
            );
        }
    }

    add_text(
        "customerId",
        "customer_id",
        &updates.customer_id,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "customerName",
        "customer_name",
        &updates.customer_name,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "customerPhone",
        "customer_phone",
        &updates.customer_phone,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "customerEmail",
        "customer_email",
        &updates.customer_email,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "deliveryAddress",
        "delivery_address",
        &updates.delivery_address,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "deliveryCity",
        "delivery_city",
        &updates.delivery_city,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "deliveryPostalCode",
        "delivery_postal_code",
        &updates.delivery_postal_code,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "deliveryFloor",
        "delivery_floor",
        &updates.delivery_floor,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "deliveryNotes",
        "delivery_notes",
        &updates.delivery_notes,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "nameOnRinger",
        "name_on_ringer",
        &updates.name_on_ringer,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "tableNumber",
        "table_number",
        &updates.table_number,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "driverId",
        "driver_id",
        &updates.driver_id,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );
    add_text(
        "driverName",
        "driver_name",
        &updates.driver_name,
        &mut set_clauses,
        &mut params,
        &mut applied,
    );

    if let Some(fee) = updates.delivery_fee {
        if fee.is_finite() && fee >= 0.0 {
            // W4c dual-write: dynamic edit-settlement push for delivery_fee
            // adds the cents sibling alongside the REAL column.
            set_clauses.push("delivery_fee = ?".to_string());
            params.push(Value::Real(fee));
            set_clauses.push("delivery_fee_cents = ?".to_string());
            params.push(Value::Integer(Cents::round_half_even(fee).as_i64()));
            applied.insert("deliveryFee".to_string(), serde_json::json!(fee));
            // W4d-iv additive emission: cents sibling.
            applied.insert(
                "delivery_fee_cents".to_string(),
                serde_json::json!(Cents::round_half_even(fee).as_i64()),
            );
        }
    }

    // waiter_id has no local column on `orders` yet but the admin schema
    // accepts it, so forward the value into the sync payload only.
    if let Some((_, json_val)) = normalize_edit_settlement_nullable_text(&updates.waiter_id) {
        applied.insert("waiterId".to_string(), json_val);
    }

    if set_clauses.is_empty() {
        return Ok(applied);
    }

    set_clauses.push("sync_status = 'pending'".to_string());
    set_clauses.push("updated_at = ?".to_string());
    params.push(Value::Text(now.to_string()));

    let sql = format!("UPDATE orders SET {} WHERE id = ?", set_clauses.join(", "));
    params.push(Value::Text(order_id.to_string()));

    conn.execute(&sql, rusqlite::params_from_iter(params.iter()))
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    Ok(applied)
}

fn enqueue_order_edit_sync(
    conn: &rusqlite::Connection,
    order_id: &str,
    items: &[serde_json::Value],
    order_notes: Option<&str>,
    total_amount: f64,
    subtotal_amount: f64,
    payment_status: Option<&str>,
    payment_method: Option<&str>,
    extra_fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let mut payload_map = serde_json::Map::new();
    payload_map.insert(
        "orderId".to_string(),
        serde_json::Value::String(order_id.to_string()),
    );
    payload_map.insert(
        "items".to_string(),
        serde_json::Value::Array(items.to_vec()),
    );
    payload_map.insert(
        "orderNotes".to_string(),
        match order_notes {
            Some(s) => serde_json::Value::String(s.to_string()),
            None => serde_json::Value::Null,
        },
    );
    // W4d-iv additive emission: ship cents sibling alongside the legacy
    // camelCase float key so admin-dashboard schemas can read either.
    payload_map.insert("totalAmount".to_string(), serde_json::json!(total_amount));
    payload_map.insert(
        "total_amount_cents".to_string(),
        serde_json::json!(Cents::round_half_even(total_amount).as_i64()),
    );
    payload_map.insert("subtotal".to_string(), serde_json::json!(subtotal_amount));
    payload_map.insert(
        "subtotal_cents".to_string(),
        serde_json::json!(Cents::round_half_even(subtotal_amount).as_i64()),
    );
    // Only what the ledger (or this write) proves rides along: see
    // `payment_status_to_push`. A method is sent only when completed payment
    // rows name one; the literal "pending" is never a tender.
    if let Some(payment_status) = payment_status {
        payload_map.insert(
            "paymentStatus".to_string(),
            serde_json::Value::String(payment_status.to_string()),
        );
    }
    if let Some(payment_method) = payment_method {
        payload_map.insert(
            "paymentMethod".to_string(),
            serde_json::Value::String(payment_method.to_string()),
        );
    }
    for (key, value) in extra_fields {
        // extra_fields wins over the defaults (e.g. caller may provide an
        // explicit orderType that overrides the empty default).
        payload_map.insert(key.clone(), value.clone());
    }
    if extra_fields.contains_key("notes") && extra_fields.contains_key("special_instructions") {
        payload_map.remove("orderNotes");
    }
    let sync_payload = serde_json::Value::Object(payload_map);
    enqueue_order_sync_payload(conn, order_id, &sync_payload)
        .map_err(crate::edit_settlement_recovery::storage_message)?;
    Ok(())
}

pub(crate) fn list_completed_payments_for_edit(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let mut stmt = conn
        .prepare(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT
                op.id,
                op.method,
                COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0),
                op.created_at,
                op.transaction_ref,
                op.staff_shift_id,
                COALESCE((
                    SELECT SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)))
                    FROM payment_adjustments pa
                    WHERE pa.payment_id = op.id
                      AND pa.adjustment_type = 'refund'
                ), 0),
                op.currency,
                COALESCE(op.tip_amount_cents,CAST(ROUND(COALESCE(op.tip_amount,0)*100) AS INTEGER),0)
             FROM order_payments op
             WHERE op.order_id = ?1
               AND op.status = 'completed'
             ORDER BY op.created_at ASC, op.updated_at ASC",
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    let rows = stmt
        .query_map(rusqlite::params![order_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    let mut payments = Vec::new();
    for (
        id,
        method,
        amount_cents,
        created_at,
        transaction_ref,
        staff_shift_id,
        adjusted_cents,
        currency,
        tip_cents,
    ) in rows.filter_map(Result::ok)
    {
        // A gift row's proven return floor counts once, as in the settlement
        // snapshot; other rows keep their refund adjustments.
        let refunded_cents = crate::payments::effective_reversed_cents(
            conn,
            &id,
            order_id,
            &method,
            amount_cents,
            adjusted_cents,
        )?;
        // W4b: cents columns → f64 for the existing JSON shape.
        let amount = Cents::new(amount_cents).to_f64_dp2();
        let refunded = Cents::new(refunded_cents).to_f64_dp2();
        let mut payment = serde_json::json!({
            "id": id,
            "method": method,
            "amount": amount,
            "currency": currency,
            "createdAt": created_at,
            "transactionRef": transaction_ref,
            "staffShiftId": staff_shift_id,
            "refundedAmount": refunded,
            "remainingRefundable": Cents::new((amount_cents-tip_cents-refunded_cents).max(0)).to_f64_dp2(),
        });
        // Shared rule R1 (round 3 review): the platform's settlement row is
        // never refunded at the till, so the edit's refund is never
        // allocated to it. Named only on such a row.
        if crate::payments::payment_is_platform_settlement(conn, &id)? {
            payment["platformSettlement"] = serde_json::Value::Bool(true);
        }
        payments.push(payment);
    }
    Ok(payments)
}

fn load_active_driver_settlement(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<Option<serde_json::Value>, String> {
    conn.query_row(
        // W4b: cents-with-real-fallback shim (removed in 4e). Existing
        // JSON shape consumed by the renderer is unchanged.
        "SELECT id, driver_id, staff_shift_id,
                COALESCE(cash_collected_cents, CAST(ROUND(cash_collected * 100) AS INTEGER), 0),
                COALESCE(card_amount_cents, CAST(ROUND(card_amount * 100) AS INTEGER), 0),
                COALESCE(cash_to_return_cents, CAST(ROUND(cash_to_return * 100) AS INTEGER), 0)
         FROM driver_earnings
         WHERE order_id = ?1
           AND COALESCE(settled, 0) = 0
           AND COALESCE(is_transferred, 0) = 0
         LIMIT 1",
        rusqlite::params![order_id],
        |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "driverId": row.get::<_, String>(1)?,
                "staffShiftId": row.get::<_, Option<String>>(2)?,
                "cashCollected": Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                "cardAmount": Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                "cashToReturn": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
            }))
        },
    )
    .optional()
    .map_err(crate::edit_settlement_recovery::storage_error)
}

fn parse_order_update_customer_info_payload(
    arg0: Option<serde_json::Value>,
) -> Result<OrderUpdateCustomerInfoPayload, String> {
    let payload = arg0.unwrap_or_else(|| serde_json::json!({}));
    let mut parsed: OrderUpdateCustomerInfoPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid order customer info payload: {e}"))?;

    parsed.order_id = parsed.order_id.trim().to_string();
    parsed.customer_id = normalize_optional_text(parsed.customer_id);
    parsed.customer_name = parsed.customer_name.trim().to_string();
    parsed.customer_phone = parsed.customer_phone.trim().to_string();
    parsed.delivery_address = parsed.delivery_address.trim().to_string();
    parsed.delivery_address_id = normalize_optional_text(parsed.delivery_address_id);
    parsed.customer_email = normalize_optional_text(parsed.customer_email);
    parsed.delivery_postal_code = normalize_optional_text(parsed.delivery_postal_code);
    parsed.delivery_floor = normalize_optional_text(parsed.delivery_floor);
    parsed.delivery_notes = normalize_optional_text(parsed.delivery_notes);
    parsed.name_on_ringer = normalize_optional_text(parsed.name_on_ringer);
    parsed.delivery_address_fingerprint =
        normalize_optional_text(parsed.delivery_address_fingerprint);

    if parsed.order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    if parsed.customer_name.is_empty() {
        return Err("Missing customerName".into());
    }
    if parsed.customer_phone.is_empty() {
        return Err("Missing customerPhone".into());
    }
    if parsed
        .delivery_latitude
        .is_some_and(|value| !value.is_finite() || !(-90.0..=90.0).contains(&value))
    {
        return Err("Invalid deliveryLatitude".into());
    }
    if parsed
        .delivery_longitude
        .is_some_and(|value| !value.is_finite() || !(-180.0..=180.0).contains(&value))
    {
        return Err("Invalid deliveryLongitude".into());
    }

    Ok(parsed)
}

fn parse_pickup_to_delivery_conversion_payload(
    arg0: Option<serde_json::Value>,
) -> Result<PickupToDeliveryConversionPayload, String> {
    let payload = arg0.unwrap_or_else(|| serde_json::json!({}));
    let mut parsed: PickupToDeliveryConversionPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid pickup to delivery payload: {e}"))?;

    parsed.order_id = parsed.order_id.trim().to_string();
    parsed.customer_id = normalize_optional_text(parsed.customer_id);
    parsed.customer_name = parsed.customer_name.trim().to_string();
    parsed.customer_phone = parsed.customer_phone.trim().to_string();
    parsed.customer_email = normalize_optional_text(parsed.customer_email);
    parsed.delivery_address = parsed.delivery_address.trim().to_string();
    parsed.delivery_address_id = normalize_optional_text(parsed.delivery_address_id);
    parsed.delivery_city = normalize_optional_text(parsed.delivery_city);
    parsed.delivery_postal_code = normalize_optional_text(parsed.delivery_postal_code);
    parsed.delivery_floor = normalize_optional_text(parsed.delivery_floor);
    parsed.delivery_notes = normalize_optional_text(parsed.delivery_notes);
    parsed.name_on_ringer = normalize_optional_text(parsed.name_on_ringer);
    parsed.delivery_address_fingerprint =
        normalize_optional_text(parsed.delivery_address_fingerprint);
    parsed.delivery_zone_id = normalize_optional_text(parsed.delivery_zone_id);

    if parsed.order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    if parsed.customer_name.is_empty() {
        return Err("Missing customerName".into());
    }
    if parsed.customer_phone.is_empty() {
        return Err("Missing customerPhone".into());
    }
    if parsed.delivery_address.is_empty() {
        return Err("Missing deliveryAddress".into());
    }
    if !parsed.delivery_fee.is_finite() || parsed.delivery_fee < 0.0 {
        return Err("Invalid deliveryFee".into());
    }
    if !parsed.total_amount.is_finite() || parsed.total_amount < 0.0 {
        return Err("Invalid totalAmount".into());
    }
    if parsed
        .delivery_latitude
        .is_some_and(|value| !value.is_finite() || !(-90.0..=90.0).contains(&value))
    {
        return Err("Invalid deliveryLatitude".into());
    }
    if parsed
        .delivery_longitude
        .is_some_and(|value| !value.is_finite() || !(-180.0..=180.0).contains(&value))
    {
        return Err("Invalid deliveryLongitude".into());
    }

    Ok(parsed)
}

fn resolve_driver_display_name(conn: &rusqlite::Connection, driver_id: &str) -> Option<String> {
    let driver_id = driver_id.trim();
    if driver_id.is_empty() {
        return None;
    }

    conn.query_row(
        "SELECT staff_name
         FROM staff_shifts
         WHERE staff_id = ?1
           AND TRIM(COALESCE(staff_name, '')) <> ''
         ORDER BY COALESCE(check_in_time, created_at, updated_at) DESC, updated_at DESC
         LIMIT 1",
        rusqlite::params![driver_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .map(|name| name.trim().to_string())
    .filter(|name| !name.is_empty())
}

#[tauri::command]
pub async fn order_get_all(app: tauri::AppHandle) -> Result<Vec<serde_json::Value>, String> {
    run_blocking_command("order_get_all", move || {
        let db = app.state::<db::DbState>();
        sync::get_all_orders(&db)
    })
    .await
}

#[tauri::command]
pub async fn order_get_by_id(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_get_by_id", move || {
        let db = app.state::<db::DbState>();
        let id = payload_arg0_as_string(
            arg0,
            &["orderId", "order_id", "id", "supabaseId", "supabase_id"],
        )
        .or(arg1)
        .ok_or("Missing order ID")?;
        let resolved_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            resolve_renderer_order_id(&conn, &id)?
        };
        sync::get_order_by_id(&db, &resolved_id)
    })
    .await
}

#[tauri::command]
pub async fn order_get_by_customer_phone(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_get_by_customer_phone", move || {
        let db = app.state::<db::DbState>();
        let customer_phone =
            payload_arg0_as_string(arg0, &["customerPhone", "customer_phone", "phone"])
                .or(arg1)
                .ok_or("Missing customer phone")?;
        let all_orders = sync::get_all_orders_since_utc(&db, None)?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let organization_id = db::get_setting(&conn, "terminal", "organization_id")
            .filter(|id| !id.trim().is_empty())
            .or_else(|| storage::get_credential("organization_id"))
            .unwrap_or_default();
        let branch_id = db::get_setting(&conn, "terminal", "branch_id")
            .filter(|id| !id.trim().is_empty())
            .or_else(|| storage::get_credential("branch_id"))
            .unwrap_or_default();
        let filtered = customer_history_for_scope(
            &conn,
            all_orders,
            &customer_phone,
            &organization_id,
            &branch_id,
        )?;

        Ok(serde_json::json!({ "success": true, "orders": filtered }))
    })
    .await
}

fn customer_history_for_scope(
    conn: &rusqlite::Connection,
    orders: Vec<Value>,
    customer_phone: &str,
    organization_id: &str,
    branch_id: &str,
) -> Result<Vec<Value>, String> {
    let normalized = customer_phone
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '(' | ')' | '.'))
        .collect::<String>();
    if normalized.is_empty() || organization_id.trim().is_empty() || branch_id.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = conn
        .prepare("SELECT id FROM orders WHERE organization_id = ?1 AND branch_id = ?2")
        .map_err(|error| error.to_string())?;
    let scoped_ids = statement
        .query_map([organization_id, branch_id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(orders
        .into_iter()
        .filter(|o| {
            if !o
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| scoped_ids.contains(id))
            {
                return false;
            }
            let phone = o
                .get("customerPhone")
                .and_then(|v| v.as_str())
                .or_else(|| o.get("customer_phone").and_then(|v| v.as_str()))
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '(' | ')' | '.'))
                .collect::<String>();
            phone == normalized
        })
        .rev()
        .collect())
}

#[cfg(test)]
mod customer_history_scope_tests {
    use super::*;

    #[test]
    fn customer_history_requires_exact_phone_and_current_organization() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE orders(id TEXT, organization_id TEXT, branch_id TEXT); INSERT INTO orders VALUES ('own','org-1','branch-1'),('foreign','org-2','branch-2'),('other-branch','org-1','branch-3'),('unknown',NULL,NULL);").unwrap();
        let orders = vec![
            serde_json::json!({"id":"own","customer_phone":"+41 (21) 555-0301"}),
            serde_json::json!({"id":"foreign","customer_phone":"+41215550301"}),
            serde_json::json!({"id":"other-branch","customer_phone":"+41215550301"}),
            serde_json::json!({"id":"unknown","customer_phone":"+41215550301"}),
        ];
        let history = customer_history_for_scope(
            &conn,
            orders.clone(),
            "+41 21 555.0301",
            "org-1",
            "branch-1",
        )
        .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["id"], "own");
        for (phone, org) in [("0301", "org-1"), ("", "org-1"), ("+41215550301", "")] {
            assert!(
                customer_history_for_scope(&conn, orders.clone(), phone, org, "branch-1")
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

/// What the local status write decided.
pub(crate) enum LocalStatusChange {
    /// A payment blocker refused completion or delivery: the answer to return.
    Blocked(serde_json::Value),
    /// Written and queued locally: the ids for the events and the server patch.
    Applied {
        order_id: String,
        remote_order_id: Option<String>,
    },
}

/// The local half of `order_update_status`: the transition, the guards
/// (payment blockers before completion, money taken before a cancel) and the
/// write with its sync payload.
pub(crate) fn apply_order_status_locally(
    db: &db::DbState,
    order_id_raw: &str,
    status: &str,
    estimated_time: Option<i64>,
    cancellation_reason: Option<&str>,
    now: &str,
) -> Result<LocalStatusChange, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    apply_order_status_in_connection(
        &conn,
        order_id_raw,
        status,
        estimated_time,
        cancellation_reason,
        now,
    )
}

/// Reused by manual refund + cancellation inside one durable transaction.
pub(crate) fn apply_order_status_in_connection(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
    status: &str,
    estimated_time: Option<i64>,
    cancellation_reason: Option<&str>,
    now: &str,
) -> Result<LocalStatusChange, String> {
    // Read the notice and write the status/outbox under one write transaction.
    // Manual cancellation already supplies its own transaction.
    if conn.is_autocommit() {
        let tx = db::immediate_transaction(conn).map_err(|e| e.to_string())?;
        let result = apply_order_status_in_connection(
            &tx,
            order_id_raw,
            status,
            estimated_time,
            cancellation_reason,
            now,
        )?;
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(result);
    }
    let (actual_order_id, remote_order_id) = resolve_order_id_with_remote(conn, order_id_raw)?;
    // Before settlement, drawer writes, queueing, events or immediate requests.
    crate::order_notice_recovery::require_no_open_notice(conn, &actual_order_id, status)?;
    // Capacity still refuses before any write, now in the same transaction.
    crate::sync_queue::ensure_enqueue_capacity(conn, 1)?;
    payments::ensure_ecommerce_order_mutation_allowed(&conn, &actual_order_id, Some(status))?;
    ensure_box_order_mutation_allowed(&conn, &actual_order_id, status, BoxOrderMutation::Generic)?;
    let previous_status = ensure_order_status_transition_allowed(&conn, &actual_order_id, status)?;
    // Fix review 30/09/2026 (founder rule, Android parity): money taken on
    // the order is voided or refunded from the order first, or the rest is
    // collected. Cancelling it would take back what the drawer counted for
    // it while its payment stays recorded. Refused before anything is
    // written.
    if status == "cancelled" {
        ensure_generic_table_cancellation_allowed(&conn, &actual_order_id)?;
    }
    if status == "cancelled" && previous_status != "cancelled" {
        ensure_no_money_taken_before_cancel(&conn, &actual_order_id)?;
    }
    if status_requires_payment_integrity_guard(status) {
        // THE-437: prepaid and platform-rider-COD orders settle by bank —
        // record their settlement automatically instead of asking the
        // operator to collect money the platform is holding. Failure falls
        // through to the normal blocker so the operator still gets a path.
        if let Err(error) = payments::auto_settle_platform_order(&conn, &actual_order_id) {
            tracing::warn!(
                order_id = %actual_order_id,
                error = %error,
                "Platform auto-settlement failed; falling back to payment blockers"
            );
        }
        // Founder 09/11/2026: a kiosk order paid at the counter completes as
        // paid with the tender the customer chose, with no extra button.
        // Anything not eligible (or a failed write) falls through to the
        // normal blocker, so the operator still gets the collection screen.
        if let Err(error) = payments::auto_record_kiosk_requested_payment(&conn, &actual_order_id) {
            tracing::warn!(
                order_id = %actual_order_id,
                error = %error,
                "Kiosk tender record failed; falling back to payment blockers"
            );
        }
        let blockers = payment_integrity::load_order_payment_blockers(&conn, &actual_order_id)?;
        if !blockers.is_empty() {
            let action_label = if status == "delivered" {
                "Cannot mark order as delivered"
            } else {
                "Cannot mark order as completed"
            };
            return Ok(LocalStatusChange::Blocked(
                payment_integrity::build_unsettled_payment_blocker_response(
                    action_label,
                    &blockers,
                ),
            ));
        }
    }
    let was_cancelled = previous_status == "cancelled";
    let next_is_cancelled = status == "cancelled";
    let is_cancellation_reactivation = was_cancelled && status == "pending";

    if !was_cancelled && next_is_cancelled {
        order_ownership::reverse_order_drawer_attribution(&conn, &actual_order_id, now)?;
    }

    if let Some(reason) = cancellation_reason {
        conn.execute(
            "UPDATE orders
             SET status = ?1,
                 cancellation_reason = ?2,
                 sync_status = 'pending',
                 updated_at = ?3
             WHERE id = ?4",
            rusqlite::params![status, reason, now, actual_order_id],
        )
        .map_err(|e| format!("update order status: {e}"))?;
    } else if is_cancellation_reactivation {
        conn.execute(
            "UPDATE orders
             SET status = ?1,
                 cancellation_reason = NULL,
                 sync_status = 'pending',
                 updated_at = ?2
             WHERE id = ?3",
            rusqlite::params![status, now, actual_order_id],
        )
        .map_err(|e| format!("update order status: {e}"))?;
    } else {
        conn.execute(
            "UPDATE orders
             SET status = ?1, sync_status = 'pending', updated_at = ?2
             WHERE id = ?3",
            rusqlite::params![status, now, actual_order_id],
        )
        .map_err(|e| format!("update order status: {e}"))?;
    }
    if let Some(eta) = estimated_time {
        let _ = conn.execute(
            "UPDATE orders SET estimated_time = ?1, updated_at = ?2 WHERE id = ?3",
            rusqlite::params![eta, now, actual_order_id],
        );
    }
    let mut sync_payload = serde_json::json!({
        "orderId": actual_order_id,
        "status": status,
        "estimatedTime": estimated_time
    });
    if let Some(reason) = cancellation_reason {
        // Send under both keys so whichever convention the server reads is
        // satisfied (admin-dashboard inspects both shapes).
        if let Some(obj) = sync_payload.as_object_mut() {
            obj.insert(
                "cancellation_reason".to_string(),
                serde_json::Value::String(reason.to_string()),
            );
            obj.insert(
                "cancellationReason".to_string(),
                serde_json::Value::String(reason.to_string()),
            );
            obj.insert(
                "cancelled_at".to_string(),
                serde_json::Value::String(now.to_string()),
            );
        }
    } else if is_cancellation_reactivation {
        if let Some(obj) = sync_payload.as_object_mut() {
            obj.insert("cancellation_reason".to_string(), serde_json::Value::Null);
            obj.insert("cancellationReason".to_string(), serde_json::Value::Null);
            obj.insert("cancelled_at".to_string(), serde_json::Value::Null);
            obj.insert("cancelledAt".to_string(), serde_json::Value::Null);
        }
    }
    enqueue_order_sync_payload(&conn, &actual_order_id, &sync_payload)?;
    Ok(LocalStatusChange::Applied {
        order_id: actual_order_id,
        remote_order_id,
    })
}

#[tauri::command]
pub async fn order_update_status(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_update_status", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_order_update_status_payload(arg0, arg1)?;
        let order_id_raw = payload.order_id;
        let status = normalize_status_for_storage(&payload.status);
        let estimated_time = payload.estimated_time;
        // Only honor cancellation_reason when the transition is actually to
        // cancelled. For other transitions (e.g. complete -> delivered) we never
        // overwrite the existing reason column.
        let cancellation_reason: Option<String> = if status == "cancelled" {
            payload
                .cancellation_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        } else {
            None
        };
        let now = Utc::now().to_rfc3339();

        let (actual_order_id, remote_order_id) = match apply_order_status_locally(
            &db,
            &order_id_raw,
            &status,
            estimated_time,
            cancellation_reason.as_deref(),
            &now,
        )? {
            LocalStatusChange::Blocked(answer) => return Ok(answer),
            LocalStatusChange::Applied {
                order_id,
                remote_order_id,
            } => (order_id, remote_order_id),
        };

        let mut event_payload = serde_json::json!({
            "orderId": actual_order_id,
            "status": status,
            "estimatedTime": estimated_time
        });
        if let Some(reason) = cancellation_reason.as_ref() {
            if let Some(obj) = event_payload.as_object_mut() {
                obj.insert(
                    "cancellationReason".to_string(),
                    serde_json::Value::String(reason.clone()),
                );
            }
        } else if status == "pending" {
            if let Some(obj) = event_payload.as_object_mut() {
                obj.insert("cancellationReason".to_string(), serde_json::Value::Null);
            }
        }
        let _ = app.emit("order_status_updated", event_payload.clone());
        let _ = app.emit("order_realtime_update", event_payload);

        if let Some(remote_order_id) = remote_order_id.as_deref() {
            spawn_immediate_order_status_patch(
                &db,
                build_order_status_patch_body(
                    remote_order_id,
                    &status,
                    estimated_time,
                    cancellation_reason.as_deref(),
                    if status == "cancelled" {
                        Some(now.as_str())
                    } else {
                        None
                    },
                ),
            );
        }

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id
        }))
    })
    .await
}

fn convert_pickup_order_to_delivery_inner(
    db: &db::DbState,
    payload: PickupToDeliveryConversionPayload,
) -> Result<(String, serde_json::Value), String> {
    let PickupToDeliveryConversionPayload {
        order_id,
        customer_id,
        customer_name,
        customer_phone,
        customer_email,
        delivery_address,
        delivery_address_id,
        delivery_city,
        delivery_postal_code,
        delivery_floor,
        delivery_notes,
        name_on_ringer,
        delivery_latitude,
        delivery_longitude,
        delivery_address_fingerprint,
        delivery_zone_id,
        delivery_fee,
        total_amount,
    } = payload;

    let now = chrono::Utc::now().to_rfc3339();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let actual_order_id = resolve_renderer_order_id(&conn, &order_id)?;
    payments::ensure_ecommerce_order_mutation_allowed(&conn, &actual_order_id, None)?;
    let paid_claim:bool=conn.query_row("SELECT LOWER(COALESCE(payment_status,'')) IN ('paid','completed','partial','partially_paid') FROM orders WHERE id=?1",[&actual_order_id],|row|row.get(0)).map_err(|e|e.to_string())?;
    if paid_claim || payments::load_principal_paid_for_order(&conn, &actual_order_id)? > 0.0 {
        return Err("ORDER_EDIT_SETTLEMENT_REQUIRED".into());
    }
    let (expected_version, status): (i64, String) = conn
        .query_row(
            "SELECT COALESCE(remote_version,version,1),status FROM orders WHERE id=?1",
            [&actual_order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let tx = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin pickup to delivery transaction: {e}"))?;

    // W4c dual-write: delivery_fee/total_amount must update their `_cents`
    // siblings too, or the COALESCE-with-real read shim shadows the new
    // REAL values with stale cents.
    let delivery_fee_cents = Cents::round_half_even(delivery_fee).as_i64();
    let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
    tx.execute(
        "UPDATE orders
         SET customer_id = ?1,
             customer_name = ?2,
             customer_phone = ?3,
              customer_email = ?4,
              order_type = 'delivery',
              delivery_address = ?5,
              delivery_address_id = ?6,
              delivery_city = ?7,
              delivery_postal_code = ?8,
              delivery_floor = ?9,
              delivery_notes = ?10,
              name_on_ringer = ?11,
              delivery_latitude = ?12,
              delivery_longitude = ?13,
              delivery_address_fingerprint = ?14,
              delivery_zone_id = ?15,
              delivery_fee = ?16,
              delivery_fee_cents = ?17,
              total_amount = ?18,
              total_amount_cents = ?19,
              driver_id = NULL,
              driver_name = NULL,
              sync_status = 'pending',
              updated_at = ?20
          WHERE id = ?21",
        rusqlite::params![
            customer_id.as_deref(),
            &customer_name,
            &customer_phone,
            customer_email.as_deref(),
            &delivery_address,
            delivery_address_id.as_deref(),
            delivery_city.as_deref(),
            delivery_postal_code.as_deref(),
            delivery_floor.as_deref(),
            delivery_notes.as_deref(),
            name_on_ringer.as_deref(),
            delivery_latitude,
            delivery_longitude,
            delivery_address_fingerprint.as_deref(),
            delivery_zone_id.as_deref(),
            delivery_fee,
            delivery_fee_cents,
            total_amount,
            total_amount_cents,
            &now,
            &actual_order_id,
        ],
    )
    .map_err(|e| format!("convert pickup order to delivery: {e}"))?;
    // The delivery fee is a 13% line of the order's VAT (07/10/2026).
    let stored_vat_cents = tx
        .query_row(
            "SELECT COALESCE(tax_amount_cents, CAST(ROUND(COALESCE(tax_amount, 0) * 100) AS INTEGER))
             FROM orders WHERE id = ?1",
            [&actual_order_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0);
    refreshed_local_order_vat_cents(&tx, &actual_order_id, stored_vat_cents);

    let sync_payload = serde_json::json!({
        "orderId": actual_order_id.clone(),
        "expected_version":expected_version,"client_event_id":uuid::Uuid::new_v4().to_string(),"status":status,
        "customerId": customer_id,
        "customer_id": customer_id,
        "customerName": customer_name,
        "customerEmail": customer_email,
        "customerPhone": customer_phone,
        "orderType": "delivery",
        "deliveryAddress": delivery_address,
        "deliveryAddressId": delivery_address_id,
        "delivery_address_id": delivery_address_id,
        "deliveryCity": delivery_city,
        "deliveryPostalCode": delivery_postal_code,
        "deliveryFloor": delivery_floor,
        "deliveryNotes": delivery_notes,
        "nameOnRinger": name_on_ringer,
        "deliveryLatitude": delivery_latitude,
        "delivery_latitude": delivery_latitude,
        "deliveryLongitude": delivery_longitude,
        "delivery_longitude": delivery_longitude,
        "deliveryAddressFingerprint": delivery_address_fingerprint,
        "delivery_address_fingerprint": delivery_address_fingerprint,
        "deliveryZoneId": delivery_zone_id,
        "delivery_zone_id": delivery_zone_id,
        // W4d-iv additive emission: legacy camelCase floats stay alongside
        // snake_case_cents siblings so admin-dashboard can read either.
        "deliveryFee": delivery_fee,
        "delivery_fee_cents": Cents::round_half_even(delivery_fee).as_i64(),
        "totalAmount": total_amount,
        "total_amount_cents": Cents::round_half_even(total_amount).as_i64()
    });
    enqueue_order_sync_payload(&tx, &actual_order_id, &sync_payload)
        .map_err(|e| format!("enqueue pickup to delivery parity row: {e}"))?;

    tx.commit()
        .map_err(|e| format!("commit pickup to delivery transaction: {e}"))?;

    drop(conn);
    let order_json = sync::get_order_by_id(db, &actual_order_id)?;
    Ok((actual_order_id, order_json))
}

fn require_no_pending_header_edit(conn: &rusqlite::Connection, order: &str) -> Result<(), String> {
    let pending: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1 AND operation='UPDATE')",[order],|r|r.get(0)).map_err(|e|e.to_string())?;
    if pending {
        return Err("ORDER_HEADER_SYNC_REQUIRED".into());
    }
    Ok(())
}

pub(crate) fn update_customer_headers_in_connection(
    conn: &rusqlite::Connection,
    raw: Value,
    preflight: Option<&Value>,
) -> Result<String, String> {
    let parsed = parse_order_update_customer_info_payload(Some(raw.clone()))?;
    let actual = resolve_renderer_order_id(conn, &parsed.order_id)?;
    let scope = crate::table_session_cache::current_scope(conn)?;
    let scoped: bool = conn
        .query_row(
            "SELECT organization_id=?2 AND branch_id=?3 FROM orders WHERE id=?1",
            rusqlite::params![actual, scope.organization, scope.branch],
            |r| r.get::<_, Option<bool>>(0),
        )
        .map_err(|e| e.to_string())?
        .unwrap_or(false);
    if !scoped {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    crate::edit_settlement_recovery::require_original_financial_attempt(conn, &actual, None)?;
    let pending:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE json_valid(data) AND ((table_name='orders' AND record_id=?1 AND json_extract(data,'$.settlement_context.kind')='pos_edit_settlement') OR (table_name IN ('payments','payment_adjustments') AND json_extract(data,'$.parentEditOrderId')=?1)))",[&actual],|row|row.get(0)).map_err(|e|e.to_string())?;
    if pending {
        return Err("ORDER_EDIT_SETTLEMENT_PENDING".into());
    }
    require_no_pending_header_edit(conn, &actual)?;
    let (kind,address,version,status):(String,Option<String>,i64,String)=conn.query_row(
        "SELECT COALESCE(order_type,'pickup'),delivery_address,COALESCE(remote_version,version,1),status FROM orders WHERE id=?1",[&actual],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).map_err(|e|e.to_string())?;
    if kind == "delivery" && parsed.delivery_address.is_empty() {
        return Err("Missing deliveryAddress".into());
    }
    if raw
        .get("expectedVersion")
        .or_else(|| raw.get("expected_version"))
        .and_then(Value::as_i64)
        .is_some_and(|expected| expected != version)
    {
        return Err("ORDER_VERSION_CONFLICT".into());
    }
    crate::order_header_preflight::capture(conn, &actual, &raw)?;
    let wire_version = header_edit_wire_version(conn, &actual, preflight)?;
    let mut headers = serde_json::json!({"customerName":parsed.customer_name,"customerPhone":parsed.customer_phone,"deliveryAddress":parsed.delivery_address});
    for (camel, snake) in [
        ("customerId", "customer_id"),
        ("customerEmail", "customer_email"),
        ("deliveryAddressId", "delivery_address_id"),
        ("deliveryCity", "delivery_city"),
        ("deliveryPostalCode", "delivery_postal_code"),
        ("deliveryFloor", "delivery_floor"),
        ("deliveryNotes", "delivery_notes"),
        ("nameOnRinger", "name_on_ringer"),
        ("deliveryLatitude", "delivery_latitude"),
        ("deliveryLongitude", "delivery_longitude"),
        ("deliveryAddressFingerprint", "delivery_address_fingerprint"),
        ("deliveryZoneId", "delivery_zone_id"),
    ] {
        if let Some(value) = raw.get(camel).or_else(|| raw.get(snake)) {
            headers[camel] = value.clone();
        }
    }
    // The editor corrects the order's own customer; it never re-links one. A
    // request that names no customer keeps the order's recorded link, so the
    // server is never asked to create a customer for a phone that already
    // belongs to this one (06/10/2026: PATCH /api/pos/orders refused it as
    // "select it explicitly" every two minutes and the queued row held the
    // Z). An explicit null still clears the link; a local id is never sent.
    if headers.get("customerId").is_none() {
        let stored: Option<String> = conn
            .query_row(
                "SELECT customer_id FROM orders WHERE id=?1",
                [&actual],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if let Some(id) = stored
            .map(|id| id.trim().to_string())
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        {
            headers["customerId"] = Value::String(id);
        }
    }
    if address.as_deref().unwrap_or("").trim() != parsed.delivery_address {
        // An edited textual address must not retain another saved address's ID/location.
        for key in [
            "deliveryCity",
            "deliveryAddressId",
            "deliveryLatitude",
            "deliveryLongitude",
            "deliveryAddressFingerprint",
            "deliveryZoneId",
        ] {
            if headers.get(key).is_none() {
                headers[key] = Value::Null;
            }
        }
    }
    let updates: EditSettlementOrderUpdatesPayload =
        serde_json::from_value(headers).map_err(|e| e.to_string())?;
    let now = Utc::now().to_rfc3339();
    let tx = crate::db::immediate_transaction(&conn).map_err(|e| e.to_string())?;
    apply_edit_settlement_order_updates(&tx, &actual, &updates, &now)?;
    let event = value_str(&raw, &["clientEventId", "client_event_id"])
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut queue = serde_json::json!({"orderId":actual,"organization_id":scope.organization,"status":status,"expected_version":wire_version,"client_event_id":event});
    if let Some(proof) = preflight {
        queue["header_edit_original"] = proof.clone();
    } else if wire_version.is_none() {
        queue["base_before_create"] = Value::Bool(true);
    }
    queue
        .as_object_mut()
        .unwrap()
        .extend(edit_header_wire_fields(Some(&updates))?);
    let evidence = serde_json::json!({"request":raw,"orderId":actual,"organizationId":scope.organization,"branchId":scope.branch,"terminalId":scope.terminal,"originalProof":preflight});
    tx.execute("INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,success,payload_json,created_at) VALUES(?1,'order_customer_header_edit','ORDER_HEADER_CORRECTION','order',?2,?2,1,?3,?4)",rusqlite::params![format!("order-customer-header:{event}"),actual,evidence.to_string(),now]).map_err(|e|e.to_string())?;
    enqueue_order_sync_payload(&tx, &actual, &queue)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(actual)
}

fn header_edit_wire_version(
    conn: &rusqlite::Connection,
    order: &str,
    proof: Option<&Value>,
) -> Result<Option<i64>, String> {
    if let Some(proof) = proof {
        return crate::order_header_preflight::verify_local(conn, order, proof).map(Some);
    }
    let remote: Option<String> = conn
        .query_row(
            "SELECT NULLIF(TRIM(supabase_id),'') FROM orders WHERE id=?1",
            [order],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if remote.is_some() {
        return Err("EDIT_CANONICAL_PREFLIGHT_REQUIRED".into());
    }
    // Before the create answers, no canonical revision exists on this till.
    // Its acknowledgement binds this edit; the local counter is never sent.
    Ok(None)
}

/// The fresh canonical revision for a header correction. A difference the
/// server's snapshot explains without money (other headers, notes) is adopted
/// while nothing of the order waits to be sent, and the original is captured
/// again (Tomikro 25–26/10/2026: "refresh" never re-read the server).
async fn prepare_header_edit_preflight_detailed(
    db: &db::DbState,
    order: &str,
    request: &Value,
) -> Result<Option<Value>, EditRefusal> {
    let original = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::order_header_preflight::capture(&conn, order, request)?
    };
    let Some(remote) = crate::order_header_preflight::remote_id(&original)? else {
        return Ok(None);
    };
    let answer = crate::admin_fetch_detailed(
        Some(db),
        &format!("/api/pos/orders/sync?order_id={remote}"),
        "GET",
        None,
    )
    .await;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            return Ok(Some(crate::order_header_preflight::offline(
                &conn, order, &original, &error,
            )?))
        }
    };
    match crate::order_header_preflight::verify_detailed(&conn, order, &original, &answer) {
        Err(refusal) if refusal.code == "EDIT_CANONICAL_ORIGINAL_CHANGED" => {
            let canonical = crate::order_header_preflight::exact_order(&answer)?;
            let drifts = crate::order_header_preflight::drift(&original, canonical)?;
            if drifts.is_empty()
                || !drifts.iter().all(|(_, adoptable)| *adoptable)
                || crate::edit_settlement_recovery::order_has_local_queue(&conn, order)?
            {
                return Err(refusal);
            }
            let captured = crate::terminal_helpers::TerminalScopeSnapshot::capture(&conn)?;
            crate::edit_settlement_recovery::adopt_canonical_order_scoped(
                &conn,
                order,
                canonical,
                crate::edit_settlement_recovery::AdoptMode::NonMoney,
                Some(&captured),
            )?;
            let recaptured = crate::order_header_preflight::capture(&conn, order, &Value::Null)?;
            crate::order_header_preflight::verify_detailed(&conn, order, &recaptured, &answer)
                .map(Some)
        }
        other => other.map(Some),
    }
}

#[tauri::command]
pub async fn order_update_customer_info(
    arg0: Option<Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    let db: &db::DbState = &db;
    let app: &tauri::AppHandle = &app;
    let result: Result<Value, EditRefusal> = async move {
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        let raw = arg0.unwrap_or_else(|| serde_json::json!({}));
        let actual = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            resolve_renderer_order_id(
                &conn,
                &parse_order_update_customer_info_payload(Some(raw.clone()))?.order_id,
            )?
        };
        let preflight = prepare_header_edit_preflight_detailed(&db, &actual, &raw).await?;
        let actual = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            update_customer_headers_in_connection(&conn, raw, preflight.as_ref())?
        };
        if let Ok(order) = sync::get_order_by_id(&db, &actual) {
            let _ = app.emit("order_realtime_update", order);
        }
        Ok(serde_json::json!({"success":true,"orderId":actual}))
    }
    .await;
    if let Err(refusal) = &result {
        crate::edit_settlement_recovery::log_edit_refusal("customer_details", refusal);
    }
    result.map_err(|refusal| refusal.code)
}

#[tauri::command]
pub async fn order_convert_pickup_to_delivery(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_convert_pickup_to_delivery", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_pickup_to_delivery_conversion_payload(arg0)?;
        let (actual_order_id, order_json) = convert_pickup_order_to_delivery_inner(&db, payload)?;

        let _ = app.emit("order_realtime_update", order_json.clone());

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id,
            "data": order_json
        }))
    })
    .await
}

fn ensure_full_order_item_replacement_safe(
    conn: &rusqlite::Connection,
    order_id: &str,
    expected_version: Option<i64>,
    requested_session: Option<&str>,
    append_items: Option<&[Value]>,
    requested_table: Option<&str>,
) -> Result<(), String> {
    if room_charge_is_unconfirmed(conn, order_id)? {
        return Err("FOLIO_CHARGE_RECONCILIATION_REQUIRED: synchronize the room charge before changing its items.".to_string());
    }
    let balance = payments::load_order_payment_balance_snapshot(conn, order_id)?;
    let (payment_status,remote_id,session_id,table_id,items_json,version):(String,Option<String>,Option<String>,Option<String>,String,i64)=conn.query_row(
        "SELECT COALESCE(payment_status,'pending'),NULLIF(TRIM(supabase_id),''),NULLIF(TRIM(table_session_id),''),
        NULLIF(TRIM(table_id),''),COALESCE(items,'[]'),COALESCE(remote_version,version,1) FROM orders WHERE id=?1",
        rusqlite::params![order_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)))
        .map_err(|error|format!("Read order edit scope: {error}"))?;
    let scoped_append = remote_id.is_some()
        && session_id.is_some()
        && requested_session.is_some()
        && append_items.is_some_and(|items| is_table_append_only(&items_json, items));
    if !scoped_append
        && (balance.net_paid > 0.005
            || balance.completed_payment_count > 0
            || matches!(
                payment_status.trim().to_ascii_lowercase().as_str(),
                "paid" | "completed" | "partial" | "partially_paid"
            ))
    {
        return Err("Paid order item changes require the settlement/refund workflow.".into());
    }
    if remote_id.is_some() && expected_version.filter(|v| *v >= 1).is_none() {
        return Err(
            "Refresh the order before editing; its original server version is required.".into(),
        );
    }
    if let Some(expected) = expected_version {
        if expected != version {
            return Err("Order changed since editing began. Refresh before saving.".into());
        }
    }
    if table_id.is_none() && session_id.is_none() {
        return Ok(());
    }
    // The only reconstructible local scope is a new, unsynced, unsplit order.
    if remote_id.is_none()
        && session_id
            .as_deref()
            .map_or(true, |id| id.starts_with("local-table-session:"))
    {
        return Ok(());
    }
    let session_id = requested_session
        .ok_or("An exact table check is required before replacing table order items.")?;
    let remote_id = remote_id.ok_or("Sync the table order before changing a server check.")?;
    let table_id = requested_table
        .map(str::to_string)
        .or(table_id)
        .ok_or("Table order ownership is unavailable; refresh before editing.")?;
    let cached = crate::table_session_cache::load(
        conn,
        &serde_json::json!({"sessionId":session_id,"orderId":remote_id,"tableId":table_id}),
    )?;
    let session = &cached["session"];
    if session.pointer("/order/version").and_then(Value::as_i64) != expected_version {
        return Err("Saved table check version changed. Refresh before editing.".into());
    }
    if scoped_append {
        return Ok(());
    }
    ensure_snapshot_has_complete_unpaid_order(session, &items_json, &remote_id)
}

// This only admits a remote atomic append. Local replacement and ordinary paid
// settlement retain their guards; the server rechecks all recorded line fields.
fn is_table_append_only(original_json: &str, items: &[Value]) -> bool {
    let Ok(original) = serde_json::from_str::<Vec<Value>>(original_json) else {
        return false;
    };
    if original.is_empty() {
        return false;
    }
    let next: Vec<Value> = items.iter().map(canonical_item_edit_payload).collect();
    let mut ids = HashSet::new();
    for line in &next {
        if let Some(id) = line.get("id").and_then(Value::as_str) {
            if !ids.insert(id) {
                return false;
            }
        }
    }
    original.iter().map(canonical_item_edit_payload).all(|old| {
        let Some(id) = old.get("id").and_then(Value::as_str) else {
            return false;
        };
        let Some(line) = next
            .iter()
            .find(|line| line.get("id").and_then(Value::as_str) == Some(id))
        else {
            return false;
        };
        let quantity = value_f64(line, &["quantity"]).unwrap_or(-1.0);
        quantity.is_finite()
            && quantity >= value_f64(&old, &["quantity"]).unwrap_or(f64::INFINITY)
            && line.get("menu_item_id") == old.get("menu_item_id")
            && line.get("retail_product_id") == old.get("retail_product_id")
            && line.get("unit_price") == old.get("unit_price")
    })
}

fn ensure_snapshot_has_complete_unpaid_order(
    session: &Value,
    canonical_items_json: &str,
    remote_id: &str,
) -> Result<(), String> {
    let blocked =
        "Split, transferred, merged or paid checks require the canonical order-edit workflow.";
    let money_or_quantity = |value: Option<&Value>| {
        value
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.parse::<f64>().ok())
            })
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or(blocked)
    };
    if money_or_quantity(session.pointer("/balance/paid_total"))? > 0.005
        || session
            .pointer("/metadata/created_by_transfer_from_session_id")
            .is_some()
        || session
            .pointer("/metadata/merged_session_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| !ids.is_empty())
    {
        return Err(blocked.into());
    }
    let allocations = session
        .get("items")
        .and_then(Value::as_array)
        .ok_or(blocked)?;
    for allocation in allocations {
        // Independent-parent transfers create a new canonical line owned in
        // full by this parent. Its provenance is history, not a shared claim.
        // Legacy same-parent transfers still need the scoped editing route.
        let independent_incoming = allocation
            .pointer("/metadata/transferred_from_order_id")
            .and_then(Value::as_str)
            .is_some_and(|id| id != remote_id && uuid::Uuid::parse_str(id).is_ok())
            && allocation
                .pointer("/metadata/transferred_from_order_item_id")
                .and_then(Value::as_str)
                .is_some_and(|id| {
                    uuid::Uuid::parse_str(id).is_ok()
                        && allocation.get("order_item_id").and_then(Value::as_str) != Some(id)
                })
            && allocation
                .get("transferred_from_item_id")
                .map_or(true, Value::is_null)
            && allocation
                .get("transferred_to_session_id")
                .map_or(true, Value::is_null);
        if money_or_quantity(allocation.get("paid_quantity"))? > 0.0005
            || matches!(
                allocation.get("status").and_then(Value::as_str),
                Some("transferred" | "voided")
            )
            || allocation
                .get("order_id")
                .and_then(Value::as_str)
                .is_some_and(|id| id != remote_id)
            || (!independent_incoming
                && allocation
                    .pointer("/metadata/transferred_from_session_id")
                    .is_some())
            || allocation
                .pointer("/metadata/transferred_to_session_id")
                .is_some()
        {
            return Err(blocked.into());
        }
    }
    let canonical: Vec<Value> = serde_json::from_str(canonical_items_json).map_err(|_| blocked)?;
    let shown = session
        .pointer("/order/order_items")
        .and_then(Value::as_array)
        .ok_or(blocked)?;
    if canonical.len() != shown.len() {
        return Err(blocked.into());
    }
    let identities = |item: &Value| -> [Option<String>; 4] {
        ["source_order_item_id", "order_item_id", "id", "item_id"].map(|key| {
            item.get(key)
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
    };
    let mut matched = HashSet::new();
    for line in shown {
        let identity = identities(line);
        let Some((index, _)) = canonical.iter().enumerate().find(|(index, item)| {
            !matched.contains(index)
                && identities(item)
                    .iter()
                    .flatten()
                    .any(|id| identity.iter().flatten().any(|candidate| id == candidate))
                && (value_f64(item, &["quantity"]).unwrap_or(0.0)
                    - value_f64(line, &["quantity"]).unwrap_or(-1.0))
                .abs()
                    < 0.0005
        }) else {
            return Err(blocked.into());
        };
        matched.insert(index);
    }
    Ok(())
}

fn is_metadata_only_item_edit(
    conn: &rusqlite::Connection,
    order: &str,
    items: &[Value],
    updates: Option<&EditSettlementOrderUpdatesPayload>,
    financials: Option<&EditSettlementFinancialsPayload>,
) -> Result<bool, String> {
    let (raw,kind,total,subtotal,fee,discount,tip,percentage):(String,String,f64,f64,f64,f64,f64,f64)=conn.query_row(
        "SELECT items,COALESCE(order_type,'pickup'),COALESCE(total_amount,0),COALESCE(subtotal,total_amount,0),COALESCE(delivery_fee,0),COALESCE(discount_amount,0),COALESCE(tip_amount,0),COALESCE(discount_percentage,0) FROM orders WHERE id=?1",[order],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?))).map_err(|e|e.to_string())?;
    if updates.is_some_and(|u| {
        u.order_type.as_ref().is_some_and(|v| v != &kind)
            || u.driver_id.is_some()
            || u.driver_name.is_some()
            || u.table_number.is_some()
            || u.waiter_id.is_some()
    }) {
        return Ok(false);
    }
    // The VAT is not compared: it is derived from the lines and money that
    // are (07/10/2026, as the canonical preflight since 01401badc). The till
    // now stores the computed VAT while the renderer still sends its own
    // single-rate figure, which must not turn a header edit into a paid edit.
    if let Some(f) = financials {
        if [
            (f.total_amount, total),
            (f.subtotal, subtotal),
            (f.delivery_fee, fee),
            (f.discount_amount, discount),
            (f.tip_amount, tip),
            (f.discount_percentage, percentage),
        ]
        .iter()
        .any(|(next, old)| {
            next.is_some_and(|next| Cents::round_half_even(next) != Cents::round_half_even(*old))
        }) {
            return Ok(false);
        }
    }
    let before: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let merged =
        merge_order_item_customizations(before.as_array().ok_or("Invalid original items")?, items)?;
    let normalized: Vec<Value> = merged.iter().map(canonical_item_edit_payload).collect();
    Ok(
        match (
            crate::edit_settlement_recovery::items(&before),
            crate::edit_settlement_recovery::items(&serde_json::json!(normalized)),
        ) {
            (Ok(before), Ok(after)) => before == after,
            _ => false,
        },
    )
}

fn try_metadata_only_item_edit(
    conn: &rusqlite::Connection,
    payload: &OrderUpdateItemsPayload,
    request: &Value,
    preflight: Option<&Value>,
) -> Result<Option<String>, String> {
    let actual = resolve_renderer_order_id(conn, &payload.order_id)?;
    let Some(event) = payload.client_event_id.as_deref() else {
        return Ok(None);
    };
    if crate::table_session_cache::existing_item_edit_attempt(conn, &actual, event)?.is_some() {
        return Ok(None);
    }
    let audit_id = format!("order-header-edit:{event}");
    let prior:Option<String>=conn.query_row("SELECT payload_json FROM recovery_action_log WHERE id=?1 AND action_id='order_header_edit'",[&audit_id],|r|r.get(0)).optional().map_err(|e|e.to_string())?;
    if let Some(prior) = prior {
        let prior: Value = serde_json::from_str(&prior).map_err(|e| e.to_string())?;
        let scope = crate::table_session_cache::current_scope(conn)?;
        if prior["request"] != *request
            || prior["orderId"] != actual
            || prior["organizationId"] != scope.organization
            || prior["branchId"] != scope.branch
            || prior["terminalId"] != scope.terminal
        {
            return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
        }
        return Ok(Some(actual));
    }
    if !is_metadata_only_item_edit(
        conn,
        &actual,
        &payload.items,
        payload.order_updates.as_ref(),
        payload.financials.as_ref(),
    )? {
        return Ok(None);
    }
    let scope = crate::table_session_cache::current_scope(conn)?;
    let (organization,branch,version,status):(Option<String>,Option<String>,i64,String)=conn.query_row("SELECT organization_id,branch_id,COALESCE(remote_version,version,1),status FROM orders WHERE id=?1",[&actual],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).map_err(|e|e.to_string())?;
    if organization.as_deref() != Some(&scope.organization)
        || branch.as_deref() != Some(&scope.branch)
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    if payload.expected_version != Some(version) {
        return Err("ORDER_VERSION_CONFLICT".into());
    }
    crate::edit_settlement_recovery::require_original_financial_attempt(conn, &actual, None)?;
    let pending:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE json_valid(data) AND ((table_name='orders' AND record_id=?1 AND json_extract(data,'$.settlement_context.kind')='pos_edit_settlement') OR (table_name IN ('payments','payment_adjustments') AND json_extract(data,'$.parentEditOrderId')=?1)))",[&actual],|r|r.get(0)).map_err(|e|e.to_string())?;
    if pending {
        return Err("ORDER_EDIT_SETTLEMENT_PENDING".into());
    }
    require_no_pending_header_edit(conn, &actual)?;
    crate::order_header_preflight::capture(conn, &actual, request)?;
    let wire_version = header_edit_wire_version(conn, &actual, preflight)?;
    let tx = crate::db::immediate_transaction(&conn).map_err(|e| e.to_string())?;
    let now = Utc::now().to_rfc3339();
    let mut queue = serde_json::json!({"orderId":actual,"organization_id":scope.organization,"client_event_id":event,"expected_version":wire_version,"status":status});
    if let Some(proof) = preflight {
        queue["header_edit_original"] = proof.clone();
    } else if wire_version.is_none() {
        queue["base_before_create"] = Value::Bool(true);
    }
    if let Some(updates) = payload.order_updates.as_ref() {
        apply_edit_settlement_order_updates(&tx, &actual, updates, &now)?;
        queue
            .as_object_mut()
            .unwrap()
            .extend(edit_header_wire_fields(Some(updates))?);
    }
    if let Some(notes) = payload.order_notes.as_ref() {
        tx.execute(
            "UPDATE orders SET notes=?1,sync_status='pending',updated_at=?2 WHERE id=?3",
            rusqlite::params![notes, now, actual],
        )
        .map_err(|e| e.to_string())?;
        queue["notes"] = serde_json::json!(notes);
        let kitchen: Option<String> = tx
            .query_row(
                "SELECT special_instructions FROM orders WHERE id=?1",
                [&actual],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        queue["special_instructions"] = serde_json::json!(kitchen);
    }
    enqueue_order_sync_payload(&tx, &actual, &queue)?;
    let evidence = serde_json::json!({"request":request,"orderId":actual,"organizationId":scope.organization,"branchId":scope.branch,"terminalId":scope.terminal,"originalProof":preflight});
    tx.execute("INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,success,payload_json,created_at) VALUES(?1,'order_header_edit','ORDER_HEADER_CORRECTION','order',?2,?2,1,?3,?4)",rusqlite::params![audit_id,actual,evidence.to_string(),now]).map_err(|e|e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(actual))
}

fn validate_item_edit_ack(
    answer: &Value,
    request: &Value,
    expected_version: Option<i64>,
) -> Result<(), String> {
    let canonical = answer
        .get("data")
        .filter(|order| order.get("id") == request.get("id"))
        .ok_or("Canonical order edit response has no matching order")?;
    if canonical
        .get("order_items")
        .or_else(|| canonical.get("items"))
        .and_then(Value::as_array)
        .is_none()
        || canonical
            .get("version")
            .and_then(Value::as_i64)
            .is_none_or(|version| version < expected_version.unwrap_or(1))
    {
        return Err("Canonical order edit response has no complete item/version snapshot".into());
    }
    Ok(())
}

fn metadata_item_edit_candidate(
    conn: &rusqlite::Connection,
    payload: &OrderUpdateItemsPayload,
) -> Result<Option<String>, String> {
    let actual = resolve_renderer_order_id(conn, &payload.order_id)?;
    // A canonical pull may already contain this edit. Its retained original
    // still owns acknowledgement; never reclassify it as a new header edit.
    if let Some(event) = payload.client_event_id.as_deref() {
        if crate::table_session_cache::existing_item_edit_attempt(conn, &actual, event)?.is_some() {
            return Ok(None);
        }
    }
    let prior=payload.client_event_id.as_ref().is_some_and(|event| conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_action_log WHERE id=?1 AND action_id='order_header_edit')",[format!("order-header-edit:{event}")],|r|r.get::<_,bool>(0)).unwrap_or(false));
    if !prior
        && payload.client_event_id.is_some()
        && is_metadata_only_item_edit(
            conn,
            &actual,
            &payload.items,
            payload.order_updates.as_ref(),
            payload.financials.as_ref(),
        )?
    {
        Ok(Some(actual))
    } else {
        Ok(None)
    }
}

#[tauri::command]
pub async fn order_update_items(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let db: &db::DbState = &db;
    let app: &tauri::AppHandle = &app;
    let result: Result<serde_json::Value, EditRefusal> = async move {
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        let request = merge_order_update_items_payload(arg0, arg1);
        let payload = parse_order_update_items_payload(Some(request.clone()), None)?;
        let header_candidate = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            metadata_item_edit_candidate(&conn, &payload)?
        };
        let header_preflight = if let Some(order) = header_candidate {
            let cached = {
                let conn = db.conn.lock().map_err(|e| e.to_string())?;
                crate::order_header_preflight::remembered(
                    &conn,
                    &order,
                    payload.client_event_id.as_deref().unwrap(),
                    &request,
                )?
            };
            if cached.is_some() {
                cached
            } else {
                prepare_header_edit_preflight_detailed(&db, &order, &request).await?
            }
        } else {
            None
        };
        let metadata = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            try_metadata_only_item_edit(&conn, &payload, &request, header_preflight.as_ref())?
        };
        if let Some(order) = metadata {
            if let Ok(snapshot) = sync::get_order_by_id(&db, &order) {
                let _ = app.emit("order_realtime_update", snapshot);
            }
            return Ok(serde_json::json!({"success":true,"orderId":order}));
        }
        let order_id_raw = payload.order_id;
        let items = payload.items;
        let notes = payload.order_notes;
        let order_updates = payload.order_updates;
        let financials = payload.financials;
        let header_fields = edit_header_wire_fields(order_updates.as_ref())?;
        let expected_version = payload.expected_version;
        let table_session_id = payload.table_session_id;
        let requested_table_id = value_str(&request, &["tableId", "table_id"]);
        let client_event_id = payload
            .client_event_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let now = Utc::now().to_rfc3339();

        let (resolved_order_id, remote_edit_request) = {
            let conn = db.conn.lock().map_err(|error| error.to_string())?;
            let actual = resolve_renderer_order_id(&conn, &order_id_raw)?;
            let has_remote: bool = conn
                .query_row(
                    "SELECT NULLIF(TRIM(supabase_id),'') IS NOT NULL FROM orders WHERE id=?1",
                    [&actual],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            let original = if has_remote {
                crate::table_session_cache::existing_item_edit_attempt(
                    &conn,
                    &actual,
                    &client_event_id,
                )?
            } else {
                None
            };
            if let Some(original) = original {
                ensure_original_item_edit_intent(
                    &original,
                    &items,
                    notes.as_deref(),
                    expected_version,
                    table_session_id.as_deref(),
                )?;
                for (_, key) in crate::edit_settlement_recovery::EDIT_HEADER_FIELDS {
                    if original.get(*key) != header_fields.get(*key) {
                        return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
                    }
                }
                for (key, value) in [
                    (
                        "total_amount",
                        financials.as_ref().and_then(|f| f.total_amount),
                    ),
                    ("subtotal", financials.as_ref().and_then(|f| f.subtotal)),
                    (
                        "delivery_fee",
                        financials.as_ref().and_then(|f| f.delivery_fee),
                    ),
                ] {
                    if original.get(key).and_then(Value::as_f64) != value {
                        return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
                    }
                }
                crate::table_attempt_recovery::remember_item(&conn, &actual, &original)?;
                (actual, Some(original))
            } else {
                ensure_full_order_item_replacement_safe(
                    &conn,
                    &actual,
                    expected_version,
                    table_session_id.as_deref(),
                    Some(&items),
                    requested_table_id.as_deref(),
                )?;
                let (remote,status,table,guests):(Option<String>,String,Option<String>,Option<i64>)=conn.query_row(
                "SELECT NULLIF(TRIM(supabase_id),''),status,table_id,guest_count FROM orders WHERE id=?1",
                rusqlite::params![actual],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))
                .map_err(|error|format!("Read canonical order edit identity: {error}"))?;
                let request = if let Some(remote) = remote {
                    let merged = merge_existing_order_item_customizations(&conn, &actual, &items)?;
                    let canonical_items: Vec<Value> =
                        merged.iter().map(canonical_item_edit_payload).collect();
                    let mut body = serde_json::json!({"id":remote,"status":status,"items":canonical_items,
                    "expected_version":expected_version,"table_id":requested_table_id.as_ref().or(table.as_ref()),"table_session_id":table_session_id,
                    "guest_count":guests,"client_event_id":client_event_id});
                    if let Some(notes) = &notes {
                        body["special_instructions"] = serde_json::json!(notes);
                    }
                    body.as_object_mut().unwrap().extend(header_fields.clone());
                    if let Some(financials) = &financials {
                        for (key, value) in [
                            ("total_amount", financials.total_amount),
                            ("subtotal", financials.subtotal),
                            ("delivery_fee", financials.delivery_fee),
                        ] {
                            if let Some(value) = value {
                                body[key] = serde_json::json!(value);
                            }
                        }
                    }
                    crate::table_session_cache::item_edit_attempt(&conn, &actual, &mut body)?;
                    Some(body)
                } else {
                    None
                };
                (actual, request)
            }
        };
        if let Some(request) = remote_edit_request {
            // A remote denial or uncertain transport leaves the old local totals
            // intact. The durable immutable attempt permits exact replay later.
            let answer = crate::admin_fetch_detailed(
                Some(&db),
                "/api/pos/orders",
                "PATCH",
                Some(request.clone()),
            )
            .await
            .map_err(|error| {
                format!(
                    "Order edit was not confirmed. Reconnect and retry the original change: {error}"
                )
            })?;
            validate_item_edit_ack(&answer, &request, expected_version)?;
            let scoped_session = crate::table_attempt_recovery::confirm_foreground_item(
                &db,
                &resolved_order_id,
                &request,
            )
            .await?;
            if let Ok(order_json) = sync::get_order_by_id(&db, &resolved_order_id) {
                let _ = app.emit("order_realtime_update", order_json);
            }
            return Ok(
                serde_json::json!({"success":true,"orderId":resolved_order_id,"data":answer,"session":scoped_session}),
            );
        }

        let actual_order_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let transaction = crate::db::immediate_transaction(&conn)
                .map_err(|error| format!("Begin durable order item edit: {error}"))?;
            let actual_order_id = resolve_renderer_order_id(&conn, &order_id_raw)?;
            payments::ensure_ecommerce_order_mutation_allowed(&conn, &actual_order_id, None)?;
            ensure_full_order_item_replacement_safe(
                &conn,
                &actual_order_id,
                expected_version,
                table_session_id.as_deref(),
                None,
                None,
            )?;
            let queued_base_version: i64 = conn
                .query_row(
                    "SELECT COALESCE(version,1) FROM orders WHERE id=?1",
                    rusqlite::params![actual_order_id],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let merged_items =
                merge_existing_order_item_customizations(&conn, &actual_order_id, &items)?;
            let (derived_total, derived_subtotal) =
                derive_next_order_totals(&conn, &actual_order_id, &merged_items)?;
            let total = financials
                .as_ref()
                .and_then(|f| f.total_amount)
                .unwrap_or(derived_total);
            let subtotal = financials
                .as_ref()
                .and_then(|f| f.subtotal)
                .unwrap_or(derived_subtotal);
            if let Some(updates) = &order_updates {
                apply_edit_settlement_order_updates(&conn, &actual_order_id, updates, &now)?;
            }
            update_order_items_in_connection(
                &conn,
                &actual_order_id,
                &merged_items,
                notes.as_deref(),
                total,
                subtotal,
                &now,
            )?;
            apply_edit_settlement_financial_adjustments(
                &conn,
                &actual_order_id,
                financials.as_ref(),
                &now,
            )?;
            refresh_edited_order_vat(&conn, &actual_order_id, financials.as_ref());
            let status: String = conn
                .query_row(
                    "SELECT status FROM orders WHERE id=?1",
                    [&actual_order_id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            let mut sync_payload = serde_json::json!({
                "status":status, "totalAmount":total, "subtotal":subtotal,
                "orderId": actual_order_id,
                "items": merged_items,
                "orderNotes": notes,
                "expected_version": expected_version.unwrap_or(queued_base_version),
                "table_session_id": table_session_id,
                "client_event_id": client_event_id
            });
            sync_payload.as_object_mut().unwrap().extend(header_fields);
            sync_payload
                .as_object_mut()
                .unwrap()
                .extend(edit_settlement_financial_sync_fields(
                    financials.as_ref(),
                    subtotal,
                ));
            enqueue_order_sync_payload(&conn, &actual_order_id, &sync_payload)?;
            transaction
                .commit()
                .map_err(|error| format!("Commit durable order item edit: {error}"))?;
            actual_order_id
        };

        if let Ok(order_json) = sync::get_order_by_id(&db, &actual_order_id) {
            let _ = app.emit("order_realtime_update", order_json);
        }

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id
        }))
    }
    .await;
    if let Err(refusal) = &result {
        crate::edit_settlement_recovery::log_edit_refusal("items", refusal);
    }
    result.map_err(|refusal| refusal.code)
}

fn ensure_original_item_edit_intent(
    original: &Value,
    items: &[Value],
    notes: Option<&str>,
    version: Option<i64>,
    session: Option<&str>,
) -> Result<(), String> {
    let saved = original
        .get("items")
        .and_then(Value::as_array)
        .ok_or("Original edit items are unavailable")?;
    let merged = merge_order_item_customizations(saved, items)?;
    let canonical: Vec<Value> = merged.iter().map(canonical_item_edit_payload).collect();
    if original.get("expected_version").and_then(Value::as_i64) != version
        || original.get("table_session_id").and_then(Value::as_str) != session
        || original.get("special_instructions").and_then(Value::as_str) != notes
        || canonical != *saved
    {
        return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
    }
    Ok(())
}

fn canonical_item_edit_payload(item: &Value) -> Value {
    let mut normalized = item.clone();
    let canonical_id = value_str(
        item,
        &[
            "source_order_item_id",
            "sourceOrderItemId",
            "order_item_id",
            "orderItemId",
            "id",
        ],
    )
    .filter(|id| uuid::Uuid::parse_str(id).is_ok());
    if let Some(id) = canonical_id {
        normalized["id"] = serde_json::json!(id);
    } else if let Some(object) = normalized.as_object_mut() {
        object.remove("id");
    }
    normalized["menu_item_id"] = value_str(item, &["menu_item_id", "menuItemId"])
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(Value::String)
        .unwrap_or(Value::Null);
    normalized["quantity"] = serde_json::json!(value_f64(item, &["quantity"]).unwrap_or(0.0));
    normalized["unit_price"] =
        serde_json::json!(value_f64(item, &["unit_price", "unitPrice", "price"]).unwrap_or(0.0));
    if let Some(original) = value_f64(item, &["original_unit_price", "originalUnitPrice"]) {
        normalized["original_unit_price"] = serde_json::json!(original);
    }
    normalized
}

#[cfg(test)]
mod table_item_scope_guard_tests {
    use super::*;
    #[test]
    fn retained_edit_ack_accepts_the_api_items_relation_without_rebasing_the_original() {
        let request = serde_json::json!({"id":"original-order","expected_version":5});
        let answer = serde_json::json!({"success":true,"data":{"id":"original-order","version":7,"items":[{"id":"original-line","quantity":1,"unit_price":24,"total_price":24}],"edit_replayed":true,"edit_event_version":7}});
        validate_item_edit_ack(&answer, &request, Some(5))
            .expect("the full canonical API items relation confirms the exact original");
    }

    #[test]
    fn retained_edit_ack_refuses_incomplete_wrong_and_malformed_relations() {
        let request = serde_json::json!({"id":"original-order"});
        let good = serde_json::json!({"success":true,"data":{"id":"original-order","version":7,"order_items":[]}});
        assert!(validate_item_edit_ack(&good, &request, Some(5)).is_ok());
        for change in [
            serde_json::json!({"id":"other"}),
            serde_json::json!({"version":4}),
            serde_json::json!({"version":null}),
            serde_json::json!({"order_items":null,"items":[]}),
            serde_json::json!({"order_items":{},"items":[]}),
        ] {
            let mut answer = good.clone();
            answer["data"]
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            assert!(
                validate_item_edit_ack(&answer, &request, Some(5)).is_err(),
                "{answer}"
            );
        }
        let missing =
            serde_json::json!({"success":true,"data":{"id":"original-order","version":7}});
        assert!(validate_item_edit_ack(&missing, &request, Some(5)).is_err());
    }

    #[test]
    fn scoped_append_keeps_originals_and_allows_a_new_round_only() {
        let id = "11111111-1111-4111-8111-111111111111";
        let original = serde_json::json!([{"id":id,"quantity":2,"unit_price":7}]);
        let old = original[0].clone();
        assert!(is_table_append_only(
            &original.to_string(),
            &[
                old.clone(),
                serde_json::json!({"quantity":1,"unit_price":10.5})
            ]
        ));
        assert!(is_table_append_only(
            &original.to_string(),
            &[serde_json::json!({"id":id,"quantity":3,"unit_price":7})]
        ));
        assert!(!is_table_append_only(&original.to_string(), &[]));
        assert!(!is_table_append_only(
            &original.to_string(),
            &[serde_json::json!({"id":id,"quantity":1,"unit_price":7})]
        ));
        assert!(!is_table_append_only(
            &original.to_string(),
            &[serde_json::json!({"id":id,"quantity":2,"unit_price":8})]
        ));
        assert!(!is_table_append_only(
            &original.to_string(),
            &[old.clone(), old]
        ));
    }
    fn snapshot(quantity: f64) -> Value {
        serde_json::json!({
            "balance":{"paid_total":0},"order":{"order_items":[{"id":"line","quantity":quantity}]},
            "items":[{"order_id":"parent","order_item_id":"line","quantity":quantity,"paid_quantity":0,"status":"open"}]
        })
    }
    #[test]
    fn rejects_partial_parent_replacement_and_paid_or_transferred_scopes() {
        let parent = r#"[{"id":"line","quantity":3}]"#;
        assert!(
            ensure_snapshot_has_complete_unpaid_order(&snapshot(1.0), parent, "parent").is_err()
        );
        assert!(
            ensure_snapshot_has_complete_unpaid_order(&snapshot(3.0), parent, "parent").is_ok()
        );
        let mut claimed = snapshot(3.0);
        claimed["balance"]["paid_total"] = serde_json::json!("10");
        assert!(ensure_snapshot_has_complete_unpaid_order(&claimed, parent, "parent").is_err());
        let mut paid = snapshot(3.0);
        paid["items"][0]["paid_quantity"] = serde_json::json!(1);
        assert!(ensure_snapshot_has_complete_unpaid_order(&paid, parent, "parent").is_err());
        let mut transferred = snapshot(3.0);
        transferred["items"][0]["status"] = serde_json::json!("transferred");
        assert!(ensure_snapshot_has_complete_unpaid_order(&transferred, parent, "parent").is_err());
        let mut foreign = snapshot(3.0);
        foreign["items"][0]["order_id"] = serde_json::json!("another-order");
        assert!(ensure_snapshot_has_complete_unpaid_order(&foreign, parent, "parent").is_err());
    }
    #[test]
    fn independent_incoming_line_can_be_edited_only_as_a_complete_unpaid_parent() {
        let parent = r#"[{"id":"line","quantity":3}]"#;
        let mut incoming = snapshot(3.0);
        incoming["items"][0]["metadata"] = serde_json::json!({
            "transferred_from_order_id":"11111111-1111-4111-8111-111111111111",
            "transferred_from_order_item_id":"22222222-2222-4222-8222-222222222222",
            "transferred_from_session_id":"33333333-3333-4333-8333-333333333333"
        });
        assert!(ensure_snapshot_has_complete_unpaid_order(&incoming, parent, "parent").is_ok());
        let mut partial = incoming.clone();
        partial["order"]["order_items"][0]["quantity"] = serde_json::json!(1);
        assert!(ensure_snapshot_has_complete_unpaid_order(&partial, parent, "parent").is_err());
        let mut paid = incoming.clone();
        paid["items"][0]["paid_quantity"] = serde_json::json!(1);
        assert!(ensure_snapshot_has_complete_unpaid_order(&paid, parent, "parent").is_err());
        let mut linked = incoming.clone();
        linked["items"][0]["transferred_from_item_id"] = serde_json::json!("allocation-source");
        assert!(ensure_snapshot_has_complete_unpaid_order(&linked, parent, "parent").is_err());
        let mut same_parent = incoming.clone();
        same_parent["items"][0]["metadata"]["transferred_from_order_id"] =
            serde_json::json!("parent");
        assert!(ensure_snapshot_has_complete_unpaid_order(&same_parent, parent, "parent").is_err());
        let mut unknown_origin = incoming;
        unknown_origin["items"][0]["metadata"]["transferred_from_order_item_id"] = Value::Null;
        assert!(
            ensure_snapshot_has_complete_unpaid_order(&unknown_origin, parent, "parent").is_err()
        );
    }
    #[test]
    fn canonical_edit_keeps_line_identity_separate_from_menu_identity() {
        let line = "11111111-1111-4111-8111-111111111111";
        let menu = "22222222-2222-4222-8222-222222222222";
        let normalized =
            canonical_item_edit_payload(&serde_json::json!({"id":menu,"source_order_item_id":line,
            "menuItemId":menu,"quantity":3,"price":8}));
        assert_eq!(normalized["id"], serde_json::json!(line));
        assert_eq!(normalized["menu_item_id"], serde_json::json!(menu));
        assert_eq!(normalized["quantity"], serde_json::json!(3.0));
    }
    #[test]
    fn crash_edit_exact_saved_intent_replays_without_current_state_rebase() {
        let item = serde_json::json!({"id":"11111111-1111-4111-8111-111111111111","quantity":1,"price":10,"customizations":[{"name":"Oat milk"}]});
        let original = serde_json::json!({"expected_version":7,"table_session_id":"check","items":[canonical_item_edit_payload(&item)]});
        let mut incoming = item.clone();
        incoming.as_object_mut().unwrap().remove("customizations");
        assert!(ensure_original_item_edit_intent(
            &original,
            &[incoming.clone()],
            None,
            Some(7),
            Some("check")
        )
        .is_ok());
        incoming["quantity"] = serde_json::json!(2);
        assert!(ensure_original_item_edit_intent(
            &original,
            &[incoming],
            None,
            Some(7),
            Some("check")
        )
        .is_err());
        assert!(
            ensure_original_item_edit_intent(&original, &[item], None, Some(8), Some("check"))
                .is_err()
        );
    }

    #[test]
    fn parses_original_edit_version_and_attempt_without_rebasing() {
        let parsed = parse_order_update_items_payload(
            Some(serde_json::json!({"orderId":"order","items":[],
            "expectedVersion":7,"tableSessionId":"check","clientEventId":"original-attempt"})),
            None,
        )
        .unwrap();
        assert_eq!(parsed.expected_version, Some(7));
        assert_eq!(parsed.table_session_id.as_deref(), Some("check"));
        assert_eq!(parsed.client_event_id.as_deref(), Some("original-attempt"));
    }
}

#[cfg(test)]
mod generic_table_mutation_guard_tests {
    use super::*;
    use rusqlite::{params, Connection};
    fn database() -> db::DbState {
        let conn = Connection::open_in_memory().unwrap();
        db::run_migrations_for_test(&conn);
        conn.execute("INSERT INTO orders(id,supabase_id,status,payment_status,sync_status,items,total_amount,created_at,updated_at,order_type,organization_id,branch_id) VALUES ('local-parent','11111111-1111-4111-8111-111111111111','pending','pending','synced','[]',10,'2099-01-01T12:00:00Z','2099-01-01T12:00:00Z','dine-in','org','branch')",[]).unwrap();
        db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }
    fn unchanged(db: &db::DbState) {
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row("SELECT status FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(status, "pending");
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(queued, 0);
    }
    #[test]
    fn raw_table_cancel_refuses_before_local_status_and_queue_mutation() {
        let db = database();
        db.conn
            .lock()
            .unwrap()
            .execute("UPDATE orders SET table_session_id='canonical-check'", [])
            .unwrap();
        let error = apply_order_status_locally(
            &db,
            "local-parent",
            "cancelled",
            None,
            Some("left"),
            "2099-01-01T12:01:00Z",
        )
        .err()
        .expect("bound table cancellation requires canonical Tables workflow");
        assert!(error.contains("TABLE_ORDER_CANONICAL_CANCEL_REQUIRED"));
        unchanged(&db);
    }
    #[test]
    fn raw_decline_refuses_bound_table_before_local_status_and_queue_mutation() {
        let db = database();
        db.conn
            .lock()
            .unwrap()
            .execute("UPDATE orders SET table_id='bound-table'", [])
            .unwrap();
        let error =
            decline_order_locally(&db, "local-parent", "left", "2099-01-01T12:01:00Z").unwrap_err();
        assert!(error.contains("TABLE_ORDER_CANONICAL_CANCEL_REQUIRED"));
        unchanged(&db);
    }
    #[test]
    fn historical_wire_flag_survives_check_cache_eviction_for_delete_guard() {
        let db = database();
        let conn = db.conn.lock().unwrap();
        let owner = "22222222-2222-4222-8222-222222222222";
        for (key, value) in [
            ("organization_id", "org"),
            ("branch_id", "branch"),
            ("terminal_id", owner),
            ("owner_terminal_db_id", owner),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        crate::table_session_cache::remember_order_history(&conn,&serde_json::json!({"id":"11111111-1111-4111-8111-111111111111",
            "organization_id":"org","branch_id":"branch","owner_terminal_id":owner,"has_table_service_history":true})).unwrap();
        conn.execute(
            "UPDATE orders SET order_type='pickup',table_id=NULL,table_session_id=NULL",
            [],
        )
        .unwrap();
        assert!(resolve_renderer_deletable_order_id(&conn, "local-parent")
            .unwrap_err()
            .contains("TABLE_ORDER_HISTORY_DELETE_REFUSED"));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
    #[test]
    fn authoritative_tombstone_keeps_table_history_hidden_instead_of_hard_delete() {
        let db = database();
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE orders SET table_session_id='canonical-check'", [])
            .unwrap();
        assert_eq!(
            apply_server_order_deletion(&conn, "local-parent", "2099-01-01T12:02:00Z").unwrap(),
            ServerDeletionOutcome::KeptHidden
        );
        let row: (String, Option<String>) = conn
            .query_row(
                "SELECT status,server_deleted_at FROM orders WHERE id='local-parent'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("pending".into(), Some("2099-01-01T12:02:00Z".into())));
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(queued, 0);
    }
    #[test]
    fn renderer_delete_refuses_historical_table_even_after_conversion_clears_binding() {
        let db = database();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE orders SET order_type='pickup',table_id=NULL,table_session_id=NULL",
                [],
            )
            .unwrap();
            conn.execute_batch("CREATE TABLE table_session_snapshots_v1(organization_id TEXT,branch_id TEXT,snapshot_json TEXT)").unwrap();
            conn.execute("INSERT INTO table_session_snapshots_v1 VALUES ('org','branch',?1)",params![serde_json::json!({"active_order_id":"11111111-1111-4111-8111-111111111111","status":"closed"}).to_string()]).unwrap();
            assert!(resolve_renderer_deletable_order_id(&conn, "local-parent")
                .unwrap_err()
                .contains("TABLE_ORDER_HISTORY_DELETE_REFUSED"));
        }
        unchanged(&db);
        // Conversion clears the current binding: ordinary pickup cancel stays
        // available, subject to the existing receipt/paid-claim guards.
        assert!(apply_order_status_locally(
            &db,
            "local-parent",
            "cancelled",
            None,
            Some("pickup left"),
            "2099-01-01T12:01:00Z"
        )
        .is_ok());
    }
}

fn financials_from_server_quote(quote: &Value) -> Result<EditSettlementFinancialsPayload, String> {
    let number = |key: &str| {
        quote[key]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| "POS_ORDER_SETTLEMENT_UNAVAILABLE".to_string())
    };
    Ok(EditSettlementFinancialsPayload {
        total_amount: Some(number("total_amount")?),
        subtotal: Some(number("subtotal")?),
        tax_amount: Some(number("tax_amount")?),
        discount_amount: Some(number("discount_amount")?),
        discount_percentage: quote["discount_percentage"].as_f64(),
        delivery_fee: Some(number("delivery_fee")?),
        tip_amount: Some(number("tip_amount")?),
        quote: Some(quote.clone()),
    })
}
fn financials_for_renderer(financials: &EditSettlementFinancialsPayload) -> Value {
    serde_json::json!({"totalAmount":financials.total_amount,"subtotal":financials.subtotal,"taxAmount":financials.tax_amount,
        "discountAmount":financials.discount_amount,"discountPercentage":financials.discount_percentage,"deliveryFee":financials.delivery_fee,"tipAmount":financials.tip_amount,"quote":financials.quote})
}
fn quoted_edit_input(
    conn: &rusqlite::Connection,
    order: &str,
    payload: &OrderEditSettlementPayload,
) -> Result<Value, String> {
    let merged = merge_existing_order_item_customizations(conn, order, &payload.items)?;
    let (original_type, fee): (String, f64) = conn
        .query_row(
            "SELECT COALESCE(order_type,'pickup'),COALESCE(delivery_fee,0) FROM orders WHERE id=?1",
            [order],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    Ok(
        serde_json::json!({"items":merged.iter().map(canonical_item_edit_payload).collect::<Vec<_>>(),
        "order_type":payload.order_updates.as_ref().and_then(|u|u.order_type.clone()).unwrap_or(original_type),
        "delivery_fee":payload.financials.as_ref().and_then(|f|f.delivery_fee).unwrap_or(fee)}),
    )
}

#[cfg(test)]
mod canonical_edit_flow_tests {
    use super::*;
    use crate::sync_queue::edit_canonical_drift_tests as fixture;
    use serde_json::json;

    #[test]
    fn preview_retry_names_each_changed_economic_field() {
        let original = json!({"items":[{"menu_item_id":"product","retail_product_id":null,
            "name":"Display","notes":null,"quantity":1,"unit_price":10,"total_price":10,
            "customizations":null}],"total_amount":10,"subtotal":10,"discount_amount":0,
            "delivery_fee":0,"tip_amount":0,"status":"pending","order_type":"delivery",
            "currency":"EUR","payment_status":"paid","paidCents":1000,"payments":[]});
        for (pointer, value, field) in [
            ("/items/0/menu_item_id", json!("other-product"), "items"),
            (
                "/items/0/retail_product_id",
                json!("retail-product"),
                "items",
            ),
            ("/items/0/quantity", json!(2), "items"),
            ("/items/0/unit_price", json!(11), "items"),
            ("/items/0/total_price", json!(11), "items"),
            ("/items/0/customizations", json!({"extra":1}), "items"),
            ("/total_amount", json!(11), "total_amount"),
            ("/subtotal", json!(11), "subtotal"),
            ("/discount_amount", json!(1), "discount_amount"),
            ("/delivery_fee", json!(1), "delivery_fee"),
            ("/tip_amount", json!(1), "tip_amount"),
            ("/status", json!("completed"), "status"),
            ("/order_type", json!("pickup"), "order_type"),
            ("/currency", json!("USD"), "currency"),
            ("/payment_status", json!("pending"), "payment_status"),
            ("/paidCents", json!(900), "paid_cents"),
            ("/payments", json!([{"id":"different-payment"}]), "payments"),
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert_eq!(
                crate::edit_settlement_recovery::economic_snapshot_difference(&original, &changed)
                    .unwrap(),
                Some(field),
                "{pointer}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn preview_retry_refuses_an_intervening_product_without_rebasing_cart_or_versions() {
        use fixture::{BRANCH, ORDER, ORG, TERMINAL};
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", TERMINAL),
            ("organization_id", ORG),
            ("branch_id", BRANCH),
        ]);
        let conn = fixture::connection();
        fixture::seed_paid_delivery(&conn);
        let remote = fixture::capability(fixture::server_order(5, "2"));
        let before = crate::edit_settlement_recovery::capture_preflight(&conn, ORDER).unwrap();
        crate::edit_settlement_recovery::reconcile_canonical_drift(&conn, ORDER, &before, &remote)
            .unwrap();
        let mut initial = None;
        let original = capture_edit_preview_original(&conn, ORDER, &mut initial).unwrap();
        let request =
            json!({"orderId":ORDER,"client_event_id":"racing-preview","items":original["items"]});
        let mut payload = parse_order_edit_settlement_preview_payload(Some(request)).unwrap();
        assert_eq!(payload.expected_version, None);
        assert_eq!(payload.expected_local_version, None);
        let cart = serde_json::to_value(&payload.items).unwrap();

        // While the canonical answer is in flight a background pull installs
        // another terminal's added product (a complimentary line isolates the
        // item race from totals/ledger coverage).
        let mut changed = original["items"].clone();
        changed.as_array_mut().unwrap().push(json!({
            "id":"30000000-0000-4000-8000-000000000003",
            "menu_item_id":"40000000-0000-4000-8000-000000000004",
            "name":"Added by another terminal","quantity":1,"unit_price":0,"total_price":0
        }));
        conn.execute(
            "UPDATE orders SET items=?1,version=version+1,remote_version=6 WHERE id=?2",
            rusqlite::params![changed.to_string(), ORDER],
        )
        .unwrap();
        let refusal = crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
            &conn,
            ORDER,
            "racing-preview",
            &original,
            &remote,
        )
        .unwrap_err();
        assert_eq!(refusal.code, "EDIT_SETTLEMENT_VERSION_CHANGED");

        // This is the retry capture used by the command, before fetching a
        // second quote or assigning either expected revision to the payload.
        let retry = (|| -> Result<(), EditRefusal> {
            let recaptured = capture_edit_preview_original(&conn, ORDER, &mut initial)?;
            let mut next_remote = remote.clone();
            next_remote["order"]["items"] = changed.clone();
            next_remote["order"]["version"] = json!(6);
            let (wire, local) =
                crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
                    &conn,
                    ORDER,
                    "racing-preview",
                    &recaptured,
                    &next_remote,
                )?;
            payload.expected_version = Some(wire);
            payload.expected_local_version = Some(local);
            Ok(())
        })();
        assert_eq!(
            retry.unwrap_err(),
            EditRefusal::at("EDIT_CANONICAL_ORIGINAL_CHANGED", Some("items"))
        );
        assert_eq!(serde_json::to_value(&payload.items).unwrap(), cart);
        assert_eq!(payload.expected_version, None);
        assert_eq!(payload.expected_local_version, None);
        assert_eq!(initial, Some(original));
    }

    #[test]
    #[serial_test::serial]
    fn preview_retry_accepts_only_header_note_and_display_drift() {
        use fixture::{BRANCH, ORDER, ORG, TERMINAL};
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", TERMINAL),
            ("organization_id", ORG),
            ("branch_id", BRANCH),
        ]);
        let conn = fixture::connection();
        fixture::seed_paid_delivery(&conn);
        let mut remote = fixture::capability(fixture::server_order(5, "2"));
        let before = crate::edit_settlement_recovery::capture_preflight(&conn, ORDER).unwrap();
        crate::edit_settlement_recovery::reconcile_canonical_drift(&conn, ORDER, &before, &remote)
            .unwrap();
        let mut initial = None;
        let original = capture_edit_preview_original(&conn, ORDER, &mut initial).unwrap();
        let mut lines = original["items"].clone();
        lines[0]["name"] = json!("Updated display name");
        lines[0]["notes"] = json!("Kitchen note");
        conn.execute("UPDATE orders SET customer_name='Corrected customer',notes='Corrected note',items=?1,version=version+1,remote_version=6 WHERE id=?2",
            rusqlite::params![lines.to_string(), ORDER]).unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
                &conn,
                ORDER,
                "header-preview",
                &original,
                &remote,
            )
            .unwrap_err()
            .code,
            "EDIT_SETTLEMENT_VERSION_CHANGED"
        );
        let recaptured = capture_edit_preview_original(&conn, ORDER, &mut initial).unwrap();
        remote["order"]["version"] = json!(6);
        remote["order"]["customer_name"] = json!("Corrected customer");
        remote["order"]["notes"] = json!("Corrected note");
        remote["order"]["items"] = lines;
        assert_eq!(
            crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
                &conn,
                ORDER,
                "header-preview",
                &recaptured,
                &remote,
            )
            .unwrap(),
            (6, recaptured["localVersion"].as_i64().unwrap())
        );
        assert_eq!(initial, Some(original));
    }

    #[test]
    #[serial_test::serial]
    fn tomikro_header_ack_then_add_product_previews_and_commits_without_replacing_original_money() {
        use fixture::{BRANCH, ORDER, ORG, TERMINAL};
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", TERMINAL),
            ("organization_id", ORG),
            ("branch_id", BRANCH),
        ]);
        let conn = fixture::connection();
        fixture::seed_paid_delivery(&conn);
        fixture::header_edit_and_ack(&conn);
        // A second non-money edit follows the first canonical ACK through
        // the same header proof and command body, then is ACKed itself.
        let header = json!({"orderId":ORDER,"expectedVersion":6,"expectedLocalVersion":1,
            "customerName":"Customer","customerPhone":"6900000000","deliveryAddress":"Address",
            "deliveryFloor":"4","clientEventId":"second-header"});
        let original = crate::order_header_preflight::capture(&conn, ORDER, &header).unwrap();
        let answer = json!({"success":true,"exact_order_lookup":true,"orders":[fixture::server_order(6,"3")]});
        let proof =
            crate::order_header_preflight::verify(&conn, ORDER, &original, &answer).unwrap();
        update_customer_headers_in_connection(&conn, header, Some(&proof)).unwrap();
        crate::sync_queue::apply_ack_for_test(
            &conn,
            "orders",
            ORDER,
            &json!({"success":true,"data":fixture::server_order(7,"4")}),
        )
        .unwrap();
        let remote = fixture::capability(fixture::server_order(7, "4"));
        let before = crate::edit_settlement_recovery::capture_preflight(&conn, ORDER).unwrap();
        crate::edit_settlement_recovery::reconcile_canonical_drift(&conn, ORDER, &before, &remote)
            .unwrap();
        for (key, value) in [
            ("currency", "EUR"),
            ("store_currency_available", "true"),
            ("store_currency_source", "branch_country"),
            ("store_currency_branch_id", BRANCH),
        ] {
            db::set_setting(&conn, "restaurant", key, value).unwrap();
        }
        conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,currency,created_at,updated_at) VALUES('edit-shift','cashier','cashier',?1,?2,'now','active','EUR','now','now')", rusqlite::params![BRANCH, TERMINAL]).unwrap();
        conn.execute("INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,currency,opened_at,created_at,updated_at) VALUES('edit-drawer','edit-shift','cashier',?1,?2,0,0,'EUR','now','now','now')", rusqlite::params![BRANCH, TERMINAL]).unwrap();
        let mut lines = fixture::till_items();
        lines
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"Added","quantity":1,"unit_price":3.4,"total_price":3.4}));
        let quote = json!({"total_amount":18.0,"subtotal":18.0,"tax_amount":2.07,"discount_amount":0,"delivery_fee":0,"tip_amount":0,"tax_breakdown":[]});
        let financials = financials_from_server_quote(&quote).unwrap();
        let mut request = json!({"orderId":ORDER,"client_event_id":"add-product-flow","items":lines,
            "financials":financials_for_renderer(&financials),"action":{"type":"collect","payments":[{"method":"cash","amount":3.4,"paymentOrigin":"manual","collectedBy":"cashier_drawer"}]}});
        let before = crate::edit_settlement_recovery::capture_preflight(&conn, ORDER).unwrap();
        let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
            &conn,
            ORDER,
            "add-product-flow",
            &before,
            &remote,
        )
        .unwrap();
        request["expected_version"] = json!(wire);
        request["expected_local_version"] = json!(local);
        let (payload, action) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        let proposed = quoted_edit_input(&conn, ORDER, &payload).unwrap();
        assert_eq!(proposed["items"][0]["id"], fixture::LINE_SAVORY);
        assert_eq!(proposed["items"][1]["id"], fixture::LINE_SWEET);
        db::set_setting(&conn, "edit_settlement_quote_v1", &format!("{ORG}:{BRANCH}:{TERMINAL}:add-product-flow"),
            &json!({"orderId":ORDER,"input":proposed,"financials":financials_for_renderer(&financials)}).to_string()).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["requiredAction"], "collect");
        assert!((preview["delta"].as_f64().unwrap() - 3.4).abs() < 1e-9);
        let result = apply_journaled_edit_settlement_admitted(
            &conn,
            ORDER,
            &payload,
            action,
            &request,
            "2026-10-26T00:40:00Z",
            |conn| {
                crate::edit_settlement_recovery::require_canonical_preflight(
                    conn,
                    ORDER,
                    "add-product-flow",
                    wire,
                    local,
                )?;
                require_original_edit_quote(conn, ORDER, "add-product-flow", &payload)
            },
        )
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        let (count, sum): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),SUM(amount_cents) FROM order_payments WHERE order_id=?1",
                [ORDER],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, sum), (2, 1800));
        let original: i64 = conn
            .query_row(
                "SELECT amount_cents FROM order_payments WHERE remote_payment_id=?1",
                ["90000000-0000-4000-8000-000000000001"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(original, 1460);
    }
}
#[cfg(test)]
fn require_original_edit_quote(
    conn: &rusqlite::Connection,
    order: &str,
    event: &str,
    payload: &OrderEditSettlementPayload,
) -> Result<(), String> {
    require_original_edit_quote_detailed(conn, order, event, payload)
        .map_err(|refusal| refusal.code)
}

fn require_original_edit_quote_detailed(
    conn: &rusqlite::Connection,
    order: &str,
    event: &str,
    payload: &OrderEditSettlementPayload,
) -> Result<(), EditRefusal> {
    let scope = crate::table_session_cache::current_scope(conn)?;
    let raw = db::get_setting(
        conn,
        "edit_settlement_quote_v1",
        &format!(
            "{}:{}:{}:{event}",
            scope.organization, scope.branch, scope.terminal
        ),
    )
    .ok_or("EDIT_CANONICAL_QUOTE_REQUIRED")?;
    let proof: Value = serde_json::from_str(&raw).map_err(|_| "EDIT_CANONICAL_QUOTE_REQUIRED")?;
    let financials = payload
        .financials
        .as_ref()
        .ok_or("EDIT_CANONICAL_QUOTE_REQUIRED")?;
    if proof["orderId"] != order || proof["input"] != quoted_edit_input(conn, order, payload)? {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_QUOTE_CHANGED",
            Some("quote_input"),
        ));
    }
    if proof["financials"] != financials_for_renderer(financials) {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_QUOTE_CHANGED",
            Some("quote_financials"),
        ));
    }
    Ok(())
}

fn validate_fulfillment_repricing_capability(
    original: &Value,
    target: Option<&str>,
    capability: &Value,
) -> Result<(), String> {
    if target.is_some_and(|target| Some(target) != original["order_type"].as_str())
        && capability["fulfillment_repricing"] != true
    {
        return Err("POS_ORDER_SETTLEMENT_UNAVAILABLE".into());
    }
    Ok(())
}

fn capture_edit_preview_original(
    conn: &rusqlite::Connection,
    order: &str,
    initial: &mut Option<Value>,
) -> Result<Value, EditRefusal> {
    let original = crate::edit_settlement_recovery::capture_preflight(conn, order)?;
    if let Some(initial) = initial.as_ref() {
        if let Some(field) =
            crate::edit_settlement_recovery::economic_snapshot_difference(initial, &original)?
        {
            return Err(EditRefusal::at(
                "EDIT_CANONICAL_ORIGINAL_CHANGED",
                Some(field),
            ));
        }
    } else {
        *initial = Some(original.clone());
    }
    Ok(original)
}

#[tauri::command]
pub async fn orders_preview_edit_settlement(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let db: &db::DbState = &db;
    // Every refusal leaves one fixed-code support event (Tomikro 25-26/10/2026:
    // the refusal left no trace).
    let result: Result<serde_json::Value, EditRefusal> = async move {
        let raw_request = arg0.clone().unwrap_or_else(|| serde_json::json!({}));
        let supersedes = crate::edit_settlement_recovery::superseded_events(&raw_request);
        let mut payload = parse_order_edit_settlement_preview_payload(arg0)?;
        // The collect/refund prompt must be computed against the whole ledger,
        // not a local mirror that lost rows (29/09/2026).
        restore_payment_ledger_before_payment_decision(
            db,
            &payload.order_id,
            LedgerRestoreStep::Preview,
        )
        .await;
        // Harmless header edits still need a fresh original before the renderer
        // freezes its cart. They do not need manual-tender or settlement admission.
        let metadata_order = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let actual = resolve_renderer_order_id(&conn, &payload.order_id)?;
            if payload.client_event_id.is_some()
                && is_metadata_only_item_edit(
                    &conn,
                    &actual,
                    &payload.items,
                    payload.order_updates.as_ref(),
                    payload.financials.as_ref(),
                )?
            {
                Some(actual)
            } else {
                None
            }
        };
        if let Some(order) = metadata_order {
            let proof = prepare_header_edit_preflight_detailed(db, &order, &raw_request).await?;
            let _lease = crate::repairs::acquire_terminal_binding_lease()?;
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            if let Some(proof) = proof.as_ref() {
                crate::order_header_preflight::remember(
                    &conn,
                    &order,
                    payload.client_event_id.as_deref().unwrap(),
                    proof,
                    &raw_request,
                )?;
            }
            payload.client_event_id = None;
            payload.expected_version = None;
            payload.expected_local_version = None;
            return Ok(preview_edit_settlement_in_connection(&conn, &payload)?);
        }
        let mut canonical_snapshot = None;
        if let Some(event) = payload.client_event_id.clone() {
            // Tomikro 25–26/10/2026: a difference the server's snapshot explains
            // without money (headers, notes, line identities) is adopted and the
            // preview runs again once; a local change during the request is
            // captured again once only if its economics still match the base
            // of the cashier's cart. Anything else is refused before any picker.
            let mut round = 0;
            let mut initial_original = None;
            loop {
                round += 1;
                let (verified, order, original, proposed) = {
                    let conn = db.conn.lock().map_err(|error| error.to_string())?;
                    let order = resolve_renderer_order_id(&conn, &payload.order_id)?;
                    if crate::edit_settlement_recovery::inspect(&conn, &event, &order)?.is_some() {
                        return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
                    }
                    (
                        crate::table_session_cache::current_scope(&conn)?,
                        order.clone(),
                        capture_edit_preview_original(&conn, &order, &mut initial_original)?,
                        quoted_edit_input(&conn, &order, &payload)?,
                    )
                };
                let capability = fetch_edit_capability(db, &original, &proposed).await?;
                validate_fulfillment_repricing_capability(
                    &original,
                    payload
                        .order_updates
                        .as_ref()
                        .and_then(|updates| updates.order_type.as_deref()),
                    &capability,
                )?;
                let financials = financials_from_server_quote(&capability["quote"])?;
                let _lease = crate::repairs::acquire_terminal_binding_lease()?;
                let conn = db.conn.lock().map_err(|e| e.to_string())?;
                let current = crate::table_session_cache::current_scope(&conn)?;
                if verified.organization != current.organization
                    || verified.branch != current.branch
                    || verified.terminal != current.terminal
                {
                    return Err("CHECKOUT_DRAFT_SCOPE_CHANGED".into());
                }
                db::set_setting(&conn,"local","edit_settlement_capability_v1",&serde_json::json!({
                    "organizationId":current.organization,"branchId":current.branch,"terminalId":current.terminal,
                    "verifiedAt":Utc::now().timestamp()}).to_string())?;
                match crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
                    &conn,
                    &order,
                    &event,
                    &original,
                    &capability,
                ) {
                    Ok((wire, local)) => {
                        db::set_setting(&conn,"edit_settlement_quote_v1",&format!("{}:{}:{}:{}",current.organization,current.branch,current.terminal,event),
                            &serde_json::json!({"orderId":order,"input":proposed,"financials":financials_for_renderer(&financials)}).to_string())?;
                        payload.financials = Some(financials);
                        payload.expected_version = Some(wire);
                        payload.expected_local_version = Some(local);
                        canonical_snapshot = Some(capability);
                        break;
                    }
                    Err(refusal)
                        if round == 1 && (refusal.code == "EDIT_SETTLEMENT_VERSION_CHANGED" ||
                            (refusal.code == "EDIT_CANONICAL_ORIGINAL_CHANGED" && refusal.field == Some("canonical_version"))) =>
                    {
                        continue;
                    }
                    Err(refusal) if refusal.code == "EDIT_CANONICAL_ORIGINAL_CHANGED" => {
                        use crate::edit_settlement_recovery::DriftResolution;
                        match crate::edit_settlement_recovery::reconcile_canonical_drift(
                            &conn,
                            &order,
                            &original,
                            &capability,
                        )? {
                            DriftResolution::Adopted(_) if round == 1 => continue,
                            DriftResolution::Refreshed(_) => {
                                return Err(EditRefusal::at(
                                    crate::edit_settlement_recovery::EDIT_ORDER_REFRESHED,
                                    refusal.field,
                                ))
                            }
                            DriftResolution::Queued => {
                                return Err(EditRefusal::at(
                                    "EDIT_PREVIOUS_SETTLEMENT_SYNC_REQUIRED",
                                    refusal.field,
                                ))
                            }
                            _ => return Err(refusal),
                        }
                    }
                    Err(refusal) => return Err(refusal),
                }
            }
        }
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        // Fix 5 (06/10/2026): the tender policy and PATCH line limit gate the
        // picker; the server refuses both with 403 / 400 only after the cashier
        // confirmed money. Read the policy the capability answer carried.
        let policy = canonical_snapshot
            .as_ref()
            .map(|capability| crate::edit_settlement_recovery::edit_method_policy(&conn, capability));
        if let Some(policy) = policy.as_ref() {
            if payload.items.len() as i64
                > policy["maxLines"]
                    .as_i64()
                    .unwrap_or(crate::edit_settlement_recovery::EDIT_PATCH_MAX_LINES)
            {
                return Err("EDIT_TOO_MANY_LINES".into());
            }
        }
        let mut result = preview_edit_settlement_superseding(&conn, &payload, &supersedes)?;
        if let Some(local) = payload.expected_local_version {
            result["canonicalExpectedVersion"] = serde_json::json!(payload.expected_version);
            result["localExpectedVersion"] = serde_json::json!(local);
            result["quotedFinancials"] = financials_for_renderer(payload.financials.as_ref().unwrap());
        }
        if let Some(policy) = policy {
            if matches!(
                result["requiredAction"].as_str(),
                Some("collect" | "refund")
            ) && policy["allowedMethods"]
                .as_array()
                .is_none_or(|methods| methods.is_empty())
            {
                return Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into());
            }
            result["allowedMethods"] = policy["allowedMethods"].clone();
            result["maxLines"] = policy["maxLines"].clone();
            result["methodPolicy"] = policy;
        }
        dry_run_edit_settlement_preview(&conn, &payload, &supersedes, &mut result)?;
        Ok(result)
    }
    .await;
    if let Err(refusal) = &result {
        crate::edit_settlement_recovery::log_edit_refusal("preview", refusal);
    }
    result.map_err(|refusal| refusal.code)
}

/// The server's capability answer for this proposed edit, with its quote.
async fn fetch_edit_capability(
    db: &db::DbState,
    original: &Value,
    proposed: &Value,
) -> Result<Value, EditRefusal> {
    let mut body = proposed.clone();
    body["order_id"] = original["id"].clone();
    let capabilities = crate::admin_fetch_detailed(
        Some(db),
        "/api/pos/orders/edit-capabilities",
        "POST",
        Some(body),
    )
    .await
    .map_err(|_| "POS_ORDER_SETTLEMENT_UNAVAILABLE")?;
    if capabilities
        .pointer("/data/settlement_version")
        .or_else(|| capabilities.get("settlement_version"))
        .and_then(Value::as_i64)
        != Some(1)
    {
        return Err("POS_ORDER_SETTLEMENT_UNAVAILABLE".into());
    }
    let capability = capabilities.get("data").cloned().unwrap_or(capabilities);
    if capability["quote_version"] != 1 {
        return Err("POS_ORDER_SETTLEMENT_UNAVAILABLE".into());
    }
    Ok(capability)
}

fn preview_edit_settlement_in_connection(
    conn: &rusqlite::Connection,
    payload: &OrderEditSettlementPayload,
) -> Result<serde_json::Value, String> {
    preview_edit_settlement_superseding(conn, payload, &[])
}

/// The preview of an edit that may replace earlier attempts proven never
/// applied (a re-quote after a refused confirmed edit, fix 4).
fn preview_edit_settlement_superseding(
    conn: &rusqlite::Connection,
    payload: &OrderEditSettlementPayload,
    supersedes: &[String],
) -> Result<serde_json::Value, String> {
    let actual_order_id = resolve_renderer_order_id(conn, &payload.order_id)?;
    if let Some(expected) = payload.expected_version {
        validate_journaled_edit_target_superseding(
            conn,
            &actual_order_id,
            payload,
            expected,
            supersedes,
        )?;
    }
    let (next_total, _) = resolve_edit_settlement_totals(conn, &actual_order_id, payload)?;

    let (current_total, payment_status, order_type, is_ghost, branch_id, terminal_id, driver_id): (
        f64,
        String,
        String,
        bool,
        String,
        String,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT
                COALESCE(total_amount, 0),
                COALESCE(payment_status, 'pending'),
                COALESCE(order_type, 'dine-in'),
                COALESCE(is_ghost, 0),
                COALESCE(branch_id, ''),
                COALESCE(terminal_id, ''),
                driver_id
             FROM orders
             WHERE id = ?1",
            rusqlite::params![actual_order_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    // W6: derive payment method from completed rows instead of reading
    // the dropped `orders.payment_method` column.
    let payment_method = crate::payments::derive_payment_method(conn, &actual_order_id)?
        .unwrap_or_else(|| "pending".to_string());

    let completed_payments = list_completed_payments_for_edit(conn, &actual_order_id)?;
    let ledger_paid_total = payments::load_principal_paid_for_order(conn, &actual_order_id)?;
    // Money the order's status already proved but the local mirror does not
    // hold still counts (see `ProvenPaymentCoverage`), so a grown paid order
    // is asked for the difference, never for its whole total again. A refund
    // is only ever asked of the money the local rows hold.
    let coverage = capture_proven_payment_coverage(conn, &actual_order_id)?;
    let paid_total = ledger_paid_total + coverage.missing_amount();
    let delta = next_total - current_total;
    let ledger_paid_cents = Cents::round_half_even(ledger_paid_total).as_i64();
    let paid_total_cents = Cents::round_half_even(paid_total).as_i64();
    let next_total_cents = Cents::round_half_even(next_total).as_i64();
    let required_action = edit_settlement_action_for_cents(
        Cents::round_half_even(current_total).as_i64(),
        paid_total_cents,
        ledger_paid_cents,
        next_total_cents,
    );
    if payload.client_event_id.is_some() && matches!(required_action, "collect" | "refund") {
        edit_drawer_owner(conn)?;
    }
    if payload.client_event_id.is_some() && required_action == "refund" {
        validate_manual_edit_refund_originals(conn, &actual_order_id)?;
    }
    let required_collect_cents = if required_action == "collect" {
        (next_total_cents - paid_total_cents).max(0)
    } else {
        0
    };
    let required_refund_cents = if required_action == "refund" {
        (ledger_paid_cents - next_total_cents).max(0)
    } else {
        0
    };
    let refund_amount = Cents::new(required_refund_cents).to_f64_dp2();
    let driver_settlement = load_active_driver_settlement(conn, &actual_order_id)?;
    let driver_cash_owned =
        order_type.eq_ignore_ascii_case("delivery") && driver_settlement.is_some();
    // Who hands a cash refund back, by the rule only (shared rule R2): shown
    // on the refund screen, never chosen there.
    let cash_handler_by_rule =
        if crate::refunds::courier_still_holds_order_cash(conn, &actual_order_id)? {
            "driver_shift"
        } else {
            "cashier_drawer"
        };

    Ok(serde_json::json!({
        "success": true,
        "metadataOnly":is_metadata_only_item_edit(conn,&actual_order_id,&payload.items,payload.order_updates.as_ref(),payload.financials.as_ref())?,
        "orderId": actual_order_id,
        "branchId": branch_id,
        "terminalId": terminal_id,
        "orderType": order_type,
        "driverId": driver_id,
        "isGhostOrder": is_ghost,
        "originalTotal": current_total,
        "nextTotal": next_total,
        "paidTotal": paid_total,
        "ledgerPaidTotal": ledger_paid_total,
        "refundAmount": refund_amount,
        "requiredCollectCents": required_collect_cents,
        "requiredRefundCents": required_refund_cents,
        "delta": delta,
        "paymentStatus": payment_status,
        "paymentMethod": payment_method,
        "requiredAction": required_action,
        "completedPayments": completed_payments,
        "deliverySettlement": {
            "driverCashOwned": driver_cash_owned,
            "driverEarning": driver_settlement,
        },
        "cashHandlerByRule": cash_handler_by_rule,
    }))
}

fn require_journaled_edit_admission(
    conn: &rusqlite::Connection,
    order: &str,
    payload: &OrderEditSettlementPayload,
    event: &str,
    methods: &[String],
) -> Result<(), EditRefusal> {
    payments::ensure_ecommerce_order_mutation_allowed(conn, order, None)?;
    let local = payload
        .expected_local_version
        .ok_or("EDIT_CANONICAL_PREFLIGHT_REQUIRED")?;
    crate::edit_settlement_recovery::require_canonical_preflight_detailed(
        conn,
        order,
        event,
        payload
            .expected_version
            .ok_or("EDIT_SETTLEMENT_VERSION_REQUIRED")?,
        local,
    )?;
    crate::edit_settlement_recovery::require_fulfillment_capability(
        conn,
        order,
        event,
        payload
            .order_updates
            .as_ref()
            .and_then(|updates| updates.order_type.as_deref()),
    )?;
    require_original_edit_quote_detailed(conn, order, event, payload)?;
    Ok(crate::edit_settlement_recovery::require_edit_policy(
        conn,
        order,
        event,
        methods,
        payload.items.len(),
    )?)
}

/// The outer result proves the savepoint was rolled back; an inner refusal
/// belongs to the proposed write. A rollback failure must abort the preview,
/// never merely disable one tender and continue with a dirty connection.
fn with_edit_preview_savepoint<T>(
    conn: &rusqlite::Connection,
    probe: impl FnOnce() -> Result<T, String>,
) -> Result<Result<T, String>, String> {
    struct Rollback<'a> {
        conn: &'a rusqlite::Connection,
        active: bool,
    }
    impl Drop for Rollback<'_> {
        fn drop(&mut self) {
            if self.active {
                let _ = self.conn.execute_batch(
                    "ROLLBACK TO edit_settlement_preview; RELEASE edit_settlement_preview",
                );
            }
        }
    }
    // The real writers log queued receipts. Those synthetic writes must not
    // become runtime events for payments that never happened.
    tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
        conn.execute_batch("SAVEPOINT edit_settlement_preview")
            .map_err(crate::edit_settlement_recovery::storage_error)?;
        let mut rollback = Rollback { conn, active: true };
        let result = probe();
        conn.execute_batch("ROLLBACK TO edit_settlement_preview; RELEASE edit_settlement_preview")
            .map_err(crate::edit_settlement_recovery::storage_error)?;
        rollback.active = false;
        Ok(result)
    })
}

/// Match the menu's manual collection and `menuEditRefundAction` allocation:
/// preferred original tender first, then the other originals in preview order.
fn edit_preview_action(
    preview: &Value,
    method: &str,
) -> Result<EditSettlementActionPayload, String> {
    let action = match preview["requiredAction"].as_str() {
        Some("none") => return Ok(EditSettlementActionPayload::None),
        Some("collect") => {
            let cents = preview["requiredCollectCents"]
                .as_i64()
                .ok_or("EDIT_INVALID_REQUEST")?;
            serde_json::json!({"type":"collect","payments":[{
                "method":method,"amount":cents as f64 / 100.0,
                "paymentOrigin":"manual","collectedBy":"cashier_drawer"
            }]})
        }
        Some("refund") => {
            let mut remaining = preview["requiredRefundCents"]
                .as_i64()
                .ok_or("EDIT_INVALID_REQUEST")?;
            let mut originals: Vec<&Value> = preview["completedPayments"]
                .as_array()
                .ok_or("EDIT_INVALID_REQUEST")?
                .iter()
                .filter(|payment| {
                    payment["platformSettlement"] != true
                        && matches!(payment["method"].as_str(), Some("cash" | "card"))
                })
                .collect();
            originals.sort_by_key(|payment| payment["method"].as_str() != Some(method));
            let mut refunds = Vec::new();
            for payment in originals {
                let available =
                    Cents::round_half_even(payment["remainingRefundable"].as_f64().unwrap_or(0.0))
                        .as_i64()
                        .max(0);
                let cents = remaining.min(available);
                if cents > 0 {
                    refunds.push(
                        serde_json::json!({"paymentId":payment["id"],"amount":cents as f64 / 100.0,
                        "refundMethod":method,"reason":"Edit settlement refund"}),
                    );
                }
                remaining -= cents;
                if remaining == 0 {
                    break;
                }
            }
            if remaining != 0 || refunds.is_empty() {
                return Err("EDIT_REFUND_AMOUNT_MISMATCH".into());
            }
            serde_json::json!({"type":"refund","refunds":refunds})
        }
        _ => return Err("EDIT_INVALID_REQUEST".into()),
    };
    serde_json::from_value(action).map_err(|_| "EDIT_INVALID_REQUEST".to_string())
}

/// Prove the same admission and writes as commit, while the preview still
/// holds the connection lock. No journal, print, event or network dispatcher
/// is invoked here; every SQL change is rolled back before returning.
fn dry_run_edit_settlement_preview(
    conn: &rusqlite::Connection,
    payload: &OrderEditSettlementPayload,
    supersedes: &[String],
    preview: &mut Value,
) -> Result<(), String> {
    let Some(event) = payload.client_event_id.as_deref() else {
        return Ok(());
    };
    let order = preview["orderId"]
        .as_str()
        .ok_or("EDIT_INVALID_REQUEST")?
        .to_string();
    let prepared = with_edit_preview_savepoint(conn, || {
        validate_journaled_edit_target_superseding(
            conn,
            &order,
            payload,
            payload
                .expected_version
                .ok_or("EDIT_SETTLEMENT_VERSION_REQUIRED")?,
            supersedes,
        )?;
        require_journaled_edit_admission(conn, &order, payload, event, &[])
            .map_err(|refusal| refusal.code)?;
        prepare_edit_settlement(conn, &order, payload)
    })??;
    let now = Utc::now().to_rfc3339();
    if preview["requiredAction"] == "none" {
        with_edit_preview_savepoint(conn, || {
            apply_edit_settlement_changes(
                conn,
                &order,
                payload,
                &prepared,
                EditSettlementActionPayload::None,
                &now,
            )
            .map(|_| ())
        })??;
        return Ok(());
    }
    let policy_methods = preview["allowedMethods"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| vec![serde_json::json!("cash"), serde_json::json!("card")]);
    let mut allowed = Vec::new();
    let mut refusals = serde_json::Map::new();
    let mut first_refusal = None;
    for method in ["cash", "card"].into_iter().filter(|method| {
        policy_methods
            .iter()
            .any(|value| value.as_str() == Some(*method))
    }) {
        let outcome = with_edit_preview_savepoint(conn, || {
            require_journaled_edit_admission(conn, &order, payload, event, &[method.to_string()])
                .map_err(|refusal| refusal.code)?;
            let action = edit_preview_action(preview, method)?;
            apply_edit_settlement_changes(conn, &order, payload, &prepared, action, &now)
                .map(|_| ())
        })?;
        match outcome {
            Ok(()) => allowed.push(method),
            Err(error) => {
                refusals.insert(
                    method.to_string(),
                    serde_json::json!(crate::edit_settlement_recovery::refusal_code(&error)),
                );
                if first_refusal.is_none() {
                    first_refusal = Some(error);
                }
            }
        }
    }
    if allowed.is_empty() {
        return Err(
            first_refusal.unwrap_or_else(|| "EDIT_SETTLEMENT_METHOD_UNAVAILABLE".to_string())
        );
    }
    preview["allowedMethods"] = serde_json::json!(allowed);
    preview["methodRefusals"] = Value::Object(refusals);
    Ok(())
}

#[tauri::command]
pub async fn orders_apply_edit_settlement(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let (db, auth_state, app): (&db::DbState, &crate::auth::AuthState, &tauri::AppHandle) =
        (&db, &auth_state, &app);
    let refusal_detail = std::sync::Mutex::<Option<EditRefusal>>::new(None);
    let refusal_slot = &refusal_detail;
    let result: Result<serde_json::Value, String> = async move {
        let original_request = arg0.clone().unwrap_or_default();
        if original_request.get("reconcile").is_some() {
            let response =
                reconcile_unapplied_edit_settlement(&db, &auth_state, &original_request)?;
            if let Some(order) = response["orderId"].as_str() {
                if let Ok(order_json) = sync::get_order_by_id(&db, order) {
                    let _ = app.emit("order_realtime_update", order_json);
                }
            }
            return Ok(response);
        }
        let (payload, action) = parse_order_edit_settlement_apply_payload(arg0)?;
        // A paid order whose local mirror lost rows is restored from the server
        // ledger first, so the edit decides on the whole ledger (29/09/2026).
        restore_payment_ledger_before_payment_decision(
            &db,
            &payload.order_id,
            LedgerRestoreStep::Write,
        )
        .await;
        let now = Utc::now().to_rfc3339();
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        let conn = db
            .conn
            .lock()
            .map_err(crate::edit_settlement_recovery::storage_message)?;
        let actual_order_id = resolve_renderer_order_id(&conn, &payload.order_id)?;
        let response = if payload.client_event_id.is_some() {
            let event = payload.client_event_id.as_deref().unwrap();
            let methods = edit_settlement_action_methods(&action);
            // Fix 4 (06/10/2026): these first-attempt checks run AFTER `run` has
            // journaled the confirmed action, so a server-side change while the
            // picker was open leaves a traced, not-applied attempt (Z blocker,
            // re-quote or manager reconciliation), never untraced declared money.
            // Freshness is checked by the uncached canonical preview before the
            // picker; a physically confirmed delta is never expired by time.
            let admission = |conn: &rusqlite::Connection| -> Result<(), String> {
                let checked = require_journaled_edit_admission(
                    conn,
                    &actual_order_id,
                    &payload,
                    event,
                    &methods,
                );
                if let Err(refusal) = &checked {
                    *refusal_slot
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(refusal.clone());
                }
                checked.map_err(|refusal| refusal.code)
            };
            apply_journaled_edit_settlement_admitted(
                &conn,
                &actual_order_id,
                &payload,
                action,
                &original_request,
                &now,
                admission,
            )?
        } else {
            refuse_identity_less_item_edit(&payload)?;
            payments::ensure_ecommerce_order_mutation_allowed(&conn, &actual_order_id, None)?;
            let prepared = prepare_edit_settlement(&conn, &actual_order_id, &payload)?;
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(crate::edit_settlement_recovery::storage_error)?;
            match apply_edit_settlement_changes(
                &conn,
                &actual_order_id,
                &payload,
                &prepared,
                action,
                &now,
            ) {
                Ok(value) => {
                    conn.execute_batch("COMMIT")
                        .map_err(crate::edit_settlement_recovery::storage_error)?;
                    value
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };
        drop(conn);

        if response.get("success").and_then(Value::as_bool) == Some(false) {
            return Ok(response);
        }

        if let Ok(order_json) = sync::get_order_by_id(&db, &actual_order_id) {
            let order_type = order_json
                .get("orderType")
                .and_then(|v| v.as_str())
                .unwrap_or("pickup")
                .to_string();
            let is_ghost = order_json
                .get("is_ghost")
                .or_else(|| order_json.get("isGhost"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let _ = app.emit("order_realtime_update", order_json);
            // Auto-reprint the edited order: the receipt document renders at
            // dispatch time, so it reflects the just-committed items AND the
            // full payment breakdown — including an edit-settlement delta
            // recorded in this same transaction with a different method than
            // the original (e.g. cash order, card-settled edit delta).
            print::enqueue_after_edit_auto_print(&db, &actual_order_id, &order_type, is_ghost, app);
        }

        Ok(response)
    }
    .await;
    let refused = match &result {
        Err(error) => Some(error.as_str()),
        Ok(response) if response["success"] == false => response["error"]
            .as_str()
            .or_else(|| response["code"].as_str()),
        _ => None,
    };
    if let Some(error) = refused {
        let mut refusal = refusal_detail
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .unwrap_or_else(|| EditRefusal::from(error));
        if refusal.code == "EDIT_LOCAL_OPERATION_FAILED" && refusal.detail_hash.is_none() {
            refusal.detail_hash = result
                .as_ref()
                .ok()
                .and_then(|response| response["edit_detail_hash"].as_str())
                .filter(|hash| crate::edit_settlement_recovery::valid_edit_detail_hash(hash))
                .map(str::to_string);
        }
        crate::edit_settlement_recovery::log_edit_refusal("commit", &refusal);
    }
    let result = result.map_err(crate::edit_settlement_recovery::normalize_edit_error);
    result
}

/// A manager closes a confirmed edit attempt that is proven never applied,
/// without recording money (fix 5, 06/10/2026). The proof is checked before
/// the approval is asked (a refused proof never consumes a manager grant)
/// and again under the lock. Approval is the desktop money-action approval:
/// the session plus a fresh PIN with a cashier on shift, otherwise a
/// manager's own PIN. Nothing is charged, returned, voided or rewritten.
fn reconcile_unapplied_edit_settlement(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    request: &Value,
) -> Result<Value, String> {
    let reconcile = request
        .get("reconcile")
        .filter(|value| value.is_object())
        .ok_or("EDIT_RECONCILIATION_DECISION_REQUIRED")?;
    let discard = reconcile.get("decision").and_then(Value::as_str) == Some("discard_by_cashier");
    if !discard && reconcile.get("decision").and_then(Value::as_str) != Some("close_without_money")
    {
        return Err("EDIT_RECONCILIATION_DECISION_REQUIRED".into());
    }
    if discard && reconcile.get("moneyChangedHands").and_then(Value::as_bool) != Some(false) {
        return Err("EDIT_DISCARD_MONEY_DECLARED".into());
    }
    let order_raw = value_str(request, &["orderId", "order_id"]).ok_or("Missing orderId")?;
    // The Z checks close every proven held correction, including live orders.
    let order_scope = reconcile.get("scope").and_then(Value::as_str) == Some("order");
    let event = value_str(request, &["client_event_id", "clientEventId"]);
    if order_scope == event.is_some() {
        return Err("EDIT_SETTLEMENT_ID_REQUIRED".into());
    }
    let reason = value_str(reconcile, &["reason"]).unwrap_or_default();
    let proven = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let order = resolve_renderer_order_id(&conn, &order_raw)?;
        proven_held_corrections(&conn, &order, event.as_deref())?
    };
    if discard {
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let order = resolve_renderer_order_id(&conn, &order_raw)?;
        if proven_held_corrections(&conn, &order, event.as_deref())? != proven {
            return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
        }
        return crate::edit_settlement_recovery::discard_by_cashier(
            &conn,
            &order,
            &proven,
            order_scope,
            &crate::auth::get_session_json(auth_state),
            reconcile.get("moneyChangedHands"),
        );
    }
    let approver = crate::auth::authorize_money_action(
        crate::auth::MoneyApproval::VoidPayments,
        db,
        auth_state,
    )
    .map_err(|error| serde_json::to_string(&error).unwrap_or_else(|_| error.to_string()))?;
    let session = crate::auth::get_session_json(auth_state);
    let approved_by = approver.manager_staff_id.clone().or_else(|| {
        ["databaseStaffId", "staffId"].iter().find_map(|key| {
            session
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        })
    });
    let _lease = crate::repairs::acquire_terminal_binding_lease()?;
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    let order = resolve_renderer_order_id(&conn, &order_raw)?;
    let approval = serde_json::json!({"approvedBy":approved_by,"via":approver.via});
    let Some(event) = event else {
        // Re-proved under the lock: the approved set is exactly what is closed.
        if proven_held_corrections(&conn, &order, None)? != proven {
            return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
        }
        for event in &proven {
            crate::edit_settlement_recovery::reconcile_unapplied(
                &conn, &order, event, &approval, &reason,
            )?;
        }
        return Ok(
            serde_json::json!({"success":true,"state":"reconciled","orderId":order,"closedEvents":proven}),
        );
    };
    crate::edit_settlement_recovery::reconcile_unapplied(&conn, &order, &event, &approval, &reason)
}

/// The attempts a manager may close without money: the named one, or (no
/// event) every held money correction of the order. Each must be proven
/// never applied before approval and again under the connection lock.
fn proven_held_corrections(
    conn: &rusqlite::Connection,
    order: &str,
    event: Option<&str>,
) -> Result<Vec<String>, String> {
    let events = match event {
        Some(event) => vec![event.to_string()],
        None => crate::edit_settlement_recovery::pending_financial_events(conn, order)?,
    };
    if events.is_empty() {
        return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
    }
    for event in &events {
        if !crate::edit_settlement_recovery::proven_not_applied(conn, order, event)? {
            return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
        }
    }
    Ok(events)
}

/// The cashier/manager who owns an edit's money, as for a sale: this till's
/// drawer owner first, then the branch's. Never a driver, never the order's
/// historical shift (Tomikro #00055 27/10 and #19 02/11/2026).
fn edit_drawer_owner(conn: &rusqlite::Connection) -> Result<(String, String), String> {
    let scope = crate::table_session_cache::current_scope(conn)?;
    if let Some(owner) = crate::order_ownership::resolve_active_cashier_assignment(
        conn,
        &scope.branch,
        &scope.terminal,
    )? {
        return Ok(owner);
    }
    crate::order_ownership::resolve_active_cashier_assignment_for_branch(conn, &scope.branch)?
        .ok_or_else(|| "EDIT_NO_DRAWER_OWNER_ON_SHIFT".to_string())
}

fn validate_journaled_edit_target_superseding(
    conn: &rusqlite::Connection,
    order: &str,
    payload: &OrderEditSettlementPayload,
    expected: i64,
    supersedes: &[String],
) -> Result<(), String> {
    if let Some(local) = payload.expected_local_version {
        crate::edit_settlement_recovery::validate_local_target(conn, order, local)?;
        crate::edit_settlement_recovery::require_canonical_preflight(
            conn,
            order,
            payload
                .client_event_id
                .as_deref()
                .ok_or("EDIT_SETTLEMENT_ID_REQUIRED")?,
            expected,
            local,
        )?;
    } else {
        crate::edit_settlement_recovery::validate_target(conn, order, expected)?;
    }
    let replacements = crate::edit_settlement_recovery::replacement_events(
        conn,
        order,
        supersedes,
        payload.client_event_id.as_deref().unwrap_or(""),
    )?;
    crate::edit_settlement_recovery::require_original_financial_attempt_superseding(
        conn,
        order,
        payload
            .client_event_id
            .as_ref()
            .map(|event| format!("edit:{event}:"))
            .as_deref(),
        &replacements,
    )?;
    let prior_pending:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1 AND status NOT IN ('completed','synced','superseded') AND json_valid(data) AND json_extract(data,'$.settlement_context.version')=1 AND COALESCE(json_extract(data,'$.client_event_id'),'')<>?2)",rusqlite::params![order,payload.client_event_id.as_deref().unwrap_or("")],|row|row.get(0)).map_err(crate::edit_settlement_recovery::storage_error)?;
    if prior_pending {
        return Err("EDIT_PREVIOUS_SETTLEMENT_SYNC_REQUIRED".into());
    }
    ensure_renderer_order_is_not_repair_settlement(conn, order)?;
    if room_charge_is_unconfirmed(conn, order)? {
        return Err("FOLIO_CHARGE_RECONCILIATION_REQUIRED".into());
    }
    let (kind, folio): (String, bool) = conn
        .query_row(
            "SELECT COALESCE(order_type,''),COALESCE(folio_charged,0)<>0 FROM orders WHERE id=?1",
            [order],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    if matches!(kind.as_str(), "dine-in" | "dine_in" | "table") || folio {
        return Err("TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED".into());
    }
    // This path records ordinary manual differences. A prior provider receipt,
    // missing canonical mirror or mismatched recorded unit must be discovered
    // while the cart is still editable, before the operator confirms money.
    validate_manual_edit_refund_originals(conn, order)?;
    let scope = crate::table_session_cache::current_scope(conn)?;
    let currency = crate::fiscal::payload_builder::resolve_order_payment_currency(conn, order)?
        .ok_or("ORDER_CURRENCY_UNAVAILABLE")?;
    let order_currency = crate::shifts::recorded_operating_currency(conn, "orders", order)?;
    if order_currency
        .as_ref()
        .is_some_and(|known| known != &currency)
        || crate::shifts::require_operating_currency(conn, &scope.branch)? != currency
    {
        return Err("PAYMENT_CURRENCY_MISMATCH".into());
    }
    let (shift, _) = edit_drawer_owner(conn)?;
    if crate::shifts::recorded_operating_currency(conn, "staff_shifts", &shift)?
        .as_ref()
        .is_some_and(|known| known != &currency)
    {
        return Err("PAYMENT_CURRENCY_MISMATCH".into());
    }
    if payload
        .order_updates
        .as_ref()
        .and_then(|updates| updates.order_type.as_deref())
        .is_some_and(|kind| matches!(kind, "dine-in" | "dine_in" | "table"))
    {
        return Err("TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED".into());
    }
    // The settlement-capable server accepts corrections, including removals,
    // but a retained canonical line may never become a different product.
    let raw: String = conn
        .query_row(
            "SELECT COALESCE(items,'[]') FROM orders WHERE id=?1",
            [order],
            |row| row.get(0),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let original: Vec<Value> =
        serde_json::from_str(&raw).map_err(|_| "EDIT_ORIGINAL_ITEMS_UNAVAILABLE")?;
    let merged = merge_existing_order_item_customizations(conn, order, &payload.items)?;
    let canonical: Vec<Value> = merged.iter().map(canonical_item_edit_payload).collect();
    let mut seen = HashSet::new();
    for next in &canonical {
        if let Some(id) = next.get("id").and_then(Value::as_str) {
            if !seen.insert(id) {
                return Err("EDIT_DUPLICATE_CANONICAL_ITEM".into());
            }
            if let Some(old) = original
                .iter()
                .map(canonical_item_edit_payload)
                .find(|old| old.get("id").and_then(Value::as_str) == Some(id))
            {
                if old.get("menu_item_id").filter(|value| !value.is_null())
                    != next.get("menu_item_id").filter(|value| !value.is_null())
                    || old
                        .get("retail_product_id")
                        .filter(|value| !value.is_null())
                        != next
                            .get("retail_product_id")
                            .filter(|value| !value.is_null())
                {
                    return Err("EDIT_CANONICAL_PRODUCT_CHANGED".into());
                }
            }
        }
    }
    Ok(())
}

// Test entry point only: production applies through
// `apply_journaled_edit_settlement_admitted` after the journal (fix 4).
#[cfg(test)]
fn apply_journaled_edit_settlement(
    conn: &rusqlite::Connection,
    order: &str,
    payload: &OrderEditSettlementPayload,
    action: EditSettlementActionPayload,
    original_request: &Value,
    now: &str,
) -> Result<Value, String> {
    apply_journaled_edit_settlement_admitted(
        conn,
        order,
        payload,
        action,
        original_request,
        now,
        |_| Ok(()),
    )
}

/// The journaled edit with its first-attempt admission (canonical preflight,
/// quote, fulfillment capability, tender policy and line limit). Admission
/// runs AFTER the confirmed action is journaled (fix 4): a refusal leaves a
/// traced, not-applied attempt instead of untraced declared money.
fn apply_journaled_edit_settlement_admitted(
    conn: &rusqlite::Connection,
    order: &str,
    payload: &OrderEditSettlementPayload,
    action: EditSettlementActionPayload,
    original_request: &Value,
    now: &str,
    admission: impl FnOnce(&rusqlite::Connection) -> Result<(), String>,
) -> Result<Value, String> {
    let supersedes = crate::edit_settlement_recovery::superseded_events(original_request);
    crate::edit_settlement_recovery::run(conn, order, original_request, admission, |conn| {
        validate_journaled_edit_target_superseding(
            conn,
            order,
            payload,
            payload
                .expected_version
                .ok_or("EDIT_SETTLEMENT_VERSION_REQUIRED")?,
            &supersedes,
        )?;
        if matches!(&action, EditSettlementActionPayload::Refund { .. }) {
            validate_manual_edit_refund_originals(conn, order)?;
        }
        let prepared = prepare_edit_settlement(conn, order, payload)?;
        apply_edit_settlement_changes(conn, order, payload, &prepared, action, now)
    })
}

/// Fix 1 (06/10/2026): 1.4.122 saved paid edits through the identity-less
/// branch of `orders_apply_edit_settlement`. Its `orders` UPDATE carries
/// items, which the server's atomic editor refused ("Stable client_event_id
/// and request identity required") after the till had already recorded the
/// difference, and the dependent payment then waited forever. Every item
/// UPDATE reaches that editor (also after an unsynced order's INSERT), so an
/// item edit is only ever saved through the identified, journaled contract.
fn refuse_identity_less_item_edit(payload: &OrderEditSettlementPayload) -> Result<(), String> {
    if payload.client_event_id.is_none() && !payload.items.is_empty() {
        return Err("EDIT_SETTLEMENT_ID_REQUIRED".into());
    }
    Ok(())
}

/// The tender channels a journaled edit names (collections and returns).
fn edit_settlement_action_methods(action: &EditSettlementActionPayload) -> Vec<String> {
    let mut methods: Vec<String> = match action {
        EditSettlementActionPayload::Collect { payments } => payments
            .iter()
            .map(|payment| payment.method.trim().to_ascii_lowercase())
            .collect(),
        EditSettlementActionPayload::Refund { refunds } => refunds
            .iter()
            .map(|refund| {
                refund
                    .refund_method
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .collect(),
        _ => Vec::new(),
    };
    methods.sort();
    methods.dedup();
    methods
}

fn validate_manual_edit_refund_originals(
    conn: &rusqlite::Connection,
    order: &str,
) -> Result<(), String> {
    let ecr:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id=?1 AND LOWER(transaction_type)='sale')",[order],|row|row.get(0)).map_err(|error|error.to_string())?;
    if ecr {
        return Err("EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED".into());
    }
    let mut statement=conn.prepare("SELECT method,COALESCE(payment_origin,''),COALESCE(terminal_device_id,''),COALESCE(transaction_ref,''),remote_payment_id,metadata FROM order_payments WHERE order_id=?1 AND status='completed'").map_err(|error|error.to_string())?;
    let rows = statement
        .query_map([order], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    for row in rows {
        let (method, origin, device, reference, remote, metadata) =
            row.map_err(|error| error.to_string())?;
        let metadata = metadata
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()
            .map_err(|_| "EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED")?
            .unwrap_or(serde_json::Value::Null);
        let provider_evidence = [
            "provider",
            "terminal_reference",
            "ecr_terminal_reference",
            "terminalTransactionId",
        ]
        .iter()
        .any(|key| metadata.get(key).is_some())
            || ["terminal_processed", "terminalProcessed"]
                .iter()
                .any(|key| {
                    metadata.get(key).is_some_and(|value| {
                        value.as_bool() == Some(true) || value.as_str() == Some("true")
                    })
                })
            || metadata
                .get("terminal_device_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| !id.is_empty());
        if !crate::manual_order_cancellation::original_is_manual(
            &method, &origin, &device, &reference,
        ) || provider_evidence
        {
            return Err("EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED".into());
        }
        if remote
            .as_deref()
            .is_none_or(|id| uuid::Uuid::parse_str(id).is_err())
        {
            return Err("EDIT_ORIGINAL_PAYMENT_SYNC_REQUIRED".into());
        }
    }
    Ok(())
}

/// The edit's inputs, read before its transaction starts.
struct PreparedEditSettlement {
    merged_items: Vec<serde_json::Value>,
    next_total: f64,
    next_subtotal: f64,
}

fn prepare_edit_settlement(
    conn: &rusqlite::Connection,
    actual_order_id: &str,
    payload: &OrderEditSettlementPayload,
) -> Result<PreparedEditSettlement, String> {
    let merged_items =
        merge_existing_order_item_customizations(conn, actual_order_id, &payload.items)?;
    let (derived_total, derived_subtotal) =
        derive_next_order_totals(conn, actual_order_id, &merged_items)?;
    let (next_total, next_subtotal) = match payload.financials.as_ref() {
        Some(financials) => (
            financials.total_amount.unwrap_or(derived_total).max(0.0),
            financials.subtotal.unwrap_or(derived_subtotal).max(0.0),
        ),
        None => (derived_total, derived_subtotal),
    };
    Ok(PreparedEditSettlement {
        merged_items,
        next_total,
        next_subtotal,
    })
}

/// [`orders_apply_edit_settlement`] as the regression suites drive it: the
/// same steps inside the same transaction shape as the command.
#[cfg(test)]
fn apply_edit_settlement_in_connection(
    conn: &rusqlite::Connection,
    payload: &OrderEditSettlementPayload,
    action: EditSettlementActionPayload,
    now: &str,
) -> Result<(serde_json::Value, String), String> {
    let actual_order_id = resolve_renderer_order_id(conn, &payload.order_id)?;
    let prepared = prepare_edit_settlement(conn, &actual_order_id, payload)?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;
    match apply_edit_settlement_changes(conn, &actual_order_id, payload, &prepared, action, now) {
        Ok(value) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
            Ok((value, actual_order_id))
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// The writes of an edit settlement; the caller owns the transaction.
fn tag_edit_settlement_child(
    conn: &rusqlite::Connection,
    table: &str,
    id: &str,
    order: &str,
    event: &str,
) -> Result<(), String> {
    let count=conn.execute("UPDATE parity_sync_queue SET data=json_set(data,'$.parentEditEventId',?1,'$.parentEditOrderId',?2) WHERE table_name=?3 AND record_id=?4 AND status NOT IN ('completed','synced','superseded')",
        rusqlite::params![event,order,table,id]).map_err(crate::edit_settlement_recovery::storage_error)?;
    if count == 0 {
        return Err("EDIT_SETTLEMENT_CHILD_OUTBOX_REQUIRED".into());
    }
    Ok(())
}

fn journaled_edit_payment_envelope(
    conn: &rusqlite::Connection,
    id: &str,
    key: &str,
    collected_by: Option<&str>,
) -> Result<Value, String> {
    conn.query_row("SELECT COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)),currency,method,transaction_ref,metadata,payment_origin,staff_id,staff_shift_id FROM order_payments WHERE id=?1",[id],|row|{
        let raw:Option<String>=row.get(4)?;
        let mut metadata=raw.and_then(|raw|serde_json::from_str::<Value>(&raw).ok()).filter(Value::is_object).unwrap_or_else(||serde_json::json!({}));
        metadata["local_payment_id"]=serde_json::json!(id);
        metadata["payment_origin"]=serde_json::json!(row.get::<_,String>(5)?);
        metadata["staff_id"]=serde_json::json!(row.get::<_,Option<String>>(6)?);
        metadata["staff_shift_id"]=serde_json::json!(row.get::<_,Option<String>>(7)?);
        metadata["collected_by"]=serde_json::json!(collected_by);
        Ok(serde_json::json!({"payment_id":id,"idempotency_key":key,"amount_cents":row.get::<_,i64>(0)?,
            "currency":row.get::<_,String>(1)?,"payment_method":row.get::<_,String>(2)?,
            "external_transaction_id":row.get::<_,Option<String>>(3)?,"metadata":metadata}))
    }).map_err(crate::edit_settlement_recovery::storage_error)
}

fn journaled_edit_refund_envelope(
    conn: &rusqlite::Connection,
    id: &str,
    key: &str,
) -> Result<Value, String> {
    let value=conn.query_row("SELECT p.remote_payment_id,COALESCE(a.amount_cents,CAST(ROUND(a.amount*100) AS INTEGER)),p.currency,a.reason,a.refund_method,a.cash_handler,a.staff_id,a.staff_shift_id FROM payment_adjustments a JOIN order_payments p ON p.id=a.payment_id WHERE a.id=?1",[id],|row|
        Ok(serde_json::json!({"adjustment_id":id,"idempotency_key":key,"payment_id":row.get::<_,Option<String>>(0)?,
            "amount_cents":row.get::<_,i64>(1)?,"currency":row.get::<_,String>(2)?,"reason":row.get::<_,String>(3)?,
            "refund_method":row.get::<_,Option<String>>(4)?,"cash_handler":row.get::<_,Option<String>>(5)?,
            "staff_id":row.get::<_,Option<String>>(6)?,"staff_shift_id":row.get::<_,Option<String>>(7)?})))
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    if value["payment_id"]
        .as_str()
        .is_none_or(|id| uuid::Uuid::parse_str(id).is_err())
    {
        return Err("EDIT_ORIGINAL_PAYMENT_SYNC_REQUIRED".into());
    }
    Ok(value)
}

fn apply_edit_settlement_changes(
    conn: &rusqlite::Connection,
    actual_order_id: &str,
    payload: &OrderEditSettlementPayload,
    prepared: &PreparedEditSettlement,
    action: EditSettlementActionPayload,
    now: &str,
) -> Result<serde_json::Value, String> {
    let actual_order_id = actual_order_id.to_string();
    let merged_items = &prepared.merged_items;
    let next_total = prepared.next_total;
    let next_subtotal = prepared.next_subtotal;
    {
        // What the order's payment status proves, read before this edit
        // changes its total or payments (29/09/2026).
        let coverage = capture_proven_payment_coverage(conn, &actual_order_id)?;
        // Fix 3 (06/10/2026): `original_total_cents` is checked by the server
        // against round(total_amount*100). The cached cents column could be
        // stale after a canonical pull; the REAL total is the value the
        // canonical preflight verified, so the settlement is built from it.
        let original_total: f64 = conn
            .query_row(
                "SELECT COALESCE(total_amount,0) FROM orders WHERE id=?1",
                [&actual_order_id],
                |row| row.get(0),
            )
            .map_err(crate::edit_settlement_recovery::storage_error)?;
        let original_total_cents = Cents::round_half_even(original_total).as_i64();
        let original_paid_cents = Cents::round_half_even(payments::load_principal_paid_for_order(
            conn,
            &actual_order_id,
        )?)
        .as_i64();
        let action_name = match &action {
            EditSettlementActionPayload::Collect { .. } => "collect",
            EditSettlementActionPayload::Refund { .. } => "refund",
            _ => "none",
        };
        if payload.client_event_id.is_some() {
            // The confirmed action must be exactly the difference this edit
            // causes (fix 7); a partly paid order's old balance is never
            // collected through an edit.
            let required = edit_settlement_action_for_cents(
                original_total_cents,
                original_paid_cents + coverage.missing_cents,
                original_paid_cents,
                Cents::round_half_even(next_total).as_i64(),
            );
            if required != action_name {
                return Err("EDIT_SETTLEMENT_EXACT_ACTION_REQUIRED".into());
            }
        }
        let drawer_owner =
            if payload.client_event_id.is_some() && matches!(action_name, "collect" | "refund") {
                Some(edit_drawer_owner(conn)?)
            } else {
                None
            };
        let mut settlement_payments = Vec::new();
        let mut settlement_refunds = Vec::new();

        // Apply order-type / customer / delivery field changes FIRST so the
        // subsequent items/total update and sync-enqueue see the new shape
        // of the row. Without this step the caller's type change (e.g.
        // pickup -> delivery) is silently dropped and the Supabase row
        // keeps the old order_type even though the items/total were edited.
        let applied_order_updates = match payload.order_updates.as_ref() {
            Some(updates) => {
                apply_edit_settlement_order_updates(conn, &actual_order_id, updates, now)?
            }
            None => serde_json::Map::new(),
        };

        update_order_items_in_connection(
            conn,
            &actual_order_id,
            &merged_items,
            payload.order_notes.as_deref(),
            next_total,
            next_subtotal,
            now,
        )?;
        apply_edit_settlement_financial_adjustments(
            conn,
            &actual_order_id,
            payload.financials.as_ref(),
            now,
        )?;
        refresh_edited_order_vat(conn, &actual_order_id, payload.financials.as_ref());

        let stale_payment_ids = if should_resolve_stale_overpay_payments_before_edit_action(&action)
        {
            resolve_stale_unsynced_overpay_payments_for_order(conn, &actual_order_id, now)?
        } else {
            Vec::new()
        };
        // A collection is checked against everything the order proved, not
        // only the rows this terminal still holds; a refund against the money
        // those rows hold (it must name one of them).
        let ledger_paid_before = payments::load_principal_paid_for_order(conn, &actual_order_id)?;
        let paid_total_before = ledger_paid_before + coverage.missing_amount();

        match action {
            EditSettlementActionPayload::None | EditSettlementActionPayload::MarkPartial => {}
            EditSettlementActionPayload::Collect {
                payments: payment_rows,
            } => {
                if payment_rows.is_empty() {
                    return Err("EDIT_INVALID_REQUEST".into());
                }
                let recorded_total: f64 = payment_rows.iter().map(|payment| payment.amount).sum();
                let outstanding = (next_total - paid_total_before).max(0.0);
                if (payload.client_event_id.is_some()
                    && Cents::round_half_even(recorded_total)
                        != Cents::round_half_even(outstanding))
                    || recorded_total > outstanding + 0.01
                {
                    return Err("EDIT_COLLECTION_AMOUNT_MISMATCH".into());
                }

                for (index, payment) in payment_rows.into_iter().enumerate() {
                    let amount_cents = Cents::round_half_even(payment.amount).as_i64();
                    let key = payload
                        .client_event_id
                        .as_ref()
                        .map(|event| format!("edit:{event}:payment:{index}"));
                    let mut record_payload = serde_json::json!({
                        "orderId": actual_order_id.clone(),
                        "method": payment.method,
                        "amount": amount_cents as f64 / 100.0,
                        "discountAmount": payment.discount_amount.unwrap_or(0.0),
                        "cashReceived": payment.cash_received,
                        "changeGiven": payment.change_given,
                        "transactionRef": payment.transaction_ref,
                        "paymentOrigin": payment.payment_origin.unwrap_or_else(|| "manual".to_string()),
                        "terminalDeviceId": payment.terminal_device_id,
                        "terminalApproved": payment.terminal_approved.unwrap_or(false),
                        "staffId": payment.staff_id,
                        "staffShiftId": payment.staff_shift_id,
                        "collectedBy": payment.collected_by,
                        "items": payment.items,
                        "idempotencyKey": key,
                    });
                    if let Some((shift, staff)) = drawer_owner.as_ref() {
                        // The till names the drawer owner; the screen's
                        // staff/shift can never select who holds the money.
                        record_payload["staffId"] = serde_json::json!(staff);
                        record_payload["staffShiftId"] = serde_json::json!(shift);
                        record_payload["collectedBy"] = serde_json::json!("cashier_drawer");
                    }
                    let input = payments::build_payment_record_input(&record_payload)?;
                    let mut options = payments::PaymentInsertOptions::local();
                    if matches!(input.collected_by.as_deref(), Some("cashier_drawer")) {
                        options.sync_order_owner_with_payment = false;
                    }
                    options.mark_order_sync_pending_on_owner_change = false;
                    let recorded = payments::record_payment_in_connection(conn, &input, &options)?;
                    if let Some(event) = &payload.client_event_id {
                        settlement_payments.push(journaled_edit_payment_envelope(
                            conn,
                            &recorded.payment_id,
                            key.as_deref().unwrap(),
                            input.collected_by.as_deref(),
                        )?);
                        tag_edit_settlement_child(
                            conn,
                            "payments",
                            &recorded.payment_id,
                            &actual_order_id,
                            event,
                        )?;
                    }
                }
            }
            EditSettlementActionPayload::Refund {
                refunds: refund_rows,
            } => {
                if refund_rows.is_empty() {
                    return Err("EDIT_INVALID_REQUEST".into());
                }
                let refund_total: f64 = refund_rows.iter().map(|refund| refund.amount).sum();
                let required_refund =
                    edit_settlement_required_refund(ledger_paid_before, next_total);
                let exact_mismatch = payload.client_event_id.is_some()
                    && Cents::round_half_even(refund_total)
                        != Cents::round_half_even(required_refund);
                if exact_mismatch || (refund_total - required_refund).abs() > 0.01 {
                    return Err("EDIT_REFUND_AMOUNT_MISMATCH".into());
                }

                for (index, refund) in refund_rows.into_iter().enumerate() {
                    let amount_cents = Cents::round_half_even(refund.amount).as_i64();
                    let key = payload
                        .client_event_id
                        .as_ref()
                        .map(|event| format!("edit:{event}:refund:{index}"));
                    let mut refund_payload = serde_json::json!({
                        "paymentId": refund.payment_id,
                        "amount": amount_cents as f64 / 100.0,
                        "reason": refund.reason,
                        "refundMethod": refund.refund_method,
                        "cashHandler": refund.cash_handler,
                        "staffId": refund.staff_id,
                        "staffShiftId": refund.staff_shift_id,
                        "adjustmentContext": "edit_settlement",
                        "idempotencyKey": key,
                    });
                    if let Some((shift, staff)) = drawer_owner.as_ref() {
                        let courier_cash =
                            crate::refunds::courier_still_holds_order_cash(conn, &actual_order_id)?;
                        let method = match refund_payload["refundMethod"].as_str() {
                            Some(method) => method.to_string(),
                            None => conn
                                .query_row(
                                    "SELECT method FROM order_payments WHERE id=?1",
                                    [refund_payload["paymentId"]
                                        .as_str()
                                        .ok_or("EDIT_INVALID_REQUEST")?],
                                    |row| row.get::<_, String>(0),
                                )
                                .map_err(crate::edit_settlement_recovery::storage_error)?,
                        };
                        let driver_handler = courier_cash
                            && (method.eq_ignore_ascii_case("cash")
                                || refund_payload["cashHandler"].as_str() == Some("driver_shift"));
                        if !driver_handler {
                            refund_payload["staffId"] = serde_json::json!(staff);
                            refund_payload["staffShiftId"] = serde_json::json!(shift);
                            refund_payload["cashHandler"] = serde_json::json!("cashier_drawer");
                        }
                    }
                    let recorded = refunds::refund_payment_in_connection(conn, &refund_payload)?;
                    if let Some(event) = &payload.client_event_id {
                        let adjustment = recorded["adjustmentId"]
                            .as_str()
                            .ok_or("EDIT_SETTLEMENT_ADJUSTMENT_ID_REQUIRED")?;
                        settlement_refunds.push(journaled_edit_refund_envelope(
                            conn,
                            adjustment,
                            key.as_deref().unwrap(),
                        )?);
                        tag_edit_settlement_child(
                            conn,
                            "payment_adjustments",
                            adjustment,
                            &actual_order_id,
                            event,
                        )?;
                    }
                }
            }
        }

        let snapshot =
            refresh_order_payment_snapshot_with_coverage(conn, &actual_order_id, now, &coverage)?;
        let required_action = determine_edit_settlement_required_action_for_ledger(
            snapshot.effective_paid,
            snapshot.ledger_paid,
            next_total,
        );
        let mut sync_extra_fields = applied_order_updates;
        if let (Some(event), Some(version)) = (&payload.client_event_id, payload.expected_version) {
            sync_extra_fields.insert("client_event_id".into(), serde_json::json!(event));
            sync_extra_fields.insert("expected_version".into(), serde_json::json!(version));
            if payload.expected_local_version.is_some() && payload.order_notes.is_none() {
                let (notes, instructions): (Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT notes,special_instructions FROM orders WHERE id=?1",
                        [&actual_order_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(crate::edit_settlement_recovery::storage_error)?;
                sync_extra_fields.insert("notes".into(), serde_json::json!(notes));
                sync_extra_fields.insert(
                    "special_instructions".into(),
                    serde_json::json!(instructions),
                );
            }
            let status: String = conn
                .query_row(
                    "SELECT status FROM orders WHERE id=?1",
                    [&actual_order_id],
                    |row| row.get(0),
                )
                .map_err(crate::edit_settlement_recovery::storage_error)?;
            sync_extra_fields.insert("status".into(), serde_json::json!(status));
            let currency = crate::fiscal::payload_builder::resolve_order_payment_currency(
                conn,
                &actual_order_id,
            )?
            .or(crate::shifts::recorded_operating_currency(
                conn,
                "orders",
                &actual_order_id,
            )?)
            .ok_or("ORDER_CURRENCY_UNAVAILABLE")?;
            sync_extra_fields.insert("settlement_context".into(),serde_json::json!({"version":1,"kind":"pos_edit_settlement",
                "client_event_id":event,"action":action_name,"original_total_cents":original_total_cents,
                "original_paid_cents":original_paid_cents,"next_total_cents":Cents::round_half_even(next_total).as_i64(),
                "currency":currency,"payments":settlement_payments,"refunds":settlement_refunds}));
        }
        for (key, value) in
            edit_settlement_financial_sync_fields(payload.financials.as_ref(), next_subtotal)
        {
            sync_extra_fields.insert(key, value);
        }
        enqueue_order_edit_sync(
            conn,
            &actual_order_id,
            &merged_items,
            payload.order_notes.as_deref(),
            next_total,
            next_subtotal,
            payment_status_to_push(&coverage, &snapshot),
            snapshot.derived_method.as_deref(),
            &sync_extra_fields,
        )?;

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id.clone(),
            "nextTotal": next_total,
            "paidTotal": snapshot.effective_paid,
            "paymentStatus": snapshot.status,
            "paymentMethod": snapshot.method_label(),
            "requiredAction": required_action,
            "stalePaymentIdsVoided": stale_payment_ids,
            "frozenItems": merged_items,
        }))
    }
}

/// "Refresh the order from the server" (Tomikro 25–26/10/2026: the refusal
/// asked for a refresh, and no refresh re-read the server). The server's
/// canonical snapshot replaces the till's mirror of one order while nothing
/// of it waits to be sent; recorded money is never rewritten (the ledger
/// restore runs first, and a payment difference refuses). The cashier then
/// opens the order again and retries the edit.
#[tauri::command]
pub async fn orders_refresh_from_server(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let request = arg0.unwrap_or_else(|| serde_json::json!({}));
    let result = match value_str(&request, &["orderId", "order_id"]) {
        Some(order) => refresh_order_from_server(order, &app).await,
        None => Err(EditRefusal::from("Missing orderId")),
    };
    match &result {
        Ok(response) => {
            if let Some(order) = response["orderId"].as_str() {
                let db = app.state::<db::DbState>();
                if let Ok(order_json) = sync::get_order_by_id(&db, order) {
                    let _ = app.emit("order_realtime_update", order_json);
                }
            }
        }
        Err(refusal) => crate::edit_settlement_recovery::log_edit_refusal("refresh", refusal),
    }
    result.map_err(|refusal| refusal.code)
}

/// Refusals the renderer decides itself (a second preview's quote or version
/// differs, no quote) leave the same fixed-code support event. Only listed
/// codes and field names cross; anything else is unclassified.
#[tauri::command]
pub async fn orders_report_edit_refusal(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let request = arg0.unwrap_or_else(|| serde_json::json!({}));
    let code = match request["refusal"].as_str().unwrap_or("") {
        code @ ("EDIT_CANONICAL_QUOTE_CHANGED"
        | "EDIT_CANONICAL_QUOTE_REQUIRED"
        | "EDIT_CANONICAL_PREFLIGHT_REQUIRED"
        | "EDIT_CANONICAL_ORIGINAL_CHANGED"
        | "EDIT_CANONICAL_SNAPSHOT_INVALID"
        | "EDIT_SETTLEMENT_VERSION_CHANGED") => code,
        _ => "EDIT_INVALID_REFUSAL_REPORT",
    };
    let field = request["field"].as_str().and_then(|field| {
        crate::edit_settlement_recovery::EDIT_REFUSAL_FIELDS
            .iter()
            .copied()
            .find(|known| *known == field)
    });
    crate::edit_settlement_recovery::log_edit_refusal("renderer", &EditRefusal::at(code, field));
    Ok(serde_json::json!({"success": true}))
}

async fn refresh_order_from_server(
    order_raw: String,
    app: &tauri::AppHandle,
) -> Result<serde_json::Value, EditRefusal> {
    {
        let db = app.state::<db::DbState>();
        restore_payment_ledger_before_payment_decision(&db, &order_raw, LedgerRestoreStep::Write)
            .await;
    }
    let lookup = crate::main_thread::shared();
    let (order, remote, verified) = run_blocking_command(
        "orders_refresh_from_server",
        move || -> Result<(String, String, crate::table_session_cache::Scope), EditRefusal> {
            let db = lookup.state::<db::DbState>();
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let order = resolve_renderer_order_id(&conn, &order_raw)?;
            let remote: Option<String> = conn
                .query_row(
                    "SELECT NULLIF(TRIM(COALESCE(supabase_id,'')),'') FROM orders WHERE id=?1",
                    [&order],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            let remote = remote
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                .ok_or(EditRefusal::at(
                    "EDIT_ORIGINAL_PAYMENT_SYNC_REQUIRED",
                    Some("sync_status"),
                ))?;
            if crate::edit_settlement_recovery::order_has_local_queue(&conn, &order)? {
                return Err(EditRefusal::at(
                    "EDIT_PREVIOUS_SETTLEMENT_SYNC_REQUIRED",
                    Some("sync_status"),
                ));
            }
            Ok((
                order,
                remote,
                crate::table_session_cache::current_scope(&conn)?,
            ))
        },
    )
    .await?;
    let answer = {
        let db = app.state::<db::DbState>();
        crate::admin_fetch_detailed(
            Some(&db),
            &format!("/api/pos/orders/edit-capabilities?order_id={remote}"),
            "GET",
            None,
        )
        .await
        .map_err(|_| "POS_ORDER_EDIT_SNAPSHOT_UNAVAILABLE")?
    };
    let snapshot = answer.get("data").cloned().unwrap_or(answer);
    if !snapshot["order"].is_object() {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_SNAPSHOT_INVALID",
            Some("items"),
        ));
    }
    let apply = crate::main_thread::shared();
    run_blocking_command(
        "orders_refresh_from_server",
        move || -> Result<serde_json::Value, EditRefusal> {
            let db = apply.state::<db::DbState>();
            let _lease = crate::repairs::acquire_terminal_binding_lease()?;
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let current = crate::table_session_cache::current_scope(&conn)?;
            if current.organization != verified.organization
                || current.branch != verified.branch
                || current.terminal != verified.terminal
            {
                return Err("CHECKOUT_DRAFT_SCOPE_CHANGED".into());
            }
            let refreshed = crate::edit_settlement_recovery::refresh_order_from_canonical(
                &conn, &order, &snapshot,
            )?;
            Ok(serde_json::json!({"success":true,"orderId":order,"refreshed":refreshed}))
        },
    )
    .await
}

#[tauri::command]
pub async fn order_update_financials(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let payload = parse_order_update_financials_payload(arg0)?;
    // A paid order whose local mirror lost rows is restored from the server
    // ledger first, so the new totals are compared with the whole ledger.
    restore_payment_ledger_before_payment_decision(
        &db,
        &payload.order_id,
        LedgerRestoreStep::Write,
    )
    .await;
    let now = Utc::now().to_rfc3339();

    let (response, actual_order_id) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        update_order_financials_in_connection(&conn, &payload, &now)?
    };

    if let Ok(order_json) = sync::get_order_by_id(&db, &actual_order_id) {
        let _ = app.emit("order_realtime_update", order_json);
    }

    Ok(response)
}

/// Recompute and store a local order's VAT from its own lines after a local
/// write changed its items or money (07/10/2026), keeping `fallback_cents`
/// (what the write stored) when the order cannot be computed (no lines).
pub(crate) fn refreshed_local_order_vat_cents(
    conn: &rusqlite::Connection,
    order_id: &str,
    fallback_cents: i64,
) -> i64 {
    match crate::fiscal::greece_vat::refresh_local_order_vat(conn, order_id) {
        Ok(cents) => cents,
        Err(error) => {
            tracing::warn!(
                order_id = %order_id,
                error = %error,
                "Order VAT not recomputed after a local edit; the stored value stays"
            );
            fallback_cents
        }
    }
}

/// The transactional body of [`order_update_financials`]. Returns the IPC
/// response and the resolved local order id.
fn update_order_financials_in_connection(
    conn: &rusqlite::Connection,
    payload: &OrderUpdateFinancialsPayload,
    now: &str,
) -> Result<(serde_json::Value, String), String> {
    let discount_amount = payload.discount_amount.unwrap_or(0.0).max(0.0);
    let discount_percentage = payload.discount_percentage.unwrap_or(0.0).max(0.0);
    // The renderer's figure is only a fallback: the order's VAT is recomputed
    // from its own lines below (07/10/2026).
    let tax_amount = payload.tax_amount.unwrap_or(0.0).max(0.0);
    let delivery_fee = payload.delivery_fee.unwrap_or(0.0).max(0.0);
    let tip_amount = payload.tip_amount.unwrap_or(0.0).max(0.0);
    // Prices include VAT: the subtotal holds it, nothing sits on top.
    let subtotal = payload
        .subtotal
        .unwrap_or_else(|| {
            (payload.total_amount + discount_amount
                - crate::fiscal::greece_vat::vat_added_on_top_of_subtotal(tax_amount)
                - delivery_fee
                - tip_amount)
                .max(0.0)
        })
        .max(0.0);

    let actual_order_id = resolve_renderer_order_id(conn, &payload.order_id)?;
    payments::ensure_ecommerce_order_mutation_allowed(conn, &actual_order_id, None)?;
    if room_charge_is_unconfirmed(conn, &actual_order_id)? {
        return Err("FOLIO_CHARGE_RECONCILIATION_REQUIRED: synchronize the room charge before changing its amount.".to_string());
    }
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    // W4c dual-write: 6 monetary REAL columns mirror onto cents siblings.
    let edit_total_amount_cents = Cents::round_half_even(payload.total_amount).as_i64();
    let edit_subtotal_cents = Cents::round_half_even(subtotal).as_i64();
    let edit_discount_amount_cents = Cents::round_half_even(discount_amount).as_i64();
    let edit_tax_amount_cents = Cents::round_half_even(tax_amount).as_i64();
    let edit_delivery_fee_cents = Cents::round_half_even(delivery_fee).as_i64();
    let edit_tip_amount_cents = Cents::round_half_even(tip_amount).as_i64();
    let result = (|| -> Result<serde_json::Value, String> {
        // What the order's payment status proves, read before the new totals
        // are written (29/09/2026).
        let coverage = capture_proven_payment_coverage(conn, &actual_order_id)?;
        conn.execute(
            "UPDATE orders
             SET total_amount = ?1, total_amount_cents = ?2,
                 subtotal = ?3, subtotal_cents = ?4,
                 discount_amount = ?5, discount_amount_cents = ?6,
                 discount_percentage = ?7,
                 tax_amount = ?8, tax_amount_cents = ?9,
                 delivery_fee = ?10, delivery_fee_cents = ?11,
                 tip_amount = ?12, tip_amount_cents = ?13,
                 sync_status = 'pending',
                 updated_at = ?14
             WHERE id = ?15",
            rusqlite::params![
                payload.total_amount,
                edit_total_amount_cents,
                subtotal,
                edit_subtotal_cents,
                discount_amount,
                edit_discount_amount_cents,
                discount_percentage,
                tax_amount,
                edit_tax_amount_cents,
                delivery_fee,
                edit_delivery_fee_cents,
                tip_amount,
                edit_tip_amount_cents,
                now,
                actual_order_id,
            ],
        )
        .map_err(|e| format!("update order financials: {e}"))?;
        // The order's VAT follows its new discount and fees from its own
        // lines, as the server computes it (07/10/2026). It moves no money.
        let tax_amount_cents =
            refreshed_local_order_vat_cents(conn, &actual_order_id, edit_tax_amount_cents);

        let stale_payment_ids =
            resolve_stale_unsynced_overpay_payments_for_order(conn, &actual_order_id, now)?;
        let snapshot =
            refresh_order_payment_snapshot_with_coverage(conn, &actual_order_id, now, &coverage)?;

        // W4d-iv additive emission: every monetary field carries its
        // snake_case_cents sibling alongside the legacy camelCase float.
        let mut sync_payload = serde_json::json!({
            "orderId": actual_order_id,
            "totalAmount": payload.total_amount,
            "total_amount_cents": Cents::round_half_even(payload.total_amount).as_i64(),
            "subtotal": subtotal,
            "subtotal_cents": Cents::round_half_even(subtotal).as_i64(),
            "discountAmount": discount_amount,
            "discount_amount_cents": Cents::round_half_even(discount_amount).as_i64(),
            "discountPercentage": discount_percentage,
            "taxAmount": Cents::new(tax_amount_cents).to_f64_dp2(),
            "tax_amount_cents": tax_amount_cents,
            "deliveryFee": delivery_fee,
            "delivery_fee_cents": Cents::round_half_even(delivery_fee).as_i64(),
            "tipAmount": tip_amount,
            "tip_amount_cents": Cents::round_half_even(tip_amount).as_i64(),
        });
        // Only what the ledger (or this write) proves rides along; see
        // `payment_status_to_push`.
        if let Some(fields) = sync_payload.as_object_mut() {
            if let Some(status) = payment_status_to_push(&coverage, &snapshot) {
                fields.insert("paymentStatus".to_string(), serde_json::json!(status));
            }
            if let Some(method) = snapshot.derived_method.as_deref() {
                fields.insert("paymentMethod".to_string(), serde_json::json!(method));
            }
        }
        enqueue_order_sync_payload(conn, &actual_order_id, &sync_payload)
            .map_err(|e| format!("enqueue order financial sync: {e}"))?;

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id.clone(),
            "paymentStatus": snapshot.status,
            "paymentMethod": snapshot.method_label(),
            "paidTotal": snapshot.effective_paid,
            "stalePaymentIdsVoided": stale_payment_ids,
        }))
    })();

    match result {
        Ok(value) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
            Ok((value, actual_order_id))
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Refusal to delete an order that has payment records (item D6, founder rule
/// 30/09 and 01/10/2026: a payment record is never missing). Deleting the
/// order took its payment rows with it (`ON DELETE CASCADE`), or left them
/// pointing at nothing: money the drawer counted, a card the customer was
/// charged, a void or a set-aside decision, gone from this till.
pub(crate) const ORDER_HAS_PAYMENT_RECORDS: &str = "ORDER_HAS_PAYMENT_RECORDS";

/// Refuse to delete an order that has ANY payment row, whatever its status
/// (completed, voided, refunded, set aside). Every per-order delete path runs
/// it: the renderer's `order_delete` (the admin's realtime delete broadcast)
/// and the server tombstones of the pull and of "Clean up deleted orders".
pub(crate) fn ensure_order_has_no_payment_records(
    conn: &rusqlite::Connection,
    local_order_id: &str,
) -> Result<(), String> {
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id = ?1",
            rusqlite::params![local_order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("read the order's payment records before a delete: {e}"))?;
    if rows > 0 {
        return Err(format!(
            "{ORDER_HAS_PAYMENT_RECORDS}: this order has {rows} payment record(s); it is not deleted, so they are never orphaned."
        ));
    }
    Ok(())
}

/// What a deletion the server announced did to the local order (shared rule
/// R7, round 3, 01/10/2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerDeletionOutcome {
    /// It had no payment rows and lay in the open period: deleted here too.
    Deleted,
    /// It has payment rows or lies inside a closed Z: kept, hidden as deleted
    /// (`orders.server_deleted_at`, v93). Its payment rows keep counting.
    KeptHidden,
}

/// Does a deletion the server announced keep this order on the till (shared
/// rule R7; founder rule 30/09 and 01/10/2026: a till never deletes an order
/// that has payment rows or lies inside a closed Z)? Payment rows of ANY
/// status count ([`ensure_order_has_no_payment_records`]); "inside a closed
/// Z" is created before the last Z this till ran
/// (`business_day::last_z_anchor_utc`): the Z already reported it, and the
/// rollover keeps such rows for the retention view.
pub(crate) fn server_deletion_keeps_order(
    conn: &rusqlite::Connection,
    local_order_id: &str,
) -> Result<bool, String> {
    if ensure_order_has_no_payment_records(conn, local_order_id).is_err() {
        return Ok(true);
    }
    // A canonical tombstone hides table history using R7, preserving the
    // parent and audit trail even when no money was ever collected.
    if ensure_table_history_delete_allowed(conn, local_order_id).is_err() {
        return Ok(true);
    }
    let Some(last_z) = crate::business_day::last_z_anchor_utc(conn) else {
        return Ok(false);
    };
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM orders
              WHERE id = ?1
                AND datetime(created_at) < datetime(?2)
         )",
        rusqlite::params![local_order_id, last_z],
        |row| row.get(0),
    )
    .map_err(|e| format!("read whether a closed Z holds the order: {e}"))
}

/// Keep a server-deleted order, hidden as deleted (shared rule R7): the
/// order lists skip it (`sync::get_all_orders_since_utc`), its payment rows
/// keep counting in the drawer, the shift and the Z. `updated_at` is left
/// alone, so the order never moves between Z windows. The first deletion's
/// time is kept.
pub(crate) fn hide_server_deleted_order(
    conn: &rusqlite::Connection,
    local_order_id: &str,
    now: &str,
) -> Result<(), String> {
    conn.execute(
        "UPDATE orders
         SET server_deleted_at = COALESCE(server_deleted_at, ?1)
         WHERE id = ?2",
        rusqlite::params![now, local_order_id],
    )
    .map_err(|e| format!("hide the server-deleted order {local_order_id}: {e}"))?;
    Ok(())
}

/// Apply a deletion the server announced to one local order (shared rule R7):
/// an order with payment rows or inside a closed Z is kept and hidden as
/// deleted (`orders.server_deleted_at`; the order lists skip it, its payment
/// rows keep counting); any other order is deleted with its queue rows. Every
/// server deletion path runs it: the pull's tombstones, "Clean up deleted
/// orders" and the admin's realtime delete broadcast (`order_delete`). A
/// repair settlement is never reached here (its callers skip it).
pub(crate) fn apply_server_order_deletion(
    conn: &rusqlite::Connection,
    local_order_id: &str,
    now: &str,
) -> Result<ServerDeletionOutcome, String> {
    if server_deletion_keeps_order(conn, local_order_id)? {
        hide_server_deleted_order(conn, local_order_id, now)?;
        return Ok(ServerDeletionOutcome::KeptHidden);
    }
    // Queue rows have no FK cascade to orders.
    conn.execute(
        "DELETE FROM sync_queue WHERE entity_type = 'order' AND entity_id = ?1",
        rusqlite::params![local_order_id],
    )
    .map_err(|e| format!("delete order queue rows for {local_order_id}: {e}"))?;
    conn.execute(
        "DELETE FROM sync_queue
         WHERE entity_type = 'payment'
           AND entity_id IN (SELECT id FROM order_payments WHERE order_id = ?1)",
        rusqlite::params![local_order_id],
    )
    .map_err(|e| format!("delete payment queue rows for {local_order_id}: {e}"))?;
    conn.execute(
        "DELETE FROM sync_queue
         WHERE entity_type = 'payment_adjustment'
           AND entity_id IN (SELECT id FROM payment_adjustments WHERE order_id = ?1)",
        rusqlite::params![local_order_id],
    )
    .map_err(|e| format!("delete payment-adjustment queue rows for {local_order_id}: {e}"))?;
    let deleted = conn
        .execute(
            "DELETE FROM orders
             WHERE id = ?1
               AND lower(trim(COALESCE(order_context, ''))) <> 'repair_settlement'",
            rusqlite::params![local_order_id],
        )
        .map_err(|e| format!("delete ordinary local order {local_order_id}: {e}"))?;
    if deleted != 1 {
        return Err(format!(
            "local deleted-order target {local_order_id} changed classification during the delete"
        ));
    }
    Ok(ServerDeletionOutcome::Deleted)
}

#[tauri::command]
pub async fn order_delete(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_delete", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_order_delete_payload(arg0, arg1)?;
        let order_id_raw = payload.order_id;

        let mut kept_hidden = false;
        let actual_order_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let actual_order_id = resolve_renderer_deletable_order_id(&conn, &order_id_raw)?;
            if let Some(id) = actual_order_id.as_ref() {
                payments::ensure_ecommerce_order_mutation_allowed(&conn, id, None)?;
            }
            // R7 (round 3, 01/10/2026): the admin's delete broadcast is a server
            // deletion. An order with payment rows or inside a closed Z is kept,
            // hidden as deleted; any other order is deleted here too.
            if let Some(actual_id) = actual_order_id.as_ref() {
                if server_deletion_keeps_order(&conn, actual_id)? {
                    hide_server_deleted_order(&conn, actual_id, &Utc::now().to_rfc3339())?;
                    kept_hidden = true;
                }
            }
            if let Some(actual_id) = actual_order_id.as_ref().filter(|_| !kept_hidden) {
                conn.execute(
                    "DELETE FROM orders WHERE id = ?1",
                    rusqlite::params![actual_id],
                )
                .map_err(|e| format!("delete order: {e}"))?;
                // Electron parity: order delete remains local-only.
                // Also purge stale queued order delete operations so they cannot poison
                // /api/pos/orders/sync (which only accepts insert/update).
                delete_renderer_order_delete_queue_rows(&conn, actual_id)?;
                // Compatibility cleanup for historical pre-parity order delete rows.
                conn.execute(
                    "DELETE FROM sync_queue
                 WHERE entity_type = 'order'
                   AND operation = 'delete'
                   AND (entity_id = ?1 OR status IN ('pending', 'in_progress', 'failed', 'deferred'))
                   AND NOT EXISTS (
                       SELECT 1 FROM orders
                       WHERE (orders.id = sync_queue.entity_id
                              OR orders.supabase_id = sync_queue.entity_id)
                         AND lower(trim(COALESCE(orders.order_context, ''))) = 'repair_settlement'
                   )",
                    rusqlite::params![actual_id],
                )
                .map_err(|e| format!("delete legacy renderer order queue rows: {e}"))?;
            }
            actual_order_id
        };

        if let Some(actual_id) = actual_order_id.as_ref() {
            let _ = app.emit("order_deleted", serde_json::json!({ "orderId": actual_id }));
        }

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id,
            "keptHidden": kept_hidden
        }))
    })
    .await
}

#[tauri::command]
pub async fn order_save_from_remote(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    save_remote_order(arg0, &db, &app, |order| {
        let _ = app.emit("order_created", order);
    })
    .await
}

pub(crate) async fn save_remote_order(
    arg0: Option<Value>,
    db: &db::DbState,
    print_invalidator: &dyn print::PrintQueueInvalidator,
    publish_order: impl FnOnce(Value) + Send,
) -> Result<Value, String> {
    let payload = arg0.ok_or("Missing order payload")?;
    let order_data = payload
        .get("orderData")
        .cloned()
        .unwrap_or_else(|| payload.clone());
    ensure_renderer_order_payload_is_not_repair_settlement(&payload)?;
    ensure_renderer_order_payload_is_not_repair_settlement(&order_data)?;
    let suppress_auto_print = value_bool_any(
        &payload,
        &[
            "suppressAutoPrint",
            "suppress_auto_print",
            "skipAutoPrint",
            "skip_auto_print",
        ],
    )
    .or_else(|| {
        value_bool_any(
            &order_data,
            &[
                "suppressAutoPrint",
                "suppress_auto_print",
                "skipAutoPrint",
                "skip_auto_print",
            ],
        )
    })
    .unwrap_or(false);
    let remote_id = value_str(&order_data, &["id", "supabase_id", "supabaseId"])
        .ok_or("Missing remote order id")?;

    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        if !sync::remote_order_visible_to_current_terminal(&conn, &order_data)? {
            tracing::debug!(
                remote_id = %remote_id,
                "Ignoring remote order outside current isolated terminal scope"
            );
            return Ok(serde_json::json!({
                "success": true,
                "ignored": true,
                "reason": "outside_terminal_scope"
            }));
        }
    }

    if crate::hotel_folio::is_settlement(&order_data) {
        let local_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            crate::hotel_folio::import(&conn, &order_data)?
        };
        if order_data.get("status").and_then(Value::as_str) != Some("cancelled") {
            // The import label never stands in for money. Resume restores the
            // canonical receipts through the existing ledger mirror owner.
            // Hotel simulation: the cause used to be dropped here, so a blocked folio
            // checkout («payments are still being restored») left nothing to diagnose.
            tokio::time::timeout(
                Duration::from_secs(15),
                sync::repair_local_payment_mirrors_for_orders(db, &[local_id.clone()]),
            )
            .await
            .map_err(|_| {
                tracing::warn!(order_id = %local_id, "Folio settlement import: payment mirror repair timed out");
                "PAYMENT_MIRROR_PENDING".to_string()
            })?
            .map_err(|error| {
                tracing::warn!(order_id = %local_id, %error, "Folio settlement import: payment mirror repair failed");
                "PAYMENT_MIRROR_PENDING".to_string()
            })?;
        }
        return Ok(serde_json::json!({"success":true,"orderId":local_id}));
    }
    let existing_local_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let existing_local_id =
            resolve_existing_local_order_for_remote(&conn, &remote_id, &order_data)?;
        if let Some(local_id) = existing_local_id.as_ref() {
            let now = Utc::now().to_rfc3339();
            ensure_renderer_order_is_not_repair_settlement(&conn, local_id)?;
            attach_remote_order_identity_to_local(&conn, local_id, &remote_id, &order_data, &now)?;
            sync::stamp_remote_folio_charge(&conn, local_id, &order_data)?;
        }
        existing_local_id
    };
    if let Some(local_id) = existing_local_id {
        return Ok(serde_json::json!({
            "success": true,
            "orderId": local_id,
            "alreadyExists": true
        }));
    }

    let local_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let items = order_data
        .get("items")
        .or_else(|| order_data.get("order_items"))
        .or_else(|| order_data.get("orderItems"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    let items_json = match &items {
        Value::String(raw) => raw.clone(),
        value => serde_json::to_string(value).unwrap_or_else(|_| "[]".to_string()),
    };

    let order_number = value_str(&order_data, &["order_number", "orderNumber"]);
    let display_order_number =
        value_str(&order_data, &["display_order_number", "displayOrderNumber"])
            .or_else(|| order_number.clone());
    let customer_name = value_str(&order_data, &["customer_name", "customerName"]);
    let customer_phone = value_str(&order_data, &["customer_phone", "customerPhone"]);
    let customer_email = value_str(&order_data, &["customer_email", "customerEmail"]);
    let total_amount = value_f64(&order_data, &["total_amount", "totalAmount"]).unwrap_or(0.0);
    let remote_tax = value_f64(&order_data, &["tax_amount", "taxAmount"]);
    let remote_tax_present = remote_tax.is_some();
    let tax_amount = remote_tax.unwrap_or(0.0);
    let subtotal = value_f64(&order_data, &["subtotal"]).unwrap_or(0.0);
    let status = normalize_status_for_storage(
        &value_str(&order_data, &["status"]).unwrap_or_else(|| "pending".to_string()),
    );
    let order_type =
        value_str(&order_data, &["order_type", "orderType"]).unwrap_or_else(|| "pickup".into());
    let table_number = value_str(&order_data, &["table_number", "tableNumber"]);
    let table_id = value_str(&order_data, &["table_id", "tableId"]);
    let table_session_id = value_str(&order_data, &["table_session_id", "tableSessionId"]);
    let guest_count = value_i64(&order_data, &["guest_count", "guestCount"]);
    let delivery_address = value_str(
        &order_data,
        &["delivery_address", "deliveryAddress", "address"],
    );
    let delivery_city = value_str(&order_data, &["delivery_city", "deliveryCity"]);
    let delivery_postal_code =
        value_str(&order_data, &["delivery_postal_code", "deliveryPostalCode"]);
    let delivery_floor = value_str(&order_data, &["delivery_floor", "deliveryFloor"]);
    let delivery_notes = value_str(&order_data, &["delivery_notes", "deliveryNotes"]);
    let name_on_ringer = value_str(&order_data, &["name_on_ringer", "nameOnRinger"]);
    let special_instructions = value_str(&order_data, &["special_instructions", "notes"]);
    let estimated_time = value_i64(&order_data, &["estimated_time", "estimatedTime"]);
    // The server's label in this terminal's vocabulary (`completed` is `paid`).
    let payment_status = sync::normalize_payment_status_for_sync(
        value_str(&order_data, &["payment_status", "paymentStatus"]).as_deref(),
    );
    let payment_method = value_str(&order_data, &["payment_method", "paymentMethod"]);
    let payment_tx_id = value_str(
        &order_data,
        &["payment_transaction_id", "paymentTransactionId"],
    );
    let staff_shift_id = value_str(&order_data, &["staff_shift_id", "staffShiftId"]);
    let staff_id = value_str(&order_data, &["staff_id", "staffId"]);
    let driver_id = value_str(&order_data, &["driver_id", "driverId"]);
    let driver_name = value_str(&order_data, &["driver_name", "driverName"]);
    let discount_pct =
        value_f64(&order_data, &["discount_percentage", "discountPercentage"]).unwrap_or(0.0);
    let discount_amount =
        value_f64(&order_data, &["discount_amount", "discountAmount"]).unwrap_or(0.0);
    let tax_rate = value_f64(&order_data, &["tax_rate", "taxRate"]);
    let delivery_fee = value_f64(&order_data, &["delivery_fee", "deliveryFee"]).unwrap_or(0.0);
    let branch_id = value_str(&order_data, &["branch_id", "branchId"])
        .or_else(|| storage::get_credential("branch_id"));
    let terminal_id = value_str(&order_data, &["terminal_id", "terminalId"])
        .or_else(|| storage::get_credential("terminal_id"));
    let owner_terminal_id = value_str(&order_data, &["owner_terminal_id", "ownerTerminalId"]);
    let source_terminal_id = value_str(&order_data, &["source_terminal_id", "sourceTerminalId"]);
    let client_request_id = remote_order_client_identity_candidates(&order_data)
        .into_iter()
        .next();
    let plugin = value_str(
        &order_data,
        &["plugin", "platform", "order_plugin", "orderPlatform"],
    );
    let external_plugin_order_id = value_str(
        &order_data,
        &[
            "external_plugin_order_id",
            "externalPluginOrderId",
            "external_platform_order_id",
            "externalPlatformOrderId",
        ],
    );
    let integration_environment = value_str(
        &order_data,
        &["integration_environment", "integrationEnvironment"],
    )
    .filter(|value| value == "sandbox" || value == "production")
    .unwrap_or_else(|| "production".to_string());
    let is_test = value_bool_any(&order_data, &["is_test", "isTest"])
        .unwrap_or(integration_environment == "sandbox");
    let suppress_auto_print = suppress_auto_print || is_test;
    let is_ghost = order_data
        .get("is_ghost")
        .or_else(|| order_data.get("isGhost"))
        .and_then(|value| {
            if let Some(flag) = value.as_bool() {
                return Some(flag);
            }
            if let Some(flag) = value.as_i64() {
                return Some(flag == 1);
            }
            value.as_str().and_then(|flag| {
                let normalized = flag.trim().to_ascii_lowercase();
                if matches!(normalized.as_str(), "true" | "1" | "yes" | "on") {
                    Some(true)
                } else if matches!(normalized.as_str(), "false" | "0" | "no" | "off") {
                    Some(false)
                } else {
                    None
                }
            })
        })
        .unwrap_or(false);
    let ghost_source = value_str(&order_data, &["ghost_source", "ghostSource"]);
    let ghost_metadata = attach_kiosk_payment_method_to_metadata(
        order_data
            .get("ghost_metadata")
            .or_else(|| order_data.get("ghostMetadata")),
        payment_method.as_deref(),
    );
    let (tip_amount, tip_amount_cents) = sync::remote_order_insert_tip(
        &order_data,
        total_amount,
        plugin.as_deref(),
        &order_type,
        ghost_metadata.as_deref(),
    );
    let created_at = value_str(&order_data, &["created_at", "createdAt"]).unwrap_or(now.clone());
    let updated_at = value_str(&order_data, &["updated_at", "updatedAt"]).unwrap_or(now.clone());

    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        // W4c dual-write: 6 monetary REAL columns mirror onto cents siblings.
        let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
        let tax_amount_cents = Cents::round_half_even(tax_amount).as_i64();
        let subtotal_cents = Cents::round_half_even(subtotal).as_i64();
        let discount_amount_cents = Cents::round_half_even(discount_amount).as_i64();
        let delivery_fee_cents = Cents::round_half_even(delivery_fee).as_i64();
        conn.execute(
            "INSERT INTO orders (
                id, order_number, display_order_number, customer_name, customer_phone, customer_email,
                items,
                total_amount, total_amount_cents,
                tax_amount, tax_amount_cents,
                subtotal, subtotal_cents,
                status,
                order_type, table_number, table_id, table_session_id, guest_count,
                delivery_address, delivery_city, delivery_postal_code, delivery_floor,
                delivery_notes, name_on_ringer, special_instructions,
                created_at, updated_at, estimated_time, supabase_id, sync_status,
                payment_status, payment_transaction_id, staff_shift_id,
                staff_id, driver_id, driver_name, discount_percentage,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                version, terminal_id, owner_terminal_id, source_terminal_id,
                branch_id, client_request_id, plugin, external_plugin_order_id,
                integration_environment, is_test,
                tax_rate,
                delivery_fee, delivery_fee_cents,
                is_ghost, ghost_source, ghost_metadata
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7,
                ?8, ?9,
                ?10, ?11,
                ?12, ?13,
                ?14,
                ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23,
                ?24, ?25, ?26,
                ?27, ?28, ?29, ?30, 'synced',
                ?31, ?32, ?33,
                ?34, ?35, ?36, ?37,
                ?38, ?39,
                ?40, ?41,
                1, ?42, ?43, ?44,
                ?45, ?46, ?47, ?48,
                ?49, ?50,
                ?51,
                ?52, ?53,
                ?54, ?55, ?56
            )",
            rusqlite::params![
                local_id,
                order_number,
                display_order_number,
                customer_name,
                customer_phone,
                customer_email,
                items_json,
                total_amount,
                total_amount_cents,
                tax_amount,
                tax_amount_cents,
                subtotal,
                subtotal_cents,
                status,
                order_type,
                table_number,
                table_id,
                table_session_id,
                guest_count,
                delivery_address,
                delivery_city,
                delivery_postal_code,
                delivery_floor,
                delivery_notes,
                name_on_ringer,
                special_instructions,
                created_at,
                updated_at,
                estimated_time,
                remote_id,
                payment_status,
                payment_tx_id,
                staff_shift_id,
                staff_id,
                driver_id,
                driver_name,
                discount_pct,
                discount_amount,
                discount_amount_cents,
                tip_amount,
                tip_amount_cents,
                terminal_id,
                owner_terminal_id,
                source_terminal_id,
                branch_id,
                client_request_id,
                plugin,
                external_plugin_order_id,
                integration_environment,
                if is_test { 1_i64 } else { 0_i64 },
                tax_rate,
                delivery_fee,
                delivery_fee_cents,
                if is_ghost { 1_i64 } else { 0_i64 },
                ghost_source,
                ghost_metadata,
            ],
        )
        .map_err(|e| format!("save remote order: {e}"))?;
        if remote_tax_present {
            crate::fiscal::greece_vat::adopt_server_order_vat(&conn, &local_id, &order_data);
        }
        if !remote_tax_present {
            // The server row normally carries its canonical VAT; a remote
            // order without one gets the same computation (07/10/2026).
            refreshed_local_order_vat_cents(&conn, &local_id, tax_amount_cents);
        }
        if let Some(currency) = order_data
            .get("currency")
            .and_then(Value::as_str)
            .and_then(crate::fiscal::payload_builder::normalize_currency_code)
        {
            conn.execute(
                "UPDATE orders SET currency = ?1 WHERE id = ?2 AND currency IS NULL",
                rusqlite::params![currency, local_id],
            )
            .map_err(|error| format!("save remote order currency: {error}"))?;
        }
        // R6: a folio-charged order says so from the moment it arrives.
        sync::stamp_remote_folio_charge(&conn, &local_id, &order_data)?;
    }

    if let Ok(order_json) = sync::get_order_by_id(db, &local_id) {
        publish_order(order_json);
    }

    // Skip auto-print for ghost orders and pending/split payment orders (receipt
    // will be printed after split payments are individually recorded).
    let skip_auto_print =
        suppress_auto_print || is_ghost || payment_method.as_deref() == Some("pending");
    if !skip_auto_print && crate::print::is_print_action_enabled(db, "after_order") {
        for entity_type in print::auto_print_entity_types_for_order_type(&order_type) {
            if let Err(error) =
                print::enqueue_print_job(db, entity_type, &local_id, None, print_invalidator)
            {
                tracing::warn!(
                    order_id = %local_id,
                    entity_type = %entity_type,
                    error = %error,
                    "Failed to enqueue remote order auto-print job"
                );
            }
        }
    }

    Ok(serde_json::json!({
        "success": true,
        "orderId": local_id
    }))
}

#[tauri::command]
pub async fn order_fetch_items_from_supabase(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let order_id = payload_arg0_as_string(
        arg0,
        &["orderId", "order_id", "id", "supabaseId", "supabase_id"],
    )
    .or(arg1)
    .ok_or("Missing orderId")?;

    fetch_order_items_for_local_cache(&db, &order_id, true).await
}

/// Shared terminal-authorized read used by the UI and bounded print recovery.
pub(crate) async fn fetch_order_items_for_local_cache(
    db: &db::DbState,
    order_id: &str,
    enrich_catalog: bool,
) -> Result<Value, String> {
    // The underlying REST helper also supports anonymous reads. Food cache
    // hydration must always have the terminal headers and its complete scope.
    #[cfg(not(test))]
    for key in ["terminal_id", "organization_id", "branch_id", "pos_api_key"] {
        if storage::get_credential(key).is_none_or(|value| value.trim().is_empty()) {
            return Err(
                "Food order item fetch requires authenticated terminal configuration".into(),
            );
        }
    }
    fetch_order_items_for_local_cache_with(
        db,
        order_id,
        enrich_catalog,
        |path, params| async move { fetch_supabase_rows(&path, &params).await },
    )
    .await
}

async fn fetch_order_items_for_local_cache_with<F, Fut>(
    db: &db::DbState,
    order_id: &str,
    enrich_catalog: bool,
    fetch_rows: F,
) -> Result<Value, String>
where
    F: Fn(String, Vec<(&'static str, String)>) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let (organization_id, branch_id, _) = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        food_item_fetch_scope(&conn)?
    };

    let local_identity: Option<(String, Option<String>)> = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_renderer_order_is_not_repair_settlement(&conn, &order_id)?;
        conn.query_row(
            "SELECT id, supabase_id FROM orders WHERE id = ?1 OR supabase_id = ?1 LIMIT 1",
            [&order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("check local order before item fetch: {error}"))?
    };
    let remote_order_id = local_identity
        .as_ref()
        .and_then(|(_, remote)| remote.as_deref())
        .filter(|remote| !remote.trim().is_empty())
        .unwrap_or(order_id);

    {
        let remote_orders = fetch_rows(
            "orders".into(),
            vec![
                ("select", "id,order_context,organization_id,branch_id,terminal_id,owner_terminal_id,source_terminal_id".to_string()),
                ("id", format!("eq.{remote_order_id}")),
                ("organization_id", format!("eq.{organization_id}")),
                ("branch_id", format!("eq.{branch_id}")),
                ("limit", "1".to_string()),
            ],
        ).await?;
        let remote_order = remote_orders
            .as_array()
            .filter(|rows| rows.len() == 1)
            .and_then(|rows| rows.first())
            .ok_or("Food item parent order is outside terminal scope or unavailable")?;
        if remote_order.get("id").and_then(Value::as_str) != Some(remote_order_id)
            || remote_order.get("organization_id").and_then(Value::as_str)
                != Some(organization_id.as_str())
            || remote_order.get("branch_id").and_then(Value::as_str) != Some(branch_id.as_str())
        {
            return Err("Food item parent order is outside terminal scope".into());
        }
        if value_str(remote_order, &["order_context", "orderContext"])
            .is_some_and(|context| context.trim().eq_ignore_ascii_case("repair_settlement"))
        {
            return Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string());
        }
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        if !sync::remote_order_visible_to_current_terminal(&conn, remote_order)? {
            return Err("Food item parent order is outside terminal scope".into());
        }
    }

    if let Ok(items_json) = fetch_rows(
        "order_items".into(),
        vec![
            (
                "select",
                "id,menu_item_id,menu_item_name,quantity,unit_price,total_price,notes,customizations".to_string(),
            ),
            ("order_id", format!("eq.{}", remote_order_id)),
        ],
    )
    .await
    {
        let rows = items_json.as_array().cloned().unwrap_or_default();
        if !rows.is_empty() {
            let ids: Vec<String> = rows
                .iter()
                .filter_map(|r| {
                    r.get("menu_item_id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .collect();

            let mut names: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut category_ids_by_item: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut category_names_by_id: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            if enrich_catalog && !ids.is_empty() {
                if let Ok(menu_items) = fetch_rows(
                    "menu_items".into(),
                    vec![
                        ("select", "id,name,name_en,name_el,category_id".to_string()),
                        ("id", format!("in.({})", ids.join(","))),
                    ],
                )
                .await
                {
                    if let Some(arr) = menu_items.as_array() {
                        for row in arr {
                            if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                                let name = value_str(row, &["name", "name_en", "name_el"])
                                    .unwrap_or_else(|| "Item".to_string());
                                names.insert(id.to_string(), name);
                                if let Some(category_id) =
                                    row.get("category_id").and_then(|v| v.as_str())
                                {
                                    category_ids_by_item
                                        .insert(id.to_string(), category_id.to_string());
                                }
                            }
                        }
                    }
                }

                let category_ids: Vec<String> = category_ids_by_item
                    .values()
                    .cloned()
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                if !category_ids.is_empty() {
                    if let Ok(categories) = fetch_rows(
                        "categories".into(),
                        vec![
                            ("select", "id,name,name_en,name_el".to_string()),
                            ("id", format!("in.({})", category_ids.join(","))),
                        ],
                    )
                    .await
                    {
                        if let Some(arr) = categories.as_array() {
                            for row in arr {
                                if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                                    let name = value_str(row, &["name", "name_en", "name_el"])
                                        .unwrap_or_else(|| "Category".to_string());
                                    category_names_by_id.insert(id.to_string(), name);
                                }
                            }
                        }
                    }
                }
            }

            let transformed: Vec<serde_json::Value> = rows
                .into_iter()
                .enumerate()
                .map(|(i, row)| {
                    let menu_item_id = row.get("menu_item_id").and_then(|v| v.as_str()).unwrap_or("");
                    let quantity = row.get("quantity").and_then(|v| v.as_f64()).unwrap_or(1.0);
                    let unit_price = row.get("unit_price").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let total_price = row
                        .get("total_price")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(unit_price * quantity);
                    let default_name = format!("Item {}", i + 1);
                    let item_name = row
                        .get("menu_item_name")
                        .and_then(|v| v.as_str())
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .or_else(|| names.get(menu_item_id).cloned())
                        .unwrap_or(default_name);
                    let category_name = category_ids_by_item
                        .get(menu_item_id)
                        .and_then(|category_id| category_names_by_id.get(category_id))
                        .cloned();
                    serde_json::json!({
                        "id": row.get("id").cloned().unwrap_or(serde_json::Value::Null),
                        "menu_item_id": menu_item_id,
                        "name": item_name.clone(),
                        "menu_item_name": item_name,
                        "quantity": quantity,
                        "price": unit_price,
                        "unit_price": unit_price,
                        "total_price": total_price,
                        "notes": row.get("notes").cloned().unwrap_or(serde_json::Value::Null),
                        "customizations": row.get("customizations").cloned().unwrap_or(serde_json::Value::Null),
                        "categoryName": category_name.clone(),
                        "category_name": category_name.clone(),
                        "categoryPath": category_name.clone(),
                        "category_path": category_name,
                    })
                })
                .collect();
            let transformed = serde_json::json!(transformed);
            if let Some((local_id, _)) = local_identity.as_ref() {
                let conn = db.conn.lock().map_err(|e| e.to_string())?;
                if let Some(persisted) = persist_fetched_food_order_items(
                    &conn, local_id, remote_order_id, &transformed,
                )? {
                    return Ok(persisted);
                }
                let is_food = conn.query_row(
                    "SELECT plugin, order_number, ghost_metadata FROM orders WHERE id = ?1",
                    [local_id], print::is_food_order_for_print_items,
                ).map_err(|error| error.to_string())?;
                if is_food {
                    return Err("Fetched food items could not be persisted under the current order identity and terminal scope".into());
                }
            }
            return Ok(transformed);
        }
    }

    // Fallback: use local order cache (by local ID or Supabase ID).
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let items_str: Option<String> = conn
        .query_row(
            "SELECT items FROM orders WHERE id = ?1 OR supabase_id = ?1 LIMIT 1",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .ok();
    if let Some(s) = items_str {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
            if v.is_array() {
                return Ok(v);
            }
        }
    }
    Ok(serde_json::json!([]))
}

pub(crate) fn food_item_fetch_scope(
    conn: &rusqlite::Connection,
) -> Result<(String, String, String), String> {
    let read = |key| {
        let value = db::get_setting(conn, "terminal", key);
        #[cfg(not(test))]
        let value = storage::get_credential(key).or(value);
        value
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                "Food order item fetch requires organization, branch and terminal scope".to_string()
            })
    };
    Ok((
        read("organization_id")?,
        read("branch_id")?,
        read("terminal_id")?,
    ))
}

/// Fill only an incomplete external-food cache under its existing remote identity.
/// This is not an order edit: status, money, timestamps and outbound queues stay intact.
pub(crate) fn persist_fetched_food_order_items(
    conn: &rusqlite::Connection,
    local_id: &str,
    remote_id: &str,
    fetched: &Value,
) -> Result<Option<Value>, String> {
    let row: Option<(bool, String, String, Option<String>, Option<String>)> = conn.query_row(
        "SELECT plugin, COALESCE(supabase_id, ''), COALESCE(items, '[]'), branch_id, organization_id, order_number, ghost_metadata
         FROM orders WHERE id = ?1 AND COALESCE(order_context, '') != 'repair_settlement'",
        [local_id], |row| Ok((print::is_food_order_for_print_items(row)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).optional().map_err(|error| format!("read food item cache identity: {error}"))?;
    let Some((true, stored_remote_id, stored_items, branch, org)) = row else {
        return Ok(None);
    };
    if stored_remote_id != remote_id {
        return Ok(None);
    }
    let (organization_id, expected_branch, _) = food_item_fetch_scope(conn)?;
    if branch.as_deref() != Some(expected_branch.as_str())
        || org
            .as_deref()
            .is_some_and(|org| !org.is_empty() && org != organization_id)
    {
        return Ok(None);
    }
    if print::has_usable_food_order_items(&stored_items) {
        return Ok(serde_json::from_str(&stored_items).ok());
    }
    let fetched_json = fetched.to_string();
    if !print::has_usable_food_order_items(&fetched_json) {
        return Ok(None);
    }
    let tx = crate::db::immediate_transaction(&conn).map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE orders SET items = ?1 WHERE id = ?2 AND supabase_id = ?3",
        rusqlite::params![fetched_json, local_id, remote_id],
    )
    .map_err(|error| format!("persist fetched food order items: {error}"))?;
    release_food_item_waiting_prints(&tx, local_id)?;
    tx.commit()
        .map_err(|error| format!("commit fetched food order items: {error}"))?;
    Ok(Some(fetched.clone()))
}

pub(crate) fn release_food_item_waiting_prints(
    conn: &rusqlite::Connection,
    local_id: &str,
) -> Result<(), String> {
    conn.execute(
        "UPDATE print_jobs SET next_retry_at = NULL, warning_code = NULL, warning_message = NULL
         WHERE entity_id = ?1 AND status = 'pending' AND document_snapshot_zlib IS NULL
           AND warning_code = 'food_order_items_pending'",
        [local_id],
    )
    .map_err(|error| format!("release food item waiting prints: {error}"))?;
    Ok(())
}

/// An empty/malformed joined snapshot can precede child insertion. Keep an
/// already hydrated food list while still applying the snapshot's other fields.
pub(crate) fn preserve_food_items_on_incomplete_snapshot(
    conn: &rusqlite::Connection,
    local_id: &str,
    incoming: Option<String>,
    incoming_total: Option<f64>,
    incoming_status: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(raw) = incoming.as_ref() else {
        return Ok(incoming);
    };
    if print::has_usable_food_order_items(raw) {
        return Ok(incoming);
    }
    let empty_array = serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|value| value.as_array().is_some_and(Vec::is_empty));
    if empty_array && (incoming_total == Some(0.0) || incoming_status == Some("cancelled")) {
        return Ok(incoming);
    }
    let row: Option<(bool, String, f64)> = conn
        .query_row(
            "SELECT plugin, COALESCE(items, '[]'), COALESCE(total_amount_cents / 100.0, total_amount, 0),
                    order_number, ghost_metadata FROM orders WHERE id = ?1",
            [local_id],
            |row| Ok((print::is_food_order_for_print_items(row)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("read food items before snapshot: {error}"))?;
    if row.is_some_and(|(is_food, items, total)| {
        (is_food && print::has_usable_food_order_items(&items))
            || (empty_array
                && incoming_total.unwrap_or(total) != 0.0
                && serde_json::from_str::<Value>(&items)
                    .ok()
                    .is_some_and(|value| value.as_array().is_some_and(|items| !items.is_empty())))
    }) {
        return Ok(None);
    }
    Ok(incoming)
}

// This classifies only the original CREATE handoff. Payment intent is not a
// persisted orders column (v55 removed payment_method), and this must not be
// used as payment proof or as permission to replay an unknown fiscal operation.
fn enqueue_order_creation_fiscal(
    conn: &rusqlite::Connection,
    order_id: &str,
    normalized: &Value,
) -> Result<(), String> {
    let matches_aliases = |keys: &[&str], expected: &str| {
        let present: Vec<&Value> = keys.iter().filter_map(|key| normalized.get(*key)).collect();
        !present.is_empty() && present.iter().all(|value| value.as_str() == Some(expected))
    };
    if matches_aliases(&["paymentMethod", "payment_method"], "gift_card")
        && matches_aliases(&["paymentStatus", "payment_status"], "pending")
        && normalized.get("initialPayment").is_none()
        && normalized.get("initial_payment").is_none()
    {
        // The dedicated gift checkout owns fiscalization after real settlement.
        // Keep this new pending order and its ordinary order-sync row intact.
        return Ok(());
    }
    crate::fiscal::dispatcher::enqueue_with_admission_owed(conn, order_id)
}

#[tauri::command]
pub async fn order_create(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_create", move || {
        let db = app.state::<db::DbState>();
        let payload = arg0.ok_or("Missing order payload")?;
        let normalized = payload.get("orderData").cloned().unwrap_or(payload);
        {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            ensure_renderer_payload_does_not_target_existing_repair_settlement(&conn, &normalized)?;
        }
        let mut resp = sync::create_order(&db, &normalized, &app)?;
        let order_id = resp
            .get("orderId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                resp.get("order")
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            });

        if let Some(order_id) = order_id.clone() {
            if let Some(obj) = resp.as_object_mut() {
                obj.entry("orderId".to_string())
                    .or_insert_with(|| serde_json::Value::String(order_id.clone()));
                obj.entry("data".to_string())
                    .or_insert_with(|| serde_json::json!({ "orderId": order_id.clone() }));
            }

            // T22 (fiscalization-core / Req 4.2 + Req 12): best-effort fire-and-forget
            // handoff to the fiscal dispatcher. The order itself is already persisted;
            // a fiscal enqueue failure here MUST NOT fail the order_create command —
            // the cashier always gets a successful response.
            if let Ok(conn_guard) = db.conn.lock() {
                if let Err(fiscal_err) =
                    enqueue_order_creation_fiscal(&conn_guard, &order_id, &normalized)
                {
                    tracing::warn!(
                        "[order_create] fiscal enqueue best-effort failed for order {order_id}: {fiscal_err}"
                    );
                }
            } else {
                tracing::warn!(
                    "[order_create] could not lock db for fiscal enqueue (order {order_id}); skipping handoff"
                );
            }
        }

        // NOTE: We intentionally do NOT emit order_created/order_realtime_update here.
        // Self-created orders are added to state directly in the frontend store.
        // Only order_save_from_remote() emits these events (for orders from other terminals).
        Ok(resp)
    })
    .await
}

/// The new-order checkout (cash, card, TWINT, room charge). Tomikro
/// 21/10/2026: it waited for `DbState.conn` on a Tokio runtime worker, so a
/// busy database parked the runtime and the till froze at "Complete order".
/// It now runs on the blocking pool; its awaits (fiscal device, moved-money
/// save retries) are driven on that same blocking thread.
#[tauri::command]
pub async fn order_create_with_initial_payment(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Checkout,
    );
    run_blocking_command("order_create_with_initial_payment", move || {
        let _support_critical = _support_critical;
        let db = app.state::<db::DbState>();
        let mgr = app.state::<crate::ecr::DeviceManager>();
        let payload = arg0.ok_or("Missing order payload")?;
        let answer = tauri::async_runtime::block_on(create_order_with_initial_payment(
            &db,
            &mgr,
            &app,
            payload,
            &crate::unsaved_payments::MOVED_MONEY_SAVE_DELAYS_MS,
        ));
        crate::checkout_drafts::log_create_failure(&answer);
        answer
    })
    .await
}

static ACTIVE_CHECKOUTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn active_checkouts() -> &'static Mutex<HashSet<String>> {
    ACTIVE_CHECKOUTS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// A new-order checkout in progress on this till, by its client request id
/// (fix review 30/09/2026). Released when the checkout answers.
pub(crate) struct CheckoutInProgress(String);

impl Drop for CheckoutInProgress {
    fn drop(&mut self) {
        if let Ok(mut active) = active_checkouts().lock() {
            active.remove(&self.0);
        }
    }
}

/// Claim a checkout for this press; `None` while the same checkout (the same
/// client request id, on this till's database) is still in progress, e.g.
/// waiting on the card terminal.
pub(crate) fn claim_checkout(
    db: &db::DbState,
    client_request_id: &str,
) -> Result<Option<CheckoutInProgress>, String> {
    let key = format!("{}|{client_request_id}", db.db_path.display());
    let mut active = active_checkouts()
        .lock()
        .map_err(|error| format!("lock active checkouts: {error}"))?;
    if !active.insert(key.clone()) {
        return Ok(None);
    }
    Ok(Some(CheckoutInProgress(key)))
}

/// Whether a press of this checkout is still running on this till. An
/// unreadable registry counts as running: recovery then waits.
pub(crate) fn checkout_in_progress(db: &db::DbState, client_request_id: &str) -> bool {
    let key = format!("{}|{client_request_id}", db.db_path.display());
    active_checkouts()
        .lock()
        .map(|active| active.contains(&key))
        .unwrap_or(true)
}

/// The answer to a press of Pay while the same checkout is still in progress.
pub(crate) const CHECKOUT_IN_PROGRESS: &str = "CHECKOUT_IN_PROGRESS";

fn checkout_in_progress_response(client_request_id: &str) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "errorCode": CHECKOUT_IN_PROGRESS,
        "checkoutInProgress": true,
        "orderPersisted": false,
        "clientRequestId": client_request_id,
        "error": "This checkout is still in progress on the card terminal. Wait for it to finish; paying again then checks the same payment and never charges twice.",
    })
}

/// The new-order checkout: the fiscal checkout (which charges a card on the
/// fiscal device), then the order and its initial payment in one write.
///
/// Item E (fix review 30/09/2026): a card the fiscal device approved is money
/// that moved. If the order write then failed (no cashier shift open, a
/// locked database, ...) the error went back as a plain failure, the order
/// did not exist, nothing durable said the customer had paid, and the next
/// try started a new checkout and a second charge. The order is now held in a
/// durable record (`unsaved_payments`, kind `new_order_checkout`) BEFORE the
/// write, the same write is retried with the same keys, and a write that still
/// fails answers `PAYMENT_NOT_SAVED`: the Z holds on `payments_not_saved`,
/// "Save payment again" writes the order and its payment with the same keys
/// (no new charge), and the manager can record the money given back.
///
/// Fix review 30/09/2026 (double charge on a slow terminal): the screen used
/// to give up after 15 s while the terminal still waited for the card, and
/// the next press of Pay started a second checkout. Now every press of the
/// same cart carries the same client request id, and (1) a press while the
/// same checkout is still in progress never reaches the terminal
/// (`CHECKOUT_IN_PROGRESS`); (2) a press after its charge was held as not
/// saved replays the held order and payment (the payload the card was
/// charged for), never the terminal and never this press's payload.
fn lowered_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(|text| text.trim().to_ascii_lowercase())
}

/// The answer to a checkout whose split card SALE is not recorded yet, unless `payment` is exactly that SALE. Only
/// the SALEs a split reserved for the checkout count: an ordinary checkout's card attempt keeps its own outcome
/// (a TWINT receipt confirmed after it is retained, never refused here).
fn checkout_card_sale_refusal(
    conn: &rusqlite::Connection,
    checkout_request_id: &str,
    payment: &Value,
) -> Result<Option<Value>, String> {
    let sales = crate::commands::ecr::reserved_checkout_direct_sales(conn, checkout_request_id)?;
    let Some(first) = sales.first() else {
        return Ok(None);
    };
    if let [sale] = sales.as_slice() {
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| payment.get(*key).and_then(Value::as_str))
                .map(|value| value.trim().to_string())
        };
        let cents = payment
            .get("amount")
            .and_then(Value::as_f64)
            .map(|amount| crate::money::Cents::round_half_even(amount).as_i64());
        let currency_matches = text(&["currency"]).map_or(true, |currency| {
            currency.eq_ignore_ascii_case(&sale.currency)
        });
        if sale.recoverable_original
            && sale.status.eq_ignore_ascii_case("approved")
            && text(&["method", "paymentMethod", "payment_method"])
                .is_some_and(|method| method.eq_ignore_ascii_case("card"))
            && text(&["paymentOrigin", "payment_origin"])
                .is_some_and(|origin| origin.eq_ignore_ascii_case("terminal"))
            && text(&["transactionRef", "transaction_ref"]).as_deref() == Some(sale.id.as_str())
            && text(&["terminalDeviceId", "terminal_device_id"]).as_deref()
                == Some(sale.device_id.as_str())
            && cents == Some(sale.amount_cents)
            && currency_matches
        {
            return Ok(None);
        }
    }
    let approved = sales
        .iter()
        .any(|sale| sale.status.eq_ignore_ascii_case("approved"));
    Ok(Some(serde_json::json!({
        "success": false,
        "errorCode": if approved { "CHECKOUT_CARD_SALE_UNRECORDED" } else { "CHECKOUT_CARD_SALE_UNRESOLVED" },
        "amountCents": sales.iter().map(|sale| sale.amount_cents).sum::<i64>(),
        "currency": first.currency,
        "paymentApproved": false,
        "orderPersisted": false,
        "error": if approved {
            "A card payment was already charged for this checkout and is not saved yet. Save that card payment first; do not charge again."
        } else {
            "The card terminal has not answered for this checkout yet. Check its last transaction before taking another payment."
        },
    })))
}

/// The checkout asks to save a split's first portion with its order (founder 01/11/2026).
fn is_split_first_portion_request(order: &Value) -> bool {
    lowered_text(
        order
            .get("checkoutKind")
            .or_else(|| order.get("checkout_kind")),
    )
    .as_deref()
        == Some("split_first_portion")
}

/// Why a split's first portion may not start its order: only a pending split (`paymentMethod: "pending"`) of a
/// counter order paid now (no table, ghost or room), with a positive cash or card portion, may.
fn split_first_portion_refusal(order: &Value, payment: &Value) -> Option<&'static str> {
    let named = |keys: &[&str]| {
        keys.iter().any(|key| match order.get(*key) {
            Some(Value::String(text)) => !text.trim().is_empty(),
            Some(Value::Null) | None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => true,
        })
    };
    if lowered_text(
        order
            .get("paymentMethod")
            .or_else(|| order.get("payment_method")),
    )
    .as_deref()
        != Some("pending")
    {
        return Some("not_a_pending_split");
    }
    if !matches!(
        lowered_text(
            payment
                .get("method")
                .or_else(|| payment.get("paymentMethod"))
                .or_else(|| payment.get("payment_method"))
        )
        .as_deref(),
        Some("cash") | Some("card")
    ) {
        return Some("tender");
    }
    let amount = payment.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
    if !(amount.is_finite() && amount > 0.0) {
        return Some("amount");
    }
    if lowered_text(order.get("orderType").or_else(|| order.get("order_type"))).as_deref()
        == Some("dine-in")
        || named(&[
            "tableId",
            "table_id",
            "tableNumber",
            "table_number",
            "tableSessionId",
            "table_session_id",
        ])
    {
        return Some("table_order");
    }
    if named(&["is_ghost", "isGhost"]) {
        return Some("ghost_order");
    }
    if named(&["room_id", "roomId", "folio_id", "folioId"]) {
        return Some("room_order");
    }
    None
}

pub(crate) async fn create_order_with_initial_payment(
    db: &db::DbState,
    mgr: &crate::ecr::DeviceManager,
    invalidator: &dyn crate::print::PrintQueueInvalidator,
    payload: serde_json::Value,
    save_delays_ms: &[u64],
) -> Result<serde_json::Value, String> {
    let mut normalized = payload.get("orderData").cloned().unwrap_or(payload);
    {
        let conn = db
            .lock_traced("order_create_with_initial_payment")
            .map_err(|e| e.to_string())?;
        ensure_renderer_payload_does_not_target_existing_repair_settlement(&conn, &normalized)?;
    }
    let initial_payment = normalized
        .get("initialPayment")
        .or_else(|| normalized.get("initial_payment"))
        .cloned()
        .ok_or("Missing initial payment")?;
    // Founder 01/11/2026 («Τίποτα»): a split from the menu saves its order only with its first portion, here,
    // together with that payment. The fiscal receipt of the whole order is the split's own, printed when it settles,
    // so this checkout does not run the register's receipt for one portion; nothing else changes. Anything but a
    // pending split's positive cash or card portion of a counter order paid now is refused before anything is
    // claimed, charged or written. The marker never reaches the saved or synced order.
    let split_first_portion = is_split_first_portion_request(&normalized);
    if split_first_portion {
        if let Some(reason) = split_first_portion_refusal(&normalized, &initial_payment) {
            return Ok(serde_json::json!({
                "success": false,
                "errorCode": "SPLIT_FIRST_PORTION_REFUSED",
                "reason": reason,
                "paymentApproved": false,
                "orderPersisted": false,
                "error": "This payment cannot start a split order. Nothing was saved.",
            }));
        }
    }
    if let Some(order) = normalized.as_object_mut() {
        order.remove("checkoutKind");
        order.remove("checkout_kind");
    }
    let client_request_id = normalized
        .get("clientRequestId")
        .or_else(|| normalized.get("client_request_id"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(order) = normalized.as_object_mut() {
        order.insert(
            "clientRequestId".to_string(),
            serde_json::Value::String(client_request_id.clone()),
        );
        order.insert(
            "client_request_id".to_string(),
            serde_json::Value::String(client_request_id.clone()),
        );
        order.insert("initialPayment".into(), initial_payment.clone());
        order.insert("initial_payment".into(), initial_payment.clone());
    }
    let manual_twint = initial_payment
        .get("method")
        .or_else(|| initial_payment.get("paymentMethod"))
        .or_else(|| initial_payment.get("payment_method"))
        .and_then(Value::as_str)
        .is_some_and(|method| method.trim().eq_ignore_ascii_case("twint"));
    // The renderer's checkout names no organization, branch or terminal, and
    // a scope it did name is no authority: the cashier-confirmed TWINT
    // original carries this terminal's own (fix review 06/10/2026). Before,
    // the receipt check refused every new-order TWINT checkout and the
    // renderer saved the order for retry with no receipt journal.
    if manual_twint {
        // The receipt's canonical tender, whichever alias named it.
        for key in ["initialPayment", "initial_payment"] {
            if let Some(payment) = normalized.get_mut(key).and_then(Value::as_object_mut) {
                payment.insert("method".into(), Value::String("twint".into()));
            }
        }
        if let Err(error) = crate::unsaved_payments::stamp_manual_twint_scope(db, &mut normalized) {
            return Ok(crate::unsaved_payments::manual_twint_receipt_unretained_response(&error));
        }
    }

    // One press at a time per checkout: a second press while the first still
    // waits on the card terminal never reaches the terminal.
    let Some(_checkout) = claim_checkout(db, &client_request_id)? else {
        return Ok(checkout_in_progress_response(&client_request_id));
    };

    let existing_order_id = {
        let conn = db
            .lock_traced("order_create_with_initial_payment")
            .map_err(|e| e.to_string())?;
        let existing = conn
            .query_row(
                "SELECT id, lower(trim(COALESCE(order_context, '')))
             FROM orders
             WHERE client_request_id = ?1
             LIMIT 1",
                rusqlite::params![client_request_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| format!("query existing checkout order: {e}"))?;
        match existing {
            Some((_, context)) if context == "repair_settlement" => {
                return Err(REPAIR_SETTLEMENT_ROUTE_REQUIRED.to_string())
            }
            Some((id, _)) => Some(id),
            None => None,
        }
    };

    // A card SALE this checkout took before its order existed (a split's first portion, coordinator 01/11/2026):
    // its order is saved only with that exact SALE as its first payment. Money taken is recorded, never dropped and
    // never charged again; an outcome not known yet holds the checkout until it is reconciled.
    if existing_order_id.is_none() {
        let refusal = {
            let conn = db
                .lock_traced("order_create_with_initial_payment")
                .map_err(|e| e.to_string())?;
            checkout_card_sale_refusal(&conn, &client_request_id, &initial_payment)?
        };
        if let Some(answer) = refusal {
            return Ok(answer);
        }
    }

    // A durable cashier-confirmed TWINT receipt is saved only as its original
    // checkout. A changed cart, method or new checkout must use recovery.
    let manual_pending = {
        let conn = db
            .lock_traced("order_create_with_initial_payment")
            .map_err(|e| e.to_string())?;
        crate::unsaved_payments::list(&conn, None)?
            .into_iter()
            .find(|entry| entry.is_manual_twint() && entry.is_new_order_checkout())
    };
    if let Some(entry) = manual_pending {
        if entry.order_id != client_request_id || entry.request != normalized {
            return Ok(crate::unsaved_payments::not_saved_response(&entry, None));
        }
        return Ok(crate::unsaved_payments::save_charged_payment(
            db,
            entry,
            save_delays_ms,
            None,
            |db, entry| crate::unsaved_payments::write_recorded_entry(db, entry, invalidator),
        )
        .await);
    }

    // A card the fiscal device approved for this checkout: money that moved.
    let mut card_money_moved = false;
    if existing_order_id.is_none() && !manual_twint {
        // This checkout's charge is held as not saved (item E): replay the
        // held order and payment, the payload the card was charged for.
        let held = {
            let conn = db
                .lock_traced("order_create_with_initial_payment")
                .map_err(|e| e.to_string())?;
            crate::unsaved_payments::list(&conn, Some(&client_request_id))?
                .into_iter()
                .find(crate::unsaved_payments::UnsavedChargedPayment::is_new_order_checkout)
        };
        if let Some(entry) = held {
            return Ok(crate::unsaved_payments::save_charged_payment(
                db,
                entry,
                save_delays_ms,
                None,
                |db, entry| crate::unsaved_payments::write_recorded_entry(db, entry, invalidator),
            )
            .await);
        }
    }

    // Tomikro 21/10/2026: the cashier saw this card charged on a separate
    // bank POS after the till closed mid-checkout. It is recorded as collected
    // and never reaches a terminal, so it is refused wherever this till's cash
    // register would charge the card or a terminal row already names it.
    let cashier_confirmed_card =
        crate::checkout_drafts::is_cashier_confirmed_card(&initial_payment);
    if cashier_confirmed_card && existing_order_id.is_none() {
        let outside_till_only = {
            let conn = db
                .lock_traced("order_create_with_initial_payment")
                .map_err(|e| e.to_string())?;
            crate::checkout_drafts::card_charge_outside_till_only(&conn, &client_request_id)
                .unwrap_or(false)
        };
        if !outside_till_only {
            return Ok(serde_json::json!({
                "success": false,
                "errorCode": "CARD_CONFIRMATION_REFUSED",
                "paymentApproved": false,
                "orderPersisted": false,
                "error": "This till's cash register charges cards and has no record of this one. Nothing was charged or saved.",
            }));
        }
    }

    if existing_order_id.is_none()
        && !manual_twint
        && !cashier_confirmed_card
        && !split_first_portion
    {
        let checkout = match crate::commands::ecr::fiscal_checkout_for_order_payload(
            db,
            mgr,
            &client_request_id,
            &normalized,
            &initial_payment,
            None,
        )
        .await
        {
            Ok(checkout) => checkout,
            Err(error) => {
                return Ok(serde_json::json!({
                    "success": false,
                    "errorCode": "FISCAL_CHECKOUT_NOT_APPROVED",
                    "paymentApproved": false,
                    "orderPersisted": false,
                    "error": error,
                }));
            }
        };

        if checkout.get("success").and_then(|value| value.as_bool()) != Some(true)
            || checkout.get("approved").and_then(|value| value.as_bool()) != Some(true)
        {
            return Ok(serde_json::json!({
                "success": false,
                "errorCode": "FISCAL_CHECKOUT_NOT_APPROVED",
                "paymentApproved": false,
                "orderPersisted": false,
                "error": checkout
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!("Fiscal checkout was not approved")),
                "fiscalCheckout": checkout,
            }));
        }

        if checkout.get("skipped").and_then(|value| value.as_bool()) != Some(true) {
            let transaction = checkout
                .get("transaction")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let method = initial_payment
                .get("method")
                .or_else(|| initial_payment.get("paymentMethod"))
                .or_else(|| initial_payment.get("payment_method"))
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let mut approved_payment = initial_payment.clone();
            if let Some(payment) = approved_payment.as_object_mut() {
                if let Some(currency) = transaction.get("currency").and_then(Value::as_str) {
                    payment.insert("currency".to_string(), serde_json::json!(currency));
                }
                if let Some(transaction_id) = transaction
                    .get("transactionId")
                    .and_then(|value| value.as_str())
                {
                    payment.insert(
                        "transactionRef".to_string(),
                        serde_json::Value::String(transaction_id.to_string()),
                    );
                }
                if method == "card" {
                    card_money_moved = true;
                    payment.insert("terminalApproved".to_string(), serde_json::json!(true));
                    payment.insert("paymentOrigin".to_string(), serde_json::json!("terminal"));
                    if let Some(device_id) =
                        transaction.get("deviceId").and_then(|value| value.as_str())
                    {
                        payment.insert(
                            "terminalDeviceId".to_string(),
                            serde_json::Value::String(device_id.to_string()),
                        );
                    }
                }
                payment.insert(
                    "fiscalReceiptNumber".to_string(),
                    transaction
                        .get("fiscalReceiptNumber")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                );
            }
            if let Some(order) = normalized.as_object_mut() {
                order.insert("initialPayment".to_string(), approved_payment.clone());
                order.insert("initial_payment".to_string(), approved_payment);
            }
        }
    }

    // Item A's criterion holds at checkout too: a card the checkout carries as
    // approved by a payment terminal is money that moved as well.
    if !card_money_moved && existing_order_id.is_none() {
        let checkout_payment = normalized
            .get("initialPayment")
            .or_else(|| normalized.get("initial_payment"))
            .unwrap_or(&initial_payment);
        let method = checkout_payment
            .get("method")
            .or_else(|| checkout_payment.get("paymentMethod"))
            .or_else(|| checkout_payment.get("payment_method"))
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        card_money_moved = method == "card"
            && crate::commands::payments::payment_payload_has_terminal_approval(checkout_payment);
    }

    let checkout_record = if manual_twint {
        // A cashier-confirmed TWINT receipt is money that moved: it is
        // retained before anything may refuse it. An earlier card attempt of
        // this checkout, or its order saved meanwhile without this receipt,
        // refuses the write (`unsaved_payments::write_recorded_entry`), never
        // the receipt itself (fix review 06/10/2026: the customer had paid).
        match crate::unsaved_payments::UnsavedChargedPayment::for_manual_twint_checkout(
            db,
            &client_request_id,
            &normalized,
            &Utc::now().to_rfc3339(),
        ) {
            Ok(entry) => Some((entry.clone(), entry.request)),
            Err(error) => {
                return Ok(
                    crate::unsaved_payments::manual_twint_receipt_unretained_response(&error),
                )
            }
        }
    } else if card_money_moved {
        crate::unsaved_payments::UnsavedChargedPayment::for_new_order_checkout(
            &client_request_id,
            &normalized,
            &Utc::now().to_rfc3339(),
        )
    } else {
        None
    };
    let (mut resp, fiscal_enqueued) = match checkout_record {
        Some((entry, keyed_order)) => {
            use crate::unsaved_payments::{write_new_order_checkout, write_recorded_entry};
            let answer = crate::unsaved_payments::save_charged_payment(
                db,
                entry,
                save_delays_ms,
                None,
                |db, entry| {
                    if entry.is_manual_twint() {
                        write_recorded_entry(db, entry, invalidator)
                    } else {
                        write_new_order_checkout(db, &keyed_order, invalidator)
                    }
                },
            )
            .await;
            if answer.get("success").and_then(|value| value.as_bool()) != Some(true) {
                // Charged, not saved yet (or saved but set aside for review):
                // a typed answer, never a plain failure the renderer retries
                // with a new checkout.
                return Ok(answer);
            }
            (answer, true)
        }
        None => (sync::create_order(db, &normalized, invalidator)?, false),
    };
    let order_id = resp
        .get("orderId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            resp.get("order")
                .and_then(|v| v.get("id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });

    if let Some(order_id) = order_id.clone() {
        if let Some(obj) = resp.as_object_mut() {
            obj.entry("orderId".to_string())
                .or_insert_with(|| serde_json::Value::String(order_id.clone()));
            obj.entry("data".to_string())
                .or_insert_with(|| serde_json::json!({ "orderId": order_id.clone() }));
        }

        if !fiscal_enqueued {
            if let Ok(conn) = db.lock_traced("order_create_with_initial_payment") {
                if let Err(fiscal_err) =
                    crate::fiscal::dispatcher::enqueue_with_admission_owed(&conn, &order_id)
                {
                    tracing::warn!(
                        "[order_create_with_initial_payment] fiscal enqueue best-effort failed for order {order_id}: {fiscal_err}"
                    );
                }
            }
        }
    }

    Ok(resp)
}

#[tauri::command]
pub async fn orders_clear_all(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    run_blocking_command("orders_clear_all", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<crate::auth::AuthState>();
        // Gap review 2026-07-10 P0: `DELETE FROM orders` from the webview with no
        // authorization. Gate it like the sibling reset commands and snapshot first.
        crate::auth::authorize_privileged_action(
            crate::auth::PrivilegedActionScope::SystemControl,
            &db,
            &auth_state,
        )?;
        crate::recovery::snapshot_before_destructive_action(
            &db,
            crate::recovery::RecoveryPointKind::PreClearOperationalData,
        )?;
        let count = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            conn.execute("DELETE FROM orders", [])
                .map_err(|e| e.to_string())?
        };
        let _ = app.emit("orders_cleared", serde_json::json!({ "count": count }));
        Ok(serde_json::json!({
            "success": true,
            "cleared": count
        }))
    })
    .await
}

#[tauri::command]
pub async fn orders_get_conflicts() -> Result<serde_json::Value, String> {
    Ok(serde_json::json!([]))
}

#[tauri::command]
pub async fn orders_resolve_conflict(
    arg0: Option<String>,
    arg1: Option<String>,
    _arg2: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let conflict_id = arg0.unwrap_or_default();
    let strategy = arg1.unwrap_or_else(|| "server_wins".to_string());
    let _ = app.emit(
        "order_conflict_resolved",
        serde_json::json!({
            "conflictId": conflict_id,
            "strategy": strategy
        }),
    );
    Ok(serde_json::json!({
        "success": true,
        "conflictId": conflict_id,
        "strategy": strategy
    }))
}

#[tauri::command]
pub async fn order_approve(
    arg0: Option<String>,
    arg1: Option<i64>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let order_id_raw = arg0.ok_or("Missing orderId")?;
    let estimated_time = arg1;
    let room_charge_confirmation =
        confirm_room_charge_before_approval(&db, &order_id_raw, estimated_time).await?;
    let (confirmation, request) =
        confirm_box_decision_before_mutation(&db, &order_id_raw, "confirmed", estimated_time, None)
            .await?;
    let confirmed_box = confirmation != BoxDecisionConfirmation::NotBox;
    let now = Utc::now().to_rfc3339();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let (order_id, remote_order_id) = resolve_order_id_with_remote(&conn, &order_id_raw)?;
    let approved_status = if let Some(confirmation) = room_charge_confirmation.as_ref() {
        recheck_room_charge_approval(&conn, &order_id, confirmation)?
    } else {
        "confirmed".to_string()
    };
    let confirmed_remotely = confirmed_box || room_charge_confirmation.is_some();
    if let Some(body) = request.as_ref() {
        if recheck_confirmed_box_decision(&conn, &order_id_raw, body)?
            == BoxDecisionConfirmation::AlreadyApplied
        {
            drop(conn);
            enqueue_after_approve_platform_prints(&db, &order_id, &app);
            return Ok(serde_json::json!({ "success": true, "orderId": order_id_raw }));
        }
    }
    ensure_box_order_mutation_allowed(
        &conn,
        &order_id,
        "confirmed",
        BoxOrderMutation::Accept(estimated_time),
    )?;
    ensure_order_status_transition_with_room_confirmation(
        &conn,
        &order_id,
        &approved_status,
        room_charge_confirmation.is_some(),
    )?;
    if !confirmed_remotely {
        // A full queue refuses the approval before anything changes here,
        // never after (offline-week audit #3: the update row was dropped).
        crate::sync_queue::ensure_enqueue_capacity(&conn, 1)?;
    }
    conn.execute(
        "UPDATE orders
         SET status = ?6,
             estimated_time = COALESCE(?1, estimated_time),
             sync_status = CASE WHEN ?4 THEN 'synced' ELSE 'pending' END,
             payment_status = CASE WHEN ?5 THEN 'paid' ELSE payment_status END,
             folio_charged = CASE WHEN ?5 THEN 1 ELSE folio_charged END,
             updated_at = ?2
         WHERE id = ?3",
        rusqlite::params![
            estimated_time,
            now,
            order_id,
            confirmed_remotely,
            room_charge_confirmation.is_some(),
            approved_status
        ],
    )
    .map_err(|e| format!("approve order: {e}"))?;
    let payload = serde_json::json!({
        "orderId": order_id,
        "status": approved_status,
        "estimatedTime": estimated_time
    });
    if !confirmed_remotely {
        enqueue_order_sync_payload(&conn, &order_id, &payload)?;
    }
    drop(conn);

    let _ = app.emit("order_status_updated", payload.clone());
    let _ = app.emit("order_realtime_update", payload.clone());
    if let Some(remote_order_id) = remote_order_id.as_deref().filter(|_| !confirmed_remotely) {
        // The answer says what the order's platform took (a shorter
        // preparation time is told to the cashier by the renderer).
        spawn_immediate_order_accept_patch(
            &db,
            build_order_status_patch_body(remote_order_id, "confirmed", estimated_time, None, None),
            AcceptAnswerListener {
                order_id: order_id_raw.clone(),
            },
        );
    }
    // Includes acknowledged backflow; the spooler keeps its existing dedup and sandbox gate.
    enqueue_after_approve_platform_prints(&db, &order_id, &app);
    Ok(
        serde_json::json!({ "success": true, "orderId": order_id_raw, "estimatedTime": estimated_time,
            "roomChargeConfirmed": room_charge_confirmation.is_some() }),
    )
}

/// The local half of `order_decline`: refuses an order money was taken on
/// (fix review 30/09/2026, like every cancel), then cancels it with its
/// reason and queues the change. Answers the local id, the server id and the
/// event payload.
pub(crate) fn decline_order_locally(
    db: &db::DbState,
    order_id_raw: &str,
    reason: &str,
    now: &str,
) -> Result<(String, Option<String>, serde_json::Value), String> {
    decline_order_locally_with_box_confirmation(db, order_id_raw, reason, now, None)
}

fn decline_order_locally_with_box_confirmation(
    db: &db::DbState,
    order_id_raw: &str,
    reason: &str,
    now: &str,
    confirmed_request: Option<&Value>,
) -> Result<(String, Option<String>, serde_json::Value), String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let (order_id, remote_order_id) = resolve_order_id_with_remote(&conn, order_id_raw)?;
    payments::ensure_ecommerce_order_mutation_allowed(&conn, &order_id, Some("cancelled"))?;
    ensure_generic_table_cancellation_allowed(&conn, &order_id)?;
    let payload = serde_json::json!({
        "orderId": order_id,
        "status": "cancelled",
        "reason": reason,
        "cancellationReason": reason,
        "cancellation_reason": reason,
        "cancelled_at": now
    });
    let confirmed_box = confirmed_request.is_some();
    if let Some(body) = confirmed_request {
        if recheck_confirmed_box_decision(&conn, order_id_raw, body)?
            == BoxDecisionConfirmation::AlreadyApplied
        {
            return Ok((order_id, remote_order_id, payload));
        }
        ensure_box_order_mutation_allowed(
            &conn,
            &order_id,
            "cancelled",
            BoxOrderMutation::Reject(Some(reason)),
        )?;
    } else {
        ensure_box_order_mutation_allowed(
            &conn,
            &order_id,
            "cancelled",
            BoxOrderMutation::Generic,
        )?;
    }
    let previous_status = ensure_order_status_transition_allowed(&conn, &order_id, "cancelled")?;
    if !confirmed_box {
        // A full queue refuses the decline before anything changes here
        // (offline-week audit #3: the update row used to be dropped).
        crate::sync_queue::ensure_enqueue_capacity(&conn, 1)?;
    }
    if previous_status != "cancelled" {
        ensure_no_money_taken_before_cancel(&conn, &order_id)?;
        order_ownership::reverse_order_drawer_attribution(&conn, &order_id, now)?;
    }
    conn.execute(
        "UPDATE orders
         SET status = 'cancelled',
             cancellation_reason = ?1,
             sync_status = CASE WHEN ?4 THEN 'synced' ELSE 'pending' END,
             updated_at = ?2
         WHERE id = ?3",
        rusqlite::params![reason, now, order_id, confirmed_box],
    )
    .map_err(|e| format!("decline order: {e}"))?;

    if !confirmed_box {
        enqueue_order_sync_payload(&conn, &order_id, &payload)?;
    }
    Ok((order_id, remote_order_id, payload))
}

#[tauri::command]
pub async fn order_decline(
    arg0: Option<String>,
    arg1: Option<String>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let order_id_raw = arg0.ok_or("Missing orderId")?;
    let reason = arg1.unwrap_or_else(|| "Declined".to_string());
    let (confirmation, request) = confirm_box_decision_before_mutation(
        &db,
        &order_id_raw,
        "cancelled",
        None,
        Some(reason.as_str()),
    )
    .await?;
    let confirmed_box = confirmation != BoxDecisionConfirmation::NotBox;
    let now = Utc::now().to_rfc3339();
    let (_order_id, remote_order_id, payload) = if let Some(body) = request.as_ref() {
        decline_order_locally_with_box_confirmation(&db, &order_id_raw, &reason, &now, Some(body))?
    } else {
        decline_order_locally(&db, &order_id_raw, &reason, &now)?
    };

    let _ = app.emit("order_status_updated", payload.clone());
    let _ = app.emit("order_realtime_update", payload);
    if let Some(remote_order_id) = remote_order_id.as_deref().filter(|_| !confirmed_box) {
        spawn_immediate_order_status_patch(
            &db,
            build_order_status_patch_body(
                remote_order_id,
                "cancelled",
                None,
                Some(reason.as_str()),
                Some(now.as_str()),
            ),
        );
    }
    Ok(serde_json::json!({ "success": true, "orderId": order_id_raw }))
}

/// Refusal of a cancel on an order money was taken on (item D1; every cancel
/// since the fix review of 30/09/2026).
pub(crate) const ORDER_HAS_PAYMENTS: &str = "ORDER_HAS_PAYMENTS";

/// Money taken on an order (completed payments net of refunds; a voided row
/// does not count) is voided or refunded from the order first, or the rest
/// is collected, before the order is cancelled: a cancel takes back what the
/// drawer counted for the order while its payment stays recorded (founder
/// rule 30/09/2026; Android refuses the plain cancel of an order with
/// settled money too). An unreadable ledger refuses as well.
pub(crate) fn ensure_no_money_taken_before_cancel(
    conn: &rusqlite::Connection,
    local_order_id: &str,
) -> Result<(), String> {
    match cancel_refusal_code(conn, local_order_id)? {
        Some("FOLIO_CHARGE_RECONCILIATION_REQUIRED") => Err("FOLIO_CHARGE_RECONCILIATION_REQUIRED: synchronize the room charge outcome before cancelling this order.".to_string()),
        Some("STAFF_CASH_RETURN_REQUIRED") => Err("STAFF_CASH_RETURN_REQUIRED: record staff cash handed to the cashier before cancelling.".into()),
        Some(ORDER_HAS_PAYMENTS) => Err(format!(
            "{ORDER_HAS_PAYMENTS}: money was taken on this order. Void or refund it from the order first, or collect the rest."
        )),
        Some(code) => Err(format!(
            "{code}: this order is marked paid, but its payment is not recorded on this till. Restore it from the server (Sync Now), or record the payment from the Z report, then cancel."
        )),
        None => Ok(()),
    }
}

/// Refusal of a cancel on an order whose label claims money while this till
/// holds no payment record of it (founder rule 30/09/2026 and 01/10/2026: an
/// order is never paid without its payment record; a missing record is
/// restored from the server or recorded by a manager, never charged again).
/// Cancelling it hid it from every integrity check: the Z skips cancelled
/// orders, so the claim and the missing record both vanished.
pub(crate) const ORDER_PAYMENT_NOT_RECORDED: &str = "ORDER_PAYMENT_NOT_RECORDED";

/// Why this till refuses to cancel the order, before any reason or PIN is
/// asked (`None`: it may be cancelled). The one rule every till cancel and
/// decline applies; the renderer asks it through the settlement snapshot
/// (`cancelRefusal`) so the cashier is told first.
///
/// - [`ORDER_HAS_PAYMENTS`]: completed money net of refunds is on it; it is
///   voided or refunded from the order first, or the rest is collected.
/// - [`ORDER_PAYMENT_NOT_RECORDED`]: none is, yet the label claims money
///   (`paid`, `completed`, `partially_paid`, `partial`, any case), the total
///   is above zero, it is no room-folio charge, and the store collects its
///   money. The existing ledger restore (sync) or "Record the payment" (the Z
///   report) comes first; once a record exists the first rule applies, and a
///   void or refund settles the label in the same write.
///
/// A platform order whose money the delivery platform holds or settles is
/// exempt from both: the server labels it paid at ingest, before its
/// settlement row is mirrored here, and declining it must keep working
/// (verifier, 01/10/2026). A platform settlement row is never money the STORE
/// took (shared rule R1, round 3, 01/10/2026,
/// [`payments::platform_settlement_row_sql`]: its `payment_origin` or its
/// external id `platform_settlement:*`), on any order: declining or
/// cancelling a platform-held order stays possible after its settlement is
/// mirrored, and the server decides what becomes of the settlement. It still
/// is the order's payment record, so an order it covers is never refused as
/// "not recorded" either. Money the store's own till took on such an order
/// still refuses. Server-originated cancellations (a pull) never come through
/// here. An unreadable ledger refuses: never "nothing taken" by default.
///
/// A hotel folio charge is exempt from the "not recorded" refusal (shared
/// rule R6): the folio charge is its record ([`payments::order_is_folio_charged`],
/// `orders.folio_charged` stamped from the server's `room_charge`).
fn room_charge_is_unconfirmed(
    conn: &rusqlite::Connection,
    local_order_id: &str,
) -> Result<bool, String> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1 AND json_valid(ghost_metadata) AND json_type(ghost_metadata,'$.room_charge.currency')='text' AND json_type(ghost_metadata,'$.room_charge.applied') IS NULL AND COALESCE(folio_charged,0)=0)", [local_order_id], |row| row.get(0)).map_err(|error| format!("read pending room charge: {error}"))
}

pub(crate) fn cancel_refusal_code(
    conn: &rusqlite::Connection,
    local_order_id: &str,
) -> Result<Option<&'static str>, String> {
    // Hotel simulation #48: a cancel no longer waits for the room charge outcome. The server
    // releases the folio charge of a cancelled order (release_room_charge_on_order_cancel), so a
    // cancel is safe whether or not the charge happened.
    if !crate::staff_cash_returns::plan(conn, local_order_id)?.is_empty()
        && payments::load_store_taken_net_paid_cents(conn, local_order_id)? <= 0
    {
        return Ok(Some("STAFF_CASH_RETURN_REQUIRED"));
    }
    let store_collectable = payments::order_money_is_store_collectable(conn, local_order_id);
    if payments::load_store_taken_net_paid_cents(conn, local_order_id)? > 0 {
        return Ok(Some(ORDER_HAS_PAYMENTS));
    }
    // R1: the platform's settlement row is no money the store took, but it
    // is the order's payment record.
    let recorded_cents =
        Cents::round_half_even(payments::load_net_paid_for_order(conn, local_order_id)?).as_i64();
    if recorded_cents > 0 {
        return Ok(None);
    }
    let order: Option<(String, i64)> = conn
        .query_row(
            "SELECT LOWER(TRIM(COALESCE(payment_status, ''))),
                    COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0)
             FROM orders WHERE id = ?1",
            rusqlite::params![local_order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("read the order's payment label before a cancel: {e}"))?;
    let Some((label, total_cents)) = order else {
        return Ok(None);
    };
    let claims_money = matches!(
        label.as_str(),
        "paid" | "completed" | "partially_paid" | "partial"
    );
    if !claims_money || total_cents <= 0 {
        return Ok(None);
    }
    if !store_collectable || payments::order_is_folio_charged(conn, local_order_id)? {
        return Ok(None);
    }
    // A completed check whose original money was returned is not missing its
    // ledger. Older/cross-till mirrors may still carry the paid header. Require
    // full original principal coverage so a single returned portion cannot hide
    // another missing receipt. Voids/placeholders/platform settlements do not
    // prove a customer return.
    let status: String = conn
        .query_row(
            "SELECT status FROM orders WHERE id=?1",
            [local_order_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if matches!(status.as_str(), "completed" | "delivered") {
        let financial = payments::financial_payment_status_sql(conn, "op")?;
        let placeholder = payments::placeholder_payment_sql("op");
        let platform = payments::platform_settlement_row_sql("op");
        let (principal, tips): (i64, i64) = conn.query_row(&format!(
            "SELECT COALESCE(SUM(MAX(gross-tip,0)),0),COALESCE(SUM(MIN(tip,gross)),0) FROM (
                SELECT MAX(COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER),0),0) AS gross,
                       MAX(COALESCE(op.tip_amount_cents,CAST(ROUND(op.tip_amount*100) AS INTEGER),0),0) AS tip
                FROM order_payments op WHERE op.order_id=?1
                  AND ({financial}) IN ('completed','refunded') AND NOT {placeholder} AND NOT {platform}
                  AND (({financial})='refunded' OR
                       COALESCE((SELECT SUM(COALESCE(a.amount_cents,CAST(ROUND(a.amount*100) AS INTEGER),0))
                                 FROM payment_adjustments a WHERE a.payment_id=op.id AND a.adjustment_type='refund'
                                   AND COALESCE(a.adjustment_context,'manual') <> 'edit_settlement'),0)
                           >= COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER),0))
            )"), [local_order_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
        if principal
            + tips.min(payments::load_order_tip_inside_total_cents(
                conn,
                local_order_id,
            )?)
            >= total_cents
        {
            return Ok(None);
        }
    }
    Ok(Some(ORDER_PAYMENT_NOT_RECORDED))
}

/// Item D1 (fix review 30/09/2026): cancelling an order that still owes money
/// is explicit. A released table no longer cancels its order (the server
/// frees the table, ends the session and leaves an owing order open), so the
/// operator cancels it from the release question or the table check: a
/// reason, then the desktop's approval for money actions (an active cashier
/// or manager shift on this terminal and a fresh PIN, `CashDrawerControl`;
/// the desktop has no per-staff void permission). Answers the order id and
/// the reason once approved.
///
/// An order money was taken on is refused before any PIN is asked
/// ([`ORDER_HAS_PAYMENTS`], the same rule as Android's release question):
/// its payment is voided or refunded from the order first, or the rest is
/// collected. Cancelling it would take back what the drawer counted for it
/// while the payment stays recorded.
#[cfg(test)]
pub(crate) fn authorize_owing_order_cancel(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
) -> Result<(String, String, crate::auth::MoneyApprover), crate::auth::GuardedCommandError> {
    authorize_owing_order_cancel_with_evidence(
        db,
        auth_state,
        arg0,
        &crate::manual_order_cancellation::ReturnEvidence::default(),
    )
}

/// [`authorize_owing_order_cancel`] with the fresh remote evidence a frozen
/// table return needs (provider admission, canonical mirrored receipts).
pub(crate) fn authorize_owing_order_cancel_with_evidence(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
    evidence: &crate::manual_order_cancellation::ReturnEvidence,
) -> Result<(String, String, crate::auth::MoneyApprover), crate::auth::GuardedCommandError> {
    let payload = arg0.ok_or("Missing cancel payload")?;
    let order_id = value_str(&payload, &["orderId", "order_id"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or("Missing orderId")?;
    let reason = value_str(
        &payload,
        &["reason", "cancellationReason", "cancellation_reason"],
    )
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
    .ok_or("A reason is required to cancel an order")?;
    {
        // Unreadable payments refuse too: never "no money taken" by default.
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let (local_order_id, _) = resolve_order_id_with_remote(&conn, &order_id)?;
        if let Some(manual) = payload.get("manualCancellation") {
            let session = crate::table_manual_cancellation::resolve_session(
                &conn,
                &local_order_id,
                value_str(&payload, &["tableSessionId", "table_session_id"]).as_deref(),
            )?
            .ok_or("TABLE_CANCEL_SYNC_REQUIRED")?;
            let event = value_str(&payload, &["clientEventId", "client_event_id"])
                .ok_or("CANCELLATION_REQUEST_CONFLICT")?;
            if crate::table_manual_cancellation::original(&conn, &event)?.is_none() {
                validate_table_manual_cancel_target(&conn, &local_order_id, &session)?;
                let plan = crate::manual_order_cancellation::prepare_validated(
                    &conn,
                    &local_order_id,
                    evidence,
                )?;
                if plan["generation"] != manual["generation"] {
                    return Err("CANCELLATION_PAYMENT_CHANGED".into());
                }
            }
        } else {
            ensure_no_money_taken_before_cancel(&conn, &local_order_id)?;
        }
        let (linked_session,has_table): (Option<String>,bool) = conn.query_row(
            "SELECT NULLIF(TRIM(table_session_id),''),NULLIF(TRIM(table_id),'') IS NOT NULL FROM orders WHERE id=?1",
            rusqlite::params![local_order_id], |row| Ok((row.get(0)?,row.get(1)?))).map_err(|error| error.to_string())?;
        if has_table
            && linked_session.is_none()
            && value_str(&payload, &["tableSessionId", "table_session_id"]).is_none()
        {
            return Err("TABLE_CANCEL_SYNC_REQUIRED: Reconnect and sync this table check before cancelling it. The table was not released.".into());
        }
        if (value_str(&payload, &["tableSessionId", "table_session_id"]).is_some()
            || linked_session.is_some())
            && value_str(&payload, &["managerPin", "manager_pin"]).is_none()
        {
            return Err(crate::auth::PrivilegedActionError {
                code: "REAUTH_REQUIRED",
                scope: "cash_drawer_control".into(),
                reason:
                    "A staff member's own PIN is required to approve canonical table cancellation"
                        .into(),
                ttl_seconds: None,
                approval: Some("void_orders"),
                permission: None,
                minutes: None,
            }
            .into());
        }
    }
    // With nobody on shift at this terminal, a manager approves with their own
    // PIN (fix review 30/09/2026).
    let approver = crate::auth::authorize_money_action(
        crate::auth::MoneyApproval::VoidOrders,
        db,
        auth_state,
    )?;
    Ok((order_id, reason, approver))
}

/// What the order still owes, read before it is cancelled (a cancellation
/// reverses what the order counted, so the amount is taken first).
pub(crate) fn owing_order_outstanding_cents(
    db: &db::DbState,
    order_id_raw: &str,
) -> Result<i64, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let (order_id, _) = resolve_order_id_with_remote(&conn, order_id_raw)?;
    payments::load_order_payment_balance_snapshot(&conn, &order_id)
        .map(|balance| Cents::round_half_even(balance.outstanding_amount).as_i64())
}

/// The audit entry of an approved cancellation: who, when, why, and what the
/// order still owed when it was cancelled (`None` when that could not be
/// read: recorded as unknown, never as zero).
pub(crate) fn record_owing_order_cancel_audit(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    order_id_raw: &str,
    reason: &str,
    outstanding_cents: Option<i64>,
    approver: &crate::auth::MoneyApprover,
) -> Result<(), String> {
    let session = crate::auth::get_session_json(auth_state);
    // The manager whose own PIN approved it, else the session's staff.
    let cancelled_by = approver.manager_staff_id.clone().or_else(|| {
        ["databaseStaffId", "staffId"].iter().find_map(|key| {
            session
                .get(*key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        })
    });
    let now = Utc::now().to_rfc3339();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let (order_id, _) = resolve_order_id_with_remote(&conn, order_id_raw)?;
    let order_number: Option<String> = conn
        .query_row(
            "SELECT COALESCE(NULLIF(TRIM(display_order_number), ''), order_number)
             FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load the cancelled order: {e}"))?
        .flatten();
    let payload = serde_json::json!({
        "reason": reason,
        "outstandingCents": outstanding_cents,
        "cancelledBy": cancelled_by,
        "cancelledAt": now,
        "approval": "cash_drawer_control",
        "approvalVia": approver.via,
    });
    conn.execute(
        "INSERT INTO recovery_action_log (
             id, action_id, issue_code, entity_type, entity_id, order_id, order_number,
             success, message, actor_staff_id, payload_json, created_at
         ) VALUES (?1, 'order_cancel_owing', 'order_owes_money', 'order', ?2, ?2, ?3,
                   1, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            uuid::Uuid::new_v4().to_string(),
            order_id,
            order_number,
            format!("Order cancelled with approval: {reason}"),
            cancelled_by,
            payload.to_string(),
            now,
        ],
    )
    .map_err(|e| format!("write the cancellation audit entry: {e}"))?;
    Ok(())
}

/// A server answer that refuses the request itself: the admin application's
/// own 4xx error. A lost, throttled or failed request, a platform page or an
/// invalid terminal key proves nothing about the request.
fn is_definitive_server_refusal(error: &crate::api::AdminFetchError) -> bool {
    !error.is_transport_failure()
        && error.has_app_error_body()
        && error.status().is_some_and(|status| {
            (400..500).contains(&status) && !matches!(status, 401 | 408 | 425 | 429)
        })
}

fn server_refusal_code(error: &crate::api::AdminFetchError) -> String {
    error
        .code()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP_{}", error.status().unwrap_or_default()))
}

#[cfg(test)]
mod table_cancellation_refusal_tests {
    use super::*;

    #[test]
    fn only_the_applications_own_refusal_proves_a_refused_request() {
        let refusal = |status: u16, body: &str| {
            is_definitive_server_refusal(&crate::api::AdminFetchError::from_http_response_for_test(
                status, body,
            ))
        };
        let denied = r#"{"success":false,"error":"Cancellation approval denied"}"#;
        assert!(refusal(403, denied));
        assert!(refusal(
            409,
            r#"{"success":false,"error":"Order holds money; refund or settle it before cancellation"}"#
        ));
        assert!(refusal(
            400,
            r#"{"success":false,"error":"Validation failed"}"#
        ));
        // A lost, throttled, failed or unauthenticated request proves nothing.
        assert!(!refusal(401, denied));
        assert!(!refusal(408, denied));
        assert!(!refusal(429, denied));
        assert!(!refusal(500, denied));
        assert!(!refusal(
            503,
            r#"{"success":false,"code":"REMOTE_HANDOVER_RETRY"}"#
        ));
        assert!(!refusal(404, "<html>DEPLOYMENT_NOT_FOUND</html>"));
        assert!(!is_definitive_server_refusal(
            &crate::api::AdminFetchError::transport("connection reset")
        ));
    }
}

fn refused_table_cancellation_message() -> String {
    format!(
        "{}: The server refused this cancellation. No money was returned and the table was not released. A manager can clear the refused attempt, then cancel again.",
        crate::table_manual_cancellation::REFUSED
    )
}

/// A manager clears a saved table cancellation that is proven never to have
/// applied money (review 06/10/2026): refused by the server, never sent, or
/// reported uncommitted after every approval it could carry expired. Their
/// own PIN approves it; the audit entry names them. Nothing is charged,
/// returned or cancelled.
async fn release_refused_table_cancellation(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    payload: &Value,
) -> Result<Value, crate::auth::GuardedCommandError> {
    use crate::table_manual_cancellation::{RefusalProof, ReleaseCheck};
    let event = payload
        .pointer("/releaseRefusedCancellation/clientEventId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|event| !event.is_empty())
        .ok_or("CANCELLATION_REQUEST_CONFLICT")?
        .to_string();
    let note = value_str(
        payload,
        &["reason", "cancellationReason", "cancellation_reason"],
    )
    .map(|value| value.trim().chars().take(500).collect::<String>())
    .filter(|value| !value.is_empty())
    .unwrap_or_else(|| "Refused table cancellation cleared".to_string());
    let (local_order_id, check) = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let raw = value_str(payload, &["orderId", "order_id"]).ok_or("Missing orderId")?;
        let (local, _) = resolve_order_id_with_remote(&conn, raw.trim())?;
        // Refuse before anyone's PIN is asked.
        let check = crate::table_manual_cancellation::release_check(&conn, &local, &event)?;
        (local, check)
    };
    if value_str(payload, &["managerPin", "manager_pin"]).is_none() {
        return Err(crate::auth::PrivilegedActionError {
            code: "REAUTH_REQUIRED",
            scope: "cash_drawer_control".into(),
            reason: "A staff member's own PIN is required to clear a refused table cancellation"
                .into(),
            ttl_seconds: None,
            approval: Some("void_orders"),
            permission: None,
            minutes: None,
        }
        .into());
    }
    let approver = crate::auth::authorize_money_action(
        crate::auth::MoneyApproval::VoidOrders,
        db,
        auth_state,
    )?;
    let manager = approver
        .manager_staff_id
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or("A staff member's own approval is required")?;
    let proof = match check {
        ReleaseCheck::Proven => None,
        ReleaseCheck::NeverSent => Some(RefusalProof::NeverSent),
        ReleaseCheck::ServerReadRequired {
            session,
            actor,
            last_dispatch_at,
        } => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("expected_action", "whole_order_cancel")
                .append_pair("approved_staff_id", &actor)
                .finish();
            let encoded: String = url::form_urlencoded::byte_serialize(event.as_bytes()).collect();
            let receipt = crate::admin_fetch_detailed(
                Some(db),
                &format!("/api/pos/table-sessions/{session}/operations/{encoded}?{query}"),
                "GET",
                None,
            )
            .await
            .map_err(|error| error.to_string())?;
            if receipt["committed"] == true {
                return Err("TABLE_CANCELLATION_COMMITTED: The server already recorded this cancellation. Sync this till to finish it; nothing was cleared.".into());
            }
            if receipt["success"] != true || receipt["committed"] != false {
                return Err("CANONICAL_RECEIPT_IDENTITY_CHANGED".into());
            }
            Some(RefusalProof::ExpiredUncommitted { last_dispatch_at })
        }
    };
    let result = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        crate::db::with_full_sync(&conn, |conn| {
            crate::table_manual_cancellation::release(
                conn,
                &local_order_id,
                &event,
                &manager,
                &note,
                proof.as_ref(),
            )
        })?
    };
    Ok(result)
}

#[tauri::command]
pub async fn order_cancel_with_approval(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let _binding = crate::repairs::acquire_terminal_binding_lease()?;
    let payload = arg0.clone().ok_or("Missing cancel payload")?;
    if payload.get("releaseRefusedCancellation").is_some() {
        return release_refused_table_cancellation(&db, &auth_state, &payload).await;
    }
    // A new frozen table return reads the same fresh remote evidence as its
    // preview (provider admission, canonical rows of mirrored receipts)
    // before anyone's PIN is asked. A saved one resumes its original.
    let evidence = if payload.get("manualCancellation").is_some() {
        let (local, saved) = {
            let conn = db.conn.lock().map_err(|error| error.to_string())?;
            let raw = value_str(&payload, &["orderId", "order_id"]).ok_or("Missing orderId")?;
            let (local, _) = resolve_order_id_with_remote(&conn, raw.trim())?;
            let event = value_str(&payload, &["clientEventId", "client_event_id"])
                .ok_or("CANCELLATION_REQUEST_CONFLICT")?;
            let saved = crate::table_manual_cancellation::original(&conn, &event)?.is_some();
            (local, saved)
        };
        if saved {
            crate::manual_order_cancellation::ReturnEvidence::default()
        } else {
            crate::manual_order_cancellation::fetch_return_evidence(&db, &local, None).await?
        }
    } else {
        crate::manual_order_cancellation::ReturnEvidence::default()
    };
    let (order_id, reason, approver) =
        authorize_owing_order_cancel_with_evidence(&db, &auth_state, arg0, &evidence)?;
    let outstanding_cents = owing_order_outstanding_cents(&db, &order_id)
        .inspect_err(|error| {
            tracing::warn!(
                order_id = %order_id,
                error = %error,
                "Reading what the order owes before cancelling it failed"
            );
        })
        .ok();
    let (local_order_id, remote_order_id, stored_session) = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let (local, remote) = resolve_order_id_with_remote(&conn, &order_id)?;
        let stored: Option<String> = conn
            .query_row(
                "SELECT NULLIF(TRIM(table_session_id),'') FROM orders WHERE id=?1",
                rusqlite::params![local],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        (local, remote, stored)
    };
    let table_session_id =
        value_str(&payload, &["tableSessionId", "table_session_id"]).or(stored_session);
    let answer = if let Some(table_session_id) = table_session_id {
        uuid::Uuid::parse_str(&table_session_id).map_err(|_| "TABLE_CANCEL_SYNC_REQUIRED: Reconnect and sync this table check before cancelling it. The table was not released.")?;
        let remote_order_id=remote_order_id.ok_or("TABLE_CANCEL_SYNC_REQUIRED: Reconnect and sync this order before cancelling it. The table was not released.")?;
        let pin = value_str(&payload, &["managerPin", "manager_pin"])
            .ok_or("A staff member's own PIN is required")?;
        let staff_id = approver
            .manager_staff_id
            .as_deref()
            .ok_or("A staff member's own cancellation approval is required")?;
        uuid::Uuid::parse_str(staff_id)
            .map_err(|_| "Cancellation approval has no server staff identity")?;
        let event_id = {
            let conn = db.conn.lock().map_err(|error| error.to_string())?;
            if crate::sync::lan_order_has_pending_edit(&conn, &local_order_id)? {
                return Err("TABLE_CANCEL_SYNC_REQUIRED: Sync or resolve this order's pending edits before cancelling the table check. The table was not released.".into());
            }
            if let Some(manual) = payload.get("manualCancellation") {
                let event = value_str(&payload, &["clientEventId", "client_event_id"])
                    .ok_or("CANCELLATION_REQUEST_CONFLICT")?;
                crate::db::with_full_sync(&conn, |conn| {
                    crate::table_manual_cancellation::freeze(
                        conn,
                        &local_order_id,
                        &table_session_id,
                        &event,
                        &reason,
                        staff_id,
                        manual,
                        &evidence,
                    )
                })?;
            }
            crate::table_session_cache::cancellation_attempt(
                &conn,
                &local_order_id,
                &table_session_id,
                &reason,
                staff_id,
                value_str(&payload, &["clientEventId", "client_event_id"]).as_deref(),
            )?
        };
        // A frozen return travels only under its own event: the request sent
        // is always the one saved (review 06/10/2026, an older attempt's
        // plain request was sent while the frozen refund waited forever).
        if payload.get("manualCancellation").is_some()
            && value_str(&payload, &["clientEventId", "client_event_id"]).as_deref()
                != Some(event_id.as_str())
        {
            return Err("CANCELLATION_REQUEST_CONFLICT".into());
        }
        let path = format!("/api/pos/table-sessions/{table_session_id}");
        let recovered = if payload.get("manualCancellation").is_some() {
            let receipt=crate::admin_fetch_detailed(Some(&db),&format!("{path}/operations/{event_id}?expected_action=whole_order_cancel&approved_staff_id={staff_id}"),"GET",None).await.map_err(|e|e.to_string())?;
            if receipt["committed"] == true {
                if receipt["success"] != true
                    || receipt
                        .pointer("/event/client_event_id")
                        .and_then(Value::as_str)
                        != Some(&event_id)
                    || receipt.pointer("/event/session_id").and_then(Value::as_str)
                        != Some(&table_session_id)
                    || receipt.pointer("/event/action").and_then(Value::as_str)
                        != Some("whole_order_cancel")
                    || receipt
                        .pointer("/event/approved_staff_id")
                        .and_then(Value::as_str)
                        != Some(staff_id)
                {
                    return Err("CANONICAL_RECEIPT_IDENTITY_CHANGED".into());
                }
                Some(receipt)
            } else if receipt["committed"] == false {
                None
            } else {
                return Err("CANONICAL_RECEIPT_IDENTITY_CHANGED".into());
            }
        } else {
            None
        };
        let cancelled = if let Some(receipt) = recovered {
            receipt
        } else {
            let detail = crate::admin_fetch_detailed(Some(&db), &path, "GET", None)
                .await
                .map_err(|error| error.to_string())?;
            if detail
                .pointer("/session/active_order_id")
                .and_then(Value::as_str)
                != Some(remote_order_id.as_str())
            {
                return Err(
                "The canonical table check belongs to another order. Refresh before cancelling."
                    .into(),
            );
            }
            let grant = match crate::admin_fetch_detailed(Some(&db),"/api/pos/table-cancel-approvals","POST",Some(serde_json::json!({
            "session_id":table_session_id,"client_event_id":event_id,"staff_id":staff_id,"pin":pin
        }))).await {
                Ok(grant) => grant,
                Err(error) => {
                    // No apply request was ever sent for this event: a server
                    // refusal of its approval is final. The saved return stays
                    // until a manager clears it; retrying cannot help.
                    if is_definitive_server_refusal(&error) {
                        let conn = db.conn.lock().map_err(|e| e.to_string())?;
                        if crate::table_manual_cancellation::mark_refused(
                            &conn,
                            &event_id,
                            &crate::table_manual_cancellation::RefusalProof::ApprovalRefused,
                            &server_refusal_code(&error),
                        )? {
                            return Err(refused_table_cancellation_message().into());
                        }
                    }
                    return Err(error.to_string().into());
                }
            };
            let approval_token = grant
                .get("approval_token")
                .and_then(Value::as_str)
                .ok_or("Server cancellation approval was not granted")?;
            let (mut cancellation_request, dispatches) = {
                let conn = db.conn.lock().map_err(|e| e.to_string())?;
                // Saved before the request leaves: a crash or a lost answer can
                // never hide that this event was sent.
                let dispatches = crate::db::with_full_sync(&conn, |conn| {
                    crate::table_manual_cancellation::mark_dispatch(conn, &event_id)
                })?;
                (crate::table_manual_cancellation::original(&conn,&event_id)?.unwrap_or_else(||serde_json::json!({
                "action":"whole_order_cancel","client_event_id":event_id,"cancellation_reason":reason,"approved_staff_id":staff_id
            })), dispatches)
            };
            cancellation_request["approval_token"] = serde_json::json!(approval_token);
            cancellation_request["release_status"] = serde_json::json!("available");
            match crate::admin_fetch_detailed(Some(&db), &path, "PATCH", Some(cancellation_request))
                .await
            {
                Ok(cancelled) => cancelled,
                Err(error) => {
                    // The first and only apply request of this event was
                    // refused by the server itself: nothing applied, and its
                    // approval is never requested again.
                    if dispatches == Some(Some(1)) && is_definitive_server_refusal(&error) {
                        let conn = db.conn.lock().map_err(|e| e.to_string())?;
                        if crate::table_manual_cancellation::mark_refused(
                            &conn,
                            &event_id,
                            &crate::table_manual_cancellation::RefusalProof::ApplyRefused,
                            &server_refusal_code(&error),
                        )? {
                            return Err(refused_table_cancellation_message().into());
                        }
                    }
                    return Err(error.to_string().into());
                }
            }
        };
        if cancelled.get("success").and_then(Value::as_bool) != Some(true) {
            return Err("Server cancellation failed. The table was not released.".into());
        }
        // The server has cancelled the parent and every sibling atomically.
        // Mirroring it locally cannot precede or substitute that transition.
        {
            let conn = db.conn.lock().map_err(|error| error.to_string())?;
            let captured = crate::terminal_helpers::TerminalScopeSnapshot::capture_for_canonical(
                &conn, &cancelled,
            )?;
            let scope = crate::table_session_cache::scope_from_snapshot(&captured)?;
            let transaction =
                crate::db::immediate_transaction(&conn).map_err(|error| error.to_string())?;
            crate::sync::apply_lan_canonical_response_scoped(
                &transaction,
                &path,
                &cancelled,
                &captured,
            )?;
            crate::table_attempt_recovery::foreground_applied_scoped(
                &transaction,
                &scope,
                "whole_order_cancel",
                &event_id,
            )?;
            if let Some(ids) = cancelled
                .pointer("/workflow/affected_session_ids")
                .and_then(Value::as_array)
            {
                crate::table_session_cache::invalidate_scoped(&transaction, &scope, ids)?;
            }
            transaction
                .execute(
                    "UPDATE orders SET cancellation_reason=?1 WHERE id=?2",
                    rusqlite::params![reason, local_order_id],
                )
                .map_err(|error| error.to_string())?;
            transaction.commit().map_err(|error| error.to_string())?;
        }
        let update = serde_json::json!({"orderId":local_order_id,"status":"cancelled","cancellationReason":reason});
        let _ = app.emit("order_status_updated", update.clone());
        let _ = app.emit("order_realtime_update", update);
        serde_json::json!({"success":true,"orderId":local_order_id,"data":cancelled})
    } else {
        order_update_status(
            Some(serde_json::json!({
                "orderId": order_id,
                "status": "cancelled",
                "cancellationReason": reason,
            })),
            None,
            app,
        )
        .await
        .map_err(crate::auth::GuardedCommandError::from)?
    };
    if answer.get("success").and_then(serde_json::Value::as_bool) == Some(true) {
        if let Err(error) = record_owing_order_cancel_audit(
            &db,
            &auth_state,
            &order_id,
            &reason,
            outstanding_cents,
            &approver,
        ) {
            tracing::warn!(
                order_id = %order_id,
                error = %error,
                "The order was cancelled; its audit entry could not be written"
            );
        }
    }
    Ok(answer)
}

#[tauri::command]
pub async fn order_assign_driver(
    arg0: Option<String>,
    arg1: Option<String>,
    arg2: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_assign_driver", move || {
        let db = app.state::<db::DbState>();
        let order_id_raw = arg0.ok_or("Missing orderId")?;
        let driver_id = arg1.ok_or("Missing driverId")?;
        let notes = arg2;
        let now = Utc::now().to_rfc3339();
        let actor = app
            .try_state::<crate::auth::AuthState>()
            .and_then(|auth| crate::auth::try_current_audit_staff_id(&auth));
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let (order_id, driver_name, assigned_status, completion_refusal) =
            assign_driver_locally_with_platform_cash(
                &conn,
                &order_id_raw,
                &driver_id,
                notes.as_deref(),
                &now,
                DriverAssignmentCash::Direct {
                    actor: actor.as_deref(),
                },
            )?;
        let earning_created = true;
        drop(conn);
        // Use is_print_action_enabled (not setting_bool) so the default-true behaviour
        // is preserved on fresh installs where the key is absent from local_settings.
        let driver_assigned_print_enabled =
            crate::print::is_print_action_enabled(&db, "driver_assigned");

        let assign_slip_payload = serde_json::json!({
            "slip_mode": "assign_driver",
            "driverId": driver_id,
            "driverName": driver_name,
        });
        if driver_assigned_print_enabled {
            if let Err(error) = print::enqueue_print_job_with_payload(
                &db,
                "delivery_slip",
                &order_id,
                None,
                Some(&assign_slip_payload),
                &app,
            ) {
                tracing::warn!(
                    order_id = %order_id,
                    error = %error,
                    "Failed to enqueue delivery slip print job"
                );
            }
        }

        let payload = serde_json::json!({
            "orderId": order_id_raw,
            "driverId": driver_id,
            "driverName": driver_name,
            "status": assigned_status,
            "notes": notes,
            "earningCreated": earning_created,
            "completionRefusal": completion_refusal
        });
        let _ = app.emit(
            "order_status_updated",
            serde_json::json!({
                "orderId": order_id_raw,
                "status": assigned_status,
            }),
        );
        let _ = app.emit("order_realtime_update", payload.clone());
        Ok(serde_json::json!({ "success": true, "data": payload }))
    })
    .await
}

pub(crate) enum DriverAssignmentCash<'a> {
    Disabled,
    Direct { actor: Option<&'a str> },
}

// Existing native tests use the release's local entry point.
#[cfg(test)]
pub(crate) fn assign_driver_locally(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
    driver_id: &str,
    notes: Option<&str>,
    now: &str,
) -> Result<(String, Option<String>, String, Option<String>), String> {
    assign_driver_locally_with_platform_cash(
        conn,
        order_id_raw,
        driver_id,
        notes,
        now,
        DriverAssignmentCash::Disabled,
    )
}

/// The local half of `order_assign_driver`, in one connection: the order
/// moves to the driver's shift, the canonical driver earning is written and
/// queued, and a pending delivery tip names the driver. Answers the local
/// order id, the driver's display name and the status the order now has.
pub(crate) fn assign_driver_locally_with_platform_cash(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
    driver_id: &str,
    notes: Option<&str>,
    now: &str,
    cash: DriverAssignmentCash<'_>,
) -> Result<(String, Option<String>, String, Option<String>), String> {
    // Reserve a bare connection before reading; nested callers retain their
    // transaction, while the savepoint still undoes only this assignment.
    crate::db::with_immediate_admission(conn, || {
        conn.execute_batch("SAVEPOINT assign_driver")
            .map_err(|e| format!("savepoint driver assignment: {e}"))?;
        let result = (|| {
            let order_id = resolve_renderer_order_id(conn, order_id_raw)?;
            let driver_name = resolve_driver_display_name(conn, driver_id);
            ensure_box_order_mutation_allowed(
                conn,
                &order_id,
                "delivered",
                BoxOrderMutation::Generic,
            )?;
            let current_status: String = conn
                .query_row(
                    "SELECT COALESCE(status, 'pending') FROM orders WHERE id = ?1",
                    rusqlite::params![order_id],
                    |row| row.get(0),
                )
                .map_err(|e| format!("load order status: {e}"))?;

            if matches!(current_status.as_str(), "cancelled" | "canceled") {
                return Err("Cannot assign a driver to a cancelled order".into());
            }

            // Only create driver_earnings for delivery orders
            let is_delivery: bool = conn
                .query_row(
                    "SELECT COALESCE(order_type, '') = 'delivery' FROM orders WHERE id = ?1",
                    rusqlite::params![order_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);

            if !is_delivery {
                return Err("Driver assignment is only supported for delivery orders".into());
            }

            let driver_shift_id = if is_delivery {
                order_ownership::resolve_driver_shift_id(conn, driver_id, None)?
            } else {
                None
            };

            let shift_id = driver_shift_id
                .as_deref()
                .ok_or_else(|| "Driver must have an active shift before assignment".to_string())?;

            // The assignment queues the driver earning, the receipt that now names
            // the driver for its tip, and the order update. A full queue refuses it
            // before the order moves to the driver or the earning is written
            // (offline-week audit #3: the update row used to be dropped, and a
            // refused earning or receipt row left the assignment half applied).
            crate::sync_queue::ensure_enqueue_capacity(conn, 3)?;

            let platform_cash = match cash {
                DriverAssignmentCash::Direct { actor } => {
                    crate::platform_cash_assignment::PlatformCash::before_move(
                        conn, &order_id, driver_id, shift_id, now,
                    )
                    .map(|cash| (cash, actor))
                }
                DriverAssignmentCash::Disabled => None,
            };

            let assignment = order_ownership::assign_order_to_driver_shift(
                conn,
                &order_id,
                driver_id,
                driver_name.as_deref(),
                shift_id,
                now,
            )?;

            let tail = |assignment: &order_ownership::DriverOwnershipAssignment,
                        strict: bool|
             -> Result<String, String> {
                let earning_id = order_ownership::upsert_driver_earning(
                    conn, &order_id, driver_id, assignment, now,
                )?;

                // A delivery tip can be collected before dispatch. Resolve every pending
                // driver allocation to the actual driver/shift at the same point that the
                // canonical driver earning is created, then rebuild its payment sync row
                // so an already-offline payment cannot retain a stale pending recipient.
                resolve_delivery_tip_recipients_for_assignment(
                    conn,
                    &order_id,
                    driver_id,
                    &assignment.driver_shift_id,
                    now,
                )?;

                let assigned_status = conn
                    .query_row(
                        "SELECT COALESCE(status, 'pending') FROM orders WHERE id = ?1",
                        rusqlite::params![order_id],
                        |row| row.get(0),
                    )
                    .or_else(|error| {
                        if strict {
                            Err(error)
                        } else {
                            Ok(current_status.clone())
                        }
                    })
                    .map_err(|error| format!("read assigned order status: {error}"))?;

                let update = conn.execute(
                    "UPDATE orders
         SET delivery_notes = COALESCE(?1, delivery_notes),
             sync_status = 'pending',
             updated_at = ?2
         WHERE id = ?3",
                    rusqlite::params![notes, now, order_id],
                );

                if strict {
                    let updated =
                        update.map_err(|error| format!("write assigned order notes: {error}"))?;
                    if updated != 1 {
                        return Err("Assigned order notes were not written".into());
                    }
                }

                let driver_earning_sync_payload =
                    order_ownership::build_driver_earning_sync_payload(conn, &earning_id)?;
                order_ownership::enqueue_or_refresh_driver_earning_sync_row(
                    conn,
                    &earning_id,
                    &driver_earning_sync_payload,
                )?;

                let order_sync_payload = serde_json::json!({
                    "orderId": order_id,
                    "orderType": "delivery",
                    "status": assigned_status,
                    "driverId": driver_id,
                    "driverName": driver_name,
                    "deliveryNotes": notes,
                });
                enqueue_order_sync_payload(conn, &order_id, &order_sync_payload)?;
                Ok(assigned_status)
            };

            // The release reserves three rows. Leave room for the receipt,
            // the driver's checkout, and a checkout earning refresh.
            let with_cash = match platform_cash {
                Some((cash, actor))
                    if assignment.completion_refusal.is_none()
                        && crate::sync_queue::ensure_enqueue_capacity(conn, 3 + 1 + 2).is_ok() =>
                {
                    cash.try_with_tail(conn, actor, now, || {
                        let paid =
                            order_ownership::load_order_attribution_snapshot(conn, &order_id)?;
                        let paid_assignment = order_ownership::DriverOwnershipAssignment {
                            completion_refusal: None,
                            pre_assignment_status: assignment.pre_assignment_status.clone(),
                            driver_shift_id: assignment.driver_shift_id.clone(),
                            branch_id: paid.branch_id,
                            delivery_fee: paid.delivery_fee,
                            tip_amount: paid.tip_amount,
                            payment_method: paid.payment_method,
                            cash_collected: paid.cash_collected,
                            card_amount: paid.card_amount,
                        };
                        tail(&paid_assignment, true)
                    })?
                }
                _ => None,
            };
            let assigned_status = match with_cash {
                Some(status) => status,
                None => tail(&assignment, false)?,
            };
            Ok((
                order_id,
                driver_name,
                assigned_status,
                assignment.completion_refusal,
            ))
        })()
        .and_then(|assigned| {
            conn.execute_batch("RELEASE assign_driver")
                .map_err(|e| format!("release driver assignment: {e}"))?;
            Ok(assigned)
        });
        match result {
            Ok(assigned) => Ok(assigned),
            Err(error) => {
                if let Err(rollback_error) =
                    conn.execute_batch("ROLLBACK TO assign_driver; RELEASE assign_driver")
                {
                    tracing::warn!(%rollback_error, "Could not roll back driver assignment");
                }
                Err(error)
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Change the driver of a delivery (founder request, Tomikro 26/10/2026)
// ---------------------------------------------------------------------------
//
// Symptom: the cashier picked the wrong driver; the order went to the
// delivered list and another driver carried it. Nothing could correct it:
// the delivered tab lost its "change driver" action in 1.4.40 (replaced by
// RESET) and the order's Edit options offered customer, items, payment and
// order type only.
//
// "Change driver" in the Edit options moves the order and everything tied to
// its driver to the driver who carried it: the driver earning (fee, tip, cash
// collected, cash to return), the receipts' courier custody and a delivery
// tip's recipient. The driver checkout, the shift summary and the Z read
// those, so they show the order under the new driver.
//
// Rules (Android `OrderService.changeOrderDriverAsync` holds the same):
// - Delivery orders only; never a cancelled or refunded order, never one the
//   platform's own rider carries.
// - The new driver is checked in: an active driver shift in the order's branch.
// - Both shifts are open: the earning's (and the order's) shift is active and
//   the earning is neither settled nor handed over. A closed shift's cash is
//   never rewritten; the cashier is told why.
// - An order with a refund, a void, a payment set aside or cash handed back
//   keeps its driver: who handed back what cannot be moved.
// - Same money: the earning row moves as it is (only `driver_id` and
//   `staff_shift_id` change) and is checked unchanged before the commit.
// - A correction (the order already has a driver) needs the void-payments
//   approval, the approval of a payment tender correction on Android (the
//   operator's own store right, else a manager's PIN). Giving a driver to an
//   order that has none is an ordinary assignment.
// - Audited in `recovery_action_log`: who, from whom, to whom, the money.
// - Synced through the existing queues: the earning (same id, new driver and
//   shift) and the order's driver.

pub(crate) const DRIVER_CHANGE_CANCELLED: &str = "DRIVER_CHANGE_CANCELLED";
pub(crate) const DRIVER_CHANGE_NOT_DELIVERY: &str = "DRIVER_CHANGE_NOT_DELIVERY";
pub(crate) const DRIVER_CHANGE_PLATFORM_FLEET: &str = "DRIVER_CHANGE_PLATFORM_FLEET";
pub(crate) const DRIVER_CHANGE_SAME_DRIVER: &str = "DRIVER_CHANGE_SAME_DRIVER";
pub(crate) const DRIVER_CHANGE_NEW_DRIVER_OFF_SHIFT: &str = "DRIVER_CHANGE_NEW_DRIVER_OFF_SHIFT";
pub(crate) const DRIVER_CHANGE_SHIFT_CLOSED: &str = "DRIVER_CHANGE_SHIFT_CLOSED";
pub(crate) const DRIVER_CHANGE_ADJUSTED_ORDER: &str = "DRIVER_CHANGE_ADJUSTED_ORDER";
pub(crate) const DRIVER_CHANGE_SYNC_IN_PROGRESS: &str = "DRIVER_CHANGE_SYNC_IN_PROGRESS";
pub(crate) const DRIVER_CHANGE_CURRENCY_MISMATCH: &str = "DRIVER_CHANGE_CURRENCY_MISMATCH";
pub(crate) const DRIVER_CHANGE_MONEY_CHANGED: &str = "DRIVER_CHANGE_MONEY_CHANGED";

fn driver_change_refusal(code: &str, detail: &str) -> String {
    format!("{code}: {detail}")
}

/// What a driver change will do, read before anyone's PIN is asked and read
/// again inside the write.
#[derive(Debug, Clone)]
pub(crate) struct DriverChangePlan {
    pub order_id: String,
    pub previous_driver_id: Option<String>,
    pub previous_driver_name: Option<String>,
    pub previous_shift_id: Option<String>,
    pub earning_id: Option<String>,
    pub new_driver_id: String,
    pub new_driver_name: Option<String>,
    pub new_shift_id: String,
}

impl DriverChangePlan {
    /// The order already has a driver: changing it is a money correction.
    pub(crate) fn is_correction(&self) -> bool {
        self.previous_driver_id.is_some()
    }
}

/// Who changed the driver, and who approved it.
#[derive(Debug, Clone, Default)]
pub(crate) struct DriverChangeActor {
    pub staff_id: Option<String>,
    pub approved_by: Option<String>,
    pub approval_via: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriverChangeOutcome {
    pub completion_refusal: Option<String>,
    pub order_id: String,
    pub status: String,
    pub previous_driver_id: Option<String>,
    pub previous_driver_name: Option<String>,
    pub driver_id: String,
    pub driver_name: Option<String>,
    pub earning_id: Option<String>,
    /// True when an earlier driver was replaced (not a first assignment).
    pub corrected: bool,
}

/// The driver earning's money, in cents: fee, tip, total, cash collected,
/// card, cash to return.
fn driver_change_earning_money(
    conn: &rusqlite::Connection,
    earning_id: &str,
) -> Result<[i64; 6], String> {
    conn.query_row(
        "SELECT COALESCE(delivery_fee_cents, CAST(ROUND(delivery_fee * 100) AS INTEGER), 0),
                COALESCE(tip_amount_cents, CAST(ROUND(tip_amount * 100) AS INTEGER), 0),
                COALESCE(total_earning_cents, CAST(ROUND(total_earning * 100) AS INTEGER), 0),
                COALESCE(cash_collected_cents, CAST(ROUND(cash_collected * 100) AS INTEGER), 0),
                COALESCE(card_amount_cents, CAST(ROUND(card_amount * 100) AS INTEGER), 0),
                COALESCE(cash_to_return_cents, CAST(ROUND(cash_to_return * 100) AS INTEGER), 0)
         FROM driver_earnings
         WHERE id = ?1",
        rusqlite::params![earning_id],
        |row| {
            Ok([
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ])
        },
    )
    .map_err(|e| format!("read the driver earning's money: {e}"))
}

fn driver_change_shift_is_open(
    conn: &rusqlite::Connection,
    shift_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT LOWER(TRIM(COALESCE(status, ''))) = 'active'
                AND NULLIF(TRIM(COALESCE(check_out_time, '')), '') IS NULL
         FROM staff_shifts
         WHERE id = ?1",
        rusqlite::params![shift_id],
        |row| row.get::<_, bool>(0),
    )
    .optional()
    .map(|open| open.unwrap_or(false))
    .map_err(|e| format!("read the shift of a driver change: {e}"))
}

/// A refund, a void, a payment set aside or cash handed back: money already
/// left someone's hands for this order.
fn driver_change_order_has_money_adjustments(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<bool, String> {
    let adjusted: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM payment_adjustments WHERE order_id = ?1)
                 OR EXISTS(
                     SELECT 1 FROM order_payments
                     WHERE order_id = ?1
                       AND LOWER(TRIM(COALESCE(status, ''))) IN
                           ('refunded', 'partially_refunded', 'voided', 'duplicate_review')
                 )",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("read the order's refunds before a driver change: {e}"))?;
    Ok(adjusted || crate::staff_cash_returns::sum(conn, Some(order_id), None)? > 0)
}

/// Read every rule of a driver change; nothing is written.
pub(crate) fn plan_driver_change(
    conn: &rusqlite::Connection,
    order_id_raw: &str,
    new_driver_id: &str,
) -> Result<DriverChangePlan, String> {
    let order_id = resolve_renderer_order_id(conn, order_id_raw.trim())?;
    ensure_box_order_mutation_allowed(conn, &order_id, "delivered", BoxOrderMutation::Generic)?;
    let new_driver_id = new_driver_id.trim().to_string();
    if new_driver_id.is_empty() {
        return Err("Missing driverId".into());
    }
    #[allow(clippy::type_complexity)]
    let (status, order_type, order_driver_id, order_driver_name, order_shift_id, branch_id): (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT LOWER(TRIM(COALESCE(status, 'pending'))),
                    LOWER(TRIM(COALESCE(order_type, ''))),
                    NULLIF(TRIM(COALESCE(driver_id, '')), ''),
                    NULLIF(TRIM(COALESCE(driver_name, '')), ''),
                    NULLIF(TRIM(COALESCE(staff_shift_id, '')), ''),
                    TRIM(COALESCE(branch_id, ''))
             FROM orders
             WHERE id = ?1",
            rusqlite::params![order_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .map_err(|e| format!("load the order of a driver change: {e}"))?;

    if matches!(status.as_str(), "cancelled" | "canceled" | "refunded") {
        return Err(driver_change_refusal(
            DRIVER_CHANGE_CANCELLED,
            "A cancelled or refunded order has no driver to change",
        ));
    }
    if order_type != "delivery" {
        return Err(driver_change_refusal(
            DRIVER_CHANGE_NOT_DELIVERY,
            "Only a delivery order has a driver",
        ));
    }
    if order_is_platform_fleet(conn, &order_id) {
        return Err(driver_change_refusal(
            DRIVER_CHANGE_PLATFORM_FLEET,
            "The delivery platform's own rider carries this order",
        ));
    }

    #[allow(clippy::type_complexity)]
    let earning: Option<(String, String, Option<String>, i64, i64)> = conn
        .query_row(
            "SELECT id,
                    TRIM(COALESCE(driver_id, '')),
                    NULLIF(TRIM(COALESCE(staff_shift_id, '')), ''),
                    COALESCE(settled, 0),
                    COALESCE(is_transferred, 0)
             FROM driver_earnings
             WHERE order_id = ?1
             ORDER BY created_at ASC
             LIMIT 1",
            rusqlite::params![order_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("load the driver earning of a driver change: {e}"))?;

    let previous_driver_id = earning
        .as_ref()
        .map(|(_, driver, ..)| driver.clone())
        .filter(|driver| !driver.is_empty())
        .or_else(|| order_driver_id.clone());
    if previous_driver_id.as_deref() == Some(new_driver_id.as_str()) {
        return Err(driver_change_refusal(
            DRIVER_CHANGE_SAME_DRIVER,
            "The order already has this driver",
        ));
    }

    let new_shift_id = order_ownership::resolve_driver_shift_id(conn, &new_driver_id, None)?
        .ok_or_else(|| {
            driver_change_refusal(
                DRIVER_CHANGE_NEW_DRIVER_OFF_SHIFT,
                "The new driver is not checked in",
            )
        })?;
    let new_shift_branch: String = conn
        .query_row(
            "SELECT TRIM(COALESCE(branch_id, '')) FROM staff_shifts WHERE id = ?1",
            rusqlite::params![new_shift_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("load the new driver's shift: {e}"))?;
    if !branch_id.is_empty() && !new_shift_branch.is_empty() && new_shift_branch != branch_id {
        return Err(driver_change_refusal(
            DRIVER_CHANGE_NEW_DRIVER_OFF_SHIFT,
            "The new driver is checked in at another store",
        ));
    }

    let previous_shift_id = earning
        .as_ref()
        .and_then(|(_, _, shift, ..)| shift.clone())
        .or_else(|| order_shift_id.clone());

    if previous_driver_id.is_some() {
        let closed = || {
            driver_change_refusal(
                DRIVER_CHANGE_SHIFT_CLOSED,
                "The driver's shift this order belongs to is closed or settled",
            )
        };
        if earning
            .as_ref()
            .is_some_and(|(_, _, _, settled, transferred)| *settled != 0 || *transferred != 0)
        {
            return Err(closed());
        }
        let Some(previous_shift) = previous_shift_id.as_deref() else {
            return Err(closed());
        };
        if !driver_change_shift_is_open(conn, previous_shift)? {
            return Err(closed());
        }
        if let Some(order_shift) = order_shift_id.as_deref() {
            if order_shift != previous_shift && !driver_change_shift_is_open(conn, order_shift)? {
                return Err(closed());
            }
        }
        if driver_change_order_has_money_adjustments(conn, &order_id)? {
            return Err(driver_change_refusal(
                DRIVER_CHANGE_ADJUSTED_ORDER,
                "The order has a refund, a void or money handed back",
            ));
        }
        if let Some((earning_id, ..)) = earning.as_ref() {
            let syncing: bool = conn
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM parity_sync_queue
                         WHERE table_name = 'driver_earnings'
                           AND record_id = ?1
                           AND LOWER(TRIM(status)) = 'processing'
                     )",
                    rusqlite::params![earning_id],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read the driver earning's sync: {e}"))?;
            if syncing {
                return Err(driver_change_refusal(
                    DRIVER_CHANGE_SYNC_IN_PROGRESS,
                    "The driver earning is being sent right now",
                ));
            }
            let earning_currency =
                crate::shifts::recorded_operating_currency(conn, "driver_earnings", earning_id)?;
            let shift_currency =
                crate::shifts::recorded_operating_currency(conn, "staff_shifts", &new_shift_id)?;
            if let (Some(earning_currency), Some(shift_currency)) =
                (earning_currency.as_deref(), shift_currency.as_deref())
            {
                if earning_currency != shift_currency {
                    return Err(driver_change_refusal(
                        DRIVER_CHANGE_CURRENCY_MISMATCH,
                        "The new driver's shift runs in another currency",
                    ));
                }
            }
        }
        // The courier's money must be readable before anything moves.
        order_ownership::load_order_attribution_snapshot(conn, &order_id)?;
    } else if order_ownership::is_final_order_status(&status) {
        // A delivered order without a driver: its money sits in the shift
        // that delivered it, which must still be open to hand it over.
        if let Some(order_shift) = order_shift_id.as_deref() {
            if !driver_change_shift_is_open(conn, order_shift)? {
                return Err(driver_change_refusal(
                    DRIVER_CHANGE_SHIFT_CLOSED,
                    "The shift this order belongs to is closed",
                ));
            }
        }
    }

    let previous_driver_name = previous_driver_id.as_deref().and_then(|driver| {
        let recorded = order_driver_name
            .clone()
            .filter(|_| order_driver_id.as_deref() == Some(driver));
        recorded.or_else(|| resolve_driver_display_name(conn, driver))
    });

    Ok(DriverChangePlan {
        order_id,
        new_driver_name: resolve_driver_display_name(conn, &new_driver_id),
        previous_driver_id,
        previous_driver_name,
        previous_shift_id,
        earning_id: earning.map(|(id, ..)| id),
        new_driver_id,
        new_shift_id,
    })
}

/// Change (or give) the driver of a delivery order, in one transaction. The
/// caller has authorized a correction ([`DriverChangePlan::is_correction`]).
pub(crate) fn change_order_driver_locally(
    conn: &mut rusqlite::Connection,
    order_id_raw: &str,
    new_driver_id: &str,
    actor: &DriverChangeActor,
    now: &str,
) -> Result<DriverChangeOutcome, String> {
    let tx = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin the driver change: {e}"))?;
    let plan = plan_driver_change(&tx, order_id_raw, new_driver_id)?;
    let outcome = if plan.is_correction() {
        move_order_to_driver(&tx, &plan, now)?
    } else {
        let (order_id, driver_name, status, completion_refusal) =
            assign_driver_locally_with_platform_cash(
                &tx,
                &plan.order_id,
                &plan.new_driver_id,
                None,
                now,
                DriverAssignmentCash::Disabled,
            )?;
        let earning_id: Option<String> = tx
            .query_row(
                "SELECT id FROM driver_earnings WHERE order_id = ?1 LIMIT 1",
                rusqlite::params![order_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("read the new driver earning: {e}"))?;
        DriverChangeOutcome {
            completion_refusal,
            order_id,
            status,
            previous_driver_id: None,
            previous_driver_name: None,
            driver_id: plan.new_driver_id.clone(),
            driver_name,
            earning_id,
            corrected: false,
        }
    };
    record_driver_change_audit(&tx, &plan, &outcome, actor, now)?;
    tx.commit()
        .map_err(|e| format!("commit the driver change: {e}"))?;
    Ok(outcome)
}

/// The correction itself: the order, its receipts' custody, the earning and a
/// delivery tip's recipient move from the old driver's shift to the new one.
fn move_order_to_driver(
    tx: &rusqlite::Connection,
    plan: &DriverChangePlan,
    now: &str,
) -> Result<DriverChangeOutcome, String> {
    // The earning, the order update and a tip receipt are queued; a full
    // queue refuses before anything moves.
    crate::sync_queue::ensure_enqueue_capacity(tx, 3)?;
    let money_before = plan
        .earning_id
        .as_deref()
        .map(|earning_id| driver_change_earning_money(tx, earning_id))
        .transpose()?;

    let mut completion_refusal = None;
    let earning_id = match plan.earning_id.as_deref() {
        Some(earning_id) => {
            // Status unchanged; the receipts' custody follows the order.
            order_ownership::apply_order_attribution(
                tx,
                &plan.order_id,
                Some(&plan.new_shift_id),
                Some(&plan.new_driver_id),
                Some(&plan.new_driver_id),
                plan.new_driver_name.as_deref(),
                Some("delivery"),
                None,
                true,
                now,
            )?;
            db::delete_setting(tx, crate::delivery_dispatch::ORDER_METADATA, &plan.order_id)?;
            tx.execute(
                "UPDATE driver_earnings
                 SET driver_id = ?1,
                     staff_shift_id = ?2,
                     updated_at = ?3
                 WHERE id = ?4",
                rusqlite::params![plan.new_driver_id, plan.new_shift_id, now, earning_id],
            )
            .map_err(|e| format!("move the driver earning: {e}"))?;
            earning_id.to_string()
        }
        None => {
            // An older order with a driver and no earning: the earning is
            // written as an assignment writes it, from the payment rows.
            let assignment = order_ownership::assign_order_to_driver_shift(
                tx,
                &plan.order_id,
                &plan.new_driver_id,
                plan.new_driver_name.as_deref(),
                &plan.new_shift_id,
                now,
            )?;
            completion_refusal = assignment.completion_refusal.clone();
            order_ownership::upsert_driver_earning(
                tx,
                &plan.order_id,
                &plan.new_driver_id,
                &assignment,
                now,
            )?
        }
    };

    resolve_delivery_tip_recipients_for_assignment(
        tx,
        &plan.order_id,
        &plan.new_driver_id,
        &plan.new_shift_id,
        now,
    )?;

    if let Some(before) = money_before {
        if driver_change_earning_money(tx, &earning_id)? != before {
            return Err(driver_change_refusal(
                DRIVER_CHANGE_MONEY_CHANGED,
                "The driver earning's money would change; nothing was moved",
            ));
        }
    }

    let earning_payload = order_ownership::build_driver_earning_sync_payload(tx, &earning_id)?;
    order_ownership::enqueue_or_refresh_driver_earning_sync_row(tx, &earning_id, &earning_payload)?;

    let status: String = tx
        .query_row(
            "SELECT COALESCE(status, 'pending') FROM orders WHERE id = ?1",
            rusqlite::params![plan.order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("read the order after a driver change: {e}"))?;
    // `driverReassigned` lets the order update carry the new driver's id
    // (`sync_queue::prepare_order_request`); its name always goes.
    enqueue_order_sync_payload(
        tx,
        &plan.order_id,
        &serde_json::json!({
            "orderId": plan.order_id,
            "orderType": "delivery",
            "status": status,
            "driverId": plan.new_driver_id,
            "driverName": plan.new_driver_name,
            "driverReassigned": true,
            "previousDriverId": plan.previous_driver_id,
        }),
    )?;

    Ok(DriverChangeOutcome {
        completion_refusal,
        order_id: plan.order_id.clone(),
        status,
        previous_driver_id: plan.previous_driver_id.clone(),
        previous_driver_name: plan.previous_driver_name.clone(),
        driver_id: plan.new_driver_id.clone(),
        driver_name: plan.new_driver_name.clone(),
        earning_id: Some(earning_id),
        corrected: true,
    })
}

fn record_driver_change_audit(
    tx: &rusqlite::Connection,
    plan: &DriverChangePlan,
    outcome: &DriverChangeOutcome,
    actor: &DriverChangeActor,
    now: &str,
) -> Result<(), String> {
    let order_number: Option<String> = tx
        .query_row(
            "SELECT COALESCE(NULLIF(TRIM(display_order_number), ''), order_number)
             FROM orders WHERE id = ?1",
            rusqlite::params![plan.order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("read the order number for the driver change audit: {e}"))?
        .flatten();
    let money = outcome
        .earning_id
        .as_deref()
        .map(|earning_id| driver_change_earning_money(tx, earning_id))
        .transpose()?;
    let evidence = serde_json::json!({
        "fromDriverId": plan.previous_driver_id,
        "fromDriverName": plan.previous_driver_name,
        "fromShiftId": plan.previous_shift_id,
        "toDriverId": outcome.driver_id,
        "toDriverName": outcome.driver_name,
        "toShiftId": plan.new_shift_id,
        "earningId": outcome.earning_id,
        "money": money.map(|[fee, tip, total, cash, card, to_return]| serde_json::json!({
            "deliveryFeeCents": fee,
            "tipCents": tip,
            "totalEarningCents": total,
            "cashCollectedCents": cash,
            "cardCents": card,
            "cashToReturnCents": to_return,
        })),
        "corrected": outcome.corrected,
        "changedBy": actor.staff_id,
        "approvedBy": actor.approved_by,
        "approvalVia": actor.approval_via,
        "changedAt": now,
    });
    let message = format!(
        "Driver changed from {} to {}",
        plan.previous_driver_name
            .as_deref()
            .or(plan.previous_driver_id.as_deref())
            .unwrap_or("-"),
        outcome
            .driver_name
            .as_deref()
            .unwrap_or(outcome.driver_id.as_str())
    );
    tx.execute(
        "INSERT INTO recovery_action_log (
             id, action_id, issue_code, entity_type, entity_id, order_id, order_number,
             success, message, actor_staff_id, payload_json, created_at
         ) VALUES (?1, 'order_driver_change', 'ORDER_DRIVER_CORRECTION', 'order', ?2, ?2, ?3,
                   1, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            uuid::Uuid::new_v4().to_string(),
            plan.order_id,
            order_number,
            message,
            actor.approved_by.as_deref().or(actor.staff_id.as_deref()),
            evidence.to_string(),
            now,
        ],
    )
    .map_err(|e| format!("write the driver change audit: {e}"))?;
    Ok(())
}

/// "Change driver" from the order's Edit options. Payload
/// `{ orderId, driverId }`. A correction asks for the void-payments approval
/// (`REAUTH_REQUIRED`, which the renderer answers with a PIN and retries).
#[tauri::command]
pub async fn order_change_driver(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    run_blocking_command("order_change_driver", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<crate::auth::AuthState>();
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        let payload = arg0.ok_or("Missing driver change payload")?;
        let order_id_raw =
            value_str(&payload, &["orderId", "order_id"]).ok_or("Missing orderId")?;
        let driver_id =
            value_str(&payload, &["driverId", "driver_id"]).ok_or("Missing driverId")?;

        // Refuse before anyone's PIN is asked.
        let plan = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            plan_driver_change(&conn, &order_id_raw, &driver_id)?
        };
        let session = crate::auth::get_session_json(&auth_state);
        let session_staff = ["databaseStaffId", "staffId"].iter().find_map(|key| {
            session
                .get(*key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        });
        let mut actor = DriverChangeActor {
            staff_id: session_staff,
            ..DriverChangeActor::default()
        };
        if plan.is_correction() {
            let approver = crate::auth::authorize_permitted_money_action(
                crate::auth::MoneyApproval::VoidPayments,
                &db,
                &auth_state,
            )?;
            actor.approved_by = approver.manager_staff_id.clone();
            actor.approval_via = Some(approver.via.to_string());
        }

        let now = Utc::now().to_rfc3339();
        let outcome = {
            let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
            change_order_driver_locally(&mut conn, &order_id_raw, &driver_id, &actor, &now)?
        };

        let event = serde_json::json!({
            "orderId": order_id_raw,
            "status": outcome.status,
            "driverId": outcome.driver_id,
            "driverName": outcome.driver_name,
            "previousDriverId": outcome.previous_driver_id,
            "driverChanged": true,
        });
        let _ = app.emit(
            "order_status_updated",
            serde_json::json!({ "orderId": order_id_raw, "status": outcome.status }),
        );
        let _ = app.emit("order_realtime_update", event);
        Ok(serde_json::json!({ "success": true, "data": outcome }))
    })
    .await
}

fn clear_delivery_tip_recipients_for_reset(
    conn: &rusqlite::Connection,
    order_id: &str,
    now: &str,
) -> Result<usize, String> {
    let payment_ids = {
        let mut statement = conn
            .prepare(&format!(
                // A payment set aside for review keeps its tip exactly as
                // recorded: it is not money, and it is never re-sent.
                "SELECT id
                 FROM order_payments
                 WHERE order_id = ?1
                   AND tip_recipient_role = 'driver'
                   AND NOT {}
                   AND COALESCE(
                         tip_amount_cents,
                         CAST(ROUND(tip_amount * 100) AS INTEGER),
                         0
                       ) > 0",
                crate::payment_review::set_aside_payment_sql("order_payments")
            ))
            .map_err(|e| format!("prepare delivery tip reset lookup: {e}"))?;
        let rows = statement
            .query_map(rusqlite::params![order_id], |row| row.get::<_, String>(0))
            .map_err(|e| format!("load delivery tip reset payments: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read delivery tip reset payment: {e}"))?
    };

    if payment_ids.is_empty() {
        return Ok(0);
    }

    conn.execute(
        &format!(
            "UPDATE order_payments
         SET tip_recipient_staff_id = NULL,
             tip_recipient_staff_shift_id = NULL,
             sync_status = 'pending',
             sync_state = CASE
                 WHEN EXISTS (
                     SELECT 1
                     FROM orders
                     WHERE orders.id = order_payments.order_id
                       AND COALESCE(orders.supabase_id, '') != ''
                 ) THEN 'pending'
                 ELSE 'waiting_parent'
             END,
             updated_at = ?1
         WHERE order_id = ?2
           AND tip_recipient_role = 'driver'
           AND NOT {}
           AND COALESCE(
                 tip_amount_cents,
                 CAST(ROUND(tip_amount * 100) AS INTEGER),
                 0
               ) > 0",
            crate::payment_review::set_aside_payment_sql("order_payments")
        ),
        rusqlite::params![now, order_id],
    )
    .map_err(|e| format!("clear delivery tip recipient for reset: {e}"))?;

    for payment_id in &payment_ids {
        payments::refresh_payment_sync_queue_entry(conn, payment_id)?;
    }

    Ok(payment_ids.len())
}

fn reset_order_row_to_active(
    conn: &rusqlite::Connection,
    order_id: &str,
    order_type: &str,
    target_status: &str,
    now: &str,
) -> Result<usize, String> {
    conn.execute(
        "UPDATE orders
         SET status = ?4,
             order_type = ?1,
             driver_id = NULL,
             driver_name = NULL,
             cancellation_reason = NULL,
             sync_status = 'pending',
             updated_at = ?2
         WHERE id = ?3",
        rusqlite::params![order_type, now, order_id, target_status],
    )
    .map_err(|e| format!("reset order to active: {e}"))
}

#[tauri::command]
pub async fn order_reset_to_active(
    arg0: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_reset_to_active", move || {
        let db = app.state::<db::DbState>();
        let order_id_raw = arg0.ok_or("Missing orderId")?;
        let now = Utc::now().to_rfc3339();
        let (order_id, order_type, driver_was_unassigned, removed_driver_earning) = {
            let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
            reset_order_to_active_locally(&mut conn, &order_id_raw, &now)?
        };

        let event_payload = serde_json::json!({
            "orderId": order_id,
            "status": "pending",
            "orderType": order_type,
            "driverId": serde_json::Value::Null,
            "driverName": serde_json::Value::Null,
            "resetToActive": true,
        });
        let _ = app.emit("order_status_updated", event_payload.clone());
        let _ = app.emit("order_realtime_update", event_payload.clone());

        Ok(serde_json::json!({
            "success": true,
            "data": {
                "orderId": order_id_raw,
                "status": "pending",
                "orderType": order_type,
                "driverUnassigned": driver_was_unassigned,
                "driverEarningRemoved": removed_driver_earning,
            }
        }))
    })
    .await
}

/// The local half of `order_reset_to_active` (RESET of a delivered or
/// completed order), written in one transaction. Answers the local order id,
/// its order type, whether a driver was unassigned and whether a driver
/// earning was removed.
pub(crate) fn reset_order_to_active_locally(
    conn: &mut rusqlite::Connection,
    order_id_raw: &str,
    now: &str,
) -> Result<(String, String, bool, bool), String> {
    let target_status = "pending";
    let order_id = resolve_renderer_order_id(conn, order_id_raw)?;
    ensure_box_order_mutation_allowed(conn, &order_id, target_status, BoxOrderMutation::Generic)?;
    let (current_status, order_type, current_driver_id): (String, String, Option<String>) = conn
        .query_row(
            "SELECT
                 COALESCE(status, 'pending'),
                 COALESCE(order_type, 'pickup'),
                 driver_id
             FROM orders
             WHERE id = ?1",
            rusqlite::params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| format!("load reset order context: {e}"))?;
    let normalized_status = normalize_status_for_storage(&current_status);
    if !matches!(normalized_status.as_str(), "delivered" | "completed") {
        return Err(format!(
            "Only delivered or completed orders can be reset (current: {normalized_status})"
        ));
    }

    let acting_terminal_id = storage::get_credential("terminal_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            db::get_setting(conn, "terminal", "terminal_id")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        });

    let tx = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin order reset transaction: {e}"))?;

    let earning_removed = reset_order_to_active_in_transaction(
        &tx,
        &order_id,
        &order_type,
        target_status,
        acting_terminal_id.as_deref(),
        now,
        false,
    )?;
    let _ = db::delete_setting(&tx, crate::delivery_dispatch::ORDER_METADATA, &order_id);
    tx.commit()
        .map_err(|e| format!("commit order reset transaction: {e}"))?;

    Ok((
        order_id,
        order_type,
        current_driver_id.is_some(),
        earning_removed,
    ))
}

pub(crate) fn driver_return_reset_allowed(
    conn: &rusqlite::Connection,
    order_id: &str,
    target_status: &str,
) -> Result<(), String> {
    ensure_renderer_order_is_not_repair_settlement(conn, order_id)?;
    ensure_box_order_mutation_allowed(conn, order_id, target_status, BoxOrderMutation::Generic)
}

pub(crate) fn reset_order_to_active_in_transaction(
    tx: &rusqlite::Connection,
    order_id: &str,
    order_type: &str,
    target_status: &str,
    acting_terminal_id: Option<&str>,
    now: &str,
    require_queue_cleanup: bool,
) -> Result<bool, String> {
    // Driver assignment moves the completed payment/drawer ownership to
    // the driver's shift. RESET must move that attribution back to the
    // cashier before clearing the driver, while preserving delivery as
    // the actual order type.
    if order_type.eq_ignore_ascii_case("delivery") {
        order_ownership::assign_order_to_cashier_pickup(tx, order_id, acting_terminal_id, now)?;
    }

    let removed_driver_earning = order_ownership::remove_driver_earning_for_order(tx, order_id)?;
    if let Some(ref removed) = removed_driver_earning {
        let cleaned = sync::clear_non_repair_unsynced_parity_items(
            tx,
            "driver_earnings",
            removed.id.as_str(),
        );
        if require_queue_cleanup {
            cleaned?;
        }

        if removed.supabase_id.is_some() {
            let mut driver_sync_payload = serde_json::json!({
                "id": removed.id.clone(),
                "supabase_id": removed.supabase_id.clone(),
                "order_id": order_id,
                "deleted_at": now,
            });
            order_ownership::add_order_organization(tx, order_id, &mut driver_sync_payload);
            crate::sync_queue::enqueue_payload_item(
                tx,
                "driver_earnings",
                &removed.id,
                "DELETE",
                &driver_sync_payload,
                Some(1),
                Some("financial"),
                Some("manual"),
                Some(1),
            )
            .map_err(|e| format!("enqueue reset driver earning deletion: {e}"))?;
        }
    }

    clear_delivery_tip_recipients_for_reset(tx, order_id, now)?;

    reset_order_row_to_active(tx, order_id, order_type, target_status, now)?;

    let sync_payload = serde_json::json!({
        "orderId": order_id,
        "orderType": order_type,
        "status": target_status,
        "driverId": serde_json::Value::Null,
        "driverName": serde_json::Value::Null,
        "resetToActive": true,
    });
    enqueue_order_sync_payload(tx, order_id, &sync_payload)?;
    Ok(removed_driver_earning.is_some())
}

/// What Ready on a platform order found before writing anything (item D8,
/// efood late Ready, 01/10/2026).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlatformReadyLocal {
    /// The order is already past Ready (out for delivery, delivered,
    /// completed): nothing to do, no write, no queue row, no PATCH.
    AlreadyClosed { status: String },
    /// The order was cancelled or refunded (by the platform, or here): no
    /// write, no settlement, no queue row, no PATCH; the cashier is told.
    Cancelled { status: String },
    /// Written and queued: the server id for the immediate PATCH and the
    /// status the order now has here (`ready`, or `delivered` for a
    /// platform-fleet order whose settlement covers it).
    Applied {
        remote_order_id: Option<String>,
        local_status: &'static str,
        completion_refusal: Option<String>,
    },
}

/// The local half of `order_notify_platform_ready`.
///
/// A stale card used to reach `ensure_order_status_transition_allowed` and
/// fail with «Invalid status transition: delivered -> ready» (a false
/// "Failed to notify the platform" toast), and a Ready on an order the
/// platform had cancelled could run the platform auto-settlement and record
/// money on a cancelled order. The precheck answers both before anything is
/// written.
pub(crate) fn notify_platform_ready_locally(
    db: &db::DbState,
    order_id_raw: &str,
    now: &str,
) -> Result<PlatformReadyLocal, String> {
    let locked = db.conn.lock().map_err(|e| e.to_string())?;
    let conn = db::immediate_transaction(&locked).map_err(|e| e.to_string())?;
    let (order_id, remote_order_id) = resolve_order_id_with_remote(&conn, order_id_raw)?;
    ensure_box_order_mutation_allowed(&conn, &order_id, "ready", BoxOrderMutation::NotifyReady)?;
    let current_status = load_canonical_order_status(&conn, &order_id)?;
    match current_status.as_str() {
        "out_for_delivery" | "delivered" | "completed" => {
            return Ok(PlatformReadyLocal::AlreadyClosed {
                status: current_status,
            });
        }
        "cancelled" | "refunded" => {
            return Ok(PlatformReadyLocal::Cancelled {
                status: current_status,
            });
        }
        _ => {}
    }
    ensure_order_status_transition_allowed(&conn, &order_id, "ready")?;
    // Ready, and for a platform-fleet order its settlement row and the
    // delivered update: a full queue refuses it before anything changes
    // here (offline-week audit #3: the update rows used to be dropped).
    crate::sync_queue::ensure_enqueue_capacity(&conn, 3)?;
    conn.execute(
        "UPDATE orders SET status = 'ready', sync_status = 'pending', updated_at = ?1 WHERE id = ?2",
        rusqlite::params![now, order_id],
    )
    .map_err(|e| format!("set ready status: {e}"))?;
    let sync_payload = serde_json::json!({
        "orderId": order_id,
        "status": "ready"
    });
    enqueue_order_sync_payload(&conn, &order_id, &sync_payload)?;
    // Platform-fleet orders (efood riders): READY is the store's last touch —
    // the platform never sends pickup/delivery events (their own written
    // answer, 29/08), so the order would sit in the grid forever. The founder
    // wants efood notified AND the card gone: ready relays to the platform
    // below, and locally the order completes to delivered in the same action.
    let mut platform_fleet_done = order_is_platform_fleet(&conn, &order_id);
    if platform_fleet_done {
        // THE-437: mirror the manual delivered path (order_update_status) —
        // settle the platform-held money before completing, and refuse to
        // hide an order that still has payment blockers. Prepaid/online and
        // platform-rider COD orders get their bank-settlement row here;
        // anything unsettleable stays at 'ready' so the operator resolves it
        // instead of discovering a blocked Z at day close.
        if let Err(error) = payments::auto_settle_platform_order(&conn, &order_id) {
            tracing::warn!(
                order_id = %order_id,
                error = %error,
                "Platform auto-settlement failed; leaving order at ready"
            );
        }
        match payment_integrity::load_order_payment_blockers(&conn, &order_id) {
            Ok(blockers) if blockers.is_empty() => {}
            Ok(_) => {
                tracing::info!(
                    order_id = %order_id,
                    "Platform-fleet order kept at ready: payment blockers remain"
                );
                platform_fleet_done = false;
            }
            Err(error) => {
                tracing::warn!(
                    order_id = %order_id,
                    error = %error,
                    "Payment blocker check failed; leaving order at ready"
                );
                platform_fleet_done = false;
            }
        }
    }
    // Ready/settlement remain allowed; hold only the incidental final move.
    let completion_refusal = if platform_fleet_done {
        crate::order_notice_recovery::require_no_open_notice(&conn, &order_id, "delivered").err()
    } else {
        None
    };
    if completion_refusal.is_some() {
        platform_fleet_done = false;
    }
    if platform_fleet_done {
        conn.execute(
            "UPDATE orders SET status = 'delivered', sync_status = 'pending', updated_at = ?1
             WHERE id = ?2",
            rusqlite::params![now, order_id],
        )
        .map_err(|e| format!("complete platform-fleet order: {e}"))?;
        enqueue_order_sync_payload(
            &conn,
            &order_id,
            &serde_json::json!({ "orderId": order_id, "status": "delivered" }),
        )?;
    }
    conn.commit().map_err(|e| e.to_string())?;
    Ok(PlatformReadyLocal::Applied {
        completion_refusal,
        remote_order_id,
        local_status: if platform_fleet_done {
            "delivered"
        } else {
            "ready"
        },
    })
}

#[tauri::command]
pub async fn order_notify_platform_ready(
    arg0: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_notify_platform_ready", move || {
        let db = app.state::<db::DbState>();
        let order_id_raw = arg0.ok_or("Missing orderId")?;
        let now = Utc::now().to_rfc3339();
        let (remote_order_id, local_status, completion_refusal) = match notify_platform_ready_locally(
            &db,
            &order_id_raw,
            &now,
        )? {
            // Nothing written, queued or sent; the renderer refreshes quietly.
            PlatformReadyLocal::AlreadyClosed { status } => {
                return Ok(
                    serde_json::json!({ "success": true, "alreadyClosed": true, "status": status }),
                );
            }
            // Nothing written, queued or sent; the renderer shows the
            // cancellation notice, never a success toast.
            PlatformReadyLocal::Cancelled { status } => {
                return Ok(
                    serde_json::json!({ "success": false, "cancelled": true, "status": status }),
                );
            }
            PlatformReadyLocal::Applied {
                remote_order_id,
                local_status,
                completion_refusal,
            } => (remote_order_id, local_status, completion_refusal),
        };
        let payload = serde_json::json!({ "orderId": order_id_raw, "status": local_status });
        let _ = app.emit("order_status_updated", payload.clone());
        let _ = app.emit("order_realtime_update", payload);
        // Immediate server PATCH so the platform "ready" relay fires in seconds
        // instead of waiting for the 15s sync loop (the queue entry above stays as
        // the offline-replay fallback, matching order_approve/order_decline).
        // Deliberately ONLY "ready": an immediate "delivered" would close the
        // server order before the queued 'ready' fallback replays, turning that
        // replay into a permanent invalid-transition failure on every online
        // press. The queued 'delivered' row closes the server order on the next
        // sync tick, after the queued 'ready' replays in order.
        if let Some(remote_order_id) = remote_order_id.as_deref() {
            spawn_immediate_order_status_patch(
                &db,
                build_order_status_patch_body(remote_order_id, "ready", None, None, None),
            );
        }
        Ok(serde_json::json!({ "success": true, "status": local_status, "completionRefusal": completion_refusal }))
    })
    .await
}

/// True for platform orders carried by the platform's own fleet
/// (`ghost_metadata.food_delivery.delivery_provider == "platform_delivery"`).
/// Store-driven platform orders keep the normal ready → delivery flow.
fn order_is_platform_fleet(conn: &rusqlite::Connection, order_id: &str) -> bool {
    let metadata: Option<String> = conn
        .query_row(
            "SELECT ghost_metadata FROM orders WHERE id = ?1",
            rusqlite::params![order_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let Some(metadata) = metadata else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&metadata)
        .ok()
        .and_then(|value| {
            value
                .get("food_delivery")?
                .get("delivery_provider")?
                .as_str()
                .map(|provider| provider == "platform_delivery")
        })
        .unwrap_or(false)
}

#[tauri::command]
pub async fn order_update_preparation(
    arg0: Option<String>,
    arg1: Option<String>,
    arg2: Option<f64>,
    arg3: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_update_preparation", move || {
        let db = app.state::<db::DbState>();
        let order_id = arg0.ok_or("Missing orderId")?;
        let stage = arg1.unwrap_or_else(|| "preparing".to_string());
        let progress = arg2.unwrap_or(0.0).clamp(0.0, 100.0);
        let message = arg3;
        {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            ensure_renderer_order_is_not_repair_settlement(&conn, &order_id)?;
            let canonical_order_id = resolve_renderer_order_id(&conn, &order_id)?;
            ensure_box_order_mutation_allowed(
                &conn,
                &canonical_order_id,
                "preparing",
                BoxOrderMutation::Generic,
            )?;
        }
        let mut all = read_local_json_array(&db, "order_preparation_states")?;
        all.retain(|item| {
            item.get("orderId")
                .and_then(|v| v.as_str())
                .map(|v| v != order_id)
                .unwrap_or(true)
        });
        all.push(serde_json::json!({
            "orderId": order_id,
            "stage": stage,
            "progress": progress,
            "message": message,
            "updatedAt": Utc::now().to_rfc3339()
        }));
        write_local_json(
            &db,
            "order_preparation_states",
            &serde_json::Value::Array(all),
        )?;

        let payload = serde_json::json!({
            "orderId": order_id,
            "preparationStage": stage,
            "preparationProgress": progress,
            "message": message
        });
        let _ = app.emit("order_realtime_update", payload.clone());
        Ok(serde_json::json!({ "success": true, "data": payload }))
    })
    .await
}

#[tauri::command]
pub async fn order_update_type(
    arg0: Option<String>,
    arg1: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_update_type", move || {
        let db = app.state::<db::DbState>();
        let order_id_raw = arg0.ok_or("Missing orderId")?;
        let order_type = arg1.ok_or("Missing orderType")?.trim().to_ascii_lowercase();
        let now = Utc::now().to_rfc3339();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let order_id = resolve_renderer_order_id(&conn, &order_id_raw)?;
        payments::ensure_ecommerce_order_mutation_allowed(&conn, &order_id, None)?;
        // The order update, and for a delivery turned pickup its earning's
        // removal: a full queue refuses the change before anything changes here
        // (offline-week audit #3: both rows used to be dropped silently).
        crate::sync_queue::ensure_enqueue_capacity(&conn, 2)?;
        let mut emitted_status: Option<String> = None;
        if order_type == "pickup" {
            // Keyring-first; plaintext `local_settings` is backward-compat fallback.
            let acting_terminal_id = storage::get_credential("terminal_id")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    db::get_setting(&conn, "terminal", "terminal_id")
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                });
            let current_status: String = conn
                .query_row(
                    "SELECT COALESCE(status, 'pending')
                 FROM orders
                 WHERE id = ?1",
                    rusqlite::params![order_id],
                    |row| row.get(0),
                )
                .map_err(|e| format!("load pickup conversion context: {e}"))?;
            order_ownership::assign_order_to_cashier_pickup(
                &conn,
                &order_id,
                acting_terminal_id.as_deref(),
                &now,
            )?;

            if let Some(removed_earning) =
                order_ownership::remove_driver_earning_for_order(&conn, &order_id)?
            {
                let _ = sync::clear_non_repair_unsynced_parity_items(
                    &conn,
                    "driver_earnings",
                    removed_earning.id.as_str(),
                );

                if removed_earning.supabase_id.is_some() {
                    let driver_sync_payload = serde_json::json!({
                        "id": removed_earning.id,
                        "supabase_id": removed_earning.supabase_id,
                        "order_id": order_id,
                        "deleted_at": now,
                    });
                    crate::sync_queue::enqueue_payload_item(
                        &conn,
                        "driver_earnings",
                        &removed_earning.id,
                        "DELETE",
                        &driver_sync_payload,
                        Some(1),
                        Some("financial"),
                        Some("manual"),
                        Some(1),
                    )?;
                }
            }

            emitted_status = Some(if order_ownership::is_final_order_status(&current_status) {
                current_status
            } else if current_status.eq_ignore_ascii_case("out_for_delivery") {
                "ready".to_string()
            } else {
                current_status
            });
        } else {
            conn.execute(
                "UPDATE orders SET order_type = ?1, sync_status = 'pending', updated_at = ?2 WHERE id = ?3",
                rusqlite::params![order_type, now, order_id],
            )
            .map_err(|e| format!("update order type: {e}"))?;
        }
        let payload = serde_json::json!({
            "orderId": order_id,
            "orderType": order_type,
            "status": emitted_status,
            "driverId": serde_json::Value::Null,
            "driverName": serde_json::Value::Null
        });
        enqueue_order_sync_payload(&conn, &order_id, &payload)?;
        drop(conn);
        if let Some(ref status) = emitted_status {
            let _ = app.emit(
                "order_status_updated",
                serde_json::json!({
                    "orderId": order_id_raw,
                    "status": status,
                }),
            );
        }
        let _ = app.emit("order_realtime_update", payload);
        Ok(serde_json::json!({
            "success": true,
            "orderId": order_id_raw,
            "data": {
                "orderId": order_id_raw,
                "orderType": order_type,
                "status": emitted_status,
                "driverId": serde_json::Value::Null,
                "driverName": serde_json::Value::Null
            }
        }))
    })
    .await
}

fn resolve_delivery_tip_recipients_for_assignment(
    conn: &rusqlite::Connection,
    order_id: &str,
    driver_id: &str,
    driver_shift_id: &str,
    now: &str,
) -> Result<usize, String> {
    let payment_ids = {
        let mut statement = conn
            .prepare(&format!(
                // A payment set aside for review keeps its tip exactly as
                // recorded: it is not money, and it is never re-sent.
                "SELECT id
                 FROM order_payments
                 WHERE order_id = ?1
                   AND tip_recipient_role = 'driver'
                   AND NOT {}
                   AND COALESCE(
                         tip_amount_cents,
                         CAST(ROUND(tip_amount * 100) AS INTEGER),
                         0
                       ) > 0",
                crate::payment_review::set_aside_payment_sql("order_payments")
            ))
            .map_err(|e| format!("prepare pending delivery tip lookup: {e}"))?;
        let rows = statement
            .query_map(rusqlite::params![order_id], |row| row.get::<_, String>(0))
            .map_err(|e| format!("load pending delivery tip payments: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read pending delivery tip payment: {e}"))?
    };

    if payment_ids.is_empty() {
        return Ok(0);
    }

    conn.execute(
        &format!(
            "UPDATE order_payments
         SET tip_recipient_staff_id = ?1,
             tip_recipient_staff_shift_id = ?2,
             sync_status = 'pending',
             sync_state = CASE
                 WHEN EXISTS (
                     SELECT 1
                     FROM orders
                     WHERE orders.id = order_payments.order_id
                       AND COALESCE(orders.supabase_id, '') != ''
                 ) THEN 'pending'
                 ELSE 'waiting_parent'
             END,
             updated_at = ?3
         WHERE order_id = ?4
           AND tip_recipient_role = 'driver'
           AND NOT {}
           AND COALESCE(
                 tip_amount_cents,
                 CAST(ROUND(tip_amount * 100) AS INTEGER),
                 0
               ) > 0",
            crate::payment_review::set_aside_payment_sql("order_payments")
        ),
        rusqlite::params![driver_id, driver_shift_id, now, order_id],
    )
    .map_err(|e| format!("assign delivery tip to driver payment: {e}"))?;

    for payment_id in &payment_ids {
        payments::refresh_payment_sync_queue_entry(conn, payment_id)?;
    }

    Ok(payment_ids.len())
}

#[tauri::command]
pub async fn order_save_for_retry(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("order_save_for_retry", move || {
        let db = app.state::<db::DbState>();
        let payload = arg0.ok_or("Missing order payload")?;
        ensure_renderer_order_payload_is_not_repair_settlement(&payload)?;
        {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let order_data = payload.get("orderData").unwrap_or(&payload);
            ensure_renderer_payload_does_not_target_existing_repair_settlement(&conn, order_data)?;
        }
        let mut resp = sync::create_order(&db, &payload, &app)?;
        let order_id = resp
            .get("orderId")
            .and_then(|value| value.as_str())
            .map(|value| value.to_string())
            .or_else(|| {
                resp.get("order")
                    .and_then(|value| value.get("id"))
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string())
            })
            .ok_or("Retry save did not return an orderId")?;

        let queue_length = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            crate::sync_queue::renderer_get_length(&conn)?
        };
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("queueLength".to_string(), serde_json::json!(queue_length));
        }
        let _ = app.emit(
            "order_sync_conflict",
            serde_json::json!({ "queueLength": queue_length }),
        );
        Ok(serde_json::json!({
            "success": true,
            "orderId": order_id,
            "queueLength": queue_length,
            "data": {
                "orderId": order_id
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn order_get_retry_queue(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    run_blocking_command("order_get_retry_queue", move || {
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let queue = crate::sync_queue::renderer_list_actionable_items(
            &conn,
            &crate::sync_queue::QueueListQuery {
                limit: Some(200),
                module_type: Some("orders".to_string()),
            },
        )?
        .into_iter()
        .filter(|item| item.table_name == "orders" && item.operation == "INSERT")
        .filter(|item| {
            ensure_renderer_order_is_not_repair_settlement(&conn, &item.record_id).is_ok()
        })
        .filter_map(|item| serde_json::from_str::<Value>(&item.data).ok())
        .collect::<Vec<_>>();
        Ok(serde_json::json!(queue))
    })
    .await
}

#[tauri::command]
pub async fn order_process_retry_queue(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    cancellation: tauri::State<'_, tokio_util::sync::CancellationToken>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_renderer_retry_processing_contains_no_repair_settlement_rows(&conn)?;
    }

    let result = sync::process_renderer_parity_queue_guarded(
        &db,
        sync_state.inner().as_ref(),
        &app,
        cancellation.inner(),
        "order_process_retry_queue",
    )
    .await?;
    let queue_status = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::sync_queue::renderer_get_status(&conn)?
    };
    let _ = app.emit(
        "sync_retry_scheduled",
        serde_json::json!({
            "processed": result.processed,
            "remaining": queue_status.total
        }),
    );
    Ok(serde_json::json!({
        "success": true,
        "processed": result.processed,
        "remaining": queue_status.total
    }))
}

#[tauri::command]
pub async fn orders_force_sync_retry(
    arg0: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("orders_force_sync_retry", move || {
        let db = app.state::<db::DbState>();
        let order_id_raw = arg0.ok_or("Missing orderId")?;
        let order_id = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            resolve_renderer_order_id(&conn, &order_id_raw)?
        };
        let retry_result = force_order_sync_retry_inner(&db, &order_id)?;
        Ok(serde_json::json!({
            "success": true,
            "orderId": order_id_raw,
            "updated": retry_result.updated
        }))
    })
    .await
}

#[tauri::command]
pub async fn orders_get_retry_info(
    arg0: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("orders_get_retry_info", move || {
        let db = app.state::<db::DbState>();
        let order_id_raw = arg0.ok_or("Missing orderId")?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_renderer_order_is_not_repair_settlement(&conn, &order_id_raw)?;
        let order_id = resolve_order_id(&conn, &order_id_raw).unwrap_or(order_id_raw.clone());
        let mut stmt = conn
            .prepare(
                "SELECT id, status, attempts, error_message, created_at, last_attempt, next_retry_at
             FROM parity_sync_queue
             WHERE table_name = 'orders'
               AND record_id = ?1
               AND operation = 'UPDATE'
               AND COALESCE(module_type, '') <> 'repairs'
               AND table_name NOT IN ('repairs', 'repair_attachments')
             ORDER BY created_at DESC
             LIMIT 5",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![order_id], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "status": row.get::<_, String>(1)?,
                    "retryCount": row.get::<_, i64>(2)?,
                    "maxRetries": crate::sync_queue::MAX_RETRY_ATTEMPTS,
                    "lastError": row.get::<_, Option<String>>(3)?,
                    "createdAt": row.get::<_, String>(4)?,
                    "updatedAt": row.get::<_, Option<String>>(5)?.unwrap_or_else(|| row.get::<_, String>(4).unwrap_or_default()),
                    "nextRetryAt": row.get::<_, Option<String>>(6)?,
                }))
            })
            .map_err(|e| e.to_string())?;
        let entries: Vec<serde_json::Value> = rows.filter_map(|r| r.ok()).collect();
        Ok(serde_json::json!({
            "success": true,
            "orderId": order_id_raw,
            "entries": entries,
            "hasRetries": !entries.is_empty()
        }))
    })
    .await
}

#[cfg(test)]
mod dto_tests {
    use super::*;

    #[test]
    fn renderer_order_boundaries_reject_local_repair_settlement_without_mutation() {
        let conn = rusqlite::Connection::open_in_memory().expect("open settlement boundary db");
        db::run_migrations_for_test(&conn);
        db::set_setting(&conn, "terminal", "organization_id", "org-settlement-test")
            .expect("set organization");
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, sync_status,
                 order_context, created_at, updated_at
             ) VALUES (
                 'repair-settlement-local', '[]', 25.0, 2500, 'pending', 'pending',
                 '  RePaIr_SeTtLeMeNt  ', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed repair settlement order");
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'generic-settlement-retry', 'orders', 'repair-settlement-local', 'UPDATE',
                 '{\"status\":\"pending\"}', 'org-settlement-test', datetime('now'),
                 4, 1000, 1, 'orders', 'server-wins', 1, 'failed', 'retry me'
             )",
            [],
        )
        .expect("seed generic settlement retry row");
        let before: (String, i64, String, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, data, error_message
                 FROM parity_sync_queue WHERE id = 'generic-settlement-retry'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read retry row before");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        assert_eq!(
            force_order_sync_retry_inner(&db, "repair-settlement-local").unwrap_err(),
            REPAIR_SETTLEMENT_ROUTE_REQUIRED
        );
        let conn = db.conn.lock().expect("lock settlement db");
        assert_eq!(
            resolve_renderer_deletable_order_id(&conn, "repair-settlement-local").unwrap_err(),
            REPAIR_SETTLEMENT_ROUTE_REQUIRED
        );
        assert_eq!(
            enqueue_order_sync_payload(
                &conn,
                "repair-settlement-local",
                &serde_json::json!({"status": "pending"}),
            )
            .unwrap_err(),
            REPAIR_SETTLEMENT_ROUTE_REQUIRED
        );
        let after: (String, i64, String, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, data, error_message
                 FROM parity_sync_queue WHERE id = 'generic-settlement-retry'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read retry row after");
        assert_eq!(after, before);
        let order_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'repair-settlement-local'",
                [],
                |row| row.get(0),
            )
            .expect("count settlement order");
        assert_eq!(order_count, 1);
    }

    #[test]
    fn renderer_order_payload_boundary_rejects_both_context_spellings() {
        for payload in [
            serde_json::json!({"order_context": "repair_settlement"}),
            serde_json::json!({"orderContext": "  RePaIr_SeTtLeMeNt  "}),
            serde_json::json!({
                "orderData": {"order_context": " REPAIR_SETTLEMENT "}
            }),
        ] {
            assert_eq!(
                ensure_renderer_order_payload_is_not_repair_settlement(&payload).unwrap_err(),
                REPAIR_SETTLEMENT_ROUTE_REQUIRED
            );
        }
        ensure_renderer_order_payload_is_not_repair_settlement(&serde_json::json!({
            "order_context": "ordinary"
        }))
        .expect("ordinary order payload remains allowed");
    }

    #[test]
    fn renderer_create_identity_and_retry_processing_fail_closed_for_repair_settlements() {
        let conn = rusqlite::Connection::open_in_memory().expect("open renderer boundary db");
        db::run_migrations_for_test(&conn);
        db::set_setting(
            &conn,
            "terminal",
            "organization_id",
            "org-renderer-boundary",
        )
        .expect("set organization");
        conn.execute(
            "INSERT INTO orders (
                 id, client_request_id, order_number, items, total_amount, total_amount_cents,
                 status, sync_status, order_context, created_at, updated_at
             ) VALUES (
                 'repair-identity-target', 'repair-client-request', 'R-ATH-26-000001',
                 '[]', 40.0, 4000, 'ready', 'synced', ' repair_SETTLEMENT ',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status
             ) VALUES (
                 'generic-row-targeting-settlement', 'orders', 'repair-identity-target', 'INSERT',
                 '{\"clientRequestId\":\"repair-client-request\"}', 'org-renderer-boundary',
                 datetime('now'), 3, 1000, 1, 'orders', 'server-wins', 1, 'failed'
             )",
            [],
        )
        .unwrap();

        for payload in [
            serde_json::json!({"id": "repair-identity-target"}),
            serde_json::json!({"clientRequestId": "repair-client-request"}),
            serde_json::json!({"orderNumber": "R-ATH-26-000001"}),
        ] {
            assert_eq!(
                ensure_renderer_payload_does_not_target_existing_repair_settlement(&conn, &payload)
                    .unwrap_err(),
                REPAIR_SETTLEMENT_ROUTE_REQUIRED
            );
        }
        assert_eq!(
            ensure_renderer_retry_processing_contains_no_repair_settlement_rows(&conn).unwrap_err(),
            REPAIR_SETTLEMENT_ROUTE_REQUIRED
        );

        let queue_state: (String, i64, String) = conn
            .query_row(
                "SELECT status, attempts, data
                 FROM parity_sync_queue
                 WHERE id = 'generic-row-targeting-settlement'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(queue_state.0, "failed");
        assert_eq!(queue_state.1, 3);
        assert!(queue_state.2.contains("repair-client-request"));

        conn.execute(
            "UPDATE orders SET order_context = NULL WHERE id = 'repair-identity-target'",
            [],
        )
        .unwrap();
        ensure_renderer_payload_does_not_target_existing_repair_settlement(
            &conn,
            &serde_json::json!({"clientRequestId": "repair-client-request"}),
        )
        .expect("ordinary order identity stays usable");
        ensure_renderer_retry_processing_contains_no_repair_settlement_rows(&conn)
            .expect("ordinary retry row stays processable");
    }

    #[test]
    fn renderer_mutation_and_fiscal_commands_keep_guard_before_side_effects() {
        let source = include_str!("orders.rs");
        let cases = [
            // Fix review 30/09/2026: the command writes through its local
            // half (pinned below to delegate to it).
            (
                "apply_order_status_locally",
                "resolve_order_id_with_remote",
                "reverse_order_drawer_attribution",
            ),
            (
                "order_update_customer_info",
                "resolve_renderer_order_id",
                "update_customer_headers_in_connection",
            ),
            (
                "update_customer_headers_in_connection",
                "resolve_renderer_order_id",
                "apply_edit_settlement_order_updates",
            ),
            (
                "order_convert_pickup_to_delivery",
                "convert_pickup_order_to_delivery_inner",
                "order_realtime_update",
            ),
            (
                "order_update_items",
                "resolve_renderer_order_id",
                "UPDATE orders",
            ),
            (
                "orders_preview_edit_settlement",
                "resolve_renderer_order_id",
                "list_completed_payments_for_edit",
            ),
            (
                "orders_apply_edit_settlement",
                "resolve_renderer_order_id",
                "BEGIN IMMEDIATE",
            ),
            (
                "order_update_financials",
                "resolve_renderer_order_id",
                "BEGIN IMMEDIATE",
            ),
            (
                "order_delete",
                "resolve_renderer_deletable_order_id",
                "DELETE FROM orders",
            ),
            // Item D6 and shared rule R7 (round 3): no order with payment
            // records, or inside a closed Z, is ever deleted.
            (
                "order_delete",
                "server_deletion_keeps_order",
                "DELETE FROM orders",
            ),
            (
                "order_approve",
                "resolve_order_id_with_remote",
                "UPDATE orders",
            ),
            (
                "decline_order_locally_with_box_confirmation",
                "resolve_order_id_with_remote",
                "reverse_order_drawer_attribution",
            ),
            (
                "assign_driver_locally",
                "resolve_renderer_order_id",
                "assign_order_to_driver_shift",
            ),
            (
                "reset_order_to_active_locally",
                "resolve_renderer_order_id",
                "remove_driver_earning_for_order",
            ),
            (
                "notify_platform_ready_locally",
                "resolve_order_id_with_remote",
                "UPDATE orders",
            ),
            (
                "order_update_type",
                "resolve_renderer_order_id",
                "assign_order_to_cashier_pickup",
            ),
            (
                "order_create",
                "ensure_renderer_payload_does_not_target_existing_repair_settlement",
                "sync::create_order",
            ),
            (
                "order_create_with_initial_payment",
                "ensure_renderer_payload_does_not_target_existing_repair_settlement",
                "fiscal_checkout_for_order_payload",
            ),
            (
                "order_save_for_retry",
                "ensure_renderer_payload_does_not_target_existing_repair_settlement",
                "sync::create_order",
            ),
        ];

        for (command, guard, side_effect) in cases {
            let start = source
                .find(&format!("pub async fn {command}"))
                .or_else(|| source.find(&format!("pub(crate) fn {command}(")))
                .or_else(|| source.find(&format!("\nfn {command}(")))
                .unwrap_or_else(|| panic!("missing command source for {command}"));
            let remainder = &source[start..];
            let end = remainder
                .find("\n#[tauri::command]")
                .unwrap_or(remainder.len());
            let body = &remainder[..end];
            let guard_index = body
                .find(guard)
                .unwrap_or_else(|| panic!("missing repair guard {guard} in {command}"));
            let side_effect_index = body
                .find(side_effect)
                .unwrap_or_else(|| panic!("missing side-effect marker {side_effect} in {command}"));
            assert!(
                guard_index < side_effect_index,
                "repair guard must precede {side_effect} in {command}"
            );
        }

        for (command, local_half) in [
            ("order_update_status", "apply_order_status_locally("),
            ("order_decline", "decline_order_locally("),
            (
                "order_notify_platform_ready",
                "notify_platform_ready_locally(",
            ),
            (
                "order_assign_driver",
                "assign_driver_locally_with_platform_cash(",
            ),
            ("order_reset_to_active", "reset_order_to_active_locally("),
        ] {
            let start = source
                .find(&format!("pub async fn {command}("))
                .unwrap_or_else(|| panic!("missing command source for {command}"));
            let remainder = &source[start..];
            let end = remainder
                .find("\n#[tauri::command]")
                .unwrap_or(remainder.len());
            assert!(
                remainder[..end].contains(local_half),
                "{command} must write through {local_half}"
            );
        }
    }

    /// Item D6 (founder rule 30/09 and 01/10/2026): an order with ANY payment
    /// row (completed, voided, refunded, set aside) is never deleted; the
    /// cascade took its records with it.
    #[test]
    fn an_order_with_any_payment_record_is_never_deleted() {
        let conn = rusqlite::Connection::open_in_memory().expect("open delete test database");
        db::run_migrations_for_test(&conn);
        for id in ["order-with-voided-payment", "order-without-payment"] {
            conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status,
                     payment_status, sync_status, created_at, updated_at)
                 VALUES (?1, '[]', 6.0, 600, 'pending', 'pending', 'synced',
                         datetime('now'), datetime('now'))",
                rusqlite::params![id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                 sync_status, created_at, updated_at)
             VALUES ('pay-voided', 'order-with-voided-payment', 'cash', 6.0, 600, 'voided',
                     'synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

        let refused = ensure_order_has_no_payment_records(&conn, "order-with-voided-payment")
            .expect_err("a voided payment is a record");
        assert!(refused.starts_with(ORDER_HAS_PAYMENT_RECORDS), "{refused}");
        ensure_order_has_no_payment_records(&conn, "order-without-payment")
            .expect("nothing to orphan");
    }

    #[test]
    fn force_order_retry_ignores_repair_shaped_order_rows() {
        let conn = rusqlite::Connection::open_in_memory().expect("open retry test database");
        db::run_migrations_for_test(&conn);
        db::set_setting(&conn, "terminal", "organization_id", "org-orders-test")
            .expect("set organization");
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, sync_status,
                 created_at, updated_at
             ) VALUES (
                 'order-generic-retry', '[]', 5.0, 500, 'pending', 'pending',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed local order");
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'repair-order-retry-op', 'orders', 'order-generic-retry', 'UPDATE',
                 '{\"ciphertext\":\"repair-private-ciphertext\"}', 'repair-private-org',
                 datetime('now'), 6, 1000, 1, 'repairs', 'manual', 4,
                 'failed', 'Invalid status transition: repair-private-error'
             )",
            [],
        )
        .expect("seed repair-shaped order row");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let result =
            force_order_sync_retry_inner(&db, "order-generic-retry").expect("retry generic order");
        assert_eq!(result.updated, 0);
        assert!(result.inserted_fallback);
        assert!(!result.blocked_by_invalid_transition);

        let conn = db.conn.lock().unwrap();
        let repair_state: (String, i64, Option<String>, String) = conn
            .query_row(
                "SELECT status, attempts, error_message, data
                 FROM parity_sync_queue WHERE id = 'repair-order-retry-op'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(repair_state.0, "failed");
        assert_eq!(repair_state.1, 6);
        assert_eq!(
            repair_state.2.as_deref(),
            Some("REPAIR_RESERVED_OWNER_QUARANTINED")
        );
        assert!(repair_state.3.contains("repair-private-ciphertext"));
        let generic_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE record_id = 'order-generic-retry'
                   AND module_type = 'orders'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(generic_rows, 1);
    }

    #[test]
    fn renderer_order_delete_cleanup_preserves_repair_shaped_rows() {
        let conn = rusqlite::Connection::open_in_memory().expect("open delete test database");
        db::run_migrations_for_test(&conn);
        for (id, module_type, record_id) in [
            ("generic-order-delete", "orders", "order-delete-target"),
            ("generic-other-delete", "orders", "other-order"),
            ("repair-order-delete", "repairs", "order-delete-target"),
        ] {
            conn.execute(
                "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status, error_message
                 ) VALUES (
                     ?1, 'orders', ?2, 'DELETE', '{}', 'org-delete', datetime('now'),
                     2, 1000, 1, ?3, 'manual', 1, 'conflict', 'keep-error'
                 )",
                rusqlite::params![id, record_id, module_type],
            )
            .unwrap();
        }

        assert_eq!(
            delete_renderer_order_delete_queue_rows(&conn, "order-delete-target").unwrap(),
            2
        );
        let remaining: Vec<String> = conn
            .prepare("SELECT id FROM parity_sync_queue ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(remaining, vec!["repair-order-delete".to_string()]);
    }

    #[test]
    fn reset_order_row_uses_the_deployed_schema_without_completed_at() {
        let conn = rusqlite::Connection::open_in_memory().expect("open reset test database");
        conn.execute_batch(
            "CREATE TABLE orders (
                id TEXT PRIMARY KEY,
                status TEXT,
                order_type TEXT,
                driver_id TEXT,
                driver_name TEXT,
                cancellation_reason TEXT,
                sync_status TEXT,
                updated_at TEXT
            );
            INSERT INTO orders (
                id, status, order_type, driver_id, driver_name,
                cancellation_reason, sync_status, updated_at
            ) VALUES (
                'order-1', 'delivered', 'delivery', 'driver-1', 'Driver',
                'old reason', 'synced', 'old'
            );",
        )
        .expect("create deployed orders schema");

        let updated = reset_order_row_to_active(
            &conn,
            "order-1",
            "delivery",
            "pending",
            "2026-07-30T20:00:00Z",
        )
        .expect("reset should not require a completed_at column");
        assert_eq!(updated, 1);

        let row: (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT status, order_type, driver_id, driver_name, cancellation_reason,
                        sync_status, updated_at
                 FROM orders WHERE id = 'order-1'",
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
            .expect("read reset order");

        assert_eq!(row.0, "pending");
        assert_eq!(row.1, "delivery");
        assert_eq!(row.2, None);
        assert_eq!(row.3, None);
        assert_eq!(row.4, None);
        assert_eq!(row.5, "pending");
        assert_eq!(row.6, "2026-07-30T20:00:00Z");
    }

    fn platform_fleet_test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().expect("open platform fleet test db");
        conn.execute_batch("CREATE TABLE orders (id TEXT PRIMARY KEY, ghost_metadata TEXT);")
            .expect("create orders table");
        conn
    }

    #[test]
    fn platform_fleet_orders_are_detected_from_ghost_metadata() {
        let conn = platform_fleet_test_conn();
        conn.execute(
            "INSERT INTO orders (id, ghost_metadata) VALUES
                ('efood-rider', '{\"food_delivery\":{\"platform\":\"efood\",\"delivery_provider\":\"platform_delivery\"}}'),
                ('efood-own-driver', '{\"food_delivery\":{\"platform\":\"efood\",\"delivery_provider\":\"vendor_delivery\"}}'),
                ('walk-in', NULL),
                ('corrupt', 'not json')",
            [],
        )
        .expect("seed orders");

        // Only the platform-fleet order auto-completes on Ready; store-driven
        // and regular orders must keep the normal ready → delivery flow.
        assert!(order_is_platform_fleet(&conn, "efood-rider"));
        assert!(!order_is_platform_fleet(&conn, "efood-own-driver"));
        assert!(!order_is_platform_fleet(&conn, "walk-in"));
        assert!(!order_is_platform_fleet(&conn, "corrupt"));
        assert!(!order_is_platform_fleet(&conn, "missing-order"));
    }

    #[test]
    fn ready_to_delivered_is_a_legal_local_transition() {
        // The auto-complete path rides ready → delivered; if the transition
        // table ever forbids it, the platform-fleet flow silently breaks.
        assert!(crate::core_helpers::can_transition_locally(
            "ready",
            "delivered"
        ));
    }

    #[test]
    fn parse_status_payload_supports_legacy_shape() {
        let parsed = parse_order_update_status_payload(
            Some(serde_json::json!("order-1")),
            Some("approved".to_string()),
        )
        .expect("legacy status payload should parse");
        assert_eq!(parsed.order_id, "order-1");
        assert_eq!(parsed.status, "approved");
        assert_eq!(parsed.estimated_time, None);
    }

    #[test]
    fn parse_status_payload_supports_object_with_fallback_status_arg() {
        let parsed = parse_order_update_status_payload(
            Some(serde_json::json!({
                "orderId": "order-2",
                "estimatedTime": 18
            })),
            Some("confirmed".to_string()),
        )
        .expect("object status payload should parse");
        assert_eq!(parsed.order_id, "order-2");
        assert_eq!(parsed.status, "confirmed");
        assert_eq!(parsed.estimated_time, Some(18));
    }

    #[test]
    fn parse_status_payload_supports_cancellation_reason_aliases() {
        let parsed = parse_order_update_status_payload(
            Some(serde_json::json!({
                "orderId": "order-2",
                "status": "cancelled",
                "cancellationReason": "Customer request"
            })),
            None,
        )
        .expect("camelCase cancellation reason payload should parse");
        assert_eq!(
            parsed.cancellation_reason.as_deref(),
            Some("Customer request")
        );

        let parsed = parse_order_update_status_payload(
            Some(serde_json::json!({
                "order_id": "order-3",
                "status": "cancelled",
                "cancellation_reason": "Out of stock"
            })),
            None,
        )
        .expect("snake_case cancellation reason payload should parse");
        assert_eq!(parsed.cancellation_reason.as_deref(), Some("Out of stock"));
    }

    #[test]
    fn status_patch_payload_forwards_remote_id_and_eta() {
        let body =
            build_order_status_patch_body("remote-order-1", "confirmed", Some(20), None, None);

        assert_eq!(
            body.get("id").and_then(Value::as_str),
            Some("remote-order-1")
        );
        assert_eq!(
            body.get("status").and_then(Value::as_str),
            Some("confirmed")
        );
        assert_eq!(body.get("estimated_time").and_then(Value::as_i64), Some(20));
        assert_eq!(body.get("estimatedTime").and_then(Value::as_i64), Some(20));
    }

    #[test]
    fn room_charge_acceptance_requires_exact_paid_server_acknowledgement() {
        let confirmed = serde_json::json!({"success": true, "data": {
            "id": "remote-room-order", "status": "confirmed",
            "payment_method": "room_charge", "payment_status": "paid"
        }});
        assert!(room_charge_approval_acknowledged(
            &confirmed,
            "remote-room-order"
        ));
        assert!(!room_charge_approval_acknowledged(
            &confirmed,
            "another-order"
        ));
        for (field, value) in [
            ("status", "pending"),
            ("status", "cancelled"),
            ("payment_status", "pending"),
            ("payment_method", "cash"),
        ] {
            let mut refused = confirmed.clone();
            refused["data"][field] = Value::String(value.into());
            assert!(!room_charge_approval_acknowledged(
                &refused,
                "remote-room-order"
            ));
        }
        assert!(!room_charge_approval_acknowledged(
            &serde_json::json!({"success": true}),
            "remote-room-order"
        ));
    }

    // Founder decision, 01/10/2026: a preparation time the platform does not
    // take is shortened and the cashier is told. The server says so in the
    // accept's PATCH answer (`platform_ack`); the renderer gets it as-is.
    #[test]
    fn accept_answer_with_platform_ack_becomes_the_renderer_event() {
        let answer = serde_json::json!({
            "success": true,
            "data": { "id": "remote-order-1", "status": "confirmed" },
            "platform_ack": {
                "platform": "efood",
                "action": "approved",
                "success": true,
                "preparation_time": {
                    "requested_minutes": 30,
                    "sent_minutes": 27,
                    "max_minutes": 27,
                    "shortened": true
                }
            }
        });

        let payload = platform_ack_event_payload("order-1", &answer)
            .expect("an answer with platform_ack is passed on");

        assert_eq!(
            payload.get("orderId").and_then(Value::as_str),
            Some("order-1")
        );
        assert_eq!(
            payload
                .pointer("/platformAck/platform")
                .and_then(Value::as_str),
            Some("efood")
        );
        assert_eq!(
            payload
                .pointer("/platformAck/preparation_time/sent_minutes")
                .and_then(Value::as_i64),
            Some(27)
        );
        assert_eq!(
            payload
                .pointer("/platformAck/preparation_time/requested_minutes")
                .and_then(Value::as_i64),
            Some(30)
        );
    }

    #[test]
    fn accept_answer_without_platform_ack_raises_no_event() {
        let released_server = serde_json::json!({
            "success": true,
            "data": { "id": "remote-order-1", "status": "confirmed" }
        });
        assert!(platform_ack_event_payload("order-1", &released_server).is_none());

        let not_an_object = serde_json::json!({ "success": true, "platform_ack": "efood" });
        assert!(platform_ack_event_payload("order-1", &not_an_object).is_none());
    }

    #[test]
    fn status_patch_payload_forwards_cancellation_reason() {
        let body = build_order_status_patch_body(
            "remote-order-2",
            "cancelled",
            None,
            Some("  Sold out  "),
            Some("2026-06-09T10:30:00Z"),
        );

        assert_eq!(
            body.get("id").and_then(Value::as_str),
            Some("remote-order-2")
        );
        assert_eq!(
            body.get("status").and_then(Value::as_str),
            Some("cancelled")
        );
        assert_eq!(
            body.get("cancellation_reason").and_then(Value::as_str),
            Some("Sold out")
        );
        assert_eq!(
            body.get("cancellationReason").and_then(Value::as_str),
            Some("Sold out")
        );
        assert_eq!(
            body.get("cancelled_at").and_then(Value::as_str),
            Some("2026-06-09T10:30:00Z")
        );
        assert_eq!(
            body.get("cancelledAt").and_then(Value::as_str),
            Some("2026-06-09T10:30:00Z")
        );
    }

    fn setup_remote_identity_test_orders() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE orders (
                id TEXT PRIMARY KEY,
                supabase_id TEXT,
                client_request_id TEXT,
                order_number TEXT,
                display_order_number TEXT,
                sync_status TEXT,
                terminal_id TEXT,
                owner_terminal_id TEXT,
                source_terminal_id TEXT,
                branch_id TEXT,
                integration_environment TEXT NOT NULL DEFAULT 'production',
                is_test INTEGER NOT NULL DEFAULT 0,
                last_synced_at TEXT
            );",
        )
        .expect("create orders table");
        conn
    }

    #[test]
    fn remote_save_identity_matches_existing_local_client_request_id() {
        let conn = setup_remote_identity_test_orders();
        conn.execute(
            "INSERT INTO orders (
                id, client_request_id, order_number, display_order_number, sync_status
             ) VALUES (
                'local-order-29', 'client-order-29', 'ORD-07072026-00029', '00029', 'pending'
             )",
            [],
        )
        .expect("insert local order");

        let remote_order = serde_json::json!({
            "id": "remote-order-29",
            "client_order_id": "client-order-29",
            "order_number": "ORD-20260707-22:18",
            "terminal_id": "terminal-d80762ac",
            "owner_terminal_id": "d9243042-1745-424e-b37b-0ecb88717a75",
            "source_terminal_id": "terminal-d80762ac",
            "branch_id": "d28cef2e-bbf2-496a-b922-45b497525715"
        });

        let local_id =
            resolve_existing_local_order_for_remote(&conn, "remote-order-29", &remote_order)
                .expect("resolve remote order")
                .expect("local order match");
        assert_eq!(local_id, "local-order-29");

        attach_remote_order_identity_to_local(
            &conn,
            &local_id,
            "remote-order-29",
            &remote_order,
            "2026-07-07T19:19:00Z",
        )
        .expect("attach remote identity");

        let row: (String, String, String, String, String, String, String, i64) = conn
            .query_row(
                "SELECT
                    COALESCE(supabase_id, ''),
                    COALESCE(client_request_id, ''),
                    COALESCE(order_number, ''),
                    COALESCE(display_order_number, ''),
                    COALESCE(owner_terminal_id, ''),
                    COALESCE(source_terminal_id, ''),
                    COALESCE(sync_status, ''),
                    (SELECT COUNT(*) FROM orders)
                 FROM orders
                 WHERE id = 'local-order-29'",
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
            .expect("load attached order");

        assert_eq!(row.0, "remote-order-29");
        assert_eq!(row.1, "client-order-29");
        assert_eq!(row.2, "ORD-07072026-00029");
        assert_eq!(row.3, "00029");
        assert_eq!(row.4, "d9243042-1745-424e-b37b-0ecb88717a75");
        assert_eq!(row.5, "terminal-d80762ac");
        assert_eq!(row.6, "pending");
        assert_eq!(row.7, 1);
    }

    #[test]
    fn remote_save_identity_matches_existing_local_order_number() {
        let conn = setup_remote_identity_test_orders();
        conn.execute(
            "INSERT INTO orders (
                id, order_number, display_order_number, sync_status
             ) VALUES (
                'local-order-30', 'ORD-07072026-00030', '00030', 'synced'
             )",
            [],
        )
        .expect("insert local order");

        let remote_order = serde_json::json!({
            "id": "remote-order-30",
            "order_number": "ORD-07072026-00030"
        });

        let local_id =
            resolve_existing_local_order_for_remote(&conn, "remote-order-30", &remote_order)
                .expect("resolve remote order")
                .expect("local order match");
        assert_eq!(local_id, "local-order-30");

        attach_remote_order_identity_to_local(
            &conn,
            &local_id,
            "remote-order-30",
            &remote_order,
            "2026-07-07T19:20:00Z",
        )
        .expect("attach remote identity");

        let row: (String, String, String, String) = conn
            .query_row(
                "SELECT
                    COALESCE(supabase_id, ''),
                    COALESCE(order_number, ''),
                    COALESCE(display_order_number, ''),
                    COALESCE(sync_status, '')
                 FROM orders
                 WHERE id = 'local-order-30'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("load attached order");

        assert_eq!(row.0, "remote-order-30");
        assert_eq!(row.1, "ORD-07072026-00030");
        assert_eq!(row.2, "00030");
        assert_eq!(row.3, "synced");
    }

    #[test]
    fn parse_items_payload_supports_legacy_tuple_shape() {
        let parsed = parse_order_update_items_payload(
            Some(serde_json::json!("order-3")),
            Some(serde_json::json!([
                { "name": "Item", "quantity": 2, "price": 3.5 }
            ])),
        )
        .expect("legacy items payload should parse");
        assert_eq!(parsed.order_id, "order-3");
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.order_notes, None);
    }

    #[test]
    fn parse_items_payload_rejects_non_array_items() {
        let err = parse_order_update_items_payload(
            Some(serde_json::json!({
                "orderId": "order-4",
                "items": "invalid"
            })),
            None,
        )
        .expect_err("non-array items should be rejected");
        assert!(err.contains("items must be an array"));
    }

    #[test]
    fn parse_delete_payload_supports_arg1_fallback() {
        let parsed =
            parse_order_delete_payload(Some(serde_json::json!({})), Some("order-5".into()))
                .expect("delete payload should parse");
        assert_eq!(parsed.order_id, "order-5");
    }

    #[test]
    fn parse_customer_info_payload_trims_and_normalizes_optional_fields() {
        let parsed = parse_order_update_customer_info_payload(Some(serde_json::json!({
            "orderId": " order-6 ",
            "customerName": "  Test Customer  ",
            "customerPhone": "  12345  ",
            "customerEmail": "   ",
            "deliveryAddress": "  Main St 42  ",
            "deliveryPostalCode": "  10558  ",
            "deliveryFloor": "  4  ",
            "deliveryNotes": "  Ring once  ",
            "nameOnRinger": "  Papadopoulos  ",
        })))
        .expect("customer info payload should parse");

        assert_eq!(parsed.order_id, "order-6");
        assert_eq!(parsed.customer_name, "Test Customer");
        assert_eq!(parsed.customer_phone, "12345");
        assert_eq!(parsed.customer_email, None);
        assert_eq!(parsed.delivery_address, "Main St 42");
        assert_eq!(parsed.delivery_postal_code.as_deref(), Some("10558"));
        assert_eq!(parsed.delivery_floor.as_deref(), Some("4"));
        assert_eq!(parsed.delivery_notes.as_deref(), Some("Ring once"));
        assert_eq!(parsed.name_on_ringer.as_deref(), Some("Papadopoulos"));
    }

    #[test]
    fn parse_pickup_to_delivery_payload_trims_and_normalizes_fields() {
        let parsed = parse_pickup_to_delivery_conversion_payload(Some(serde_json::json!({
            "orderId": " order-7 ",
            "customerId": " customer-1 ",
            "customerName": "  Test Customer  ",
            "customerPhone": "  12345  ",
            "customerEmail": "  test@example.com  ",
            "deliveryAddress": "  Main St 42  ",
            "deliveryCity": "  Athens  ",
            "deliveryPostalCode": "  10558  ",
            "deliveryFloor": "  3  ",
            "deliveryNotes": "  Ring once  ",
            "nameOnRinger": "  Doorbell  ",
            "deliveryFee": 4.5,
            "totalAmount": 19.5
        })))
        .expect("pickup to delivery payload should parse");

        assert_eq!(parsed.order_id, "order-7");
        assert_eq!(parsed.customer_id.as_deref(), Some("customer-1"));
        assert_eq!(parsed.customer_name, "Test Customer");
        assert_eq!(parsed.customer_phone, "12345");
        assert_eq!(parsed.customer_email.as_deref(), Some("test@example.com"));
        assert_eq!(parsed.delivery_address, "Main St 42");
        assert_eq!(parsed.delivery_city.as_deref(), Some("Athens"));
        assert_eq!(parsed.delivery_postal_code.as_deref(), Some("10558"));
        assert_eq!(parsed.delivery_floor.as_deref(), Some("3"));
        assert_eq!(parsed.delivery_notes.as_deref(), Some("Ring once"));
        assert_eq!(parsed.name_on_ringer.as_deref(), Some("Doorbell"));
        assert!((parsed.delivery_fee - 4.5).abs() < 0.001);
        assert!((parsed.total_amount - 19.5).abs() < 0.001);
    }
}

#[cfg(test)]
mod item_customization_merge_tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn conn_with_order_items(items: serde_json::Value) -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE orders (
                id TEXT PRIMARY KEY,
                items TEXT
            );",
        )
        .expect("create orders table");
        conn.execute(
            "INSERT INTO orders (id, items) VALUES (?1, ?2)",
            params!["order-1", items.to_string()],
        )
        .expect("insert order");
        conn
    }

    #[test]
    fn restores_existing_customizations_when_existing_line_omits_them() {
        let original_customizations = serde_json::json!([
            {
                "ingredient": { "id": "ing-honey", "name": "Honey" },
                "quantity": 2
            }
        ]);
        let conn = conn_with_order_items(serde_json::json!([
            {
                "id": "line-crepe",
                "menu_item_id": "item-crepe",
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 5.0,
                "total_price": 6.0,
                "customizations": original_customizations
            },
            {
                "id": "line-water",
                "menu_item_id": "item-water",
                "name": "Water",
                "quantity": 1,
                "unit_price": 1.0,
                "total_price": 1.0
            }
        ]));
        let incoming = vec![
            serde_json::json!({
                "id": "edit-line-crepe",
                "source_order_item_id": "line-crepe",
                "menu_item_id": "item-crepe",
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 5.0,
                "total_price": 6.0,
                "customizations": null
            }),
            serde_json::json!({
                "id": "new-coke",
                "menu_item_id": "item-coke",
                "name": "Coca-Cola",
                "quantity": 1,
                "unit_price": 1.5,
                "total_price": 1.5,
                "customizations": null
            }),
        ];

        let merged = merge_existing_order_item_customizations(&conn, "order-1", &incoming)
            .expect("merge should succeed");

        assert_eq!(
            merged[0].get("customizations"),
            Some(&original_customizations)
        );
        assert_eq!(
            merged[1].get("customizations"),
            Some(&serde_json::Value::Null)
        );
    }

    #[test]
    fn restores_existing_customizations_when_id_is_only_menu_item_id() {
        let original_customizations = serde_json::json!([
            {
                "ingredient": { "id": "ing-lemon", "name": "Lemon" },
                "quantity": 1
            }
        ]);
        let conn = conn_with_order_items(serde_json::json!([
            {
                "id": "line-tea",
                "menu_item_id": "item-tea",
                "name": "Tea",
                "quantity": 1,
                "unit_price": 3.0,
                "total_price": 3.5,
                "customizations": original_customizations
            }
        ]));
        let incoming = vec![serde_json::json!({
            "id": "item-tea",
            "menu_item_id": "item-tea",
            "name": "Tea",
            "quantity": 1,
            "unit_price": 3.0,
            "total_price": 3.5,
            "customizations": null
        })];

        let merged = merge_existing_order_item_customizations(&conn, "order-1", &incoming)
            .expect("merge should succeed");

        assert_eq!(
            merged[0].get("customizations"),
            Some(&original_customizations)
        );
    }

    #[test]
    fn keeps_explicit_empty_customizations_as_user_intent() {
        let conn = conn_with_order_items(serde_json::json!([
            {
                "id": "line-crepe",
                "menu_item_id": "item-crepe",
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 5.0,
                "total_price": 6.0,
                "customizations": {
                    "ing-honey": { "name": "Honey" }
                }
            }
        ]));
        let incoming = vec![serde_json::json!({
            "id": "edit-line-crepe",
            "source_order_item_id": "line-crepe",
            "menu_item_id": "item-crepe",
            "name": "Crepe",
            "quantity": 1,
            "unit_price": 5.0,
            "total_price": 5.0,
            "customizations": []
        })];

        let merged = merge_existing_order_item_customizations(&conn, "order-1", &incoming)
            .expect("merge should succeed");

        assert_eq!(
            merged[0].get("customizations"),
            Some(&serde_json::json!([]))
        );
    }
}

#[cfg(test)]
mod box_order_mutation_tests {
    use super::*;

    const REMOTE_ID: &str = "11111111-1111-4111-8111-111111111111";

    #[derive(Clone)]
    struct FeedbackDb(std::sync::Arc<crate::tests::harness::TestDb>);

    impl std::ops::Deref for FeedbackDb {
        type Target = db::DbState;

        fn deref(&self) -> &Self::Target {
            &self.0.state
        }
    }

    fn feedback_db() -> FeedbackDb {
        let db = FeedbackDb(std::sync::Arc::new(crate::tests::harness::TestDb::open()));
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("ALTER TABLE orders ADD COLUMN drawer_amount INTEGER;")
                .unwrap();
            conn.execute(
                "INSERT INTO orders (id, order_number, items, status, plugin, ghost_metadata,
                    drawer_amount, sync_status, supabase_id, order_type, total_amount,
                    total_amount_cents, payment_status, created_at, updated_at)
                 VALUES ('box-order', 'BOX-FIXTURE', '[]', 'pending', 'box', '', 795,
                    'synced', ?1, 'delivery', 7.95, 795, 'pending', ?2, ?2)",
                rusqlite::params![REMOTE_ID, "2026-10-01T12:00:00Z"],
            )
            .unwrap();
        }
        db
    }

    fn feedback_context(url: String) -> ImmediateOrderStatusSyncContext {
        ImmediateOrderStatusSyncContext {
            admin_url: url,
            api_key: "fixture-terminal-key".into(),
            terminal_id: "fixture-terminal".into(),
        }
    }

    fn confirmed_payload(status: &str) -> Value {
        serde_json::json!({ "success": true, "data": { "id": REMOTE_ID, "status": status,
            "box_decision": { "state": "confirmed", "provider_confirmed": true, "action": if status == "confirmed" { "accepted" } else { "rejected" }, "retryable": false } } })
    }

    fn feedback_response_server(
        http_status: u16,
        payload: Value,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            loop {
                let mut chunk = [0; 4096];
                let count = stream.read(&mut chunk).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                let text = String::from_utf8_lossy(&request);
                if let Some(split) = text.find("\r\n\r\n") {
                    let length = text[..split]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= split + 4 + length {
                        break;
                    }
                }
            }
            let payload = payload.to_string();
            let response = format!("HTTP/1.1 {http_status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (url, handle)
    }

    #[tokio::test]
    async fn box_http400_is_refused_before_status_drawer_or_queue_mutation() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        for status in ["confirmed", "cancelled"] {
            let db = feedback_db();
            let body = prepare_box_decision_request(
                &db.conn.lock().unwrap(),
                "box-order",
                status,
                Some(25),
                Some(&reasons[0]),
            )
            .unwrap()
            .unwrap();
            let before = snapshot(&db.conn.lock().unwrap());
            let (url, server) = feedback_response_server(
                400,
                serde_json::json!({ "success": false, "code": "BOX_DECISION_EXPIRED", "error": "expired" }),
            );
            let error =
                confirm_box_decision_with_context(&db, "box-order", &body, &feedback_context(url))
                    .await
                    .unwrap_err();
            assert!(error.contains("HTTP 400"));
            assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
            assert_eq!(
                db.conn
                    .lock()
                    .unwrap()
                    .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            let request = server.join().unwrap();
            assert!(request.starts_with("PATCH /api/pos/orders "));
            assert!(request
                .to_ascii_lowercase()
                .contains("x-pos-api-key: fixture-terminal-key"));
            assert!(request
                .to_ascii_lowercase()
                .contains("x-terminal-id: fixture-terminal"));
            let sent: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(sent["id"], REMOTE_ID);
            if status == "confirmed" {
                assert_eq!(sent["estimated_time"], 25);
            } else {
                assert_eq!(sent["cancellation_reason"], reasons[0]);
            }
        }
    }

    #[tokio::test]
    async fn box_untyped_http_failure_never_reads_as_a_box_refusal() {
        for (http_status, payload) in [
            (
                404,
                serde_json::json!({ "success": false, "error": "Order not found" }),
            ),
            (
                403,
                serde_json::json!({ "success": false, "error": "Access denied" }),
            ),
            (
                500,
                serde_json::json!({ "success": false, "error": "Internal server error" }),
            ),
        ] {
            let db = feedback_db();
            let body = prepare_box_decision_request(
                &db.conn.lock().unwrap(),
                "box-order",
                "confirmed",
                Some(25),
                None,
            )
            .unwrap()
            .unwrap();
            let before = snapshot(&db.conn.lock().unwrap());
            let (url, server) = feedback_response_server(http_status, payload);
            let error =
                confirm_box_decision_with_context(&db, "box-order", &body, &feedback_context(url))
                    .await
                    .unwrap_err();
            assert!(error.contains(&format!("HTTP {http_status}")), "{error}");
            // No BOX_DECISION_* code: staff are not told BOX closed the order.
            assert!(!error.contains("BOX_DECISION_"), "{error}");
            assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
            server.join().unwrap();
        }

        // The server's typed refusal still reaches the renderer verbatim.
        let db = feedback_db();
        let body = prepare_box_decision_request(
            &db.conn.lock().unwrap(),
            "box-order",
            "confirmed",
            Some(25),
            None,
        )
        .unwrap()
        .unwrap();
        let (url, server) = feedback_response_server(
            400,
            serde_json::json!({ "success": false, "code": "BOX_DECISION_MANUAL_CHECK", "error": "check with BOX" }),
        );
        let error =
            confirm_box_decision_with_context(&db, "box-order", &body, &feedback_context(url))
                .await
                .unwrap_err();
        assert!(
            error.contains("HTTP 400, BOX_DECISION_MANUAL_CHECK"),
            "{error}"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn box_http202_unknown_or_missing_confirmation_keeps_pending_without_queue() {
        for (status, payload) in [
            (
                202,
                serde_json::json!({ "success": true, "data": { "id": REMOTE_ID, "status": "pending", "box_decision": { "state": "pending", "provider_confirmed": false, "action": "accepted", "retryable": true } } }),
            ),
            (
                200,
                serde_json::json!({ "success": true, "data": { "id": REMOTE_ID, "status": "confirmed" } }),
            ),
            (200, confirmed_payload("cancelled")),
            (202, confirmed_payload("confirmed")),
        ] {
            let db = feedback_db();
            let body = prepare_box_decision_request(
                &db.conn.lock().unwrap(),
                "box-order",
                "confirmed",
                Some(25),
                None,
            )
            .unwrap()
            .unwrap();
            let before = snapshot(&db.conn.lock().unwrap());
            let (url, server) = feedback_response_server(status, payload);
            assert!(confirm_box_decision_with_context(
                &db,
                "box-order",
                &body,
                &feedback_context(url)
            )
            .await
            .is_err());
            assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
            assert_eq!(
                db.conn
                    .lock()
                    .unwrap()
                    .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn box_http200_matching_confirmation_allows_local_commit_without_second_request() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        for status in ["confirmed", "cancelled"] {
            let db = feedback_db();
            let body = prepare_box_decision_request(
                &db.conn.lock().unwrap(),
                "box-order",
                status,
                Some(25),
                Some(&reasons[0]),
            )
            .unwrap()
            .unwrap();
            let before = snapshot(&db.conn.lock().unwrap());
            let server =
                crate::tests::fake_http::MockServer::new(confirmed_payload(status).to_string());
            assert_eq!(
                confirm_box_decision_with_context(
                    &db,
                    "box-order",
                    &body,
                    &feedback_context(server.url.clone())
                )
                .await
                .unwrap(),
                BoxDecisionConfirmation::PendingLocal
            );
            assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
            assert_eq!(server.count(), 1);
        }
    }

    #[tokio::test]
    async fn box_acknowledged_same_backflow_succeeds_without_reapplying_side_effects() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        for status in ["confirmed", "cancelled"] {
            let db = feedback_db();
            let body = prepare_box_decision_request(
                &db.conn.lock().unwrap(),
                "box-order",
                status,
                Some(25),
                Some(&reasons[0]),
            )
            .unwrap()
            .unwrap();
            let callback_db = db.clone();
            let reason = reasons[0].clone();
            let server = crate::tests::fake_http::MockServer::new_with_request_hook(
                confirmed_payload(status).to_string(),
                move || {
                    callback_db.conn.lock().unwrap().execute("UPDATE orders SET status = ?1, cancellation_reason = ?2 WHERE id = 'box-order'", rusqlite::params![status, reason]).unwrap();
                },
            );
            assert_eq!(
                confirm_box_decision_with_context(
                    &db,
                    "box-order",
                    &body,
                    &feedback_context(server.url.clone())
                )
                .await
                .unwrap(),
                BoxDecisionConfirmation::AlreadyApplied
            );
            let after = snapshot(&db.conn.lock().unwrap());
            assert_eq!(after.0, status);
            assert_eq!(after.1, 795);
            assert_eq!(after.3, 0);
            if status == "confirmed" {
                enqueue_after_approve_platform_prints(
                    &db,
                    "box-order",
                    &crate::print::NoopPrintQueueInvalidator,
                );
                db.conn
                    .lock()
                    .unwrap()
                    .execute("UPDATE print_jobs SET status = 'printed'", [])
                    .unwrap();
                enqueue_after_approve_platform_prints(
                    &db,
                    "box-order",
                    &crate::print::NoopPrintQueueInvalidator,
                );
                assert_eq!(
                    db.conn
                        .lock()
                        .unwrap()
                        .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row
                            .get::<_, i64>(0))
                        .unwrap(),
                    1
                );
            }
        }
    }

    fn seed_feedback_payment(conn: &rusqlite::Connection, method: &str) {
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                 transaction_ref, payment_origin, remote_payment_id, sync_status, sync_state, created_at, updated_at)
             VALUES ('box-payment', 'box-order', ?1, 7.95, 795, 'completed',
                 'platform_settlement:online:box-order', 'sync_reconstructed', 'remote-box-payment',
                 'synced', 'applied', '2026-10-01T12:00:00Z', '2026-10-01T12:00:00Z')",
            rusqlite::params![method],
        )
        .unwrap();
    }

    #[test]
    fn box_extracted_local_helpers_refuse_before_financial_or_status_writes() {
        let db = feedback_db();
        let before = snapshot(&db.conn.lock().unwrap());
        assert!(apply_order_status_locally(
            &db,
            "box-order",
            "completed",
            None,
            None,
            "2026-10-01T12:00:00Z"
        )
        .is_err());
        assert!(
            decline_order_locally(&db, "box-order", "free text", "2026-10-01T12:00:00Z").is_err()
        );
        assert!(notify_platform_ready_locally(&db, "box-order", "2026-10-01T12:00:00Z").is_err());
        assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn box_decline_payment_preflight_precedes_provider_request() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        for (method, label, expected) in [
            (Some("cash"), "pending", ORDER_HAS_PAYMENTS),
            (Some("card"), "pending", ORDER_HAS_PAYMENTS),
            (None, "paid", ORDER_PAYMENT_NOT_RECORDED),
        ] {
            let db = feedback_db();
            let conn = db.conn.lock().unwrap();
            if let Some(method) = method {
                // A settlement-like reference cannot hide till CASH/CARD.
                seed_feedback_payment(&conn, method);
            }
            conn.execute("UPDATE orders SET payment_status = ?1", [label])
                .unwrap();
            let before = snapshot(&conn);
            let error = prepare_box_decision_request(
                &conn,
                "box-order",
                "cancelled",
                None,
                Some(&reasons[0]),
            )
            .expect_err("payment guard must prevent constructing a provider request");
            assert!(error.starts_with(expected), "{error}");
            assert_eq!(snapshot(&conn), before);
        }
    }

    #[tokio::test]
    async fn box_confirmed_decline_preserves_platform_settlement_and_skips_duplicate_queue() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        let db = feedback_db();
        let body = {
            let conn = db.conn.lock().unwrap();
            seed_feedback_payment(&conn, "other");
            conn.execute("UPDATE orders SET payment_status = 'paid'", [])
                .unwrap();
            prepare_box_decision_request(&conn, "box-order", "cancelled", None, Some(&reasons[0]))
                .unwrap()
                .unwrap()
        };
        let server =
            crate::tests::fake_http::MockServer::new(confirmed_payload("cancelled").to_string());
        assert_eq!(
            confirm_box_decision_with_context(
                &db,
                "box-order",
                &body,
                &feedback_context(server.url.clone())
            )
            .await
            .unwrap(),
            BoxDecisionConfirmation::PendingLocal
        );
        decline_order_locally_with_box_confirmation(
            &db,
            "box-order",
            &reasons[0],
            "2026-10-01T12:00:00Z",
            Some(&body),
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        let after = snapshot(&conn);
        assert_eq!(after.0, "cancelled");
        assert_eq!(after.2, "synced");
        assert_eq!(after.3, 0);
        assert_eq!(
            conn.query_row(
                "SELECT status FROM order_payments WHERE id = 'box-payment'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "completed"
        );
        assert_eq!(server.count(), 1);
    }

    #[tokio::test]
    async fn box_decline_rechecks_till_money_after_provider_confirmation() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        let db = feedback_db();
        let body = prepare_box_decision_request(
            &db.conn.lock().unwrap(),
            "box-order",
            "cancelled",
            None,
            Some(&reasons[0]),
        )
        .unwrap()
        .unwrap();
        let server =
            crate::tests::fake_http::MockServer::new(confirmed_payload("cancelled").to_string());
        assert_eq!(
            confirm_box_decision_with_context(
                &db,
                "box-order",
                &body,
                &feedback_context(server.url.clone())
            )
            .await
            .unwrap(),
            BoxDecisionConfirmation::PendingLocal
        );
        seed_feedback_payment(&db.conn.lock().unwrap(), "cash");
        let before = snapshot(&db.conn.lock().unwrap());
        let error = decline_order_locally_with_box_confirmation(
            &db,
            "box-order",
            &reasons[0],
            "2026-10-01T12:00:00Z",
            Some(&body),
        )
        .expect_err("cash collected during HTTP await must refuse before local effects");
        assert!(error.starts_with(ORDER_HAS_PAYMENTS), "{error}");
        assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
        assert_eq!(server.count(), 1);
    }

    #[tokio::test]
    async fn box_opposite_backflow_and_transport_unknown_cannot_commit() {
        let db = feedback_db();
        let body = prepare_box_decision_request(
            &db.conn.lock().unwrap(),
            "box-order",
            "confirmed",
            Some(25),
            None,
        )
        .unwrap()
        .unwrap();
        let callback_db = db.clone();
        let server = crate::tests::fake_http::MockServer::new_with_request_hook(
            confirmed_payload("confirmed").to_string(),
            move || {
                callback_db
                    .conn
                    .lock()
                    .unwrap()
                    .execute(
                        "UPDATE orders SET status = 'cancelled' WHERE id = 'box-order'",
                        [],
                    )
                    .unwrap();
            },
        );
        assert!(confirm_box_decision_with_context(
            &db,
            "box-order",
            &body,
            &feedback_context(server.url.clone())
        )
        .await
        .is_err());
        assert_eq!(
            snapshot(&db.conn.lock().unwrap()),
            ("cancelled".into(), 795, "synced".into(), 0)
        );
        let db = feedback_db();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let before = snapshot(&db.conn.lock().unwrap());
        assert!(
            confirm_box_decision_with_context(&db, "box-order", &body, &feedback_context(url))
                .await
                .is_err()
        );
        assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
    }

    #[test]
    fn box_remote_identity_required_while_non_box_remains_optimistic() {
        let db = feedback_db();
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE orders SET supabase_id = NULL", [])
            .unwrap();
        assert!(
            prepare_box_decision_request(&conn, "box-order", "confirmed", Some(25), None).is_err()
        );
        conn.execute("UPDATE orders SET plugin = 'efood'", [])
            .unwrap();
        assert!(
            prepare_box_decision_request(&conn, "box-order", "confirmed", None, None)
                .unwrap()
                .is_none()
        );
        assert!(prepare_box_decision_request(
            &conn,
            "box-order",
            "cancelled",
            None,
            Some("free text")
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn box_delayed_acceptance_print_requires_own_confirmed_intent_and_pending_transition() {
        let db = feedback_db();
        let conn = db.conn.lock().unwrap();
        let mut remote = serde_json::json!({ "status": "confirmed", "ghost_metadata": { "_the_small_box_decision": { "version": 1, "state": "confirmed", "action": "accepted" } } });
        assert!(should_print_box_acceptance_backflow(
            &conn,
            "box-order",
            Some("pending"),
            &remote
        ));
        assert!(!should_print_box_acceptance_backflow(
            &conn,
            "box-order",
            Some("confirmed"),
            &remote
        ));
        remote["ghost_metadata"]["_the_small_box_decision"]["state"] = serde_json::json!("pending");
        assert!(!should_print_box_acceptance_backflow(
            &conn,
            "box-order",
            Some("pending"),
            &remote
        ));
        remote["ghost_metadata"]["_the_small_box_decision"]["state"] =
            serde_json::json!("confirmed");
        remote["ghost_metadata"]["_the_small_box_decision"]["action"] =
            serde_json::json!("rejected");
        assert!(!should_print_box_acceptance_backflow(
            &conn,
            "box-order",
            Some("pending"),
            &remote
        ));
        remote["ghost_metadata"]["_the_small_box_decision"]["action"] =
            serde_json::json!("accepted");
        remote["ghost_metadata"] = Value::String(remote["ghost_metadata"].to_string());
        assert!(should_print_box_acceptance_backflow(
            &conn,
            "box-order",
            Some("pending"),
            &remote
        ));
        conn.execute("UPDATE orders SET plugin = 'efood'", [])
            .unwrap();
        assert!(!should_print_box_acceptance_backflow(
            &conn,
            "box-order",
            Some("pending"),
            &remote
        ));
    }

    #[tokio::test]
    async fn box_final_command_lock_recheck_handles_same_opposite_and_identity_backflow() {
        let db = feedback_db();
        let body = prepare_box_decision_request(
            &db.conn.lock().unwrap(),
            "box-order",
            "confirmed",
            Some(25),
            None,
        )
        .unwrap()
        .unwrap();
        let server =
            crate::tests::fake_http::MockServer::new(confirmed_payload("confirmed").to_string());
        assert_eq!(
            confirm_box_decision_with_context(
                &db,
                "box-order",
                &body,
                &feedback_context(server.url.clone())
            )
            .await
            .unwrap(),
            BoxDecisionConfirmation::PendingLocal
        );
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE orders SET status = 'confirmed'", [])
            .unwrap();
        assert_eq!(
            recheck_confirmed_box_decision(&conn, "box-order", &body).unwrap(),
            BoxDecisionConfirmation::AlreadyApplied
        );
        conn.execute("UPDATE orders SET status = 'cancelled'", [])
            .unwrap();
        assert!(recheck_confirmed_box_decision(&conn, "box-order", &body).is_err());
        conn.execute("UPDATE orders SET status = 'confirmed', supabase_id = '22222222-2222-4222-8222-222222222222'", []).unwrap();
        assert!(recheck_confirmed_box_decision(&conn, "box-order", &body).is_err());
        assert_eq!(snapshot(&conn).1, 795);
        assert_eq!(snapshot(&conn).3, 0);
    }

    fn connection(plugin: &str, status: &str, metadata: &str) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE orders (order_type TEXT DEFAULT 'delivery',id TEXT PRIMARY KEY, status TEXT, plugin TEXT, ghost_metadata TEXT, drawer_amount INTEGER, sync_status TEXT); CREATE TABLE sync_queue (id TEXT);").unwrap();
        conn.execute(
            "INSERT INTO orders (id,status,plugin,ghost_metadata,drawer_amount,sync_status) VALUES ('box-order', ?1, ?2, ?3, 795, 'synced')",
            rusqlite::params![status, plugin, metadata],
        )
        .unwrap();
        conn
    }

    fn snapshot(conn: &rusqlite::Connection) -> (String, i64, String, i64) {
        conn.query_row("SELECT status, drawer_amount, sync_status, (SELECT COUNT(*) FROM sync_queue) FROM orders WHERE id = 'box-order'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap()
    }

    #[test]
    fn box_pending_generic_mutations_fail_before_any_persistence() {
        for plugin in ["box", " BOX_GR ", "boxgr"] {
            let conn = connection(plugin, "pending", "");
            let before = snapshot(&conn);
            for next in [
                "confirmed",
                "preparing",
                "ready",
                "delivered",
                "completed",
                "cancelled",
            ] {
                assert!(ensure_box_order_mutation_allowed(
                    &conn,
                    "box-order",
                    next,
                    BoxOrderMutation::Generic
                )
                .is_err());
                assert_eq!(snapshot(&conn), before);
            }
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "ready",
                BoxOrderMutation::NotifyReady
            )
            .is_err());
            assert_eq!(snapshot(&conn), before);
        }
    }

    #[test]
    fn box_accept_requires_pending_and_positive_estimate() {
        let conn = connection("box", "pending", "");
        for estimate in [None, Some(0), Some(-1)] {
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "confirmed",
                BoxOrderMutation::Accept(estimate)
            )
            .is_err());
        }
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "confirmed",
            BoxOrderMutation::Accept(Some(30))
        )
        .is_ok());
        let conn = connection("box", "confirmed", "");
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "confirmed",
            BoxOrderMutation::Accept(Some(30))
        )
        .is_err());
    }

    #[test]
    fn box_decline_uses_exact_shared_json_reasons_only() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        let conn = connection("box", "pending", "");
        for reason in &reasons {
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "cancelled",
                BoxOrderMutation::Reject(Some(reason))
            )
            .is_ok());
            let padded = format!(" {reason}");
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "cancelled",
                BoxOrderMutation::Reject(Some(&padded))
            )
            .is_err());
        }
        for reason in [None, Some(""), Some("other"), Some("Declined")] {
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "cancelled",
                BoxOrderMutation::Reject(reason)
            )
            .is_err());
        }
        let conn = connection("box", "cancelled", "");
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "cancelled",
            BoxOrderMutation::Reject(Some(&reasons[0]))
        )
        .is_err());
    }

    #[test]
    fn box_accepted_local_fulfilment_remains_but_cancel_restore_notify_fail() {
        for status in [
            "confirmed",
            "preparing",
            "ready",
            "delivered",
            "completed",
            "cancelled",
        ] {
            let conn = connection("box", status, "");
            let before = snapshot(&conn);
            for next in ["cancelled", "pending"] {
                assert!(ensure_box_order_mutation_allowed(
                    &conn,
                    "box-order",
                    next,
                    BoxOrderMutation::Generic
                )
                .is_err());
            }
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "ready",
                BoxOrderMutation::NotifyReady
            )
            .is_err());
            assert_eq!(snapshot(&conn), before);
        }
        let conn = connection("box", "confirmed", "");
        for next in ["preparing", "ready", "delivered", "completed"] {
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                next,
                BoxOrderMutation::Generic
            )
            .is_ok());
        }
    }

    #[test]
    fn box_store_driver_local_cancel_after_acceptance_and_not_prepaid() {
        for status in [
            "confirmed",
            "preparing",
            "ready",
            "out_for_delivery",
            "delivered",
            "completed",
        ] {
            for food in [
                serde_json::json!({"box_daas": false, "prepaid": false}),
                serde_json::json!({"delivery_provider": "vendor_delivery"}),
            ] {
                let metadata = serde_json::json!({"food_delivery": food}).to_string();
                let conn = connection("box", status, &metadata);
                let before = snapshot(&conn);
                assert!(ensure_box_order_mutation_allowed(
                    &conn,
                    "box-order",
                    "cancelled",
                    BoxOrderMutation::Generic
                )
                .is_ok());
                assert_eq!(snapshot(&conn), before);
            }
        }
        for food in [
            serde_json::json!({"box_daas": true}),
            serde_json::json!({}),
            serde_json::json!({"box_daas": false, "prepaid": true}),
            serde_json::json!({"box_daas": false, "payment_method": "online"}),
        ] {
            let metadata = serde_json::json!({"food_delivery": food}).to_string();
            let conn = connection("box", "confirmed", &metadata);
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "cancelled",
                BoxOrderMutation::Generic
            )
            .is_err());
        }
        for status in ["pending", "cancelled"] {
            let conn = connection("box", status, r#"{"food_delivery":{"box_daas":false}}"#);
            assert!(ensure_box_order_mutation_allowed(
                &conn,
                "box-order",
                "cancelled",
                BoxOrderMutation::Generic
            )
            .is_err());
        }
    }

    #[test]
    fn fix_win_p0_box_gr_cancellation_uses_released_provider_decision() {
        for (daas, provider, allowed) in [
            (true, "vendor_delivery", true),
            (false, "platform_delivery", false),
        ] {
            let metadata = serde_json::json!({
                "food_delivery": {"box_daas": daas, "delivery_provider": provider}
            })
            .to_string();
            let conn = connection("BOX-GR", "confirmed", &metadata);
            let outcome = ensure_platform_cancellation_allowed(&conn, "box-order");
            if allowed {
                assert!(outcome.is_ok(), "{outcome:?}");
            } else {
                assert!(outcome
                    .unwrap_err()
                    .starts_with("PLATFORM_COURIER_CANCELLATION_ONLY"));
            }
        }
    }

    #[test]
    fn food_platform_courier_cancellation_is_refused_before_local_changes() {
        for plugin in ["efood", "wolt", "box", "glovo"] {
            for status in [
                "confirmed",
                "preparing",
                "ready",
                "out_for_delivery",
                "delivered",
                "completed",
            ] {
                for provider in ["vendor_delivery", "platform_delivery", ""] {
                    let metadata =
                        serde_json::json!({"food_delivery": {"delivery_provider": provider}})
                            .to_string();
                    let conn = connection(plugin, status, &metadata);
                    let before = snapshot(&conn);
                    let outcome = ensure_box_order_mutation_allowed(
                        &conn,
                        "box-order",
                        "cancelled",
                        BoxOrderMutation::Generic,
                    );
                    if provider == "vendor_delivery" {
                        assert!(outcome.is_ok());
                    } else {
                        assert!(outcome
                            .unwrap_err()
                            .starts_with("PLATFORM_COURIER_CANCELLATION_ONLY"));
                    }
                    assert_eq!(snapshot(&conn), before);
                }
            }
        }
        let conn = connection("efood", "pending", "");
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "cancelled",
            BoxOrderMutation::Generic
        )
        .is_ok());
    }

    #[test]
    fn box_legacy_metadata_fallback_and_non_box_precedence_preserved() {
        let metadata = r#"{"food_delivery":{"platform":"box"}}"#;
        let conn = connection("", "pending", metadata);
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "ready",
            BoxOrderMutation::Generic
        )
        .is_err());
        let conn = connection("efood", "pending", metadata);
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "ready",
            BoxOrderMutation::Generic
        )
        .is_ok());
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "confirmed",
            BoxOrderMutation::Accept(None)
        )
        .is_ok());
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "cancelled",
            BoxOrderMutation::Reject(Some("free text"))
        )
        .is_ok());
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "ready",
            BoxOrderMutation::NotifyReady
        )
        .is_ok());
    }

    /// The server's terminal state of an unknown-outcome BOX decision: the
    /// order stays pending and staff check it with BOX.
    const CLOSED_MANUAL_CHECK_METADATA: &str = r#"{"food_delivery":{"platform":"box"},"_the_small_box_decision":{"version":1,"state":"closed","closure":{"reason":"expired","outcome":"unknown","manual_check":true,"code":"BOX_DECISION_EXPIRED","closed_at":"2026-10-06T10:00:00Z"}}}"#;

    #[test]
    fn box_closed_decision_lets_staff_close_the_pending_order_locally() {
        let reasons: Vec<String> = serde_json::from_str(include_str!(
            "../../../../shared/box-rejection-reasons.json"
        ))
        .unwrap();
        let conn = connection("box", "pending", CLOSED_MANUAL_CHECK_METADATA);
        let before = snapshot(&conn);
        for next in ["cancelled", "canceled", "pending"] {
            assert!(
                ensure_box_order_mutation_allowed(
                    &conn,
                    "box-order",
                    next,
                    BoxOrderMutation::Generic
                )
                .is_ok(),
                "{next}"
            );
        }
        // No local fulfilment and no ready notification for an order BOX
        // never confirmed.
        for next in ["confirmed", "preparing", "ready", "delivered", "completed"] {
            assert!(
                ensure_box_order_mutation_allowed(
                    &conn,
                    "box-order",
                    next,
                    BoxOrderMutation::Generic
                )
                .is_err(),
                "{next}"
            );
        }
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "ready",
            BoxOrderMutation::NotifyReady
        )
        .is_err());
        // A pending accept or decline still goes to the server, which answers
        // the closed decision with its typed refusal.
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "confirmed",
            BoxOrderMutation::Accept(Some(25))
        )
        .is_ok());
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "cancelled",
            BoxOrderMutation::Reject(Some(&reasons[0]))
        )
        .is_ok());
        assert_eq!(snapshot(&conn), before);

        // Once the order is closed or BOX accepted it, nothing reopens or
        // cancels it, closed record or not.
        for status in ["cancelled", "confirmed"] {
            let conn = connection("box", status, CLOSED_MANUAL_CHECK_METADATA);
            for next in ["cancelled", "pending"] {
                assert!(
                    ensure_box_order_mutation_allowed(
                        &conn,
                        "box-order",
                        next,
                        BoxOrderMutation::Generic
                    )
                    .is_err(),
                    "{status} -> {next}"
                );
            }
        }
    }

    #[test]
    fn box_open_unreadable_or_missing_decision_still_refuses_a_pending_cancel() {
        for metadata in [
            "",
            "{not json",
            "null",
            r#"{"food_delivery":{"platform":"box"}}"#,
            r#"{"_the_small_box_decision":{"version":1,"state":"pending","action":"accepted"}}"#,
            r#"{"_the_small_box_decision":{"version":1,"state":"confirmed","action":"rejected"}}"#,
            r#"{"_the_small_box_decision":"closed"}"#,
            r#"{"_the_small_box_decision":{"version":1,"state":"CLOSED"}}"#,
        ] {
            let conn = connection("box", "pending", metadata);
            let before = snapshot(&conn);
            assert!(
                ensure_box_order_mutation_allowed(
                    &conn,
                    "box-order",
                    "cancelled",
                    BoxOrderMutation::Generic
                )
                .is_err(),
                "{metadata}"
            );
            assert_eq!(snapshot(&conn), before);
        }
        let conn = connection("box", "pending", "");
        conn.execute("UPDATE orders SET ghost_metadata = NULL", [])
            .unwrap();
        assert!(ensure_box_order_mutation_allowed(
            &conn,
            "box-order",
            "cancelled",
            BoxOrderMutation::Generic
        )
        .is_err());
    }

    /// The order changes this till queued for the server (`parity_sync_queue`).
    fn queued_order_changes(conn: &rusqlite::Connection) -> Vec<Value> {
        let mut statement = conn
            .prepare(
                "SELECT data FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = 'box-order'",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|data| serde_json::from_str(&data.unwrap()).unwrap())
            .collect();
        rows
    }

    #[test]
    fn box_closed_decision_local_close_writes_the_reason_and_queues_it() {
        let db = feedback_db();
        let before = snapshot(&db.conn.lock().unwrap());
        // Without the server's closed record the plain cancel is refused
        // before anything is written.
        assert!(apply_order_status_locally(
            &db,
            "box-order",
            "cancelled",
            None,
            Some("box_manual_check_closed"),
            "2026-10-06T10:05:00Z"
        )
        .is_err());
        assert_eq!(snapshot(&db.conn.lock().unwrap()), before);
        assert!(queued_order_changes(&db.conn.lock().unwrap()).is_empty());

        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE orders SET ghost_metadata = ?1 WHERE id = 'box-order'",
                [CLOSED_MANUAL_CHECK_METADATA],
            )
            .unwrap();
        let change = apply_order_status_locally(
            &db,
            "box-order",
            "cancelled",
            None,
            Some("box_manual_check_closed"),
            "2026-10-06T10:05:00Z",
        )
        .expect("a closed BOX decision may be closed locally");
        assert!(matches!(
            change,
            LocalStatusChange::Applied {
                ref order_id,
                remote_order_id: Some(ref remote),
            } if order_id == "box-order" && remote == REMOTE_ID
        ));
        let conn = db.conn.lock().unwrap();
        let (status, reason, sync_status): (String, Option<String>, String) = conn
            .query_row(
                "SELECT status, cancellation_reason, sync_status FROM orders WHERE id = 'box-order'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(reason.as_deref(), Some("box_manual_check_closed"));
        assert_eq!(sync_status, "pending");
        // Queued for the server as a plain cancel with the manual-check code.
        let queued = queued_order_changes(&conn);
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(queued[0]["status"], "cancelled");
        assert_eq!(queued[0]["cancellation_reason"], "box_manual_check_closed");
    }

    #[test]
    fn box_decision_request_waits_as_long_as_android() {
        assert_eq!(BOX_DECISION_REQUEST_TIMEOUT, Duration::from_secs(30));
        let source = include_str!("orders.rs");
        let start = source
            .find("async fn request_box_decision_confirmation(")
            .expect("BOX decision request");
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        assert!(body.contains(".timeout(BOX_DECISION_REQUEST_TIMEOUT)"));
    }
}

#[cfg(test)]
mod transition_tests {
    use super::*;
    use crate::db;
    use rusqlite::{params, Connection};

    #[test]
    fn precreate_header_enqueue_keeps_canonical_base_unbound() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = precreate_status_db(None);
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE orders SET supabase_id=NULL,remote_version=NULL,version=9 WHERE id='status-after-edit'",[]).unwrap();
        update_customer_headers_in_connection(
            &conn,
            serde_json::json!({
                "orderId":"status-after-edit","customerName":"Corrected","customerPhone":"123",
                "deliveryAddress":"Street","expectedVersion":9,
            }),
            None,
        )
        .unwrap();
        let data: String = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE record_id='status-after-edit'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let queued: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(queued["expected_version"], Value::Null);
        assert_eq!(queued["base_before_create"], true);
        assert!(queued.get("header_edit_original").is_none());
    }

    fn precreate_status_db(edit_status: Option<&str>) -> db::DbState {
        let db = test_db();
        insert_order(&db, "status-after-edit", "pending");
        let conn = db.conn.lock().unwrap();
        crate::sync_queue::create_tables(&conn).unwrap();
        for (key, value) in [
            ("organization_id", "status-org"),
            ("terminal_id", "status-terminal"),
            ("branch_id", "status-branch"),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        conn.execute("UPDATE orders SET supabase_id='remote-status-after-edit',organization_id='status-org',branch_id='status-branch',remote_version=1 WHERE id='status-after-edit'",[]).unwrap();
        if let Some(status) = edit_status {
            conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,module_type,conflict_strategy,version,status)
                VALUES('original-edit','orders','status-after-edit','UPDATE',?1,'status-org',datetime('now'),'orders','manual',1,?2)",
                params![serde_json::json!({"orderId":"status-after-edit","status":"pending","client_event_id":"original-event","expected_version":1,"customer_name":"Corrected"}).to_string(),status]).unwrap();
        }
        drop(conn);
        db
    }

    fn assert_immediate_status(edit_status: Option<&str>, sends: bool) {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = precreate_status_db(edit_status);
        apply_order_status_locally(
            &db,
            "status-after-edit",
            "confirmed",
            None,
            None,
            "2026-11-17T10:00:00Z",
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM parity_sync_queue WHERE record_id='status-after-edit' AND json_extract(data,'$.status')='confirmed'",[],|row|row.get::<_,i64>(0)).unwrap(),1,"the suppressed PATCH still has its replay");
        let body = build_order_status_patch_body(
            "remote-status-after-edit",
            "confirmed",
            None,
            None,
            None,
        );
        let dispatched = immediate_order_status_bodies(&conn, vec![body.clone()]);
        if sends {
            assert_eq!(dispatched, vec![body]);
        } else {
            assert!(
                dispatched.is_empty(),
                "no immediate PATCH is dispatched before the edit"
            );
        }
    }

    #[test]
    fn precreate_status_pending_edit_suppresses_immediate_patch_and_keeps_replay() {
        assert_immediate_status(Some("pending"), false);
    }

    #[test]
    fn precreate_status_conflicted_edit_allows_immediate_patch() {
        assert_immediate_status(Some("conflict"), true);
    }

    #[test]
    fn precreate_status_without_edit_keeps_immediate_patch() {
        assert_immediate_status(None, true);
    }

    #[test]
    fn precreate_status_processing_blocks_but_parked_and_provider_edits_do_not() {
        let db = precreate_status_db(Some("processing"));
        let conn = db.conn.lock().unwrap();
        let body = serde_json::json!({"id":"remote-status-after-edit","status":"confirmed"});
        assert!(!order_status_patch_can_go_immediately(&conn, &body).unwrap());
        conn.execute("INSERT INTO parity_sync_set_aside(queue_id,table_name,record_id,reason_code,set_aside_by_staff_id,set_aside_at,organization_id)
            VALUES('original-edit','orders','status-after-edit','manager_reviewed','manager',datetime('now'),'status-org')",[]).unwrap();
        assert!(order_status_patch_can_go_immediately(&conn, &body).unwrap());
        drop(conn);
        let db = precreate_status_db(Some("failed"));
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE parity_sync_queue SET status='failed',error_message='ORDER_EDIT_CONFLICT'",
            [],
        )
        .unwrap();
        assert!(order_status_patch_can_go_immediately(&conn, &body).unwrap());
        conn.execute("UPDATE parity_sync_queue SET status='pending'", [])
            .unwrap();
        // Provider protocol timing stays with its existing owner.
        conn.execute("UPDATE orders SET plugin='wolt'", []).unwrap();
        assert!(order_status_patch_can_go_immediately(&conn, &body).unwrap());
    }

    fn test_db() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn insert_order(db: &db::DbState, order_id: &str, status: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (10.0 → 1000).
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES (?1, '[]', 10.0, 1000, ?2, 'pending', datetime('now'), datetime('now'))",
            params![order_id, status],
        )
        .unwrap();
    }

    fn room_charge_snapshot_fixture(db: &db::DbState) -> RoomChargeApprovalSnapshot {
        insert_order(db, "room-snapshot", "pending");
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET ghost_metadata = '{\"kiosk\":{\"paymentMethod\":\"room_charge\"}}', sync_status = 'synced',
                    supabase_id = '11111111-1111-4111-8111-111111111111'
             WHERE id = 'room-snapshot'", [],
        ).unwrap();
        capture_room_charge_approval_snapshot(&conn, "room-snapshot").unwrap()
    }

    /// Offline week Ω9 (22/10/2026): at a full queue `order_update_status`
    /// saved the status (and a cancel's drawer reversal, the estimated time)
    /// and only then had its row refused, so the server never heard of the
    /// change the till kept. A full queue now refuses before anything changes.
    #[test]
    fn a_status_change_at_a_full_queue_changes_nothing() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        insert_order(&db, "status-at-cap", "pending");
        {
            let conn = db.conn.lock().unwrap();
            let mut fill = conn
                .prepare(
                    "INSERT INTO parity_sync_queue
                        (id, table_name, record_id, operation, data, organization_id,
                         created_at, attempts, retry_delay_ms, priority, module_type,
                         conflict_strategy, version, status)
                     VALUES (?1, 'orders', ?1, 'INSERT', '{}', 'org-1', '2026-10-21T17:00:00Z',
                             0, 1000, 0, 'orders', 'server-wins', 1, 'pending')",
                )
                .unwrap();
            for index in 0..crate::sync_queue::MAX_QUEUE_SIZE {
                fill.execute(params![format!("offline-{index}")]).unwrap();
            }
        }
        let read = |db: &db::DbState| -> (String, Option<i64>, i64) {
            let conn = db.conn.lock().unwrap();
            conn.query_row(
                "SELECT status, estimated_time,
                        (SELECT COUNT(*) FROM parity_sync_queue WHERE record_id = 'status-at-cap')
                 FROM orders WHERE id = 'status-at-cap'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };

        for (status, reason) in [("preparing", None), ("cancelled", Some("Customer left"))] {
            let error = match apply_order_status_locally(
                &db,
                "status-at-cap",
                status,
                Some(25),
                reason,
                "2026-10-22T10:00:00Z",
            ) {
                Ok(_) => panic!("a full queue refuses the {status} change"),
                Err(error) => error,
            };
            assert!(
                error.starts_with(crate::sync_queue::SYNC_QUEUE_FULL),
                "typed refusal: {error}"
            );
            assert_eq!(
                read(&db),
                ("pending".to_string(), None, 0),
                "nothing changed for {status}"
            );
        }

        // One slot free: the same change is written and queued together.
        db.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM parity_sync_queue WHERE id = 'offline-0'", [])
            .unwrap();
        assert!(apply_order_status_locally(
            &db,
            "status-at-cap",
            "preparing",
            Some(25),
            None,
            "2026-10-22T10:00:00Z",
        )
        .is_ok());
        assert_eq!(read(&db), ("preparing".to_string(), Some(25), 1));
    }

    #[test]
    fn room_charge_snapshot_rejects_unsynced_rows_and_both_outstanding_queues() {
        let db = test_db();
        room_charge_snapshot_fixture(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET sync_status = 'pending' WHERE id = 'room-snapshot'",
            [],
        )
        .unwrap();
        assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_err());
        conn.execute(
            "UPDATE orders SET sync_status = 'synced' WHERE id = 'room-snapshot'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, status)
             VALUES ('room-edit', 'orders', 'room-snapshot', 'UPDATE', '{}', 'org-test', 'processing')", [],
        ).unwrap();
        assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_err());
        conn.execute("DELETE FROM parity_sync_queue WHERE id = 'room-edit'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('order', 'room-snapshot', 'update', '{}', 'room-edit', 'pending')", [],
        ).unwrap();
        assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_err());
        conn.execute(
            "DELETE FROM sync_queue WHERE idempotency_key = 'room-edit'",
            [],
        )
        .unwrap();
        assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_ok());
    }

    #[test]
    fn room_charge_ack_requires_authoritative_matching_total_and_unchanged_items() {
        let db = test_db();
        let snapshot = room_charge_snapshot_fixture(&db);
        let mut answer = serde_json::json!({"success": true, "data": {
            "id": snapshot.remote_id, "status": "ready", "payment_method": "room_charge",
            "payment_status": "paid", "total_amount": "10.00"
        }});
        assert_eq!(
            acknowledged_room_charge_status(&answer, &snapshot).unwrap(),
            "ready"
        );
        for total in [
            Value::Null,
            serde_json::json!(15),
            serde_json::json!(-10),
            serde_json::json!("NaN"),
        ] {
            answer["data"]["total_amount"] = total;
            assert!(acknowledged_room_charge_status(&answer, &snapshot).is_err());
        }
        let confirmation = RoomChargeApprovalConfirmation {
            snapshot,
            status: "ready".into(),
        };
        let conn = db.conn.lock().unwrap();
        // Even a later completed sync cannot hide an in-flight edit from this ACK.
        conn.execute("UPDATE orders SET total_amount = 15, total_amount_cents = 1500 WHERE id = 'room-snapshot'", []).unwrap();
        assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
        conn.execute("UPDATE orders SET total_amount = 10, total_amount_cents = 1000, items = '[{\"name\":\"changed item\"}]' WHERE id = 'room-snapshot'", []).unwrap();
        assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
        let (payment_status, charged): (String, i64) = conn
            .query_row(
                "SELECT payment_status, folio_charged FROM orders WHERE id = 'room-snapshot'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((payment_status.as_str(), charged), ("pending", 0));
    }

    #[test]
    fn room_charge_recheck_preserves_advanced_backflow_and_rejects_cancellation() {
        let db = test_db();
        let snapshot = room_charge_snapshot_fixture(&db);
        let mut confirmation = RoomChargeApprovalConfirmation {
            snapshot,
            status: "ready".into(),
        };
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).unwrap(),
            "ready"
        );
        conn.execute(
            "UPDATE orders SET status = 'completed' WHERE id = 'room-snapshot'",
            [],
        )
        .unwrap();
        confirmation.status = "confirmed".into();
        assert_eq!(
            recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).unwrap(),
            "completed"
        );
        conn.execute(
            "UPDATE orders SET payment_status = 'refunded' WHERE id = 'room-snapshot'",
            [],
        )
        .unwrap();
        assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
        conn.execute(
            "UPDATE orders SET payment_status = 'paid' WHERE id = 'room-snapshot'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET status = 'cancelled' WHERE id = 'room-snapshot'",
            [],
        )
        .unwrap();
        assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
        conn.execute("UPDATE orders SET status = 'pending', ghost_metadata = '{\"kiosk\":{\"paymentMethod\":\"cash\"}}' WHERE id = 'room-snapshot'", []).unwrap();
        assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
    }

    /// This terminal's own TWINT scope and a CHF store: the only authority
    /// for a cashier-confirmed TWINT receipt.
    fn seed_manual_twint_terminal(conn: &Connection) {
        for (key, value) in [
            ("organization_id", "manual-org"),
            ("branch_id", "manual-branch"),
            ("terminal_id", "manual-terminal"),
        ] {
            db::set_setting(conn, "terminal", key, value).unwrap();
        }
        for (key, value) in [
            ("currency", "CHF"),
            ("store_currency_available", "true"),
            ("store_currency_source", "branch_country"),
            ("store_currency_branch_id", "manual-branch"),
        ] {
            db::set_setting(conn, "restaurant", key, value).unwrap();
        }
    }

    /// The customer already paid by TWINT when the cashier confirms it: an
    /// earlier card attempt of the same checkout refuses the order write, but
    /// never the receipt, which is retained for a manager (fix review
    /// 06/10/2026; before, nothing was kept at all).
    #[tokio::test]
    async fn twint_new_checkout_retains_the_receipt_and_refuses_its_write_after_an_earlier_card_attempt(
    ) {
        for prior in ["held", "sale", "fiscal", "orphan"] {
            for method_key in ["method", "paymentMethod", "payment_method"] {
                let db = test_db();
                let reference = format!("twint-checkout-{prior}-{method_key}");
                {
                    let conn = db.conn.lock().unwrap();
                    seed_manual_twint_terminal(&conn);
                    if prior == "held" {
                        let card = serde_json::json!({"initialPayment":{"method":"card","amount":12,"currency":"CHF","transactionRef":"approved-card","terminalApproved":true,"paymentOrigin":"terminal"}});
                        let (entry, _) =
                            crate::unsaved_payments::UnsavedChargedPayment::for_new_order_checkout(
                                &reference, &card, "now",
                            )
                            .unwrap();
                        crate::unsaved_payments::record(&conn, &entry).unwrap();
                    } else if prior == "orphan" {
                        db::set_setting(&conn,"ecr_orphaned_receipts",&reference,&serde_json::json!({"id":"orphan-approval","status":"approved","deviceId":"device"}).to_string()).unwrap();
                    } else {
                        conn.execute("INSERT INTO ecr_devices(id,name,device_type,brand,protocol,connection_type,connection_details) VALUES ('device','Reader','payment_terminal','test','test','network','{}')",[]).unwrap();
                        conn.execute("INSERT INTO ecr_transactions(id,device_id,order_id,transaction_type,amount,currency,status,started_at) VALUES ('prior','device',?1,?2,1200,'CHF','timeout','now')",params![reference, if prior=="sale" {"sale"} else {"fiscal_receipt"}]).unwrap();
                    }
                }
                let mut tender = serde_json::json!({"amount":12,"currency":"CHF","idempotencyKey":"twint-original","metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"confirm","qr_mode":"static_qr_manual"}});
                tender[method_key] = serde_json::json!(" TWINT ");
                let result = create_order_with_initial_payment(
                    &db,
                    &crate::ecr::DeviceManager::new(),
                    &crate::print::NoopPrintQueueInvalidator,
                    serde_json::json!({"clientRequestId":reference,"initialPayment":tender}),
                    &[],
                )
                .await
                .unwrap();
                assert_eq!(result["errorCode"], "PAYMENT_NOT_SAVED", "{result}");
                assert_eq!(result["manualReceiptConfirmed"], true);
                assert_eq!(result["unsavedPayment"]["canSaveAgain"], false);
                let conn = db.conn.lock().unwrap();
                assert_eq!(
                    conn.query_row("SELECT count(*) FROM orders", [], |row| row
                        .get::<_, i64>(0))
                        .unwrap(),
                    0
                );
                assert_eq!(
                    conn.query_row("SELECT count(*) FROM order_payments", [], |row| row
                        .get::<_, i64>(0))
                        .unwrap(),
                    0
                );
                let held = crate::unsaved_payments::list(&conn, Some(&reference)).unwrap();
                assert_eq!(held.len(), if prior == "held" { 2 } else { 1 });
                let receipt = held
                    .iter()
                    .find(|entry| entry.idempotency_key == "twint-original")
                    .expect("the confirmed TWINT receipt is retained");
                assert!(receipt.is_manual_twint() && receipt.is_new_order_checkout());
                assert!(receipt.last_error.as_deref().is_some_and(
                    |error| error.contains("TWINT_PRIOR_CHECKOUT_RECONCILIATION_REQUIRED")
                ));
                assert_eq!(receipt.request["branchId"], "manual-branch");
            }
        }
    }

    /// Fix review 06/10/2026: the payload `OrderService.createOrder` really
    /// sends names no organization, branch or terminal. The receipt check
    /// refused every new-order TWINT checkout with TWINT_RECEIPT_SCOPE_CHANGED,
    /// so the renderer saved the order for retry without a receipt journal.
    /// The scope is now stamped natively; a forged renderer alias is
    /// overwritten.
    #[tokio::test]
    async fn twint_new_checkout_from_the_renderer_payload_is_scoped_natively_journaled_and_saved() {
        let db = crate::tests::harness::TestDb::open();
        {
            let conn = db.state.conn.lock().unwrap();
            seed_manual_twint_terminal(&conn);
        }
        let tender = serde_json::json!({"method":"twint","payment_method":"twint","amount":12,"currency":"CHF",
            "idempotencyKey":"renderer-twint-key","staffId":"manual-cashier","staffShiftId":"manual-shift",
            "metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"confirm","qr_mode":"static_qr_manual"}});
        let payload = serde_json::json!({
            "customerId": null, "customer_id": null,
            "clientOrderId": "renderer-checkout", "client_order_id": "renderer-checkout",
            "clientRequestId": "renderer-checkout", "client_request_id": "renderer-checkout",
            "items": [{"name":"Coffee","quantity":1,"price":12}],
            "totalAmount": 12, "subtotal": 12, "discountAmount": 0, "currency": "CHF",
            "status": "completed", "orderType": "takeaway",
            "branch_id": "forged-branch",
            "initialPayment": tender, "initial_payment": tender,
            "staffShiftId": "manual-shift", "staffId": "manual-cashier",
        });
        for key in ["organizationId", "branchId", "terminalId"] {
            assert!(
                payload.get(key).is_none(),
                "the renderer shape has no {key}"
            );
        }
        let mgr = crate::ecr::DeviceManager::new();
        // No cashier shift yet: the order write fails after the customer paid,
        // and the receipt is held under this terminal's own scope.
        let first = create_order_with_initial_payment(
            &db.state,
            &mgr,
            &crate::print::NoopPrintQueueInvalidator,
            payload.clone(),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(first["errorCode"], "PAYMENT_NOT_SAVED", "{first}");
        assert_eq!(first["manualReceiptConfirmed"], true);
        {
            let conn = db.state.conn.lock().unwrap();
            let held = crate::unsaved_payments::list(&conn, None).unwrap();
            assert_eq!(held.len(), 1);
            assert_eq!(
                held[0].manual_scope.as_deref(),
                Some("manual-org|manual-branch|manual-terminal")
            );
            for (key, value) in [
                ("organizationId", "manual-org"),
                ("branchId", "manual-branch"),
                ("branch_id", "manual-branch"),
                ("terminalId", "manual-terminal"),
            ] {
                assert_eq!(held[0].request[key], value, "{key}");
            }
            assert_eq!(
                conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                0
            );
            conn.execute("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency) VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier','now',0,'active','pending','now','now','CHF')",[]).unwrap();
        }
        // The same press again replays the retained original: one order of
        // this terminal, one TWINT row, no record left.
        let again = create_order_with_initial_payment(
            &db.state,
            &mgr,
            &crate::print::NoopPrintQueueInvalidator,
            payload,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(again["success"], true, "{again}");
        let conn = db.state.conn.lock().unwrap();
        assert!(crate::unsaved_payments::list(&conn, None)
            .unwrap()
            .is_empty());
        let (branch, terminal): (String, String) = conn
            .query_row(
                "SELECT branch_id, terminal_id FROM orders WHERE client_request_id='renderer-checkout'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (branch.as_str(), terminal.as_str()),
            ("manual-branch", "manual-terminal")
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE idempotency_key='renderer-twint-key' AND method='twint' AND currency='CHF'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    /// The order of this checkout already exists without this receipt (a
    /// card of the same checkout booked it): the receipt is retained, never
    /// answered as a success with no TWINT row.
    #[tokio::test]
    async fn twint_new_checkout_never_reports_success_for_an_order_saved_without_its_receipt() {
        let db = crate::tests::harness::TestDb::open();
        {
            let conn = db.state.conn.lock().unwrap();
            seed_manual_twint_terminal(&conn);
            conn.execute("INSERT INTO orders(id,client_request_id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,branch_id,created_at,updated_at) VALUES ('booked-order','booked-checkout','[]',12,1200,'completed','takeaway','paid','pending','manual-branch','now','now')",[]).unwrap();
        }
        let tender = serde_json::json!({"method":"twint","amount":12,"currency":"CHF","idempotencyKey":"late-twint-key",
            "metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"skip","qr_mode":"static_qr_manual"}});
        let answer = create_order_with_initial_payment(
            &db.state,
            &crate::ecr::DeviceManager::new(),
            &crate::print::NoopPrintQueueInvalidator,
            serde_json::json!({"clientRequestId":"booked-checkout","items":[{"name":"Coffee","quantity":1,"price":12}],"totalAmount":12,"initialPayment":tender}),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(answer["errorCode"], "PAYMENT_NOT_SAVED", "{answer}");
        assert_eq!(answer["unsavedPayment"]["canSaveAgain"], false);
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE method='twint'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        let held = crate::unsaved_payments::list(&conn, None).unwrap();
        assert_eq!(held.len(), 1);
        assert!(held[0]
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("TWINT_RECEIPT_ORDER_CONTEXT_CHANGED")));
    }

    #[tokio::test]
    async fn twint_manual_receipt_failure_restart_recovery_saves_original_once_without_provider_approval(
    ) {
        let db = crate::tests::harness::TestDb::open();
        {
            let conn = db.state.conn.lock().unwrap();
            for (key, value) in [
                ("organization_id", "manual-org"),
                ("branch_id", "manual-branch"),
                ("terminal_id", "manual-terminal"),
            ] {
                db::set_setting(&conn, "terminal", key, value).unwrap();
            }
            for (key, value) in [
                ("currency", "CHF"),
                ("store_currency_available", "true"),
                ("store_currency_source", "branch_country"),
                ("store_currency_branch_id", "manual-branch"),
            ] {
                db::set_setting(&conn, "restaurant", key, value).unwrap();
            }
        }
        let payload = serde_json::json!({"clientRequestId":"manual-checkout","organizationId":"manual-org","branchId":"manual-branch","terminalId":"manual-terminal","items":[{"name":"Coffee","quantity":1,"price":12}],"totalAmount":12,"subtotal":12,"status":"completed","orderType":"takeaway","initialPayment":{"method":"twint","amount":12,"currency":"CHF","idempotencyKey":"manual-receipt-key","staffId":"manual-cashier","staffShiftId":"manual-shift","metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"skip","qr_mode":"static_qr_manual"}}});
        let mgr = crate::ecr::DeviceManager::new();
        let first = create_order_with_initial_payment(
            &db.state,
            &mgr,
            &crate::print::NoopPrintQueueInvalidator,
            payload.clone(),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(first["errorCode"], "PAYMENT_NOT_SAVED");
        assert_eq!(first["manualReceiptConfirmed"], true);
        assert!(first["paymentApproved"].is_null());
        let db = db.restart();
        {
            let conn = db.state.conn.lock().unwrap();
            let held = crate::unsaved_payments::list(&conn, None).unwrap();
            assert_eq!(held.len(), 1);
            assert!(held[0].is_manual_twint());
            assert_eq!(held[0].amount_cents, 1200);
            assert_eq!(
                held[0].request["initialPayment"]["metadata"]["confirmation_action"],
                "skip"
            );
            assert!(held[0].transaction_ref.is_none());
        }
        let mut changed = payload.clone();
        changed["totalAmount"] = serde_json::json!(15);
        let conflict = create_order_with_initial_payment(
            &db.state,
            &mgr,
            &crate::print::NoopPrintQueueInvalidator,
            changed,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(conflict["errorCode"], "PAYMENT_NOT_SAVED");
        {
            let conn = db.state.conn.lock().unwrap();
            assert_eq!(
                conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                0
            );
            conn.execute("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency) VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier','now',0,'active','pending','now','now','CHF')",[]).unwrap();
        }
        // Recovery loads the durable original, rather than asking the QR UI
        // for another scan or cashier receipt confirmation.
        let saved = crate::unsaved_payments::save_unsaved_payments(
            &db.state,
            None,
            Some("manual-receipt-key"),
            &[],
            &crate::print::NoopPrintQueueInvalidator,
        )
        .await
        .unwrap();
        assert_eq!(saved["success"], true);
        assert_eq!(saved["saved"], 1);
        let again = create_order_with_initial_payment(
            &db.state,
            &mgr,
            &crate::print::NoopPrintQueueInvalidator,
            payload,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(again["success"], true);
        let conn = db.state.conn.lock().unwrap();
        assert!(crate::unsaved_payments::list(&conn, None)
            .unwrap()
            .is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let row:(String,String,Option<String>,String)=conn.query_row("SELECT method,currency,transaction_ref,metadata FROM order_payments WHERE idempotency_key='manual-receipt-key'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!((&row.0, &row.1), (&"twint".into(), &"CHF".into()));
        assert!(row.2.is_none());
        assert_eq!(
            serde_json::from_str::<Value>(&row.3).unwrap()["confirmation_action"],
            "skip"
        );
    }

    #[test]
    fn food_item_readiness_cache_fill_is_durable_scoped_and_preserves_order_edits() {
        let db = test_db();
        insert_order(&db, "food-cache", "confirmed");
        let conn = db.conn.lock().unwrap();
        let remote_id = uuid::Uuid::new_v4().to_string();
        for (key, value) in [
            ("organization_id", "food-org"),
            ("branch_id", "food-branch"),
            ("terminal_id", "food-terminal"),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        conn.execute("UPDATE orders SET plugin = 'efood', supabase_id = ?1,
            branch_id = 'food-branch', estimated_time = 30, updated_at = '2026-10-02T16:08:26Z', notes = ?2
            WHERE id = 'food-cache'", params![remote_id, "Πολλά σχόλια 🙂\nδεύτερη γραμμή"]).unwrap();
        let fetched = serde_json::json!([
            {"name":"Waffle","quantity":1,"unit_price":8,"total_price":8,
             "notes":"χωρίς ζάχαρη", "customizations":[{"name":"σοκολάτα","quantity":1}]},
            {"name":"Drink","quantity":1,"unit_price":2,"total_price":2}
        ]);
        assert!(
            persist_fetched_food_order_items(&conn, "food-cache", "wrong-remote", &fetched)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            persist_fetched_food_order_items(&conn, "food-cache", &remote_id, &fetched).unwrap(),
            Some(fetched.clone())
        );
        let stored: (String, String, String, i64, String, f64) = conn
            .query_row(
                "SELECT items, status, sync_status, estimated_time, updated_at, total_amount
             FROM orders WHERE id = 'food-cache'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&stored.0).unwrap(), fetched);
        assert_eq!(
            (
                stored.1.as_str(),
                stored.2.as_str(),
                stored.3,
                stored.4.as_str(),
                stored.5
            ),
            ("confirmed", "pending", 30, "2026-10-02T16:08:26Z", 10.0)
        );
        // A transient empty fetch and a competing nonempty fetch cannot replace
        // the complete local list (which may contain legitimate local edits).
        assert_eq!(
            persist_fetched_food_order_items(
                &conn,
                "food-cache",
                &remote_id,
                &serde_json::json!([])
            )
            .unwrap(),
            Some(fetched.clone())
        );
        let competing = serde_json::json!([{"name":"Other","quantity":1}]);
        assert_eq!(
            persist_fetched_food_order_items(&conn, "food-cache", &remote_id, &competing).unwrap(),
            Some(fetched.clone())
        );
        for incoming in ["[]", "null", "\"[]\"", "[null]"] {
            assert!(preserve_food_items_on_incomplete_snapshot(
                &conn,
                "food-cache",
                Some(incoming.into()),
                None,
                None,
            )
            .unwrap()
            .is_none());
        }
        for (total, status) in [(Some(0.0), None), (None, Some("cancelled"))] {
            assert_eq!(
                preserve_food_items_on_incomplete_snapshot(
                    &conn,
                    "food-cache",
                    Some("[]".into()),
                    total,
                    status,
                )
                .unwrap(),
                Some("[]".into()),
            );
            assert!(preserve_food_items_on_incomplete_snapshot(
                &conn,
                "food-cache",
                Some("null".into()),
                total,
                status,
            )
            .unwrap()
            .is_none());
        }
        conn.execute(
            "UPDATE orders SET plugin = 'pos' WHERE id = 'food-cache'",
            [],
        )
        .unwrap();
        assert_eq!(
            preserve_food_items_on_incomplete_snapshot(
                &conn,
                "food-cache",
                Some("[]".into()),
                None,
                None
            )
            .unwrap(),
            // Ordinary non-zero orders need the same protection as plugin orders.
            None
        );
    }

    #[tokio::test]
    async fn food_item_readiness_authorized_fetch_persists_before_return_and_empty_fetch_keeps_cache(
    ) {
        let db = test_db();
        insert_order(&db, "food-fetch", "confirmed");
        let remote_id = uuid::Uuid::new_v4().to_string();
        {
            let conn = db.conn.lock().unwrap();
            for (key, value) in [
                ("organization_id", "food-org"),
                ("branch_id", "food-branch"),
                ("terminal_id", "food-terminal"),
            ] {
                db::set_setting(&conn, "terminal", key, value).unwrap();
            }
            conn.execute(
                "UPDATE orders SET plugin = 'efood', supabase_id = ?1, branch_id = 'food-branch'
                WHERE id = 'food-fetch'",
                [&remote_id],
            )
            .unwrap();
            // Explicit detail hydration remains available after automatic recovery
            // has exhausted its persisted attempt cap.
            for _ in 0..6 {
                conn.execute("INSERT INTO recovery_action_log (id, action_id, issue_code, entity_id, payload_json)
                    VALUES (?1, 'hydrate_food_print_items', 'food_order_items_pending', 'food-fetch', ?2)",
                    params![uuid::Uuid::new_v4().to_string(), serde_json::json!({"remoteOrderId":remote_id,"version":1}).to_string()]).unwrap();
            }
        }
        let rows = serde_json::json!([
            {"id":"waffle-row", "menu_item_name":"Waffle", "quantity":1, "unit_price":8,
             "total_price":8, "notes":"χωρίς ζάχαρη 🙂", "customizations":[{"name":"σοκολάτα"}]},
            {"id":"drink-row", "menu_item_name":"Drink", "quantity":1, "unit_price":2, "total_price":2}
        ]);
        let empty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fetch = |path: String, params: Vec<(&'static str, String)>| {
            let remote_id = remote_id.clone();
            let rows = rows.clone();
            let empty = empty.clone();
            async move {
                match path.as_str() {
                    "orders" => {
                        assert!(params.contains(&("id", format!("eq.{remote_id}"))));
                        assert!(params.contains(&("organization_id", "eq.food-org".into())));
                        assert!(params.contains(&("branch_id", "eq.food-branch".into())));
                        Ok(
                            serde_json::json!([{"id":remote_id, "organization_id":"food-org",
                            "branch_id":"food-branch", "terminal_id":"food-terminal"}]),
                        )
                    }
                    "order_items" => {
                        assert!(
                            params.contains(&("order_id", format!("eq.{remote_id}"))),
                            "must resolve the local ID to its remote ID"
                        );
                        Ok(if empty.load(std::sync::atomic::Ordering::SeqCst) {
                            serde_json::json!([])
                        } else {
                            rows
                        })
                    }
                    _ => panic!("unexpected network request: {path}"),
                }
            }
        };
        let returned = fetch_order_items_for_local_cache_with(&db, "food-fetch", false, &fetch)
            .await
            .unwrap();
        assert_eq!(returned.as_array().unwrap().len(), 2);
        assert_eq!(returned[0]["notes"], "χωρίς ζάχαρη 🙂");
        assert_eq!(returned[0]["customizations"], rows[0]["customizations"]);
        let stored: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT items FROM orders WHERE id = 'food-fetch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), returned);
        empty.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            fetch_order_items_for_local_cache_with(&db, "food-fetch", false, &fetch)
                .await
                .unwrap(),
            returned
        );
    }

    #[test]
    fn order_create_fiscal_failure_retains_admission_owed() {
        let db = test_db();
        insert_order(&db, "fiscal-owed", "pending");
        let conn = db.conn.lock().unwrap();
        // A missing branch is a real payload/admission failure after commit.
        assert!(
            enqueue_order_creation_fiscal(&conn, "fiscal-owed", &serde_json::json!({})).is_err()
        );
        let retained: i64 = conn.query_row(
            "SELECT COUNT(*) FROM local_settings WHERE setting_category = 'fiscal_admission_owed'
             AND setting_key = 'fiscal-owed' AND json_extract(setting_value, '$.attempts') = 1",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(retained, 1);
    }

    #[tokio::test]
    async fn order_create_fiscal_failure_keeps_checkout_success_and_original_payment() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_manual_twint_terminal(&conn);
            crate::storage::seed_terminal_credential_for_test("terminal_id", "manual-terminal")
                .unwrap();
            conn.execute_batch("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,
                check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency)
                VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier',
                'now',0,'active','pending','now','now','CHF');
                CREATE TRIGGER fail_checkout_fiscal BEFORE INSERT ON parity_sync_queue
                WHEN NEW.module_type='fiscal' BEGIN SELECT RAISE(ABORT, 'test fiscal failure'); END;").unwrap();
        }
        for recovery_writer in [false, true] {
            let request_id = if recovery_writer {
                "owed-recovery-checkout"
            } else {
                "owed-checkout"
            };
            let payload = serde_json::json!({"clientRequestId":request_id,
                "organizationId":"manual-org", "branchId":"manual-branch", "terminalId":"manual-terminal",
                "items":[{"name":"Coffee","quantity":1,"price":10}],"subtotal":10,"totalAmount":10,
                "currency":"CHF","orderType":"takeaway","status":"completed",
                "staffId":"manual-cashier","staffShiftId":"manual-shift",
                "initialPayment":{"method":"cash","amount":10,"currency":"CHF",
                    "staffId":"manual-cashier","staffShiftId":"manual-shift","idempotencyKey":request_id}});
            let response = if recovery_writer {
                crate::unsaved_payments::write_new_order_checkout(
                    &db,
                    &payload,
                    &crate::print::NoopPrintQueueInvalidator,
                )
                .unwrap()
            } else {
                create_order_with_initial_payment(
                    &db,
                    &crate::ecr::DeviceManager::new(),
                    &crate::print::NoopPrintQueueInvalidator,
                    payload,
                    &[],
                )
                .await
                .unwrap()
            };
            assert_eq!(response["success"], true, "{response}");
            let id = response["orderId"].as_str().unwrap();
            let conn = db.conn.lock().unwrap();
            assert!(crate::fiscal::admission_owed::list_owed(&conn, 25)
                .unwrap()
                .contains(&id.to_string()));
            let payment: (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), SUM(amount_cents) FROM order_payments
                WHERE order_id=?1 AND method='cash'",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(payment, (1, 1000));
        }
    }

    #[test]
    fn gift_create_fiscal_handoff_preserves_pending_order_without_a_fiscal_row() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                 id, organization_id, branch_id, items, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'gift-create-original', 'org-gift-create', 'branch-gift-create', '[]', 10.0, 1000,
                 'pending', 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, module_type, status
             ) VALUES (
                 'gift-original-order-sync', 'orders', 'gift-create-original', 'INSERT',
                 '{\"paymentMethod\":\"gift_card\",\"paymentStatus\":\"pending\"}',
                 'org-gift-create', datetime('now'), 'orders', 'pending'
             )",
            [],
        )
        .unwrap();

        for original in [
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending"}),
            serde_json::json!({"payment_method":"gift_card", "payment_status":"pending"}),
            serde_json::json!({"paymentMethod":"gift_card", "payment_method":"gift_card",
                "paymentStatus":"pending", "payment_status":"pending"}),
        ] {
            enqueue_order_creation_fiscal(&conn, "gift-create-original", &original).unwrap();
            enqueue_order_creation_fiscal(&conn, "gift-create-original", &original).unwrap();
        }
        let retained: (String, String, i64) = conn.query_row(
            "SELECT payment_status, sync_status, total_amount_cents FROM orders WHERE id = 'gift-create-original'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(retained, ("pending".into(), "pending".into(), 1000));
        let rows: (i64, i64, i64, i64) = conn.query_row(
            "SELECT
                 (SELECT COUNT(*) FROM parity_sync_queue WHERE module_type = 'fiscal'),
                 (SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'gift-original-order-sync' AND status = 'pending'),
                 (SELECT COUNT(*) FROM order_payments),
                 (SELECT COUNT(*) FROM fiscal_sequence_counters)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(rows, (0, 1, 0, 0));
        assert!(crate::fiscal::admission_owed::list_owed(&conn, 25)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn gift_create_fiscal_handoff_keeps_ordinary_and_noncanonical_enqueue_behavior() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        for (index, payload) in [
            serde_json::json!({"paymentMethod":"cash", "paymentStatus":"pending"}),
            serde_json::json!({"paymentMethod":"card", "paymentStatus":"pending"}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"completed"}),
            serde_json::json!({"paymentMethod":"gift_card"}),
            serde_json::json!({"paymentMethod":"gift_card", "payment_method":"cash", "paymentStatus":"pending"}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending", "payment_status":"completed"}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending", "initialPayment":null}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending", "initial_payment":{}}),
        ].into_iter().enumerate() {
            let order_id = format!("ordinary-create-control-{index}");
            conn.execute(
                "INSERT INTO orders (
                     id, organization_id, branch_id, items, total_amount, total_amount_cents,
                     status, payment_status, sync_status, created_at, updated_at, currency
                 ) VALUES (?1, 'org-gift-control', 'branch-gift-control', '[]', 10.0, 1000,
                     'pending', 'pending', 'pending', datetime('now'), datetime('now'), 'EUR')",
                [&order_id],
            ).unwrap();
            enqueue_order_creation_fiscal(&conn, &order_id, &payload).unwrap();
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE module_type = 'fiscal' AND record_id = ?1",
                [&order_id], |row| row.get(0),
            ).unwrap();
            assert_eq!(count, 1, "ordinary fiscal handoff remains for control {index}");
            assert!(crate::fiscal::admission_owed::list_owed(&conn, 25).unwrap().is_empty());
        }
    }

    #[test]
    fn delivery_driver_assignment_resolves_and_requeues_pending_tip_recipient() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, order_type, total_amount, total_amount_cents,
                 tip_amount, tip_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-driver-tip', 'remote-order-driver-tip', '[]', 'delivery',
                 12.0, 1200, 2.0, 200, 'pending', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert delivery order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents,
                 tip_amount, tip_amount_cents, tip_recipient_role,
                 status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-driver-tip', 'order-driver-tip', 'cash', 12.0, 1200,
                 2.0, 200, 'driver',
                 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert pending driver tip payment");

        let updated = resolve_delivery_tip_recipients_for_assignment(
            &conn,
            "order-driver-tip",
            "driver-1",
            "driver-shift-1",
            "2026-07-23T10:00:00Z",
        )
        .expect("resolve driver tip");
        assert_eq!(updated, 1);

        let (staff_id, shift_id, sync_status, sync_state): (
            Option<String>,
            Option<String>,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT tip_recipient_staff_id, tip_recipient_staff_shift_id,
                        sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'payment-driver-tip'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("load assigned driver tip payment");
        assert_eq!(staff_id.as_deref(), Some("driver-1"));
        assert_eq!(shift_id.as_deref(), Some("driver-shift-1"));
        assert_eq!(sync_status, "pending");
        assert_eq!(sync_state, "pending");

        let queue_data: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = 'payment-driver-tip'",
                [],
                |row| row.get(0),
            )
            .expect("load rebuilt payment sync payload");
        let queue_payload: serde_json::Value =
            serde_json::from_str(&queue_data).expect("parse rebuilt payment sync payload");
        assert_eq!(
            queue_payload
                .get("tipRecipientStaffId")
                .and_then(serde_json::Value::as_str),
            Some("driver-1")
        );
        assert_eq!(
            queue_payload
                .get("tipRecipientStaffShiftId")
                .and_then(serde_json::Value::as_str),
            Some("driver-shift-1")
        );

        let reassigned = resolve_delivery_tip_recipients_for_assignment(
            &conn,
            "order-driver-tip",
            "driver-2",
            "driver-shift-2",
            "2026-07-23T10:15:00Z",
        )
        .expect("reassign driver tip");
        assert_eq!(reassigned, 1);

        let (reassigned_staff_id, reassigned_shift_id): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT tip_recipient_staff_id, tip_recipient_staff_shift_id
                 FROM order_payments
                 WHERE id = 'payment-driver-tip'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("load reassigned driver tip payment");
        assert_eq!(reassigned_staff_id.as_deref(), Some("driver-2"));
        assert_eq!(reassigned_shift_id.as_deref(), Some("driver-shift-2"));

        let reassigned_queue_data: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = 'payment-driver-tip'",
                [],
                |row| row.get(0),
            )
            .expect("load requeued reassigned driver tip");
        let reassigned_queue_payload: serde_json::Value =
            serde_json::from_str(&reassigned_queue_data)
                .expect("parse requeued reassigned driver tip");
        assert_eq!(
            reassigned_queue_payload
                .get("tipRecipientStaffId")
                .and_then(serde_json::Value::as_str),
            Some("driver-2")
        );
        assert_eq!(
            reassigned_queue_payload
                .get("tipRecipientStaffShiftId")
                .and_then(serde_json::Value::as_str),
            Some("driver-shift-2")
        );
    }

    fn insert_order_with_financials(
        db: &db::DbState,
        order_id: &str,
        items_json: &str,
        subtotal: f64,
        total_amount: f64,
        payment_status: &str,
    ) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate cents siblings via Cents::round_half_even.
        let subtotal_cents = Cents::round_half_even(subtotal).as_i64();
        let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
        conn.execute(
            "INSERT INTO orders (
                 id, items, subtotal, subtotal_cents, total_amount, total_amount_cents, status, payment_status,
                 sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, 'completed', ?7, 'pending', datetime('now'), datetime('now')
             )",
            params![order_id, items_json, subtotal, subtotal_cents, total_amount, total_amount_cents, payment_status],
        )
        .unwrap();
    }

    fn insert_payment_adjustment_refund(
        conn: &Connection,
        adjustment_id: &str,
        payment_id: &str,
        order_id: &str,
        amount: f64,
    ) {
        // W4e Step 0: dual-populate amount + amount_cents.
        let amount_cents = Cents::round_half_even(amount).as_i64();
        // An edit settlement refund (Ω12): it lowers the label as well as the
        // money, unlike a customer return.
        conn.execute(
            "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, amount_cents,
                 reason, staff_id, sync_state, adjustment_context, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, 'refund', ?4, ?5,
                 'edit settlement test', NULL, 'pending', 'edit_settlement',
                 datetime('now'), datetime('now')
             )",
            params![adjustment_id, payment_id, order_id, amount, amount_cents],
        )
        .unwrap();
    }

    fn insert_pickup_order_for_conversion(db: &db::DbState, order_id: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (15.0 → 1500).
        conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, subtotal, subtotal_cents, total_amount, total_amount_cents, status, order_type,
                 sync_status, created_at, updated_at
             ) VALUES (
                 ?1, '00001', '[]', 15.0, 1500, 15.0, 1500, 'pending', 'pickup',
                 'synced', datetime('now'), datetime('now')
             )",
            params![order_id],
        )
        .unwrap();
    }

    #[test]
    fn local_transition_validation_allows_completed_to_cancelled() {
        let db = test_db();
        insert_order(&db, "order-completed", "completed");
        let conn = db.conn.lock().unwrap();
        let previous =
            ensure_order_status_transition_allowed(&conn, "order-completed", "cancelled")
                .expect("completed history supports returned-order cancellation");
        assert_eq!(previous, "completed");
        assert!(!can_transition_locally("completed", "ready"));
        assert!(!can_transition_locally("refunded", "cancelled"));
    }

    #[test]
    fn local_transition_validation_allows_delivered_to_cancelled() {
        let db = test_db();
        insert_order(&db, "order-delivered", "delivered");
        let conn = db.conn.lock().unwrap();

        let previous_status =
            ensure_order_status_transition_allowed(&conn, "order-delivered", "cancelled").expect(
                "delivered -> cancelled should be allowed for returned delivery corrections",
            );
        assert_eq!(previous_status, "delivered");
    }

    #[test]
    fn local_transition_validation_allows_same_status_and_aliases() {
        let db = test_db();
        insert_order(&db, "order-same", "confirmed");
        insert_order(&db, "order-alias", "canceled");
        let conn = db.conn.lock().unwrap();

        let same = ensure_order_status_transition_allowed(&conn, "order-same", "confirmed")
            .expect("same status should be idempotent");
        assert_eq!(same, "confirmed");

        let alias = ensure_order_status_transition_allowed(&conn, "order-alias", "pending")
            .expect("cancelled alias should normalize");
        assert_eq!(alias, "cancelled");
        assert!(can_transition_locally("approved", "ready"));
    }

    #[test]
    fn pending_room_charge_cannot_bypass_online_approval_through_generic_status() {
        let db = test_db();
        insert_order(&db, "room-pending", "pending");
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE orders SET ghost_metadata = '{\"kiosk\":{\"paymentMethod\":\"room_charge\"}}' WHERE id = 'room-pending'", []).unwrap();
        let error =
            ensure_order_status_transition_allowed(&conn, "room-pending", "confirmed").unwrap_err();
        assert!(error.starts_with("ROOM_CHARGE_UNAVAILABLE"));
        assert_eq!(
            load_canonical_order_status(&conn, "room-pending").unwrap(),
            "pending"
        );
        assert!(ensure_order_status_transition_with_room_confirmation(
            &conn,
            "room-pending",
            "confirmed",
            true
        )
        .is_ok());
        assert!(ensure_order_status_transition_allowed(&conn, "room-pending", "cancelled").is_ok());
    }

    #[test]
    fn completion_guard_detects_order_without_persisted_payment() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (13.7 → 1370).
            conn.execute(
                "INSERT INTO orders (
                     id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                     sync_status, created_at, updated_at
                 ) VALUES (
                     'order-unpaid-final', 'ORD-guard-1', '[]', 13.7, 1370, 'pending', 'pending',
                     'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .unwrap();
        }

        let conn = db.conn.lock().unwrap();
        let blockers =
            crate::payment_integrity::load_order_payment_blockers(&conn, "order-unpaid-final")
                .expect("blockers should load");

        assert_eq!(blockers.len(), 1);
        assert_eq!(blockers[0].order_number, "ORD-guard-1");
        assert_eq!(blockers[0].reason_code, "no_persisted_payment");

        let response = crate::payment_integrity::build_unsettled_payment_blocker_response(
            "Cannot mark order as completed",
            &blockers,
        );
        assert_eq!(response["success"], false);
        assert_eq!(response["errorCode"], "UNSETTLED_PAYMENT_BLOCKER");
    }

    #[test]
    fn force_retry_inserts_parity_fallback_when_no_actionable_rows_exist() {
        let db = test_db();
        insert_order(&db, "order-history", "completed");

        let result = force_order_sync_retry_inner(&db, "order-history").expect("force retry");
        assert_eq!(
            result,
            ForceOrderSyncRetryResult {
                updated: 0,
                inserted_fallback: true,
                blocked_by_invalid_transition: false,
            }
        );

        let conn = db.conn.lock().unwrap();
        let rows: Vec<(String, String)> = conn
            .prepare(
                "SELECT status, data
                 FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = 'order-history'
                 ORDER BY created_at DESC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "pending");
        assert!(rows[0].1.contains("\"orderId\":\"order-history\""));
    }

    #[test]
    fn force_retry_does_not_insert_fallback_for_invalid_transition_blocker() {
        let db = test_db();
        insert_order(&db, "order-blocked", "cancelled");
        {
            let conn = db.conn.lock().unwrap();
            crate::sync_queue::enqueue_payload_item(
                &conn,
                "orders",
                "order-blocked",
                "UPDATE",
                &serde_json::json!({
                    "orderId": "order-blocked",
                    "status": "cancelled",
                }),
                Some(0),
                Some("orders"),
                Some("server-wins"),
                Some(1),
            )
            .unwrap();
            conn.execute(
                "UPDATE parity_sync_queue
                 SET status = 'failed',
                     attempts = 3,
                     error_message = 'Permanent status update failure: Invalid status transition'
                 WHERE table_name = 'orders'
                   AND record_id = 'order-blocked'",
                [],
            )
            .unwrap();
        }

        let result = force_order_sync_retry_inner(&db, "order-blocked").expect("force retry");
        assert_eq!(
            result,
            ForceOrderSyncRetryResult {
                updated: 0,
                inserted_fallback: false,
                blocked_by_invalid_transition: true,
            }
        );

        let conn = db.conn.lock().unwrap();
        let queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = 'order-blocked'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let failed_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-blocked'
                   AND status = 'failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(queue_count, 1);
        assert_eq!(failed_count, 1);
    }

    #[test]
    fn enqueue_or_refresh_driver_earning_sync_row_replaces_stale_unsynced_rows() {
        for stale_status in ["pending", "failed", "conflict"] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();

            crate::sync_queue::enqueue_payload_item(
                &conn,
                "driver_earnings",
                "earning-1",
                "INSERT",
                &serde_json::json!({ "order_id": "order-old" }),
                Some(1),
                Some("financial"),
                Some("manual"),
                Some(1),
            )
            .unwrap();
            conn.execute(
                "UPDATE parity_sync_queue
                 SET status = ?1,
                     attempts = 3,
                     error_message = 'Parent shift not yet synced'
                 WHERE table_name = 'driver_earnings'
                   AND record_id = 'earning-1'",
                rusqlite::params![stale_status],
            )
            .unwrap();

            let payload = serde_json::json!({
                "id": "earning-1",
                "driver_id": "driver-1",
                "staff_shift_id": "shift-new",
                "order_id": "order-new"
            });

            order_ownership::enqueue_or_refresh_driver_earning_sync_row(
                &conn,
                "earning-1",
                &payload,
            )
            .expect("refresh driver earning queue row");

            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM parity_sync_queue
                     WHERE table_name = 'driver_earnings'
                       AND record_id = 'earning-1'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);

            let (status, retry_count, last_error, payload_text): (
                String,
                i64,
                Option<String>,
                String,
            ) = conn
                .query_row(
                    "SELECT status, attempts, error_message, data
                     FROM parity_sync_queue
                     WHERE table_name = 'driver_earnings'
                       AND record_id = 'earning-1'
                     LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();

            assert_eq!(status, "pending");
            assert_eq!(retry_count, 0);
            assert_eq!(last_error, None);
            assert!(payload_text.contains("\"order_id\":\"order-new\""));
            assert!(payload_text.contains("\"staff_shift_id\":\"shift-new\""));
        }
    }

    #[test]
    fn derive_next_order_totals_preserves_non_item_offsets() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-edit-offsets",
            r#"[{"name":"Crepe","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
            10.0,
            12.5,
            "paid",
        );

        let conn = db.conn.lock().unwrap();
        let (next_total, next_subtotal) = derive_next_order_totals(
            &conn,
            "order-edit-offsets",
            &[serde_json::json!({
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 8.0,
                "total_price": 8.0
            })],
        )
        .expect("next totals");

        assert!((next_total - 10.5).abs() < 0.001);
        assert!((next_subtotal - 8.0).abs() < 0.001);
    }

    #[test]
    fn resolve_edit_settlement_totals_honors_financial_payload() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-delivery-reprice",
            r#"[{"name":"Crepe","quantity":1,"unit_price":12.8,"total_price":12.8}]"#,
            12.0,
            12.0,
            "paid",
        );

        let payload = OrderEditSettlementPayload {
            client_event_id: None,
            expected_version: None,
            expected_local_version: None,
            order_id: "order-delivery-reprice".to_string(),
            items: vec![serde_json::json!({
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 12.8,
                "total_price": 12.8
            })],
            order_notes: None,
            order_updates: None,
            financials: Some(EditSettlementFinancialsPayload {
                total_amount: Some(12.8),
                subtotal: Some(12.8),
                tax_amount: Some(0.0),
                delivery_fee: Some(0.0),
                ..Default::default()
            }),
        };

        let conn = db.conn.lock().unwrap();
        let (derived_total, _) =
            derive_next_order_totals(&conn, "order-delivery-reprice", &payload.items)
                .expect("derived totals");
        let (next_total, next_subtotal) =
            resolve_edit_settlement_totals(&conn, "order-delivery-reprice", &payload)
                .expect("resolved totals");

        assert!((derived_total - 12.0).abs() < 0.001);
        assert!((next_total - 12.8).abs() < 0.001);
        assert!((next_subtotal - 12.8).abs() < 0.001);
    }

    #[test]
    fn refresh_order_payment_snapshot_marks_edit_increase_as_partial() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-edit-partial",
            r#"[{"name":"Toast","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
            10.0,
            10.0,
            "paid",
        );

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (10.0 → 1000).
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-edit-partial', 'order-edit-partial', 'cash', 10.0, 1000, 'completed',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        // W4e Step 0: dual-populate (12.0 → 1200).
        conn.execute(
            "UPDATE orders
             SET total_amount = 12.0,
                 total_amount_cents = 1200,
                 subtotal = 12.0,
                 subtotal_cents = 1200,
                 updated_at = datetime('now')
             WHERE id = 'order-edit-partial'",
            [],
        )
        .unwrap();

        let (payment_status, payment_method, total_paid) =
            refresh_order_payment_snapshot(&conn, "order-edit-partial", "2026-03-20T12:00:00Z")
                .expect("refresh payment snapshot");

        assert_eq!(payment_status, "partially_paid");
        // W6: with one completed cash row, derive_payment_method returns
        // "cash" (not "split"). The old `has_item_assignments` / sticky
        // stored-column logic that wrote "split" for partial states is
        // gone; partial-vs-paid now lives purely in `payment_status`.
        assert_eq!(payment_method, "cash");
        assert!((total_paid - 10.0).abs() < 0.001);
    }

    #[test]
    fn payment_principal_tip_edit_preview_and_snapshot_do_not_invent_missing_money() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "tip-edit",
            r#"[{"name":"Coffee","quantity":1,"unit_price":12,"total_price":12}]"#,
            12.0,
            12.0,
            "paid",
        );
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,created_at,updated_at) VALUES ('tip-edit-payment','tip-edit','cash',14,1400,8,800,'completed','now','now')",[]).unwrap();
        let coverage = capture_proven_payment_coverage(&conn, "tip-edit").unwrap();
        assert_eq!(
            coverage.missing_cents, 0,
            "Known receipt tips must not manufacture missing historical money"
        );
        let payload = OrderEditSettlementPayload {
            client_event_id: None,
            expected_version: None,
            expected_local_version: None,
            order_id: "tip-edit".into(),
            items: vec![
                serde_json::json!({"name":"Coffee","quantity":1,"unit_price":12,"total_price":12}),
            ],
            order_notes: None,
            order_updates: None,
            financials: None,
        };
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["paidTotal"], 6.0);
        // Fix 7: an unchanged total causes no difference; the partly covered
        // principal stays open for the ordinary payment flow.
        assert_eq!(preview["requiredAction"], "none");
        let snapshot =
            refresh_order_payment_snapshot_with_coverage(&conn, "tip-edit", "now", &coverage)
                .unwrap();
        assert_eq!(snapshot.status, "partially_paid");
        assert_eq!(snapshot.ledger_paid, 6.0);
        assert_eq!(
            payments::load_net_paid_for_order(&conn, "tip-edit").unwrap(),
            14.0
        );
    }

    /// Tip-inclusive coverage (06/10/2026): a desktop checkout's 2.00 tip is
    /// inside its 22.00 total and on its 22.00 receipt. Editing the paid order
    /// without changing its money asked to collect the tip again (1.4.122).
    #[test]
    fn tip_inside_total_edit_preview_asks_for_nothing() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "tip-inside-edit",
            r#"[{"name":"Coffee","quantity":1,"unit_price":20,"total_price":20}]"#,
            20.0,
            22.0,
            "paid",
        );
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET tip_amount=2,tip_amount_cents=200 WHERE id='tip-inside-edit'",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,created_at,updated_at) VALUES ('tip-inside-edit-payment','tip-inside-edit','cash',22,2200,2,200,'completed','now','now')",[]).unwrap();
        let payload = OrderEditSettlementPayload {
            client_event_id: None,
            expected_version: None,
            expected_local_version: None,
            order_id: "tip-inside-edit".into(),
            items: vec![
                serde_json::json!({"name":"Coffee","quantity":1,"unit_price":20,"total_price":20}),
            ],
            order_notes: None,
            order_updates: None,
            financials: None,
        };
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["nextTotal"], 22.0);
        assert_eq!(preview["paidTotal"], 22.0);
        assert_eq!(preview["ledgerPaidTotal"], 22.0);
        assert_eq!(preview["requiredAction"], "none");
        let coverage = capture_proven_payment_coverage(&conn, "tip-inside-edit").unwrap();
        let snapshot = refresh_order_payment_snapshot_with_coverage(
            &conn,
            "tip-inside-edit",
            "now",
            &coverage,
        )
        .unwrap();
        assert_eq!(snapshot.status, "paid");
    }

    #[test]
    fn determine_edit_settlement_required_action_selects_collect_refund_and_none() {
        assert_eq!(
            determine_edit_settlement_required_action(5.0, 6.9),
            "collect"
        );
        assert_eq!(
            determine_edit_settlement_required_action(7.4, 6.9),
            "refund"
        );
        assert_eq!(determine_edit_settlement_required_action(6.9, 6.9), "none");
    }

    #[test]
    fn determine_edit_settlement_required_action_unpaid_orders_never_settle() {
        // Unpaid/pending order (no payment applied): a no-op edit keeps the same
        // total and a real edit changes it — neither may force collect/refund.
        // This is the live #00014 defect: a no-op edit on an €18.50 unpaid pickup
        // order opened an Extra Payment prompt for the full amount.
        assert_eq!(determine_edit_settlement_required_action(0.0, 18.5), "none");
        assert_eq!(determine_edit_settlement_required_action(0.0, 0.0), "none");
        assert_eq!(determine_edit_settlement_required_action(0.0, 25.0), "none");
        // Boundary: a residual cent of paid total is still treated as unpaid.
        assert_eq!(
            determine_edit_settlement_required_action(0.01, 18.5),
            "none"
        );
        // Partially paid still collects the remaining delta as before.
        assert_eq!(
            determine_edit_settlement_required_action(5.0, 18.5),
            "collect"
        );
    }

    #[test]
    fn resolve_stale_unsynced_overpay_payments_for_order_voids_unsynced_payment_after_total_drop() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-edit-stale",
            r#"[{"name":"Toast","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
            10.0,
            10.0,
            "partially_paid",
        );

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (7.4 → 740).
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-edit-stale', 'order-edit-stale', 'cash', 7.4, 740, 'completed',
                 'failed', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-edit-stale', 'payments', 'payment-edit-stale', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-edit-stale-compat', 'order_payments', 'payment-edit-stale', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();

        update_order_items_in_connection(
            &conn,
            "order-edit-stale",
            &[serde_json::json!({
                "name": "Toast",
                "quantity": 1,
                "unit_price": 6.9,
                "total_price": 6.9
            })],
            None,
            6.9,
            6.9,
            "2026-03-28T10:00:00Z",
        )
        .unwrap();

        let resolved_ids = resolve_stale_unsynced_overpay_payments_for_order(
            &conn,
            "order-edit-stale",
            "2026-03-28T10:00:00Z",
        )
        .expect("resolve stale payment rows");
        assert_eq!(resolved_ids, vec!["payment-edit-stale".to_string()]);

        let (status, sync_status, sync_state): (String, String, String) = conn
            .query_row(
                "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'payment-edit-stale'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "voided");
        assert_eq!(sync_status, "synced");
        assert_eq!(sync_state, "applied");

        let remaining_queue_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE record_id = 'payment-edit-stale'
                   AND table_name IN ('payments', 'order_payments')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_queue_rows, 0);

        let (payment_status, payment_method, total_paid) =
            refresh_order_payment_snapshot(&conn, "order-edit-stale", "2026-03-28T10:00:00Z")
                .expect("refresh payment snapshot after stale cleanup");
        assert_eq!(payment_status, "pending");
        assert_eq!(payment_method, "pending");
        assert!(total_paid.abs() < 0.001);
    }

    #[test]
    fn edit_settlement_refund_action_skips_stale_overpay_auto_void() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-edit-refund-pending-payment",
            r#"[
                {"name":"Gianniotiki","quantity":2,"unit_price":6.9,"total_price":13.8},
                {"name":"Crepe","quantity":1,"unit_price":5.9,"total_price":5.9},
                {"name":"Crepe","quantity":1,"unit_price":5.6,"total_price":5.6}
            ]"#,
            25.3,
            25.3,
            "paid",
        );

        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (
                 'payment-edit-refund-pending', 'order-edit-refund-pending-payment',
                 'cash', 25.3, 2530, 'completed', 'pending', 'pending',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();

        update_order_items_in_connection(
            &conn,
            "order-edit-refund-pending-payment",
            &[
                serde_json::json!({
                    "name": "Gianniotiki",
                    "quantity": 1,
                    "unit_price": 6.9,
                    "total_price": 6.9
                }),
                serde_json::json!({
                    "name": "Baguette",
                    "quantity": 1,
                    "unit_price": 5.9,
                    "total_price": 5.9
                }),
                serde_json::json!({
                    "name": "Crepe",
                    "quantity": 1,
                    "unit_price": 5.9,
                    "total_price": 5.9
                }),
                serde_json::json!({
                    "name": "Crepe",
                    "quantity": 1,
                    "unit_price": 5.6,
                    "total_price": 5.6
                }),
            ],
            None,
            24.3,
            24.3,
            "2026-05-19T00:27:00Z",
        )
        .unwrap();

        let action = EditSettlementActionPayload::Refund {
            refunds: vec![EditSettlementRefundPayload {
                payment_id: "payment-edit-refund-pending".to_string(),
                amount: 1.0,
                reason: "Edit settlement refund".to_string(),
                refund_method: Some("cash".to_string()),
                cash_handler: Some("cashier_drawer".to_string()),
                staff_id: None,
                staff_shift_id: None,
            }],
        };
        let stale_payment_ids = if should_resolve_stale_overpay_payments_before_edit_action(&action)
        {
            resolve_stale_unsynced_overpay_payments_for_order(
                &conn,
                "order-edit-refund-pending-payment",
                "2026-05-19T00:27:00Z",
            )
            .unwrap()
        } else {
            Vec::new()
        };

        assert!(
            stale_payment_ids.is_empty(),
            "refund settlement must preserve the parent payment so the refund can attach to it"
        );
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = 'payment-edit-refund-pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "completed");

        let paid_total =
            load_net_paid_for_order(&conn, "order-edit-refund-pending-payment").unwrap();
        assert!((paid_total - 25.3).abs() < 0.001);
    }

    #[test]
    fn load_net_paid_for_order_subtracts_prior_refunds() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-net-paid",
            r#"[{"name":"Crepe","quantity":1,"unit_price":12.8,"total_price":12.8}]"#,
            12.8,
            12.8,
            "paid",
        );

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (12.8 → 1280).
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-net-paid', 'order-net-paid', 'card', 12.8, 1280, 'completed',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        insert_payment_adjustment_refund(
            &conn,
            "adjustment-net-paid",
            "payment-net-paid",
            "order-net-paid",
            10.9,
        );

        let completed_payments =
            list_completed_payments_for_edit(&conn, "order-net-paid").expect("completed payments");
        assert_eq!(completed_payments.len(), 1);
        let remaining_refundable = completed_payments[0]
            .get("remainingRefundable")
            .and_then(serde_json::Value::as_f64)
            .expect("remaining refundable");
        assert!((remaining_refundable - 1.9).abs() < 0.001);

        let net_paid = load_net_paid_for_order(&conn, "order-net-paid").expect("net paid");
        assert!((net_paid - 1.9).abs() < 0.001);
    }

    // Same-method edit deltas must keep presenting as that method; only
    // mixed-method rows collapse to "split". The test below covers the
    // genuine cash+card case.

    #[test]
    fn refresh_order_payment_snapshot_flags_split_when_methods_actually_differ() {
        // Complementary test: if the two completed payments use different
        // methods (e.g. €10 cash + €2 card), the card SHOULD render the
        // split presentation. This keeps the genuine split flow intact.
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-delta-mixed",
            r#"[{"name":"Crepe","quantity":1,"unit_price":12.0,"total_price":12.0}]"#,
            12.0,
            12.0,
            "paid",
        );

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (10.0 → 1000, 2.0 → 200).
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-mixed-1', 'order-delta-mixed', 'cash', 10.0, 1000, 'completed',
                 datetime('now', '-1 minute'), datetime('now', '-1 minute')
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-mixed-2', 'order-delta-mixed', 'card', 2.0, 200, 'completed',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();

        let (payment_status, payment_method, _total_paid) =
            refresh_order_payment_snapshot(&conn, "order-delta-mixed", "2026-04-22T14:30:00Z")
                .expect("refresh payment snapshot");

        assert_eq!(payment_status, "paid");
        assert_eq!(
            payment_method, "split",
            "mixed methods must still render as split"
        );
    }

    #[test]
    fn refresh_order_payment_snapshot_uses_net_paid_after_prior_refunds() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-edit-refunded",
            r#"[{"name":"Crepe","quantity":1,"unit_price":4.7,"total_price":4.7}]"#,
            4.7,
            4.7,
            "paid",
        );

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (12.8 → 1280).
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-edit-refunded', 'order-edit-refunded', 'card', 12.8, 1280, 'completed',
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        insert_payment_adjustment_refund(
            &conn,
            "adjustment-edit-refunded",
            "payment-edit-refunded",
            "order-edit-refunded",
            10.9,
        );

        let (payment_status, payment_method, total_paid) =
            refresh_order_payment_snapshot(&conn, "order-edit-refunded", "2026-03-24T16:55:00Z")
                .expect("refresh payment snapshot");

        assert_eq!(payment_status, "partially_paid");
        // W6: one completed card row + refund adjustment → derive
        // returns "card" (the sole method actually on file). The
        // partial state is signaled by `payment_status`, not by the
        // method label.
        assert_eq!(payment_method, "card");
        assert!((total_paid - 1.9).abs() < 0.001);
    }

    #[test]
    fn order_update_financials_flow_voids_stale_unsynced_payment_after_total_drop() {
        let db = test_db();
        insert_order_with_financials(
            &db,
            "order-financial-drop",
            r#"[{"name":"Toast","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
            10.0,
            10.0,
            "partially_paid",
        );

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (7.4 → 740).
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-financial-drop', 'order-financial-drop', 'cash', 7.4, 740, 'completed',
                 'failed', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-financial-drop', 'payments', 'payment-financial-drop', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-financial-drop-compat', 'order_payments', 'payment-financial-drop', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();

        let now = "2026-04-16T09:39:05Z";
        // W4e Step 0: dual-populate the financial-drop UPDATE — the seed
        // wrote total_amount_cents=1000 (from 10.0); after this UPDATE
        // production reads must see 690 (from 6.9), so we also write
        // total_amount_cents=690 here. Without this, production's
        // COALESCE-with-real shim prefers the stale 1000 and the
        // overpay-stale detector fails to flag the 7.4 payment.
        conn.execute(
            "UPDATE orders
             SET total_amount = 6.9,
                 total_amount_cents = 690,
                 subtotal = 6.9,
                 subtotal_cents = 690,
                 discount_amount = 0,
                 discount_amount_cents = 0,
                 discount_percentage = 0,
                 tax_amount = 0,
                 tax_amount_cents = 0,
                 delivery_fee = 0,
                 delivery_fee_cents = 0,
                 tip_amount = 0,
                 tip_amount_cents = 0,
                 sync_status = 'pending',
                 updated_at = ?2
             WHERE id = ?1",
            rusqlite::params!["order-financial-drop", now],
        )
        .unwrap();

        let stale_payment_ids =
            resolve_stale_unsynced_overpay_payments_for_order(&conn, "order-financial-drop", now)
                .expect("void stale payment during financial update");
        let (payment_status, payment_method, paid_total) =
            refresh_order_payment_snapshot(&conn, "order-financial-drop", now)
                .expect("refresh payment snapshot");
        enqueue_order_sync_payload(
            &conn,
            "order-financial-drop",
            &serde_json::json!({
                "orderId": "order-financial-drop",
                "totalAmount": 6.9,
                "subtotal": 6.9,
                "discountAmount": 0.0,
                "discountPercentage": 0.0,
                "taxAmount": 0.0,
                "deliveryFee": 0.0,
                "tipAmount": 0.0,
                "paymentStatus": payment_status,
                "paymentMethod": payment_method,
            }),
        )
        .expect("enqueue order financial sync");

        assert_eq!(
            stale_payment_ids,
            vec!["payment-financial-drop".to_string()]
        );
        assert_eq!(payment_status, "pending");
        assert_eq!(payment_method, "pending");
        assert!(paid_total.abs() < 0.001);

        let (payment_row_status, payment_row_sync_status, payment_row_sync_state): (
            String,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'payment-financial-drop'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(payment_row_status, "voided");
        assert_eq!(payment_row_sync_status, "synced");
        assert_eq!(payment_row_sync_state, "applied");
    }

    #[test]
    fn converting_a_pickup_to_delivery_adds_the_13_percent_delivery_line_to_its_vat() {
        let db = test_db();
        insert_pickup_order_for_conversion(&db, "order-convert-vat");
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE orders SET items = ?1, tax_amount = 2.9, tax_amount_cents = 290
                 WHERE id = 'order-convert-vat'",
                params![serde_json::json!([
                    {"name": "Crepe", "quantity": 1, "unit_price": 15.0, "total_price": 15.0}
                ])
                .to_string()],
            )
            .unwrap();
        }
        convert_pickup_order_to_delivery_inner(
            &db,
            PickupToDeliveryConversionPayload {
                order_id: "order-convert-vat".into(),
                customer_id: None,
                customer_name: "Alice".into(),
                customer_phone: "123456".into(),
                customer_email: None,
                delivery_address: "Main St 42".into(),
                delivery_address_id: None,
                delivery_city: None,
                delivery_postal_code: None,
                delivery_floor: None,
                delivery_notes: None,
                name_on_ringer: None,
                delivery_latitude: None,
                delivery_longitude: None,
                delivery_address_fingerprint: None,
                delivery_zone_id: None,
                delivery_fee: 4.0,
                total_amount: 19.0,
            },
        )
        .expect("convert pickup order to delivery");
        let conn = db.conn.lock().unwrap();
        let (tax, cents, total): (f64, i64, f64) = conn
            .query_row(
                "SELECT tax_amount, tax_amount_cents, total_amount FROM orders WHERE id = 'order-convert-vat'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        // 15.00 at 24% (2.90) and the 4.00 fee at 13% (0.46); the total is
        // what the cashier converted to.
        assert_eq!((tax, cents, total), (3.36, 336, 19.0));
    }

    #[test]
    fn convert_pickup_order_to_delivery_updates_order_and_enqueues_single_sync_row() {
        let db = test_db();
        insert_pickup_order_for_conversion(&db, "order-convert");

        let (order_id, order_json) = convert_pickup_order_to_delivery_inner(
            &db,
            PickupToDeliveryConversionPayload {
                order_id: "order-convert".into(),
                customer_id: Some("customer-1".into()),
                customer_name: "Alice".into(),
                customer_phone: "123456".into(),
                customer_email: Some("alice@example.com".into()),
                delivery_address: "Main St 42".into(),
                delivery_address_id: None,
                delivery_city: Some("Athens".into()),
                delivery_postal_code: Some("10558".into()),
                delivery_floor: Some("3".into()),
                delivery_notes: Some("Side door".into()),
                name_on_ringer: Some("Alice".into()),
                delivery_latitude: None,
                delivery_longitude: None,
                delivery_address_fingerprint: None,
                delivery_zone_id: None,
                delivery_fee: 4.0,
                total_amount: 19.0,
            },
        )
        .expect("convert pickup order to delivery");

        assert_eq!(order_id, "order-convert");
        assert_eq!(
            order_json.get("orderType").and_then(|value| value.as_str()),
            Some("delivery")
        );
        assert_eq!(
            order_json
                .get("customerId")
                .and_then(|value| value.as_str()),
            Some("customer-1")
        );
        assert_eq!(
            order_json
                .get("deliveryAddress")
                .and_then(|value| value.as_str()),
            Some("Main St 42")
        );
        assert_eq!(
            order_json
                .get("deliveryCity")
                .and_then(|value| value.as_str()),
            Some("Athens")
        );
        assert_eq!(
            order_json
                .get("deliveryFloor")
                .and_then(|value| value.as_str()),
            Some("3")
        );

        let conn = db.conn.lock().unwrap();
        let (
            order_type,
            customer_id,
            delivery_address,
            delivery_city,
            delivery_floor,
            delivery_fee,
            total_amount,
            sync_status,
        ): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            f64,
            f64,
            String,
        ) = conn
            .query_row(
                "SELECT
                     order_type,
                     customer_id,
                     delivery_address,
                     delivery_city,
                     delivery_floor,
                     delivery_fee,
                     total_amount,
                     sync_status
                 FROM orders
                 WHERE id = 'order-convert'",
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
            .unwrap();

        assert_eq!(order_type, "delivery");
        assert_eq!(customer_id.as_deref(), Some("customer-1"));
        assert_eq!(delivery_address.as_deref(), Some("Main St 42"));
        assert_eq!(delivery_city.as_deref(), Some("Athens"));
        assert_eq!(delivery_floor.as_deref(), Some("3"));
        assert!((delivery_fee - 4.0).abs() < 0.001);
        assert!((total_amount - 19.0).abs() < 0.001);
        assert_eq!(sync_status, "pending");

        let (queue_count, payload_text): (i64, Option<String>) = conn
            .query_row(
                "SELECT COUNT(*), MIN(data)
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-convert'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        assert_eq!(queue_count, 1);
        let payload_text = payload_text.expect("queued parity payload");
        assert!(payload_text.contains("\"customerId\":\"customer-1\""));
        assert!(payload_text.contains("\"orderType\":\"delivery\""));
    }

    #[test]
    fn invalid_pickup_to_delivery_payload_does_not_mutate_order() {
        let db = test_db();
        insert_pickup_order_for_conversion(&db, "order-unchanged");

        let err = parse_pickup_to_delivery_conversion_payload(Some(serde_json::json!({
            "orderId": "order-unchanged",
            "customerName": "Alice",
            "customerPhone": "123456",
            "deliveryAddress": "Main St 42",
            "deliveryFee": -1,
            "totalAmount": 19.0
        })))
        .expect_err("negative delivery fee should be rejected");
        assert!(err.contains("Invalid deliveryFee"));

        let conn = db.conn.lock().unwrap();
        let (order_type, total_amount, queue_count): (String, f64, i64) = conn
            .query_row(
                "SELECT
                     order_type,
                     total_amount,
                     (SELECT COUNT(*) FROM sync_queue WHERE entity_type = 'order' AND entity_id = 'order-unchanged')
                 FROM orders
                 WHERE id = 'order-unchanged'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();

        assert_eq!(order_type, "pickup");
        assert!((total_amount - 15.0).abs() < 0.001);
        assert_eq!(queue_count, 0);
    }
}

/// Field incident 29/09/2026 (Le Petit Paris, Android POS 1.0.12; the same
/// path existed on the desktop): two card-paid orders had no local payment
/// row, an item edit recomputed the payment status from the local ledger
/// alone, downgraded `paid` to `pending` and pushed it. These pin the desktop
/// counterpart of the fix: never downgrade a paid order because the local
/// ledger lacks rows, restore the rows from the server first, never push a
/// local `pending` nobody set, and still honour an explicit void.
#[cfg(test)]
mod paid_edit_ledger_tests {
    use super::*;
    fn retained_edit_after_pull_fixture(
        conn: &Connection,
    ) -> (Value, OrderUpdateItemsPayload, String) {
        let mut request = journaled_edit_fixture(conn, false);
        request["items"].as_array_mut().unwrap().pop();
        let mut original = serde_json::json!({"id":"remote-edit","status":"pending","expected_version":1,"items":request["items"]});
        original["client_event_id"] = request["client_event_id"].clone();
        crate::table_session_cache::item_edit_attempt(conn, "legacy-edit", &mut original).unwrap();
        let raw = conn
            .query_row(
                "SELECT request_json FROM table_attempt_recovery_v1",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
        conn.execute(
            "UPDATE table_attempt_recovery_v1 SET status='conflict',generation=1",
            [],
        )
        .unwrap();
        conn.execute("UPDATE orders SET version=2,remote_version=2,sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
        let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
        (request, payload, raw)
    }

    #[test]
    fn retained_edit_ack_does_not_start_a_metadata_preflight_after_canonical_pull() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let (_, payload, _) = retained_edit_after_pull_fixture(&conn);
        assert_eq!(
            metadata_item_edit_candidate(&conn, &payload).unwrap(),
            None,
            "the original item edit owns recovery before metadata classification"
        );
    }

    #[test]
    fn retained_edit_ack_does_not_become_a_new_header_edit_after_canonical_pull() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let (request, payload, raw) = retained_edit_after_pull_fixture(&conn);
        assert_eq!(
            try_metadata_only_item_edit(&conn, &payload, &request, None)
                .expect("original recovery must bypass current-version metadata checks"),
            None
        );
        assert_eq!(
            conn.query_row(
                "SELECT request_json FROM table_attempt_recovery_v1",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            raw
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='orders'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='order_header_edit'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    use crate::db;
    use rusqlite::{params, Connection};

    fn journaled_edit_fixture(conn: &Connection, legacy: bool) -> Value {
        for (category, key, value) in [
            ("terminal", "organization_id", "edit-org"),
            ("terminal", "branch_id", "edit-branch"),
            (
                "terminal",
                "terminal_id",
                "11111111-1111-4111-8111-111111111111",
            ),
            ("restaurant", "store_currency_branch_id", "edit-branch"),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            db::set_setting(conn, category, key, value).unwrap();
        }
        seed_order(conn, "legacy-edit", 6.0, "paid", Some("remote-edit"));
        conn.execute("UPDATE orders SET items=?1 WHERE id='legacy-edit'",[serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":6,"total_price":6}]).to_string()]).unwrap();
        conn.execute("UPDATE orders SET organization_id='edit-org',branch_id='edit-branch',terminal_id='11111111-1111-4111-8111-111111111111',status='pending',order_type='pickup',version=1,remote_version=1,staff_shift_id='edit-shift' WHERE id='legacy-edit'",[]).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,transaction_ref,created_at,updated_at) VALUES('original-six','legacy-edit','card',6,600,'EUR','completed','synced','applied','manual','CASH-123','now','now')",[]).unwrap();
        conn.execute("UPDATE order_payments SET remote_payment_id='33333333-3333-4333-8333-333333333333' WHERE id='original-six'",[]).unwrap();
        let currency = if legacy { None } else { Some("EUR") };
        conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at) VALUES('edit-shift','cashier','cashier','edit-branch','11111111-1111-4111-8111-111111111111','now','active','pending',?1,'now','now')",[currency]).unwrap();
        conn.execute("INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,currency,opened_at,created_at,updated_at) VALUES('edit-drawer','edit-shift','cashier','edit-branch','11111111-1111-4111-8111-111111111111',0,0,?1,'now','now','now')",[currency]).unwrap();
        serde_json::json!({"orderId":"legacy-edit","client_event_id":"edit-event","expected_version":1,
            "items":[{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":6,"total_price":6},{"name":"Added","quantity":1,"unit_price":4.5,"total_price":4.5}],
            "action":{"type":"collect","payments":[{"method":"cash","amount":4.5,"paymentOrigin":"manual","collectedBy":"cashier_drawer"}]}})
    }

    fn run_journaled_edit(conn: &Connection, request: &Value) -> Result<Value, String> {
        let (payload, action) = parse_order_edit_settlement_apply_payload(Some(request.clone()))?;
        apply_journaled_edit_settlement(
            conn,
            "legacy-edit",
            &payload,
            action,
            request,
            "2026-10-05T14:00:00Z",
        )
    }

    #[test]
    fn journaled_unclassified_edit_refusal_retains_its_hash_without_raw_detail() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let response = crate::edit_settlement_recovery::run(
            &conn,
            "legacy-edit",
            &request,
            |_| Ok(()),
            |_| Err("unexpected PRIVATE_CANARY".into()),
        )
        .unwrap();
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "EDIT_LOCAL_OPERATION_FAILED");
        assert_eq!(response["edit_detail_hash"], "8a6637f2");
        assert!(!response.to_string().contains("PRIVATE_CANARY"));
        let journal = crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
            .unwrap()
            .unwrap();
        assert_eq!(journal["response"]["edit_detail_hash"], "8a6637f2");
    }

    #[test]
    fn journaled_edit_storage_constraint_has_a_specific_code_and_rolls_back() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        conn.execute_batch(
            "CREATE TRIGGER edit_payment_storage_refusal BEFORE INSERT ON order_payments
            BEGIN SELECT RAISE(ABORT, 'PRIVATE_CANARY'); END;",
        )
        .unwrap();
        let response = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "EDIT_LOCAL_STORAGE_CONSTRAINT");
        assert!(response.get("edit_detail_hash").is_none());
        assert!(!response.to_string().contains("PRIVATE_CANARY"));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                [],
                |row| row.get::<_, f64>(0)
            )
            .unwrap(),
            6.0
        );
        assert!(crate::edit_settlement_recovery::proven_not_applied(
            &conn,
            "legacy-edit",
            "edit-event"
        )
        .unwrap());
    }

    fn nine_twenty_edit_collect_fixture(conn: &Connection) -> Value {
        let mut request = journaled_edit_fixture(conn, false);
        let original = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":9.2,"total_price":9.2}]);
        conn.execute("UPDATE orders SET total_amount=9.2,total_amount_cents=920,subtotal=9.2,items=?1 WHERE id='legacy-edit'", [original.to_string()]).unwrap();
        conn.execute(
            "UPDATE order_payments SET amount=9.2,amount_cents=920 WHERE id='original-six'",
            [],
        )
        .unwrap();
        request["items"] = original;
        request["items"].as_array_mut().unwrap().push(
            serde_json::json!({"name":"Added","quantity":1,"unit_price":1.9,"total_price":1.9}),
        );
        request["action"]["payments"][0]["amount"] = serde_json::json!(1.9000000000000004);
        request
    }

    #[test]
    fn edit_preview_exposes_required_collect_cents_for_nine_twenty_to_eleven_ten() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = nine_twenty_edit_collect_fixture(&conn);
        let payload = parse_order_edit_settlement_preview_payload(Some(request)).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["requiredAction"], "collect");
        assert_eq!(preview["requiredCollectCents"], 190);
        assert_eq!(preview["requiredRefundCents"], 0);
    }

    #[test]
    fn edit_preview_returns_zero_required_cents_for_no_money_action() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"].as_array_mut().unwrap().truncate(1);
        request["action"] = serde_json::json!({"type":"none"});
        let payload = parse_order_edit_settlement_preview_payload(Some(request)).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["requiredAction"], "none");
        assert_eq!(preview["requiredCollectCents"], 0);
        assert_eq!(preview["requiredRefundCents"], 0);
    }

    #[test]
    fn journaled_edit_collect_normalizes_float_tail_in_ledger_and_settlement_envelope() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = nine_twenty_edit_collect_fixture(&conn);
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        let stored: (f64, i64) = conn.query_row(
            "SELECT amount,amount_cents FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(stored, (1.9, 190));
        let push = queued_order_push(&conn, "legacy-edit");
        assert_eq!(
            push["settlement_context"]["payments"][0]["amount_cents"],
            190
        );
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn journaled_edit_refund_normalizes_float_tail_in_ledger_and_settlement_envelope() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"] = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":5.7,"total_price":5.7}]);
        request["action"] = serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":0.1 + 0.2,"reason":"Correction","refundMethod":"card"}]});
        let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["requiredAction"], "refund");
        assert_eq!(preview["requiredCollectCents"], 0);
        assert_eq!(preview["requiredRefundCents"], 30);
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        let stored: (f64, i64) = conn.query_row(
            "SELECT amount,amount_cents FROM payment_adjustments WHERE idempotency_key='edit:edit-event:refund:0'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(stored, (0.3, 30));
        let push = queued_order_push(&conn, "legacy-edit");
        assert_eq!(push["settlement_context"]["refunds"][0]["amount_cents"], 30);
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    fn canonical_preflight_fixture(conn: &Connection, version: i64) -> (Value, Value) {
        let original =
            crate::edit_settlement_recovery::capture_preflight(conn, "legacy-edit").unwrap();
        let mut order = original.clone();
        order["version"] = serde_json::json!(version);
        order
            .as_object_mut()
            .unwrap()
            .extend(original["headers"].as_object().unwrap().clone());
        let rows = original["payments"].as_array().unwrap();
        let payments:Vec<Value>=rows.iter().map(|p|serde_json::json!({"id":p["id"],"organization_id":"edit-org","branch_id":"edit-branch","order_id":original["id"],
            "payment_method":p["method"],"amount_cents":p["amountCents"],"tip_amount_cents":p["tipCents"],"currency":p["currency"],"status":"completed","metadata":{"payment_origin":"manual"}})).collect();
        let adjustments:Vec<Value>=rows.iter().filter(|p|p["returnedCents"].as_i64().unwrap()>0).map(|p|serde_json::json!({"payment_id":p["id"],"organization_id":"edit-org","branch_id":"edit-branch","order_id":original["id"],"adjustment_type":"refund","amount_cents":p["returnedCents"]})).collect();
        let remote = serde_json::json!({"order":order,"payments":payments,"adjustments":adjustments,"retained_paid_cents":original["paidCents"]});
        (original, remote)
    }

    fn prepare_fresh_canonical_edit(conn: &Connection, request: &mut Value, version: i64) {
        let (original, remote) = canonical_preflight_fixture(conn, version);
        let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight(
            conn,
            "legacy-edit",
            request["client_event_id"].as_str().unwrap(),
            &original,
            &remote,
        )
        .unwrap();
        request["expected_version"] = serde_json::json!(wire);
        request["expected_local_version"] = serde_json::json!(local);
    }

    fn prepare_preview_dry_run(
        conn: &Connection,
        request: &mut Value,
    ) -> (OrderEditSettlementPayload, Value) {
        // A canonical preview needs a synced order with a server UUID, as the
        // other canonical preflight tests set up.
        conn.execute(
            "UPDATE orders SET supabase_id='4f1a0e2c-1111-4111-8111-000000000019',sync_status='synced' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        prepare_fresh_canonical_edit(conn, request, 1);
        let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
        let (total, subtotal) =
            resolve_edit_settlement_totals(conn, "legacy-edit", &payload).unwrap();
        let financials = financials_from_server_quote(&serde_json::json!({
            "total_amount":total,"subtotal":subtotal,"tax_amount":0,"discount_amount":0,
            "delivery_fee":0,"tip_amount":0,"tax_breakdown":[]
        }))
        .unwrap();
        request["financials"] = financials_for_renderer(&financials);
        let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
        let proposed = quoted_edit_input(conn, "legacy-edit", &payload).unwrap();
        db::set_setting(conn,"edit_settlement_quote_v1",
            "edit-org:edit-branch:11111111-1111-4111-8111-111111111111:edit-event",
            &serde_json::json!({"orderId":"legacy-edit","input":proposed,"financials":request["financials"]}).to_string()).unwrap();
        // Refuse even a rolled-back attempt to create a journal entry. The
        // preview must call the real writers without entering recovery::run.
        assert!(
            crate::edit_settlement_recovery::inspect(conn, "edit-event", "legacy-edit")
                .unwrap()
                .is_none()
        );
        conn.execute_batch(
            "CREATE TRIGGER preview_must_not_journal BEFORE INSERT ON edit_settlement_attempts_v1
            BEGIN SELECT RAISE(ABORT, 'preview must not journal'); END;",
        )
        .unwrap();
        let mut preview = preview_edit_settlement_superseding(conn, &payload, &[]).unwrap();
        preview["allowedMethods"] = serde_json::json!(["cash", "card"]);
        (payload, preview)
    }

    /// Compare complete SQLite images, the requested row counts, and every
    /// order column as JSON. The canonical proof/quote are stored BEFORE this
    /// baseline; only the money/save proof must leave no changes behind.
    fn preview_database_snapshot(conn: &Connection) -> (Vec<u8>, Value) {
        let path = std::env::temp_dir().join(format!(
            "small-edit-preview-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut counts = serde_json::Map::new();
        for table in [
            "orders",
            "order_payments",
            "payment_adjustments",
            "parity_sync_queue",
            "edit_settlement_attempts_v1",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            counts.insert(table.into(), serde_json::json!(count));
        }
        let mut statement = conn
            .prepare("SELECT * FROM orders WHERE id='legacy-edit'")
            .unwrap();
        let names: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        let order = statement
            .query_row([], |row| {
                let mut values = serde_json::Map::new();
                for (index, name) in names.iter().enumerate() {
                    use rusqlite::types::ValueRef;
                    let value = match row.get_ref(index)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(value) => serde_json::json!(value),
                        ValueRef::Real(value) => serde_json::json!(value),
                        ValueRef::Text(value) => {
                            serde_json::json!(std::str::from_utf8(value).unwrap())
                        }
                        ValueRef::Blob(value) => serde_json::json!(value),
                    };
                    values.insert(name.clone(), value);
                }
                Ok(Value::Object(values))
            })
            .unwrap();
        (bytes, serde_json::json!({"counts":counts,"order":order}))
    }

    #[test]
    fn edit_preview_dry_run_refuses_missing_child_outbox_before_any_journal() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
        conn.execute_batch(
            "CREATE TRIGGER preview_drop_payment_outbox AFTER INSERT ON parity_sync_queue
            WHEN NEW.table_name='payments'
            BEGIN DELETE FROM parity_sync_queue WHERE id=NEW.id; END;",
        )
        .unwrap();
        let before = preview_database_snapshot(&conn);
        assert_eq!(
            dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap_err(),
            "EDIT_SETTLEMENT_CHILD_OUTBOX_REQUIRED"
        );
        assert_eq!(preview_database_snapshot(&conn), before);
        assert_eq!(before.1["counts"]["edit_settlement_attempts_v1"], 0);
    }

    #[test]
    fn edit_preview_dry_run_removes_cash_on_a_real_cash_only_storage_constraint() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
        // An absent drawer is not a cash-only refusal in today's writer.
        // Exercise a genuine SQLite failure through that writer instead.
        conn.execute_batch(
            "CREATE TRIGGER preview_cash_constraint BEFORE INSERT ON order_payments
            WHEN NEW.method='cash'
            BEGIN SELECT RAISE(ABORT, 'cash constraint'); END;",
        )
        .unwrap();
        let before = preview_database_snapshot(&conn);
        dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
        assert_eq!(preview["allowedMethods"], serde_json::json!(["card"]));
        assert_eq!(
            preview["methodRefusals"],
            serde_json::json!({"cash":"EDIT_LOCAL_STORAGE_CONSTRAINT"})
        );
        assert_eq!(preview_database_snapshot(&conn), before);
    }

    #[test]
    fn edit_preview_dry_run_refuses_changed_currency_before_method_choice() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
        // A shift's currency is fixed once recorded: the till's drawer owner
        // changes to a cashier whose shift runs in another currency.
        conn.execute(
            "UPDATE staff_shifts SET status='closed' WHERE id='edit-shift'",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
            VALUES('chf-shift','chf-cashier','cashier','edit-branch','11111111-1111-4111-8111-111111111111','later','active','pending','CHF','now','now')", []).unwrap();
        let before = preview_database_snapshot(&conn);
        assert_eq!(
            dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap_err(),
            "PAYMENT_CURRENCY_MISMATCH"
        );
        assert!(preview.get("methodRefusals").is_none());
        assert_eq!(preview_database_snapshot(&conn), before);
    }

    #[test]
    fn edit_preview_dry_run_success_leaves_database_byte_for_byte_unchanged() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
        let before = preview_database_snapshot(&conn);
        dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
        assert_eq!(
            preview["allowedMethods"],
            serde_json::json!(["cash", "card"])
        );
        assert_eq!(preview["methodRefusals"], serde_json::json!({}));
        assert_eq!(preview_database_snapshot(&conn), before);
    }

    #[test]
    fn edit_preview_dry_run_refund_and_no_money_leave_database_unchanged() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for total in [5.7, 6.0] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            request["items"] = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222",
                "name":"Original","quantity":1,"unit_price":total,"total_price":total}]);
            let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
            let before = preview_database_snapshot(&conn);
            dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
            assert_eq!(
                preview["requiredRefundCents"],
                if total == 5.7 { 30 } else { 0 }
            );
            assert_eq!(
                preview["allowedMethods"],
                serde_json::json!(["cash", "card"])
            );
            assert_eq!(preview_database_snapshot(&conn), before);
        }
    }

    #[test]
    fn edit_preview_refund_action_spreads_exact_cents_in_renderer_order() {
        let preview = serde_json::json!({"requiredAction":"refund","requiredRefundCents":330,"completedPayments":[
            {"id":"cash-original","method":"cash","remainingRefundable":2.0},
            {"id":"platform","method":"card","remainingRefundable":100,"platformSettlement":true},
            {"id":"card-original","method":"card","remainingRefundable":0.1 + 0.2},
            {"id":"card-second","method":"card","remainingRefundable":1.0}
        ]});
        let EditSettlementActionPayload::Refund { refunds } =
            edit_preview_action(&preview, "card").unwrap()
        else {
            panic!("refund action");
        };
        assert_eq!(
            refunds
                .iter()
                .map(|row| (row.payment_id.as_str(), row.amount))
                .collect::<Vec<_>>(),
            vec![
                ("card-original", 0.3),
                ("card-second", 1.0),
                ("cash-original", 2.0)
            ]
        );
        assert!(refunds
            .iter()
            .all(|row| row.refund_method.as_deref() == Some("card")
                && row.staff_id.is_none()
                && row.staff_shift_id.is_none()));
    }

    #[test]
    fn tomikro_nineteen_card_preview_proves_both_methods_with_a_driver_on_screen() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = nine_twenty_edit_collect_fixture(&conn);
        conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
            VALUES('screen-driver','driver','driver','edit-branch','11111111-1111-4111-8111-111111111111','later','active','pending','EUR','now','now')", []).unwrap();
        request["action"]["payments"][0]["method"] = serde_json::json!("card");
        request["action"]["payments"][0]["staffShiftId"] = serde_json::json!("screen-driver");
        let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
        let before = preview_database_snapshot(&conn);
        dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
        assert_eq!(preview["requiredAction"], "collect");
        assert_eq!(preview["requiredCollectCents"], 190);
        assert_eq!(
            preview["allowedMethods"],
            serde_json::json!(["cash", "card"])
        );
        assert_eq!(preview_database_snapshot(&conn), before);
    }

    /// Tomikro #00055 (27/10/2026) and #19 (02/11/2026): the screen named a
    /// collector shift this till could not use, and the card difference was
    /// refused on every retry. The till now names its own drawer owner, so the
    /// same request saves once and exact retries replay it without new money.
    #[test]
    fn tomikro_card_edit_with_an_unusable_screen_collector_saves_once_on_the_drawer_owner() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["action"]["payments"][0]["method"] = serde_json::json!("card");
        request["action"]["payments"][0]["staffShiftId"] =
            serde_json::json!("missing-explicit-collector");
        let preview = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
        assert_eq!(
            preview_edit_settlement_in_connection(&conn, &preview).unwrap()["requiredAction"],
            "collect"
        );
        let first = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(first["success"], true, "{first}");
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), first);
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), first);
        let retained = crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
            .unwrap()
            .unwrap();
        assert_eq!(retained["state"], "applied");
        assert_eq!(retained["request"], request);
        let collected: (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(staff_shift_id) FROM order_payments WHERE idempotency_key LIKE 'edit:edit-event:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(collected, (1, "edit-shift".to_string()));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row(
                "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                [],
                |r| r.get::<_, f64>(0)
            )
            .unwrap(),
            10.5
        );
    }

    #[test]
    fn tomikro_00055_card_delta_after_two_round_preview() {
        for stale_order_shift in [false, true] {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            let lines = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":13.2,"total_price":13.2}]);
            conn.execute("UPDATE orders SET total_amount=13.2,total_amount_cents=1320,subtotal=13.2,items=?1,staff_id=NULL,staff_shift_id=NULL,supabase_id='dd4930fa-0758-4e7f-87c6-acdf3c91130b',currency='EUR' WHERE id='legacy-edit'",[lines.to_string()]).unwrap();
            conn.execute("UPDATE order_payments SET amount=13.2,amount_cents=1320,staff_id=NULL,staff_shift_id=NULL,transaction_ref=NULL WHERE id='original-six'",[]).unwrap();
            conn.execute("UPDATE staff_shifts SET check_in_time='2026-10-27T15:07:00Z' WHERE id='edit-shift'",[]).unwrap();
            request["items"] = lines;
            request["items"].as_array_mut().unwrap().push(
                serde_json::json!({"name":"Added","quantity":1,"unit_price":3.9,"total_price":3.9}),
            );
            request["action"] = serde_json::json!({"type":"collect","payments":[{"method":"card","amount":3.9,"paymentOrigin":"manual","collectedBy":"cashier_drawer","staffId":"cashier","staffShiftId":"edit-shift"}]});
            if stale_order_shift {
                // Missing renderer attribution is legal (the UUID filter omits it
                // when activeShift is not hydrated). Historical order ownership is
                // not the collector of this new, explicitly at-the-till difference.
                conn.execute("UPDATE orders SET staff_shift_id='historical-shift-not-mirrored' WHERE id='legacy-edit'",[]).unwrap();
                request["action"]["payments"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("staffShiftId");
                request["action"]["payments"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("staffId");
            }
            // The first capability round races an ACK advancing canonical revision.
            let (original, mut remote) = canonical_preflight_fixture(&conn, 2);
            conn.execute(
                "UPDATE orders SET remote_version=2 WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
            assert_eq!(
                crate::edit_settlement_recovery::remember_canonical_preflight(
                    &conn,
                    "legacy-edit",
                    "edit-event",
                    &original,
                    &remote
                )
                .unwrap_err(),
                "EDIT_SETTLEMENT_VERSION_CHANGED"
            );
            let original =
                crate::edit_settlement_recovery::capture_preflight(&conn, "legacy-edit").unwrap();
            remote["order"]["version"] = serde_json::json!(2);
            let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "edit-event",
                &original,
                &remote,
            )
            .unwrap();
            request["expected_version"] = serde_json::json!(wire);
            request["expected_local_version"] = serde_json::json!(local);
            let financials=financials_from_server_quote(&serde_json::json!({"total_amount":17.1,"subtotal":17.1,"tax_amount":0,"discount_amount":0,"delivery_fee":0,"tip_amount":0,"tax_breakdown":[]})).unwrap();
            request["financials"] = financials_for_renderer(&financials);
            let payload =
                parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
            let proposed = quoted_edit_input(&conn, "legacy-edit", &payload).unwrap();
            db::set_setting(&conn,"edit_settlement_quote_v1","edit-org:edit-branch:11111111-1111-4111-8111-111111111111:edit-event",&serde_json::json!({"orderId":"legacy-edit","input":proposed,"financials":request["financials"]}).to_string()).unwrap();
            assert_eq!(
                preview_edit_settlement_in_connection(&conn, &payload).unwrap()["requiredAction"],
                "collect"
            );
            let currency_probe = payments::resolve_local_payment_currency(&conn, &payments::build_payment_record_input(&serde_json::json!({"orderId":"legacy-edit","method":"card","amount":3.9,"paymentOrigin":"manual","collectedBy":"cashier_drawer"})).unwrap());
            let apply = || {
                let (payload, action) =
                    parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
                let methods = edit_settlement_action_methods(&action);
                apply_journaled_edit_settlement_admitted(
                    &conn,
                    "legacy-edit",
                    &payload,
                    action,
                    &request,
                    "2026-10-27T21:37:24Z",
                    |conn| {
                        require_journaled_edit_admission(
                            conn,
                            "legacy-edit",
                            &payload,
                            "edit-event",
                            &methods,
                        )
                        .map_err(|refusal| refusal.code)
                    },
                )
            };
            let answer = apply().unwrap();
            assert_eq!(
                answer["success"], true,
                "stale_order_shift={stale_order_shift}, currency={currency_probe:?}, {answer}"
            );
            assert_eq!(apply().unwrap(), answer);
            let (count, cents): (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*),SUM(amount_cents) FROM order_payments",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!((count, cents), (2, 1710));
            let original_owner: (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT staff_id,staff_shift_id FROM order_payments WHERE id='original-six'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(original_owner, (None, None));
            assert_eq!(
                conn.query_row(
                    "SELECT amount_cents FROM order_payments WHERE id='original-six'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                1320
            );
            assert_eq!(answer["paymentStatus"], "paid");
            let collector: (String, String, i64, String, String) = conn
                .query_row(
                    "SELECT staff_id,staff_shift_id,amount_cents,method,currency FROM order_payments WHERE id<>'original-six'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .unwrap();
            assert_eq!(
                collector,
                (
                    "cashier".into(),
                    "edit-shift".into(),
                    390,
                    "card".into(),
                    "EUR".into()
                )
            );
        }
    }

    #[test]
    fn header_correction_menu_metadata_proves_unchanged_items_money_and_replays_original() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"].as_array_mut().unwrap().pop();
        request["orderUpdates"] = serde_json::json!({"customerName":"New name"});
        request["financials"] = serde_json::json!({"totalAmount":6,"deliveryFee":0});
        request["orderNotes"] = serde_json::json!("New customer note");
        conn.execute(
            "UPDATE orders SET special_instructions='Kitchen original' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-proof' WHERE id='original-six'",[]).unwrap();
        let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
        assert!(is_metadata_only_item_edit(
            &conn,
            "legacy-edit",
            &payload.items,
            payload.order_updates.as_ref(),
            payload.financials.as_ref()
        )
        .unwrap());
        for (key, value) in [
            ("quantity", serde_json::json!(2)),
            ("unit_price", serde_json::json!(7)),
            ("notes", serde_json::json!("Changed item note")),
            (
                "customizations",
                serde_json::json!({"extra":"paid modifier"}),
            ),
        ] {
            let mut changed = payload.items.clone();
            changed[0][key] = value;
            assert!(
                !is_metadata_only_item_edit(
                    &conn,
                    "legacy-edit",
                    &changed,
                    payload.order_updates.as_ref(),
                    payload.financials.as_ref()
                )
                .unwrap(),
                "{key}"
            );
        }
        assert_eq!(
            try_metadata_only_item_edit(
                &conn,
                &payload,
                &request,
                Some(&header_test_proof(&conn, 1))
            )
            .unwrap(),
            Some("legacy-edit".into())
        );
        let snapshot:(String,String,String,i64)=conn.query_row("SELECT o.customer_name,o.notes,o.special_instructions,p.amount_cents FROM orders o JOIN order_payments p ON p.order_id=o.id WHERE p.id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(
            snapshot,
            (
                "New name".into(),
                "New customer note".into(),
                "Kitchen original".into(),
                600
            )
        );
        conn.execute(
            "UPDATE orders SET remote_version=9,customer_name='Later name' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        assert!(try_metadata_only_item_edit(&conn, &payload, &request, None)
            .unwrap()
            .is_some());
        assert_eq!(
            conn.query_row(
                "SELECT customer_name FROM orders WHERE id='legacy-edit'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "Later name"
        );
        let mut changed = request.clone();
        changed["orderUpdates"]["customerName"] = serde_json::json!("Changed replay");
        assert_eq!(
            try_metadata_only_item_edit(&conn, &payload, &changed, None).unwrap_err(),
            "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
        );
    }

    fn header_snapshot_answer(original: &Value, version: i64) -> Value {
        let mut canonical = original["headers"].clone();
        for (key, value) in [
            ("id", original["id"].clone()),
            ("organization_id", original["organizationId"].clone()),
            ("branch_id", original["branchId"].clone()),
            ("status", original["status"].clone()),
            ("version", serde_json::json!(version)),
            (
                "total_amount",
                serde_json::json!(original["totalCents"].as_i64().unwrap() as f64 / 100.0),
            ),
            (
                "items",
                serde_json::from_str(original["items"].as_str().unwrap()).unwrap(),
            ),
            ("notes", original["notes"].clone()),
            (
                "special_instructions",
                original["special_instructions"].clone(),
            ),
        ] {
            canonical[key] = value;
        }
        serde_json::json!({"success":true,"exact_order_lookup":true,"orders":[canonical]})
    }
    fn header_test_proof(conn: &Connection, version: i64) -> Value {
        let before =
            crate::order_header_preflight::capture(conn, "legacy-edit", &serde_json::json!({}))
                .unwrap();
        crate::order_header_preflight::verify(
            conn,
            "legacy-edit",
            &before,
            &header_snapshot_answer(&before, version),
        )
        .unwrap()
    }

    #[test]
    fn header_correction_captures_fresh_wire_version_without_rebasing_local_or_money() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced',remote_version=NULL WHERE id='legacy-edit'",[]).unwrap();
        let request = serde_json::json!({"orderId":"legacy-edit","customerName":"Corrected","customerPhone":"123","deliveryAddress":"","deliveryFloor":"2","expectedVersion":1,"expectedLocalVersion":1});
        let before =
            crate::order_header_preflight::capture(&conn, "legacy-edit", &request).unwrap();
        let mut answer = header_snapshot_answer(&before, 5);
        answer["orders"][0]["payment_method"] = serde_json::json!("card");
        answer["orders"][0]["items"][0]["customizations"] =
            serde_json::json!({"_meta":{"product_name":"Original"}});
        let proof =
            crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &answer).unwrap();
        assert_eq!(
            update_customer_headers_in_connection(&conn, request.clone(), None).unwrap_err(),
            "EDIT_CANONICAL_PREFLIGHT_REQUIRED"
        );
        update_customer_headers_in_connection(&conn, request, Some(&proof)).unwrap();
        let queue = queued_order_push(&conn, "legacy-edit");
        assert_eq!(queue["expected_version"], 5);
        assert_eq!(queue["header_edit_original"], proof);
        assert_eq!(queue["delivery_floor"], "2");
        let (local,remote,amount):(i64,Option<i64>,i64)=conn.query_row("SELECT o.version,o.remote_version,p.amount_cents FROM orders o JOIN order_payments p ON p.order_id=o.id WHERE p.id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!((local, remote, amount), (1, None, 600));
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM recovery_action_log WHERE action_id='order_customer_header_edit' AND json_extract(payload_json,'$.originalProof.canonicalVersion')=5",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }

    #[test]
    fn header_correction_refuses_changed_canonical_scope_headers_money_items_and_async_local_race()
    {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        let request = serde_json::json!({"expectedVersion":1,"expectedLocalVersion":1});
        let before =
            crate::order_header_preflight::capture(&conn, "legacy-edit", &request).unwrap();
        let answer = header_snapshot_answer(&before, 5);
        for (key, value) in [
            ("branch_id", serde_json::json!("foreign")),
            ("customer_name", serde_json::json!("Other")),
            ("delivery_floor", serde_json::json!("9")),
            ("total_amount", serde_json::json!(7)),
            ("status", serde_json::json!("cancelled")),
        ] {
            let mut changed = answer.clone();
            changed["orders"][0][key] = value;
            assert!(
                crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &changed)
                    .is_err(),
                "{key}"
            );
        }
        let mut changed = answer.clone();
        changed["orders"][0]["items"][0]["quantity"] = serde_json::json!(2);
        assert!(
            crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &changed).is_err()
        );
        assert_eq!(
            crate::order_header_preflight::capture(
                &conn,
                "legacy-edit",
                &serde_json::json!({"expectedVersion":1,"expectedLocalVersion":2})
            )
            .unwrap_err(),
            "ORDER_VERSION_CONFLICT"
        );
        conn.execute(
            "UPDATE orders SET delivery_floor='Later local edit' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        assert_eq!(
            crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &answer)
                .unwrap_err(),
            "ORDER_VERSION_CONFLICT"
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='orders'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn header_correction_offline_keeps_base_and_metadata_proof_binds_intent() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"].as_array_mut().unwrap().pop();
        request["orderUpdates"] = serde_json::json!({"customerName":"Corrected"});
        conn.execute(
            "UPDATE orders SET remote_version=5 WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        let original = crate::order_header_preflight::capture(
            &conn,
            "legacy-edit",
            &serde_json::json!({"expectedVersion":5,"expectedLocalVersion":1}),
        )
        .unwrap();
        let offline = crate::order_header_preflight::offline(
            &conn,
            "legacy-edit",
            &original,
            &crate::api::AdminFetchError::transport("offline"),
        )
        .unwrap();
        assert_eq!(offline["canonicalVersion"], 5);
        assert_eq!(offline["source"], "offline_cached_revision");
        for status in [401, 403, 404, 409, 500] {
            assert!(crate::order_header_preflight::offline(
                &conn,
                "legacy-edit",
                &original,
                &crate::api::AdminFetchError::with_status("refused", status)
            )
            .is_err());
        }
        crate::order_header_preflight::remember(
            &conn,
            "legacy-edit",
            "metadata-event",
            &offline,
            &request,
        )
        .unwrap();
        let mut commit = request.clone();
        commit.as_object_mut().unwrap().remove("expected_version");
        commit["expectedVersion"] = serde_json::json!(5);
        commit["expectedLocalVersion"] = serde_json::json!(1);
        assert_eq!(
            crate::order_header_preflight::remembered(
                &conn,
                "legacy-edit",
                "metadata-event",
                &commit
            )
            .unwrap(),
            Some(offline.clone())
        );
        for alias in ["notes", "special_instructions", "order_notes"] {
            let mut changed = commit.clone();
            changed[alias] = serde_json::json!("Changed intent");
            assert_eq!(
                crate::order_header_preflight::remembered(
                    &conn,
                    "legacy-edit",
                    "metadata-event",
                    &changed
                )
                .unwrap_err(),
                "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
            );
        }
        commit["orderUpdates"]["customerName"] = serde_json::json!("Different intent");
        assert_eq!(
            crate::order_header_preflight::remembered(
                &conn,
                "legacy-edit",
                "metadata-event",
                &commit
            )
            .unwrap_err(),
            "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
        );
        conn.execute(
            "UPDATE order_payments SET amount=7,amount_cents=700 WHERE id='original-six'",
            [],
        )
        .unwrap();
        assert_eq!(
            crate::order_header_preflight::verify_local(&conn, "legacy-edit", &offline)
                .unwrap_err(),
            "ORDER_VERSION_CONFLICT"
        );
    }

    #[test]
    fn metadata_header_correction_uses_fresh_wire_revision_without_touching_provider_receipt() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"].as_array_mut().unwrap().pop();
        request["orderUpdates"] = serde_json::json!({"customerName":"Metadata edit"});
        conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-original' WHERE id='original-six'",[]).unwrap();
        let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
        let proof = header_test_proof(&conn, 5);
        assert_eq!(
            try_metadata_only_item_edit(&conn, &payload, &request, Some(&proof)).unwrap(),
            Some("legacy-edit".into())
        );
        let wire = queued_order_push(&conn, "legacy-edit");
        assert_eq!(wire["expected_version"], 5);
        assert_eq!(wire["header_edit_original"], proof);
        assert_eq!(conn.query_row("SELECT amount_cents || ':' || payment_origin || ':' || transaction_ref FROM order_payments WHERE id='original-six'",[],|r|r.get::<_,String>(0)).unwrap(),"600:terminal:provider-original");
        assert_eq!(
            try_metadata_only_item_edit(&conn, &payload, &request, None).unwrap(),
            Some("legacy-edit".into())
        );
    }

    #[test]
    fn header_correction_ack_advances_version_and_pending_header_cannot_be_overwritten() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
        let first = serde_json::json!({"orderId":"legacy-edit","customerName":"First","customerPhone":"123","deliveryAddress":"","expectedVersion":1});
        update_customer_headers_in_connection(
            &conn,
            first.clone(),
            Some(&header_test_proof(&conn, 1)),
        )
        .unwrap();
        let mut second = first.clone();
        second["customerName"] = serde_json::json!("Second");
        assert_eq!(
            update_customer_headers_in_connection(&conn, second.clone(), None).unwrap_err(),
            "ORDER_HEADER_SYNC_REQUIRED"
        );
        let mut canonical =
            crate::edit_settlement_recovery::capture_order_headers(&conn, "legacy-edit").unwrap();
        canonical["id"] = serde_json::json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        canonical["organization_id"] = serde_json::json!("edit-org");
        canonical["branch_id"] = serde_json::json!("edit-branch");
        canonical["version"] = serde_json::json!(2);
        canonical["status"] = serde_json::json!("pending");
        crate::sync_queue::apply_ack_for_test(
            &conn,
            "orders",
            "legacy-edit",
            &serde_json::json!({"success":true,"data":canonical}),
        )
        .unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT remote_version FROM orders WHERE id='legacy-edit'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        second["expectedVersion"] = serde_json::json!(2);
        update_customer_headers_in_connection(&conn, second, Some(&header_test_proof(&conn, 2)))
            .unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT customer_name FROM orders WHERE id='legacy-edit'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "Second"
        );
        assert_eq!(
            conn.query_row(
                "SELECT amount_cents FROM order_payments WHERE id='original-six'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            600
        );
    }

    #[test]
    fn header_correction_authoritative_quote_preserves_rules_and_refuses_changed_input() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        let quote = serde_json::json!({"total_amount":9.9,"subtotal":11,"tax_amount":0,"discount_amount":1.1,"discount_percentage":10,"delivery_fee":0,"tip_amount":0,"manual_discount_mode":"percentage","manual_discount_value":10,"coupon_discount_amount":0,"service_fee":0});
        let financials = financials_from_server_quote(&quote).unwrap();
        request["financials"] = financials_for_renderer(&financials);
        let payload = parse_order_edit_settlement_payload_value(request.clone()).unwrap();
        let proof = serde_json::json!({"orderId":"legacy-edit","input":quoted_edit_input(&conn,"legacy-edit",&payload).unwrap(),"financials":request["financials"]});
        db::set_setting(
            &conn,
            "edit_settlement_quote_v1",
            "edit-org:edit-branch:11111111-1111-4111-8111-111111111111:legacy-edit-event",
            &proof.to_string(),
        )
        .unwrap();
        require_original_edit_quote(&conn, "legacy-edit", "legacy-edit-event", &payload).unwrap();
        let mut altered = request;
        altered["financials"]["totalAmount"] = serde_json::json!(10);
        let altered = parse_order_edit_settlement_payload_value(altered).unwrap();
        assert_eq!(
            require_original_edit_quote(&conn, "legacy-edit", "legacy-edit-event", &altered)
                .unwrap_err(),
            "EDIT_CANONICAL_QUOTE_CHANGED"
        );
        let fields = edit_settlement_financial_sync_fields(Some(&financials), 11.0);
        assert_eq!(fields["manual_discount_mode"], "percentage");
        assert_eq!(fields["discountAmount"], 1.1);
        assert_eq!(fields["coupon_discount_amount"], 0);
    }

    #[test]
    fn header_correction_requires_fulfillment_capability_before_confirmation() {
        let original = serde_json::json!({"order_type":"pickup"});
        assert!(validate_fulfillment_repricing_capability(
            &original,
            Some("delivery"),
            &serde_json::json!({"settlement_version":1})
        )
        .is_err());
        assert!(validate_fulfillment_repricing_capability(
            &original,
            Some("pickup"),
            &serde_json::json!({"settlement_version":1})
        )
        .is_ok());
        assert!(validate_fulfillment_repricing_capability(
            &original,
            Some("delivery"),
            &serde_json::json!({"fulfillment_repricing":true})
        )
        .is_ok());
    }

    #[test]
    fn header_correction_paid_conversion_is_atomic_and_preserves_original_money() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
        request["items"] = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":7,"total_price":7}]);
        request["orderUpdates"] = serde_json::json!({"orderType":"delivery","customerName":"Selected","customerPhone":"123","deliveryAddress":"New street","deliveryAddressId":null,"deliveryLatitude":null,"deliveryLongitude":null});
        request["financials"] = serde_json::json!({"totalAmount":7,"deliveryFee":0});
        request["action"]["payments"][0]["amount"] = serde_json::json!(1);
        prepare_fresh_canonical_edit(&conn, &mut request, 3);
        let result = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(result["success"], true);
        let row: (String, String, f64) = conn
            .query_row(
                "SELECT order_type,customer_name,total_amount FROM orders WHERE id='legacy-edit'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("delivery".into(), "Selected".into(), 7.0));
        let original: (String, i64) = conn
            .query_row(
                "SELECT method,amount_cents FROM order_payments WHERE id='original-six'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(original, ("card".into(), 600));
        let wire:String=conn.query_row("SELECT data FROM parity_sync_queue WHERE table_name='orders' AND record_id='legacy-edit'",[],|r|r.get(0)).unwrap();
        let wire: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(wire["orderType"], "delivery");
        assert_eq!(wire["deliveryAddress"], "New street");
        assert!(wire.get("deliveryLatitude").unwrap().is_null());
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), result);
    }

    #[test]
    fn header_correction_distinguishes_absence_from_clear_and_metadata_preserves_provider_money() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET delivery_address='Old street',delivery_address_id='old-address',delivery_latitude=37,delivery_longitude=23,customer_id='original-customer' WHERE id='legacy-edit'",[]).unwrap();
        conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-proof' WHERE id='original-six'",[]).unwrap();
        update_customer_headers_in_connection(&conn,serde_json::json!({"orderId":"legacy-edit","customerName":"Corrected","customerPhone":"123","deliveryAddress":"New street","deliveryLatitude":null,"deliveryLongitude":null,"expectedVersion":1}),Some(&header_test_proof(&conn,1))).unwrap();
        let row:(Option<String>,Option<f64>,Option<String>,String)=conn.query_row("SELECT delivery_address_id,delivery_latitude,customer_id,customer_name FROM orders WHERE id='legacy-edit'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(
            row,
            (
                None,
                None,
                Some("original-customer".into()),
                "Corrected".into()
            )
        );
        let proof:(String,String,i64)=conn.query_row("SELECT payment_origin,transaction_ref,amount_cents FROM order_payments WHERE id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(proof, ("terminal".into(), "provider-proof".into(), 600));
        let parsed: EditSettlementOrderUpdatesPayload =
            serde_json::from_value(serde_json::json!({"customerEmail":null})).unwrap();
        assert_eq!(parsed.customer_email, Some(Value::Null));
        assert_eq!(parsed.customer_id, None);
        let wire = edit_header_wire_fields(Some(&parsed)).unwrap();
        assert_eq!(wire.get("customer_email"), Some(&Value::Null));
        assert!(!wire.contains_key("customer_id"));
    }

    #[test]
    fn canonical_preflight_captures_remote_version_without_rebasing_local_and_next_acknowledged_edit_works(
    ) {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
        conn.execute("UPDATE orders SET notes='Internal order note',special_instructions='Keep toppings separate' WHERE id='legacy-edit'",[]).unwrap();
        conn.execute("UPDATE orders SET items=json_set(items,'$[0].customizations',json(?1)) WHERE id='legacy-edit'",[serde_json::json!({"ingredient-a":{"ingredient":{"id":"ingredient-a","price":0},"quantity":1,"isLittle":false,"isWithout":false}}).to_string()]).unwrap();
        prepare_fresh_canonical_edit(&conn, &mut request, 3);
        assert_eq!(request["expected_version"], 3);
        assert_eq!(request["expected_local_version"], 1);
        let response = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), response);
        assert_eq!(
            queued_order_push(&conn, "legacy-edit")["expected_version"],
            3
        );
        assert!(queued_order_push(&conn, "legacy-edit")
            .get("expected_local_version")
            .is_none());
        let frozen = queued_order_push(&conn, "legacy-edit");
        assert_eq!(frozen["notes"], "Internal order note");
        assert_eq!(frozen["special_instructions"], "Keep toppings separate");
        assert!(frozen.get("orderNotes").is_none());
        assert_ne!(
            frozen["items"], request["items"],
            "native merges the preserved recipe before queueing"
        );
        let mut original_items = frozen["items"].clone();
        original_items[1]["id"] = serde_json::json!("55555555-5555-4555-8555-555555555555");
        let canonical_reply = serde_json::json!({"success":true,"data":{
            "id":"44444444-4444-4444-8444-444444444444","organization_id":"edit-org","branch_id":"edit-branch",
            "terminal_id":"11111111-1111-4111-8111-111111111111","version":4,"status":"pending","order_type":"pickup",
            "items":original_items,"total_amount":10.5,"subtotal":10.5,"tax_amount":0,"discount_amount":0,"delivery_fee":0,"tip_amount":0,
            "notes":"Internal order note","special_instructions":"Keep toppings separate"}});
        let parent_wire =
            crate::sync_queue::apply_ack_for_test(&conn, "orders", "legacy-edit", &canonical_reply)
                .unwrap();
        assert_eq!(parent_wire["expected_version"], 3);
        assert_eq!(parent_wire["notes"], "Internal order note");
        assert_eq!(
            parent_wire["special_instructions"],
            "Keep toppings separate"
        );
        assert!(parent_wire.get("order_notes").is_none());
        let revisions: (i64, i64) = conn
            .query_row(
                "SELECT version,remote_version FROM orders WHERE id='legacy-edit'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(revisions, (1, 4));
        let child = frozen["settlement_context"]["payments"][0]["payment_id"]
            .as_str()
            .unwrap();
        let child_wire = crate::sync_queue::apply_ack_for_test(
            &conn,
            "payments",
            child,
            &serde_json::json!({"success":true,"payment_id":child}),
        )
        .unwrap();
        assert_eq!(child_wire["idempotency_key"], "edit:edit-event:payment:0");
        assert_eq!(child_wire["amount_cents"], 450);
        request["client_event_id"] = serde_json::json!("second-canonical-edit");
        request["items"] = original_items;
        request["items"][1]["unit_price"] = serde_json::json!(5.5);
        request["items"][1]["total_price"] = serde_json::json!(5.5);
        request["action"]["payments"][0]["amount"] = serde_json::json!(1);
        prepare_fresh_canonical_edit(&conn, &mut request, 4);
        assert_eq!(request["expected_version"], 4);
        assert_eq!(request["expected_local_version"], 1);
        let second = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(second["success"], true, "{second}");
        assert_eq!(
            queued_order_push(&conn, "legacy-edit")["expected_version"],
            4
        );
        assert_eq!(
            conn.query_row("SELECT SUM(amount) FROM order_payments", [], |r| r
                .get::<_, f64>(0))
                .unwrap(),
            11.5
        );
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), second);
    }

    #[test]
    fn canonical_preflight_rejects_changed_original_contents_scope_money_or_provider_before_any_delta(
    ) {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for changed in [
            "items",
            "notes",
            "scope",
            "money",
            "currency",
            "provider",
            "table",
            "local",
            "missing_money",
        ] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            journaled_edit_fixture(&conn, false);
            conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
            if changed == "missing_money" {
                conn.execute("DELETE FROM order_payments", []).unwrap();
            }
            let (original, mut remote) = canonical_preflight_fixture(&conn, 3);
            match changed {
                "items" => {
                    remote["order"]["items"][0]["quantity"] = serde_json::json!(2);
                    remote["order"]["items"][0]["unit_price"] = serde_json::json!(3);
                }
                "notes" => remote["order"]["notes"] = serde_json::json!("Changed elsewhere"),
                "scope" => remote["order"]["branch_id"] = serde_json::json!("elsewhere"),
                "money" => remote["retained_paid_cents"] = serde_json::json!(500),
                "currency" => remote["payments"][0]["currency"] = serde_json::json!("CHF"),
                "provider" => {
                    remote["payments"][0]["metadata"]["provider"] = serde_json::json!("stripe")
                }
                "table" => remote["order"]["table_session_id"] = serde_json::json!("another-check"),
                "local" => {
                    conn.execute("UPDATE orders SET version=2 WHERE id='legacy-edit'", [])
                        .unwrap();
                }
                "missing_money" => {}
                _ => unreachable!(),
            }
            assert!(
                crate::edit_settlement_recovery::remember_canonical_preflight(
                    &conn,
                    "legacy-edit",
                    "fresh-event",
                    &original,
                    &remote
                )
                .is_err(),
                "{changed}"
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                if changed == "missing_money" { 0 } else { 1 }
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn canonical_preflight_ignores_cache_decoration_but_preserves_recipe_changes_and_original_unit_price(
    ) {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
        let mut item = serde_json::json!({"id":"22222222-2222-4222-8222-222222222222","name":"Yogurt bowl","menu_item_id":"66666666-6666-4666-8666-666666666666","quantity":1,"unit_price":6,"total_price":6,
            "customizations":{"_meta":{"product_name":"Yogurt bowl","line_kind":"item"},"ingredient-a":{"ingredient":{"id":"ingredient-a","name":"Sauce","price":0,"pickup_price":2,"category_id":"category"},"quantity":1,"isLittle":false,"isWithout":false}}});
        conn.execute(
            "UPDATE orders SET items=?1 WHERE id='legacy-edit'",
            [serde_json::json!([item]).to_string()],
        )
        .unwrap();
        let (original, mut remote) = canonical_preflight_fixture(&conn, 3);
        item["customizations"] = serde_json::json!([{"ingredient":{"id":"ingredient-a","name":"Sauce","name_el":"Sauce translation","price":0,"dine_in_price":2},"quantity":1,"isLittle":false,"isWithout":false}]);
        item["original_unit_price"] = serde_json::json!(6);
        remote["order"]["items"] = serde_json::json!([item]);
        assert_eq!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "fresh-event",
                &original,
                &remote
            )
            .unwrap(),
            (3, 1)
        );
        remote["order"]["items"][0]["customizations"][0]["quantity"] = serde_json::json!(2);
        assert!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "fresh-event",
                &original,
                &remote
            )
            .is_err()
        );
        remote["order"]["items"][0]["customizations"][0]["quantity"] = serde_json::json!(1);
        remote["order"]["items"][0]["original_unit_price"] = serde_json::json!(7);
        assert!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "fresh-event",
                &original,
                &remote
            )
            .is_err()
        );
    }

    // 06/10/2026 (1.4.123): a delivery order made from the dashboard was kept
    // with tax 0 while the server computed 4.37 of VAT. Converting it to
    // pickup was refused as "changed, refresh the order" before the refund
    // question. Tax is derived from the compared lines and totals.
    #[test]
    fn canonical_preflight_ignores_a_different_server_derived_tax() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444',tax_amount=0 WHERE id='legacy-edit'",[]).unwrap();
        let (original, mut remote) = canonical_preflight_fixture(&conn, 3);
        remote["order"]["tax_amount"] = serde_json::json!(4.37);
        assert_eq!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "fresh-event",
                &original,
                &remote
            )
            .unwrap(),
            (3, 1)
        );
        // A real change of the money it is derived from is still refused.
        remote["order"]["total_amount"] = serde_json::json!(99);
        assert_eq!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "fresh-event",
                &original,
                &remote
            )
            .unwrap_err(),
            "EDIT_CANONICAL_ORIGINAL_CHANGED"
        );
    }

    #[test]
    fn journaled_edit_legacy_order_collects_only_delta_and_exact_retry_never_duplicates() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["nextTotal"], 10.5);
        assert_eq!(answer["paidTotal"], 10.5);
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
        let (count,total,original,currency):(i64,f64,f64,Option<String>)=conn.query_row("SELECT (SELECT COUNT(*) FROM order_payments),(SELECT SUM(amount) FROM order_payments),(SELECT amount FROM order_payments WHERE id='original-six'),currency FROM orders WHERE id='legacy-edit'",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap();
        assert_eq!((count, total, original, currency), (2, 10.5, 6.0, None));
        let mut conflict = request.clone();
        conflict["action"]["payments"][0]["method"] = serde_json::json!("card");
        assert_eq!(
            run_journaled_edit(&conn, &conflict).unwrap_err(),
            "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
        );
        let push = queued_order_push(&conn, "legacy-edit");
        assert_eq!(push["client_event_id"], "edit-event");
        assert_eq!(push["expected_version"], 1);
    }

    #[test]
    fn journaled_edit_null_shift_refusal_keeps_original_money_and_retries_same_confirmed_action() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, true);
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], false);
        assert_eq!(answer["transactionRolledBack"], true);
        assert_eq!(answer["requiresReconciliation"], true);
        assert_eq!(answer["error"], "SHIFT_CURRENCY_UNAVAILABLE");
        assert_eq!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch").unwrap(),
            vec!["legacy-edit"]
        );
        assert!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "other-branch")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::edit_settlement_recovery::require_original_financial_attempt(
                &conn,
                "legacy-edit",
                None
            )
            .unwrap_err(),
            "ORDER_EDIT_SETTLEMENT_PENDING"
        );
        let blockers =
            crate::payment_integrity::load_payments_not_saved_blockers(&conn, "edit-branch")
                .unwrap();
        assert!(blockers
            .iter()
            .any(|blocker| blocker.reason_code == "edit_settlement_not_saved"
                && blocker.unsaved_payment.is_none()
                && blocker.difference_cents == 0));
        assert_eq!(
            conn.query_row(
                "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                [],
                |row| row.get::<_, f64>(0)
            )
            .unwrap(),
            6.0
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        // Equivalent of separately authorized legacy adoption; the edit retry
        // itself never changes historical NULL order/payment provenance.
        conn.execute(
            "UPDATE staff_shifts SET currency='EUR' WHERE id='edit-shift'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE cash_drawer_sessions SET currency='EUR' WHERE id='edit-drawer'",
            [],
        )
        .unwrap();
        let retry = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(retry["success"], true, "{retry}");
        assert!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn journaled_edit_stale_or_shared_order_refuses_without_financial_writes() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for shared in [false, true] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            if shared {
                conn.execute(
                    "UPDATE orders SET table_id='shared-table' WHERE id='legacy-edit'",
                    [],
                )
                .unwrap();
            } else {
                conn.execute(
                    "UPDATE orders SET remote_version=2 WHERE id='legacy-edit'",
                    [],
                )
                .unwrap();
            }
            let answer = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(answer["success"], false);
            assert_eq!(
                answer["error"],
                if shared {
                    "TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED"
                } else {
                    "EDIT_SETTLEMENT_VERSION_CHANGED"
                }
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
    }

    #[test]
    fn journaled_edit_refund_then_collect_uses_net_retained_principal_and_original_rows() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"] = serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Changed price","quantity":2,"unit_price":2,"total_price":4}]);
        request["action"] = serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":2,"reason":"Correction","refundMethod":"cash"}]});
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["paidTotal"], 4.0);
        assert_eq!(answer["nextTotal"], 4.0);
        let push = queued_order_push(&conn, "legacy-edit");
        assert_eq!(push["settlement_context"]["original_paid_cents"], 600);
        assert_eq!(
            push["settlement_context"]["refunds"][0]["payment_id"],
            "33333333-3333-4333-8333-333333333333"
        );
        assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        conn.execute(
            "DELETE FROM parity_sync_queue WHERE table_name='orders' AND record_id='legacy-edit'",
            [],
        )
        .unwrap();
        request["client_event_id"] = serde_json::json!("edit-event-2");
        request["items"][0]["unit_price"] = serde_json::json!(2.5);
        request["items"][0]["total_price"] = serde_json::json!(5);
        request["action"] = serde_json::json!({"type":"collect","payments":[{"method":"card","amount":1,"paymentOrigin":"manual","collectedBy":"cashier_drawer"}]});
        let (payload, _) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["paidTotal"], 4.0);
        assert_eq!(preview["requiredAction"], "collect");
        let next = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(next["success"], true, "{next}");
        assert_eq!(next["paidTotal"], 5.0);
        let push = queued_order_push(&conn, "legacy-edit");
        assert_eq!(push["settlement_context"]["original_paid_cents"], 400);
        assert_eq!(
            push["settlement_context"]["payments"][0]["amount_cents"],
            100
        );
        assert_eq!(
            conn.query_row(
                "SELECT amount FROM order_payments WHERE id='original-six'",
                [],
                |row| row.get::<_, f64>(0)
            )
            .unwrap(),
            6.0
        );
    }

    #[test]
    fn journaled_edit_removal_and_equal_total_customization_preserve_original_tender() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for removal in [true, false] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            request["items"] = if removal {
                serde_json::json!([{ "name":"Replacement","quantity":1,"unit_price":4,"total_price":4}])
            } else {
                serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":6,"total_price":6,"notes":"No sugar"}])
            };
            request["action"] = if removal {
                serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":2,"reason":"Remove item","refundMethod":"card"}]})
            } else {
                serde_json::json!({"type":"none"})
            };
            let answer = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(answer["success"], true, "{answer}");
            assert_eq!(
                conn.query_row(
                    "SELECT amount,method FROM order_payments WHERE id='original-six'",
                    [],
                    |row| Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?))
                )
                .unwrap(),
                (6.0, "card".into())
            );
        }
    }

    #[test]
    fn journaled_edit_refund_provider_original_is_refused_before_picker_or_writes() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-sale' WHERE id='original-six'",[]).unwrap();
        request["items"] = serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":4,"total_price":4}]);
        request["action"] = serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":2,"reason":"Correction","refundMethod":"cash"}]});
        let (payload, _) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        assert_eq!(
            preview_edit_settlement_in_connection(&conn, &payload).unwrap_err(),
            "EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED"
        );
        assert_eq!(
            run_journaled_edit(&conn, &request).unwrap()["success"],
            false
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn journaled_edit_reply_loss_then_process_restart_reuses_exact_saved_delta() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let test = crate::tests::harness::TestDb::open();
        let (request, original_response) = {
            let conn = test.state.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            let response = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(response["success"], true);
            (request, response)
        };
        let test = test.restart();
        let conn = test.state.conn.lock().unwrap();
        assert_eq!(
            run_journaled_edit(&conn, &request).unwrap(),
            original_response
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id='legacy-edit'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row(
                "SELECT amount_cents FROM order_payments WHERE id='original-six'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            600
        );
        assert!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn journaled_edit_refund_metadata_provider_evidence_refuses_even_with_manual_columns() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for metadata in [
            serde_json::json!({"provider":"stripe"}),
            serde_json::json!({"terminal_processed":true}),
            serde_json::json!({"terminalTransactionId":"original-terminal-sale"}),
        ] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            journaled_edit_fixture(&conn, false);
            conn.execute(
                "UPDATE order_payments SET metadata=?1 WHERE id='original-six'",
                [metadata.to_string()],
            )
            .unwrap();
            assert_eq!(
                validate_manual_edit_refund_originals(&conn, "legacy-edit").unwrap_err(),
                "EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED"
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn journaled_edit_preflight_refuses_known_unit_or_scoped_owner_before_confirmation() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for mutation in [
            "UPDATE orders SET currency='CHF' WHERE id='legacy-edit'",
            "UPDATE staff_shifts SET currency='CHF' WHERE id='edit-shift'",
            "UPDATE orders SET order_type='dine-in' WHERE id='legacy-edit'",
            "UPDATE orders SET folio_charged=1 WHERE id='legacy-edit'",
            "UPDATE order_payments SET method='twint' WHERE id='original-six'",
            "UPDATE order_payments SET remote_payment_id=NULL WHERE id='original-six'",
        ] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, true);
            conn.execute(mutation, []).unwrap();
            let (payload, _) = parse_order_edit_settlement_apply_payload(Some(request)).unwrap();
            assert!(
                preview_edit_settlement_in_connection(&conn, &payload).is_err(),
                "{mutation}"
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn journaled_edit_partial_original_collects_exact_uncovered_difference() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        conn.execute(
            "UPDATE order_payments SET amount=3,amount_cents=300 WHERE id='original-six'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET payment_status='partially_paid' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        // Fix 7 (06/10/2026): an edit collects or returns only the difference
        // it causes. The partly paid order's old 3.00 balance is not collected
        // through the edit; the grown balance stays open for the ordinary
        // payment flow (the settlement contract can only collect it whole).
        request["action"] = serde_json::json!({"type":"none"});
        let (payload, _) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["requiredAction"], "none", "{preview}");
        assert_eq!(
            run_journaled_edit(&conn, &request).unwrap()["success"],
            true
        );
        assert_eq!(
            payments::load_principal_paid_for_order(&conn, "legacy-edit").unwrap(),
            3.0
        );
        let envelope = queued_order_push(&conn, "legacy-edit");
        assert_eq!(envelope["settlement_context"]["action"], "none");
        assert_eq!(envelope["settlement_context"]["original_paid_cents"], 300);
        assert_eq!(
            envelope["settlement_context"]["payments"],
            serde_json::json!([])
        );
    }

    fn test_db() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    /// A server-known order the checkout marked paid, whose local payment
    /// mirror was never written (the 29/09 state).
    fn seed_order(
        conn: &Connection,
        order_id: &str,
        total: f64,
        payment_status: &str,
        supabase_id: Option<&str>,
    ) {
        let total_cents = Cents::round_half_even(total).as_i64();
        let items = serde_json::json!([{
            "name": "Crepe",
            "quantity": 1,
            "unit_price": total,
            "total_price": total,
        }])
        .to_string();
        let sync_status = if supabase_id.is_some() {
            "synced"
        } else {
            "pending"
        };
        conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, subtotal, subtotal_cents, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?4, ?5, 'completed', ?6, ?7,
                 '2026-09-29T11:05:13Z', '2026-09-29T11:05:13Z'
             )",
            params![
                order_id,
                supabase_id,
                items,
                total,
                total_cents,
                payment_status,
                sync_status,
            ],
        )
        .expect("seed order");
    }

    fn insert_completed_payment(
        conn: &Connection,
        payment_id: &str,
        order_id: &str,
        method: &str,
        amount: f64,
    ) {
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'completed', 'synced', 'applied', datetime('now'), datetime('now'))",
            params![
                payment_id,
                order_id,
                method,
                amount,
                Cents::round_half_even(amount).as_i64()
            ],
        )
        .expect("insert completed payment");
    }

    fn edit_payload(order_id: &str, total: f64, notes: Option<&str>) -> OrderEditSettlementPayload {
        OrderEditSettlementPayload {
            client_event_id: None,
            expected_version: None,
            expected_local_version: None,
            order_id: order_id.to_string(),
            items: vec![serde_json::json!({
                "name": "Crepe",
                "quantity": 1,
                "unit_price": total,
                "total_price": total,
            })],
            order_notes: notes.map(ToString::to_string),
            order_updates: None,
            financials: None,
        }
    }

    fn stored_payment_status(conn: &Connection, order_id: &str) -> String {
        conn.query_row(
            "SELECT payment_status FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .expect("read payment status")
    }

    /// The newest queued order push for this order.
    fn queued_order_push(conn: &Connection, order_id: &str) -> serde_json::Value {
        let data: String = conn
            .query_row(
                "SELECT data FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![order_id],
                |row| row.get(0),
            )
            .expect("queued order push");
        serde_json::from_str(&data).expect("parse queued order push")
    }

    #[test]
    fn an_edit_keeps_a_card_paid_order_paid_when_its_local_payment_rows_are_missing() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-lpp-7",
            7.0,
            "paid",
            Some("remote-order-lpp-7"),
        );

        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-lpp-7", 7.0, Some("no sugar")),
            EditSettlementActionPayload::None,
            "2026-09-29T12:31:57Z",
        )
        .expect("apply edit");

        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(stored_payment_status(&conn, "order-lpp-7"), "paid");
        let push = queued_order_push(&conn, "order-lpp-7");
        assert_eq!(push["paymentStatus"], "paid", "{push}");
        assert!(
            push.get("paymentMethod").is_none(),
            "no tender may be invented for rows the terminal does not hold: {push}"
        );
    }

    #[test]
    fn a_financials_update_keeps_the_proven_paid_status_without_local_rows() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-lpp-13",
            13.0,
            "paid",
            Some("remote-order-lpp-13"),
        );
        let payload: OrderUpdateFinancialsPayload = serde_json::from_value(serde_json::json!({
            "orderId": "order-lpp-13",
            "totalAmount": 13.0,
            "subtotal": 13.0,
        }))
        .unwrap();

        let (response, _) =
            update_order_financials_in_connection(&conn, &payload, "2026-09-29T16:42:00Z")
                .expect("update financials");

        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(stored_payment_status(&conn, "order-lpp-13"), "paid");
        let push = queued_order_push(&conn, "order-lpp-13");
        assert_eq!(push["paymentStatus"], "paid", "{push}");
        assert!(push.get("paymentMethod").is_none(), "{push}");
    }

    #[test]
    fn a_grown_paid_order_without_local_rows_asks_only_for_the_difference() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-grown",
            7.0,
            "paid",
            Some("remote-order-grown"),
        );

        let preview =
            preview_edit_settlement_in_connection(&conn, &edit_payload("order-grown", 9.0, None))
                .expect("preview");
        assert_eq!(preview["requiredAction"], "collect", "{preview}");
        assert_eq!(preview["paidTotal"], 7.0, "{preview}");
        assert_eq!(preview["ledgerPaidTotal"], 0.0, "{preview}");

        // Without a collection the order is honestly partially paid, never
        // pending: the proven 7.00 still counts.
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-grown", 9.0, None),
            EditSettlementActionPayload::MarkPartial,
            "2026-09-29T12:40:00Z",
        )
        .expect("apply grown edit");
        assert_eq!(response["paymentStatus"], "partially_paid", "{response}");
        assert_eq!(response["requiredAction"], "collect", "{response}");
        assert_eq!(
            queued_order_push(&conn, "order-grown")["paymentStatus"],
            "partially_paid"
        );
    }

    #[test]
    fn collecting_the_difference_completes_a_grown_order_whose_rows_are_missing() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-grown-paid",
            7.0,
            "paid",
            Some("remote-order-grown-paid"),
        );
        conn.execute(
            "UPDATE orders SET currency='EUR', branch_id='edit-branch' WHERE id='order-grown-paid'",
            [],
        )
        .unwrap();
        for (category, key, value) in [
            ("terminal", "branch_id", "edit-branch"),
            ("restaurant", "store_currency_branch_id", "edit-branch"),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            db::set_setting(&conn, category, key, value).unwrap();
        }
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                check_in_time, status, sync_status, created_at, updated_at, currency)
             VALUES ('edit-cashier-shift', 'edit-cashier', 'cashier', 'edit-branch', 'edit-terminal',
                datetime('now'), 'active', 'pending', datetime('now'), datetime('now'), 'EUR')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at, currency)
             VALUES ('edit-drawer', 'edit-cashier-shift', 'edit-cashier', 'edit-branch', 'edit-terminal',
                0, 0, datetime('now'), datetime('now'), datetime('now'), 'EUR')",
            [],
        ).unwrap();
        let action: EditSettlementActionPayload = serde_json::from_value(serde_json::json!({
            "type": "collect",
            "payments": [{ "method": "card", "amount": 2.0 }],
        }))
        .unwrap();

        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-grown-paid", 9.0, None),
            action,
            "2026-09-29T12:45:00Z",
        )
        .expect("collect the difference");

        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(stored_payment_status(&conn, "order-grown-paid"), "paid");

        // Collecting the whole new total again (the pre-fix outstanding) is
        // refused: the proven 7.00 is already money in hand.
        seed_order(
            &conn,
            "order-grown-over",
            7.0,
            "paid",
            Some("remote-order-grown-over"),
        );
        let over: EditSettlementActionPayload = serde_json::from_value(serde_json::json!({
            "type": "collect",
            "payments": [{ "method": "cash", "amount": 9.0 }],
        }))
        .unwrap();
        let error = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-grown-over", 9.0, None),
            over,
            "2026-09-29T12:46:00Z",
        )
        .expect_err("collecting the proven money twice must be refused");
        assert_eq!(error, "EDIT_COLLECTION_AMOUNT_MISMATCH");
        assert_eq!(stored_payment_status(&conn, "order-grown-over"), "paid");
    }

    #[test]
    fn a_pending_status_the_edit_did_not_change_is_never_pushed() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-unpaid",
            8.5,
            "pending",
            Some("remote-order-unpaid"),
        );

        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-unpaid", 9.5, None),
            EditSettlementActionPayload::None,
            "2026-09-29T13:00:00Z",
        )
        .expect("apply edit to unpaid order");

        assert_eq!(response["paymentStatus"], "pending");
        let push = queued_order_push(&conn, "order-unpaid");
        assert!(
            push.get("paymentStatus").is_none() && push.get("paymentMethod").is_none(),
            "a local default must not overwrite what the server knows: {push}"
        );
    }

    #[test]
    fn an_explicit_void_against_a_complete_ledger_still_changes_and_pushes_the_status() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-void",
            10.0,
            "partially_paid",
            Some("remote-order-void"),
        );
        // The 7.40 row was never accepted by the server (it exceeded the
        // total); the financial update voids it as a stale overpayment.
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES ('payment-void', 'order-void', 'cash', 7.4, 740, 'completed', 'failed', 'failed',
                 datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        let payload: OrderUpdateFinancialsPayload = serde_json::from_value(serde_json::json!({
            "orderId": "order-void",
            "totalAmount": 6.9,
            "subtotal": 6.9,
        }))
        .unwrap();

        let (response, _) =
            update_order_financials_in_connection(&conn, &payload, "2026-09-29T13:10:00Z")
                .expect("update financials");

        assert_eq!(
            response["stalePaymentIdsVoided"],
            serde_json::json!(["payment-void"])
        );
        assert_eq!(response["paymentStatus"], "pending", "{response}");
        assert_eq!(
            queued_order_push(&conn, "order-void")["paymentStatus"],
            "pending",
            "an explicit void is a real change and is pushed"
        );
    }

    #[test]
    fn imported_customer_refund_matches_local_master_edit_snapshot() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut snapshots = Vec::new();
        for (order, payment, imported) in [
            ("local-return-edit", "local-edit-payment", 0),
            ("import-return-edit", "import-edit-payment", 1),
        ] {
            seed_order(&conn, order, 10.0, "paid", None);
            insert_completed_payment(&conn, payment, order, "cash", 10.0);
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,imported_remote,created_at,updated_at) VALUES(?1,?2,?3,'refund',6,600,'customer return',?4,'now','now')",rusqlite::params![format!("{payment}-return"),payment,order,imported]).unwrap();
            payments::recompute_order_payment_state(&conn, order, "now", payment).unwrap();
            let proof = capture_proven_payment_coverage(&conn, order).unwrap();
            let snapshot =
                refresh_order_payment_snapshot_with_coverage(&conn, order, "now", &proof).unwrap();
            assert_eq!(proof.missing_cents, 0);
            // Ω12: a customer return keeps the sale paid; the money stays net.
            assert_eq!(snapshot.status, "paid");
            assert_eq!(snapshot.effective_paid, 4.0);
            assert_eq!(
                payments::load_order_payment_balance_snapshot(&conn, order)
                    .unwrap()
                    .outstanding_amount,
                6.0
            );
            snapshots.push((
                snapshot.status,
                snapshot.ledger_paid,
                snapshot.effective_paid,
            ));
        }
        assert_eq!(snapshots[0], snapshots[1]);
    }

    #[test]
    fn a_complete_local_ledger_alone_decides_the_status() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-mirrored",
            12.0,
            "paid",
            Some("remote-order-mirrored"),
        );
        insert_completed_payment(&conn, "payment-mirrored", "order-mirrored", "card", 12.0);

        let coverage = capture_proven_payment_coverage(&conn, "order-mirrored").unwrap();
        assert_eq!(coverage.missing_cents, 0);
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-mirrored", 12.0, Some("extra napkins")),
            EditSettlementActionPayload::None,
            "2026-09-29T13:20:00Z",
        )
        .expect("apply edit");
        assert_eq!(response["paymentStatus"], "paid");
        assert_eq!(
            queued_order_push(&conn, "order-mirrored")["paymentMethod"],
            "card"
        );
    }

    #[test]
    fn only_server_known_orders_that_claim_money_they_do_not_hold_need_a_restore() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "needs-restore",
            7.0,
            "paid",
            Some("remote-needs-restore"),
        );
        seed_order(
            &conn,
            "partial-needs-restore",
            7.0,
            "partially_paid",
            Some("remote-partial"),
        );
        seed_order(&conn, "local-only", 7.0, "paid", None);
        seed_order(&conn, "unpaid", 7.0, "pending", Some("remote-unpaid"));
        seed_order(&conn, "mirrored", 7.0, "paid", Some("remote-mirrored"));
        insert_completed_payment(&conn, "payment-mirrored-7", "mirrored", "cash", 7.0);
        seed_order(&conn, "repair", 7.0, "paid", Some("remote-repair"));
        conn.execute(
            "UPDATE orders SET order_context = 'repair_settlement' WHERE id = 'repair'",
            [],
        )
        .unwrap();

        for (order_id, expected) in [
            ("needs-restore", true),
            ("partial-needs-restore", true),
            ("local-only", false),
            ("unpaid", false),
            ("mirrored", false),
            ("repair", false),
            ("missing-order", false),
        ] {
            assert_eq!(
                order_needs_ledger_restore_before_payment_decision(&conn, order_id).unwrap(),
                expected,
                "{order_id}"
            );
        }
    }

    /// A row of `GET /api/pos/payments?order_id=` as the server answers it.
    fn server_payment(
        id: &str,
        remote_order_id: &str,
        method: &str,
        amount: f64,
        status: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "order_id": remote_order_id,
            "payment_method": method,
            "amount": amount,
            "status": status,
            "currency": "EUR",
            "created_at": "2026-09-29T11:05:20Z",
            "updated_at": "2026-09-29T11:30:00Z",
        })
    }

    fn completed_local_payments(conn: &Connection, order_id: &str) -> Vec<(String, i64)> {
        let mut stmt = conn
            .prepare(
                "SELECT method, COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))
                 FROM order_payments WHERE order_id = ?1 AND status = 'completed'
                 ORDER BY created_at, id",
            )
            .unwrap();
        stmt.query_map(params![order_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[tokio::test]
    async fn the_server_ledger_is_restored_before_the_edit_decides() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_order(
                &conn,
                "order-restore",
                13.0,
                "paid",
                Some("remote-order-restore"),
            );
        }

        let outcome = restore_payment_ledger_before_payment_decision_with(
            &db,
            "order-restore",
            LedgerRestoreStep::Write,
            Duration::from_secs(1),
            |remote_order_id| async move {
                assert_eq!(remote_order_id, "remote-order-restore");
                Ok(vec![server_payment(
                    "payment-restored",
                    &remote_order_id,
                    "card",
                    13.0,
                    "completed",
                )])
            },
        )
        .await;
        assert_eq!(outcome, LedgerRestoreOutcome::Restored(1));

        let conn = db.conn.lock().unwrap();
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-restore", 13.0, Some("to go")),
            EditSettlementActionPayload::None,
            "2026-09-29T14:31:00Z",
        )
        .expect("apply edit after restore");
        assert_eq!(response["paymentStatus"], "paid");
        let push = queued_order_push(&conn, "order-restore");
        assert_eq!(push["paymentStatus"], "paid");
        assert_eq!(
            push["paymentMethod"], "card",
            "the tender comes from the restored row, as recorded"
        );
    }

    #[tokio::test]
    async fn an_unreachable_or_slow_server_leaves_the_proven_status_in_place() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_order(
                &conn,
                "order-offline",
                7.0,
                "paid",
                Some("remote-order-offline"),
            );
            seed_order(&conn, "order-slow", 7.0, "paid", Some("remote-order-slow"));
            seed_order(
                &conn,
                "order-unpaid-check",
                7.0,
                "pending",
                Some("remote-unpaid-check"),
            );
        }

        let failed = restore_payment_ledger_before_payment_decision_with(
            &db,
            "order-offline",
            LedgerRestoreStep::Write,
            Duration::from_secs(1),
            |_| async { Err::<Vec<serde_json::Value>, String>("network unreachable".to_string()) },
        )
        .await;
        assert_eq!(
            failed,
            LedgerRestoreOutcome::Failed("network unreachable".to_string())
        );

        let timed_out = restore_payment_ledger_before_payment_decision_with(
            &db,
            "order-slow",
            LedgerRestoreStep::Write,
            Duration::from_millis(20),
            |_| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<Vec<serde_json::Value>, String>(Vec::new())
            },
        )
        .await;
        assert_eq!(timed_out, LedgerRestoreOutcome::TimedOut);

        let mut restore_called = false;
        let not_needed = restore_payment_ledger_before_payment_decision_with(
            &db,
            "order-unpaid-check",
            LedgerRestoreStep::Write,
            Duration::from_secs(1),
            |_| {
                restore_called = true;
                async { Ok::<Vec<serde_json::Value>, String>(Vec::new()) }
            },
        )
        .await;
        assert_eq!(not_needed, LedgerRestoreOutcome::NotNeeded);
        assert!(
            !restore_called,
            "an order that claims no money is never fetched"
        );

        let conn = db.conn.lock().unwrap();
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("order-offline", 7.0, Some("offline edit")),
            EditSettlementActionPayload::None,
            "2026-09-29T15:00:00Z",
        )
        .expect("offline edit");
        assert_eq!(response["paymentStatus"], "paid");
        assert_eq!(
            queued_order_push(&conn, "order-offline")["paymentStatus"],
            "paid"
        );
    }

    /// Review of the 29/09/2026 fixes (probe ported): shrinking a paid order
    /// whose local payment rows are missing (offline, or the restore timed
    /// out) demanded a refund of money no local row held — the refund picker
    /// had no payment to refund against and the edit could not be saved.
    #[test]
    fn a_shrunk_paid_order_whose_rows_are_missing_saves_without_a_refund() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "o-shrink", 10.0, "paid", Some("remote-o-shrink"));

        let preview =
            preview_edit_settlement_in_connection(&conn, &edit_payload("o-shrink", 8.0, None))
                .expect("preview");
        assert_eq!(preview["requiredAction"], "none", "{preview}");
        assert_eq!(preview["refundAmount"], 0.0, "{preview}");
        assert_eq!(preview["paidTotal"], 10.0, "the proven money still counts");
        assert_eq!(preview["ledgerPaidTotal"], 0.0);
        assert_eq!(
            preview["completedPayments"].as_array().map(Vec::len),
            Some(0)
        );

        // A refund cannot be asked of rows that do not exist.
        let refund: EditSettlementActionPayload = serde_json::from_value(serde_json::json!({
            "type": "refund",
            "refunds": [{ "paymentId": "no-such-payment", "amount": 2.0, "reason": "probe", "refundMethod": "cash" }],
        }))
        .unwrap();
        let error = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-shrink", 8.0, None),
            refund,
            "2026-09-29T12:00:00Z",
        )
        .expect_err("nothing to refund locally");
        assert_eq!(error, "EDIT_REFUND_AMOUNT_MISMATCH");

        // The save goes through and the order stays paid; the server ledger
        // settles the missing money later.
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-shrink", 8.0, None),
            EditSettlementActionPayload::None,
            "2026-09-29T12:01:00Z",
        )
        .expect("the shrunk order saves");
        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(response["requiredAction"], "none", "{response}");
        assert_eq!(stored_payment_status(&conn, "o-shrink"), "paid");
        assert_eq!(
            queued_order_push(&conn, "o-shrink")["paymentStatus"],
            "paid"
        );
    }

    /// When the local rows do hold more than the new total, the refund is the
    /// money THEY hold beyond it — never the proven-but-missing money.
    #[test]
    fn a_refund_is_only_asked_of_the_money_the_local_rows_hold() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        // Paid 15.00; this terminal holds a 10.00 card row, 5.00 is missing.
        seed_order(&conn, "o-mixed", 15.0, "paid", Some("remote-o-mixed"));
        insert_completed_payment(&conn, "pay-mixed-card", "o-mixed", "card", 10.0);

        let preview =
            preview_edit_settlement_in_connection(&conn, &edit_payload("o-mixed", 8.0, None))
                .expect("preview");
        assert_eq!(preview["requiredAction"], "refund", "{preview}");
        assert_eq!(preview["refundAmount"], 2.0, "{preview}");
        assert_eq!(preview["paidTotal"], 15.0);
        assert_eq!(preview["ledgerPaidTotal"], 10.0);

        // The pre-fix amount (everything proven minus the new total) is refused.
        let refund = |amount: f64| -> EditSettlementActionPayload {
            serde_json::from_value(serde_json::json!({
                "type": "refund",
                "refunds": [{ "paymentId": "pay-mixed-card", "amount": amount, "reason": "edit", "refundMethod": "card" }],
            }))
            .unwrap()
        };
        let error = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-mixed", 8.0, None),
            refund(7.0),
            "2026-09-29T12:10:00Z",
        )
        .expect_err("the missing money is not refunded here");
        assert_eq!(error, "EDIT_REFUND_AMOUNT_MISMATCH");

        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-mixed", 8.0, None),
            refund(2.0),
            "2026-09-29T12:11:00Z",
        )
        .expect("refund what the local rows hold");
        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(response["requiredAction"], "none", "{response}");
    }

    /// Review of the 29/09/2026 fixes (probe ported): the restore reused the
    /// payment mirror, which ignored the server row's `status` and inserted a
    /// payment another terminal had VOIDED as completed money.
    #[tokio::test]
    async fn a_voided_server_payment_is_never_restored_as_collected_money() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_order(&conn, "o-voided", 10.0, "paid", Some("remote-o-voided"));
        }

        let outcome = restore_payment_ledger_before_payment_decision_with(
            &db,
            "o-voided",
            LedgerRestoreStep::Preview,
            Duration::from_secs(2),
            |remote_order_id| async move {
                Ok(vec![
                    server_payment(
                        "remote-pay-voided",
                        &remote_order_id,
                        "card",
                        10.0,
                        "voided",
                    ),
                    server_payment(
                        "remote-pay-refunded",
                        &remote_order_id,
                        "cash",
                        10.0,
                        "refunded",
                    ),
                ])
            },
        )
        .await;
        assert_eq!(outcome, LedgerRestoreOutcome::NothingToRestore);

        let conn = db.conn.lock().unwrap();
        assert!(
            completed_local_payments(&conn, "o-voided").is_empty(),
            "voided or refunded server money is not money in hand"
        );
        let preview =
            preview_edit_settlement_in_connection(&conn, &edit_payload("o-voided", 12.0, None))
                .expect("preview");
        assert_eq!(preview["ledgerPaidTotal"], 0.0, "{preview}");
        assert_eq!(stored_payment_status(&conn, "o-voided"), "paid");
        drop(conn);
        forget_ledger_restores_for_tests();
    }

    /// The real restore path keeps the label the order proved even when the
    /// server holds only part of the money, and the edit then decides on the
    /// restored rows plus the proven remainder.
    #[tokio::test]
    async fn a_partial_server_ledger_never_lowers_the_proven_label_before_an_edit() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_order(&conn, "o-partial", 13.0, "paid", Some("remote-o-partial"));
        }

        let outcome = restore_payment_ledger_before_payment_decision_with(
            &db,
            "o-partial",
            LedgerRestoreStep::Write,
            Duration::from_secs(2),
            |remote_order_id| async move {
                Ok(vec![server_payment(
                    "remote-pay-partial",
                    &remote_order_id,
                    "cash",
                    5.0,
                    "completed",
                )])
            },
        )
        .await;
        assert_eq!(outcome, LedgerRestoreOutcome::Restored(1));

        let conn = db.conn.lock().unwrap();
        assert_eq!(
            stored_payment_status(&conn, "o-partial"),
            "paid",
            "the mirror's recompute read partially_paid; the proven label stays"
        );
        assert_eq!(
            completed_local_payments(&conn, "o-partial"),
            vec![("cash".to_string(), 500)]
        );
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-partial", 13.0, Some("no onions")),
            EditSettlementActionPayload::None,
            "2026-09-29T14:40:00Z",
        )
        .expect("apply edit");
        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(response["requiredAction"], "none", "{response}");
        assert_eq!(
            queued_order_push(&conn, "o-partial")["paymentStatus"],
            "paid"
        );
    }

    /// Review of the 29/09/2026 fixes: the 4 s bound was soft (the DB lock
    /// and credential reads ran inside the timed future) and the preview and
    /// the save each waited on the server. Only the fetch is timed now, the
    /// DB is free while it runs, and the save reuses the preview's attempt.
    #[tokio::test]
    async fn one_server_check_serves_the_preview_and_the_save_of_an_edit() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_order(&conn, "o-shared", 7.0, "paid", Some("remote-o-shared"));
        }

        let db_ref = &db;
        let preview = restore_payment_ledger_before_payment_decision_with(
            db_ref,
            "o-shared",
            LedgerRestoreStep::Preview,
            Duration::from_millis(50),
            |_| async move {
                assert!(
                    db_ref.conn.try_lock().is_ok(),
                    "no DB lock is held while the server is asked"
                );
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<Vec<serde_json::Value>, String>(Vec::new())
            },
        )
        .await;
        assert_eq!(preview, LedgerRestoreOutcome::TimedOut);

        let started = Instant::now();
        let mut asked_again = false;
        let save = restore_payment_ledger_before_payment_decision_with(
            db_ref,
            "o-shared",
            LedgerRestoreStep::Write,
            Duration::from_secs(4),
            |_| {
                asked_again = true;
                async { Ok::<Vec<serde_json::Value>, String>(Vec::new()) }
            },
        )
        .await;
        assert!(!asked_again, "the save must not ask the server again");
        assert_eq!(save, LedgerRestoreOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));

        // The save ended the edit: the next edit asks the server again.
        let mut asked = false;
        let next_edit = restore_payment_ledger_before_payment_decision_with(
            db_ref,
            "o-shared",
            LedgerRestoreStep::Preview,
            Duration::from_secs(1),
            |_| {
                asked = true;
                async { Ok::<Vec<serde_json::Value>, String>(Vec::new()) }
            },
        )
        .await;
        assert!(asked);
        assert_eq!(next_edit, LedgerRestoreOutcome::NothingToRestore);
        forget_ledger_restores_for_tests();
    }

    /// Review of the 29/09/2026 fixes: a comp (zero total) the order had
    /// settled read `pending` after any edit — no money to count — and that
    /// was pushed.
    #[test]
    fn a_comped_order_stays_paid_through_an_edit() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "o-comp", 0.0, "paid", Some("remote-o-comp"));

        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-comp", 0.0, Some("on the house")),
            EditSettlementActionPayload::None,
            "2026-09-29T16:00:00Z",
        )
        .expect("edit the comp");
        assert_eq!(response["paymentStatus"], "paid", "{response}");
        assert_eq!(stored_payment_status(&conn, "o-comp"), "paid");
        assert_eq!(queued_order_push(&conn, "o-comp")["paymentStatus"], "paid");

        let payload: OrderUpdateFinancialsPayload = serde_json::from_value(serde_json::json!({
            "orderId": "o-comp",
            "totalAmount": 0.0,
            "subtotal": 0.0,
        }))
        .unwrap();
        let (response, _) =
            update_order_financials_in_connection(&conn, &payload, "2026-09-29T16:05:00Z")
                .expect("update financials");
        assert_eq!(response["paymentStatus"], "paid", "{response}");

        // A zero-total order nobody settled is not turned into a paid one.
        seed_order(&conn, "o-zero-pending", 0.0, "pending", Some("remote-zero"));
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("o-zero-pending", 0.0, None),
            EditSettlementActionPayload::None,
            "2026-09-29T16:10:00Z",
        )
        .expect("edit the zero order");
        assert_eq!(response["paymentStatus"], "pending", "{response}");
    }

    /// Paid/unpaid order corrections, review of 06/10/2026 (fixes 1-7).
    mod corrections_20261006 {
        use super::*;
        use serde_json::json;

        const INCIDENT_ORDER: &str = "ord-06102026-00084";
        const INCIDENT_REMOTE: &str = "9a0f0c5e-6b3c-4d2e-9f61-2f0b9d6c0084";
        const ORIGINAL_LINE: &str = "7d1e2c4a-0d8b-4c1f-9a77-5b2f0e9c1a01";
        const ORIGINAL_PAYMENT: &str = "pay-original-720";
        const DIFFERENCE_PAYMENT: &str = "5ca68709-9650-4f31-8615-578c739187f1";
        const IDENTITY_REFUSAL: &str =
            "SERVER_CONFLICT: POS_ORDER_EDIT_CONFLICT: Stable client_event_id and request identity required";

        fn count(conn: &Connection, sql: &str) -> i64 {
            conn.query_row(sql, [], |row| row.get(0)).unwrap()
        }

        /// The real Tomikro case (06/10/2026, desktop 1.4.122), customer data
        /// omitted: a delivered delivery order of 7.20 with one 7.20 cash
        /// receipt, edited at 23:41:32Z to add a 4.70 line (11.90, VAT 2.30)
        /// with 4.70 collected in cash. The identity-less `orders` UPDATE was
        /// refused (409) and its payment escalated after 50 parent waits.
        fn incident(conn: &Connection) -> (String, String) {
            journaled_edit_fixture(conn, false);
            let items = json!([
                {"id":ORIGINAL_LINE,"order_item_id":ORIGINAL_LINE,"source_order_item_id":ORIGINAL_LINE,
                 "menuItemId":"11111111-aaaa-4aaa-8aaa-000000000001","name":"Κρέπα Αλμυρή","quantity":1,
                 "unit_price":7.2,"price":7.2,"total_price":7.2,"customizations":[]},
                {"id":"edit-local-1759707692000","menuItemId":"11111111-aaaa-4aaa-8aaa-000000000002",
                 "name":"Γλυκιά Κρέπα","quantity":1,"unit_price":4.7,"price":4.7,"total_price":4.7,
                 "customizations":[{"name":"Nutella","price":1.5,"quantity":1},{"name":"Banana","price":0.6,"quantity":1},
                   {"name":"Biscuit","price":0.7,"quantity":1}]}
            ]);
            conn.execute("INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,items,total_amount,total_amount_cents,subtotal,subtotal_cents,tax_amount,status,payment_status,order_type,sync_status,version,remote_version,created_at,updated_at)
                VALUES(?1,?2,'edit-org','edit-branch','11111111-1111-4111-8111-111111111111',?3,11.9,1190,11.9,1190,2.3,'delivered','paid','delivery','pending',2,2,'2026-10-05T23:40:10Z','2026-10-05T23:41:32Z')",
                params![INCIDENT_ORDER, INCIDENT_REMOTE, items.to_string()]).unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,remote_payment_id,idempotency_key,created_at,updated_at)
                VALUES(?1,?2,'cash',7.2,720,'EUR','completed','synced','applied','manual','b1b1b1b1-0000-4000-8000-000000000720','payment:pay-original-720','2026-10-05T23:40:34Z','2026-10-05T23:40:34Z')",
                params![ORIGINAL_PAYMENT, INCIDENT_ORDER]).unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,created_at,updated_at)
                VALUES(?1,?2,'cash',4.7,470,'EUR','completed','pending','waiting_parent','manual','2026-10-05T23:41:32Z','2026-10-05T23:41:32Z')",
                params![DIFFERENCE_PAYMENT, INCIDENT_ORDER]).unwrap();
            // The exact payload `enqueue_order_edit_sync` wrote in 1.4.122.
            let parent = json!({"orderId":INCIDENT_ORDER,"items":items,"orderNotes":null,"totalAmount":11.9,
                "total_amount_cents":1190,"subtotal":11.9,"subtotal_cents":1190,"paymentStatus":"paid","paymentMethod":"cash",
                "taxAmount":2.3,"tax_amount_cents":230}).to_string();
            conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,attempts,priority,module_type,conflict_strategy,version,status,error_message)
                VALUES('legacy-parent-row','orders',?1,'UPDATE',?2,'edit-org','2026-10-05T23:41:32.511+00:00',0,0,'orders','server-wins',1,'conflict',?3)",
                params![INCIDENT_ORDER, parent, IDENTITY_REFUSAL]).unwrap();
            let child = json!({"paymentId":DIFFERENCE_PAYMENT,"orderId":INCIDENT_ORDER,"method":"cash","amount":4.7,"amount_cents":470,
                "currency":"EUR","paymentOrigin":"manual","collectedBy":"cashier_drawer","staffShiftId":"edit-shift","items":[]}).to_string();
            conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,attempts,priority,module_type,conflict_strategy,version,status,error_message)
                VALUES('legacy-payment-row','payments',?1,'INSERT',?2,'edit-org','2026-10-05T23:41:32.511+00:00',50,1,'payment','manual',1,'conflict',
                'Deferred too many times (50x \"Waiting for parent order update sync\"); escalated to conflict')",
                params![DIFFERENCE_PAYMENT, child]).unwrap();
            (parent, child)
        }

        #[test]
        fn legacy_1_4_122_edit_is_retried_unchanged_and_its_payment_released_once_acknowledged() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let (parent, child) = incident(&conn);
            // The refused row goes back in line byte-for-byte: the server derives
            // the legacy event from the unchanged request (hotfix PR #329).
            assert_eq!(
                crate::edit_settlement_recovery::requeue_legacy_edits(&conn).unwrap(),
                1
            );
            let row: (String, i64, Option<String>, String) = conn.query_row("SELECT status,attempts,error_message,data FROM parity_sync_queue WHERE id='legacy-parent-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
            assert_eq!(row, ("pending".into(), 0, None, parent.clone()));
            let guard: (i64, String) = conn.query_row("SELECT attempts,audit_json FROM legacy_edit_replays_v1 WHERE queue_id='legacy-parent-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert_eq!(guard.0, 1);
            assert!(
                guard.1.contains("\"status\":\"conflict\"")
                    && guard.1.contains("Stable client_event_id"),
                "{}",
                guard.1
            );
            // Persisted cooldown: no second requeue inside the window.
            assert_eq!(
                crate::edit_settlement_recovery::requeue_legacy_edits(&conn).unwrap(),
                0
            );
            // The PATCH is the identity-less legacy request, not a rewritten one.
            let canonical = json!({"success":true,"data":{"id":INCIDENT_REMOTE,"organization_id":"edit-org","branch_id":"edit-branch",
                "terminal_id":"11111111-1111-4111-8111-111111111111","version":3,"status":"delivered","order_type":"delivery",
                "total_amount":11.9,"payment_status":"partially_paid","items":[]}});
            let sent =
                crate::sync_queue::apply_ack_for_test(&conn, "orders", INCIDENT_ORDER, &canonical)
                    .unwrap();
            assert!(sent.get("client_event_id").is_none(), "{sent}");
            assert!(sent.get("settlement_context").is_none(), "{sent}");
            assert_eq!(sent["items"].as_array().unwrap().len(), 2, "{sent}");
            // Released: the parked difference row is back in line, unchanged.
            let payment: (String, i64, Option<String>, String) = conn.query_row("SELECT status,attempts,error_message,data FROM parity_sync_queue WHERE id='legacy-payment-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
            assert_eq!(payment, ("pending".into(), 0, None, child));
            // It syncs idempotently on its original identity and records nothing new.
            let wire = crate::sync_queue::apply_ack_for_test(
                &conn,
                "payments",
                DIFFERENCE_PAYMENT,
                &json!({"success":true,"payment_id":"c0ffee00-0000-4000-8000-000000000470"}),
            )
            .unwrap();
            assert_eq!(
                wire["idempotency_key"],
                format!("payment:{DIFFERENCE_PAYMENT}")
            );
            assert_eq!(wire["payment_id"], DIFFERENCE_PAYMENT);
            assert_eq!(wire["amount_cents"], 470);
            assert_eq!(
                count(
                    &conn,
                    &format!(
                        "SELECT COUNT(*) FROM order_payments WHERE order_id='{INCIDENT_ORDER}'"
                    )
                ),
                2
            );
            assert_eq!(count(&conn, &format!("SELECT SUM(amount_cents) FROM order_payments WHERE order_id='{INCIDENT_ORDER}'")), 1190);
            assert_eq!(count(&conn, &format!("SELECT COUNT(*) FROM order_payments WHERE order_id='{INCIDENT_ORDER}' AND remote_payment_id IS NULL")), 0);
            assert_eq!(count(&conn, &format!("SELECT COUNT(*) FROM parity_sync_queue WHERE record_id IN ('{INCIDENT_ORDER}','{DIFFERENCE_PAYMENT}')")), 0);
        }

        #[test]
        fn legacy_edit_refused_by_the_new_server_is_named_for_a_manager_and_never_retried() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let (parent, _) = incident(&conn);
            conn.execute("UPDATE parity_sync_queue SET error_message='SERVER_CONFLICT: POS_ORDER_EDIT_CONFLICT: A newer canonical edit exists' WHERE id='legacy-parent-row'",[]).unwrap();
            assert_eq!(
                crate::edit_settlement_recovery::requeue_legacy_edits(&conn).unwrap(),
                0
            );
            assert_eq!(
                crate::edit_settlement_recovery::mark_legacy_edits_for_review(&conn).unwrap(),
                1
            );
            assert_eq!(
                crate::edit_settlement_recovery::mark_legacy_edits_for_review(&conn).unwrap(),
                0
            );
            let row: (String, String, String) = conn.query_row("SELECT status,error_message,data FROM parity_sync_queue WHERE id='legacy-parent-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            assert_eq!(row.0, "conflict");
            assert!(
                row.1.starts_with("LEGACY_EDIT_REVIEW_REQUIRED")
                    && row.1.contains("newer canonical edit"),
                "{}",
                row.1
            );
            assert_eq!(row.2, parent);
            assert_eq!(
                crate::edit_settlement_recovery::capture_preflight(&conn, INCIDENT_ORDER)
                    .unwrap_err(),
                "LEGACY_EDIT_REVIEW_REQUIRED"
            );
            // Its payment stays held; nothing is sent, voided or recorded.
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue WHERE id='legacy-payment-row' AND status='conflict'"), 1);
            assert_eq!(
                count(
                    &conn,
                    &format!(
                        "SELECT COUNT(*) FROM order_payments WHERE order_id='{INCIDENT_ORDER}'"
                    )
                ),
                2
            );
        }

        #[test]
        fn identity_less_item_edit_is_refused_before_any_write() {
            let mut payload = edit_payload("legacy-edit", 10.5, None);
            assert_eq!(
                refuse_identity_less_item_edit(&payload).unwrap_err(),
                "EDIT_SETTLEMENT_ID_REQUIRED"
            );
            payload.client_event_id = Some("identified".into());
            assert!(refuse_identity_less_item_edit(&payload).is_ok());
        }

        fn acknowledged_edit(conn: &Connection, request: &mut Value) -> (Value, String) {
            conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
            prepare_fresh_canonical_edit(conn, request, 3);
            let response = run_journaled_edit(conn, request).unwrap();
            assert_eq!(response["success"], true, "{response}");
            let frozen = queued_order_push(conn, "legacy-edit");
            let payment = frozen["settlement_context"]["payments"][0]["payment_id"]
                .as_str()
                .unwrap()
                .to_string();
            (frozen, payment)
        }

        fn discounted_answer(frozen: &Value, payment: &str) -> Value {
            let mut items = frozen["items"].clone();
            items[1]["id"] = json!("55555555-5555-4555-8555-555555555555");
            // The server spreads an order-level discount over the lines.
            items[0]["total_price"] = json!(5.7);
            items[1]["total_price"] = json!(4.8);
            json!({"success":true,"data":{"id":"44444444-4444-4444-8444-444444444444","organization_id":"edit-org","branch_id":"edit-branch",
                "terminal_id":"11111111-1111-4111-8111-111111111111","version":4,"status":"pending","order_type":"pickup","items":items,
                "total_amount":10.5,"subtotal":11.3,"tax_amount":0,"discount_amount":0.8,"delivery_fee":0,"tip_amount":0,
                "notes":null,"special_instructions":null,"customer_id":"66666666-6666-4666-8666-666666666666",
                "customer_name":"Maria","customer_phone":"6900000000",
                "edit_settlement":{"version":1,"client_event_id":"edit-event","payments":[{"payment_id":"77777777-7777-4777-8777-777777777770",
                    "local_payment_id":payment,"amount_cents":450}],"refunds":[]}}})
        }

        #[test]
        fn paid_edit_ack_accepts_allocated_discount_and_linked_customer_but_refuses_another_money_outcome(
        ) {
            let _keyring = crate::tests::fake_keyring::install_empty();
            for scenario in ["accepted", "total", "receipt", "quantity", "product"] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                let mut request = journaled_edit_fixture(&conn, false);
                request["orderUpdates"] =
                    json!({"customerId":null,"customerName":"Maria","customerPhone":"6900000000"});
                let (frozen, payment) = acknowledged_edit(&conn, &mut request);
                let mut answer = discounted_answer(&frozen, &payment);
                match scenario {
                    "total" => answer["data"]["total_amount"] = json!(11.0),
                    "receipt" => {
                        answer["data"]["edit_settlement"]["payments"][0]["amount_cents"] =
                            json!(400)
                    }
                    "quantity" => answer["data"]["items"][1]["quantity"] = json!(2),
                    "product" => {
                        answer["data"]["items"][1]["menu_item_id"] =
                            json!("99999999-9999-4999-8999-999999999999")
                    }
                    _ => {}
                }
                let result =
                    crate::sync_queue::apply_ack_for_test(&conn, "orders", "legacy-edit", &answer);
                let state: (String, i64, Option<String>) = conn.query_row("SELECT items,COALESCE(remote_version,0),customer_id FROM orders WHERE id='legacy-edit'",[],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
                if scenario == "accepted" {
                    result.unwrap();
                    assert_eq!(
                        serde_json::from_str::<Value>(&state.0).unwrap(),
                        answer["data"]["items"]
                    );
                    assert_eq!(state.1, 4);
                    assert_eq!(
                        state.2.as_deref(),
                        Some("66666666-6666-4666-8666-666666666666")
                    );
                    // The confirmed money is unchanged: 6.00 original + 4.50 difference.
                    assert_eq!(count(&conn, "SELECT SUM(amount_cents) FROM order_payments WHERE order_id='legacy-edit'"), 1050);
                } else {
                    assert!(
                        result
                            .unwrap_err()
                            .contains("EDIT_SETTLEMENT_ACK_CANONICAL_SNAPSHOT_REQUIRED"),
                        "{scenario}"
                    );
                    assert_ne!(state.1, 4, "{scenario}");
                }
            }
        }

        #[test]
        fn header_ack_adopts_a_server_linked_customer() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            journaled_edit_fixture(&conn, false);
            conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
            let edit = json!({"orderId":"legacy-edit","customerId":null,"customerName":"Maria","customerPhone":"6900000000","deliveryAddress":"","expectedVersion":1});
            update_customer_headers_in_connection(&conn, edit, Some(&header_test_proof(&conn, 1)))
                .unwrap();
            let mut canonical =
                crate::edit_settlement_recovery::capture_order_headers(&conn, "legacy-edit")
                    .unwrap();
            canonical["id"] = json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
            canonical["organization_id"] = json!("edit-org");
            canonical["branch_id"] = json!("edit-branch");
            canonical["version"] = json!(2);
            canonical["status"] = json!("pending");
            canonical["customer_id"] = json!("cccccccc-cccc-4ccc-8ccc-cccccccccccc");
            crate::sync_queue::apply_ack_for_test(
                &conn,
                "orders",
                "legacy-edit",
                &json!({"success":true,"data":canonical}),
            )
            .unwrap();
            let state: (i64, Option<String>) = conn
                .query_row(
                    "SELECT remote_version,customer_id FROM orders WHERE id='legacy-edit'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                state,
                (2, Some("cccccccc-cccc-4ccc-8ccc-cccccccccccc".into()))
            );
        }

        // 06/10/2026 (Tomikro): a contact correction of a linked delivery
        // order queued the name and phone without the customer id; the server
        // refused to create a second customer for that phone ("select it
        // explicitly") every two minutes, and the queued row held the Z.
        #[test]
        fn header_correction_keeps_the_recorded_customer_link_when_the_request_names_none() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            journaled_edit_fixture(&conn, false);
            conn.execute("UPDATE orders SET customer_id='77777777-7777-4777-8777-777777777777' WHERE id='legacy-edit'",[]).unwrap();
            let edit = json!({"orderId":"legacy-edit","customerName":"Μαριλένα","customerPhone":"6955391363","deliveryAddress":"","deliveryFloor":"2","expectedVersion":1});
            update_customer_headers_in_connection(&conn, edit, Some(&header_test_proof(&conn, 1)))
                .unwrap();
            let queue = queued_order_push(&conn, "legacy-edit");
            assert_eq!(queue["customer_id"], "77777777-7777-4777-8777-777777777777");
            assert_eq!(queue["customer_phone"], "6955391363");
            let linked: Option<String> = conn
                .query_row(
                    "SELECT customer_id FROM orders WHERE id='legacy-edit'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                linked.as_deref(),
                Some("77777777-7777-4777-8777-777777777777")
            );
        }

        #[test]
        fn header_correction_never_sends_a_local_customer_id() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            journaled_edit_fixture(&conn, false);
            conn.execute(
                "UPDATE orders SET customer_id='local-customer-1' WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
            let edit = json!({"orderId":"legacy-edit","customerName":"Maria","customerPhone":"6900000000","deliveryAddress":"","expectedVersion":1});
            update_customer_headers_in_connection(&conn, edit, Some(&header_test_proof(&conn, 1)))
                .unwrap();
            let queue = queued_order_push(&conn, "legacy-edit");
            assert!(queue.get("customer_id").is_none(), "{queue}");
        }

        #[test]
        fn settlement_original_total_is_the_verified_total_not_a_stale_cents_cache() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            // A canonical pull refreshed the REAL total; the cents cache is stale.
            conn.execute(
                "UPDATE orders SET total_amount_cents=550 WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
            assert_eq!(
                capture_proven_payment_coverage(&conn, "legacy-edit")
                    .unwrap()
                    .missing_cents,
                0
            );
            let answer = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(answer["success"], true, "{answer}");
            let context = &queued_order_push(&conn, "legacy-edit")["settlement_context"];
            assert_eq!(context["original_total_cents"], 600, "{context}");
            assert_eq!(context["original_paid_cents"], 600);
            assert_eq!(context["payments"][0]["amount_cents"], 450);
        }

        #[test]
        fn a_confirmed_edit_refused_by_its_first_checks_is_journaled_held_and_then_requoted_once() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            let (payload, action) =
                parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
            // The canonical order changed while the picker was open: the first
            // attempt checks refuse AFTER the operator confirmed the cash.
            let refused = apply_journaled_edit_settlement_admitted(
                &conn,
                "legacy-edit",
                &payload,
                action,
                &request,
                "2026-10-06T10:00:00Z",
                |_| Err("EDIT_CANONICAL_ORIGINAL_CHANGED".into()),
            )
            .unwrap();
            assert_eq!(refused["success"], false);
            assert_eq!(refused["code"], "EDIT_SETTLEMENT_NOT_APPLIED");
            assert_eq!(refused["requoteAllowed"], true);
            assert_eq!(
                crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
                    .unwrap()
                    .unwrap()["state"],
                "refused"
            );
            // The declared money is traced: the Z is held and nothing was recorded.
            assert_eq!(
                crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                    .unwrap(),
                vec!["legacy-edit"]
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert!(crate::edit_settlement_recovery::proven_not_applied(
                &conn,
                "legacy-edit",
                "edit-event"
            )
            .unwrap());
            // An unrelated new attempt still waits for the original.
            let mut unrelated = request.clone();
            unrelated["client_event_id"] = json!("unrelated-event");
            assert_eq!(
                run_journaled_edit(&conn, &unrelated).unwrap_err(),
                "ORDER_EDIT_SETTLEMENT_PENDING"
            );
            assert!(crate::edit_settlement_recovery::inspect(
                &conn,
                "unrelated-event",
                "legacy-edit"
            )
            .unwrap()
            .is_none());
            // A re-quote names the attempt it replaces and records the money once.
            let mut requote = request.clone();
            requote["client_event_id"] = json!("requote-event");
            requote["supersedes_client_event_id"] = json!("edit-event");
            let applied = run_journaled_edit(&conn, &requote).unwrap();
            assert_eq!(applied["success"], true, "{applied}");
            assert_eq!(
                crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
                    .unwrap()
                    .unwrap()["state"],
                "superseded"
            );
            assert!(
                crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 2);
            assert_eq!(
                count(&conn, "SELECT SUM(amount_cents) FROM order_payments"),
                1050
            );
            // The replaced attempt can never run again.
            assert_eq!(
                run_journaled_edit(&conn, &request).unwrap()["code"],
                "EDIT_SETTLEMENT_CLOSED"
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 2);
        }

        #[test]
        fn a_manager_closes_an_attempt_that_can_never_apply_without_recording_money() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            let (payload, action) =
                parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
            apply_journaled_edit_settlement_admitted(
                &conn,
                "legacy-edit",
                &payload,
                action,
                &request,
                "2026-10-06T10:00:00Z",
                |_| Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into()),
            )
            .unwrap();
            let approval = json!({"approvedBy":"manager-1","via":"manager_pin"});
            assert_eq!(
                crate::edit_settlement_recovery::reconcile_unapplied(
                    &conn,
                    "legacy-edit",
                    "edit-event",
                    &approval,
                    " "
                )
                .unwrap_err(),
                "EDIT_RECONCILIATION_REASON_REQUIRED"
            );
            let closed = crate::edit_settlement_recovery::reconcile_unapplied(
                &conn,
                "legacy-edit",
                "edit-event",
                &approval,
                "Cash was handed back",
            )
            .unwrap();
            assert_eq!(closed["state"], "reconciled");
            assert_eq!(closed["audit"]["charged"], false);
            assert!(
                crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
                ),
                1
            );
            assert_eq!(
                conn.query_row(
                    "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                    [],
                    |r| r.get::<_, f64>(0)
                )
                .unwrap(),
                6.0
            );
            // Idempotent; an applied attempt is never reconcilable.
            assert_eq!(
                crate::edit_settlement_recovery::reconcile_unapplied(
                    &conn,
                    "legacy-edit",
                    "edit-event",
                    &approval,
                    "again"
                )
                .unwrap()["replayed"],
                true
            );
            let mut applied = request.clone();
            applied["client_event_id"] = json!("applied-event");
            assert_eq!(
                run_journaled_edit(&conn, &applied).unwrap()["success"],
                true
            );
            assert_eq!(
                crate::edit_settlement_recovery::reconcile_unapplied(
                    &conn,
                    "legacy-edit",
                    "applied-event",
                    &approval,
                    "no"
                )
                .unwrap_err(),
                "EDIT_RECONCILIATION_NOT_PROVEN"
            );
        }

        fn refuse_confirmed_edit(conn: &Connection, request: &Value, admission: bool) -> Value {
            crate::edit_settlement_recovery::run(
                conn,
                "legacy-edit",
                request,
                |_| {
                    if admission {
                        Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into())
                    } else {
                        Ok(())
                    }
                },
                |_| Err("EDIT_COLLECTION_AMOUNT_MISMATCH".into()),
            )
            .unwrap()
        }

        fn edit_journal(conn: &Connection, event: &str) -> Value {
            crate::edit_settlement_recovery::inspect(conn, event, "legacy-edit")
                .unwrap()
                .unwrap()
        }

        // The legacy incident left two refused rows with no committed replacement.
        fn legacy_held_chain(conn: &Connection) -> Value {
            let request = journaled_edit_fixture(conn, false);
            refuse_confirmed_edit(conn, &request, true);
            let mut latest = request.clone();
            latest["client_event_id"] = json!("chain-b");
            latest["supersedes_client_event_id"] = json!("edit-event");
            conn.execute("INSERT INTO edit_settlement_attempts_v1
                SELECT organization_id,branch_id,terminal_id,'chain-b',order_id,?1,'refused',response_json,created_at
                FROM edit_settlement_attempts_v1 WHERE client_event_id='edit-event'",
                [latest.to_string()]).unwrap();
            latest
        }

        #[test]
        #[serial_test::serial]
        fn cashier_discards_a_proven_live_chain_without_pin_with_audit_and_closed_replay() {
            let _isolation = crate::repairs::isolate_lifecycle_for_test();
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let (request, before) = {
                let conn = db.conn.lock().unwrap();
                let request = legacy_held_chain(&conn);
                conn.execute(
                    "UPDATE staff_shifts SET staff_name='Maria' WHERE id='edit-shift'",
                    [],
                )
                .unwrap();
                db::set_setting(
                    &conn,
                    "staff",
                    "staff_pin_hash",
                    &bcrypt::hash("4321", 4).unwrap(),
                )
                .unwrap();
                (request, preview_database_snapshot(&conn).1)
            };
            let auth = crate::auth::AuthState::new();
            crate::auth::login(Some(json!({"pin":"4321"})), &db, &auth).unwrap();
            // The ordinary staff login is enough. No privileged/PIN grant.
            let answer = reconcile_unapplied_edit_settlement(&db,&auth,&json!({"orderId":"legacy-edit",
                "reconcile":{"decision":"discard_by_cashier","moneyChangedHands":false,"scope":"order"}})).unwrap();
            assert_eq!(answer["success"], true);
            assert_eq!(answer["closedEvents"].as_array().unwrap().len(), 2);
            let conn = db.conn.lock().unwrap();
            assert_eq!(preview_database_snapshot(&conn).1, before);
            assert!(crate::edit_settlement_recovery::pending_financial_events(
                &conn,
                "legacy-edit"
            )
            .unwrap()
            .is_empty());
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
                ),
                2
            );
            let audit: String = conn.query_row("SELECT audit_json FROM edit_settlement_reconciliations_v1 WHERE client_event_id='edit-event'",[],|row|row.get(0)).unwrap();
            let audit: Value = serde_json::from_str(&audit).unwrap();
            assert_eq!(audit["decision"], "discarded_by_cashier");
            assert_eq!(audit["actor"]["staffId"], "cashier");
            assert_eq!(audit["actor"]["name"], "Maria");
            assert_eq!(audit["action"], "collect");
            assert_eq!(
                audit["methods"],
                json!([{"method":"cash","amountCents":450}])
            );
            assert_eq!(audit["charged"], false);
            assert_eq!(
                run_journaled_edit(&conn, &request).unwrap()["code"],
                "EDIT_SETTLEMENT_CLOSED"
            );
        }

        #[test]
        fn cashier_discard_requires_exact_false_and_an_on_shift_session() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            legacy_held_chain(&conn);
            let events =
                crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                    .unwrap();
            for declared in [
                None,
                Some(json!(true)),
                Some(json!("false")),
                Some(json!(0)),
                Some(Value::Null),
            ] {
                assert_eq!(
                    crate::edit_settlement_recovery::discard_by_cashier(
                        &conn,
                        "legacy-edit",
                        &events,
                        true,
                        &json!({"staffId":"staff-user"}),
                        declared.as_ref()
                    )
                    .unwrap_err(),
                    "EDIT_DISCARD_MONEY_DECLARED"
                );
            }
            assert_eq!(
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &Value::Null,
                    Some(&json!(false))
                )
                .unwrap_err(),
                "STAFF_SESSION_EXPIRED"
            );
            assert_eq!(
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &json!({"staffId":"somebody-else"}),
                    Some(&json!(false))
                )
                .unwrap_err(),
                "CASHIER_REQUIRED"
            );
            conn.execute("UPDATE staff_shifts SET status='closed'", [])
                .unwrap();
            assert_eq!(
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &json!({"staffId":"staff-user"}),
                    Some(&json!(false))
                )
                .unwrap_err(),
                "CASHIER_REQUIRED"
            );
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
        }

        #[test]
        fn cashier_discard_refuses_an_admitted_card_provider_but_not_plain_card() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            for connected in [false, true] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                let mut request = journaled_edit_fixture(&conn, false);
                request["action"]["payments"][0]["method"] = json!("card");
                refuse_confirmed_edit(&conn, &request, true);
                if connected {
                    crate::device_admission::admit_for_test(&conn, &["payment_terminal"]);
                }
                assert_eq!(
                    crate::device_admission::is_admitted(&conn, "payment_terminal"),
                    connected
                );
                let answer = crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &["edit-event".into()],
                    false,
                    &json!({"staffId":"staff-user"}),
                    Some(&json!(false)),
                );
                if connected {
                    assert_eq!(answer.unwrap_err(), "EDIT_DISCARD_PROVIDER_CHECK_REQUIRED");
                    assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
                } else {
                    assert_eq!(answer.unwrap()["state"], "reconciled");
                }
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            }
        }

        #[test]
        fn cashier_discard_refuses_unproven_or_changed_event_sets_without_partial_closure() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            for changed_set in [false, true] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                legacy_held_chain(&conn);
                let mut events =
                    crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                        .unwrap();
                if changed_set {
                    events.pop();
                } else {
                    conn.execute("UPDATE order_payments SET idempotency_key='edit:chain-b:payment:0' WHERE id='original-six'",[]).unwrap();
                }
                assert_eq!(
                    crate::edit_settlement_recovery::discard_by_cashier(
                        &conn,
                        "legacy-edit",
                        &events,
                        true,
                        &json!({"staffId":"staff-user"}),
                        Some(&json!(false))
                    )
                    .unwrap_err(),
                    "EDIT_RECONCILIATION_NOT_PROVEN"
                );
                assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
                assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
            }
        }

        #[test]
        fn cashier_discard_audit_failure_rolls_back_the_whole_chain() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            legacy_held_chain(&conn);
            conn.execute_batch(
                "CREATE TRIGGER discard_second_refusal BEFORE UPDATE ON edit_settlement_attempts_v1
                WHEN NEW.client_event_id='edit-event' AND NEW.state='reconciled'
                BEGIN SELECT RAISE(ABORT,'test constraint'); END;",
            )
            .unwrap();
            let events =
                crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                    .unwrap();
            assert_eq!(
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &json!({"staffId":"staff-user"}),
                    Some(&json!(false))
                )
                .unwrap_err(),
                "EDIT_LOCAL_STORAGE_CONSTRAINT"
            );
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
            assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
        }

        #[test]
        fn z_data_lists_cashier_discard_audits_in_its_scoped_window() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            {
                let conn = db.conn.lock().unwrap();
                legacy_held_chain(&conn);
                conn.execute(
                    "UPDATE orders SET order_number='00055' WHERE id='legacy-edit'",
                    [],
                )
                .unwrap();
                let opened = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
                conn.execute(
                    "UPDATE staff_shifts SET staff_name='Maria',check_in_time=?1,created_at=?1,updated_at=?1 WHERE id='edit-shift'",
                    [opened],
                )
                .unwrap();
                let events =
                    crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                        .unwrap();
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &json!({"staffId":"staff-user"}),
                    Some(&json!(false)),
                )
                .unwrap();
                // Neither another terminal nor an earlier window may leak in.
                conn.execute("UPDATE edit_settlement_reconciliations_v1 SET terminal_id='other-till' WHERE client_event_id='chain-b'",[]).unwrap();
                let rows = crate::edit_settlement_recovery::discarded_corrections(
                    &conn,
                    "edit-branch",
                    "2000-01-01T00:00:00Z",
                    "2100-01-01T00:00:00Z",
                )
                .unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["amountCents"], 450);
                assert_eq!(rows[0]["orderNumber"], "00055");
                assert_eq!(rows[0]["actorName"], "Maria");
                assert!(crate::edit_settlement_recovery::discarded_corrections(
                    &conn,
                    "other-branch",
                    "2000-01-01T00:00:00Z",
                    "2100-01-01T00:00:00Z"
                )
                .unwrap()
                .is_empty());
                assert!(crate::edit_settlement_recovery::discarded_corrections(
                    &conn,
                    "edit-branch",
                    "2000-01-01T00:00:00Z",
                    "2001-01-01T00:00:00Z"
                )
                .unwrap()
                .is_empty());
            }
            let preview = crate::zreport::preview_z_report_for_date(
                &db,
                &json!({"branchId":"edit-branch",
                "date":chrono::Utc::now().format("%Y-%m-%d").to_string()}),
            )
            .unwrap();
            assert_eq!(
                preview["report"]["reportJson"]["discardedCorrections"]
                    .as_array()
                    .unwrap()
                    .len(),
                1,
                "{preview}"
            );
        }

        #[test]
        fn renewal_supersedes_the_whole_held_chain_even_when_it_is_refused() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            // Both failure boundaries must leave the replacement committed.
            for admission in [false, true] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                let a = journaled_edit_fixture(&conn, false);
                refuse_confirmed_edit(&conn, &a, true);
                let mut b = a.clone();
                b["client_event_id"] = json!("chain-b");
                b["supersedes_client_event_id"] = json!("edit-event");
                assert_eq!(
                    refuse_confirmed_edit(&conn, &b, admission)["success"],
                    false
                );
                assert_eq!(edit_journal(&conn, "edit-event")["state"], "superseded");
                assert_eq!(
                    edit_journal(&conn, "edit-event")["response"]["supersededBy"],
                    "chain-b"
                );
                assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
                assert_eq!(
                    crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                        .unwrap(),
                    vec!["chain-b"]
                );
                // An exact refused replay still reaches its original failure;
                // its already committed replacement is never reopened.
                assert_eq!(
                    refuse_confirmed_edit(&conn, &b, admission)["success"],
                    false
                );
                let mut c = a.clone();
                c["client_event_id"] = json!("chain-c");
                c["supersedes_client_event_id"] = json!("chain-b");
                let applied = run_journaled_edit(&conn, &c).unwrap();
                assert_eq!(applied["success"], true, "{applied}");
                assert_eq!(edit_journal(&conn, "edit-event")["state"], "superseded");
                assert_eq!(edit_journal(&conn, "chain-b")["state"], "superseded");
                assert_eq!(edit_journal(&conn, "chain-c")["state"], "applied");
                assert!(crate::edit_settlement_recovery::pending_financial_events(
                    &conn,
                    "legacy-edit"
                )
                .unwrap()
                .is_empty());
                assert_eq!(
                    run_journaled_edit(&conn, &a).unwrap()["code"],
                    "EDIT_SETTLEMENT_CLOSED"
                );
                assert_eq!(run_journaled_edit(&conn, &c).unwrap(), applied);
            }
        }

        #[test]
        fn renewal_naming_only_the_latest_also_closes_older_proven_attempts() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = legacy_held_chain(&conn);
            request["client_event_id"] = json!("chain-c");
            request["supersedes_client_event_id"] = json!("chain-b");
            let preview =
                parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
            assert_eq!(
                preview_edit_settlement_superseding(&conn, &preview, &["chain-b".into()]).unwrap()
                    ["requiredAction"],
                "collect"
            );
            let applied = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(applied["success"], true, "{applied}");
            for event in ["edit-event", "chain-b"] {
                assert_eq!(edit_journal(&conn, event)["state"], "superseded");
                assert_eq!(
                    edit_journal(&conn, event)["response"]["supersededBy"],
                    "chain-c"
                );
            }
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 2);
        }

        #[test]
        fn renewal_never_closes_an_attempt_that_is_not_proven_unapplied() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = legacy_held_chain(&conn);
            conn.execute("UPDATE order_payments SET idempotency_key='edit:edit-event:payment:0' WHERE id='original-six'", []).unwrap();
            let before_a = edit_journal(&conn, "edit-event");
            let before_b = edit_journal(&conn, "chain-b");
            request["client_event_id"] = json!("chain-c");
            request["supersedes_client_event_id"] = json!("chain-b");
            assert_eq!(
                run_journaled_edit(&conn, &request).unwrap_err(),
                "ORDER_EDIT_SETTLEMENT_PENDING"
            );
            assert_eq!(edit_journal(&conn, "edit-event"), before_a);
            assert_eq!(edit_journal(&conn, "chain-b"), before_b);
            assert_eq!(
                count(&conn, "SELECT COUNT(*) FROM edit_settlement_attempts_v1"),
                2
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
        }

        #[test]
        fn startup_collapses_a_proven_chain_to_its_newest_attempt() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            // Chronological order, then event id, decide the newest.
            for different_time in [false, true] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                legacy_held_chain(&conn);
                if different_time {
                    conn.execute("UPDATE edit_settlement_attempts_v1 SET created_at='9999-01-01' WHERE client_event_id='chain-b'", []).unwrap();
                }
                let (newest, older) = if different_time {
                    ("chain-b", "edit-event")
                } else {
                    ("edit-event", "chain-b")
                };
                assert_eq!(
                    crate::edit_settlement_recovery::collapse_proven_chains_on_startup(&conn)
                        .unwrap(),
                    1
                );
                assert_eq!(edit_journal(&conn, newest)["state"], "refused");
                let closed = edit_journal(&conn, older);
                assert_eq!(closed["state"], "superseded");
                assert_eq!(closed["response"]["supersededBy"], newest);
                assert_eq!(closed["response"]["reason"], "chain_collapsed_on_startup");
                assert_eq!(
                    crate::edit_settlement_recovery::collapse_proven_chains_on_startup(&conn)
                        .unwrap(),
                    0
                );
                assert_eq!(edit_journal(&conn, older), closed);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
            }
        }

        #[test]
        fn startup_leaves_an_unproven_chain_untouched() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            legacy_held_chain(&conn);
            conn.execute("UPDATE order_payments SET idempotency_key='edit:edit-event:payment:0' WHERE id='original-six'", []).unwrap();
            let before = [
                edit_journal(&conn, "edit-event"),
                edit_journal(&conn, "chain-b"),
            ];
            for _ in 0..2 {
                assert_eq!(
                    crate::edit_settlement_recovery::collapse_proven_chains_on_startup(&conn)
                        .unwrap(),
                    0
                );
                assert_eq!(
                    [
                        edit_journal(&conn, "edit-event"),
                        edit_journal(&conn, "chain-b")
                    ],
                    before
                );
            }
        }

        #[test]
        #[serial_test::serial]
        fn a_live_orders_held_correction_closes_from_the_z_checks_with_approval() {
            let _isolation = crate::repairs::isolate_lifecycle_for_test();
            let _keyring = crate::tests::fake_keyring::install_seeded([
                ("terminal_id", "11111111-1111-4111-8111-111111111111"),
                ("branch_id", "edit-branch"),
            ]);
            let db = test_db();
            {
                let conn = db.conn.lock().unwrap();
                let request = journaled_edit_fixture(&conn, false);
                refuse_confirmed_edit(&conn, &request, true);
                db::set_setting(
                    &conn,
                    "staff",
                    "admin_pin_hash",
                    &bcrypt::hash("1234", 4).unwrap(),
                )
                .unwrap();
            }
            let auth = crate::auth::AuthState::new();
            crate::auth::login(Some(json!({"pin":"1234"})), &db, &auth).unwrap();
            let close = json!({"orderId":"legacy-edit","items":[],"action":{"type":"none"},
                "reconcile":{"decision":"close_without_money","scope":"order","reason":"Checked bank POS and drawer"}});
            assert!(reconcile_unapplied_edit_settlement(&db, &auth, &close).is_err());
            {
                let conn = db.conn.lock().unwrap();
                assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
            }
            crate::auth::confirm_privileged_action(
                Some(json!({"pin":"1234","scope":"cash_drawer_control"})),
                &db,
                &auth,
            )
            .unwrap();
            let closed = reconcile_unapplied_edit_settlement(&db, &auth, &close).unwrap();
            assert_eq!(closed["closedEvents"], json!(["edit-event"]));
            let conn = db.conn.lock().unwrap();
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "reconciled");
            assert!(crate::payment_integrity::load_payments_not_saved_blockers(
                &conn,
                "edit-branch"
            )
            .unwrap()
            .is_empty());
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
                ),
                1
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
        }

        #[test]
        fn a_held_correction_that_is_not_proven_never_closes() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            refuse_confirmed_edit(&conn, &request, true);
            conn.execute("UPDATE order_payments SET idempotency_key='edit:edit-event:payment:0' WHERE id='original-six'", []).unwrap();
            assert_eq!(
                proven_held_corrections(&conn, "legacy-edit", None).unwrap_err(),
                "EDIT_RECONCILIATION_NOT_PROVEN"
            );
            assert_eq!(
                crate::edit_settlement_recovery::reconcile_unapplied(
                    &conn,
                    "legacy-edit",
                    "edit-event",
                    &json!({"approvedBy":"manager"}),
                    "Checked drawer"
                )
                .unwrap_err(),
                "EDIT_RECONCILIATION_NOT_PROVEN"
            );
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
        }

        #[test]
        fn journaled_edit_collect_uses_the_drawer_owner_after_three_driver_check_ins() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            for amount in [1.90, 1.9000000000000004] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                let mut request = journaled_edit_fixture(&conn, false);
                conn.execute("UPDATE staff_shifts SET check_in_time='2026-11-02T14:59:41Z' WHERE id='edit-shift'", []).unwrap();
                for index in 1..=3 {
                    conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
                        VALUES(?1,?2,'driver','edit-branch','11111111-1111-4111-8111-111111111111',?3,'active','pending','EUR','now','now')",
                        params![format!("driver-shift-{index}"),format!("driver-{index}"),format!("2026-11-02T15:00:0{index}Z")]).unwrap();
                }
                request["items"][1]["unit_price"] = json!(1.9);
                request["items"][1]["total_price"] = json!(1.9);
                request["action"] = json!({"type":"collect","payments":[{"method":"card","amount":amount,"paymentOrigin":"manual",
                    "staffId":"driver-3","staffShiftId":"driver-shift-3","collectedBy":"cashier_drawer"}]});
                let response = run_journaled_edit(&conn, &request).unwrap();
                assert_eq!(response["success"], true, "{response}");
                let owner: (String, String, i64) = conn.query_row("SELECT staff_shift_id,staff_id,amount_cents FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
                    [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
                assert_eq!(owner, ("edit-shift".into(), "cashier".into(), 190));
            }
        }

        /// As for a sale: a till without its own cashier records an edit's
        /// money on the branch's cashier, never on a driver of this till.
        #[test]
        fn journaled_edit_collect_falls_back_to_the_branch_drawer_owner() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            conn.execute(
                "UPDATE staff_shifts SET terminal_id='another-terminal' WHERE id='edit-shift'",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
                VALUES('driver-shift-1','driver-1','driver','edit-branch','11111111-1111-4111-8111-111111111111','2026-11-02T15:00:01Z','active','pending','EUR','now','now')",
                []).unwrap();
            request["items"][1]["unit_price"] = json!(1.9);
            request["items"][1]["total_price"] = json!(1.9);
            request["action"] = json!({"type":"collect","payments":[{"method":"card","amount":1.9,"paymentOrigin":"manual",
                "staffId":"driver-1","staffShiftId":"driver-shift-1","collectedBy":"cashier_drawer"}]});
            let response = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(response["success"], true, "{response}");
            let owner: (String, String) = conn.query_row("SELECT staff_shift_id,staff_id FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
                [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
            assert_eq!(owner, ("edit-shift".into(), "cashier".into()));
        }

        #[test]
        fn journaled_edit_drawer_refund_ignores_the_screens_driver_shift() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            for requested_handler in [None, Some("cashier_drawer")] {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                let mut request = journaled_edit_fixture(&conn, false);
                let drawer_shift = "aaaaaaaa-1111-4111-8111-111111111111";
                let drawer_staff = "bbbbbbbb-2222-4222-8222-222222222222";
                conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
                    VALUES(?1,?2,'cashier','edit-branch','11111111-1111-4111-8111-111111111111','2026-11-02T14:59:41Z','active','pending','EUR','now','now')",
                    params![drawer_shift, drawer_staff]).unwrap();
                conn.execute(
                    "UPDATE staff_shifts SET status='closed' WHERE id='edit-shift'",
                    [],
                )
                .unwrap();
                conn.execute(
                    "UPDATE cash_drawer_sessions SET staff_shift_id=?1,cashier_id=?2",
                    params![drawer_shift, drawer_staff],
                )
                .unwrap();
                request["items"] = json!([{ "id":"22222222-2222-4222-8222-222222222222", "name":"Original", "quantity":1,"unit_price":4.1,"total_price":4.1 }]);
                request["action"] = json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":1.9,"refundMethod":"cash",
                    "reason":"Correction","cashHandler":requested_handler,"staffId":"cccccccc-3333-4333-8333-333333333333","staffShiftId":"dddddddd-4444-4444-8444-444444444444"}]});
                let response = run_journaled_edit(&conn, &request).unwrap();
                assert_eq!(response["success"], true, "{response}");
                let owner: (String, String, String) = conn
                    .query_row(
                        "SELECT staff_shift_id,staff_id,cash_handler FROM payment_adjustments",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
                assert_eq!(
                    owner,
                    (
                        drawer_shift.into(),
                        drawer_staff.into(),
                        "cashier_drawer".into()
                    )
                );
                assert_eq!(
                    count(
                        &conn,
                        "SELECT total_refunds_cents FROM cash_drawer_sessions"
                    ),
                    190
                );
            }
        }

        #[test]
        fn journaled_edit_without_a_branch_drawer_owner_refuses_preview_and_commit() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            // A historical owner, another branch's owner and later drivers
            // never substitute for a current cashier/manager of this branch.
            for (other_branch, refund) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let db = test_db();
                let conn = db.conn.lock().unwrap();
                let mut request = journaled_edit_fixture(&conn, false);
                if refund {
                    request["items"] = json!([{ "id":"22222222-2222-4222-8222-222222222222", "name":"Original", "quantity":1,"unit_price":4.1,"total_price":4.1 }]);
                    request["action"] = json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":1.9,"refundMethod":"card","reason":"Correction"}]});
                }
                if other_branch {
                    conn.execute(
                        "UPDATE staff_shifts SET terminal_id='another-terminal', branch_id='another-branch'",
                        [],
                    )
                    .unwrap();
                } else {
                    conn.execute("UPDATE staff_shifts SET status='closed'", [])
                        .unwrap();
                }
                let payload =
                    parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
                assert_eq!(
                    preview_edit_settlement_in_connection(&conn, &payload).unwrap_err(),
                    "EDIT_NO_DRAWER_OWNER_ON_SHIFT"
                );
                let response = run_journaled_edit(&conn, &request).unwrap();
                assert_eq!(
                    response["error"], "EDIT_NO_DRAWER_OWNER_ON_SHIFT",
                    "{response}"
                );
                assert_eq!(
                    edit_journal(&conn, "edit-event")["response"]["error"],
                    "EDIT_NO_DRAWER_OWNER_ON_SHIFT"
                );
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
                assert_eq!(
                    conn.query_row(
                        "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                        [],
                        |row| row.get::<_, f64>(0)
                    )
                    .unwrap(),
                    6.0
                );
            }
        }

        /// Tomikro #00055 (28/10/2026): refused card collections of an order
        /// cancelled afterwards held every Z, and the editor that offers the
        /// manager's close could no longer be opened.
        #[test]
        fn a_cancelled_orders_held_corrections_close_from_the_z_checks() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            let (payload, action) =
                parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
            apply_journaled_edit_settlement_admitted(
                &conn,
                "legacy-edit",
                &payload,
                action,
                &request,
                "2026-10-06T10:00:00Z",
                |_| Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into()),
            )
            .unwrap();
            let blockers = |conn: &rusqlite::Connection| {
                crate::payment_integrity::load_payments_not_saved_blockers(conn, "edit-branch")
                    .unwrap()
            };
            assert_eq!(
                blockers(&conn)[0].reason_variant.as_deref(),
                Some("order_open")
            );
            assert_eq!(
                proven_held_corrections(&conn, "legacy-edit", None).unwrap(),
                vec!["edit-event"]
            );
            conn.execute(
                "UPDATE orders SET status='cancelled' WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
            let held = blockers(&conn);
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].reason_code, "edit_settlement_not_saved");
            assert_eq!(held[0].reason_variant.as_deref(), Some("order_cancelled"));
            let proven = proven_held_corrections(&conn, "legacy-edit", None).unwrap();
            assert_eq!(proven, vec!["edit-event".to_string()]);
            let approval = json!({"approvedBy":"manager-1","via":"manager_pin"});
            for event in &proven {
                crate::edit_settlement_recovery::reconcile_unapplied(
                    &conn,
                    "legacy-edit",
                    event,
                    &approval,
                    "Order cancelled; closed from the Z checks",
                )
                .unwrap();
            }
            assert!(blockers(&conn).is_empty());
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
                ),
                1
            );
            // Nothing is left to close.
            assert_eq!(
                proven_held_corrections(&conn, "legacy-edit", None).unwrap_err(),
                "EDIT_RECONCILIATION_NOT_PROVEN"
            );
        }

        #[test]
        fn edit_policy_reads_the_server_gate_then_terminal_flags_and_refuses_after_journaling() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            let server = crate::edit_settlement_recovery::edit_method_policy(
                &conn,
                &json!({"method_policy":{"payment_processing":true,"cash_payments":false,"card_payments":true,"cash":false,"card":true},"max_lines":50}),
            );
            assert_eq!(server["allowedMethods"], json!(["card"]));
            assert_eq!(server["maxLines"], 50);
            db::set_setting(
                &conn,
                "terminal",
                "enabled_features",
                r#"{"payment_processing":false}"#,
            )
            .unwrap();
            let fallback = crate::edit_settlement_recovery::edit_method_policy(&conn, &json!({}));
            assert_eq!(fallback["allowedMethods"], json!([]));
            assert_eq!(fallback["source"], "terminal_settings");
            db::set_setting(
                &conn,
                "terminal",
                "enabled_features",
                r#"{"cashPayments":true,"card_payments":"false"}"#,
            )
            .unwrap();
            assert_eq!(
                crate::edit_settlement_recovery::edit_method_policy(&conn, &json!({}))
                    ["allowedMethods"],
                json!(["cash"])
            );
            assert_eq!(
                crate::edit_settlement_recovery::require_edit_policy(
                    &conn,
                    "legacy-edit",
                    "edit-event",
                    &["card".into()],
                    2
                )
                .unwrap_err(),
                "EDIT_SETTLEMENT_METHOD_UNAVAILABLE"
            );
            assert_eq!(
                crate::edit_settlement_recovery::require_edit_policy(
                    &conn,
                    "legacy-edit",
                    "edit-event",
                    &["cash".into()],
                    51
                )
                .unwrap_err(),
                "EDIT_TOO_MANY_LINES"
            );
            // A tender the terminal may not record is refused after the confirmed
            // action is journaled: traced and held, never sent to a 403.
            let (payload, action) =
                parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
            let methods = edit_settlement_action_methods(&action);
            db::set_setting(
                &conn,
                "terminal",
                "enabled_features",
                r#"{"cash_payments":false}"#,
            )
            .unwrap();
            let refused = apply_journaled_edit_settlement_admitted(
                &conn,
                "legacy-edit",
                &payload,
                action,
                &request,
                "2026-10-06T10:00:00Z",
                |conn| {
                    crate::edit_settlement_recovery::require_edit_policy(
                        conn,
                        "legacy-edit",
                        "edit-event",
                        &methods,
                        2,
                    )
                },
            )
            .unwrap();
            assert_eq!(refused["error"], "EDIT_SETTLEMENT_METHOD_UNAVAILABLE");
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='orders' AND record_id='legacy-edit'"), 0);
            assert_eq!(
                crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                    .unwrap(),
                vec!["legacy-edit"]
            );
        }

        #[test]
        fn an_edit_collects_or_returns_only_the_difference_it_causes_in_exact_cents() {
            // (original total, effective paid, ledger paid, next total) -> action
            for (original, effective, ledger, next, expected) in [
                (1000, 1000, 1000, 1001, "collect"), // one cent more: collect one cent
                (1000, 1000, 1000, 999, "refund"),   // one cent less: return one cent
                (1000, 1000, 1000, 1000, "none"),
                (1000, 400, 400, 1000, "none"), // partly paid, equal total: nothing
                (1000, 400, 400, 1500, "none"), // partly paid grows: balance stays open
                (1000, 400, 400, 700, "none"),  // drops but stays above what was paid
                (1000, 400, 400, 300, "refund"), // drops below what was paid: return 1.00
                (0, 0, 0, 500, "none"),         // unpaid
                (1000, 1000, 0, 1200, "collect"), // proven paid, rows missing: collect the growth
                (1000, 1000, 0, 800, "none"),   // a refund needs the local rows
            ] {
                assert_eq!(
                    edit_settlement_action_for_cents(original, effective, ledger, next),
                    expected,
                    "{original} {effective} {ledger} {next}"
                );
            }
        }

        #[test]
        fn a_partly_paid_order_correction_never_collects_the_old_balance() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            conn.execute(
                "UPDATE order_payments SET amount=3,amount_cents=300 WHERE id='original-six'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE orders SET payment_status='partially_paid' WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
            let (payload, _) =
                parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
            let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
            assert_eq!(preview["requiredAction"], "none", "{preview}");
            // A confirmed collection of the old balance is refused before any write.
            request["action"]["payments"][0]["amount"] = json!(7.5);
            let refused = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(
                refused["error"], "EDIT_SETTLEMENT_EXACT_ACTION_REQUIRED",
                "{refused}"
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        }
    }

    fn stored_vat(conn: &Connection, order_id: &str) -> (f64, Option<i64>) {
        conn.query_row(
            "SELECT tax_amount, tax_amount_cents FROM orders WHERE id = ?1",
            [order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn a_financial_update_recomputes_the_vat_from_the_order_lines() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "financial-vat", 13.0, "pending", None);
        // The split modal still sends the renderer's own figure.
        let payload = parse_order_update_financials_payload(Some(serde_json::json!({
            "orderId": "financial-vat", "totalAmount": 12.0, "subtotal": 13.0,
            "discountAmount": 1.0, "discountPercentage": 0, "taxAmount": 9.99,
            "deliveryFee": 0, "tipAmount": 0
        })))
        .unwrap();
        update_order_financials_in_connection(&conn, &payload, "2026-10-07T10:00:00Z").unwrap();
        // 12.00 at 24% included: VAT 2.32, never the renderer's 9.99.
        assert_eq!(stored_vat(&conn, "financial-vat"), (2.32, Some(232)));
        let push = queued_order_push(&conn, "financial-vat");
        assert_eq!(push["tax_amount_cents"], 232);
        assert_eq!(
            push["totalAmount"], 12.0,
            "the money the cashier set is unchanged"
        );
        assert_eq!(push["subtotal"], 13.0);
    }

    #[test]
    fn an_edit_without_a_server_quote_recomputes_the_vat_and_a_quote_keeps_its_own() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "edit-vat", 7.0, "pending", None);
        let (response, _) = apply_edit_settlement_in_connection(
            &conn,
            &edit_payload("edit-vat", 7.0, None),
            EditSettlementActionPayload::None,
            "2026-10-07T10:00:00Z",
        )
        .expect("apply edit");
        assert_eq!(response["success"], true, "{response}");
        // 7.00 at 24% included: VAT 1.35.
        assert_eq!(stored_vat(&conn, "edit-vat"), (1.35, Some(135)));

        // The server's quoted VAT is the canonical one and stays.
        let quoted = financials_from_server_quote(&serde_json::json!({
            "total_amount": 7.0, "subtotal": 7.0, "tax_amount": 1.34, "discount_amount": 0,
            "delivery_fee": 0, "tip_amount": 0
        }))
        .unwrap();
        apply_edit_settlement_financial_adjustments(
            &conn,
            "edit-vat",
            Some(&quoted),
            "2026-10-07T10:01:00Z",
        )
        .unwrap();
        refresh_edited_order_vat(&conn, "edit-vat", Some(&quoted));
        assert_eq!(stored_vat(&conn, "edit-vat"), (1.34, Some(134)));
    }

    #[test]
    fn a_header_only_edit_stays_metadata_only_whatever_vat_the_order_stores() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"].as_array_mut().unwrap().pop();
        // The renderer derives its own single-rate figure (0 here, 24% of the
        // total at a till without a stored checkout rate).
        request["financials"] =
            serde_json::json!({"totalAmount": 6, "deliveryFee": 0, "taxAmount": 0});
        for stored in [0.0, 1.16] {
            conn.execute(
                "UPDATE orders SET tax_amount = ?1, tax_amount_cents = ?2 WHERE id = 'legacy-edit'",
                params![stored, Cents::round_half_even(stored).as_i64()],
            )
            .unwrap();
            let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
            assert!(
                is_metadata_only_item_edit(
                    &conn,
                    "legacy-edit",
                    &payload.items,
                    payload.order_updates.as_ref(),
                    payload.financials.as_ref()
                )
                .unwrap(),
                "stored VAT {stored}"
            );
        }
        // A real money change is still no header edit.
        let mut changed = request.clone();
        changed["financials"]["totalAmount"] = serde_json::json!(7);
        let payload = parse_order_update_items_payload(Some(changed), None).unwrap();
        assert!(!is_metadata_only_item_edit(
            &conn,
            "legacy-edit",
            &payload.items,
            payload.order_updates.as_ref(),
            payload.financials.as_ref()
        )
        .unwrap());
    }

    #[test]
    fn the_paid_edit_preflight_and_preview_are_unchanged_by_the_stored_vat() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        conn.execute(
            "UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        let (payload, _) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        let read = |conn: &Connection| {
            let mut preflight =
                crate::edit_settlement_recovery::capture_preflight(conn, "legacy-edit").unwrap();
            // The stored VAT is part of the restore snapshot, never compared.
            for key in ["tax_amount", "tax_amount_cents"] {
                if let Some(object) = preflight.as_object_mut() {
                    object.remove(key);
                }
            }
            (
                preview_edit_settlement_in_connection(conn, &payload).unwrap(),
                preflight,
            )
        };
        conn.execute(
            "UPDATE orders SET tax_amount = 0, tax_amount_cents = NULL WHERE id = 'legacy-edit'",
            [],
        )
        .unwrap();
        let previous = read(&conn);
        conn.execute(
            "UPDATE orders SET tax_amount = 1.16, tax_amount_cents = 116 WHERE id = 'legacy-edit'",
            [],
        )
        .unwrap();
        assert_eq!(read(&conn), previous);
    }

    #[test]
    fn a_header_correction_ack_adopts_the_server_vat() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced',tax_amount=1.16,tax_amount_cents=116 WHERE id='legacy-edit'",[]).unwrap();
        let first = serde_json::json!({"orderId":"legacy-edit","customerName":"First","customerPhone":"123","deliveryAddress":"","expectedVersion":1});
        update_customer_headers_in_connection(&conn, first, Some(&header_test_proof(&conn, 1)))
            .unwrap();
        let mut canonical =
            crate::edit_settlement_recovery::capture_order_headers(&conn, "legacy-edit").unwrap();
        canonical["id"] = serde_json::json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        canonical["organization_id"] = serde_json::json!("edit-org");
        canonical["branch_id"] = serde_json::json!("edit-branch");
        canonical["version"] = serde_json::json!(2);
        canonical["status"] = serde_json::json!("pending");
        canonical["total_amount"] = serde_json::json!(6.0);
        canonical["tax_amount"] = serde_json::json!(1.15);
        canonical["tax_amount_cents"] = serde_json::json!(115);
        crate::sync_queue::apply_ack_for_test(
            &conn,
            "orders",
            "legacy-edit",
            &serde_json::json!({"success": true, "data": canonical}),
        )
        .unwrap();
        assert_eq!(stored_vat(&conn, "legacy-edit"), (1.15, Some(115)));
    }
}

/// All non-financial cancellation rules also apply before preparing a manual return.
pub(crate) fn validate_manual_cancel_target(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<String, String> {
    let (id, _) = resolve_order_id_with_remote(conn, id)?;
    ensure_box_order_mutation_allowed(conn, &id, "cancelled", BoxOrderMutation::Generic)?;
    ensure_order_status_transition_allowed(conn, &id, "cancelled")?;
    ensure_generic_table_cancellation_allowed(conn, &id)?;
    Ok(id)
}

/// Canonical table cancellation retains its exact session and existing guards.
pub(crate) fn validate_table_manual_cancel_target(
    conn: &rusqlite::Connection,
    raw: &str,
    session: &str,
) -> Result<String, String> {
    let (id, remote) = resolve_order_id_with_remote(conn, raw)?;
    ensure_box_order_mutation_allowed(conn, &id, "cancelled", BoxOrderMutation::Generic)?;
    ensure_order_status_transition_allowed(conn, &id, "cancelled")?;
    let stored: Option<String> = conn
        .query_row(
            "SELECT table_session_id FROM orders WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if (stored.as_deref() != Some(session)
        && !(stored.is_none()
            && crate::table_manual_cancellation::original_session_proven(conn, &id, session)?))
        || remote.is_none()
    {
        return Err("TABLE_CANCEL_SYNC_REQUIRED".into());
    }
    if crate::sync::lan_order_has_pending_edit(conn, &id)? {
        return Err("TABLE_CANCEL_SYNC_REQUIRED".into());
    }
    Ok(id)
}

/// Store incident 07/10/2026 (desktop 1.4.125): a paid delivery order, one
/// manual card receipt carrying a 0.75 tip, was given to a driver, marked
/// delivered, then reset to pending. Its paid correction then failed with
/// "Failed to save changes" and its manual cancellation was refused. These
/// run the whole path through the real local half of every step, with each
/// queued write acknowledged the way the server answers it, and keep the
/// server's copy of the order from the bodies it accepted.
#[cfg(test)]
pub(crate) mod driver_restore_tests {
    use super::*;
    use rusqlite::{params, Connection, OptionalExtension};
    use serde_json::{json, Value};

    pub(crate) const ORDER: &str = "restored-delivery";
    pub(crate) const REMOTE_ORDER: &str = "5f0e3c1a-7a8d-4c3e-9a51-2d7c1f5e6b01";
    pub(crate) const PAYMENT: &str = "restored-card";
    pub(crate) const REMOTE_PAYMENT: &str = "8d1f6a3e-2b4c-4e7a-9f10-3c5d7e9a1b22";
    const REMOTE_EARNING: &str = "0c9b8a7d-6e5f-4a3b-8c2d-1e0f9a8b7c6d";
    pub(crate) const ITEM: &str = "22222222-2222-4222-8222-222222222222";
    pub(crate) const ORG: &str = "restore-org";
    pub(crate) const BRANCH: &str = "restore-branch";
    pub(crate) const TERMINAL: &str = "11111111-1111-4111-8111-111111111111";

    pub(crate) fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        db::run_migrations_for_test(&conn);
        conn
    }

    /// The order before dispatch: 10.00 of food plus the 0.75 tip in its
    /// total, paid by one synced manual card receipt whose tip waits for a
    /// driver (`tip_recipient_role='driver'`, no driver yet).
    pub(crate) fn paid_delivery_order(conn: &Connection) {
        for (category, key, value) in [
            ("terminal", "organization_id", ORG),
            ("terminal", "branch_id", BRANCH),
            ("terminal", "terminal_id", TERMINAL),
            ("restaurant", "store_currency_branch_id", BRANCH),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            db::set_setting(conn, category, key, value).unwrap();
        }
        let items =
            json!([{"id":ITEM,"name":"Pizza","quantity":1,"unit_price":10,"total_price":10}]);
        conn.execute_batch(&format!(
            "INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
               VALUES('cashier-shift','cashier','cashier','{BRANCH}','{TERMINAL}','2026-10-07T16:00:00Z','active','synced','EUR','now','now');
             INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,total_card_sales,total_card_sales_cents,currency,opened_at,created_at,updated_at)
               VALUES('cashier-drawer','cashier-shift','cashier','{BRANCH}','{TERMINAL}',0,0,10.75,1075,'EUR','2026-10-07T16:00:00Z','now','now');
             INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
               VALUES('driver-shift','driver-1','driver','{BRANCH}','{TERMINAL}','2026-10-07T16:30:00Z','active','synced','EUR','now','now');"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,items,order_type,status,payment_status,
                 subtotal,subtotal_cents,tip_amount,tip_amount_cents,delivery_fee,total_amount,total_amount_cents,currency,
                 staff_id,staff_shift_id,delivery_address,version,remote_version,sync_status,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,'delivery','pending','paid',10,1000,0.75,75,0,10.75,1075,'EUR',
                 'cashier','cashier-shift','Odos 1',1,1,'synced','2026-10-07T18:00:00Z','2026-10-07T18:00:00Z')",
            params![ORDER, REMOTE_ORDER, ORG, BRANCH, TERMINAL, items.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,tip_recipient_role,
                 currency,status,staff_id,staff_shift_id,payment_origin,transaction_ref,sync_state,sync_status,remote_payment_id,created_at,updated_at)
             VALUES(?1,?2,'card',10.75,1075,0.75,75,'driver','EUR','completed','cashier','cashier-shift','manual',
                 'CARD-1791400000000','applied','synced',?3,'2026-10-07T18:00:00Z','2026-10-07T18:00:00Z')",
            params![PAYMENT, ORDER, REMOTE_PAYMENT],
        )
        .unwrap();
    }

    /// The server's copy of the order and of its one receipt.
    pub(crate) struct Server {
        pub(crate) order: Value,
        pub(crate) payment: Value,
    }

    impl Server {
        /// The server holds what the till held when the order last synced.
        pub(crate) fn mirror(conn: &Connection) -> Self {
            let original = crate::edit_settlement_recovery::capture_preflight(conn, ORDER).unwrap();
            let mut order = original.clone();
            order["version"] = json!(1);
            order
                .as_object_mut()
                .unwrap()
                .extend(original["headers"].as_object().unwrap().clone());
            let payment = json!({"id":REMOTE_PAYMENT,"organization_id":ORG,"branch_id":BRANCH,"order_id":REMOTE_ORDER,
                "payment_method":"card","amount_cents":1075,"tip_amount_cents":75,"currency":"EUR","status":"completed",
                "external_transaction_id":"CARD-1791400000000","metadata":{"payment_origin":"manual"}});
            Self { order, payment }
        }

        /// The edit-capabilities answer for this order (`settlement_version` 1).
        pub(crate) fn snapshot(&self) -> Value {
            json!({"order":self.order,"payments":[self.payment],"adjustments":[],"retained_paid_cents":1075})
        }

        /// Acknowledge every queued write of the order, its receipt and its
        /// driver earning; an order write changes the server's copy.
        pub(crate) fn sync(&mut self, conn: &Connection) {
            for table in ["orders", "payments", "driver_earnings"] {
                loop {
                    let next: Option<String> = conn
                        .query_row(
                            "SELECT record_id FROM parity_sync_queue WHERE table_name=?1 ORDER BY created_at,rowid LIMIT 1",
                            [table],
                            |row| row.get(0),
                        )
                        .optional()
                        .unwrap();
                    let Some(record) = next else { break };
                    let reply = match table {
                        "orders" => json!({"success":true}),
                        "payments" => json!({"success":true,"payment_id":REMOTE_PAYMENT}),
                        _ => json!({"success":true,"results":[{"server_id":REMOTE_EARNING}]}),
                    };
                    let body = crate::sync_queue::apply_ack_for_test(conn, table, &record, &reply)
                        .unwrap();
                    if table == "orders" {
                        for (key, value) in body.as_object().unwrap() {
                            if key != "id" && self.order.get(key).is_some() {
                                self.order[key] = value.clone();
                            }
                        }
                        let version = self.order["version"].as_i64().unwrap();
                        self.order["version"] = json!(version + 1);
                    }
                }
            }
        }
    }

    /// Driver assigned (the order is delivered with it), then marked
    /// delivered from the dashboard; the server takes both.
    pub(crate) fn assign_and_deliver(conn: &Connection) -> Server {
        let mut server = Server::mirror(conn);
        let (_, _, status, _) =
            assign_driver_locally(conn, ORDER, "driver-1", None, "2026-10-07T18:10:00Z").unwrap();
        assert_eq!(status, "delivered");
        let earning: (String, String) = conn
            .query_row(
                "SELECT driver_id,staff_shift_id FROM driver_earnings WHERE order_id=?1",
                [ORDER],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(earning, ("driver-1".into(), "driver-shift".into()));
        let receipt: (String, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT staff_shift_id,tip_recipient_role,tip_recipient_staff_id,tip_recipient_staff_shift_id FROM order_payments WHERE id=?1",
                [PAYMENT],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(receipt.0, "driver-shift");
        if receipt.1.as_deref() == Some("driver") {
            assert_eq!(
                (receipt.2.as_deref(), receipt.3.as_deref()),
                (Some("driver-1"), Some("driver-shift"))
            );
        }
        server.sync(conn);
        assert_eq!(server.order["status"], "delivered", "{}", server.order);
        assert!(matches!(
            apply_order_status_in_connection(
                conn,
                ORDER,
                "delivered",
                None,
                None,
                "2026-10-07T18:40:00Z"
            )
            .unwrap(),
            LocalStatusChange::Applied { .. }
        ));
        server.sync(conn);
        assert_eq!(server.order["status"], "delivered");
        server
    }

    /// RESET of the delivered order back to pending (local half only).
    pub(crate) fn reset_to_pending(conn: &mut Connection) {
        let (_, kind, unassigned, earning_removed) =
            reset_order_to_active_locally(conn, ORDER, "2026-10-07T19:00:00Z").unwrap();
        assert_eq!(
            (kind.as_str(), unassigned, earning_removed),
            ("delivery", true, true)
        );
    }

    /// Driver, delivered, reset to pending; the server takes every step.
    pub(crate) fn assign_deliver_and_restore(conn: &mut Connection) -> Server {
        let mut server = assign_and_deliver(conn);
        reset_to_pending(conn);
        server.sync(conn);
        server
    }

    /// A paid correction of the restored order: one more 2.00 line, its
    /// difference collected in cash at the cashier drawer. `financials` is
    /// the server's quote.
    pub(crate) fn correction_request(event: &str) -> Value {
        json!({"orderId":ORDER,"client_event_id":event,
            "items":[{"id":ITEM,"name":"Pizza","quantity":1,"unit_price":10,"total_price":10},
                     {"name":"Cola","quantity":1,"unit_price":2,"total_price":2}],
            "financials":{"totalAmount":12.75,"subtotal":12,"tipAmount":0.75,"deliveryFee":0},
            "action":{"type":"collect","payments":[{"method":"cash","amount":2,"paymentOrigin":"manual","collectedBy":"cashier_drawer"}]}})
    }

    /// What the menu asks before it shows the money question: the plain
    /// preview, then the canonical preflight against the server's copy and
    /// the scoped preview. Fills the request's expected revisions.
    pub(crate) fn preflight_correction(
        conn: &Connection,
        server: &Server,
        request: &mut Value,
    ) -> Result<Value, String> {
        let mut plain = request.clone();
        for key in ["client_event_id", "action"] {
            plain.as_object_mut().unwrap().remove(key);
        }
        let preview = preview_edit_settlement_in_connection(
            conn,
            &parse_order_edit_settlement_preview_payload(Some(plain))?,
        )?;
        assert_eq!(preview["requiredAction"], "collect", "{preview}");
        assert_eq!(preview["paidTotal"], 10.75, "{preview}");
        let original = crate::edit_settlement_recovery::capture_preflight(conn, ORDER)?;
        let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight(
            conn,
            ORDER,
            request["client_event_id"].as_str().unwrap(),
            &original,
            &server.snapshot(),
        )?;
        request["expected_version"] = json!(wire);
        request["expected_local_version"] = json!(local);
        preview_edit_settlement_superseding(
            conn,
            &parse_order_edit_settlement_preview_payload(Some(request.clone()))?,
            &[],
        )
    }

    pub(crate) fn save_correction(conn: &Connection, request: &Value) -> Result<Value, String> {
        let (payload, action) = parse_order_edit_settlement_apply_payload(Some(request.clone()))?;
        apply_journaled_edit_settlement(
            conn,
            ORDER,
            &payload,
            action,
            request,
            "2026-10-07T19:10:00Z",
        )
    }

    /// The server applies the saved correction: the order revision, then
    /// the collected difference (`cash_remote` is its canonical id).
    pub(crate) fn sync_correction(conn: &Connection, server: &mut Server, cash_remote: &str) {
        let frozen: Value = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1",
                [ORDER],
                |row| row.get::<_, String>(0),
            )
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap();
        let mut items = frozen["items"].clone();
        items[1]["id"] = json!("55555555-5555-4555-8555-555555555555");
        let version = server.order["version"].as_i64().unwrap() + 1;
        let reply = json!({"success":true,"data":{"id":REMOTE_ORDER,"organization_id":ORG,"branch_id":BRANCH,
            "terminal_id":TERMINAL,"version":version,"status":"pending","order_type":"delivery","items":items,
            "total_amount":12.75,"subtotal":12,"tax_amount":2.36,"discount_amount":0,"delivery_fee":0,"tip_amount":0.75}});
        crate::sync_queue::apply_ack_for_test(conn, "orders", ORDER, &reply).unwrap();
        let child = frozen["settlement_context"]["payments"][0]["payment_id"]
            .as_str()
            .unwrap()
            .to_string();
        crate::sync_queue::apply_ack_for_test(
            conn,
            "payments",
            &child,
            &json!({"success":true,"payment_id":cash_remote}),
        )
        .unwrap();
        server.order["version"] = json!(version);
        server.order["items"] = items;
        server.order["total_amount"] = json!(12.75);
        server.order["subtotal"] = json!(12);
    }

    pub(crate) fn queued(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT table_name||':'||operation FROM parity_sync_queue ORDER BY rowid")
            .unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    /// Nothing of the driver run outlives RESET: no earning, no driver, the
    /// order and its receipt back on the cashier's shift with the card money
    /// in the cashier's drawer, the tip waiting for a driver again, and
    /// nothing left to send once the server took the reset.
    #[test]
    fn reset_from_delivered_leaves_no_driver_custody_behind() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let mut conn = test_conn();
        paid_delivery_order(&conn);
        let server = assign_deliver_and_restore(&mut conn);
        let order: (String, String, Option<String>, Option<String>, String, String) = conn
            .query_row(
                "SELECT status,order_type,driver_id,driver_name,staff_shift_id,sync_status FROM orders WHERE id=?1",
                [ORDER],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            )
            .unwrap();
        assert_eq!(
            order,
            (
                "pending".into(),
                "delivery".into(),
                None,
                None,
                "cashier-shift".into(),
                "synced".into()
            )
        );
        let receipt: (String, Option<String>, Option<String>, String, String) = conn
            .query_row(
                "SELECT staff_shift_id,tip_recipient_staff_id,tip_recipient_staff_shift_id,sync_state,sync_status FROM order_payments WHERE id=?1",
                [PAYMENT],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            receipt,
            (
                "cashier-shift".into(),
                None,
                None,
                "applied".into(),
                "synced".into()
            )
        );
        let leftovers: (i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM driver_earnings),
                        (SELECT COUNT(*) FROM staff_order_cash_returns),
                        (SELECT total_card_sales_cents FROM cash_drawer_sessions WHERE id='cashier-drawer')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(leftovers, (0, 0, 1075));
        assert!(queued(&conn).is_empty(), "{:?}", queued(&conn));
        assert!(crate::staff_cash_returns::plan(&conn, ORDER)
            .unwrap()
            .is_empty());
        assert_eq!(
            cancel_refusal_code(&conn, ORDER).unwrap(),
            Some(ORDER_HAS_PAYMENTS)
        );
        assert_eq!(server.order["status"], "pending");
        assert_eq!(server.order["driver_id"], Value::Null);
        assert_eq!(server.order["driver_name"], Value::Null);
    }

    /// Until the server has taken RESET (the order revision and the receipt
    /// replayed without its driver), the correction waits for that sync: the
    /// menu shows "not synced yet", never a generic failure.
    #[test]
    fn a_correction_right_after_reset_waits_for_the_reset_to_sync() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let mut conn = test_conn();
        paid_delivery_order(&conn);
        let mut server = assign_and_deliver(&conn);
        reset_to_pending(&mut conn);
        let waiting = queued(&conn);
        assert!(
            waiting.iter().any(|row| row.starts_with("payments:"))
                && waiting.iter().any(|row| row == "orders:UPDATE"),
            "the reset replays the receipt and the order: {waiting:?}"
        );
        assert_eq!(
            crate::edit_settlement_recovery::capture_preflight(&conn, ORDER).unwrap_err(),
            "EDIT_ORIGINAL_PAYMENT_SYNC_REQUIRED"
        );
        server.sync(&conn);
        let mut request = correction_request("after-sync");
        assert_eq!(
            preflight_correction(&conn, &server, &mut request).unwrap()["requiredAction"],
            "collect"
        );
    }

    /// The incident order, after RESET synced: the paid correction reaches
    /// its money question and is saved, collecting only the 2.00 difference.
    /// The server derives VAT the till does not hold (tax 0 here, 2.15
    /// there): commit 01401badc keeps that out of the comparison.
    #[test]
    fn a_reset_paid_delivery_order_is_corrected_and_collects_only_the_difference() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let mut conn = test_conn();
        paid_delivery_order(&conn);
        let mut server = assign_deliver_and_restore(&mut conn);
        server.order["tax_amount"] = json!(2.15);
        let mut request = correction_request("restored-edit");
        let scoped = preflight_correction(&conn, &server, &mut request).unwrap();
        assert_eq!(scoped["requiredAction"], "collect", "{scoped}");
        assert_eq!(scoped["deliverySettlement"]["driverEarning"], Value::Null);
        assert_eq!(scoped["cashHandlerByRule"], "cashier_drawer");
        assert_eq!(request["expected_version"], 4);
        assert_eq!(request["expected_local_version"], 1);
        crate::edit_settlement_recovery::require_canonical_preflight(
            &conn,
            ORDER,
            "restored-edit",
            4,
            1,
        )
        .unwrap();
        let saved = save_correction(&conn, &request).unwrap();
        assert_eq!(saved["success"], true, "{saved}");
        assert_eq!(saved["nextTotal"], 12.75);
        assert_eq!(saved["paidTotal"], 12.75);
        let money: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),SUM(amount_cents) FROM order_payments WHERE order_id=?1 AND status='completed'",
                [ORDER],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(money, (2, 1275));
        // The exact retry replays the saved answer, never a second collection.
        assert_eq!(save_correction(&conn, &request).unwrap(), saved);
        let push: Value = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1",
                [ORDER],
                |row| row.get::<_, String>(0),
            )
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap();
        assert_eq!(push["expected_version"], 4);
    }

    /// The same order without a tip: 10.00 paid by one manual card receipt.
    pub(crate) fn without_tip(conn: &Connection) {
        conn.execute_batch(
            "UPDATE order_payments SET amount=10,amount_cents=1000,tip_amount=0,tip_amount_cents=0,tip_recipient_role=NULL;
             UPDATE orders SET tip_amount=0,tip_amount_cents=0,total_amount=10,total_amount_cents=1000;
             UPDATE cash_drawer_sessions SET total_card_sales=10,total_card_sales_cents=1000;",
        )
        .unwrap();
    }

    fn receipt_sync(conn: &Connection) -> (String, String) {
        conn.query_row(
            "SELECT sync_status,sync_state FROM order_payments WHERE id=?1",
            [PAYMENT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    /// Driver assignment and RESET move the receipt between shifts, which is
    /// local drawer attribution the payment's wire body never carries. They
    /// marked it `pending` without queueing anything, so a receipt without a
    /// driver tip (the tip path happens to re-send its receipt) never synced
    /// again and its manual cancellation was refused as unsynced forever.
    #[test]
    fn moving_a_receipt_to_the_driver_and_back_keeps_it_synced() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let mut conn = test_conn();
        paid_delivery_order(&conn);
        without_tip(&conn);
        let mut server = Server::mirror(&conn);
        assign_driver_locally(&conn, ORDER, "driver-1", None, "2026-10-07T18:10:00Z").unwrap();
        assert!(
            !queued(&conn).iter().any(|row| row.starts_with("payments:")),
            "{:?}",
            queued(&conn)
        );
        assert_eq!(receipt_sync(&conn), ("synced".into(), "applied".into()));
        server.sync(&conn);
        reset_to_pending(&mut conn);
        assert!(
            !queued(&conn).iter().any(|row| row.starts_with("payments:")),
            "{:?}",
            queued(&conn)
        );
        assert_eq!(receipt_sync(&conn), ("synced".into(), "applied".into()));
        let shift: String = conn
            .query_row(
                "SELECT staff_shift_id FROM order_payments WHERE id=?1",
                [PAYMENT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(shift, "cashier-shift");
        server.sync(&conn);
        assert!(queued(&conn).is_empty(), "{:?}", queued(&conn));
    }

    fn driver_assignment_snapshot(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
        [
            "orders",
            "driver_earnings",
            "order_payments",
            "parity_sync_queue",
            "cash_drawer_sessions",
        ]
        .into_iter()
        .map(|table| {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
                .unwrap();
            let columns = stmt.column_count();
            stmt.query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
                .unwrap()
                .map(Result::unwrap)
                .collect()
        })
        .collect()
    }

    #[test]
    fn assign_driver_earning_queue_failure_restores_all_local_state() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let conn = test_conn();
        paid_delivery_order(&conn);
        payments::refresh_payment_sync_queue_entry(&conn, PAYMENT).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_assignment_queue BEFORE INSERT ON parity_sync_queue
             WHEN NEW.table_name='driver_earnings'
             BEGIN SELECT RAISE(ABORT, 'injected assignment earning queue failure'); END;",
        )
        .unwrap();
        let before = driver_assignment_snapshot(&conn);
        let error = assign_driver_locally(
            &conn,
            ORDER,
            "driver-1",
            Some("leave at door"),
            "2026-10-07T18:10:00Z",
        )
        .unwrap_err();
        assert!(
            error.contains("injected assignment earning queue failure"),
            "{error}"
        );
        assert_eq!(driver_assignment_snapshot(&conn), before);
        assert!(conn.is_autocommit());
    }

    #[test]
    fn assign_driver_order_queue_failure_restores_all_local_state_in_outer_transaction() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let conn = test_conn();
        paid_delivery_order(&conn);
        payments::refresh_payment_sync_queue_entry(&conn, PAYMENT).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_assignment_queue BEFORE INSERT ON parity_sync_queue
             WHEN NEW.table_name='orders'
             BEGIN SELECT RAISE(ABORT, 'injected assignment order queue failure'); END;",
        )
        .unwrap();
        let tx = crate::db::immediate_transaction(&conn).unwrap();
        tx.execute(
            "UPDATE orders SET delivery_notes='outer change' WHERE id=?1",
            [ORDER],
        )
        .unwrap();
        let before = driver_assignment_snapshot(&tx);
        let error = assign_driver_locally(
            &tx,
            ORDER,
            "driver-1",
            Some("leave at door"),
            "2026-10-07T18:10:00Z",
        )
        .unwrap_err();
        assert!(
            error.contains("injected assignment order queue failure"),
            "{error}"
        );
        assert_eq!(driver_assignment_snapshot(&tx), before);
        tx.commit().unwrap();
        assert_eq!(driver_assignment_snapshot(&conn), before);
    }

    #[test]
    fn assign_driver_tolerates_notes_update_failure_and_keeps_order_pending_sync() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let conn = test_conn();
        paid_delivery_order(&conn);
        conn.execute_batch(
            "CREATE TRIGGER fail_assignment_notes BEFORE UPDATE OF delivery_notes ON orders
             BEGIN SELECT RAISE(ABORT, 'injected assignment notes failure'); END;",
        )
        .unwrap();
        let assigned = assign_driver_locally(
            &conn,
            ORDER,
            "driver-1",
            Some("leave at door"),
            "2026-10-07T18:10:00Z",
        )
        .unwrap();
        assert_eq!(
            assigned,
            (ORDER.to_string(), None, "delivered".to_string(), None)
        );
        let order: (String, Option<String>) = conn
            .query_row(
                "SELECT sync_status,delivery_notes FROM orders WHERE id=?1",
                [ORDER],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(order, ("pending".into(), None));
        let mut rows = queued(&conn);
        rows.sort();
        assert_eq!(
            rows,
            vec!["driver_earnings:INSERT", "orders:UPDATE", "payments:INSERT"]
        );
    }

    /// Offline-week audit #3 (13/10/2026): at a full queue the assignment's
    /// order-update row was dropped silently (`let _ = enqueue…`), and the
    /// refused earning row returned an error only after the order had moved
    /// to the driver and its earning was written, so the till kept an
    /// assignment the server would never hear of. It now refuses up front,
    /// with the typed answer, and changes nothing.
    #[test]
    fn driver_assignment_at_queue_cap_is_atomic() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let conn = test_conn();
        paid_delivery_order(&conn);
        let mut fill = conn
            .prepare(
                "INSERT INTO parity_sync_queue
                    (id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status)
                 VALUES (?1, 'orders', ?1, 'INSERT', '{}', ?2, '2026-10-07T17:00:00Z',
                         0, 1000, 0, 'orders', 'server-wins', 1, 'pending')",
            )
            .unwrap();
        for index in 0..crate::sync_queue::MAX_QUEUE_SIZE {
            fill.execute(params![format!("offline-{index}"), ORG])
                .unwrap();
        }
        drop(fill);

        let error = assign_driver_locally(&conn, ORDER, "driver-1", None, "2026-10-07T18:10:00Z")
            .expect_err("a full queue refuses the assignment");
        assert!(
            error.starts_with(crate::sync_queue::SYNC_QUEUE_FULL),
            "typed refusal: {error}"
        );

        let order: (Option<String>, String, String) = conn
            .query_row(
                "SELECT driver_id, staff_shift_id, status FROM orders WHERE id=?1",
                [ORDER],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            order,
            (None, "cashier-shift".to_string(), "pending".to_string()),
            "the order stays with the cashier"
        );
        let earnings: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM driver_earnings WHERE order_id=?1",
                [ORDER],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(earnings, 0, "no earning the server would never hear of");
        let queued_for_order: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE record_id = ?1 OR table_name = 'driver_earnings'",
                [ORDER],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queued_for_order, 0);
        let replayable: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            replayable,
            crate::sync_queue::MAX_QUEUE_SIZE,
            "nothing already queued was dropped to make room"
        );
    }
}
