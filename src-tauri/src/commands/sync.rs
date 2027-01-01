use chrono::Local;
use serde::Deserialize;
use tauri::{Emitter, Manager};
use zeroize::Zeroizing;

use crate::database_lock::run_blocking_command;
use crate::{api, db, storage, sync, value_i64};

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SyncRemoveInvalidOrdersPayload {
    #[serde(default, alias = "order_ids", alias = "ids")]
    order_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SyncFailedFinancialItemsPayload {
    #[serde(default, alias = "max", alias = "count")]
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncRetryFinancialItemPayload {
    #[serde(alias = "sync_id", alias = "id")]
    sync_id: serde_json::Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncUpdateRoomStatusPayload {
    #[serde(alias = "room_id", alias = "id")]
    room_id: String,
    status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncUpdateDriveThruOrderStatusPayload {
    #[serde(
        alias = "drive_through_order_id",
        alias = "driveThruOrderID",
        alias = "orderId",
        alias = "id"
    )]
    drive_thru_order_id: String,
    status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RoomAvailabilityMetrics {
    available: i64,
    total: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AppointmentTodayMetrics {
    scheduled: i64,
    completed: i64,
    canceled: i64,
}

fn response_array<'a>(
    response: &'a serde_json::Value,
    keys: &[&str],
) -> Vec<&'a serde_json::Value> {
    for key in keys {
        if let Some(items) = response.get(*key).and_then(|value| value.as_array()) {
            return items.iter().collect();
        }
        if let Some(items) = response
            .get("data")
            .and_then(|value| value.get(*key))
            .and_then(|value| value.as_array())
        {
            return items.iter().collect();
        }
    }
    Vec::new()
}

fn calculate_room_availability(response: &serde_json::Value) -> RoomAvailabilityMetrics {
    let rooms = response_array(response, &["rooms"]);
    let total = rooms.len() as i64;
    let available = rooms
        .iter()
        .filter(|room| {
            room.get("status")
                .and_then(|value| value.as_str())
                .map(|status| status.eq_ignore_ascii_case("available"))
                .unwrap_or(false)
        })
        .count() as i64;

    RoomAvailabilityMetrics { available, total }
}

fn calculate_appointment_metrics(
    response: &serde_json::Value,
    local_date: &str,
) -> AppointmentTodayMetrics {
    let mut metrics = AppointmentTodayMetrics {
        scheduled: 0,
        completed: 0,
        canceled: 0,
    };

    for appointment in response_array(response, &["appointments"]) {
        let starts_today = [
            "start_time",
            "starts_at",
            "scheduled_at",
            "appointment_time",
        ]
        .iter()
        .filter_map(|key| appointment.get(*key).and_then(|value| value.as_str()))
        .any(|value| value.starts_with(local_date));
        if !starts_today {
            continue;
        }

        match appointment
            .get("status")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "completed" | "complete" => metrics.completed += 1,
            "cancelled" | "canceled" => metrics.canceled += 1,
            _ => metrics.scheduled += 1,
        }
    }

    metrics
}

fn parse_remove_invalid_orders_payload(
    arg0: Option<serde_json::Value>,
) -> Result<Vec<String>, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Array(order_ids)) => serde_json::json!({
            "orderIds": order_ids
        }),
        Some(serde_json::Value::String(order_id)) => serde_json::json!({
            "orderIds": [order_id]
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };

    let parsed: SyncRemoveInvalidOrdersPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid remove-invalid-orders payload: {e}"))?;

    let mut seen = std::collections::HashSet::new();
    let mut order_ids = Vec::new();
    for id in parsed.order_ids {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            order_ids.push(trimmed.to_string());
        }
    }

    if order_ids.is_empty() {
        return Err("Missing orderIds".into());
    }
    Ok(order_ids)
}

fn parse_failed_financial_items_limit(arg0: Option<serde_json::Value>) -> i64 {
    const DEFAULT_LIMIT: i64 = 50;
    const MAX_LIMIT: i64 = 500;

    let limit = match arg0 {
        Some(serde_json::Value::Number(num)) => num.as_i64(),
        Some(serde_json::Value::Object(obj)) => {
            let payload = serde_json::Value::Object(obj);
            serde_json::from_value::<SyncFailedFinancialItemsPayload>(payload.clone())
                .ok()
                .and_then(|parsed| parsed.limit.or_else(|| value_i64(&payload, &["limit"])))
        }
        _ => None,
    };

    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

const ACTIONABLE_FINANCIAL_QUEUE_STATUSES_SQL: &str =
    "'failed', 'pending', 'in_progress', 'deferred', 'queued_remote'";
const ACTIONABLE_FINANCIAL_ENTITY_TYPES_SQL: &str =
    "'payment', 'payment_adjustment', 'shift_expense', 'staff_payment', 'driver_earning', 'driver_earnings'";

fn parse_retry_financial_queue_id(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(num) => num.as_i64(),
        serde_json::Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn load_zeroized_pos_api_key() -> Result<Zeroizing<String>, String> {
    let raw_api_key =
        Zeroizing::new(storage::get_credential("pos_api_key").ok_or("API key not configured")?);
    Ok(Zeroizing::new(
        api::extract_api_key_from_connection_string(&raw_api_key)
            .unwrap_or_else(|| (*raw_api_key).clone()),
    ))
}

fn load_zeroized_pos_api_key_optional() -> Option<Zeroizing<String>> {
    let raw_api_key = Zeroizing::new(storage::get_credential("pos_api_key")?);
    Some(Zeroizing::new(
        api::extract_api_key_from_connection_string(&raw_api_key)
            .unwrap_or_else(|| (*raw_api_key).clone()),
    ))
}

fn parse_retry_financial_item_payload(arg0: Option<serde_json::Value>) -> Result<i64, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(sync_id)) => serde_json::json!({
            "syncId": sync_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };

    let parsed: SyncRetryFinancialItemPayload = serde_json::from_value(payload.clone())
        .map_err(|e| format!("Invalid retry financial payload: {e}"))?;

    parse_retry_financial_queue_id(&parsed.sync_id)
        .or_else(|| value_i64(&payload, &["syncId", "sync_id", "id"]))
        .filter(|id| *id > 0)
        .ok_or_else(|| "Missing sync item id".into())
}

pub(crate) fn query_financial_queue_items(
    limit: i64,
    db: &db::DbState,
) -> Result<serde_json::Value, String> {
    query_financial_queue_items_for_order(limit, db, None)
}

fn query_financial_queue_items_for_order(
    limit: i64,
    db: &db::DbState,
    order: Option<&str>,
) -> Result<serde_json::Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let scope = order
        .map(|_| crate::table_session_cache::current_scope(&conn))
        .transpose()?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id, entity_type, entity_id, operation, payload, status, last_error, retry_count, created_at
             FROM sync_queue
             WHERE status IN ({ACTIONABLE_FINANCIAL_QUEUE_STATUSES_SQL})
               AND entity_type IN ({ACTIONABLE_FINANCIAL_ENTITY_TYPES_SQL})
               AND (?2 IS NULL OR EXISTS(SELECT 1 FROM orders o WHERE o.id=?2 AND o.organization_id=?3 AND o.branch_id=?4 AND
                 ((sync_queue.entity_type='payment' AND sync_queue.entity_id IN (SELECT id FROM order_payments WHERE order_id=o.id)) OR
                  (sync_queue.entity_type='payment_adjustment' AND sync_queue.entity_id IN (SELECT id FROM payment_adjustments WHERE order_id=o.id)))))
             ORDER BY
               CASE status
                 WHEN 'failed' THEN 0
                 WHEN 'pending' THEN 1
                 WHEN 'deferred' THEN 2
                 WHEN 'queued_remote' THEN 3
                 WHEN 'in_progress' THEN 4
                 ELSE 9
               END,
               datetime(created_at) DESC,
               id DESC
             LIMIT ?1"
        ))
        .map_err(|e| e.to_string())?;
    let rows: Vec<(
        i64,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        i64,
        String,
    )> = stmt
        .query_map(
            rusqlite::params![
                limit,
                order,
                scope.as_ref().map(|s| s.organization.as_str()),
                scope.as_ref().map(|s| s.branch.as_str())
            ],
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
                ))
            },
        )
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(
            |(
                queue_id,
                entity_type,
                entity_id,
                operation,
                payload,
                status,
                last_error,
                retry_count,
                created_at,
            )| {
                let dependency =
                    sync::resolve_financial_parent_shift_dependency(&conn, &entity_type, &payload);
                serde_json::json!({
                    "queueId": queue_id,
                    "entityType": entity_type,
                    "entityId": entity_id,
                    "operation": operation,
                    "payload": payload,
                    "status": status,
                    "lastError": last_error,
                    "retryCount": retry_count,
                    "createdAt": created_at,
                    "parentShiftId": dependency.as_ref().map(|value| value.parent_shift_id.clone()),
                    "parentShiftSyncStatus": dependency.as_ref().and_then(|value| value.parent_shift_sync_status.clone()),
                    "parentShiftQueueId": dependency.as_ref().and_then(|value| value.parent_shift_queue_id),
                    "parentShiftQueueStatus": dependency.as_ref().and_then(|value| value.parent_shift_queue_status.clone()),
                    "dependencyBlockReason": dependency.as_ref().and_then(|value| value.dependency_block_reason.clone()),
                    // Compatibility aliases for legacy renderer fields
                    "id": queue_id,
                    "table_name": entity_type,
                    "record_id": entity_id,
                    "data": payload,
                    "attempts": retry_count,
                    "error_message": last_error,
                    "created_at": created_at,
                })
            },
        )
        .collect();
    Ok(serde_json::json!({ "items": items }))
}

