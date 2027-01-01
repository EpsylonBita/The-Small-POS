use chrono::{Datelike, Local, TimeZone, Utc};
use rusqlite::params;
use serde::Deserialize;
use tracing::{info, warn};

use crate::database_lock::run_blocking_command;
use crate::shifts as shift_service;
use crate::{db, fetch_supabase_rows, print, value_f64, value_str};

async fn emit_sync_status_snapshot(sync_state: &std::sync::Arc<crate::sync::SyncState>) {
    let network_status = crate::sync::check_network_status().await;
    let network_is_online = network_status
        .get("isOnline")
        .and_then(serde_json::Value::as_bool);
    let _ = crate::main_thread::emit("network_status", network_status);

    let db = crate::main_thread::state::<db::DbState>();
    if let Ok(mut status) = crate::sync::get_sync_status(&db, sync_state) {
        if let Some(is_online) = network_is_online {
            if let Some(status_obj) = status.as_object_mut() {
                status_obj.insert("isOnline".to_string(), serde_json::json!(is_online));
            }
        }
        let _ = crate::main_thread::emit("sync_status", status.clone());
        let _ = crate::main_thread::emit("sync-status-changed", status);
    }
}

pub(crate) fn schedule_immediate_sync(entity_type: &'static str, entity_id: String) {
    tauri::async_runtime::spawn(async move {
        let sync_state = {
            let state = crate::main_thread::state::<std::sync::Arc<crate::sync::SyncState>>();
            state.inner().clone()
        };

        if !crate::storage::is_configured() {
            emit_sync_status_snapshot(&sync_state).await;
            return;
        }

        let network_status = crate::sync::check_network_status().await;
        let network_is_online = network_status
            .get("isOnline")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if !network_is_online {
            emit_sync_status_snapshot(&sync_state).await;
            return;
        }

        let db_dir = {
            let state = crate::main_thread::state::<db::DbState>();
            state.db_path.parent().map(|value| value.to_path_buf())
        };

        let Some(db_dir) = db_dir else {
            warn!(entity_type, entity_id = %entity_id, "Skipping immediate sync: missing database directory");
            emit_sync_status_snapshot(&sync_state).await;
            return;
        };

        let background_db = match db::init(&db_dir) {
            Ok(db) => db,
            Err(error) => {
                warn!(
                    entity_type,
                    entity_id = %entity_id,
                    %error,
                    "Failed to open background database for immediate sync"
                );
                emit_sync_status_snapshot(&sync_state).await;
                return;
            }
        };

        match crate::sync::force_sync(
            &background_db,
            sync_state.as_ref(),
            crate::main_thread::shared(),
        )
        .await
        {
            Ok(()) => {
                let _ = crate::main_thread::emit(
                    "sync_complete",
                    serde_json::json!({
                        "trigger": "auto",
                        "entityType": entity_type,
                        "entityId": entity_id,
                    }),
                );
            }
            Err(error) => {
                warn!(
                    entity_type,
                    entity_id = %entity_id,
                    %error,
                    "Immediate sync attempt failed"
                );
            }
        }

        emit_sync_status_snapshot(&sync_state).await;
    });
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftStaffPayload {
    #[serde(alias = "staff_id", alias = "id")]
    staff_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftTerminalPayload {
    #[serde(alias = "terminal_id", alias = "id")]
    terminal_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftBranchTerminalPayload {
    #[serde(alias = "branch_id")]
    branch_id: String,
    #[serde(alias = "terminal_id")]
    terminal_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftSummaryPayload {
    #[serde(alias = "shift_id", alias = "id")]
    shift_id: String,
    #[serde(default, alias = "skip_backfill")]
    skip_backfill: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftExpenseDeletePayload {
    #[serde(alias = "expense_id", alias = "id")]
    expense_id: String,
    #[serde(alias = "shift_id", alias = "staff_shift_id", alias = "staffShiftId")]
    shift_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftPrintCheckoutPayload {
    #[serde(alias = "shift_id", alias = "id")]
    shift_id: String,
    #[serde(default, alias = "role_type")]
    role_type: Option<String>,
    #[serde(default, alias = "terminal_name")]
    terminal_name: Option<String>,
    #[serde(default, alias = "snapshot_check_out_time")]
    snapshot_check_out_time: Option<String>,
    #[serde(default, alias = "expected_amount")]
    expected_amount: Option<f64>,
    #[serde(default, alias = "closing_amount")]
    closing_amount: Option<f64>,
    #[serde(default, alias = "variance_amount")]
    variance_amount: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CashierShiftPayload {
    #[serde(alias = "cashier_shift_id", alias = "shift_id", alias = "id")]
    cashier_shift_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftStaffPaymentMutationPayload {
    #[serde(default, alias = "payment_id", alias = "id")]
    payment_id: Option<String>,
    #[serde(alias = "cashier_shift_id", alias = "shift_id")]
    cashier_shift_id: String,
    #[serde(
        alias = "paid_to_staff_id",
        alias = "recipient_staff_id",
        alias = "recipientStaffId",
        alias = "staff_id",
        alias = "staffId"
    )]
    paid_to_staff_id: String,
    amount: f64,
    #[serde(default, alias = "payment_type")]
    payment_type: Option<String>,
    #[serde(default)]
    notes: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftStaffPaymentDeletePayload {
    #[serde(alias = "payment_id", alias = "id")]
    payment_id: String,
    #[serde(alias = "cashier_shift_id", alias = "shift_id")]
    cashier_shift_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftStaffPaymentsByStaffPayload {
    #[serde(alias = "staff_id")]
    staff_id: String,
    #[serde(default, alias = "date_from")]
    date_from: Option<String>,
    #[serde(default, alias = "date_to")]
    date_to: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftStaffDatePayload {
    #[serde(alias = "staff_id", alias = "id")]
    staff_id: String,
    date: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShiftBranchPayload {
    #[serde(alias = "branch_id", alias = "id")]
    branch_id: String,
}

fn parse_shift_staff_payload(arg0: Option<serde_json::Value>) -> Result<ShiftStaffPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(staff_id)) => serde_json::json!({
            "staffId": staff_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let mut parsed: ShiftStaffPayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid staff payload: {e}"))?;
    parsed.staff_id = parsed.staff_id.trim().to_string();
    if parsed.staff_id.is_empty() {
        return Err("Missing staffId".into());
    }
    Ok(parsed)
}

fn parse_shift_terminal_payload(
    arg0: Option<serde_json::Value>,
) -> Result<ShiftTerminalPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(terminal_id)) => serde_json::json!({
            "terminalId": terminal_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let mut parsed: ShiftTerminalPayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid terminal payload: {e}"))?;
    parsed.terminal_id = parsed.terminal_id.trim().to_string();
    if parsed.terminal_id.is_empty() {
        return Err("Missing terminalId".into());
    }
    Ok(parsed)
}

fn merge_payload_args(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> serde_json::Value {
    match (arg0, arg1) {
        (Some(serde_json::Value::Object(mut base)), Some(serde_json::Value::Object(extra))) => {
            for (k, v) in extra {
                base.insert(k, v);
            }
            serde_json::Value::Object(base)
        }
        (Some(v), None) => v,
        (None, Some(v)) => v,
        (Some(v), Some(_)) => v,
        _ => serde_json::json!({}),
    }
}

fn parse_shift_branch_terminal_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<ShiftBranchTerminalPayload, String> {
    let payload = match (arg0, arg1) {
        (
            Some(serde_json::Value::String(branch_id)),
            Some(serde_json::Value::String(terminal_id)),
        ) => {
            serde_json::json!({
                "branchId": branch_id,
                "terminalId": terminal_id
            })
        }
        (
            Some(serde_json::Value::Object(mut obj)),
            Some(serde_json::Value::String(terminal_id)),
        ) => {
            obj.insert(
                "terminalId".to_string(),
                serde_json::Value::String(terminal_id),
            );
            serde_json::Value::Object(obj)
        }
        (Some(serde_json::Value::String(branch_id)), Some(serde_json::Value::Object(mut obj))) => {
            obj.entry("branchId".to_string())
                .or_insert(serde_json::Value::String(branch_id));
            serde_json::Value::Object(obj)
        }
        (lhs, rhs) => merge_payload_args(lhs, rhs),
    };

    let mut parsed: ShiftBranchTerminalPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid branch/terminal payload: {e}"))?;
    parsed.branch_id = parsed.branch_id.trim().to_string();
    parsed.terminal_id = parsed.terminal_id.trim().to_string();
    if parsed.branch_id.is_empty() {
        return Err("Missing branchId".into());
    }
    if parsed.terminal_id.is_empty() {
        return Err("Missing terminalId".into());
    }
    Ok(parsed)
}

fn parse_shift_summary_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<ShiftSummaryPayload, String> {
    let payload = match (arg0, arg1) {
        (Some(serde_json::Value::String(shift_id)), Some(serde_json::Value::Object(mut obj))) => {
            obj.entry("shiftId".to_string())
                .or_insert(serde_json::Value::String(shift_id));
            serde_json::Value::Object(obj)
        }
        (
            Some(serde_json::Value::String(shift_id)),
            Some(serde_json::Value::Bool(skip_backfill)),
        ) => {
            serde_json::json!({
                "shiftId": shift_id,
                "skipBackfill": skip_backfill
            })
        }
        (Some(serde_json::Value::String(shift_id)), _) => serde_json::json!({
            "shiftId": shift_id
        }),
        (lhs, rhs) => merge_payload_args(lhs, rhs),
    };

    let mut parsed: ShiftSummaryPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid shift summary payload: {e}"))?;
    parsed.shift_id = parsed.shift_id.trim().to_string();
    if parsed.shift_id.is_empty() {
        return Err("Missing shiftId".into());
    }
    Ok(parsed)
}

fn parse_shift_expense_delete_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<ShiftExpenseDeletePayload, String> {
    let payload = match (arg0, arg1) {
        (
            Some(serde_json::Value::String(expense_id)),
            Some(serde_json::Value::String(shift_id)),
        ) => serde_json::json!({
            "expenseId": expense_id,
            "shiftId": shift_id
        }),
        (Some(serde_json::Value::String(expense_id)), Some(serde_json::Value::Object(mut obj))) => {
            obj.entry("expenseId".to_string())
                .or_insert(serde_json::Value::String(expense_id));
            serde_json::Value::Object(obj)
        }
        (Some(serde_json::Value::Object(mut obj)), Some(serde_json::Value::String(shift_id))) => {
            obj.entry("shiftId".to_string())
                .or_insert(serde_json::Value::String(shift_id));
            serde_json::Value::Object(obj)
        }
        (lhs, rhs) => merge_payload_args(lhs, rhs),
    };

    let mut parsed: ShiftExpenseDeletePayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid expense delete payload: {e}"))?;
    parsed.expense_id = parsed.expense_id.trim().to_string();
    parsed.shift_id = parsed.shift_id.trim().to_string();
    if parsed.expense_id.is_empty() {
        return Err("Missing expenseId".into());
    }
    if parsed.shift_id.is_empty() {
        return Err("Missing shiftId".into());
    }
    Ok(parsed)
}

fn parse_shift_print_checkout_payload(
    arg0: Option<serde_json::Value>,
) -> Result<ShiftPrintCheckoutPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(shift_id)) => serde_json::json!({
            "shiftId": shift_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };

    let mut parsed: ShiftPrintCheckoutPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid shift checkout print payload: {e}"))?;
    parsed.shift_id = parsed.shift_id.trim().to_string();
    parsed.role_type = parsed.role_type.and_then(|value| match value.trim() {
        "" => None,
        v => Some(v.to_string()),
    });
    parsed.terminal_name = parsed.terminal_name.and_then(|value| match value.trim() {
        "" => None,
        v => Some(v.to_string()),
    });
    parsed.snapshot_check_out_time =
        parsed
            .snapshot_check_out_time
            .and_then(|value| match value.trim() {
                "" => None,
                v => Some(v.to_string()),
            });

    if parsed.shift_id.is_empty() {
        return Err("Missing shiftId".into());
    }

    Ok(parsed)
}

fn parse_cashier_shift_payload(
    arg0: Option<serde_json::Value>,
) -> Result<CashierShiftPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(cashier_shift_id)) => serde_json::json!({
            "cashierShiftId": cashier_shift_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let mut parsed: CashierShiftPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid cashier shift payload: {e}"))?;
    parsed.cashier_shift_id = parsed.cashier_shift_id.trim().to_string();
    if parsed.cashier_shift_id.is_empty() {
        return Err("Missing cashierShiftId".into());
    }
    Ok(parsed)
}

fn parse_staff_payment_mutation_payload(
    arg0: Option<serde_json::Value>,
) -> Result<ShiftStaffPaymentMutationPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };

    let mut parsed: ShiftStaffPaymentMutationPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid staff payment payload: {e}"))?;
    parsed.payment_id = parsed.payment_id.and_then(|value| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });
    parsed.cashier_shift_id = parsed.cashier_shift_id.trim().to_string();
    parsed.paid_to_staff_id = parsed.paid_to_staff_id.trim().to_string();
    parsed.payment_type = parsed.payment_type.and_then(|value| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });
    parsed.notes = parsed.notes.and_then(|value| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });

    if parsed.cashier_shift_id.is_empty() {
        return Err("Missing cashierShiftId".into());
    }
    if parsed.paid_to_staff_id.is_empty() {
        return Err("Missing paidToStaffId".into());
    }
    if parsed.amount <= 0.0 {
        return Err("Amount must be positive".into());
    }

    Ok(parsed)
}

fn parse_staff_payment_delete_payload(
    arg0: Option<serde_json::Value>,
) -> Result<ShiftStaffPaymentDeletePayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };

    let mut parsed: ShiftStaffPaymentDeletePayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid staff payment delete payload: {e}"))?;
    parsed.payment_id = parsed.payment_id.trim().to_string();
    parsed.cashier_shift_id = parsed.cashier_shift_id.trim().to_string();
    if parsed.payment_id.is_empty() {
        return Err("Missing paymentId".into());
    }
    if parsed.cashier_shift_id.is_empty() {
        return Err("Missing cashierShiftId".into());
    }

    Ok(parsed)
}

fn parse_staff_payments_by_staff_payload(
    arg0: Option<serde_json::Value>,
) -> Result<ShiftStaffPaymentsByStaffPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(staff_id)) => serde_json::json!({
            "staffId": staff_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let mut parsed: ShiftStaffPaymentsByStaffPayload = serde_json::from_value(payload)
        .map_err(|e| format!("Invalid staff payments payload: {e}"))?;
    parsed.staff_id = parsed.staff_id.trim().to_string();
    parsed.date_from = parsed
        .date_from
        .and_then(|v| if v.trim().is_empty() { None } else { Some(v) });
    parsed.date_to = parsed
        .date_to
        .and_then(|v| if v.trim().is_empty() { None } else { Some(v) });
    if parsed.staff_id.is_empty() {
        return Err("Missing staffId".into());
    }
    Ok(parsed)
}

fn parse_staff_date_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<ShiftStaffDatePayload, String> {
    let payload = match (arg0, arg1) {
        (Some(serde_json::Value::String(staff_id)), Some(serde_json::Value::String(date))) => {
            serde_json::json!({
                "staffId": staff_id,
                "date": date
            })
        }
        (Some(serde_json::Value::Object(mut obj)), Some(serde_json::Value::String(date))) => {
            obj.entry("date".to_string())
                .or_insert(serde_json::Value::String(date));
            serde_json::Value::Object(obj)
        }
        (Some(serde_json::Value::String(staff_id)), Some(serde_json::Value::Object(mut obj))) => {
            obj.entry("staffId".to_string())
                .or_insert(serde_json::Value::String(staff_id));
            serde_json::Value::Object(obj)
        }
        (lhs, rhs) => merge_payload_args(lhs, rhs),
    };

    let mut parsed: ShiftStaffDatePayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid staff/date payload: {e}"))?;
    parsed.staff_id = parsed.staff_id.trim().to_string();
    parsed.date = parsed.date.trim().to_string();
    if parsed.staff_id.is_empty() {
        return Err("Missing staffId".into());
    }
    if parsed.date.is_empty() {
        return Err("Missing date".into());
    }
    Ok(parsed)
}

fn parse_branch_payload(arg0: Option<serde_json::Value>) -> Result<ShiftBranchPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(branch_id)) => serde_json::json!({
            "branchId": branch_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let mut parsed: ShiftBranchPayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid branch payload: {e}"))?;
    parsed.branch_id = parsed.branch_id.trim().to_string();
    if parsed.branch_id.is_empty() {
        return Err("Missing branchId".into());
    }
    Ok(parsed)
}

fn ensure_staff_payments_table(conn: &rusqlite::Connection) -> Result<(), String> {
    shift_service::ensure_staff_payments_table(conn)
}

fn map_scheduled_shift_row(row: &serde_json::Value) -> serde_json::Value {
    let staff_node = row.get("staff");
    let staff_obj = match staff_node {
        Some(serde_json::Value::Object(obj)) => Some(serde_json::Value::Object(obj.clone())),
        Some(serde_json::Value::Array(arr)) => arr
            .first()
            .and_then(|v| v.as_object().cloned())
            .map(serde_json::Value::Object),
        _ => None,
    };
    let staff_first = staff_obj
        .as_ref()
        .and_then(|s| s.get("first_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let staff_last = staff_obj
        .as_ref()
        .and_then(|s| s.get("last_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let staff_name = format!("{} {}", staff_first, staff_last).trim().to_string();

    serde_json::json!({
        "id": row.get("id").cloned().unwrap_or(serde_json::Value::Null),
        "staffId": row.get("staff_id").cloned().unwrap_or(serde_json::Value::Null),
        "branchId": row.get("branch_id").cloned().unwrap_or(serde_json::Value::Null),
        "startTime": row.get("start_time").cloned().unwrap_or(serde_json::Value::Null),
        "endTime": row.get("end_time").cloned().unwrap_or(serde_json::Value::Null),
        "breakStart": row.get("break_start").cloned().unwrap_or(serde_json::Value::Null),
        "breakEnd": row.get("break_end").cloned().unwrap_or(serde_json::Value::Null),
        "status": row.get("status").cloned().unwrap_or(serde_json::Value::Null),
        "notes": row.get("notes").cloned().unwrap_or(serde_json::Value::Null),
        "staffName": if staff_name.is_empty() { "Unknown".to_string() } else { staff_name },
        "staffCode": staff_obj
            .as_ref()
            .and_then(|s| s.get("staff_code"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
    })
}

/// Starts (or re-authorizes the same key of) the selected cashier's original
/// gift-card financial opening. The PIN is a transient request field only;
/// the ordinary `shift_open` is untouched and never called first.
#[tauri::command]
pub async fn shift_financial_opening_begin(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.ok_or("Missing financial opening payload")?;
    let result = crate::gift_financial_opening::begin_opening(&db, &payload).await?;
    schedule_financial_opening_sync(&result);
    Ok(result)
}

/// Same-cashier hosted re-authorization of an existing original opening
/// (restart, expiry or refusal); it changes only the volatile authorization.
#[tauri::command]
pub async fn shift_financial_opening_authorize(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.ok_or("Missing financial opening payload")?;
    let result = crate::gift_financial_opening::authorize_opening(&db, &payload).await?;
    schedule_financial_opening_sync(&result);
    Ok(result)
}

/// Nonsecret status of one original opening, or of this terminal's open ones.
#[tauri::command]
pub async fn shift_financial_opening_status(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_financial_opening_status", move || {
        let db = crate::main_thread::state::<db::DbState>();
        crate::gift_financial_opening::opening_status(&db, arg0.as_ref())
    })
    .await
}

/// Native-only clear of every dedicated hosted cashier authorization (e.g. on
/// logout), fencing in-flight issuance too. Durable originals, their queue
/// items and the main login are untouched; no credential is returned.
#[tauri::command]
pub async fn shift_financial_opening_clear_authorization() -> Result<serde_json::Value, String> {
    Ok(crate::gift_financial_opening::clear_authorizations())
}

/// Original-cashier hosted renewal of one retained pending financial closing
/// (after its local close, a restart or expiry). It changes only the volatile
/// authorization and never schedules the opening or ordinary shift sync.
#[tauri::command]
pub async fn shift_financial_closing_authorize(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.ok_or("Missing financial closing payload")?;
    crate::gift_financial_opening::authorize_closing(&db, &payload).await
}

/// Nonsecret recovery list of the selected original cashier's retained
/// financial closings in the current trusted terminal scope.
#[tauri::command]
pub async fn shift_financial_closing_list_pending(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_financial_closing_list_pending", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.ok_or("Missing financial closing payload")?;
        crate::gift_financial_closing::list_pending_closings(&db, &payload)
    })
    .await
}

/// Nonsecret status of one retained financial closing; confirmed only from
/// its adopted canonical proof.
#[tauri::command]
pub async fn shift_financial_closing_status(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_financial_closing_status", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.ok_or("Missing financial closing payload")?;
        crate::gift_financial_closing::closing_status(&db, &payload)
    })
    .await
}

/// Explicit retry of one retained original: natively makes only its exact
/// protected queue row due again, then wakes the existing native sync (the
/// `sync_force` path) without awaiting it. `queued` is not completion.
#[tauri::command]
pub async fn shift_financial_closing_retry(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_financial_closing_retry", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.ok_or("Missing financial closing payload")?;
        let (reply, wake) = crate::gift_financial_closing::request_closing_retry(&db, &payload)?;
        if wake {
            tauri::async_runtime::spawn(async move {
                let sync_state = crate::main_thread::state::<std::sync::Arc<crate::sync::SyncState>>()
                    .inner()
                    .clone();
                let db = crate::main_thread::state::<db::DbState>();
                match crate::sync::force_sync(&db, &sync_state, crate::main_thread::shared()).await {
                    Ok(()) => {
                        let _ = crate::main_thread::emit(
                            "sync_complete",
                            serde_json::json!({ "trigger": "gift_closing_retry" }),
                        );
                    }
                    // The raw sync error stays native; the renderer re-reads status.
                    Err(_) => {
                        let _ = crate::main_thread::emit(
                            "sync_error",
                            serde_json::json!({ "error": "GIFT_CLOSING_RETRY_WAKE_FAILED", "trigger": "gift_closing_retry" }),
                        );
                    }
                }
            });
        }
        Ok(reply)
    })
    .await
}

fn schedule_financial_opening_sync(result: &serde_json::Value) {
    if let Some(shift_id) = crate::gift_financial_opening::opening_shift_id(result) {
        schedule_immediate_sync("shift", shift_id);
    }
}

fn begin_staff_shift_open() -> Option<crate::support::critical_op::CriticalToken> {
    // Give check-in priority over support without waiting on support admission.
    crate::support::critical_op::global()
        .try_begin_critical(crate::support::critical_op::CriticalKind::Checkout)
        .ok()
}

fn open_staff_shift(
    db: &db::DbState,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Native admission records whether this person's PIN was checked on this till.
    let staff_id = value_str(payload, &["staffId", "staff_id"]).unwrap_or_default();
    let admission = crate::offline_check_in::admission_for(&staff_id, chrono::Utc::now());
    let result = shift_service::open_shift_with_admission(db, payload, &admission)?;
    if admission != crate::offline_check_in::CheckInAdmission::Ordinary {
        crate::offline_check_in::complete(&staff_id);
    }
    Ok(result)
}

#[tauri::command]
pub async fn shift_open(arg0: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    let support_critical = begin_staff_shift_open();
    run_blocking_command("shift_open", move || {
        let _support_critical = support_critical;
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.ok_or("Missing shift payload")?;
        let result = open_staff_shift(&db, &payload)?;
        if let Some(shift_id) = result.get("shiftId").and_then(serde_json::Value::as_str) {
            schedule_immediate_sync("shift", shift_id.to_string());
        }
        let _ = crate::main_thread::emit(
            "shift_updated",
            serde_json::json!({
                "action": "open",
                "shift": result
            }),
        );
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn shift_close(arg0: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::ShiftClose,
    );
    run_blocking_command("shift_close", move || {
        let _support_critical = _support_critical;
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.ok_or("Missing shift close payload")?;
        let requested_shift_id = value_str(&payload, &["shiftId", "shift_id"]);
        let mut result = shift_service::close_shift(&db, &payload)?;
        let success = result
            .get("success")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if !success {
            return Ok(result);
        }
        finish_shift_close(&db, requested_shift_id, &mut result);
        Ok(result)
    })
    .await
}

/// Shared after-commit work. The renderer's staff checkout can also request
/// its own slip; support uses the native checkout queue once through here.
pub(crate) fn finish_shift_close(
    db: &db::DbState,
    requested_shift_id: Option<String>,
    result: &mut serde_json::Value,
) {
    // A checked-out person no longer acts for remote support (1.4.143).
    if let Some(shift_id) = requested_shift_id.as_deref() {
        let mut checked_out_staff: Option<String> = None;
        if let Ok(conn) = db.conn.lock() {
            if let Ok(staff_id) = conn.query_row(
                "SELECT staff_id FROM staff_shifts WHERE id = ?1",
                [shift_id],
                |row| row.get::<_, String>(0),
            ) {
                crate::hosted_staff_sessions::forget(&staff_id);
                checked_out_staff = Some(staff_id);
            }
        }
        // ...nor as the desktop repair actor (#141); outside the database lock.
        if let Some(staff_id) = checked_out_staff {
            if let Err(error) = crate::storage::repair_shift_session_clear(Some(&staff_id)) {
                tracing::warn!(error_code = %error, "Repair shift actor not withdrawn at check-out");
            }
        }
    }
    // A gift-bound close is only captured locally, pending financial
    // confirmation: no generic auto-print and no ordinary sync handling.
    if is_gift_financial_close(result) {
        let _ = crate::main_thread::emit(
            "shift_updated",
            serde_json::json!({
                "action": "close",
                "shift": result.clone()
            }),
        );
        return;
    }

    let shift_id = value_str(result, &["id", "shiftId", "shift_id"])
        .or_else(|| {
            result
                .get("shift")
                .and_then(|shift| value_str(shift, &["id", "shiftId", "shift_id"]))
        })
        .or(requested_shift_id);
    if let Some(shift_id) = shift_id {
        if crate::print::is_print_action_enabled(db, "shift_close") {
            match print::enqueue_print_job(
                db,
                "shift_checkout",
                &shift_id,
                None,
                crate::main_thread::shared(),
            ) {
                Ok(job) => {
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert("autoPrintJob".to_string(), job);
                    }
                }
                Err(error) => {
                    warn!(
                        shift_id = %shift_id,
                        error = %error,
                        "Failed to enqueue automatic shift checkout print job"
                    );
                }
            }
        }
        schedule_immediate_sync("shift", shift_id);
    }

    let _ = crate::main_thread::emit(
        "shift_updated",
        serde_json::json!({
            "action": "close",
            "shift": result.clone()
        }),
    );
}

/// A native gift-bound close result, pending financial confirmation.
fn is_gift_financial_close(result: &serde_json::Value) -> bool {
    result
        .get("giftFinancialClosing")
        .is_some_and(serde_json::Value::is_object)
}

#[tauri::command]
pub async fn shift_record_satellite_handover(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.ok_or_else(|| "Missing payload".to_string())?;
    crate::satellite_handover::record(&db, &payload).await
}

#[tauri::command]
pub async fn shift_get_active(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_active", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_staff_payload(arg0)?;
        shift_service::get_active(&db, &payload.staff_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_active_for_branch(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_active_for_branch", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_branch_payload(arg0)?;
        shift_service::get_active_for_branch(&db, &payload.branch_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_by_id(arg0: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_by_id", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_cashier_shift_payload(arg0)?;
        shift_service::get_shift_by_id(&db, &payload.cashier_shift_id)
    })
    .await
}

/// Read-only Staff screen routing for a shift on the configured till.
#[tauri::command]
pub async fn shift_can_lend_authority(arg0: Option<serde_json::Value>) -> Result<bool, String> {
    run_blocking_command("shift_can_lend_authority", move || {
        use rusqlite::OptionalExtension;
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_cashier_shift_payload(arg0)?;
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let Some((terminal, branch)) = crate::auth::terminal_identity_value(&conn, "terminal_id")
            .zip(crate::auth::terminal_identity_value(&conn, "branch_id"))
        else {
            return Ok(false);
        };
        let row = conn
            .query_row(
                "SELECT staff_id, instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') != 0, check_in_time
                 FROM staff_shifts WHERE id=?1 AND terminal_id=?2 AND branch_id=?3 AND status='active'",
                rusqlite::params![payload.cashier_shift_id, terminal, branch],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, String>(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let now = chrono::Utc::now();
        Ok(row.is_some_and(|(staff_id, marked, opened_at)| {
            crate::auth::shift_can_lend_authority(&staff_id, &terminal, marked, &opened_at, now, || {
                crate::hosted_staff_sessions::usable(&staff_id, now)
            })
        }))
    })
    .await
}

#[tauri::command]
pub async fn shift_get_sync_state(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_sync_state", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_cashier_shift_payload(arg0)?;
        shift_service::get_shift_sync_state(&db, &payload.cashier_shift_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_active_by_terminal(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_active_by_terminal", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_branch_terminal_payload(arg0, arg1)?;
        shift_service::get_active_by_terminal(&db, &payload.branch_id, &payload.terminal_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_active_by_terminal_loose(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_active_by_terminal_loose", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_terminal_payload(arg0)?;
        shift_service::get_active_by_terminal_loose(&db, &payload.terminal_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_active_cashier_by_terminal(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_active_cashier_by_terminal", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_branch_terminal_payload(arg0, arg1)?;
        shift_service::get_active_cashier_by_terminal(&db, &payload.branch_id, &payload.terminal_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_check_in_eligibility(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_check_in_eligibility", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_branch_terminal_payload(arg0, arg1)?;
        shift_service::get_check_in_eligibility(&db, &payload.branch_id, &payload.terminal_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_active_cashier_by_terminal_loose(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_active_cashier_by_terminal_loose", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_terminal_payload(arg0)?;
        shift_service::get_active_cashier_by_terminal_loose(&db, &payload.terminal_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_summary(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_summary", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_summary_payload(arg0, arg1)?;
        let _skip_backfill = payload.skip_backfill;
        shift_service::get_shift_summary(&db, &payload.shift_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_print_checkout(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_print_checkout", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_print_checkout_payload(arg0)?;
        let summary = match shift_service::get_shift_summary(&db, &payload.shift_id) {
            Ok(summary) => summary,
            Err(error) => {
                return Ok(serde_json::json!({
                    "success": false,
                    "error": error,
                    "shiftId": payload.shift_id,
                    "roleType": payload.role_type,
                    "terminalName": payload.terminal_name,
                }));
            }
        };

        let shift = summary
            .get("shift")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let role_type = payload.role_type.unwrap_or_else(|| {
            value_str(&shift, &["role_type", "roleType"]).unwrap_or_else(|| "staff".to_string())
        });
        let terminal_name = payload.terminal_name.or_else(|| {
            db.conn.lock().ok().and_then(|conn| {
                ["name", "display_name", "displayName"]
                    .iter()
                    .find_map(|key| db::get_setting(&conn, "terminal", key))
                    .map(|value| value.trim().to_string())
                    .filter(|value| {
                        !value.is_empty()
                            && !value.to_ascii_lowercase().starts_with("terminal-")
                            && !value.to_ascii_lowercase().starts_with("term-")
                    })
            })
        });
        let shift_id = payload.shift_id.clone();
        let role_type_for_job = role_type.clone();
        let terminal_name_for_job = terminal_name.clone();

        if !crate::print::is_print_action_enabled(&db, "shift_close") {
            return Ok(serde_json::json!({ "success": true, "skipped": true }));
        }

        // A gift-bound original prints only after its strict adopted close proof,
        // and only its frozen canonical amounts; the caller's snapshot is dropped.
        let gift_close = db
            .conn
            .lock()
            .map_err(|e| e.to_string())
            .and_then(|conn| print::gift_close_checkout_binding(&conn, &payload.shift_id));
        let gift_bound = match gift_close {
            Ok(binding) => binding.is_some(),
            Err(error) => {
                return Ok(serde_json::json!({
                    "success": false,
                    "pending": true,
                    "code": print::GIFT_CLOSE_PRINT_NOT_FINAL,
                    "error": error,
                    "shiftId": payload.shift_id,
                    "roleType": role_type,
                    "terminalName": terminal_name,
                }));
            }
        };
        let caller_snapshot = |value: serde_json::Value| {
            if gift_bound {
                serde_json::Value::Null
            } else {
                value
            }
        };

        let (expected_amount, variance_amount) = current_checkout_print_amounts(
            &summary,
            payload.expected_amount,
            payload.closing_amount,
            payload.variance_amount,
        );
        let print_payload = serde_json::json!({
            "shiftId": shift_id,
            "roleType": role_type_for_job,
            "terminalName": terminal_name_for_job,
            "snapshotCheckOutTime": caller_snapshot(serde_json::json!(payload.snapshot_check_out_time)),
            "expectedAmount": caller_snapshot(serde_json::json!(expected_amount)),
            "closingAmount": caller_snapshot(serde_json::json!(payload.closing_amount)),
            "varianceAmount": caller_snapshot(serde_json::json!(variance_amount)),
        });

        match print::enqueue_print_job_with_payload(
            &db,
            "shift_checkout",
            &payload.shift_id,
            None,
            Some(&print_payload),
            crate::main_thread::shared(),
        ) {
            Ok(job) => Ok(serde_json::json!({
                "success": true,
                "queued": true,
                "shiftId": payload.shift_id,
                "roleType": role_type,
                "terminalName": terminal_name,
                "job": job,
                "jobId": job.get("jobId").cloned().unwrap_or(serde_json::Value::Null),
            })),
            Err(error) => Ok(serde_json::json!({
                "success": false,
                "error": error,
                "shiftId": payload.shift_id,
                "roleType": role_type,
                "terminalName": terminal_name,
            })),
        }
    })
    .await
}

fn current_checkout_print_amounts(
    summary: &serde_json::Value,
    expected: Option<f64>,
    closing: Option<f64>,
    variance: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    if summary
        .pointer("/shift/role_type")
        .and_then(serde_json::Value::as_str)
        == Some("driver")
        && summary
            .pointer("/shift/status")
            .and_then(serde_json::Value::as_str)
            == Some("active")
        && summary
            .pointer("/shift/check_out_time")
            .is_none_or(serde_json::Value::is_null)
    {
        // The screen can predate a receipt sync. Printing reads a fresh native
        // summary and must not replace its money with that older UI snapshot.
        let current = summary
            .get("amountToReturn")
            .and_then(serde_json::Value::as_f64);
        return (
            current,
            closing
                .zip(current)
                .map(|(actual, expected)| actual - expected),
        );
    }
    (expected, variance)
}

#[tauri::command]
pub async fn shift_record_expense(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_record_expense", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.ok_or("Missing expense payload")?;
        let result = shift_service::record_expense(&db, &payload)?;
        if let Some(expense_id) = result.get("expenseId").and_then(serde_json::Value::as_str) {
            schedule_immediate_sync("shift_expense", expense_id.to_string());
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn shift_delete_expense(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_delete_expense", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let parsed = parse_shift_expense_delete_payload(arg0, arg1)?;
        let payload = serde_json::json!({
            "expenseId": parsed.expense_id,
            "shiftId": parsed.shift_id,
        });
        let result = shift_service::delete_expense(&db, &payload)?;
        if let Some(expense_id) = result.get("expenseId").and_then(serde_json::Value::as_str) {
            schedule_immediate_sync("shift_expense", expense_id.to_string());
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_expenses(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_expenses", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_shift_summary_payload(arg0, None)?;
        shift_service::get_expenses(&db, &payload.shift_id)
    })
    .await
}

#[tauri::command]
pub async fn shift_record_staff_payment(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_record_staff_payment", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let parsed = parse_staff_payment_mutation_payload(arg0)?;
        let payload = serde_json::json!({
            "cashierShiftId": parsed.cashier_shift_id,
            "paidToStaffId": parsed.paid_to_staff_id,
            "amount": parsed.amount,
            "paymentType": parsed.payment_type.unwrap_or_else(|| "wage".to_string()),
            "notes": parsed.notes,
        });
        let result = shift_service::record_staff_payment(&db, &payload)?;
        if let Some(payment_id) = result.get("paymentId").and_then(serde_json::Value::as_str) {
            schedule_immediate_sync("staff_payment", payment_id.to_string());
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn shift_update_staff_payment(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_update_staff_payment", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let parsed = parse_staff_payment_mutation_payload(arg0)?;
        let payment_id = parsed.payment_id.ok_or("Missing paymentId")?;
        let payload = serde_json::json!({
            "paymentId": payment_id,
            "cashierShiftId": parsed.cashier_shift_id,
            "paidToStaffId": parsed.paid_to_staff_id,
            "amount": parsed.amount,
            "paymentType": parsed.payment_type.unwrap_or_else(|| "wage".to_string()),
            "notes": parsed.notes,
        });
        let result = shift_service::update_staff_payment(&db, &payload)?;
        if let Some(payment_id) = result.get("paymentId").and_then(serde_json::Value::as_str) {
            schedule_immediate_sync("staff_payment", payment_id.to_string());
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn shift_delete_staff_payment(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_delete_staff_payment", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let parsed = parse_staff_payment_delete_payload(arg0)?;
        let payload = serde_json::json!({
            "paymentId": parsed.payment_id,
            "cashierShiftId": parsed.cashier_shift_id,
        });
        let result = shift_service::delete_staff_payment(&db, &payload)?;
        if let Some(payment_id) = result.get("paymentId").and_then(serde_json::Value::as_str) {
            schedule_immediate_sync("staff_payment", payment_id.to_string());
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn shift_get_staff_payments(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_staff_payments", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_cashier_shift_payload(arg0)?;
        let cashier_shift_id = payload.cashier_shift_id;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_staff_payments_table(&conn)?;

        let mut stmt = conn
            .prepare(
                "SELECT sp.id, sp.cashier_shift_id, sp.paid_to_staff_id, sp.amount, sp.payment_type, sp.notes, sp.created_at, sp.updated_at,
                    (SELECT ss.staff_name
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1) AS staff_name,
                    (SELECT ss.role_type
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1) AS role_type
             FROM staff_payments sp
             WHERE sp.cashier_shift_id = ?1
             ORDER BY sp.created_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![cashier_shift_id], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "cashier_shift_id": row.get::<_, String>(1)?,
                    "paid_to_staff_id": row.get::<_, String>(2)?,
                    "amount": row.get::<_, f64>(3)?,
                    "payment_type": row.get::<_, String>(4)?,
                    "notes": row.get::<_, Option<String>>(5)?,
                    "created_at": row.get::<_, String>(6)?,
                    "updated_at": row.get::<_, String>(7)?,
                    "staff_name": row.get::<_, Option<String>>(8)?,
                    "role_type": row.get::<_, Option<String>>(9)?,
                }))
            })
            .map_err(|e| e.to_string())?;
        let items: Vec<serde_json::Value> = rows.filter_map(|r| r.ok()).collect();
        Ok(serde_json::json!(items))
    })
    .await
}

#[tauri::command]
pub async fn shift_get_staff_payments_by_staff(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_get_staff_payments_by_staff", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_staff_payments_by_staff_payload(arg0)?;
        let staff_id = payload.staff_id;
        let date_from = payload.date_from;
        let date_to = payload.date_to;

        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_staff_payments_table(&conn)?;

        let query =
            "SELECT sp.id, sp.cashier_shift_id, sp.paid_to_staff_id, sp.amount, sp.payment_type, sp.notes,
                sp.created_at, sp.updated_at,
                (SELECT ss.staff_name
                 FROM staff_shifts ss
                 WHERE ss.id = sp.cashier_shift_id
                 LIMIT 1) AS cashier_name
                 FROM staff_payments sp
                 WHERE sp.paid_to_staff_id = ?1
                   AND (?2 IS NULL OR substr(sp.created_at, 1, 10) >= ?2)
                   AND (?3 IS NULL OR substr(sp.created_at, 1, 10) <= ?3)
                 ORDER BY sp.created_at DESC";
        let mut stmt = conn.prepare(query).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![staff_id, date_from, date_to], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "cashier_shift_id": row.get::<_, String>(1)?,
                    "paid_to_staff_id": row.get::<_, String>(2)?,
                    "amount": row.get::<_, f64>(3)?,
                    "payment_type": row.get::<_, String>(4)?,
                    "notes": row.get::<_, Option<String>>(5)?,
                    "created_at": row.get::<_, String>(6)?,
                    "updated_at": row.get::<_, String>(7)?,
                    "cashier_name": row.get::<_, Option<String>>(8)?,
                }))
            })
            .map_err(|e| e.to_string())?;
        let items: Vec<serde_json::Value> = rows.filter_map(|r| r.ok()).collect();
        Ok(serde_json::json!(items))
    })
    .await
}

#[tauri::command]
pub async fn shift_get_staff_payment_total_for_date(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<f64, String> {
    run_blocking_command("shift_get_staff_payment_total_for_date", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = parse_staff_date_payload(arg0, arg1)?;
        let staff_id = payload.staff_id;
        let date = payload.date;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_staff_payments_table(&conn)?;
        let total: f64 = conn
            .query_row(
                "SELECT COALESCE(SUM(amount), 0) FROM staff_payments
             WHERE paid_to_staff_id = ?1 AND substr(created_at, 1, 10) = ?2",
                rusqlite::params![staff_id, date],
                |row| row.get(0),
            )
            .unwrap_or(0.0);
        Ok(total)
    })
    .await
}

#[tauri::command]
pub async fn shift_backfill_driver_earnings(
    _arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("shift_backfill_driver_earnings", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;

        // Read legacy JSON array from local_settings
        let json_str = db::get_setting(&conn, "local", "driver_earnings_v1");
        let entries: Vec<serde_json::Value> = match json_str {
            Some(s) => serde_json::from_str(&s).unwrap_or_default(),
            None => {
                return Ok(
                    serde_json::json!({ "message": "No legacy data found", "processed": 0, "total": 0 }),
                )
            }
        };

        let total = entries.len();
        let mut processed = 0i64;

        for entry in &entries {
            let id =
                value_str(entry, &["id"]).unwrap_or_else(|| format!("de-bf-{}", uuid::Uuid::new_v4()));
            let driver_id = match value_str(entry, &["driverId", "driver_id"]) {
                Some(v) => v,
                None => continue,
            };
            let shift_id = value_str(
                entry,
                &["shiftId", "shift_id", "staffShiftId", "staff_shift_id"],
            );
            let order_id = match value_str(entry, &["orderId", "order_id"]) {
                Some(v) => v,
                None => continue,
            };
            let branch_id = value_str(entry, &["branchId", "branch_id"]).unwrap_or_default();
            let delivery_fee = value_f64(entry, &["deliveryFee", "delivery_fee"]).unwrap_or(0.0);
            let tip_amount = value_f64(entry, &["tipAmount", "tip_amount"]).unwrap_or(0.0);
            let total_earning = delivery_fee + tip_amount;
            let payment_method = value_str(entry, &["paymentMethod", "payment_method"])
                .unwrap_or_else(|| "cash".to_string());
            let cash_collected = value_f64(entry, &["cashCollected", "cash_collected"]).unwrap_or(0.0);
            let card_amount = value_f64(entry, &["cardAmount", "card_amount"]).unwrap_or(0.0);
            let cash_to_return = cash_collected - card_amount;
            let order_details = entry
                .get("orderDetails")
                .or_else(|| entry.get("order_details"))
                .map(|v| v.to_string());
            let created_at = value_str(entry, &["createdAt", "created_at"])
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            let updated_at = value_str(entry, &["updatedAt", "updated_at"])
                .unwrap_or_else(|| Utc::now().to_rfc3339());

            let result = conn.execute(
                "INSERT OR IGNORE INTO driver_earnings (
                id, driver_id, staff_shift_id, order_id, branch_id,
                delivery_fee, tip_amount, total_earning,
                payment_method, cash_collected, card_amount, cash_to_return,
                order_details, settled, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, ?14, ?15)",
                params![
                    id,
                    driver_id,
                    shift_id,
                    order_id,
                    branch_id,
                    delivery_fee,
                    tip_amount,
                    total_earning,
                    payment_method,
                    cash_collected,
                    card_amount,
                    cash_to_return,
                    order_details,
                    created_at,
                    updated_at
                ],
            );

            match result {
                Ok(rows) if rows > 0 => processed += 1,
                Ok(_) => {} // INSERT OR IGNORE skipped duplicate
                Err(e) => warn!("Backfill skip for order {order_id}: {e}"),
            }
        }

        // Delete the legacy JSON key after successful backfill
        if processed > 0 || total > 0 {
            let _ = conn.execute(
                "DELETE FROM local_settings WHERE setting_category = 'local' AND setting_key = 'driver_earnings_v1'",
                [],
            );
            info!("Driver earnings backfill complete: {processed}/{total} migrated from JSON to SQL");
        }

        Ok(serde_json::json!({
            "message": "Backfill completed",
            "processed": processed,
            "total": total
        }))
    })
    .await
}

#[tauri::command]
pub async fn shift_get_scheduled_shifts(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.unwrap_or(serde_json::json!({}));
    let branch_id = value_str(&payload, &["branchId", "branch_id"]).ok_or("Missing branchId")?;
    let start_date =
        value_str(&payload, &["startDate", "start_date"]).ok_or("Missing startDate")?;
    let end_date = value_str(&payload, &["endDate", "end_date"]).ok_or("Missing endDate")?;
    let staff_id = value_str(&payload, &["staffId", "staff_id"]);

    let mut params = vec![
        (
            "select",
            "id,staff_id,branch_id,start_time,end_time,break_start,break_end,status,notes,staff(id,first_name,last_name,staff_code)"
                .to_string(),
        ),
        ("branch_id", format!("eq.{branch_id}")),
        ("start_time", format!("gte.{start_date}")),
        ("start_time", format!("lte.{end_date}")),
        ("order", "start_time.asc".to_string()),
    ];
    if let Some(sid) = staff_id {
        params.push(("staff_id", format!("eq.{sid}")));
    }

    let raw = fetch_supabase_rows("salon_staff_shifts", &params).await?;
    let arr = raw.as_array().cloned().unwrap_or_default();
    let mapped: Vec<serde_json::Value> = arr.iter().map(map_scheduled_shift_row).collect();
    Ok(serde_json::json!(mapped))
}

#[tauri::command]
pub async fn shift_get_today_scheduled_shifts(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let payload = parse_branch_payload(arg0)?;
    let branch_id = payload.branch_id;
    let now_local = Local::now();
    let y = now_local.year();
    let m = now_local.month();
    let d = now_local.day();
    let start_local = Local
        .with_ymd_and_hms(y, m, d, 0, 0, 0)
        .single()
        .ok_or("Failed to compute local start of day")?;
    let end_local = Local
        .with_ymd_and_hms(y, m, d, 23, 59, 59)
        .single()
        .ok_or("Failed to compute local end of day")?;

    let params = vec![
        (
            "select",
            "id,staff_id,branch_id,start_time,end_time,break_start,break_end,status,notes,staff(id,first_name,last_name,staff_code)"
                .to_string(),
        ),
        ("branch_id", format!("eq.{branch_id}")),
        ("start_time", format!("gte.{}", start_local.to_rfc3339())),
        ("start_time", format!("lte.{}", end_local.to_rfc3339())),
        ("order", "start_time.asc".to_string()),
    ];

    let raw = fetch_supabase_rows("salon_staff_shifts", &params).await?;
    let arr = raw.as_array().cloned().unwrap_or_default();
    let mapped: Vec<serde_json::Value> = arr.iter().map(map_scheduled_shift_row).collect();
    Ok(serde_json::json!(mapped))
}

#[cfg(test)]
mod dto_tests {
    use super::*;

    #[test]
    fn driver_preview_print_uses_fresh_receipts_and_preserves_closed_snapshots() {
        let mut summary = serde_json::json!({
            "shift": {"role_type": "driver", "status": "active", "check_out_time": null},
            "amountToReturn": 31.8,
        });
        assert_eq!(
            current_checkout_print_amounts(&summary, Some(16.6), None, None),
            (Some(31.8), None)
        );
        assert_eq!(
            current_checkout_print_amounts(&summary, Some(16.6), Some(31.8), Some(15.2)),
            (Some(31.8), Some(0.0))
        );
        summary["shift"]["status"] = serde_json::json!("closed");
        assert_eq!(
            current_checkout_print_amounts(&summary, Some(16.6), Some(16.6), Some(0.0)),
            (Some(16.6), Some(0.0))
        );
    }

    #[test]
    fn parse_shift_branch_terminal_supports_legacy_strings() {
        let parsed = parse_shift_branch_terminal_payload(
            Some(serde_json::json!("branch-1")),
            Some(serde_json::json!("terminal-1")),
        )
        .expect("legacy branch/terminal args should parse");
        assert_eq!(parsed.branch_id, "branch-1");
        assert_eq!(parsed.terminal_id, "terminal-1");
    }

    #[test]
    fn parse_shift_summary_supports_shift_and_options() {
        let parsed = parse_shift_summary_payload(
            Some(serde_json::json!("shift-1")),
            Some(serde_json::json!({ "skipBackfill": true })),
        )
        .expect("summary payload should parse");
        assert_eq!(parsed.shift_id, "shift-1");
        assert_eq!(parsed.skip_backfill, Some(true));
    }

    #[test]
    fn parse_shift_print_checkout_payload_supports_string_and_object() {
        let from_string = parse_shift_print_checkout_payload(Some(serde_json::json!("shift-3")))
            .expect("string payload should parse");
        let from_object = parse_shift_print_checkout_payload(Some(serde_json::json!({
            "shiftId": "shift-4",
            "roleType": "cashier",
            "terminalName": "Main POS",
            "snapshotCheckOutTime": "2026-03-24T09:30:00Z",
            "expectedAmount": 150.0,
            "closingAmount": 152.0,
            "varianceAmount": 2.0
        })))
        .expect("object payload should parse");
        assert_eq!(from_string.shift_id, "shift-3");
        assert_eq!(from_object.shift_id, "shift-4");
        assert_eq!(from_object.role_type.as_deref(), Some("cashier"));
        assert_eq!(from_object.terminal_name.as_deref(), Some("Main POS"));
        assert_eq!(
            from_object.snapshot_check_out_time.as_deref(),
            Some("2026-03-24T09:30:00Z")
        );
        assert_eq!(from_object.expected_amount, Some(150.0));
        assert_eq!(from_object.closing_amount, Some(152.0));
        assert_eq!(from_object.variance_amount, Some(2.0));
    }

    #[test]
    fn parse_shift_expense_delete_payload_supports_aliases_and_tuple() {
        let from_tuple = parse_shift_expense_delete_payload(
            Some(serde_json::json!("expense-1")),
            Some(serde_json::json!("shift-1")),
        )
        .expect("tuple payload should parse");
        let from_object = parse_shift_expense_delete_payload(
            Some(serde_json::json!({
                "expense_id": "expense-2",
                "staff_shift_id": "shift-2"
            })),
            None,
        )
        .expect("object payload should parse");

        assert_eq!(from_tuple.expense_id, "expense-1");
        assert_eq!(from_tuple.shift_id, "shift-1");
        assert_eq!(from_object.expense_id, "expense-2");
        assert_eq!(from_object.shift_id, "shift-2");
    }

    #[test]
    fn parse_cashier_shift_payload_supports_aliases() {
        let parsed = parse_cashier_shift_payload(Some(serde_json::json!({
            "cashier_shift_id": "shift-2"
        })))
        .expect("cashier shift payload should parse");
        assert_eq!(parsed.cashier_shift_id, "shift-2");
    }

    #[test]
    fn parse_staff_payment_mutation_payload_supports_aliases() {
        let parsed = parse_staff_payment_mutation_payload(Some(serde_json::json!({
            "payment_id": "payment-1",
            "cashier_shift_id": "shift-3",
            "recipient_staff_id": "staff-7",
            "amount": 18.5,
            "payment_type": "bonus",
            "notes": "  payroll correction  "
        })))
        .expect("staff payment mutation payload should parse");

        assert_eq!(parsed.payment_id.as_deref(), Some("payment-1"));
        assert_eq!(parsed.cashier_shift_id, "shift-3");
        assert_eq!(parsed.paid_to_staff_id, "staff-7");
        assert_eq!(parsed.amount, 18.5);
        assert_eq!(parsed.payment_type.as_deref(), Some("bonus"));
        assert_eq!(parsed.notes.as_deref(), Some("payroll correction"));
    }

    #[test]
    fn parse_staff_payment_delete_payload_supports_aliases() {
        let parsed = parse_staff_payment_delete_payload(Some(serde_json::json!({
            "id": "payment-2",
            "shift_id": "shift-9"
        })))
        .expect("staff payment delete payload should parse");

        assert_eq!(parsed.payment_id, "payment-2");
        assert_eq!(parsed.cashier_shift_id, "shift-9");
    }

    #[test]
    fn parse_staff_date_payload_supports_legacy_tuple() {
        let parsed = parse_staff_date_payload(
            Some(serde_json::json!("staff-1")),
            Some(serde_json::json!("2026-02-21")),
        )
        .expect("staff/date tuple payload should parse");
        assert_eq!(parsed.staff_id, "staff-1");
        assert_eq!(parsed.date, "2026-02-21");
    }

    #[test]
    fn parse_branch_payload_supports_string_and_object() {
        let from_string = parse_branch_payload(Some(serde_json::json!("branch-a")))
            .expect("string payload should parse");
        let from_object = parse_branch_payload(Some(serde_json::json!({
            "branchId": "branch-b"
        })))
        .expect("object payload should parse");
        assert_eq!(from_string.branch_id, "branch-a");
        assert_eq!(from_object.branch_id, "branch-b");
    }
}

/// Offline refusals of the financial opening commands; no hosted call is made.
#[cfg(test)]
mod tests {
    const FINANCIAL_ORG: &str = "6da1cebf-7a5f-4b62-9e4f-5a6b7c8d9eaf";
    const FINANCIAL_BRANCH: &str = "7eb2dfc0-8b6a-4c73-8f5a-6b7c8d9eafb0";
    const FINANCIAL_STAFF: &str = "5c90bdae-6f4e-4a51-8d3e-4f5a6b7c8d9e";
    const FINANCIAL_TERMINAL: &str = "terminal-main-01";

    #[test]
    fn gift_financial_close_result_skips_auto_print_and_ordinary_sync() {
        use serde_json::json;
        assert!(super::is_gift_financial_close(&json!({
            "success": true,
            "giftFinancialClosing": { "pendingFinancialConfirmation": true }
        })));
        assert!(!super::is_gift_financial_close(
            &json!({ "success": true, "shiftId": "s" })
        ));
        assert!(!super::is_gift_financial_close(
            &json!({ "success": true, "giftFinancialClosing": null })
        ));
    }

    fn financial_opening_db() -> crate::db::DbState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        // A seeded scope keeps these tests off the OS credential store.
        for (setting, value) in [
            ("organization_id", FINANCIAL_ORG),
            ("branch_id", FINANCIAL_BRANCH),
            ("terminal_id", FINANCIAL_TERMINAL),
        ] {
            crate::db::set_setting(&conn, "terminal", setting, value).expect("seed terminal scope");
        }
        crate::db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::new(),
        }
    }

    #[test]
    fn staff_shift_open_cancels_running_support_and_still_opens() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let _gate = crate::support::critical_op::install_test_gate();
        let db = financial_opening_db();
        {
            let conn = db.conn.lock().unwrap();
            for (key, value) in [
                ("currency", "EUR"),
                ("store_currency_branch_id", FINANCIAL_BRANCH),
                ("store_currency_available", "true"),
                ("store_currency_source", "branch_country"),
            ] {
                crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
            }
        }
        let support = crate::support::critical_op::global()
            .try_begin_support(true, None)
            .unwrap();
        let _staff = super::begin_staff_shift_open();
        let result = super::open_staff_shift(
            &db,
            &serde_json::json!({
                "staffId": FINANCIAL_STAFF, "branchId": FINANCIAL_BRANCH,
                "terminalId": FINANCIAL_TERMINAL, "roleType": "cashier",
            }),
        )
        .unwrap();
        assert!(support.is_cancelled());
        let conn = db.conn.lock().unwrap();
        let notes: Option<String> = conn
            .query_row(
                "SELECT notes FROM staff_shifts WHERE id=?1 AND status='active'",
                [result["shiftId"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(notes, None);
    }

    #[test]
    fn financial_opening_commands_refuse_invalid_requests_before_any_write_or_call() {
        let db = financial_opening_db();
        for (payload, code) in [
            (
                serde_json::json!({ "staffId": FINANCIAL_STAFF, "openingCents": 100, "currency": "EUR" }),
                "PIN_REQUIRED",
            ),
            (
                serde_json::json!({ "staffId": FINANCIAL_STAFF, "openingCents": 100, "currency": "EUR", "pin": "12" }),
                "PIN_REQUIRED",
            ),
            (
                serde_json::json!({ "staffId": FINANCIAL_STAFF, "openingCents": 1.5, "currency": "EUR", "pin": "1234" }),
                "INVALID_OPENING_CENTS",
            ),
            (
                serde_json::json!({ "staffId": FINANCIAL_STAFF, "openingCents": 100, "currency": "eur", "pin": "1234" }),
                "INVALID_CURRENCY",
            ),
            (
                serde_json::json!({ "staffId": "staff-1", "openingCents": 100, "currency": "EUR", "pin": "1234" }),
                "INVALID_STAFF",
            ),
        ] {
            let result = tauri::async_runtime::block_on(
                crate::gift_financial_opening::begin_opening(&db, &payload),
            )
            .expect("a refusal is a value");
            assert_eq!(result["success"], false);
            assert_eq!(result["code"], code, "{payload}");
        }
        let result =
            tauri::async_runtime::block_on(crate::gift_financial_opening::authorize_opening(
                &db,
                &serde_json::json!({ "openingKey": "not-a-key", "pin": "1234" }),
            ))
            .unwrap();
        assert_eq!(result["code"], "INVALID_OPENING_KEY");
        let result = tauri::async_runtime::block_on(crate::gift_financial_opening::authorize_opening(
            &db,
            &serde_json::json!({ "openingKey": uuid::Uuid::new_v4().to_string(), "pin": "1234" }),
        ))
        .unwrap();
        assert_eq!(result["code"], "OPENING_NOT_FOUND");
        let conn = db.conn.lock().unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM gift_financial_openings)
                      + (SELECT COUNT(*) FROM parity_sync_queue)
                      + (SELECT COUNT(*) FROM staff_shifts)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn financial_opening_status_and_same_key_mismatch_stay_local_and_secret_free() {
        let db = financial_opening_db();
        let key = uuid::Uuid::new_v4().to_string();
        {
            let conn = db.conn.lock().unwrap();
            let scope = crate::gift_financial_opening::OpeningScope {
                organization_id: FINANCIAL_ORG.to_string(),
                branch_id: FINANCIAL_BRANCH.to_string(),
                terminal_id: FINANCIAL_TERMINAL.to_string(),
            };
            let request = crate::gift_financial_opening::PrepareRequest {
                opening_key: Some(key.clone()),
                staff_id: FINANCIAL_STAFF.to_string(),
                staff_name: None,
                opening_cents: 2_000,
                currency: "EUR".to_string(),
            };
            crate::gift_financial_opening::prepare_opening(
                &conn,
                &scope,
                &request,
                chrono::Utc::now(),
            )
            .expect("prepare the original");
        }
        let changed = serde_json::json!({
            "openingKey": key,
            "staffId": FINANCIAL_STAFF,
            "openingCents": 2_001,
            "currency": "EUR",
            "pin": "1234"
        });
        let result = tauri::async_runtime::block_on(crate::gift_financial_opening::begin_opening(
            &db, &changed,
        ))
        .unwrap();
        assert_eq!(result["code"], "OPENING_KEY_TUPLE_MISMATCH");

        let status = crate::gift_financial_opening::opening_status(
            &db,
            Some(&serde_json::json!({ "openingKey": key })),
        )
        .unwrap();
        let openings = status["openings"].as_array().unwrap();
        assert_eq!(openings.len(), 1);
        assert_eq!(openings[0]["state"], "pending");
        assert_eq!(openings[0]["usable"], false);
        assert_eq!(openings[0]["hostedAuthorization"]["state"], "required");
        let text = status.to_string().to_ascii_lowercase();
        assert!(!text.contains("\"pin\"") && !text.contains("session"));
        let terminal = crate::gift_financial_opening::opening_status(&db, None).unwrap();
        assert_eq!(terminal["openings"].as_array().unwrap().len(), 1);
        let conn = db.conn.lock().unwrap();
        let shifts: i64 = conn
            .query_row("SELECT COUNT(*) FROM staff_shifts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            shifts, 0,
            "the ordinary shift path is never used as a fallback"
        );
    }
}

/// Explicit, audited adoption of the active pre-v96 cashier's operating unit.
/// On the blocking pool, never the window thread or a runtime worker (field incident
/// 20/10/2026, see database_lock.rs).
#[tauri::command]
pub async fn shift_confirm_legacy_currency(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    crate::database_lock::run_blocking_command("shift_confirm_legacy_currency", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let auth_state = crate::main_thread::state::<crate::auth::AuthState>();
        let _lease = crate::repairs::acquire_terminal_binding_lease()?;
        crate::legacy_shift_currency::confirm(
            &db,
            &auth_state,
            arg0.ok_or("Missing currency confirmation")?,
        )
    })
    .await
}