fn load_legacy_financial_parity_orphan_issues(
    conn: &rusqlite::Connection,
) -> Result<Vec<serde_json::Value>, String> {
    let mut issues = Vec::new();

    let mut payment_stmt = conn
        .prepare(
            "SELECT
                psq.id,
                psq.record_id,
                psq.status,
                psq.error_message,
                psq.created_at
             FROM parity_sync_queue psq
             LEFT JOIN order_payments op ON op.id = psq.record_id
             WHERE psq.table_name = 'payments'
               AND COALESCE(psq.module_type, '') <> 'repairs'
               AND psq.table_name NOT IN ('repairs', 'repair_attachments')
               AND op.id IS NULL
             ORDER BY datetime(psq.created_at) ASC, psq.id ASC",
        )
        .map_err(|e| format!("prepare legacy payment parity orphan query: {e}"))?;
    let payment_rows: Vec<(String, String, String, Option<String>, String)> = payment_stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(|e| format!("query legacy payment parity orphans: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(payment_stmt);

    for (legacy_row_id, record_id, queue_status, last_error, created_at) in payment_rows {
        issues.push(serde_json::json!({
            "entityType": "payment",
            "entityId": record_id,
            "paymentId": record_id,
            "reasonCode": "legacy_financial_parity_orphan",
            "suggestedFix": "clear_legacy_financial_parity_orphan",
            "queueStatus": queue_status,
            "lastError": last_error,
            "details": "A legacy payments parity row still exists, but the matching local order_payments record is missing.",
            "createdAt": created_at,
            "legacyParityRowId": legacy_row_id,
        }));
    }

    let mut adjustment_stmt = conn
        .prepare(
            "SELECT
                psq.id,
                psq.record_id,
                psq.status,
                psq.error_message,
                psq.created_at
             FROM parity_sync_queue psq
             LEFT JOIN payment_adjustments pa ON pa.id = psq.record_id
             WHERE psq.table_name = 'payment_adjustments'
               AND COALESCE(psq.module_type, '') <> 'repairs'
               AND psq.table_name NOT IN ('repairs', 'repair_attachments')
               AND pa.id IS NULL
             ORDER BY datetime(psq.created_at) ASC, psq.id ASC",
        )
        .map_err(|e| format!("prepare legacy adjustment parity orphan query: {e}"))?;
    let adjustment_rows: Vec<(String, String, String, Option<String>, String)> = adjustment_stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(|e| format!("query legacy adjustment parity orphans: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(adjustment_stmt);

    for (legacy_row_id, record_id, queue_status, last_error, created_at) in adjustment_rows {
        issues.push(serde_json::json!({
            "entityType": "payment_adjustment",
            "entityId": record_id,
            "adjustmentId": record_id,
            "reasonCode": "legacy_financial_parity_orphan",
            "suggestedFix": "clear_legacy_financial_parity_orphan",
            "queueStatus": queue_status,
            "lastError": last_error,
            "details": "A legacy payment_adjustments parity row still exists, but the matching local payment_adjustments record is missing.",
            "createdAt": created_at,
            "legacyParityRowId": legacy_row_id,
        }));
    }

    Ok(issues)
}

fn retry_failed_non_repair_parity_rows(conn: &rusqlite::Connection) -> Result<usize, String> {
    conn.execute(
        "UPDATE parity_sync_queue
         SET status = 'pending',
             attempts = 0,
             error_message = NULL,
             next_retry_at = NULL
         WHERE status IN ('failed', 'conflict')
           AND COALESCE(module_type, '') <> 'repairs'
           AND table_name NOT IN ('repairs', 'repair_attachments')",
        [],
    )
    .map_err(|e| format!("retry_all parity_sync_queue reset: {e}"))
}

pub(crate) fn collect_financial_integrity(db: &db::DbState) -> Result<serde_json::Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let mut issues = Vec::new();

    let mut payment_stmt = conn
        .prepare(
            "SELECT
                op.id,
                op.order_id,
                COALESCE(o.order_number, op.order_id) AS order_number,
                COALESCE(o.sync_status, ''),
                COALESCE(o.supabase_id, ''),
                COALESCE(op.sync_last_error, ''),
                COALESCE(op.created_at, ''),
                COALESCE(op.updated_at, op.created_at, ''),
                (
                    SELECT sq.id
                    FROM sync_queue sq
                    WHERE sq.entity_type = 'payment'
                      AND sq.entity_id = op.id
                    ORDER BY
                      CASE sq.status
                        WHEN 'failed' THEN 0
                        WHEN 'deferred' THEN 1
                        WHEN 'pending' THEN 2
                        WHEN 'queued_remote' THEN 3
                        WHEN 'in_progress' THEN 4
                        ELSE 9
                      END,
                      sq.id DESC
                    LIMIT 1
                ) AS queue_id,
                (
                    SELECT sq.status
                    FROM sync_queue sq
                    WHERE sq.entity_type = 'payment'
                      AND sq.entity_id = op.id
                    ORDER BY
                      CASE sq.status
                        WHEN 'failed' THEN 0
                        WHEN 'deferred' THEN 1
                        WHEN 'pending' THEN 2
                        WHEN 'queued_remote' THEN 3
                        WHEN 'in_progress' THEN 4
                        ELSE 9
                      END,
                      sq.id DESC
                    LIMIT 1
                ) AS queue_status,
                (
                    SELECT sq.last_error
                    FROM sync_queue sq
                    WHERE sq.entity_type = 'payment'
                      AND sq.entity_id = op.id
                    ORDER BY
                      CASE sq.status
                        WHEN 'failed' THEN 0
                        WHEN 'deferred' THEN 1
                        WHEN 'pending' THEN 2
                        WHEN 'queued_remote' THEN 3
                        WHEN 'in_progress' THEN 4
                        ELSE 9
                      END,
                      sq.id DESC
                    LIMIT 1
                ) AS queue_last_error
             FROM order_payments op
             JOIN orders o ON o.id = op.order_id
             WHERE op.sync_state = 'waiting_parent'
             ORDER BY COALESCE(op.updated_at, op.created_at, '') ASC, op.id ASC",
        )
        .map_err(|e| format!("prepare waiting-parent payments query: {e}"))?;

    let waiting_parent_payments: Vec<(
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
    )> = payment_stmt
        .query_map([], |row| {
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
                row.get(10)?,
            ))
        })
        .map_err(|e| format!("query waiting-parent payments: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(payment_stmt);

    for (
        payment_id,
        order_id,
        order_number,
        parent_sync_status,
        parent_supabase_id,
        payment_sync_error,
        created_at,
        updated_at,
        queue_id,
        queue_status,
        queue_last_error,
    ) in waiting_parent_payments
    {
        let parent_has_remote_identity = !parent_supabase_id.trim().is_empty();
        let details = if parent_has_remote_identity {
            "Parent order already has remote identity, but the payment is still waiting for promotion."
        } else {
            "Parent order has not synced to the backend yet, so this payment cannot be promoted."
        };

        issues.push(serde_json::json!({
            "entityType": "payment",
            "entityId": payment_id,
            "orderId": order_id,
            "orderNumber": order_number,
            "paymentId": payment_id,
            "queueId": queue_id,
            "queueStatus": queue_status,
            "reasonCode": "order_payment_waiting_parent",
            "suggestedFix": "repair_waiting_parent_payments",
            "syncState": "waiting_parent",
            "parentSyncState": if parent_sync_status.trim().is_empty() { serde_json::Value::Null } else { serde_json::json!(parent_sync_status) },
            "parentHasRemoteIdentity": parent_has_remote_identity,
            "createdAt": created_at,
            "updatedAt": updated_at,
            "lastError": queue_last_error
                .filter(|value| !value.trim().is_empty())
                .or_else(|| (!payment_sync_error.trim().is_empty()).then_some(payment_sync_error)),
            "details": details,
        }));
    }

    let mut adjustment_stmt = conn
        .prepare(
            "SELECT
                pa.id,
                pa.payment_id,
                pa.order_id,
                COALESCE(o.order_number, pa.order_id) AS order_number,
                COALESCE(op.sync_state, ''),
                op.remote_payment_id,
                COALESCE(pa.sync_last_error, ''),
                COALESCE(pa.created_at, ''),
                COALESCE(pa.updated_at, pa.created_at, ''),
                (
                    SELECT sq.id
                    FROM sync_queue sq
                    WHERE sq.entity_type = 'payment_adjustment'
                      AND sq.entity_id = pa.id
                    ORDER BY
                      CASE sq.status
                        WHEN 'failed' THEN 0
                        WHEN 'deferred' THEN 1
                        WHEN 'pending' THEN 2
                        WHEN 'queued_remote' THEN 3
                        WHEN 'in_progress' THEN 4
                        ELSE 9
                      END,
                      sq.id DESC
                    LIMIT 1
                ) AS queue_id,
                (
                    SELECT sq.status
                    FROM sync_queue sq
                    WHERE sq.entity_type = 'payment_adjustment'
                      AND sq.entity_id = pa.id
                    ORDER BY
                      CASE sq.status
                        WHEN 'failed' THEN 0
                        WHEN 'deferred' THEN 1
                        WHEN 'pending' THEN 2
                        WHEN 'queued_remote' THEN 3
                        WHEN 'in_progress' THEN 4
                        ELSE 9
                      END,
                      sq.id DESC
                    LIMIT 1
                ) AS queue_status,
                (
                    SELECT sq.last_error
                    FROM sync_queue sq
                    WHERE sq.entity_type = 'payment_adjustment'
                      AND sq.entity_id = pa.id
                    ORDER BY
                      CASE sq.status
                        WHEN 'failed' THEN 0
                        WHEN 'deferred' THEN 1
                        WHEN 'pending' THEN 2
                        WHEN 'queued_remote' THEN 3
                        WHEN 'in_progress' THEN 4
                        ELSE 9
                      END,
                      sq.id DESC
                    LIMIT 1
                ) AS queue_last_error
             FROM payment_adjustments pa
             LEFT JOIN order_payments op ON op.id = pa.payment_id
             LEFT JOIN orders o ON o.id = pa.order_id
             WHERE pa.sync_state = 'waiting_parent'
             ORDER BY COALESCE(pa.updated_at, pa.created_at, '') ASC, pa.id ASC",
        )
        .map_err(|e| format!("prepare waiting-parent adjustments query: {e}"))?;

    let waiting_parent_adjustments: Vec<(
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
    )> = adjustment_stmt
        .query_map([], |row| {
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
                row.get(10)?,
                row.get(11)?,
            ))
        })
        .map_err(|e| format!("query waiting-parent adjustments: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(adjustment_stmt);

    for (
        adjustment_id,
        payment_id,
        order_id,
        order_number,
        parent_payment_sync_state,
        remote_payment_id,
        adjustment_sync_error,
        created_at,
        updated_at,
        queue_id,
        queue_status,
        queue_last_error,
    ) in waiting_parent_adjustments
    {
        let parent_has_remote_identity =
            sync::normalize_optional_uuid_str(remote_payment_id.as_deref()).is_some();
        let (reason_code, suggested_fix, details) = if parent_payment_sync_state.trim() != "applied"
        {
            (
                "payment_adjustment_waiting_parent",
                "repair_waiting_parent_adjustments",
                "Parent payment has not reached the applied state yet, so the adjustment cannot be promoted.",
            )
        } else if !parent_has_remote_identity {
            (
                "payment_adjustment_missing_canonical_remote_payment",
                "repair_orphaned_financial",
                "Parent payment is applied, but the canonical remote payment id is still missing.",
            )
        } else {
            (
                "payment_adjustment_waiting_parent",
                "repair_waiting_parent_adjustments",
                "Parent payment is applied and has a canonical remote id, but the adjustment is still waiting.",
            )
        };

        issues.push(serde_json::json!({
            "entityType": "payment_adjustment",
            "entityId": adjustment_id,
            "orderId": order_id,
            "orderNumber": order_number,
            "paymentId": payment_id,
            "adjustmentId": adjustment_id,
            "queueId": queue_id,
            "queueStatus": queue_status,
            "reasonCode": reason_code,
            "suggestedFix": suggested_fix,
            "syncState": "waiting_parent",
            "parentSyncState": if parent_payment_sync_state.trim().is_empty() { serde_json::Value::Null } else { serde_json::json!(parent_payment_sync_state) },
            "parentHasRemoteIdentity": parent_has_remote_identity,
            "createdAt": created_at,
            "updatedAt": updated_at,
            "lastError": queue_last_error
                .filter(|value| !value.trim().is_empty())
                .or_else(|| (!adjustment_sync_error.trim().is_empty()).then_some(adjustment_sync_error)),
            "details": details,
        }));
    }

    issues.extend(load_legacy_financial_parity_orphan_issues(&conn)?);

    let courier_cash = crate::courier_integrity::observe(&conn);
    if let Some(courier_issues) = courier_cash["issues"].as_array() {
        issues.extend(courier_issues.iter().cloned());
    }

    Ok(serde_json::json!({
        "valid": issues.is_empty(),
        "issues": issues,
        "courierCash": courier_cash,
    }))
}

fn parse_update_room_status_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
) -> Result<SyncUpdateRoomStatusPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(mut obj)) => {
            if obj.get("status").is_none() {
                if let Some(status) = arg1 {
                    obj.insert("status".to_string(), serde_json::Value::String(status));
                }
            }
            serde_json::Value::Object(obj)
        }
        Some(serde_json::Value::String(room_id)) => serde_json::json!({
            "roomId": room_id,
            "status": arg1
        }),
        Some(v) => v,
        None => serde_json::json!({
            "status": arg1
        }),
    };

    let mut parsed: SyncUpdateRoomStatusPayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid room status payload: {e}"))?;
    parsed.room_id = parsed.room_id.trim().to_string();
    parsed.status = parsed.status.trim().to_string();
    if parsed.room_id.is_empty() {
        return Err("Missing roomId".into());
    }
    if parsed.status.is_empty() {
        return Err("Missing status".into());
    }
    Ok(parsed)
}

fn parse_update_drive_thru_order_status_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
) -> Result<SyncUpdateDriveThruOrderStatusPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(mut obj)) => {
            if obj.get("status").is_none() {
                if let Some(status) = arg1 {
                    obj.insert("status".to_string(), serde_json::Value::String(status));
                }
            }
            serde_json::Value::Object(obj)
        }
        Some(serde_json::Value::String(order_id)) => serde_json::json!({
            "driveThruOrderId": order_id,
            "status": arg1
        }),
        Some(v) => v,
        None => serde_json::json!({
            "status": arg1
        }),
    };

    let mut parsed: SyncUpdateDriveThruOrderStatusPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid drive-through status payload: {e}"))?;
    parsed.drive_thru_order_id = parsed.drive_thru_order_id.trim().to_string();
    parsed.status = parsed.status.trim().to_string();
    if parsed.drive_thru_order_id.is_empty() {
        return Err("Missing drive-through order ID".into());
    }
    if parsed.status.is_empty() {
        return Err("Missing status".into());
    }
    Ok(parsed)
}

async fn emit_sync_status_snapshot(
    app: &tauri::AppHandle,
    db: &db::DbState,
    sync_state: &std::sync::Arc<sync::SyncState>,
) {
    let network_status = sync::check_network_status().await;
    let network_is_online = network_status
        .get("isOnline")
        .and_then(serde_json::Value::as_bool);
    let _ = app.emit("network_status", &network_status);

    if let Ok(mut status) = sync::get_sync_status(db, sync_state) {
        if let Some(is_online) = network_is_online {
            if let Some(status_obj) = status.as_object_mut() {
                status_obj.insert("isOnline".to_string(), serde_json::json!(is_online));
            }
        }
        let _ = app.emit("sync_status", &status);
        let _ = app.emit("sync-status-changed", &status);
    }
}

#[tauri::command]
pub async fn sync_get_status(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_get_status", move || {
        let db = app.state::<db::DbState>();
        let sync_state = app.state::<std::sync::Arc<sync::SyncState>>();
        sync::get_sync_status(&db, &sync_state)
    })
    .await
}

#[tauri::command]
pub async fn sync_get_network_status(
    app: tauri::AppHandle,
    arg0: Option<String>,
) -> Result<serde_json::Value, String> {
    if arg0.as_deref() == Some("closeout") {
        return Ok(sync::check_closeout_readiness().await);
    }
    let status = sync::check_network_status().await;
    crate::order_notice_recovery::set_server_reachable(status["isOnline"] == true);
    let _ = app.emit("network_status", status.clone());
    Ok(status)
}

#[tauri::command]
pub async fn sync_force(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    match sync::force_sync(&db, &sync_state, &app).await {
        Ok(()) => {
            let _ = app.emit("sync_complete", serde_json::json!({ "trigger": "manual" }));
            Ok(())
        }
        Err(e) => {
            let _ = app.emit("sync_error", serde_json::json!({ "error": e }));
            Err(e)
        }
    }
}

#[tauri::command]
pub async fn sync_validate_pending_orders(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_validate_pending_orders", move || {
        let db = app.state::<db::DbState>();
        sync::validate_pending_orders(&db)
    })
    .await
}

#[tauri::command]
pub async fn sync_remove_invalid_orders(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    parse_remove_invalid_orders_payload(arg0)?;
    Err("INVALID_ORDER_PREVIEW_REQUIRED".into())
}

#[tauri::command]
pub async fn sync_get_financial_stats(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_get_financial_stats", move || {
        let db = app.state::<db::DbState>();
        sync::get_financial_stats(&db)
    })
    .await
}

#[tauri::command]
pub async fn sync_get_failed_financial_items(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_get_failed_financial_items", move || {
        let db = app.state::<db::DbState>();
        let order = arg0
            .as_ref()
            .and_then(|v| v["orderId"].as_str())
            .map(str::to_string);
        let limit = parse_failed_financial_items_limit(arg0);
        // Health reads this after every change: never through the sale's lock.
        let reader = crate::diagnostics::open_health_reader(&db);
        query_financial_queue_items_for_order(
            limit,
            reader.as_ref().unwrap_or(&db),
            order.as_deref(),
        )
    })
    .await
}

#[tauri::command]
pub async fn sync_get_financial_queue_items(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_get_financial_queue_items", move || {
        let db = app.state::<db::DbState>();
        let limit = parse_failed_financial_items_limit(arg0);
        query_financial_queue_items(limit, &db)
    })
    .await
}

#[tauri::command]
pub async fn sync_retry_financial_item(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let id = parse_retry_financial_item_payload(arg0)?;
    sync::retry_financial_queue_item(&db, id)?;

    let _ = app.emit("sync_retry_scheduled", serde_json::json!({ "id": id }));
    emit_sync_status_snapshot(&app, &db, &sync_state).await;
    Ok(serde_json::json!({ "success": true }))
}

#[tauri::command]
pub async fn sync_retry_all_failed_financial(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    // Wave 2a C1: the previous implementation correlated the two UPDATEs
    // via `updated_at = ?1` (where `?1` is a freshly-computed RFC3339
    // timestamp). When any other writer happened to stamp the same
    // second — a concurrent retry_all, a high-rate enqueue, or a fast
    // clock — the inner subquery swept unrelated `pending` rows into
    // the cross-table UPDATE, resetting `order_payments.sync_state`
    // for payments that were never touched. That was a direct
    // exactly-once violation.
    //
    // The fix captures the exact row identities we're about to retry
    // as a `(queue_row_id, entity_type, entity_id)` tuple inside a
    // single `BEGIN IMMEDIATE` transaction, then performs every
    // follow-up UPDATE by that explicit id list. `WHERE id IN (...)`
    // for the queue IDs is integer-only (safe to interpolate) and the
    // per-entity updates run one-by-one with a bound parameter — no
    // timestamp join, no subquery, no race.
    let count = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().to_rfc3339();

        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin retry_all tx: {e}"))?;

        let retry_result: Result<i64, String> = (|| {
            if arg0
                .as_ref()
                .and_then(|value| value.get("incomingOnly"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return sync::resume_unresolved_remote_payment_recovery(&conn)
                    .map(|count| count as i64);
            }
            // Step 1: snapshot the exact queue rows we're about to retry.
            let rows: Vec<(i64, String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, entity_type, entity_id
                         FROM sync_queue
                         WHERE status = 'failed'
                           AND entity_type IN (
                               'payment',
                               'payment_adjustment',
                               'shift_expense',
                               'staff_payment',
                               'driver_earning',
                               'driver_earnings'
                           )",
                    )
                    .map_err(|e| format!("prepare retry_all select: {e}"))?;
                let mapped = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(|e| format!("query retry_all ids: {e}"))?;
                let mut out = Vec::new();
                for r in mapped {
                    out.push(r.map_err(|e| format!("row retry_all: {e}"))?);
                }
                out
            };

            let incoming_resumed = sync::resume_unresolved_remote_payment_recovery(&conn)? as i64;
            if rows.is_empty() {
                return Ok(incoming_resumed);
            }

            // Step 2: reset the sync_queue rows by explicit id list.
            // `queue_row_id` is SQLite INTEGER PRIMARY KEY — formatting
            // i64 values into `WHERE id IN (...)` is injection-free.
            let ids_csv = rows
                .iter()
                .map(|(id, _, _)| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let update_sql = format!(
                "UPDATE sync_queue
                 SET status = 'pending',
                     retry_count = 0,
                     last_error = NULL,
                     next_retry_at = NULL,
                     updated_at = ?1
                 WHERE id IN ({ids_csv})"
            );
            let updated = conn
                .execute(&update_sql, rusqlite::params![now])
                .map_err(|e| format!("update sync_queue by id: {e}"))?;

            // Step 3: mirror sync-state onto the per-entity tables, one
            // entity at a time. Entity_id is TEXT (UUID) so we bind it
            // as a parameter rather than interpolating.
            for (_queue_id, entity_type, entity_id) in &rows {
                match entity_type.as_str() {
                    "payment" => {
                        let _ = conn.execute(
                            "UPDATE order_payments
                             SET sync_status = 'pending',
                                 sync_state = 'pending',
                                 sync_retry_count = 0,
                                 sync_last_error = NULL,
                                 sync_next_retry_at = NULL,
                                 updated_at = ?1
                             WHERE id = ?2",
                            rusqlite::params![now, entity_id],
                        );
                    }
                    "payment_adjustment" => {
                        let _ = conn.execute(
                            "UPDATE payment_adjustments
                             SET sync_state = 'pending',
                                 sync_retry_count = 0,
                                 sync_last_error = NULL,
                                 sync_next_retry_at = NULL,
                                 updated_at = ?1
                             WHERE id = ?2",
                            rusqlite::params![now, entity_id],
                        );
                    }
                    // shift_expense / staff_payment / driver_earning*
                    // have no cross-table sync flags today — resetting
                    // sync_queue is sufficient.
                    _ => {}
                }
            }

            // Wave 4 M: Retry-All used to touch only `sync_queue`
            // (the financial queue). The app also maintains
            // `parity_sync_queue` for generic table-parity items, and
            // operators invoking "Retry All" reasonably expect "all"
            // to mean both queues. We reset `failed` / `conflict`
            // parity-queue rows in the same transaction so the retry
            // is atomic with the financial reset.
            let parity_updated = retry_failed_non_repair_parity_rows(&conn)?;

            Ok((updated as i64) + (parity_updated as i64) + incoming_resumed)
        })();

        match retry_result {
            Ok(n) => {
                conn.execute_batch("COMMIT")
                    .map_err(|e| format!("commit retry_all tx: {e}"))?;
                n
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    };

    let _ = app.emit(
        "sync_retry_scheduled",
        serde_json::json!({ "count": count }),
    );
    emit_sync_status_snapshot(&app, &db, &sync_state).await;
    Ok(serde_json::json!({ "success": true, "count": count }))
}

#[tauri::command]
pub async fn sync_get_unsynced_financial_summary(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_get_unsynced_financial_summary", move || {
        let db = app.state::<db::DbState>();
        let reader = crate::diagnostics::open_health_reader(&db)
            .ok_or_else(|| "Closeout summary unavailable".to_string())?;
        let conn = reader.conn.lock().map_err(|e| e.to_string())?;
        unsynced_financial_summary(&conn)
    })
    .await
}

fn unsynced_financial_summary(conn: &rusqlite::Connection) -> Result<serde_json::Value, String> {
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_queue
             WHERE status != 'synced'
               AND entity_type IN ('payment', 'payment_adjustment', 'shift_expense', 'staff_payment', 'driver_earning', 'driver_earnings')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    let branch = sync::read_runtime_terminal_credential(conn, "branch_id").unwrap_or_default();
    let closeout = sync::capture_support_sync_queue_snapshot(conn, &branch)?;
    Ok(serde_json::json!({ "totalUnsynced": total, "closeoutPending": closeout.count }))
}

#[tauri::command]
pub async fn sync_validate_financial_integrity(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("sync_validate_financial_integrity", move || {
        let db = app.state::<db::DbState>();
        // Health's own read connection: a sale never waits for this scan.
        let reader = crate::diagnostics::open_health_reader(&db);
        collect_financial_integrity(reader.as_ref().unwrap_or(&db))
    })
    .await
}

#[tauri::command]
pub async fn sync_requeue_orphaned_financial(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let admin_url = storage::get_credential("admin_url")
        .ok_or_else(|| "Admin URL not configured".to_string())?;
    let api_key = load_zeroized_pos_api_key()?;
    let stats = sync::repair_orphaned_financial_queue_items(&db, &admin_url, &api_key).await?;

    let _ = app.emit(
        "sync_retry_scheduled",
        serde_json::json!({
            "repair": "orphaned_financial",
            "repaired": stats.repaired,
            "requeued": stats.requeued,
            "skipped": stats.skipped,
        }),
    );
    emit_sync_status_snapshot(&app, &db, &sync_state).await;

    Ok(serde_json::json!({
        "success": true,
        "repaired": stats.repaired,
        "requeued": stats.requeued,
        "skipped": stats.skipped
    }))
}

#[tauri::command]
pub async fn sync_clear_all_orders(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    // Gap review 2026-07-10 P0: drops all orders plus their unsynced queue rows.
    crate::auth::authorize_privileged_action(
        crate::auth::PrivilegedActionScope::SystemControl,
        &db,
        &auth_state,
    )?;
    crate::recovery::snapshot_before_destructive_action(
        &db,
        crate::recovery::RecoveryPointKind::PreClearOperationalData,
    )?;
    let cleared = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let tx = crate::core_helpers::checked_clear_transaction(&conn)?;
        tx.execute(
            "DELETE FROM sync_queue WHERE entity_type IN ('order', 'payment', 'payment_adjustment')",
            [],
        )
        .map_err(|e| e.to_string())?;
        let count = tx
            .execute("DELETE FROM orders", [])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        count
    };
    let _ = app.emit("orders_cleared", serde_json::json!({ "count": cleared }));
    emit_sync_status_snapshot(&app, &db, &sync_state).await;
    Ok(serde_json::json!({ "success": true, "cleared": cleared }))
}

/// What "Clean up deleted orders" did (shared rule R7).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeletedOrderCleanup {
    /// Orders with no payment rows in the open period: deleted.
    pub deleted: usize,
    /// Orders with payment rows or inside a closed Z: kept, hidden as deleted.
    pub kept_hidden: usize,
}

fn cleanup_deleted_orders_in_transaction(
    conn: &mut rusqlite::Connection,
    remote_ids: &[String],
) -> Result<DeletedOrderCleanup, String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("begin deleted-order cleanup transaction: {e}"))?;
    let mut cleanup = DeletedOrderCleanup::default();
    let now = chrono::Utc::now().to_rfc3339();

    for remote_id in remote_ids {
        let remote_id = remote_id.trim();
        if remote_id.is_empty() {
            continue;
        }

        // Remote tombstones are untrusted. Classify the local row inside the
        // same write transaction that owns cleanup, and never expose repair
        // settlement money/history to this generic order maintenance path.
        let local_id = match tx.query_row(
            "SELECT id
             FROM orders
             WHERE (supabase_id = ?1 OR id = ?1)
               AND lower(trim(COALESCE(order_context, ''))) <> 'repair_settlement'
             LIMIT 1",
            rusqlite::params![remote_id],
            |row| row.get::<_, String>(0),
        ) {
            Ok(local_id) => Some(local_id),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(error) => {
                return Err(format!(
                    "classify local deleted-order target {remote_id}: {error}"
                ));
            }
        };

        let Some(local_id) = local_id else {
            continue;
        };
        // R7 (round 3; founder rule 30/09 and 01/10/2026): an order with
        // payment rows or inside a closed Z is never deleted; it is kept,
        // hidden as deleted, and its records with it.
        match crate::commands::orders::apply_server_order_deletion(&tx, &local_id, &now)? {
            crate::commands::orders::ServerDeletionOutcome::Deleted => cleanup.deleted += 1,
            crate::commands::orders::ServerDeletionOutcome::KeptHidden => {
                tracing::warn!(
                    remote_id = %remote_id,
                    local_id = %local_id,
                    "Deleted-order cleanup kept an order with payment records or inside a closed Z, hidden as deleted"
                );
                cleanup.kept_hidden += 1;
            }
        }
    }

    tx.commit()
        .map_err(|e| format!("commit deleted-order cleanup transaction: {e}"))?;
    Ok(cleanup)
}

#[tauri::command]
pub async fn sync_cleanup_deleted_orders(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    crate::hydrate_terminal_credentials_from_local_settings(&db);
    let admin_url =
        storage::get_credential("admin_dashboard_url").ok_or("Admin URL not configured")?;
    let api_key = load_zeroized_pos_api_key()?;

    // Fetch deleted IDs from server (all deletions since epoch)
    let resp = api::fetch_from_admin(
        &admin_url,
        &api_key,
        "/api/pos/orders/sync?limit=100&include_deleted=true&since=1970-01-01T00:00:00.000Z",
        "GET",
        None,
    )
    .await
    .map_err(|e| format!("Failed to fetch deleted orders: {e}"))?;

    let deleted_ids = resp
        .get("deleted_ids")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();

    let checked = deleted_ids.len();
    let remote_ids = deleted_ids
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|remote_id| !remote_id.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let cleanup = {
        let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
        cleanup_deleted_orders_in_transaction(&mut conn, &remote_ids)?
    };

    emit_sync_status_snapshot(&app, &db, &sync_state).await;

    Ok(serde_json::json!({
        "success": true,
        "deleted": cleanup.deleted,
        "keptHidden": cleanup.kept_hidden,
        "checked": checked
    }))
}

async fn sync_fetch_with_options(
    path: &str,
    arg0: Option<serde_json::Value>,
    db: &db::DbState,
) -> Result<serde_json::Value, String> {
    let full_path = crate::build_admin_query(path, arg0.as_ref());
    match crate::admin_fetch(Some(db), &full_path, "GET", None).await {
        Ok(v) => Ok(v),
        Err(e) => Ok(serde_json::json!({
            "success": false,
            "error": e
        })),
    }
}

#[tauri::command]
pub async fn sync_clear_all(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    // Gap review 2026-07-10 P0: `DELETE FROM sync_queue` drops the entire
    // offline financial outbox (unsynced orders/payments/adjustments). Gate it
    // like the other destructive resets and snapshot first for recovery.
    crate::auth::authorize_privileged_action(
        crate::auth::PrivilegedActionScope::SystemControl,
        &db,
        &auth_state,
    )?;
    crate::recovery::snapshot_before_destructive_action(
        &db,
        crate::recovery::RecoveryPointKind::PreClearOperationalData,
    )?;
    let cleared = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let tx = crate::core_helpers::checked_clear_transaction(&conn)?;
        let count = tx
            .execute("DELETE FROM sync_queue", [])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        count
    };
    emit_sync_status_snapshot(&app, &db, &sync_state).await;
    Ok(serde_json::json!({ "success": true, "cleared": cleared }))
}

#[tauri::command]
pub async fn sync_clear_failed(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    // Gap review 2026-07-10 P0 (round 2): failed rows are retryable financial
    // outbox items (an order that failed to upload during an API outage). Gate
    // and snapshot before deleting, like the other destructive wipes.
    crate::auth::authorize_privileged_action(
        crate::auth::PrivilegedActionScope::SystemControl,
        &db,
        &auth_state,
    )?;
    crate::recovery::snapshot_before_destructive_action(
        &db,
        crate::recovery::RecoveryPointKind::PreClearOperationalData,
    )?;
    // Only failed rows of disposable entity types go (Android 1.0.13 parity,
    // fix review 30/09/2026): orders, payments, shifts, drawers, Z reports,
    // loyalty, stock, fiscal and repair rows, and any type added later, stay
    // until they sync or someone resolves them.
    let (cleared, kept) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let tx = crate::core_helpers::checked_clear_transaction(&conn)?;
        let result = sync::clear_failed_disposable_sync_rows(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
        result
    };
    emit_sync_status_snapshot(&app, &db, &sync_state).await;
    Ok(serde_json::json!({ "success": true, "cleared": cleared, "kept": kept }))
}

#[tauri::command]
pub async fn sync_clear_old_orders(
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<sync::SyncState>>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    // Gap review 2026-07-10 P0 (round 2): bulk-deletes pre-today orders,
    // including unsynced ones. Gate and snapshot like the other wipes. (The
    // open-tab carve-out in clear_old_orders_before is a separate protection.)
    crate::auth::authorize_privileged_action(
        crate::auth::PrivilegedActionScope::SystemControl,
        &db,
        &auth_state,
    )?;
    crate::recovery::snapshot_before_destructive_action(
        &db,
        crate::recovery::RecoveryPointKind::PreClearOperationalData,
    )?;
    let cleared = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let tx = crate::core_helpers::checked_clear_transaction(&conn)?;
        // Deletion is EARNED by a Z report, never by time passing (the
        // founder's day model — a day may run two hours or five days and
        // closes only at the Z). No Z yet → nothing to clear: the whole
        // ledger is the open day. Offline week (founder 21/10/2026): the
        // deletion floor, never the day cursor, so a Z closed on this till
        // without the server keeps its window until the server confirms it.
        let count = match crate::business_day::retention_deletion_cutoff_utc(&tx) {
            Some(cutoff_utc) => clear_old_orders_before(&tx, &cutoff_utc)?,
            None => 0,
        };
        tx.commit().map_err(|e| e.to_string())?;
        count
    };
    emit_sync_status_snapshot(&app, &db, &sync_state).await;
    Ok(serde_json::json!({ "success": true, "cleared": cleared }))
}

/// Delete pre-`today` orders (and their orphaned legacy sync_queue rows).
///
/// Gap review P0-03: a live table tab legitimately spans business days — the
/// end-of-day rollover preserves it, so this maintenance path must too, or
/// "Clear Old Orders" in Settings destroys a running tab the morning after
/// it was opened.
pub(crate) fn clear_old_orders_before(
    conn: &rusqlite::Connection,
    cutoff_utc: &str,
) -> Result<usize, String> {
    let open_table_tab = crate::business_day::open_unsettled_table_tab_expr("o");
    // An order holding a payment set aside for review keeps it: that row is
    // the only record of money a manager still has to give back, and the Z
    // lists it until someone does (same rule as the end-of-day cleanup).
    // So does an order with a card charged on this till whose payment is not
    // saved yet: the record replays onto that order (fix review 30/09/2026).
    let holds_undecided_money = format!(
        "(EXISTS (SELECT 1 FROM order_payments held WHERE held.order_id = o.id AND held.status = '{}')
          OR EXISTS (SELECT 1 FROM local_settings unsaved
                     WHERE unsaved.setting_category = '{}'
                       AND json_valid(unsaved.setting_value)
                       AND json_extract(unsaved.setting_value, '$.orderId') = o.id))",
        crate::payment_review::DUPLICATE_REVIEW_PAYMENT_STATUS,
        crate::unsaved_payments::UNSAVED_CHARGED_PAYMENT_CATEGORY
    );
    // Offline week (invariant 1, founder 21/10/2026): an order whose money
    // fell after the cutoff belongs to a later window, which the server may
    // not have confirmed yet; and an order a queue row of any status still
    // needs (a payment, a refund, a row a manager set aside, its own update)
    // is never deleted here. `cutoff_utc` is the deletion floor.
    let financial_at = crate::business_day::order_financial_timestamp_expr("o");
    let queue_referenced = crate::business_day::order_referenced_by_sync_queue_expr(conn, "o")?;
    let deletable = format!(
        "o.created_at < ?1
                  AND julianday({financial_at}) < julianday(?1)
                  AND NOT {open_table_tab}
                  AND NOT {holds_undecided_money}
                  AND NOT {queue_referenced}"
    );
    conn.execute(
        &format!(
            "DELETE FROM sync_queue WHERE entity_type = 'order' AND entity_id IN (
                SELECT o.id FROM orders o
                WHERE {deletable}
            )"
        ),
        rusqlite::params![cutoff_utc],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        &format!(
            "DELETE FROM orders
             WHERE id IN (
                SELECT o.id FROM orders o
                WHERE {deletable}
             )"
        ),
        rusqlite::params![cutoff_utc],
    )
    .map_err(|e| e.to_string())
}

fn cloud_inter_terminal_status(
    terminal_type: &str,
    parent_terminal_id: Option<&str>,
    configured: bool,
    cloud_reachable: bool,
    latency_ms: Option<u64>,
) -> serde_json::Value {
    // Parent UUID is business ownership. Neither cloud health nor a configured
    // LAN host proves an authenticated connection to that parent terminal.
    let parent_info = parent_terminal_id
        .map(|id| serde_json::json!({ "terminalId": id, "terminal_id": id, "name": id }));
    let routing_mode = match (configured, terminal_type) {
        (true, "main") => "main",
        (true, "mobile_waiter") => "direct_cloud",
        _ => "unknown",
    };
    serde_json::json!({
        "parentInfo": parent_info,
        "isParentReachable": false,
        "isCloudReachable": cloud_reachable,
        "lanTransportAvailable": false,
        "transport": "direct_cloud",
        "routingMode": routing_mode,
        "latencyMs": latency_ms,
    })
}

#[tauri::command]
pub async fn sync_get_inter_terminal_status(
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    crate::hydrate_terminal_credentials_from_local_settings(&db);
    let (terminal_type, parent_terminal_id) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        (
            db::get_setting(&conn, "terminal", "terminal_type")
                .unwrap_or_else(|| "main".to_string()),
            db::get_setting(&conn, "terminal", "parent_terminal_id")
                .filter(|id| !id.trim().is_empty()),
        )
    };
    let admin_url = storage::get_credential("admin_dashboard_url");
    let api_key = load_zeroized_pos_api_key_optional();
    let (Some(admin_url), Some(api_key)) = (admin_url, api_key) else {
        return Ok(cloud_inter_terminal_status(
            &terminal_type,
            parent_terminal_id.as_deref(),
            false,
            false,
            None,
        ));
    };

    let connectivity = api::test_connectivity(&admin_url, &api_key).await;
    Ok(cloud_inter_terminal_status(
        &terminal_type,
        parent_terminal_id.as_deref(),
        true,
        connectivity.success,
        connectivity.latency_ms,
    ))
}

#[tauri::command]
pub async fn sync_rediscover_parent() -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({ "success": true }))
}

#[tauri::command]
pub async fn sync_fetch_suppliers(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    sync_fetch_with_options("/api/pos/suppliers", arg0, &db).await
}

#[tauri::command]
pub async fn sync_fetch_analytics(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    sync_fetch_with_options("/api/pos/analytics", arg0, &db).await
}

fn bound_order_query(options: &mut serde_json::Value, floor: String) {
    if !options.is_object() {
        *options = serde_json::json!({});
    }
    if !options
        .get("date_from")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|from| crate::business_day::instant_at_or_after(from, &floor))
    {
        options["date_from"] = serde_json::Value::String(floor);
    }
}

#[tauri::command]
pub async fn sync_fetch_orders(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let options = run_blocking_command("sync_fetch_orders", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let mut options = arg0.unwrap_or_else(|| serde_json::json!({}));
        if let Some(floor) = sync::order_import_floor(&conn) {
            bound_order_query(&mut options, floor);
        } else {
            return Ok::<_, String>(None);
        }
        Ok(Some(options))
    })
    .await?;
    let Some(options) = options else {
        return Ok(serde_json::json!({"success":true, "orders":[]}));
    };
    sync_fetch_with_options("/api/pos/orders", Some(options), &db).await
}

#[tauri::command]
pub async fn sync_fetch_rooms(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    sync_fetch_with_options("/api/pos/rooms", arg0, &db).await
}

#[tauri::command]
pub async fn sync_update_room_status(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = parse_update_room_status_payload(arg0, arg1)?;
    let room_id = payload.room_id;
    let status = payload.status;
    let path = format!("/api/pos/rooms/{room_id}");
    let body = serde_json::json!({ "status": status });

    match crate::admin_fetch(Some(&db), &path, "PATCH", Some(body)).await {
        Ok(v) => Ok(v),
        Err(e) => Ok(serde_json::json!({
            "success": false,
            "error": e
        })),
    }
}

#[tauri::command]
pub async fn sync_fetch_drive_thru(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    sync_fetch_with_options("/api/pos/drive-through", arg0, &db).await
}

#[tauri::command]
pub async fn sync_update_drive_thru_order_status(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = parse_update_drive_thru_order_status_payload(arg0, arg1)?;
    let order_id = payload.drive_thru_order_id;
    let status = payload.status;
    let body = serde_json::json!({
        "drive_through_order_id": order_id,
        "status": status
    });

    match crate::admin_fetch(Some(&db), "/api/pos/drive-through", "PATCH", Some(body)).await {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                if obj.get("order").is_none() {
                    if let Some(alt) = obj.get("drive_through_order").cloned() {
                        obj.insert("order".to_string(), alt);
                    }
                }
            }
            Ok(v)
        }
        Err(e) => Ok(serde_json::json!({
            "success": false,
            "error": e
        })),
    }
}

#[tauri::command]
pub async fn rooms_get_availability(
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    match crate::admin_fetch(Some(&db), "/api/pos/rooms", "GET", None).await {
        Ok(resp) => {
            let metrics = calculate_room_availability(&resp);

            Ok(serde_json::json!({
                "success": true,
                "available": metrics.available,
                "total": metrics.total
            }))
        }
        Err(e) => {
            if let Some((cached_data, cached_at)) =
                super::api_bridge::read_cached_admin_get_response(&db, "/api/pos/rooms")
            {
                let metrics = calculate_room_availability(&cached_data);
                return Ok(serde_json::json!({
                    "success": true,
                    "available": metrics.available,
                    "total": metrics.total,
                    "meta": {
                        "source": "cache",
                        "cachedAt": cached_at,
                        "offlineFallback": true
                    }
                }));
            }

            Ok(serde_json::json!({
                "success": false,
                "message": format!("{e}. No cached local rooms copy is available yet."),
                "available": 0,
                "total": 0
            }))
        }
    }
}

#[tauri::command]
pub async fn appointments_get_today_metrics(
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let today = Local::now().date_naive().to_string();
    let path = format!("/api/pos/appointments?date={today}&include_services=true");

    match crate::admin_fetch(Some(&db), &path, "GET", None).await {
        Ok(resp) => {
            let metrics = calculate_appointment_metrics(&resp, &today);
            Ok(serde_json::json!({
                "success": true,
                "scheduled": metrics.scheduled,
                "completed": metrics.completed,
                "canceled": metrics.canceled
            }))
        }
        Err(e) => {
            for cached_path in [
                path.as_str(),
                "/api/pos/appointments?include_services=true",
                "/api/pos/appointments",
            ] {
                if let Some((cached_data, cached_at)) =
                    super::api_bridge::read_cached_admin_get_response(&db, cached_path)
                {
                    let metrics = calculate_appointment_metrics(&cached_data, &today);
                    return Ok(serde_json::json!({
                        "success": true,
                        "scheduled": metrics.scheduled,
                        "completed": metrics.completed,
                        "canceled": metrics.canceled,
                        "meta": {
                            "source": "cache",
                            "cachedAt": cached_at,
                            "offlineFallback": true,
                            "path": cached_path
                        }
                    }));
                }
            }

            Ok(serde_json::json!({
                "success": false,
                "message": format!("{e}. No cached local appointments copy is available yet."),
                "scheduled": 0,
                "completed": 0,
                "canceled": 0
            }))
        }
    }
}

#[cfg(test)]
mod dto_tests {
    use super::*;
    use crate::db;
    use rusqlite::params;

    #[test]
    fn financial_summary_counts_leased_z_separately_until_sent() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let _keyring = crate::tests::fake_keyring::install_empty();
        db::run_migrations_for_test(&conn);
        conn.execute_batch(
            "INSERT INTO parity_sync_queue
               (id, table_name, record_id, operation, data, organization_id, module_type, status)
             VALUES ('lease', 'z_reports', 'day', 'INSERT', '{}', 'org', 'z_report', 'processing');",
        )
        .unwrap();
        let summary = unsynced_financial_summary(&conn).unwrap();
        assert_eq!(summary["totalUnsynced"], 0);
        assert_eq!(summary["closeoutPending"], 1);
        conn.execute("DELETE FROM parity_sync_queue WHERE id='lease'", [])
            .unwrap();
        assert_eq!(
            unsynced_financial_summary(&conn).unwrap()["closeoutPending"],
            0
        );
        conn.execute_batch(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('z_report', 'older', 'insert', '{}', 'older', 'in_progress');",
        )
        .unwrap();
        assert_eq!(
            unsynced_financial_summary(&conn).unwrap()["closeoutPending"],
            1
        );
    }

    #[test]
    fn direct_order_query_cannot_go_behind_the_import_floor() {
        let floor = "2026-02-16T19:58:00Z";
        let mut options = serde_json::json!({"date_from":"2026-02-01","limit":500});
        bound_order_query(&mut options, floor.into());
        assert_eq!(options["date_from"], floor);
        assert_eq!(options["limit"], 500);
        let newer = "2026-02-16T22:00:00+02:00";
        options["date_from"] = serde_json::json!(newer);
        bound_order_query(&mut options, floor.into());
        assert_eq!(options["date_from"], newer);
    }

    #[test]
    fn inter_terminal_status_keeps_cloud_connectivity_separate_from_parent_ownership() {
        for cloud_reachable in [false, true] {
            let status = cloud_inter_terminal_status(
                "mobile_waiter",
                Some("parent-uuid"),
                true,
                cloud_reachable,
                Some(15),
            );
            assert_eq!(status["routingMode"], "direct_cloud");
            assert_eq!(status["isParentReachable"], false);
            assert_eq!(status["isCloudReachable"], cloud_reachable);
            assert_eq!(status["lanTransportAvailable"], false);
            assert_eq!(status["parentInfo"]["terminalId"], "parent-uuid");
            assert!(status["parentInfo"].get("host").is_none());
            assert!(status["parentInfo"].get("adminUrl").is_none());
        }
    }

    #[test]
    fn inter_terminal_status_preserves_main_role_and_incomplete_configuration() {
        let main = cloud_inter_terminal_status("main", None, true, true, None);
        assert_eq!(main["routingMode"], "main");
        assert_eq!(main["isParentReachable"], false);
        assert!(main["parentInfo"].is_null());

        let unconfigured =
            cloud_inter_terminal_status("mobile_waiter", Some("parent-uuid"), false, false, None);
        assert_eq!(unconfigured["routingMode"], "unknown");
        assert_eq!(unconfigured["isParentReachable"], false);
        assert_eq!(unconfigured["isCloudReachable"], false);
        assert_eq!(unconfigured["parentInfo"]["terminalId"], "parent-uuid");
    }

    fn seed_deleted_order_cleanup_fixture(
        conn: &rusqlite::Connection,
        order_id: &str,
        remote_id: &str,
        order_context: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, total_amount, total_amount_cents, status,
                 order_type, order_context, payment_status, sync_status, supabase_id,
                 created_at, updated_at
             ) VALUES (
                 ?1, '#cleanup', '[]', 12.0, 1200, 'completed',
                 'takeaway', ?3, 'paid', 'synced', ?2, datetime('now'), datetime('now')
             )",
            params![order_id, remote_id, order_context],
        )
        .expect("insert cleanup order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 ?1, ?2, 'cash', 12.0, 'pending', 'pending', datetime('now'), datetime('now')
             )",
            params![format!("payment-{order_id}"), order_id],
        )
        .expect("insert cleanup payment");
        conn.execute(
            "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, reason,
                 sync_state, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, 'refund', 2.0, 'cleanup fixture',
                 'pending', datetime('now'), datetime('now')
             )",
            params![
                format!("adjustment-{order_id}"),
                format!("payment-{order_id}"),
                order_id
            ],
        )
        .expect("insert cleanup adjustment");

        for (entity_type, entity_id) in [
            ("order", order_id.to_string()),
            ("payment", format!("payment-{order_id}")),
            ("payment_adjustment", format!("adjustment-{order_id}")),
        ] {
            conn.execute(
                "INSERT INTO sync_queue (
                     entity_type, entity_id, operation, payload, idempotency_key, status
                 ) VALUES (?1, ?2, 'insert', '{}', ?3, 'pending')",
                params![
                    entity_type,
                    entity_id,
                    format!("cleanup:{entity_type}:{order_id}")
                ],
            )
            .expect("insert cleanup queue row");
        }
    }

    fn deleted_order_cleanup_counts(
        conn: &rusqlite::Connection,
        order_id: &str,
    ) -> (i64, i64, i64, i64) {
        conn.query_row(
            "SELECT
                 (SELECT COUNT(*) FROM orders WHERE id = ?1),
                 (SELECT COUNT(*) FROM order_payments WHERE order_id = ?1),
                 (SELECT COUNT(*) FROM payment_adjustments WHERE order_id = ?1),
                 (SELECT COUNT(*) FROM sync_queue
                    WHERE entity_id IN (?1, 'payment-' || ?1, 'adjustment-' || ?1))",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read cleanup fixture counts")
    }

    #[test]
    fn sync_cleanup_deleted_orders_preserves_local_repair_settlement_and_children() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open db");
        db::run_migrations_for_test(&conn);
        seed_deleted_order_cleanup_fixture(
            &conn,
            "repair-order",
            "remote-repair-order",
            Some("  RePaIr_SeTtLeMeNt  "),
        );
        let before = deleted_order_cleanup_counts(&conn, "repair-order");

        let cleanup =
            cleanup_deleted_orders_in_transaction(&mut conn, &["remote-repair-order".to_string()])
                .expect("cleanup should classify the local order safely");

        assert_eq!(cleanup, DeletedOrderCleanup::default());
        assert_eq!(deleted_order_cleanup_counts(&conn, "repair-order"), before);
        assert_eq!(before, (1, 1, 1, 3));
    }

    #[test]
    fn sync_cleanup_deleted_orders_removes_ordinary_order_and_its_queue_rows() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open db");
        db::run_migrations_for_test(&conn);
        seed_deleted_order_cleanup_fixture(&conn, "ordinary-order", "remote-ordinary-order", None);
        // No payment record on it (item D6): the payment and its adjustment
        // go, their queue rows stay to be cleaned with the order's.
        conn.execute_batch(
            "DELETE FROM payment_adjustments WHERE order_id = 'ordinary-order';
             DELETE FROM order_payments WHERE order_id = 'ordinary-order';",
        )
        .expect("an order without payment records");

        let deleted = cleanup_deleted_orders_in_transaction(
            &mut conn,
            &["remote-ordinary-order".to_string()],
        )
        .expect("ordinary cleanup should commit");

        assert_eq!(deleted.deleted, 1);
        assert_eq!(deleted.kept_hidden, 0);
        assert_eq!(
            deleted_order_cleanup_counts(&conn, "ordinary-order").0,
            0,
            "the order is gone"
        );
        let order_queue_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_queue WHERE entity_id = 'ordinary-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(order_queue_rows, 0);
    }

    /// Item D6 (founder rule 30/09 and 01/10/2026): a server tombstone never
    /// deletes an order this till holds payment records for (any status):
    /// deleting it took the records with it. The order and every record stay.
    #[test]
    fn sync_cleanup_deleted_orders_keeps_an_order_with_payment_records() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open db");
        db::run_migrations_for_test(&conn);
        seed_deleted_order_cleanup_fixture(&conn, "ordinary-order", "remote-ordinary-order", None);
        conn.execute(
            "UPDATE order_payments SET status = 'voided' WHERE order_id = 'ordinary-order'",
            [],
        )
        .expect("a voided record is a record too");
        let before = deleted_order_cleanup_counts(&conn, "ordinary-order");

        let deleted = cleanup_deleted_orders_in_transaction(
            &mut conn,
            &["remote-ordinary-order".to_string()],
        )
        .expect("cleanup commits");

        assert_eq!(deleted.deleted, 0);
        assert_eq!(deleted.kept_hidden, 1);
        assert_eq!(
            deleted_order_cleanup_counts(&conn, "ordinary-order"),
            before
        );
        assert_eq!(before, (1, 1, 1, 3));
    }

    // Gap review P0-03 (review round 2): the 'Clear Old Orders' maintenance
    // path must not delete a live table tab that legitimately spans business
    // days — the end-of-day rollover preserves it, so this side door must too.
    #[test]
    fn clear_old_orders_preserves_live_overnight_table_tab() {
        let conn = rusqlite::Connection::open_in_memory().expect("open db");
        db::run_migrations_for_test(&conn);

        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, table_number, sync_status, created_at, updated_at
             ) VALUES (
                'ord-overnight-tab', '#tab', '[]', 55.0, 5500, 'active', 'dine-in',
                'pending', '7', 'pending', '2026-02-15T21:00:00Z', '2026-02-15T21:00:00Z'
             )",
            [],
        )
        .expect("insert live overnight tab");
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'ord-old-settled', '#old', '[]', 30.0, 3000, 'completed', 'takeaway',
                'paid', 'synced', '2026-02-15T20:00:00Z', '2026-02-15T20:00:00Z'
             )",
            [],
        )
        .expect("insert old settled order");

        let cleared = clear_old_orders_before(&conn, "2026-02-16T00:00:00+00:00").expect("clear");

        assert_eq!(cleared, 1, "only the settled pre-today order is cleared");
        let remaining_id: String = conn
            .query_row("SELECT id FROM orders", [], |row| row.get(0))
            .expect("one order remains");
        assert_eq!(remaining_id, "ord-overnight-tab");
    }

    /// "Clear Old Orders" keeps an order holding a payment set aside for
    /// review: that row is the only record of money a manager still has to
    /// give back (fix review 30/09/2026).
    #[test]
    fn clear_old_orders_keeps_an_order_holding_a_set_aside_payment() {
        let conn = rusqlite::Connection::open_in_memory().expect("open db");
        db::run_migrations_for_test(&conn);
        for (id, created) in [
            ("ord-old-plain", "2026-02-15T19:00:00Z"),
            ("ord-old-set-aside", "2026-02-15T20:00:00Z"),
        ] {
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, sync_status, created_at, updated_at)
                 VALUES (?1, ?1, '[]', 13.0, 1300, 'completed', 'takeaway', 'paid', 'synced', ?2, ?2)",
                rusqlite::params![id, created],
            )
            .expect("insert order");
        }
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-held', 'ord-old-set-aside', 'cash', 13.0, 1300, 'completed',
                     'pending', 'syncing', '2026-02-15T20:05:00Z', '2026-02-15T20:05:00Z')",
            [],
        )
        .expect("insert payment");
        crate::payment_review::set_aside_already_paid_payment(
            &conn,
            "pay-held",
            Some("srv-card"),
            "2026-02-15T20:06:00Z",
        )
        .expect("set aside");

        let cleared = clear_old_orders_before(&conn, "2026-02-16T00:00:00+00:00").expect("clear");

        assert_eq!(cleared, 1, "only the plain old order goes");
        let held: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE id = 'pay-held'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(held, 1);
    }

    #[test]
    fn parse_remove_invalid_orders_supports_array_payload() {
        let parsed = parse_remove_invalid_orders_payload(Some(serde_json::json!([
            "order-1",
            " order-2 ",
            "",
            "order-1"
        ])))
        .expect("array payload should parse");
        assert_eq!(parsed, vec!["order-1".to_string(), "order-2".to_string()]);
    }

    #[test]
    fn parse_failed_financial_items_limit_supports_number_and_object() {
        let from_number = parse_failed_financial_items_limit(Some(serde_json::json!(25)));
        let from_object =
            parse_failed_financial_items_limit(Some(serde_json::json!({ "limit": 9999 })));
        let from_missing = parse_failed_financial_items_limit(Some(serde_json::json!({})));
        assert_eq!(from_number, 25);
        assert_eq!(from_object, 500);
        assert_eq!(from_missing, 50);
    }

    #[test]
    fn parse_retry_financial_item_supports_string_number_and_object() {
        let from_string = parse_retry_financial_item_payload(Some(serde_json::json!("41")))
            .expect("string payload should parse");
        let from_object =
            parse_retry_financial_item_payload(Some(serde_json::json!({ "syncId": "42" })))
                .expect("object payload should parse");
        let from_number =
            parse_retry_financial_item_payload(Some(serde_json::json!({ "syncId": 43 })))
                .expect("numeric payload should parse");
        assert_eq!(from_string, 41);
        assert_eq!(from_object, 42);
        assert_eq!(from_number, 43);
    }

    #[test]
    fn query_financial_queue_items_returns_numeric_queue_ids() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES ('driver_earning', 'earning-1', 'create', '{}', 'idem-1', 'failed')",
            params![],
        )
        .expect("insert financial queue row");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let response = query_financial_queue_items(10, &db).expect("query financial queue");
        let items = response
            .get("items")
            .and_then(serde_json::Value::as_array)
            .expect("items array");
        let queue_id = items
            .first()
            .and_then(|item| item.get("queueId"))
            .and_then(serde_json::Value::as_i64)
            .expect("numeric queue id");

        assert!(queue_id > 0, "queue id should remain numeric");
    }

    #[test]
    fn query_financial_queue_items_includes_payment_adjustments() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'payment_adjustment',
                'adj-include',
                'insert',
                '{\"paymentId\":\"pay-include\"}',
                'adjustment:adj-include',
                'failed',
                'Validation failed'
             )",
            [],
        )
        .expect("insert failed payment adjustment");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let response = query_financial_queue_items(10, &db).expect("query financial queue");
        let items = response
            .get("items")
            .and_then(serde_json::Value::as_array)
            .expect("items array");
        let item = items.first().expect("payment adjustment item");

        assert_eq!(
            item.get("entityType").and_then(serde_json::Value::as_str),
            Some("payment_adjustment")
        );
        assert_eq!(
            item.get("entityId").and_then(serde_json::Value::as_str),
            Some("adj-include")
        );
    }

    #[test]
    fn query_financial_queue_items_includes_payments() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO orders (
                id, items, total_amount, status, sync_status, supabase_id, created_at, updated_at
             ) VALUES (
                'ord-financial-payment', '[]', 14.0, 'completed', 'synced', 'remote-order-1', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert payment order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-include', 'ord-financial-payment', 'cash', 14.0, 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert payment row");
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'payment',
                'pay-include',
                'insert',
                '{\"orderId\":\"ord-financial-payment\"}',
                'payment:pay-include',
                'failed',
                'Validation failed'
             )",
            [],
        )
        .expect("insert failed payment queue row");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let response = query_financial_queue_items(10, &db).expect("query financial queue");
        let items = response
            .get("items")
            .and_then(serde_json::Value::as_array)
            .expect("items array");
        let item = items.first().expect("payment item");

        assert_eq!(
            item.get("entityType").and_then(serde_json::Value::as_str),
            Some("payment")
        );
        assert_eq!(
            item.get("entityId").and_then(serde_json::Value::as_str),
            Some("pay-include")
        );
    }

    #[test]
    fn query_financial_queue_items_returns_parent_shift_dependency_metadata() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                'shift-parent', 'cashier-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert parent shift");
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'shift', 'shift-parent', 'insert', '{}', 'shift-parent:open', 'failed', 'Shift sync needs retry'
             )",
            [],
        )
        .expect("insert failed shift queue row");
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES (
                'staff_payment',
                'payment-1',
                'insert',
                '{\"cashierShiftId\":\"shift-parent\",\"amount\":20}',
                'payment-1:insert',
                'deferred'
             )",
            [],
        )
        .expect("insert financial queue row");

        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let response = query_financial_queue_items(10, &db).expect("query financial queue");
        let items = response
            .get("items")
            .and_then(serde_json::Value::as_array)
            .expect("items array");
        let item = items.first().expect("first item");

        assert_eq!(
            item.get("parentShiftId")
                .and_then(serde_json::Value::as_str),
            Some("shift-parent")
        );
        assert_eq!(
            item.get("parentShiftSyncStatus")
                .and_then(serde_json::Value::as_str),
            Some("pending")
        );
        assert_eq!(
            item.get("parentShiftQueueStatus")
                .and_then(serde_json::Value::as_str),
            Some("failed")
        );
        assert_eq!(
            item.get("dependencyBlockReason")
                .and_then(serde_json::Value::as_str),
            Some("Cashier shift sync needs attention")
        );
    }

    #[test]
    fn validate_financial_integrity_reports_legacy_financial_parity_orphans() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, module_type, conflict_strategy, version, status, error_message
             ) VALUES (
                'legacy-pay-orphan',
                'payments',
                'pay-missing',
                'INSERT',
                '{}',
                'org-1',
                '2026-04-19T10:00:00Z',
                'financial',
                'manual',
                1,
                'failed',
                'Payment row missing locally'
             )",
            [],
        )
        .expect("insert orphaned legacy payment parity row");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let response = collect_financial_integrity(&db).expect("collect integrity");
        let issues = response
            .get("issues")
            .and_then(serde_json::Value::as_array)
            .expect("issues array");
        let issue = issues
            .iter()
            .find(|candidate| {
                candidate.get("reasonCode")
                    == Some(&serde_json::json!("legacy_financial_parity_orphan"))
            })
            .expect("legacy parity orphan issue");

        assert_eq!(
            issue.get("entityType").and_then(serde_json::Value::as_str),
            Some("payment")
        );
        assert_eq!(
            issue.get("entityId").and_then(serde_json::Value::as_str),
            Some("pay-missing")
        );
        assert_eq!(
            issue
                .get("suggestedFix")
                .and_then(serde_json::Value::as_str),
            Some("clear_legacy_financial_parity_orphan")
        );
    }

    #[test]
    fn financial_integrity_does_not_surface_repair_shaped_parity_orphans() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, module_type, conflict_strategy, version, status, error_message
             ) VALUES (
                'repair-financial-orphan-op', 'payments', 'repair-private-payment',
                'INSERT', '{\"ciphertext\":\"repair-private-ciphertext\"}',
                'repair-private-org', '2026-08-26T10:00:00Z', 'repairs',
                'manual', 1, 'conflict', 'repair-private-error'
             )",
            [],
        )
        .expect("insert repair-shaped financial row");
        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let response = collect_financial_integrity(&db).expect("collect integrity");
        let serialized = response.to_string();
        assert!(!serialized.contains("repair-private-payment"));
        assert!(!serialized.contains("repair-private-org"));
        assert!(!serialized.contains("repair-private-ciphertext"));
    }

    #[test]
    fn renderer_retry_all_preserves_every_recognized_repair_shape() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        for (id, table_name, module_type, status) in [
            ("generic-failed", "orders", "orders", "failed"),
            ("repair-exact", "repairs", "repairs", "failed"),
            ("repair-module-half", "orders", "repairs", "conflict"),
            (
                "repair-table-half",
                "repair_attachments",
                "orders",
                "failed",
            ),
        ] {
            conn.execute(
                "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status, error_message
                 ) VALUES (
                     ?1, ?2, ?1, 'UPDATE', '{}', 'org-retry-all', datetime('now'),
                     4, 1000, 1, ?3, 'manual', 1, ?4, 'keep-this-error'
                 )",
                rusqlite::params![id, table_name, module_type, status],
            )
            .unwrap();
        }

        assert_eq!(retry_failed_non_repair_parity_rows(&conn).unwrap(), 1);
        let mut stmt = conn
            .prepare(
                "SELECT id, status, attempts, error_message
                 FROM parity_sync_queue ORDER BY id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for (id, status, attempts, error) in rows {
            if id == "generic-failed" {
                assert_eq!(status, "pending");
                assert_eq!(attempts, 0);
                assert!(error.is_none());
            } else {
                assert!(matches!(status.as_str(), "failed" | "conflict"));
                assert_eq!(attempts, 4);
                assert_eq!(error.as_deref(), Some("keep-this-error"));
            }
        }
    }

    #[test]
    fn retry_financial_item_requeues_parent_shift_dependency() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                'shift-parent', 'cashier-1', 'cashier', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert parent shift");
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, last_error
             ) VALUES (
                'shift', 'shift-parent', 'insert', '{}', 'shift-parent:open', 'failed', 3, 'Network error while syncing shift'
             )",
            [],
        )
        .expect("insert failed shift queue row");
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, last_error
             ) VALUES (
                'staff_payment',
                'payment-1',
                'insert',
                '{\"cashierShiftId\":\"shift-parent\",\"amount\":20}',
                'payment-1:insert',
                'deferred',
                1,
                'Waiting for cashier shift sync'
             )",
            [],
        )
        .expect("insert financial queue row");

        let db = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };

        let child_queue_id = {
            let conn = db.conn.lock().expect("lock db");
            conn.query_row(
                "SELECT id FROM sync_queue WHERE entity_type = 'staff_payment' AND entity_id = 'payment-1'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("financial queue id")
        };

        sync::retry_financial_queue_item(&db, child_queue_id).expect("retry financial item");

        let conn = db.conn.lock().expect("lock db");
        let (shift_queue_status, shift_retry_count): (String, i64) = conn
            .query_row(
                "SELECT status, retry_count
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-parent'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("shift queue row");
        let shift_sync_status: String = conn
            .query_row(
                "SELECT sync_status FROM staff_shifts WHERE id = 'shift-parent'",
                [],
                |row| row.get(0),
            )
            .expect("shift sync status");
        let (child_status, child_retry_count, child_error): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, retry_count, last_error
                 FROM sync_queue
                 WHERE id = ?1",
                [child_queue_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("financial queue row");

        assert_eq!(shift_queue_status, "pending");
        assert_eq!(shift_retry_count, 0);
        assert_eq!(shift_sync_status, "pending");
        assert_eq!(child_status, "deferred");
        assert_eq!(child_retry_count, 0);
        assert_eq!(
            child_error.as_deref(),
            Some("Waiting for cashier shift sync")
        );
    }

    #[test]
    fn parse_update_room_status_supports_legacy_args() {
        let parsed = parse_update_room_status_payload(
            Some(serde_json::json!("room-1")),
            Some("occupied".to_string()),
        )
        .expect("legacy args should parse");
        assert_eq!(parsed.room_id, "room-1");
        assert_eq!(parsed.status, "occupied");
    }

    #[test]
    fn parse_update_drive_thru_status_supports_aliases() {
        let parsed = parse_update_drive_thru_order_status_payload(
            Some(serde_json::json!({
                "drive_through_order_id": "dt-1",
                "status": "ready"
            })),
            None,
        )
        .expect("alias payload should parse");
        assert_eq!(parsed.drive_thru_order_id, "dt-1");
        assert_eq!(parsed.status, "ready");
    }

    #[test]
    fn calculate_room_availability_counts_available_rooms() {
        let metrics = calculate_room_availability(&serde_json::json!({
            "rooms": [
                { "id": "room-1", "status": "available" },
                { "id": "room-2", "status": "occupied" },
                { "id": "room-3", "status": "Available" }
            ]
        }));

        assert_eq!(metrics.available, 2);
        assert_eq!(metrics.total, 3);
    }

    #[test]
    fn calculate_appointment_metrics_counts_today_statuses() {
        let metrics = calculate_appointment_metrics(
            &serde_json::json!({
                "appointments": [
                    { "id": "a1", "start_time": "2026-05-30T09:00:00Z", "status": "scheduled" },
                    { "id": "a2", "start_time": "2026-05-30T10:00:00Z", "status": "completed" },
                    { "id": "a3", "start_time": "2026-05-30T11:00:00Z", "status": "cancelled" },
                    { "id": "a4", "start_time": "2026-05-31T11:00:00Z", "status": "scheduled" }
                ]
            }),
            "2026-05-30",
        );

        assert_eq!(metrics.scheduled, 1);
        assert_eq!(metrics.completed, 1);
        assert_eq!(metrics.canceled, 1);
    }

    // =======================================================================
    // Wave 0 regression test for Critical C1 (retry_all subquery race).
    //
    // On HEAD, `sync_retry_all_failed_financial` runs an outer UPDATE that
    // stamps `updated_at = ?1` (the caller's `now` sentinel), then a second
    // UPDATE whose WHERE clause correlates via a subquery matching
    // `updated_at = ?1`. Any other sync_queue row that happens to carry the
    // same RFC3339 second — from a concurrent writer, a fast clock, or a
    // prior call at the same instant — will be swept into the second
    // UPDATE and have its `order_payments` sync flags reset.
    //
    // A fully-behavioural test would require freezing `Utc::now()`, which
    // the current API does not support. Instead, this test locks in the
    // fix structurally: Wave 2a's C1 will replace the updated_at-based
    // correlation with an explicit id list (SELECT id FROM sync_queue
    // WHERE status='failed' → Vec<i64> → UPDATE … WHERE id IN (…)), all
    // wrapped in a single BEGIN IMMEDIATE. After that change, the buggy
    // substring `AND status = 'pending' AND updated_at = ?1` MUST NOT
    // appear in a correlated subquery inside this function.
    // =======================================================================

    #[test]
    fn retry_all_does_not_use_updated_at_sentinel_as_correlation_key() {
        let src_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("commands")
            .join("sync.rs");
        let src = std::fs::read_to_string(&src_path).expect("read commands/sync.rs source");

        let fn_marker = "pub async fn sync_retry_all_failed_financial";
        let fn_start = src
            .find(fn_marker)
            .expect("sync_retry_all_failed_financial must exist");

        // Walk balanced braces to locate the end of the function body so
        // we only inspect the target function, not other similarly named
        // callers elsewhere in the file.
        let body_start = fn_start
            + src[fn_start..]
                .find('{')
                .expect("function body opening brace");
        let mut depth = 0_i32;
        let mut end = body_start;
        for (i, ch) in src[body_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = body_start + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        let fn_body = &src[body_start..end];

        // Normalise whitespace so the assertion is not brittle to
        // reformatting.
        let normalised: String = fn_body.split_whitespace().collect::<Vec<_>>().join(" ");

        assert!(
            !normalised.contains("AND status = 'pending' AND updated_at = ?1"),
            "sync_retry_all_failed_financial still correlates via `updated_at = ?1` inside a \
             subquery. Any concurrent writer stamping the same RFC3339 second will be swept in, \
             resetting unrelated order_payments. Replace with an explicit id list captured \
             before the UPDATE (Plan Wave 2a C1)."
        );

        // Positive-shape assertion: once the fix lands, the function must
        // correlate by entity_id pulled from a locally-scoped list or a
        // RETURNING clause. We check for the presence of one of those
        // idioms to confirm the replacement actually happened (rather
        // than the offending substring simply being renamed).
        assert!(
            normalised.contains("RETURNING id") || normalised.contains("WHERE id IN ("),
            "sync_retry_all_failed_financial must use RETURNING id or an explicit WHERE id IN \
             (...) list to correlate the two UPDATEs. The Wave 2a fix must introduce one of \
             these patterns."
        );
    }
}
