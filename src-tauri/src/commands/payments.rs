use chrono::Utc;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use tauri::{Emitter, Manager};

use crate::database_lock::run_blocking_command;
use crate::{db, payload_arg0_as_string, payments, refunds, resolve_order_id};

static ACTIVE_PAYMENT_RECORDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn active_payment_records() -> &'static Mutex<HashSet<String>> {
    ACTIVE_PAYMENT_RECORDS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[derive(Debug)]
pub(crate) struct PaymentRecordReservation(String);

impl Drop for PaymentRecordReservation {
    fn drop(&mut self) {
        if let Ok(mut active) = active_payment_records().lock() {
            active.remove(&self.0);
        }
    }
}

pub(crate) fn reserve_payment_record(order_id: &str) -> Result<PaymentRecordReservation, String> {
    let mut active = active_payment_records()
        .lock()
        .map_err(|error| format!("lock active payment collections: {error}"))?;
    if !active.insert(order_id.to_string()) {
        return Err("A payment collection is already in progress for this order".to_string());
    }
    Ok(PaymentRecordReservation(order_id.to_string()))
}

#[derive(Debug)]
struct PaymentUpdateStatusPayload {
    order_id: String,
    payment_status: String,
    payment_method: Option<String>,
}

#[derive(Debug)]
struct PaymentMethodUpdatePayload {
    order_id: String,
    payment_id: Option<String>,
    payment_method: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaymentVoidPayload {
    #[serde(alias = "payment_id")]
    payment_id: String,
    reason: String,
    #[serde(default, alias = "voided_by")]
    voided_by: Option<String>,
    #[serde(default, alias = "staff_shift_id")]
    staff_shift_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefundVoidPayload {
    #[serde(alias = "payment_id")]
    payment_id: String,
    reason: String,
    #[serde(default, alias = "staff_id")]
    staff_id: Option<String>,
    #[serde(default, alias = "staff_shift_id")]
    staff_shift_id: Option<String>,
}

fn parse_payment_update_status_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    arg2: Option<String>,
) -> Result<PaymentUpdateStatusPayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(serde_json::Value::String(order_id)) => serde_json::json!({
            "orderId": order_id,
            "paymentStatus": arg1,
            "paymentMethod": arg2
        }),
        Some(v) => v,
        None => serde_json::json!({
            "paymentStatus": arg1,
            "paymentMethod": arg2
        }),
    };

    let order_id = payload_arg0_as_string(
        Some(payload.clone()),
        &["orderId", "order_id", "id", "supabaseId", "supabase_id"],
    )
    .ok_or("Missing orderId")?;
    let payment_status = payload
        .get("paymentStatus")
        .or_else(|| payload.get("payment_status"))
        .or_else(|| payload.get("status"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| arg1.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .ok_or("Missing payment status")?;
    let payment_status = match payment_status.to_ascii_lowercase().as_str() {
        "pending" => "pending".to_string(),
        "paid" => "paid".to_string(),
        "partially_paid" => "partially_paid".to_string(),
        "refunded" => "refunded".to_string(),
        "failed" => "failed".to_string(),
        _ => {
            return Err(
                "payment_update_payment_status only supports reconciliation states; use payment_record to capture funds"
                    .into(),
            )
        }
    };
    let payment_method = payload
        .get("paymentMethod")
        .or_else(|| payload.get("payment_method"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| arg2.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));

    Ok(PaymentUpdateStatusPayload {
        order_id: order_id.trim().to_string(),
        payment_status,
        payment_method,
    })
}

fn parse_payment_method_update_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
) -> Result<PaymentMethodUpdatePayload, String> {
    let payload = match arg0 {
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(serde_json::Value::String(order_id)) => serde_json::json!({
            "orderId": order_id,
            "paymentMethod": arg1,
        }),
        Some(v) => v,
        None => serde_json::json!({
            "paymentMethod": arg1,
        }),
    };

    let order_id = payload_arg0_as_string(
        Some(payload.clone()),
        &["orderId", "order_id", "id", "supabaseId", "supabase_id"],
    )
    .ok_or("Missing orderId")?;
    let payment_method = payload
        .get("paymentMethod")
        .or_else(|| payload.get("payment_method"))
        .or_else(|| payload.get("method"))
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            arg1.as_ref()
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
        })
        .ok_or("Missing payment method")?;

    let payment_method = match payment_method.as_str() {
        "cash" => "cash".to_string(),
        "card" => "card".to_string(),
        _ => return Err("Payment method edits only support cash or card".into()),
    };
    let payment_id = payload
        .get("paymentId")
        .or_else(|| payload.get("payment_id"))
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    Ok(PaymentMethodUpdatePayload {
        order_id: order_id.trim().to_string(),
        payment_id,
        payment_method,
    })
}

fn parse_payment_void_payload(
    payload: Option<serde_json::Value>,
) -> Result<PaymentVoidPayload, String> {
    let mut parsed: PaymentVoidPayload =
        serde_json::from_value(payload.ok_or("Missing void payment payload")?)
            .map_err(|e| format!("Invalid void payment payload: {e}"))?;

    parsed.payment_id = parsed.payment_id.trim().to_string();
    parsed.reason = parsed.reason.trim().to_string();
    if parsed.payment_id.is_empty() {
        return Err("Missing paymentId".into());
    }
    if parsed.reason.is_empty() {
        return Err("Missing reason".into());
    }
    Ok(parsed)
}

fn parse_refund_void_payload(
    payload: Option<serde_json::Value>,
) -> Result<RefundVoidPayload, String> {
    let mut parsed: RefundVoidPayload =
        serde_json::from_value(payload.ok_or("Missing void payment payload")?)
            .map_err(|e| format!("Invalid refund void payload: {e}"))?;

    parsed.payment_id = parsed.payment_id.trim().to_string();
    parsed.reason = parsed.reason.trim().to_string();
    if parsed.payment_id.is_empty() {
        return Err("Missing paymentId".into());
    }
    if parsed.reason.is_empty() {
        return Err("Missing reason".into());
    }
    Ok(parsed)
}

fn parse_order_id_payload(arg0: Option<serde_json::Value>) -> Result<String, String> {
    payload_arg0_as_string(
        arg0,
        &["orderId", "order_id", "id", "supabaseId", "supabase_id"],
    )
    .ok_or("Missing orderId".into())
}

fn parse_payment_id_payload(arg0: Option<serde_json::Value>) -> Result<String, String> {
    payload_arg0_as_string(arg0, &["paymentId", "payment_id", "id"])
        .ok_or("Missing paymentId".into())
}

pub(crate) fn payment_payload_has_terminal_approval(payload: &serde_json::Value) -> bool {
    payload
        .get("terminalApproved")
        .or_else(|| payload.get("terminal_approved"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn sanitize_outstanding_collection_trust_fields(
    payload: &mut serde_json::Value,
) -> Result<(), String> {
    let payment = payload.as_object_mut().ok_or("Invalid payment payload")?;
    for field in [
        "terminalApproved",
        "terminal_approved",
        "paymentOrigin",
        "payment_origin",
        "terminalDeviceId",
        "terminal_device_id",
        "deviceId",
        "device_id",
        "transactionRef",
        "transaction_ref",
        "transactionId",
        "transaction_id",
    ] {
        payment.remove(field);
    }
    Ok(())
}

fn should_fiscalize_full_balance_before_record(
    input: &payments::PaymentRecordInput,
    terminal_approved: bool,
    collect_outstanding: bool,
    balance: payments::OrderPaymentBalanceSnapshot,
) -> bool {
    (!terminal_approved || collect_outstanding)
        && matches!(input.method.as_str(), "cash" | "card")
        && (collect_outstanding || balance.net_paid <= 0.01)
        && (input.amount - balance.outstanding_amount).abs() <= 0.01
}

fn fiscal_checkout_not_approved_response(checkout: serde_json::Value) -> serde_json::Value {
    let error = checkout
        .get("error")
        .cloned()
        .unwrap_or_else(|| serde_json::json!("Fiscal checkout was not approved"));
    let requires_reconciliation = checkout
        .get("requiresReconciliation")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    serde_json::json!({
        "success": false,
        "errorCode": "FISCAL_CHECKOUT_NOT_APPROVED",
        "paymentApproved": false,
        "paymentPersisted": false,
        "requiresReconciliation": requires_reconciliation,
        "error": error,
        "fiscalCheckout": checkout,
    })
}

fn post_fiscal_persistence_failure_response(
    _internal_error: &str,
    checkout: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "errorCode": "PAYMENT_PERSISTENCE_RECONCILIATION_REQUIRED",
        "paymentApproved": true,
        "paymentPersisted": false,
        "requiresReconciliation": true,
        "error": "The fiscal payment was approved, but local persistence could not be completed. Reconcile this payment before retrying.",
        "fiscalCheckout": checkout,
    })
}

fn outstanding_collection_fiscal_reference(
    order_id: &str,
    balance: payments::OrderPaymentBalanceSnapshot,
    idempotency_key: &str,
) -> String {
    let mut reference_digest = Sha256::new();
    reference_digest.update(b"outstanding-collection-reference-v1\0");
    reference_digest.update(
        crate::money::Cents::round_half_even(balance.order_total)
            .as_i64()
            .to_le_bytes(),
    );
    reference_digest.update(
        crate::money::Cents::round_half_even(balance.net_paid)
            .as_i64()
            .to_le_bytes(),
    );
    reference_digest.update(
        crate::money::Cents::round_half_even(balance.outstanding_amount)
            .as_i64()
            .to_le_bytes(),
    );
    reference_digest.update(balance.ledger_generation);
    reference_digest.update(idempotency_key.as_bytes());
    let reference_generation: [u8; 32] = reference_digest.finalize().into();
    let reference_token = payments::settlement_generation_token(&reference_generation);
    format!("{order_id}:collect-outstanding:{}", &reference_token[..32])
}

fn validate_outstanding_idempotency_key(payload: &serde_json::Value) -> Result<&str, &'static str> {
    let Some(key) = payload
        .get("idempotencyKey")
        .or_else(|| payload.get("idempotency_key"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
    else {
        return Err("IDEMPOTENCY_KEY_REQUIRED");
    };
    if key.is_empty() {
        return Err("IDEMPOTENCY_KEY_REQUIRED");
    }
    if key.len() > 128
        || !key.is_ascii()
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
    {
        return Err("IDEMPOTENCY_KEY_INVALID");
    }
    Ok(key)
}

fn outstanding_idempotency_error_response(error_code: &str) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "errorCode": error_code,
        "paymentApproved": false,
        "paymentPersisted": false,
        "requiresReconciliation": false,
        "error": "A valid payment attempt identifier is required before collecting the outstanding balance.",
    })
}

fn collect_outstanding_error_response(
    error_code: &str,
    error: &str,
    settlement: &payments::OrderSettlementSnapshot,
) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "errorCode": error_code,
        "paymentApproved": false,
        "paymentPersisted": false,
        "error": error,
        "settlement": {
            "orderTotal": settlement.order_total,
            "netPaid": settlement.net_paid,
            "outstandingAmount": settlement.outstanding_amount,
            "completedPayments": settlement.completed_payments,
            "generation": payments::settlement_generation_token(&settlement.ledger_generation),
        },
    })
}

fn validate_collect_outstanding_generation(
    payload: &serde_json::Value,
    settlement: &payments::OrderSettlementSnapshot,
) -> Result<(), serde_json::Value> {
    let expected = payload
        .get("expectedSettlementGeneration")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let current = payments::settlement_generation_token(&settlement.ledger_generation);
    match expected {
        Some(expected) if expected == current => Ok(()),
        Some(_) => Err(collect_outstanding_error_response(
            "BALANCE_CHANGED",
            "The order balance changed. Refresh the payment details before collecting it.",
            settlement,
        )),
        None => Err(collect_outstanding_error_response(
            "EXPECTED_SETTLEMENT_REQUIRED",
            "An atomic settlement snapshot is required before collecting the outstanding balance.",
            settlement,
        )),
    }
}

fn load_order_settlement_read_transaction(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<payments::OrderSettlementSnapshot, String> {
    conn.execute_batch("BEGIN DEFERRED")
        .map_err(|error| format!("begin payment settlement read: {error}"))?;
    let loaded = payments::load_order_settlement_snapshot(conn, order_id);
    match loaded {
        Ok(snapshot) => {
            conn.execute_batch("COMMIT")
                .map_err(|error| format!("commit payment settlement read: {error}"))?;
            Ok(snapshot)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Persist a reconciliation payment label on one order.
///
/// Founder's rule (30/09/2026): a payment record is never missing, and no
/// order is registered as paid without one. `paid` and `partially_paid` are
/// written only when the order's completed payment rows back the claim
/// (`paid`: the whole total; `partially_paid`: some money; a zero total, a
/// comp, needs none). The check used to be "at least one completed row", so
/// 5.00 in the ledger was enough to mark a 20.00 order `paid` and push that.
/// Money itself is only ever recorded through `payment_record`.
///
/// Wave 6 H15: the reads and the UPDATE run in one IMMEDIATE transaction,
/// so a concurrent void cannot remove the covering rows in between.
/// Wave 6 C8: `payment_method` is never written; it is derived on read via
/// `payments::derive_payment_method`.
fn set_order_payment_status_in_connection(
    conn: &rusqlite::Connection,
    order_id: &str,
    payment_status: &str,
    now: &str,
) -> Result<(), String> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin payment-status transaction: {e}"))?;

    let result = (|| -> Result<(), String> {
        let (current_payment_status, completed_payment_rows): (String, i64) = conn
            .query_row(
                "SELECT COALESCE(payment_status, 'pending'),
                        COALESCE((
                            SELECT COUNT(*)
                            FROM order_payments
                            WHERE order_id = orders.id
                              AND status = 'completed'
                        ), 0)
                 FROM orders
                 WHERE id = ?1",
                rusqlite::params![order_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| format!("load payment reconciliation context: {e}"))?;
        if matches!(payment_status, "paid" | "partially_paid")
            && !payments::ledger_backs_claimed_status(conn, order_id, payment_status)?
        {
            return Err(format!(
                "Cannot mark this order {payment_status}: its completed payments do not cover it; use payment_record instead"
            ));
        }
        if completed_payment_rows == 0
            && current_payment_status != payment_status
            && payment_status == "refunded"
        {
            return Err(
                "Cannot promote payment status without completed payment rows; use payment_record instead"
                    .into(),
            );
        }
        conn.execute(
            "UPDATE orders
             SET payment_status = ?1,
                 sync_status = 'pending',
                 updated_at = ?2
             WHERE id = ?3",
            rusqlite::params![payment_status, now, order_id],
        )
        .map_err(|e| format!("update payment status: {e}"))?;
        Ok(())
    })();

    match result {
        Ok(()) => conn
            .execute_batch("COMMIT")
            .map_err(|e| format!("commit payment-status transaction: {e}")),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[tauri::command]
pub async fn payment_update_payment_status(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    arg2: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_update_payment_status", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_payment_update_status_payload(arg0, arg1, arg2)?;
        let order_id_raw = payload.order_id;
        let payment_status = payload.payment_status;
        let payment_method = payload.payment_method;
        let now = Utc::now().to_rfc3339();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let order_id = resolve_order_id(&conn, &order_id_raw).ok_or("Order not found")?;

        set_order_payment_status_in_connection(&conn, &order_id, &payment_status, &now)?;

        let event_payload = serde_json::json!({
            "orderId": order_id,
            "paymentStatus": payment_status,
            "paymentMethod": payment_method
        });
        // Wave 6 M3: the sync-queue idempotency key is anchored on
        // `(order_id, payment_status)`, so a double submission of the same
        // status change produces the same key.
        let idem = format!("order:status:{}:{}", order_id, payment_status);
        let _ = conn.execute(
            "INSERT OR IGNORE INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key)
         VALUES ('order', ?1, 'update', ?2, ?3)",
            rusqlite::params![order_id, event_payload.to_string(), idem],
        );
        drop(conn);
        let _ = app.emit("order_payment_updated", event_payload.clone());
        Ok(serde_json::json!({ "success": true, "data": event_payload }))
    })
    .await
}

#[tauri::command]
pub async fn payment_update_payment_method(
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    run_blocking_command("payment_update_payment_method", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<crate::auth::AuthState>();
        let result = update_payment_method_command(&db, &auth_state, arg0, arg1)?;
        if let Some(event_payload) = result.get("data").cloned() {
            let _ = app.emit("order_payment_updated", event_payload);
        }
        Ok(result)
    })
    .await
}

fn update_payment_method_command(
    db: &db::DbState,
    auth: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
    arg1: Option<String>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let _lease = crate::repairs::acquire_terminal_binding_lease()?;
    crate::auth::authorize_money_operation(
        crate::auth::MoneyOperation::CorrectPaymentMethod,
        db,
        auth,
    )?;
    let session = crate::auth::get_session_json(auth, db);
    let payload = parse_payment_method_update_payload(arg0, arg1)?;
    Ok(payments::update_payment_method_for_payment_with_actor(
        db,
        &payload.order_id,
        payload.payment_id.as_deref(),
        &payload.payment_method,
        session["databaseStaffId"].as_str(),
    )?)
}

#[tauri::command]
pub async fn payment_record(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, crate::ecr::DeviceManager>,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Checkout,
    );
    let mut payload = arg0.ok_or("Missing payment payload")?;
    let collect_outstanding = payments::payload_collects_outstanding_balance(&payload);
    if collect_outstanding {
        sanitize_outstanding_collection_trust_fields(&mut payload)?;
        if let Err(error_code) = validate_outstanding_idempotency_key(&payload) {
            return Ok(outstanding_idempotency_error_response(error_code));
        }
    }
    // A cashier-confirmed TWINT receipt is money that already moved: it is
    // retained before its unit or anything else may refuse it (fix review
    // 06/10/2026). Its save resolves the order's unit
    // (`unsaved_payments::write_recorded_payment`); its admission was asked
    // before the QR was shown (`payment_get_settlement_snapshot`).
    if let Ok(requested_input) = payments::build_payment_record_input(&payload) {
        if requested_input.method == "twint" {
            let order_id = {
                let conn = db.conn.lock().map_err(|e| e.to_string())?;
                resolve_order_id(&conn, &requested_input.order_id).ok_or("Order not found")?
            };
            let _reservation = reserve_payment_record(&order_id)?;
            return save_manual_twint_existing_receipt(
                &db,
                &order_id,
                &payload,
                &crate::unsaved_payments::MOVED_MONEY_SAVE_DELAYS_MS,
            )
            .await;
        }
    }
    {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        payments::prepare_local_payment_currency(&conn, &mut payload)?;
    }
    let requested_input = payments::build_payment_record_input(&payload)?;
    let terminal_approved = payment_payload_has_terminal_approval(&payload);
    // Refuse a new tender before fiscal hardware can collect it. A card already
    // approved, or an explicitly confirmed TWINT receipt, must still reach the
    // existing durable recovery owner if the ordinary ledger refuses the write.
    if !terminal_approved && requested_input.method != "twint" {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let order_id =
            resolve_order_id(&conn, &requested_input.order_id).ok_or("Order not found")?;
        if payments::ecommerce_holds_payment(&conn, &order_id)? {
            return Err(
                "ECOMMERCE_EXTERNAL_PAYMENT_REQUIRED: payment is handled in the online store"
                    .into(),
            );
        }
    }
    let order_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let order_id =
            resolve_order_id(&conn, &requested_input.order_id).ok_or("Order not found")?;
        if let Some(refusal) = refuse_new_tender_while_unsaved(&conn, &order_id, terminal_approved)?
        {
            return Ok(refusal);
        }
        if !terminal_approved {
            let already_saved: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM order_payments WHERE order_id=?1 AND idempotency_key=?2 AND status='completed')",
                rusqlite::params![order_id, requested_input.idempotency_key], |row| row.get(0),
            ).map_err(|error| error.to_string())?;
            if !already_saved {
                let session = match &requested_input.table_session_id {
                    Some(session) => Some(session.clone()),
                    None => conn
                        .query_row(
                            "SELECT table_session_id FROM orders WHERE id=?1",
                            [&order_id],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .map_err(|error| error.to_string())?,
                };
                if let Some(session) = session {
                    let organization = crate::db::get_setting(&conn, "terminal", "organization_id")
                        .or_else(|| crate::storage::get_credential("organization_id"))
                        .unwrap_or_default();
                    crate::sync_queue::require_table_mutations_resolved(
                        &conn,
                        &organization,
                        &session,
                    )?;
                }
            }
        }
        order_id
    };
    // Keep two renderer invocations for the same order from reaching fiscal
    // hardware concurrently. The reservation is process-local and releases on
    // every return path, including fiscal rejection and persistence errors.
    let _reservation = reserve_payment_record(&order_id)?;
    let (balance, initial_settlement) = if collect_outstanding {
        let settlement = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            load_order_settlement_read_transaction(&conn, &order_id)?
        };
        let balance = payments::OrderPaymentBalanceSnapshot {
            order_total: settlement.order_total,
            net_paid: settlement.net_paid,
            outstanding_amount: settlement.outstanding_amount,
            completed_payment_count: settlement.completed_payments.len() as i64,
            ledger_generation: settlement.ledger_generation,
        };
        (balance, Some(settlement))
    } else {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        (
            payments::load_order_payment_balance_snapshot(&conn, &order_id)?,
            None,
        )
    };
    if collect_outstanding {
        let settlement = initial_settlement
            .as_ref()
            .expect("collect-outstanding settlement was loaded");
        if let Err(response) = validate_collect_outstanding_generation(&payload, settlement) {
            return Ok(response);
        }
        payments::prepare_outstanding_collection_payload(&mut payload, balance)?;
    }
    let input = payments::build_payment_record_input(&payload)?;
    let direct_sale_refusal = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        crate::commands::ecr::direct_sale_admission(
            &conn,
            &order_id,
            if terminal_approved {
                Some(&input)
            } else {
                None
            },
        )
        .err()
    };
    if let Some(error) = direct_sale_refusal {
        // A card the terminal already approved is money that moved: never
        // refused and never lost (founder rule, 30/09/2026). While an earlier
        // direct SALE of the order is unresolved it cannot be booked, so it is
        // held as a charged payment not saved: a durable record that holds
        // the Z, saved again (the same write, no new charge) once the SALE is
        // reconciled, or given back by a manager. Anything else moved nothing
        // and is refused before any fiscal dispatch or write.
        if terminal_approved && input.method == "card" {
            if let Some(entry) = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
                &order_id,
                &payload,
                None,
                &Utc::now().to_rfc3339(),
            ) {
                return Ok(crate::unsaved_payments::save_charged_payment(
                    &db,
                    entry,
                    &crate::unsaved_payments::MOVED_MONEY_SAVE_DELAYS_MS,
                    Some(serde_json::json!({ "directSaleReconciliationRequired": true })),
                    crate::unsaved_payments::write_recorded_payment,
                )
                .await);
            }
        }
        return Ok(serde_json::json!({
            "success": false,
            "errorCode": "DIRECT_SALE_RECONCILIATION_REQUIRED",
            "paymentApproved": false,
            "paymentPersisted": false,
            "requiresReconciliation": true,
            "error": error,
        }));
    }
    let mut receipt_refusal = None;
    let mut committed_fiscal_checkout = None;

    // A normal pay-later order with one full-balance cash/card collection must
    // use the same cashier-first flow as initial checkout. Split payments and
    // a card payment already approved by a directly integrated EFT terminal
    // retain their existing collection paths.
    // A folio payment collects both sales and receivable transfers. Collect the
    // ordinary tender first; its fiscal document is the revenue-only snapshot.
    let full_collection = should_fiscalize_full_balance_before_record(
        &input,
        terminal_approved,
        collect_outstanding,
        balance,
    );
    let folio_settlement = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let folio = crate::hotel_folio::is_local(&conn, &order_id)?;
        if !folio
            && !full_collection
            && !terminal_approved
            && input.method == "card"
            && input.tip_amount > 0.0
            && !crate::device_admission::register_absent()
        {
            receipt_refusal = crate::commands::ecr::split_tip_instruction(&conn, &mgr);
        }
        folio
    };
    if !folio_settlement && full_collection {
        let order = crate::sync::get_order_by_id(&db, &order_id)?;
        let payment_idempotency_key = if collect_outstanding {
            Some(
                validate_outstanding_idempotency_key(&payload)
                    .expect("collect-outstanding idempotency was validated"),
            )
        } else {
            None
        };
        let prior_settlement = if collect_outstanding {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            Some(load_order_settlement_read_transaction(&conn, &order_id)?)
        } else {
            None
        };
        if let Some(snapshot) = prior_settlement.as_ref() {
            let same_generation = (snapshot.order_total - balance.order_total).abs() <= 0.001
                && (snapshot.net_paid - balance.net_paid).abs() <= 0.001
                && (snapshot.outstanding_amount - balance.outstanding_amount).abs() <= 0.001
                && snapshot.completed_payments.len() as i64 == balance.completed_payment_count
                && snapshot.ledger_generation == balance.ledger_generation;
            if !same_generation {
                return Ok(collect_outstanding_error_response(
                    "BALANCE_CHANGED",
                    "The order balance changed before fiscal checkout. Refresh the payment details before collecting it.",
                    snapshot,
                ));
            }
        }
        let fiscal_reference = if collect_outstanding {
            outstanding_collection_fiscal_reference(
                &order_id,
                balance,
                payment_idempotency_key.expect("outstanding collection requires idempotency"),
            )
        } else {
            order_id.clone()
        };
        let checkout = match crate::commands::ecr::fiscal_checkout_for_order_payload(
            &db,
            &mgr,
            &fiscal_reference,
            &order,
            &payload,
            prior_settlement
                .as_ref()
                .map(|snapshot| snapshot.completed_payments.as_slice()),
        )
        .await
        {
            Ok(checkout) => checkout,
            Err(error) => {
                return Ok(serde_json::json!({
                    "success": false,
                    "errorCode": "FISCAL_CHECKOUT_NOT_APPROVED",
                    "paymentApproved": false,
                    "paymentPersisted": false,
                    "error": error,
                }));
            }
        };

        if checkout["skipped"] == true && checkout["approved"] == false {
            receipt_refusal = Some(checkout.clone());
        } else if checkout["success"] != true || checkout["approved"] != true {
            return Ok(fiscal_checkout_not_approved_response(checkout));
        }

        if checkout.get("skipped").and_then(|value| value.as_bool()) != Some(true) {
            committed_fiscal_checkout = Some(checkout.clone());
            let transaction = checkout
                .get("transaction")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            if let Some(payment) = payload.as_object_mut() {
                if let Some(currency) = transaction
                    .get("currency")
                    .and_then(serde_json::Value::as_str)
                {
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
                    if collect_outstanding {
                        payment.insert(
                            "idempotencyKey".to_string(),
                            serde_json::Value::String(transaction_id.to_string()),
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
                if input.method == "card" {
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
            }
        }
    }

    // Card money that already moved (the terminal or the fiscal device
    // approved it) is saved with its durable record and bounded retries, and
    // is never answered with a generic failure that invites a second charge
    // (fix review 30/09/2026, Android 1.0.13 parity). Cash is unchanged.
    let card_money_moved = input.method == "card"
        && (payment_payload_has_terminal_approval(&payload) || committed_fiscal_checkout.is_some());
    if card_money_moved {
        let captured_at = Utc::now().to_rfc3339();
        if let Some(entry) = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
            &order_id,
            &payload,
            collect_outstanding.then_some(&balance),
            &captured_at,
        ) {
            let extra = committed_fiscal_checkout
                .as_ref()
                .map(|checkout| serde_json::json!({ "fiscalCheckout": checkout }));
            return Ok(crate::unsaved_payments::save_charged_payment(
                &db,
                entry,
                &crate::unsaved_payments::MOVED_MONEY_SAVE_DELAYS_MS,
                extra,
                crate::unsaved_payments::write_recorded_payment,
            )
            .await);
        }
    }

    if receipt_refusal
        .as_ref()
        .is_some_and(|r| r["errorKey"] == crate::ecr::fiscal::CARD_TIP)
    {
        payload["registerCardPending"] = serde_json::json!(true);
    }
    let mut result = if collect_outstanding {
        match payments::record_payment_with_expected_balance(&db, &payload, Some(balance)) {
            Ok(result) => Ok(result),
            Err(error) => match committed_fiscal_checkout.as_ref() {
                Some(checkout) => {
                    tracing::error!(
                        target: "payments.outstanding_reconciliation",
                        order_id = %order_id,
                        transaction_id = ?checkout
                            .get("transaction")
                            .and_then(|transaction| transaction.get("transactionId")),
                        error = %error,
                        "Fiscal payment approved but local payment persistence failed"
                    );
                    Ok(post_fiscal_persistence_failure_response(&error, checkout))
                }
                None => Err(error),
            },
        }
    } else {
        payments::record_payment(&db, &payload)
    }?;
    if let Some(refusal) = receipt_refusal {
        result["fiscalCheckout"] = refusal;
    }
    Ok(result)
}

pub(crate) async fn save_manual_twint_existing_receipt(
    db: &db::DbState,
    order_id: &str,
    payload: &serde_json::Value,
    delays: &[u64],
) -> Result<serde_json::Value, String> {
    let entry = match crate::unsaved_payments::UnsavedChargedPayment::for_manual_twint_payment(
        db,
        order_id,
        payload,
        &Utc::now().to_rfc3339(),
    ) {
        Ok(entry) => entry,
        Err(error) => {
            // A different confirmation under a retained original's key: the
            // original stands and keeps its own recovery.
            let retained = crate::unsaved_payments::moved_money_key(payload)
                .map(|key| {
                    let conn = db.conn.lock().map_err(|e| e.to_string())?;
                    crate::unsaved_payments::load(&conn, &key)
                })
                .transpose()?
                .flatten()
                .is_some();
            if retained {
                return Err(error);
            }
            // The customer paid and nothing could be retained: say so
            // plainly, never a bare refusal read as "nothing moved".
            let mut answer =
                crate::unsaved_payments::manual_twint_receipt_unretained_response(&error, payload);
            answer["orderId"] = serde_json::Value::String(order_id.to_string());
            return Ok(answer);
        }
    };
    Ok(crate::unsaved_payments::save_charged_payment(
        db,
        entry,
        delays,
        None,
        crate::unsaved_payments::write_recorded_payment,
    )
    .await)
}

pub(crate) fn validate_manual_twint_outstanding_context(
    conn: &rusqlite::Connection,
    order_id: &str,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let settlement = load_order_settlement_read_transaction(conn, order_id)?;
    validate_collect_outstanding_generation(payload, &settlement).map_err(|answer| {
        // Lasting: a ledger generation never comes back, so the receipt
        // confirmed against it can never be saved (fix review 06/10/2026).
        format!(
            "TWINT_RECEIPT_OUTSTANDING_AMOUNT_CHANGED: {}",
            answer
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("the outstanding context changed")
        )
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveSetAsidePaymentPayload {
    confirmed_due_cents: Option<i64>,
    #[serde(alias = "payment_id")]
    payment_id: String,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default, alias = "resolved_by")]
    resolved_by: Option<String>,
}

/// "Money given back to the customer" for a payment set aside as a possible
/// duplicate (`payments_need_review`). A money decision, so it needs the
/// desktop's manager approval for money actions: an active cashier or
/// manager shift on this terminal and a fresh PIN confirmation
/// (`CashDrawerControl`). Local only: the server never recorded the payment,
/// so nothing is queued. Idempotent. Answers with the remaining unresolved
/// set-aside payments, read fresh after the write.
pub(crate) fn resolve_set_aside_payment_guarded(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let payload: ResolveSetAsidePaymentPayload =
        serde_json::from_value(arg0.ok_or("Missing set-aside payment payload")?)
            .map_err(|error| format!("Invalid set-aside payment payload: {error}"))?;
    let payment_id = payload.payment_id.trim().to_string();
    if payment_id.is_empty() {
        return Err("Missing paymentId".into());
    }
    if let Some(outcome) = payload.outcome.as_deref().map(str::trim) {
        if !matches!(
            outcome,
            "" | "returned_to_customer" | "excess_returned" | "repair_checked"
        ) {
            return Err(format!("Unsupported set-aside payment outcome: {outcome}").into());
        }
    }

    // With nobody on shift at this terminal (the Z needs everyone checked
    // out), a manager approves with their own PIN and is the one named
    // (fix review 30/09/2026).
    let approver = crate::auth::authorize_money_operation(
        crate::auth::MoneyOperation::RecordPaymentReturned,
        db,
        auth_state,
    )?;

    let session = crate::auth::get_session_json(auth_state, db);
    let resolved_by = approver.manager_staff_id.clone().or_else(|| {
        payload
            .resolved_by
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                ["databaseStaffId", "staffId"].iter().find_map(|key| {
                    session
                        .get(*key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToString::to_string)
                })
            })
    });

    let now = Utc::now().to_rfc3339();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let requested = payload
        .outcome
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(crate::payment_review::RETURNED_TO_CUSTOMER_OUTCOME);
    if requested == "repair_checked" {
        let already = crate::repairs::check_money_by_hand(
            &conn,
            &payment_id,
            resolved_by.as_deref().ok_or("AUTH_SESSION_REQUIRED")?,
            &now,
        )?;
        return Ok(
            serde_json::json!({"success":true, "paymentId":payment_id, "outcome":requested,
            "alreadyResolved":already, "resolvedAt":now}),
        );
    }
    let outcome = if requested == "excess_returned" {
        crate::payment_review::resolve_review(
            &conn,
            &payment_id,
            resolved_by.as_deref(),
            &now,
            Some(payload.confirmed_due_cents.ok_or("BALANCE_CHANGED")?),
        )?
    } else {
        crate::payment_review::resolve_set_aside_payment_in_connection(
            &conn,
            &payment_id,
            resolved_by.as_deref(),
            &now,
        )?
    };
    let (order_id, already_resolved) = match &outcome {
        crate::payment_review::ResolveOutcome::Resolved { order_id, .. } => {
            (order_id.clone(), false)
        }
        crate::payment_review::ResolveOutcome::AlreadyResolved { order_id } => {
            (order_id.clone(), true)
        }
    };
    let resolution: String = conn.query_row(
        "SELECT json_extract(metadata, '$.duplicate_review.resolution') FROM order_payments WHERE id=?1",
        [&payment_id], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    let resolution: serde_json::Value =
        serde_json::from_str(&resolution).map_err(|error| error.to_string())?;
    let branch_id = crate::storage::get_credential("branch_id").unwrap_or_default();
    let remaining =
        crate::payment_review::load_unresolved_set_aside_payments(&conn, &branch_id, None)?.len();
    Ok(serde_json::json!({
        "success": true,
        "paymentId": payment_id,
        "orderId": order_id,
        "outcome": resolution["outcome"],
        "alreadyResolved": already_resolved,
        "resolvedAt": resolution["resolved_at"],
        "returnedCents": resolution["returned_cents"],
        "keptCents": resolution["kept_cents"],
        "remainingSetAsidePayments": remaining,
    }))
}

pub(crate) fn register_card_reminders(
    conn: &rusqlite::Connection,
    acknowledged: Option<&str>,
) -> Result<Vec<serde_json::Value>, String> {
    let Some(scope) = crate::gift_financial_opening::OpeningScope::resolve(conn) else {
        return Ok(Vec::new());
    };
    if let Some(id) = acknowledged {
        conn.execute("DELETE FROM local_settings WHERE setting_category='register_card_pending' AND setting_key=?1 AND setting_value=?2",
            rusqlite::params![id, scope.branch_id]).map_err(|e| e.to_string())?;
    }
    let mut stmt = conn
        .prepare(
            "SELECT p.id, p.amount_cents, p.currency, o.order_number
           FROM local_settings s JOIN order_payments p ON p.id=s.setting_key
           JOIN orders o ON o.id=p.order_id
          WHERE s.setting_category='register_card_pending' AND s.setting_value=?1
            AND o.branch_id=?1 AND p.method='card' AND p.status='completed'
          ORDER BY p.created_at, p.id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([scope.branch_id], |row| {
            Ok(serde_json::json!({
                "paymentId": row.get::<_,String>(0)?, "amountCents": row.get::<_,i64>(1)?,
                "currency": row.get::<_,String>(2)?, "orderNumber": row.get::<_,Option<String>>(3)?,
            }))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn payment_register_card_reminders(
    arg0: Option<String>,
) -> Result<Vec<serde_json::Value>, String> {
    run_blocking_command("payment_register_card_reminders", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        register_card_reminders(&conn, arg0.as_deref())
    })
    .await
}

#[tauri::command]
pub async fn payment_resolve_set_aside(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    run_blocking_command("payment_resolve_set_aside", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<crate::auth::AuthState>();
        resolve_set_aside_payment_guarded(&db, &auth_state, arg0)
    })
    .await
}

/// A charged payment of this order is not saved yet (fix review 30/09/2026):
/// no new tender starts, so nothing is charged and nothing is written (cash,
/// a manual card, a room charge, a fiscal-device checkout). A card the
/// terminal already approved is money that moved: it is never refused here,
/// it is saved like any other.
pub(crate) fn refuse_new_tender_while_unsaved(
    conn: &rusqlite::Connection,
    order_id: &str,
    terminal_approved: bool,
) -> Result<Option<serde_json::Value>, String> {
    if terminal_approved {
        return Ok(None);
    }
    let pending = crate::unsaved_payments::list(conn, Some(order_id))?;
    Ok((!pending.is_empty())
        .then(|| crate::unsaved_payments::pending_refusal_response(order_id, &pending)))
}

/// The order and/or record a "charged, not saved" call names.
fn parse_unsaved_payment_target(
    arg0: Option<serde_json::Value>,
) -> (Option<String>, Option<String>) {
    let text = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    };
    match arg0 {
        Some(serde_json::Value::String(order_id)) => (
            Some(order_id.trim().to_string()).filter(|value| !value.is_empty()),
            None,
        ),
        Some(payload) => (
            text(payload.get("orderId").or_else(|| payload.get("order_id"))),
            text(
                payload
                    .get("idempotencyKey")
                    .or_else(|| payload.get("idempotency_key")),
            ),
        ),
        None => (None, None),
    }
}

/// Charged payments this till could not save yet (for one order, or all):
/// the payment surfaces' banner and their check before any new charge.
pub(crate) fn list_unsaved_payments(
    db: &db::DbState,
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    // The Z asks for the TWINT receipts returned outside the POS in its window
    // too: shown for what they are, counted nowhere.
    let twint_returned_since = arg0
        .as_ref()
        .and_then(|payload| payload.get("twintReturnedSince"))
        .map(|since| since.as_str().map(ToString::to_string));
    let (order_id, idempotency_key) = parse_unsaved_payment_target(arg0);
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let order_id = order_id.map(|id| resolve_order_id(&conn, &id).unwrap_or(id));
    let payments = crate::unsaved_payments::list(&conn, order_id.as_deref())?
        .iter()
        .filter(|entry| {
            idempotency_key
                .as_deref()
                .map_or(true, |key| entry.idempotency_key == key)
        })
        .map(crate::unsaved_payments::summary_json)
        .collect::<Vec<_>>();
    let mut answer = serde_json::json!({ "success": true, "payments": payments });
    if let Some(since) = twint_returned_since {
        answer["twintReturnedOutsidePos"] = serde_json::Value::Array(
            crate::unsaved_payments::twint_returned_outside_pos(&conn, since.as_deref())?,
        );
    }
    Ok(answer)
}

#[tauri::command]
pub async fn payment_list_unsaved(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_list_unsaved", move || {
        let db = app.state::<db::DbState>();
        list_unsaved_payments(&db, arg0)
    })
    .await
}

/// "Save payment again": replays the same writes with the same keys (no new
/// charge) for one order, or for the one record named. Held under the same
/// per-order reservation as a collection.
pub(crate) async fn save_unsaved_payments_with_delays(
    db: &db::DbState,
    arg0: Option<serde_json::Value>,
    delays_ms: &[u64],
    invalidator: &dyn crate::print::PrintQueueInvalidator,
) -> Result<serde_json::Value, String> {
    let (order_id, idempotency_key) = parse_unsaved_payment_target(arg0);
    let order_id = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        match (order_id, idempotency_key.as_deref()) {
            (Some(order_id), _) => resolve_order_id(&conn, &order_id).unwrap_or(order_id),
            (None, Some(key)) => crate::unsaved_payments::load(&conn, key)?
                .map(|entry| entry.order_id)
                .ok_or("No charged payment waits to be saved under that key")?,
            (None, None) => return Err("Missing orderId or idempotencyKey".to_string()),
        }
    };
    let _reservation = reserve_payment_record(&order_id)?;
    crate::unsaved_payments::save_unsaved_payments(
        db,
        Some(&order_id),
        idempotency_key.as_deref(),
        delays_ms,
        invalidator,
    )
    .await
}

#[tauri::command]
pub async fn payment_save_unsaved(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Checkout,
    );
    save_unsaved_payments_with_delays(
        &db,
        arg0,
        &crate::unsaved_payments::MOVED_MONEY_SAVE_DELAYS_MS,
        &app,
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveUnsavedPaymentPayload {
    #[serde(alias = "idempotency_key")]
    idempotency_key: String,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default, alias = "resolved_by")]
    resolved_by: Option<String>,
    /// `twint_returned_to_customer` only: the TWINT refund reference or a note.
    #[serde(default)]
    reference: Option<String>,
    /// `twint_returned_to_customer` only: the approving manager's own PIN,
    /// verified natively for this one decision and never stored.
    #[serde(default, alias = "manager_pin")]
    manager_pin: Option<String>,
}

/// Is a cashier or manager checked in on this terminal? Then the desktop's
/// money approval is that session's own PIN, which never proves a manager.
fn cash_drawer_shift_active_here(conn: &rusqlite::Connection) -> Result<bool, String> {
    let Some(terminal) =
        crate::terminal_helpers::resolve_canonical_terminal_identity_in_connection(conn)
    else {
        return Ok(false);
    };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM staff_shifts
         WHERE terminal_id = ?1 AND status = 'active' AND role_type IN ('cashier', 'manager'))",
        rusqlite::params![terminal],
        |row| row.get(0),
    )
    .map_err(|e| format!("read the active shifts of this terminal: {e}"))
}

const TWINT_RETURN_MANAGER_APPROVAL_REQUIRED: &str =
    "TWINT_RETURN_MANAGER_APPROVAL_REQUIRED: a manager confirms it with their own PIN";

/// "Returned via TWINT outside the POS" for a retained cashier-confirmed
/// TWINT receipt that can never be saved (fix review 06/10/2026; the same
/// code on Android). Only a manager's own PIN approves it, and the manager is
/// the one named; a session PIN of a cashier on shift never does. Checked
/// before any PIN: the reference and the receipt's eligibility.
///
/// With nobody on shift here the approval is the refund right
/// (`void_payments`), as on Android. While someone is still checked in, the
/// desktop's only own-PIN manager approval is `void_orders` (the satellite
/// release uses it too): an existing order left unpaid by a receipt that can
/// never be saved holds that cashier's checkout, so waiting for everyone to
/// check out would hold the till for good.
fn resolve_twint_returned_guarded(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    idempotency_key: &str,
    reference: Option<&str>,
    manager_pin: Option<&str>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    use crate::auth::MoneyApproval;
    let reference = crate::unsaved_payments::twint_return_reference(reference)?;
    let on_shift = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::unsaved_payments::twint_return_eligibility(&conn, idempotency_key)?;
        cash_drawer_shift_active_here(&conn)?
    };
    let approval = if on_shift {
        MoneyApproval::VoidOrders
    } else {
        MoneyApproval::VoidPayments
    };
    match manager_pin.map(str::trim).filter(|pin| !pin.is_empty()) {
        Some(pin) => {
            crate::auth::confirm_money_approval(
                pin,
                approval,
                crate::auth::MoneyOperation::RecordTwintReturn,
                db,
                auth_state,
            )?;
        }
        // A session PIN prompt could only prove the cashier on shift.
        None if on_shift => return Err(TWINT_RETURN_MANAGER_APPROVAL_REQUIRED.into()),
        None => {}
    }
    let approver = crate::auth::authorize_twint_return(approval, db, auth_state)?;
    let Some(manager) = approver.manager_staff_id.clone() else {
        return Err(TWINT_RETURN_MANAGER_APPROVAL_REQUIRED.into());
    };
    let now = Utc::now().to_rfc3339();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let outcome = crate::unsaved_payments::resolve_twint_returned_in_connection(
        &conn,
        idempotency_key,
        &reference,
        &manager,
        approver.via,
        &now,
    )?;
    let order_id = match &outcome {
        crate::unsaved_payments::ResolveOutcome::Resolved { order_id, .. } => {
            Some(order_id.clone())
        }
        _ => None,
    };
    let remaining = crate::unsaved_payments::count(&conn)?;
    Ok(serde_json::json!({
        "success": !matches!(outcome, crate::unsaved_payments::ResolveOutcome::NotFound),
        "idempotencyKey": idempotency_key,
        "orderId": order_id,
        "outcome": crate::unsaved_payments::TWINT_RETURNED_TO_CUSTOMER_OUTCOME,
        "result": outcome.as_str(),
        "resolvedAt": now,
        "remainingUnsavedPayments": remaining,
    }))
}

/// "Money given back to the customer" for a charged payment this till could
/// not save (`payments_not_saved`). Authorized like the set-aside decision:
/// the desktop's approval for money actions (a cashier or manager shift on
/// this terminal and a fresh PIN, `CashDrawerControl`). Local only: the audit
/// entry is written before the record goes; the order is left as it is.
/// Idempotent. Answers with the records left, read after the write.
pub(crate) fn resolve_unsaved_payment_guarded(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let payload: ResolveUnsavedPaymentPayload =
        serde_json::from_value(arg0.ok_or("Missing charged payment payload")?)
            .map_err(|error| format!("Invalid charged payment payload: {error}"))?;
    let idempotency_key = payload.idempotency_key.trim().to_string();
    if idempotency_key.is_empty() {
        return Err("Missing idempotencyKey".into());
    }
    if let Some(outcome) = payload.outcome.as_deref().map(str::trim) {
        if outcome == crate::unsaved_payments::TWINT_RETURNED_TO_CUSTOMER_OUTCOME {
            return resolve_twint_returned_guarded(
                db,
                auth_state,
                &idempotency_key,
                payload.reference.as_deref(),
                payload.manager_pin.as_deref(),
            );
        }
        if !outcome.is_empty() && outcome != crate::unsaved_payments::RETURNED_TO_CUSTOMER_OUTCOME {
            return Err(format!("Unsupported charged payment outcome: {outcome}").into());
        }
    }

    // With nobody on shift at this terminal (the Z needs everyone checked
    // out), a manager approves with their own PIN and is the one named
    // (fix review 30/09/2026).
    let approver = crate::auth::authorize_money_operation(
        crate::auth::MoneyOperation::RecordPaymentReturned,
        db,
        auth_state,
    )?;

    let session = crate::auth::get_session_json(auth_state, db);
    let resolved_by = approver.manager_staff_id.clone().or_else(|| {
        payload
            .resolved_by
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                ["databaseStaffId", "staffId"].iter().find_map(|key| {
                    session
                        .get(*key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToString::to_string)
                })
            })
    });

    let now = Utc::now().to_rfc3339();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let outcome = crate::unsaved_payments::resolve_in_connection(
        &conn,
        &idempotency_key,
        resolved_by.as_deref(),
        &now,
    )?;
    let order_id = match &outcome {
        crate::unsaved_payments::ResolveOutcome::Resolved { order_id, .. } => {
            Some(order_id.clone())
        }
        _ => None,
    };
    let remaining = crate::unsaved_payments::count(&conn)?;
    Ok(serde_json::json!({
        "success": !matches!(outcome, crate::unsaved_payments::ResolveOutcome::NotFound),
        "idempotencyKey": idempotency_key,
        "orderId": order_id,
        "outcome": crate::unsaved_payments::RETURNED_TO_CUSTOMER_OUTCOME,
        "result": outcome.as_str(),
        "resolvedAt": now,
        "remainingUnsavedPayments": remaining,
    }))
}

#[tauri::command]
pub async fn payment_resolve_unsaved(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    run_blocking_command("payment_resolve_unsaved", move || {
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<crate::auth::AuthState>();
        resolve_unsaved_payment_guarded(&db, &auth_state, arg0)
    })
    .await
}

#[tauri::command]
pub async fn payment_void(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Checkout,
    );
    run_blocking_command("payment_void", move || {
        let _support_critical = _support_critical;
        let db = app.state::<db::DbState>();
        let auth_state = app.state::<crate::auth::AuthState>();
        void_payment_command(&db, &auth_state, arg0)
    })
    .await
}

fn void_payment_command(
    db: &db::DbState,
    auth: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    crate::auth::authorize_money_operation(crate::auth::MoneyOperation::VoidPayment, db, auth)?;
    let payload = parse_payment_void_payload(arg0)?;
    Ok(payments::void_payment(
        db,
        &payload.payment_id,
        &payload.reason,
        payload.voided_by.as_deref(),
        payload.staff_shift_id.as_deref(),
    )?)
}

#[tauri::command]
pub async fn payment_get_order_payments(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_get_order_payments", move || {
        let db = app.state::<db::DbState>();
        let order_id = parse_order_id_payload(arg0)?;
        payments::get_order_payments(&db, &order_id)
    })
    .await
}

#[tauri::command]
pub async fn payment_get_settlement_snapshot(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_get_settlement_snapshot", move || {
        let db = app.state::<db::DbState>();
        // Asked before a TWINT QR is shown for this order (fix review 06/10/2026).
        let wants_twint_admission = arg0
            .as_ref()
            .and_then(|payload| payload.get("twintAdmission"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let order_id = parse_order_id_payload(arg0)?;
        let mut snapshot = payments::get_order_settlement_snapshot(&db, &order_id)?;
        let actual_order_id = snapshot
            .get("orderId")
            .and_then(serde_json::Value::as_str)
            .ok_or("Settlement snapshot has no order identity")?
            .to_string();
        let actual_order_id = actual_order_id.as_str();
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let sale = crate::commands::ecr::direct_sale_projection(&conn, actual_order_id)?;
        snapshot["unresolvedDirectSale"] = sale;
        // Why a cancel of this order would be refused (founder rule 30/09 and
        // 01/10/2026), so the cashier is told before any reason or PIN; the
        // cancel itself refuses again. Null when it may be cancelled (a
        // platform order's settlement row included, which `netPaid` still
        // counts); absent when the ledger could not be read (the cancel then
        // decides, and the renderer falls back to `netPaid`).
        match crate::commands::orders::cancel_refusal_code(&conn, actual_order_id) {
            Ok(code) => {
                snapshot["cancelRefusal"] = code
                    .map(|code| serde_json::Value::String(code.to_string()))
                    .unwrap_or(serde_json::Value::Null);
            }
            Err(error) => {
                tracing::warn!(
                    order_id = %actual_order_id,
                    error = %error,
                    "Cancel refusal could not be read for the settlement snapshot"
                );
            }
        }
        // Whether a cashier-confirmed TWINT receipt for the whole outstanding
        // balance could be saved now: the QR is shown only when it could, so a
        // refusal comes before the customer pays, never after.
        if wants_twint_admission {
            snapshot["twintAdmission"] =
                crate::unsaved_payments::manual_twint_existing_admission(&conn, actual_order_id);
        }
        Ok(snapshot)
    })
    .await
}

#[tauri::command]
pub async fn payment_get_receipt_preview(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_get_receipt_preview", move || {
        let db = app.state::<db::DbState>();
        let order_id = parse_order_id_payload(arg0)?;
        payments::get_receipt_preview(&db, &order_id)
    })
    .await
}

#[tauri::command]
pub async fn payment_get_paid_items(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_get_paid_items", move || {
        let db = app.state::<db::DbState>();
        let order_id = parse_order_id_payload(arg0)?;
        payments::get_paid_items(&db, &order_id)
    })
    .await
}

#[tauri::command]
pub async fn payment_print_split_receipt(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("payment_print_split_receipt", move || {
        let db = app.state::<db::DbState>();
        let payment_id = parse_payment_id_payload(arg0)?;
        if !crate::print::is_print_action_enabled(&db, "split_receipt") {
            return Ok(serde_json::json!({ "success": true, "skipped": true }));
        }
        // Use split_receipt entity type for the print pipeline
        let enqueue_result =
            crate::print::enqueue_print_job(&db, "split_receipt", &payment_id, None, &app)?;

        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| format!("app data dir: {e}"))?;
        crate::print::spawn_pending_job_processing(
            data_dir,
            format!("split receipt for payment {payment_id}"),
        );

        Ok(enqueue_result)
    })
    .await
}

#[tauri::command]
pub async fn refund_payment(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Checkout,
    );
    let db = db.inner();
    refund_payment_command(db, &auth_state, arg0, |payment_id| async move {
        refresh_refund_payment_if_online(db, &payment_id).await
    })
    .await
}

async fn refund_payment_command<F, Fut>(
    db: &db::DbState,
    auth: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
    refresh: F,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    crate::auth::authorize_money_operation(crate::auth::MoneyOperation::Refund, db, auth)?;
    let payload = arg0.ok_or("Missing refund payload")?;
    let payment_id = parse_payment_id_payload(Some(payload.clone()))?;
    refresh(payment_id).await?;
    Ok(refunds::refund_payment(db, &payload)?)
}

#[tauri::command]
pub async fn refund_void_payment(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    auth_state: tauri::State<'_, crate::auth::AuthState>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Checkout,
    );
    let db = db.inner();
    refund_void_payment_command(db, &auth_state, arg0, |payment_id| async move {
        refresh_refund_payment_if_online(db, &payment_id).await
    })
    .await
}

async fn refund_void_payment_command<F, Fut>(
    db: &db::DbState,
    auth: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
    refresh: F,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    crate::auth::authorize_money_operation(crate::auth::MoneyOperation::VoidPayment, db, auth)?;
    let payload = parse_refund_void_payload(arg0)?;
    refresh(payload.payment_id.clone()).await?;
    Ok(refunds::void_payment_with_adjustment(
        db,
        &payload.payment_id,
        &payload.reason,
        payload.staff_id.as_deref(),
        payload.staff_shift_id.as_deref(),
    )?)
}

#[tauri::command]
pub async fn refund_list_order_adjustments(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("refund_list_order_adjustments", move || {
        let db = app.state::<db::DbState>();
        let order_id = parse_order_id_payload(arg0)?;
        refunds::list_order_adjustments(&db, &order_id)
    })
    .await
}

#[tauri::command]
pub async fn refund_get_payment_balance(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payment_id = parse_payment_id_payload(arg0)?;
    refresh_refund_payment_if_online(&db, &payment_id).await?;
    refunds::get_payment_balance(&db, &payment_id)
}

/// The modal's balance read and the native mutation both refresh admission.
/// Offline uses the durable imported ledger; an online refusal/read error
/// propagates, and never authorizes a return from a stale balance.
async fn refresh_refund_payment_if_online(
    db: &db::DbState,
    payment_id: &str,
) -> Result<(), String> {
    if !crate::sync::check_network_status()
        .await
        .get("isOnline")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(());
    }
    let order_id: String = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT order_id FROM order_payments WHERE id=?1",
            [payment_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?
    };
    crate::sync::refresh_canonical_payments_for_refund(db, &order_id)
        .await
        .map_err(|error| format!("PAYMENT_CANONICAL_REFRESH_REQUIRED: {error}"))
}

#[cfg(test)]
mod dto_tests {
    use super::*;

    fn manual_existing_fixture(action: &str) -> (crate::tests::harness::TestDb, serde_json::Value) {
        let db = crate::tests::harness::TestDb::open();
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
        conn.execute("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency) VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier','now',0,'active','pending','now','now','CHF')",[]).unwrap();
        conn.execute("INSERT INTO orders(id,branch_id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,created_at,updated_at,currency) VALUES ('manual-order','manual-branch','[]',12,1200,'completed','takeaway','pending','pending','now','now','CHF')",[]).unwrap();
        let generation = payments::settlement_generation_token(
            &payments::load_order_settlement_snapshot(&conn, "manual-order")
                .unwrap()
                .ledger_generation,
        );
        drop(conn);
        let payload = serde_json::json!({"orderId":"manual-order","method":"twint","amount":12,"currency":"CHF","idempotencyKey":"manual-existing-key","paymentOrigin":"manual","staffId":"manual-cashier","staffShiftId":"manual-shift","collectedBy":"cashier_drawer","collectOutstandingBalance":true,"expectedSettlementGeneration":generation,"metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":action,"qr_mode":"static_qr_manual"}});
        (db, payload)
    }

    fn fail_manual_write(db: &db::DbState) {
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER fail_manual_write BEFORE INSERT ON order_payments WHEN NEW.method='twint' BEGIN SELECT RAISE(ABORT,'injected ledger failure'); END;").unwrap();
    }

    mod win6_tests {
        use super::*;
        use serde_json::json;

        // Expected red on 06o. The refresh spies stand in for the ordinary
        // online refresh so the command-boundary assertions stay offline.
        #[tokio::test]
        #[serial_test::serial]
        async fn four_payment_commands_refuse_before_refresh_or_any_write() {
            let _isolation = crate::repairs::isolate_lifecycle_for_test();
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (fixture, _) = manual_existing_fixture("skip");
            let db = &fixture.state;
            let auth = crate::auth::AuthState::new();
            crate::auth::tests::win3_staff_session(&auth, chrono::Utc::now());
            let before = {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE orders SET payment_status='paid' WHERE id='manual-order'",
                    [],
                )
                .unwrap();
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,staff_shift_id,created_at,updated_at) VALUES('original','manual-order','cash',12,1200,'CHF','completed','synced','applied','manual','manual-shift','now','now')", []).unwrap();
                conn.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                    .unwrap()
            };
            let refresh_calls = std::cell::Cell::new(0);
            let refresh = |_| {
                refresh_calls.set(refresh_calls.get() + 1);
                std::future::ready(Ok(()))
            };
            let reason = "Incorrect entry";
            let cases = [
                ("refund_payment", "refund", refund_payment_command(db, &auth,
                    Some(json!({"paymentId":"original","amount":1,"refundMethod":"cash","reason":reason})), refresh).await),
                ("refund_void_payment", "void_payment", refund_void_payment_command(db, &auth,
                    Some(json!({"paymentId":"original","reason":reason})), refresh).await),
                ("payment_void", "void_payment", void_payment_command(db, &auth,
                    Some(json!({"paymentId":"original","reason":reason})))),
                ("payment_update_payment_method", "correct_payment_method", update_payment_method_command(db, &auth,
                    Some(json!({"orderId":"manual-order","paymentId":"original","paymentMethod":"card"})), None)),
            ];
            for (command, operation, result) in cases {
                let refusal = serde_json::to_value(result.expect_err(command)).unwrap();
                assert_eq!(refusal["code"], "REAUTH_REQUIRED", "{command}");
                assert_eq!(refusal["operation"], operation, "{command}");
                assert_eq!(refusal["reasonCode"], "approver_required", "{command}");
                // The dialog names the right from `approval` (void_payments ->
                // pos.refunds.process); `permission` is only set on PIN failures.
                assert_eq!(refusal["approval"], "void_payments", "{command}");
            }
            assert_eq!(refresh_calls.get(), 0);
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                conn.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                before
            );
        }
    }

    #[tokio::test]
    async fn twint_existing_partial_receipt_is_durable_without_expanding_to_outstanding_total() {
        let (db, mut payload) = manual_existing_fixture("skip");
        payload["amount"] = serde_json::json!(5);
        payload
            .as_object_mut()
            .unwrap()
            .remove("collectOutstandingBalance");
        payload
            .as_object_mut()
            .unwrap()
            .remove("expectedSettlementGeneration");
        db.state.conn.lock().unwrap().execute_batch("CREATE TRIGGER require_twint_fullsync BEFORE INSERT ON order_payments WHEN NEW.method='twint' AND (SELECT synchronous FROM pragma_synchronous)<>2 BEGIN SELECT RAISE(ABORT,'manual receipt requires FULL synchronous'); END;").unwrap();
        let saved = save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
            .await
            .unwrap();
        assert_eq!(saved["success"], true, "{saved}");
        let db = db.restart();
        let conn = db.state.conn.lock().unwrap();
        let balance = payments::load_order_payment_balance_snapshot(&conn, "manual-order").unwrap();
        assert_eq!(balance.net_paid, 5.0);
        assert_eq!(balance.outstanding_amount, 7.0);
        assert_eq!(conn.query_row("SELECT amount_cents FROM order_payments WHERE idempotency_key='manual-existing-key'",[],|r|r.get::<_,i64>(0)).unwrap(),500);
        assert!(crate::unsaved_payments::list(&conn, Some("manual-order"))
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn twint_existing_receipt_failure_restart_saves_original_exactly_once() {
        for action in ["confirm", "skip", "sticker"] {
            let (db, mut payload) = manual_existing_fixture(action);
            if action == "sticker" {
                payload["metadata"] = serde_json::json!({"provider":"twint","confirmation":"none","qr_mode":"shop_sticker"});
            }
            fail_manual_write(&db.state);
            let first =
                save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
                    .await
                    .unwrap();
            assert_eq!(first["paymentNotSaved"], true);
            assert_eq!(first["manualReceiptConfirmed"], action != "sticker");
            assert_eq!(first["shopStickerSelected"], action == "sticker");
            assert!(first["paymentApproved"].is_null());
            let db = db.restart();
            let original = {
                let conn = db.state.conn.lock().unwrap();
                let held = crate::unsaved_payments::list(&conn, Some("manual-order")).unwrap();
                assert_eq!(held.len(), 1);
                let original = held[0].clone();
                assert_eq!(original.kind, "manual_twint_payment");
                assert_eq!(original.amount_cents, 1200);
                assert_eq!(original.idempotency_key, "manual-existing-key");
                assert_eq!(
                    original.manual_scope.as_deref(),
                    Some("manual-org|manual-branch|manual-terminal")
                );
                assert_eq!(original.request["metadata"], payload["metadata"]);
                assert_eq!(original.request["staffShiftId"], "manual-shift");
                assert_eq!(original.request["staffId"], "manual-cashier");
                assert_eq!(
                    original.request["expectedSettlementGeneration"],
                    payload["expectedSettlementGeneration"]
                );
                assert!(original.expected_balance.is_some());
                assert!(original.transaction_ref.is_none());
                let blockers = crate::payment_integrity::load_payments_not_saved_blockers(
                    &conn,
                    "manual-branch",
                )
                .unwrap();
                assert_eq!(blockers.len(), 1);
                assert_eq!(blockers[0].payment_method, "twint");
                assert_eq!(
                    blockers[0].reason_text.contains("cashier confirmed"),
                    action != "sticker"
                );
                assert_eq!(
                    conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                        .get::<_, i64>(0))
                        .unwrap(),
                    0
                );
                conn.execute_batch("DROP TRIGGER fail_manual_write;")
                    .unwrap();
                original
            };
            let saved = crate::unsaved_payments::save_unsaved_payments(
                &db.state,
                Some("manual-order"),
                Some(&original.idempotency_key),
                &[],
                &crate::print::NoopPrintQueueInvalidator,
            )
            .await
            .unwrap();
            assert_eq!(saved["success"], true, "{saved}");
            assert_eq!(saved["saved"], 1);
            let again =
                save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
                    .await
                    .unwrap();
            assert_eq!(again["success"], true, "{again}");
            let conn = db.state.conn.lock().unwrap();
            assert!(crate::unsaved_payments::list(&conn, Some("manual-order"))
                .unwrap()
                .is_empty());
            assert_eq!(
                conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(
                conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1
            );
            let (amount,key,metadata,reference,staff):(i64,String,String,Option<String>,String)=conn.query_row("SELECT amount_cents,idempotency_key,metadata,transaction_ref,staff_id FROM order_payments",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
            assert_eq!(amount, 1200);
            assert_eq!(key, original.idempotency_key);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&metadata).unwrap(),
                payload["metadata"]
            );
            assert!(reference.is_none());
            assert_eq!(staff, "manual-cashier");
            let snapshot = payments::load_order_settlement_snapshot(&conn, "manual-order").unwrap();
            assert_eq!(
                snapshot.completed_payments[0]["idempotencyKey"],
                original.idempotency_key
            );
        }
    }

    #[tokio::test]
    async fn twint_existing_receipt_refuses_changed_scope_order_action_and_balance_without_replacing_original(
    ) {
        for changed in ["scope", "total", "action", "balance"] {
            let (db, payload) = manual_existing_fixture("skip");
            fail_manual_write(&db.state);
            save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
                .await
                .unwrap();
            let db = db.restart();
            let mut replay = payload.clone();
            {
                let conn = db.state.conn.lock().unwrap();
                conn.execute_batch("DROP TRIGGER fail_manual_write;")
                    .unwrap();
                match changed {
                    "scope" => {
                        db::set_setting(&conn, "terminal", "organization_id", "other-org").unwrap()
                    }
                    "total" => {
                        conn.execute("UPDATE orders SET total_amount=15,total_amount_cents=1500 WHERE id='manual-order'",[]).unwrap();
                    }
                    "balance" => {
                        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,payment_origin,idempotency_key,created_at,updated_at) VALUES ('other-cash','manual-order','cash',2,200,'CHF','completed','manual','other-key','now','now')",[]).unwrap();
                    }
                    _ => {
                        replay["metadata"]["confirmation_action"] = serde_json::json!("confirm");
                    }
                }
            }
            if changed == "action" {
                assert!(save_manual_twint_existing_receipt(
                    &db.state,
                    "manual-order",
                    &replay,
                    &[]
                )
                .await
                .unwrap_err()
                .contains("ORIGINAL_CONFLICT"));
            } else {
                let saved = crate::unsaved_payments::save_unsaved_payments(
                    &db.state,
                    Some("manual-order"),
                    Some("manual-existing-key"),
                    &[],
                    &crate::print::NoopPrintQueueInvalidator,
                )
                .await
                .unwrap();
                assert_eq!(saved["success"], false);
                assert_eq!(saved["saved"], 0);
            }
            let conn = db.state.conn.lock().unwrap();
            let held = crate::unsaved_payments::list(&conn, Some("manual-order")).unwrap();
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].amount_cents, 1200);
            assert_eq!(held[0].request["metadata"]["confirmation_action"], "skip");
            assert_eq!(
                held[0].manual_scope.as_deref(),
                Some("manual-org|manual-branch|manual-terminal")
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM order_payments WHERE method='twint'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
    }

    #[tokio::test]
    async fn twint_existing_receipt_does_not_adopt_a_conflicting_saved_row() {
        let (db, payload) = manual_existing_fixture("skip");
        fail_manual_write(&db.state);
        save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
            .await
            .unwrap();
        {
            let conn = db.state.conn.lock().unwrap();
            conn.execute_batch("DROP TRIGGER fail_manual_write;")
                .unwrap();
            let mut wrong = payload["metadata"].clone();
            wrong["confirmation_action"] = serde_json::json!("confirm");
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,payment_origin,idempotency_key,metadata,created_at,updated_at) VALUES ('conflict','manual-order','twint',12,1200,'CHF','completed','manual','manual-existing-key',?1,'now','now')",[wrong.to_string()]).unwrap();
            assert_eq!(
                crate::unsaved_payments::list(&conn, Some("manual-order"))
                    .unwrap()
                    .len(),
                1
            );
        }
        let db = db.restart();
        let saved = crate::unsaved_payments::save_unsaved_payments(
            &db.state,
            Some("manual-order"),
            Some("manual-existing-key"),
            &[],
            &crate::print::NoopPrintQueueInvalidator,
        )
        .await
        .unwrap();
        assert_eq!(saved["success"], false);
        assert_eq!(saved["saved"], 0);
        assert_eq!(
            crate::unsaved_payments::list(&db.state.conn.lock().unwrap(), Some("manual-order"))
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn twint_existing_receipt_keeps_card_unknown_sale_and_platform_guards() {
        for prior in ["card", "sale", "platform", "gift"] {
            let (db, payload) = manual_existing_fixture("confirm");
            {
                let conn = db.state.conn.lock().unwrap();
                if prior == "card" {
                    let entry=crate::unsaved_payments::UnsavedChargedPayment::for_payment("manual-order",&serde_json::json!({"orderId":"manual-order","method":"card","amount":12,"transactionRef":"charged-card","terminalApproved":true}),None,"now").unwrap();
                    crate::unsaved_payments::record(&conn, &entry).unwrap();
                } else if prior == "sale" {
                    conn.execute("INSERT INTO ecr_devices(id,name,device_type,brand,protocol,connection_type,connection_details) VALUES ('device','Reader','payment_terminal','test','test','network','{}')",[]).unwrap();
                    conn.execute("INSERT INTO ecr_transactions(id,device_id,order_id,transaction_type,amount,currency,status,started_at) VALUES ('prior','device','manual-order','sale',1200,'CHF','timeout','now')",[]).unwrap();
                } else if prior == "gift" {
                    conn.execute("INSERT INTO gift_card_redemption_attempts(idempotency_key,organization_id,branch_id,terminal_id,local_order_id,remote_order_id,amount_cents,currency,card_fingerprint,request_fingerprint,status,created_at,updated_at) VALUES ('gift-original','manual-org','manual-branch','manual-terminal','manual-order','remote',1200,'CHF','fingerprint','request','pending','now','now')",[]).unwrap();
                } else {
                    conn.execute("UPDATE orders SET plugin='efood',ghost_metadata=?1 WHERE id='manual-order'",[r#"{"food_delivery":{"payment_method":"card","prepaid":true,"delivery_provider":"platform_delivery"}}"#]).unwrap();
                }
            }
            let answer =
                save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
                    .await
                    .unwrap();
            assert_eq!(answer["success"], false, "{prior}: {answer}");
            assert!(answer["paymentApproved"].is_null());
            let db = db.restart();
            let conn = db.state.conn.lock().unwrap();
            assert_eq!(
                conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert!(crate::unsaved_payments::list(&conn, Some("manual-order"))
                .unwrap()
                .iter()
                .any(|e| e.kind == "manual_twint_payment"));
            if prior == "card" {
                assert_eq!(
                    crate::unsaved_payments::list(&conn, Some("manual-order"))
                        .unwrap()
                        .len(),
                    2
                );
            }
        }
    }

    #[tokio::test]
    async fn twint_existing_receipt_storage_failure_refuses_without_claiming_a_durable_holder() {
        let (db, payload) = manual_existing_fixture("confirm");
        db.state.conn.lock().unwrap().execute_batch("CREATE TRIGGER fail_manual_holder BEFORE INSERT ON local_settings WHEN NEW.setting_category='unsaved_charged_payment' BEGIN SELECT RAISE(ABORT,'injected journal failure'); END;").unwrap();
        let answer = save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
            .await
            .unwrap();
        assert_eq!(answer["success"], false);
        assert_eq!(answer["manualReceiptRetained"], false);
        assert_eq!(answer["paymentPersisted"], false);
        assert!(answer["message"]
            .as_str()
            .unwrap()
            .contains("could not retain"));
        let db = db.restart();
        let conn = db.state.conn.lock().unwrap();
        assert!(crate::unsaved_payments::list(&conn, None)
            .unwrap()
            .is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    fn twint_admission(db: &db::DbState) -> serde_json::Value {
        let conn = db.conn.lock().unwrap();
        crate::unsaved_payments::manual_twint_existing_admission(&conn, "manual-order")
    }

    /// Fix review 06/10/2026: the TWINT QR for an existing order was shown
    /// before any admission check, so the save's refusals came after the
    /// customer had paid (a split card portion charged and not saved left the
    /// ledger unpaid, TWINT was offered, and the receipt could never be
    /// saved). The admission is asked before the QR and refuses what the save
    /// would refuse, writing nothing.
    #[tokio::test]
    async fn twint_existing_admission_refuses_before_the_qr_what_the_save_would_refuse() {
        let (db, _) = manual_existing_fixture("confirm");
        let open = twint_admission(&db.state);
        assert_eq!(open["admitted"], true, "{open}");
        assert_eq!(open["outstandingCents"], 1200);
        for (prior, code) in [
            ("card", "PAYMENT_NOT_SAVED_PENDING"),
            ("sale", "DIRECT_SALE_RECONCILIATION_REQUIRED"),
            ("gift", "GIFT_CARD_RECOVERY_REQUIRED"),
            ("platform", "PLATFORM_HELD_NOT_COLLECTABLE"),
            ("cancelled", "TWINT_RECEIPT_ORDER_CONTEXT_CHANGED"),
            ("paid", "TWINT_RECEIPT_OUTSTANDING_AMOUNT_CHANGED"),
            ("euro", "TWINT_CURRENCY_UNAVAILABLE"),
            ("scope", "TWINT_RECEIPT_SCOPE_UNAVAILABLE"),
        ] {
            let (db, _) = manual_existing_fixture("confirm");
            {
                let conn = db.state.conn.lock().unwrap();
                match prior {
                    "card" => {
                        let entry = crate::unsaved_payments::UnsavedChargedPayment::for_payment("manual-order", &serde_json::json!({"orderId":"manual-order","method":"card","amount":6,"transactionRef":"split-card","terminalApproved":true,"items":[{"itemIndex":0}]}), None, "now").unwrap();
                        crate::unsaved_payments::record(&conn, &entry).unwrap();
                    }
                    "sale" => {
                        conn.execute("INSERT INTO ecr_devices(id,name,device_type,brand,protocol,connection_type,connection_details) VALUES ('device','Reader','payment_terminal','test','test','network','{}')",[]).unwrap();
                        conn.execute("INSERT INTO ecr_transactions(id,device_id,order_id,transaction_type,amount,currency,status,started_at) VALUES ('prior','device','manual-order','sale',1200,'CHF','timeout','now')",[]).unwrap();
                    }
                    "gift" => {
                        conn.execute("INSERT INTO gift_card_redemption_attempts(idempotency_key,organization_id,branch_id,terminal_id,local_order_id,remote_order_id,amount_cents,currency,card_fingerprint,request_fingerprint,status,created_at,updated_at) VALUES ('gift-original','manual-org','manual-branch','manual-terminal','manual-order','remote',1200,'CHF','fingerprint','request','pending','now','now')",[]).unwrap();
                    }
                    "platform" => {
                        conn.execute("UPDATE orders SET plugin='efood',ghost_metadata=?1 WHERE id='manual-order'",[r#"{"food_delivery":{"payment_method":"card","prepaid":true,"delivery_provider":"platform_delivery"}}"#]).unwrap();
                    }
                    "cancelled" => {
                        conn.execute(
                            "UPDATE orders SET status='cancelled' WHERE id='manual-order'",
                            [],
                        )
                        .unwrap();
                    }
                    "paid" => {
                        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,payment_origin,idempotency_key,created_at,updated_at) VALUES ('paid-cash','manual-order','cash',12,1200,'CHF','completed','manual','paid-cash-key','now','now')",[]).unwrap();
                    }
                    "euro" => db::set_setting(&conn, "restaurant", "currency", "EUR").unwrap(),
                    _ => db::set_setting(&conn, "terminal", "organization_id", "").unwrap(),
                }
            }
            let verdict = twint_admission(&db.state);
            assert_eq!(verdict["admitted"], false, "{prior}: {verdict}");
            assert_eq!(verdict["code"], code, "{prior}: {verdict}");
            let conn = db.state.conn.lock().unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM order_payments WHERE method='twint'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0,
                "{prior}"
            );
            assert!(
                !crate::unsaved_payments::list(&conn, None)
                    .unwrap()
                    .iter()
                    .any(|entry| entry.method == "twint"),
                "{prior}: the admission journals nothing"
            );
        }
    }

    /// The receipt is journaled before its unit is resolved (`payment_record`
    /// asks the TWINT save first), so the save itself refuses an order in
    /// another unit: never a CHF receipt on it, and a lasting refusal a
    /// manager can resolve.
    #[tokio::test]
    async fn twint_existing_receipt_is_retained_but_never_saved_on_an_order_in_another_unit() {
        let (db, payload) = manual_existing_fixture("skip");
        // An order recorded in EUR before the store moved to CHF (the
        // recorded unit is immutable, so the fixture rewrites it directly).
        db.state
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER orders_currency_immutable;
                 UPDATE orders SET currency='EUR' WHERE id='manual-order';",
            )
            .unwrap();
        let answer = save_manual_twint_existing_receipt(&db.state, "manual-order", &payload, &[])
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
        let held = crate::unsaved_payments::list(&conn, Some("manual-order")).unwrap();
        assert_eq!(held.len(), 1);
        assert!(held[0]
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("TWINT_RECEIPT_ORDER_CURRENCY_MISMATCH")));
    }

    /// A retained TWINT receipt that can never be saved, the cashier checked
    /// out, the till's terminal staff logged in: the Z's way out.
    fn twint_receipt_that_can_never_be_saved() -> (
        crate::tests::fake_keyring::Guard,
        crate::tests::harness::TestDb,
        crate::auth::AuthState,
    ) {
        let keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "manual-terminal"),
            ("branch_id", "manual-branch"),
        ]);
        let (db, payload) = manual_existing_fixture("confirm");
        fail_manual_write(&db.state);
        tauri::async_runtime::block_on(save_manual_twint_existing_receipt(
            &db.state,
            "manual-order",
            &payload,
            &[],
        ))
        .unwrap();
        {
            let conn = db.state.conn.lock().unwrap();
            conn.execute_batch("DROP TRIGGER fail_manual_write;")
                .unwrap();
            // The ledger moved after the receipt was captured: lasting.
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,payment_origin,idempotency_key,created_at,updated_at) VALUES ('other-cash','manual-order','cash',2,200,'CHF','completed','manual','other-key','now','now')",[]).unwrap();
        }
        let saved = tauri::async_runtime::block_on(crate::unsaved_payments::save_unsaved_payments(
            &db.state,
            Some("manual-order"),
            Some("manual-existing-key"),
            &[],
            &crate::print::NoopPrintQueueInvalidator,
        ))
        .unwrap();
        assert_eq!(saved["success"], false, "{saved}");
        assert_eq!(saved["unsaved"][0]["canSaveAgain"], false, "{saved}");
        {
            let conn = db.state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "__ignore_keyring", "1").unwrap();
            conn.execute("UPDATE staff_shifts SET status='closed',check_out_time='now' WHERE id='manual-shift'",[]).unwrap();
            db::set_setting(
                &conn,
                "staff",
                "staff_pin_hash",
                &bcrypt::hash("4321", 4).unwrap(),
            )
            .unwrap();
            let directory = serde_json::json!({"version":1,"branch_id":"manual-branch","synced_at":"2026-10-06T07:00:00Z","staff":[
                {"id":"staff-manager","canLoginPos":true,"isActive":true,"hasPin":true,"pinHash":bcrypt::hash("2468",4).unwrap(),"permissions":["pos.refunds.process","pos.orders.cancel"]},
                {"id":"staff-cashier","canLoginPos":true,"isActive":true,"hasPin":true,"pinHash":bcrypt::hash("1357",4).unwrap(),"permissions":["pos.orders.create"]}]});
            db::set_setting(
                &conn,
                "staff_auth_cache",
                "branch_manual-branch",
                &directory.to_string(),
            )
            .unwrap();
        }
        let auth = crate::auth::AuthState::new();
        crate::auth::login(Some(serde_json::json!({"pin":"4321"})), &db.state, &auth)
            .expect("the terminal's staff login");
        (keyring, db, auth)
    }

    fn twint_return(
        db: &db::DbState,
        auth: &crate::auth::AuthState,
        reference: Option<&str>,
    ) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
        let mut payload = serde_json::json!({"idempotencyKey":"manual-existing-key","outcome":"twint_returned_to_customer","resolvedBy":"staff-cashier"});
        if let Some(reference) = reference {
            payload["reference"] = serde_json::json!(reference);
        }
        resolve_unsaved_payment_guarded(db, auth, Some(payload))
    }

    fn message(error: crate::auth::GuardedCommandError) -> String {
        match error {
            crate::auth::GuardedCommandError::Message(message) => message,
            other => panic!("expected a refusal message, got {other:?}"),
        }
    }

    /// Fix review 06/10/2026: a TWINT receipt that can never be saved had no
    /// way out, so the Z stayed blocked until support stepped in. A manager's
    /// own PIN records that the customer got it back through TWINT outside
    /// the POS: audited, never a payment row, never sales or drawer cash.
    #[test]
    fn twint_receipt_returned_outside_pos_needs_a_reference_and_a_managers_own_pin() {
        let (_keyring, db, auth) = twint_receipt_that_can_never_be_saved();
        let manager_approves = || {
            crate::auth::confirm_privileged_action(
                Some(serde_json::json!({"pin":"2468","scope":"cash_drawer_control","approval":"void_payments"})),
                &db.state,
                &auth,
            )
            .expect("the manager approves")
        };
        // The generic return stays refused for TWINT, even approved.
        manager_approves();
        let generic = resolve_unsaved_payment_guarded(
            &db.state,
            &auth,
            Some(
                serde_json::json!({"idempotencyKey":"manual-existing-key","outcome":"returned_to_customer"}),
            ),
        );
        assert!(format!("{:?}", generic.unwrap_err())
            .contains("TWINT_ORIGINAL_PROVIDER_REFUND_REQUIRED"));
        // A reference first, before any PIN is asked.
        for reference in [None, Some(""), Some("  x ")] {
            assert!(
                message(twint_return(&db.state, &auth, reference).unwrap_err())
                    .contains("TWINT_RETURN_REFERENCE_REQUIRED")
            );
        }
        // Nobody on shift: a manager's own PIN with the void-payments right.
        let asked = twint_return(&db.state, &auth, Some("TW-REF-0001")).unwrap_err();
        match &asked {
            crate::auth::GuardedCommandError::Structured(error) => {
                assert_eq!(error.code, "REAUTH_REQUIRED");
                assert_eq!(error.approval, Some("void_payments"));
            }
            other => panic!("expected the manager approval request, got {other:?}"),
        }
        manager_approves();
        let resolved = twint_return(&db.state, &auth, Some("  TW-REF-0001 ")).unwrap();
        assert_eq!(resolved["result"], "resolved", "{resolved}");
        assert_eq!(resolved["outcome"], "twint_returned_to_customer");
        assert_eq!(resolved["remainingUnsavedPayments"], 0);
        let conn = db.state.conn.lock().unwrap();
        let (actor, payload): (Option<String>, String) = conn
            .query_row(
                "SELECT actor_staff_id, payload_json FROM recovery_action_log
                 WHERE action_id = 'twint_receipt_returned_outside_pos' AND issue_code = 'payments_not_saved'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the audit entry");
        assert_eq!(actor.as_deref(), Some("staff-manager"));
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["resolution"]["reference"], "TW-REF-0001");
        assert_eq!(payload["resolution"]["approved_via"], "manager_pin");
        assert!(payload["resolution"]["last_error"]
            .as_str()
            .unwrap()
            .contains("TWINT_RECEIPT_OUTSTANDING_AMOUNT_CHANGED"));
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE method='twint'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0,
            "no TWINT row: nothing counts as sales or tender"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM payment_adjustments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(crate::unsaved_payments::list(&conn, None)
            .unwrap()
            .is_empty());
        let listed = crate::unsaved_payments::twint_returned_outside_pos(&conn, None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["amountCents"], 1200);
        assert_eq!(listed[0]["reference"], "TW-REF-0001");
        assert!(crate::unsaved_payments::twint_returned_outside_pos(
            &conn,
            Some("2999-01-01T00:00:00Z")
        )
        .unwrap()
        .is_empty());
    }

    fn twint_return_with_pin(
        db: &db::DbState,
        auth: &crate::auth::AuthState,
        pin: &str,
    ) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
        resolve_unsaved_payment_guarded(
            db,
            auth,
            Some(
                serde_json::json!({"idempotencyKey":"manual-existing-key","outcome":"twint_returned_to_customer","reference":"TW-REF-0002","managerPin":pin}),
            ),
        )
    }

    fn held_twint_receipts(db: &db::DbState) -> usize {
        crate::unsaved_payments::list(&db.conn.lock().unwrap(), None)
            .unwrap()
            .len()
    }

    /// An existing order left unpaid by a receipt that can never be saved
    /// holds its cashier's checkout, so the decision cannot wait until
    /// everyone checked out: a manager's own PIN takes it while the cashier
    /// is still on shift. Never the session PIN, never another staff's PIN,
    /// never a receipt that can still be saved.
    #[test]
    fn twint_receipt_return_while_someone_is_on_shift_takes_only_a_managers_own_pin() {
        let (_keyring, db, auth) = twint_receipt_that_can_never_be_saved();
        db.state.conn.lock().unwrap().execute("UPDATE staff_shifts SET status='active',check_out_time=NULL WHERE id='manual-shift'",[]).unwrap();
        // No PIN: the session prompt could only prove the cashier on shift.
        assert!(
            message(twint_return(&db.state, &auth, Some("TW-REF-0002")).unwrap_err())
                .contains("TWINT_RETURN_MANAGER_APPROVAL_REQUIRED")
        );
        // A PIN without the manager right decides nothing.
        assert!(twint_return_with_pin(&db.state, &auth, "1357").is_err());
        assert!(twint_return_with_pin(&db.state, &auth, "9999").is_err());
        assert_eq!(held_twint_receipts(&db.state), 1, "nothing was resolved");
        // A receipt that can still be saved is refused before any PIN.
        let lasting = {
            let conn = db.state.conn.lock().unwrap();
            let mut entry = crate::unsaved_payments::load(&conn, "manual-existing-key")
                .unwrap()
                .unwrap();
            let lasting = entry.last_error.replace("database is locked".into());
            crate::unsaved_payments::record(&conn, &entry).unwrap();
            lasting
        };
        assert!(
            message(twint_return_with_pin(&db.state, &auth, "2468").unwrap_err())
                .contains("TWINT_RECEIPT_SAVE_STILL_POSSIBLE")
        );
        assert_eq!(held_twint_receipts(&db.state), 1, "nothing was resolved");
        {
            let conn = db.state.conn.lock().unwrap();
            let mut entry = crate::unsaved_payments::load(&conn, "manual-existing-key")
                .unwrap()
                .unwrap();
            entry.last_error = lasting;
            crate::unsaved_payments::record(&conn, &entry).unwrap();
        }
        // The manager's own PIN, with the cashier still on shift.
        let resolved = twint_return_with_pin(&db.state, &auth, "2468").unwrap();
        assert_eq!(resolved["result"], "resolved", "{resolved}");
        assert_eq!(held_twint_receipts(&db.state), 0);
        let conn = db.state.conn.lock().unwrap();
        let (actor, payload): (Option<String>, String) = conn
            .query_row(
                "SELECT actor_staff_id, payload_json FROM recovery_action_log
                 WHERE action_id = 'twint_receipt_returned_outside_pos'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the audit entry");
        assert_eq!(actor.as_deref(), Some("staff-manager"));
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["resolution"]["approved_via"], "manager_pin");
        assert_eq!(payload["resolution"]["reference"], "TW-REF-0002");
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE method='twint'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    /// With nobody on shift, the manager's own PIN given with the decision
    /// approves it in one step (the Z's dialog asks for it).
    #[test]
    fn twint_receipt_return_takes_the_managers_pin_with_the_decision() {
        let (_keyring, db, auth) = twint_receipt_that_can_never_be_saved();
        assert!(twint_return_with_pin(&db.state, &auth, "1357").is_err());
        assert_eq!(held_twint_receipts(&db.state), 1, "nothing was resolved");
        let resolved = twint_return_with_pin(&db.state, &auth, "2468").unwrap();
        assert_eq!(resolved["result"], "resolved", "{resolved}");
        assert_eq!(held_twint_receipts(&db.state), 0);
    }

    #[test]
    fn parse_payment_update_status_supports_legacy_args() {
        let parsed = parse_payment_update_status_payload(
            Some(serde_json::json!("order-1")),
            Some("paid".to_string()),
            Some("card".to_string()),
        )
        .expect("legacy args should parse");
        assert_eq!(parsed.order_id, "order-1");
        assert_eq!(parsed.payment_status, "paid");
        assert_eq!(parsed.payment_method.as_deref(), Some("card"));
    }

    #[test]
    fn parse_payment_method_update_supports_legacy_args() {
        let parsed = parse_payment_method_update_payload(
            Some(serde_json::json!("order-2")),
            Some("cash".to_string()),
        )
        .expect("legacy method edit args should parse");
        assert_eq!(parsed.order_id, "order-2");
        assert_eq!(parsed.payment_method, "cash");
    }

    #[test]
    fn parse_payment_method_update_supports_explicit_payment_target() {
        let parsed = parse_payment_method_update_payload(
            Some(serde_json::json!({
                "orderId": "order-split-1",
                "paymentId": "payment-split-2",
                "paymentMethod": "card"
            })),
            None,
        )
        .expect("targeted payment method edit payload should parse");
        assert_eq!(parsed.order_id, "order-split-1");
        assert_eq!(parsed.payment_id.as_deref(), Some("payment-split-2"));
        assert_eq!(parsed.payment_method, "card");
    }

    #[test]
    fn parse_payment_update_status_supports_object_payload() {
        let parsed = parse_payment_update_status_payload(
            Some(serde_json::json!({
                "orderId": "order-2",
                "paymentStatus": "pending",
                "paymentMethod": "cash"
            })),
            None,
            None,
        )
        .expect("object payload should parse");
        assert_eq!(parsed.order_id, "order-2");
        assert_eq!(parsed.payment_status, "pending");
        assert_eq!(parsed.payment_method.as_deref(), Some("cash"));
    }

    #[test]
    fn parse_payment_void_payload_requires_reason() {
        let err = parse_payment_void_payload(Some(serde_json::json!({
            "paymentId": "pay-1"
        })))
        .expect_err("missing reason should fail");
        assert!(err.contains("Invalid void payment payload") || err.contains("Missing reason"));
    }

    #[test]
    fn parse_refund_void_payload_supports_aliases() {
        let parsed = parse_refund_void_payload(Some(serde_json::json!({
            "payment_id": "pay-2",
            "reason": "operator correction",
            "staff_id": "staff-1",
            "staff_shift_id": "shift-1"
        })))
        .expect("alias payload should parse");
        assert_eq!(parsed.payment_id, "pay-2");
        assert_eq!(parsed.reason, "operator correction");
        assert_eq!(parsed.staff_id.as_deref(), Some("staff-1"));
        assert_eq!(parsed.staff_shift_id.as_deref(), Some("shift-1"));
    }

    #[test]
    fn parse_order_id_payload_supports_object_and_string() {
        let from_obj = parse_order_id_payload(Some(serde_json::json!({
            "orderId": "order-3"
        })))
        .expect("object order id should parse");
        let from_str = parse_order_id_payload(Some(serde_json::json!("order-4")))
            .expect("string order id should parse");
        assert_eq!(from_obj, "order-3");
        assert_eq!(from_str, "order-4");
    }

    #[test]
    fn full_unpaid_card_balance_requires_cashier_fiscal_checkout() {
        let input = payments::build_payment_record_input(&serde_json::json!({
            "orderId": "order-5",
            "method": "card",
            "amount": 42.50
        }))
        .expect("payment should parse");
        let balance = payments::OrderPaymentBalanceSnapshot {
            order_total: 42.50,
            net_paid: 0.0,
            outstanding_amount: 42.50,
            completed_payment_count: 0,
            ledger_generation: [0; 32],
        };

        assert!(should_fiscalize_full_balance_before_record(
            &input, false, false, balance
        ));
        assert!(!should_fiscalize_full_balance_before_record(
            &input, true, false, balance
        ));
    }

    #[test]
    fn split_or_partially_paid_collection_does_not_issue_full_receipt_early() {
        let split_input = payments::build_payment_record_input(&serde_json::json!({
            "orderId": "order-6",
            "method": "cash",
            "amount": 20.00
        }))
        .expect("payment should parse");
        assert!(!should_fiscalize_full_balance_before_record(
            &split_input,
            false,
            false,
            payments::OrderPaymentBalanceSnapshot {
                order_total: 40.00,
                net_paid: 0.0,
                outstanding_amount: 40.00,
                completed_payment_count: 0,
                ledger_generation: [0; 32],
            }
        ));
        assert!(!should_fiscalize_full_balance_before_record(
            &split_input,
            false,
            false,
            payments::OrderPaymentBalanceSnapshot {
                order_total: 40.00,
                net_paid: 20.00,
                outstanding_amount: 20.00,
                completed_payment_count: 1,
                ledger_generation: [0; 32],
            }
        ));
    }

    #[test]
    fn authoritative_card_collection_is_promoted_to_the_full_fiscal_checkout_path() {
        let balance = payments::OrderPaymentBalanceSnapshot {
            order_total: 42.50,
            net_paid: 0.0,
            outstanding_amount: 42.50,
            completed_payment_count: 0,
            ledger_generation: [0; 32],
        };
        let mut payload = serde_json::json!({
            "orderId": "order-authoritative-card",
            "method": "card",
            "amount": 1.00,
            "collectOutstandingBalance": true,
        });

        payments::prepare_outstanding_collection_payload(&mut payload, balance)
            .expect("prepare authoritative card collection");
        let input = payments::build_payment_record_input(&payload)
            .expect("prepared card payment should parse");

        assert_eq!(input.amount, 42.50);
        assert!(should_fiscalize_full_balance_before_record(
            &input, false, true, balance
        ));
    }

    #[test]
    fn authoritative_collection_discards_renderer_claimed_terminal_approval() {
        let mut payload = serde_json::json!({
            "orderId": "order-untrusted-terminal",
            "method": "card",
            "amount": 42.50,
            "terminalApproved": true,
            "paymentOrigin": "terminal",
            "terminalDeviceId": "renderer-device",
            "transactionRef": "renderer-transaction",
        });

        sanitize_outstanding_collection_trust_fields(&mut payload)
            .expect("sanitize renderer terminal claims");

        assert_eq!(payment_payload_has_terminal_approval(&payload), false);
        assert!(payload.get("paymentOrigin").is_none());
        assert!(payload.get("terminalDeviceId").is_none());
        assert!(payload.get("transactionRef").is_none());
    }

    #[test]
    fn authoritative_partial_card_collection_uses_final_fiscal_checkout() {
        let balance = payments::OrderPaymentBalanceSnapshot {
            order_total: 50.00,
            net_paid: 20.00,
            outstanding_amount: 30.00,
            completed_payment_count: 1,
            ledger_generation: [0; 32],
        };
        let mut payload = serde_json::json!({
            "orderId": "order-authoritative-partial-card",
            "method": "card",
            "amount": 1.00,
            "collectOutstandingBalance": true,
        });

        payments::prepare_outstanding_collection_payload(&mut payload, balance)
            .expect("prepare authoritative remaining balance");
        let input = payments::build_payment_record_input(&payload)
            .expect("prepared remaining card payment should parse");

        assert_eq!(input.amount, 30.00);
        assert!(should_fiscalize_full_balance_before_record(
            &input, false, true, balance
        ));
        assert!(
            should_fiscalize_full_balance_before_record(&input, true, true, balance),
            "renderer terminalApproved must not bypass native recovery fiscalization"
        );
    }

    #[test]
    fn payment_record_reservation_serializes_the_same_order_only() {
        let first = reserve_payment_record("reservation-order-a").expect("reserve first order");
        let duplicate = reserve_payment_record("reservation-order-a")
            .expect_err("same order must be serialized");
        let other = reserve_payment_record("reservation-order-b")
            .expect("a different order can collect concurrently");

        assert_eq!(
            duplicate,
            "A payment collection is already in progress for this order"
        );
        drop(other);
        drop(first);
        reserve_payment_record("reservation-order-a")
            .expect("reservation must release when the command exits");
    }

    #[test]
    fn outstanding_collection_fiscal_reference_is_stable_but_not_the_order_reference() {
        let first = outstanding_collection_fiscal_reference(
            "order-1",
            payments::OrderPaymentBalanceSnapshot {
                order_total: 50.0,
                net_paid: 20.0,
                outstanding_amount: 30.0,
                completed_payment_count: 1,
                ledger_generation: [0; 32],
            },
            "attempt-1",
        );
        let retry = outstanding_collection_fiscal_reference(
            "order-1",
            payments::OrderPaymentBalanceSnapshot {
                order_total: 50.0,
                net_paid: 20.0,
                outstanding_amount: 30.0,
                completed_payment_count: 1,
                ledger_generation: [0; 32],
            },
            "attempt-1",
        );
        let later_generation = outstanding_collection_fiscal_reference(
            "order-1",
            payments::OrderPaymentBalanceSnapshot {
                order_total: 50.0,
                net_paid: 25.0,
                outstanding_amount: 25.0,
                completed_payment_count: 2,
                ledger_generation: [1; 32],
            },
            "attempt-2",
        );

        assert_eq!(first, retry, "same collection retry must deduplicate");
        assert_ne!(first, "order-1");
        assert_ne!(first, later_generation);
        assert!(
            !first.contains("attempt-1"),
            "renderer idempotency keys stay opaque"
        );
        assert!(first.starts_with("order-1:collect-outstanding:"));
        assert_eq!(first.rsplit(':').next().map(str::len), Some(32));
    }

    #[test]
    fn outstanding_collection_fiscal_reference_separates_changed_tender_attempts() {
        let balance = payments::OrderPaymentBalanceSnapshot {
            order_total: 42.0,
            net_paid: 0.0,
            outstanding_amount: 42.0,
            completed_payment_count: 0,
            ledger_generation: [0; 32],
        };

        let card = outstanding_collection_fiscal_reference("order-2", balance, "card-attempt");
        let cash = outstanding_collection_fiscal_reference("order-2", balance, "cash-attempt");

        assert_ne!(card, cash);
    }

    #[test]
    fn outstanding_collection_attempt_key_is_required_bounded_and_opaque() {
        assert_eq!(
            validate_outstanding_idempotency_key(&serde_json::json!({})),
            Err("IDEMPOTENCY_KEY_REQUIRED")
        );
        assert_eq!(
            validate_outstanding_idempotency_key(&serde_json::json!({
                "idempotencyKey": "x".repeat(129)
            })),
            Err("IDEMPOTENCY_KEY_INVALID")
        );
        assert_eq!(
            validate_outstanding_idempotency_key(&serde_json::json!({
                "idempotencyKey": "attempt with spaces"
            })),
            Err("IDEMPOTENCY_KEY_INVALID")
        );
        assert_eq!(
            validate_outstanding_idempotency_key(&serde_json::json!({
                "idempotencyKey": "selection-123:retry_1"
            })),
            Ok("selection-123:retry_1")
        );

        let response = outstanding_idempotency_error_response("IDEMPOTENCY_KEY_INVALID");
        assert_eq!(response["errorCode"], "IDEMPOTENCY_KEY_INVALID");
        assert_eq!(response["paymentApproved"], false);
        assert_eq!(response["paymentPersisted"], false);
        assert!(!response.to_string().contains("attempt with spaces"));
    }

    #[test]
    fn same_attempt_key_reuses_identity_and_fresh_post_decline_key_can_reserve() {
        let balance = payments::OrderPaymentBalanceSnapshot {
            order_total: 42.0,
            net_paid: 0.0,
            outstanding_amount: 42.0,
            completed_payment_count: 0,
            ledger_generation: [0x42; 32],
        };
        let first = outstanding_collection_fiscal_reference("order-retry", balance, "click-1");
        let retry = outstanding_collection_fiscal_reference("order-retry", balance, "click-1");
        let fresh = outstanding_collection_fiscal_reference("order-retry", balance, "click-2");

        assert_eq!(first, retry, "same request retry must reuse its identity");
        assert_ne!(
            first, fresh,
            "a fresh click after definite failure must be able to reserve a new attempt"
        );
    }

    #[test]
    fn fiscal_reconciliation_requirement_is_exposed_at_the_payment_boundary() {
        let response = fiscal_checkout_not_approved_response(serde_json::json!({
            "success": false,
            "approved": false,
            "requiresReconciliation": true,
            "error": "Prior card tender requires reconciliation"
        }));

        assert_eq!(response["success"], false);
        assert_eq!(response["paymentApproved"], false);
        assert_eq!(response["paymentPersisted"], false);
        assert_eq!(response["requiresReconciliation"], true);
        assert_eq!(response["fiscalCheckout"]["requiresReconciliation"], true);
    }

    #[test]
    fn collect_outstanding_requires_the_renderers_atomic_settlement_generation() {
        let settlement = payments::OrderSettlementSnapshot {
            order_total: 42.50,
            net_paid: 10.00,
            outstanding_amount: 32.50,
            completed_payments: vec![serde_json::json!({
                "id": "payment-1",
                "status": "completed",
                "method": "cash",
                "amount": 10.00,
            })],
            ledger_generation: [0xab; 32],
        };
        let expected = payments::settlement_generation_token(&settlement.ledger_generation);

        assert!(validate_collect_outstanding_generation(
            &serde_json::json!({ "expectedSettlementGeneration": expected }),
            &settlement,
        )
        .is_ok());

        let stale = validate_collect_outstanding_generation(
            &serde_json::json!({ "expectedSettlementGeneration": "stale" }),
            &settlement,
        )
        .expect_err("stale renderer generation must fail before fiscal checkout");
        assert_eq!(stale["errorCode"], "BALANCE_CHANGED");
        assert_eq!(stale["paymentApproved"], false);
        assert_eq!(stale["paymentPersisted"], false);
        assert_eq!(stale["settlement"]["generation"], expected);
        assert_eq!(
            stale["settlement"]["completedPayments"][0]["id"],
            "payment-1"
        );

        let missing = validate_collect_outstanding_generation(&serde_json::json!({}), &settlement)
            .expect_err("recovery collection must require an atomic snapshot token");
        assert_eq!(missing["errorCode"], "EXPECTED_SETTLEMENT_REQUIRED");
    }

    #[test]
    fn post_approval_persistence_failure_requires_reconciliation_instead_of_retry() {
        let approval = serde_json::json!({
            "success": true,
            "approved": true,
            "transaction": {
                "transactionId": "fiscal-approved-before-db-failure",
                "deviceId": "cashier-1",
            }
        });

        let response = post_fiscal_persistence_failure_response(
            "Outstanding balance changed during payment collection",
            &approval,
        );

        assert_eq!(response["success"], false);
        assert_eq!(response["paymentApproved"], true);
        assert_eq!(response["paymentPersisted"], false);
        assert_eq!(response["requiresReconciliation"], true);
        assert!(!response
            .to_string()
            .contains("Outstanding balance changed during payment collection"));
        assert_eq!(
            response["fiscalCheckout"]["transaction"]["transactionId"],
            "fiscal-approved-before-db-failure"
        );
    }

    const STATUS_NOW: &str = "2026-09-30T12:00:00Z";

    fn payment_status_test_conn(total_cents: i64, payment_status: &str) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("pragmas");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status,
                payment_status, sync_status, branch_id, created_at, updated_at)
             VALUES ('ord-ps', 'A-0100', '[]', ?1, ?2, 'completed', ?3, 'synced',
                     'branch-ps', '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
            rusqlite::params![total_cents as f64 / 100.0, total_cents, payment_status],
        )
        .unwrap();
        conn
    }

    fn add_payment_row(conn: &rusqlite::Connection, id: &str, cents: i64, status: &str) {
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                sync_status, sync_state, created_at, updated_at)
             VALUES (?1, 'ord-ps', 'cash', ?2, ?3, ?4, 'synced', 'applied',
                     '2026-09-30T10:05:00Z', '2026-09-30T10:05:00Z')",
            rusqlite::params![id, cents as f64 / 100.0, cents, status],
        )
        .unwrap();
    }

    fn stored_payment_status(conn: &rusqlite::Connection) -> String {
        conn.query_row(
            "SELECT payment_status FROM orders WHERE id = 'ord-ps'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Founder's rule, 30/09/2026: no order is registered as paid without the
    /// payment rows that cover it. The reconciliation label used to need only
    /// one completed row, so 5.00 in the ledger marked a 20.00 order paid.
    #[test]
    fn a_reconciliation_label_never_marks_an_order_paid_beyond_its_payment_rows() {
        let conn = payment_status_test_conn(2000, "partially_paid");
        add_payment_row(&conn, "pay-ps-cash", 500, "completed");
        // A payment set aside for review is not money this order holds.
        add_payment_row(&conn, "pay-ps-dup", 1500, "duplicate_review");

        let refused = set_order_payment_status_in_connection(&conn, "ord-ps", "paid", STATUS_NOW)
            .expect_err("5.00 of 20.00 is not paid");
        assert!(refused.contains("do not cover"), "{refused}");
        assert_eq!(stored_payment_status(&conn), "partially_paid");

        set_order_payment_status_in_connection(&conn, "ord-ps", "partially_paid", STATUS_NOW)
            .expect("5.00 does back partially paid");

        add_payment_row(&conn, "pay-ps-card", 1500, "completed");
        set_order_payment_status_in_connection(&conn, "ord-ps", "paid", STATUS_NOW)
            .expect("the rows now cover the order");
        assert_eq!(stored_payment_status(&conn), "paid");
    }

    #[test]
    fn a_paid_label_without_payment_rows_is_never_written_even_when_already_there() {
        // An order that already reads `paid` with no rows (a mirror waiting
        // for its rows): writing `paid` again would queue that claim for the
        // server.
        let conn = payment_status_test_conn(1300, "paid");
        for status in ["paid", "partially_paid"] {
            let refused =
                set_order_payment_status_in_connection(&conn, "ord-ps", status, STATUS_NOW)
                    .expect_err("no rows back the claim");
            assert!(refused.contains("do not cover"), "{status}: {refused}");
        }
        let queued_status_writes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'ord-ps' AND sync_status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queued_status_writes, 0, "nothing was marked for a push");

        // A comp (zero total) has no money to record.
        let comp = payment_status_test_conn(0, "pending");
        set_order_payment_status_in_connection(&comp, "ord-ps", "paid", STATUS_NOW)
            .expect("a zero total is settled without rows");
        assert_eq!(stored_payment_status(&comp), "paid");
    }

    fn set_aside_test_db() -> db::DbState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("pragmas");
        db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status,
                payment_status, sync_status, branch_id, created_at, updated_at)
             VALUES ('ord-sa', 'A-0042', '[]', 13.0, 1300, 'completed', 'paid', 'synced',
                     'branch-sa', '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-sa', 'ord-sa', 'cash', 13.0, 1300, 'completed', 'pending', 'syncing',
                     '2026-09-30T10:05:00Z', '2026-09-30T10:05:00Z')",
            [],
        )
        .unwrap();
        crate::payment_review::set_aside_already_paid_payment(
            &conn,
            "pay-sa",
            Some("srv-card"),
            "2026-09-30T10:06:00Z",
        )
        .unwrap();
        db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn set_aside_status(db: &db::DbState) -> String {
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM order_payments WHERE id = 'pay-sa'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// What the saved staff list lets the cashier on shift do.
    fn seed_roster(db: &db::DbState, staff_id: &str, permissions: &[&str]) {
        let cache = serde_json::json!({
            "version": 1, "branch_id": "branch-sa", "synced_at": "2026-09-30T08:00:00Z",
            "staff": [{
                "id": staff_id, "is_active": true, "can_login_pos": true,
                "permissions": permissions,
            }],
        });
        db::set_setting(
            &db.conn.lock().unwrap(),
            "staff_auth_cache",
            "branch_branch-sa",
            &cache.to_string(),
        )
        .unwrap();
    }

    #[test]
    fn excess_returned_records_only_the_live_balance_once() {
        let _keys = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "term-sa"),
            ("branch_id", "branch-sa"),
            ("country_code", "GR"),
        ]);
        let db = set_aside_test_db();
        let auth = crate::auth::AuthState::new();
        {
            crate::sync_queue::create_tables(&db.conn.lock().unwrap()).unwrap();
            let c = db.conn.lock().unwrap();
            db::set_setting(
                &c,
                "staff",
                "staff_pin_hash",
                &bcrypt::hash("4321", 4).unwrap(),
            )
            .unwrap();
            db::set_setting(&c, "terminal", "terminal_id", "term-sa").unwrap();
            db::set_setting(&c, "general", "country_code", "GR").unwrap();
            c.execute_batch("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,status,created_at,updated_at)
            VALUES('shift-sa','staff-cashier','Cashier','branch-sa','term-sa','cashier',datetime('now'),'active',datetime('now'),datetime('now'));
            UPDATE staff_shifts SET currency='EUR' WHERE id='shift-sa';
            INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,currency,opened_at,created_at,updated_at)
            VALUES('drawer-sa','shift-sa','staff-cashier','branch-sa','term-sa',0,0,'EUR',datetime('now'),datetime('now'),datetime('now'));
            UPDATE orders SET total_amount=6.9,total_amount_cents=690,payment_status='pending',currency='EUR',staff_shift_id='shift-sa',staff_id='staff-cashier';
            UPDATE order_payments SET amount=7.4,amount_cents=740,currency='EUR',idempotency_key='refused',staff_shift_id='shift-sa',staff_id='staff-cashier',
            metadata=json_set(metadata,'$.duplicate_review.reason','exceeds_amount_due','$.duplicate_review.amount_due_cents',700);").unwrap();
        }
        crate::auth::login(Some(serde_json::json!({"pin":"4321"})), &db, &auth).unwrap();
        let resolve = |due| {
            resolve_set_aside_payment_guarded(
                &db,
                &auth,
                Some(serde_json::json!({
                    "paymentId":"pay-sa","outcome":"excess_returned","confirmedDueCents":due,"resolvedBy":"staff-cashier"
                })),
            )
        };
        assert!(resolve(690).is_err());
        seed_roster(&db, "staff-cashier", &["pos.refunds.process"]);
        assert!(resolve(700).is_err());
        assert_eq!(set_aside_status(&db), "duplicate_review");
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER fail_review BEFORE INSERT ON recovery_action_log BEGIN SELECT RAISE(ABORT,'audit unavailable'); END;").unwrap();
        assert!(resolve(690).is_err());
        assert_eq!(set_aside_status(&db), "duplicate_review");
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            conn.execute_batch("DROP TRIGGER fail_review").unwrap();
        }
        assert_eq!(resolve(690).unwrap()["alreadyResolved"], false);
        assert_eq!(resolve(690).unwrap()["alreadyResolved"], true);
        let c = db.conn.lock().unwrap();
        let n:i64 = c.query_row("SELECT count(*) FROM order_payments p JOIN orders o ON o.id=p.order_id
            WHERE p.status='completed' AND p.amount_cents=690 AND p.method='cash' AND p.staff_shift_id='shift-sa' AND p.staff_id='staff-cashier'
            AND p.id!='pay-sa' AND p.idempotency_key!='refused' AND o.payment_status='paid'
            AND EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='payments' AND record_id=p.id)",[],|r|r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            c.query_row(
                "SELECT total_cash_sales_cents FROM cash_drawer_sessions WHERE id='drawer-sa'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            690
        );
        let raw: String = c
            .query_row(
                "SELECT metadata FROM order_payments WHERE id='pay-sa' AND amount_cents=740",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let resolution = &meta["duplicate_review"]["resolution"];
        assert_eq!(resolution["outcome"], "excess_returned");
        assert_eq!(resolution["kept_cents"], 690);
        assert_eq!(resolution["returned_cents"], 50);
        assert_eq!(resolution["resolved_by"], "staff-cashier");
    }

    /// "Money given back to the customer" is a money decision: it needs the
    /// refund right of the cashier or manager on shift here, or a holder's own
    /// PIN, and nothing changes without it.
    #[test]
    fn resolving_a_set_aside_payment_needs_the_money_action_approval() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "term-sa"),
            ("branch_id", "branch-sa"),
        ]);
        let db = set_aside_test_db();
        let auth = crate::auth::AuthState::new();

        let refused = resolve_set_aside_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "paymentId": "pay-sa" })),
        )
        .expect_err("no session, no decision");
        assert!(matches!(
            refused,
            crate::auth::GuardedCommandError::Structured(ref error) if error.code == "AUTH_SESSION_REQUIRED"
        ));
        assert_eq!(set_aside_status(&db), "duplicate_review");

        {
            let conn = db.conn.lock().unwrap();
            let hash = bcrypt::hash("4321", 4).unwrap();
            db::set_setting(&conn, "staff", "staff_pin_hash", &hash).unwrap();
            db::set_setting(&conn, "terminal", "terminal_id", "term-sa").unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id,
                    role_type, check_in_time, status, created_at, updated_at)
                 VALUES ('shift-sa', 'staff-cashier', 'Cashier', 'branch-sa', 'term-sa',
                         'cashier', '2026-09-30T09:00:00Z', 'active',
                         '2026-09-30T09:00:00Z', '2026-09-30T09:00:00Z')",
                [],
            )
            .unwrap();
        }
        crate::auth::login(Some(serde_json::json!({ "pin": "4321" })), &db, &auth)
            .expect("staff login");
        let stale = resolve_set_aside_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "paymentId": "pay-sa" })),
        )
        .expect_err("a session alone is not the approval");
        assert!(matches!(
            stale,
            crate::auth::GuardedCommandError::Structured(ref error) if error.code == "REAUTH_REQUIRED"
        ));
        assert_eq!(set_aside_status(&db), "duplicate_review");

        seed_roster(&db, "staff-cashier", &["pos.refunds.process"]);
        let resolved = resolve_set_aside_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({
                "paymentId": "pay-sa",
                "outcome": "returned_to_customer",
                "resolvedBy": "staff-cashier",
            })),
        )
        .expect("resolved");
        assert_eq!(resolved["success"], true);
        assert_eq!(resolved["alreadyResolved"], false);
        assert_eq!(resolved["remainingSetAsidePayments"], 0);
        assert_eq!(set_aside_status(&db), "voided");
        let resolved_by: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT json_extract(metadata, '$.duplicate_review.resolution.resolved_by')
                 FROM order_payments WHERE id = 'pay-sa'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(resolved_by, "staff-cashier");

        let again = resolve_set_aside_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "paymentId": "pay-sa" })),
        )
        .expect("a second tap changes nothing");
        assert_eq!(again["alreadyResolved"], true);
        let stale_difference = resolve_set_aside_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({"paymentId":"pay-sa", "outcome":"excess_returned", "confirmedDueCents":690})),
        ).unwrap();
        assert_eq!(stale_difference["outcome"], resolved["outcome"]);
        assert_eq!(stale_difference["resolvedAt"], resolved["resolvedAt"]);

        let unsupported = resolve_set_aside_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "paymentId": "pay-sa", "outcome": "kept" })),
        )
        .expect_err("only one outcome exists");
        assert!(unsupported.to_string().contains("Unsupported"));
    }

    /// "Money given back to the customer" for a card charged but not saved is
    /// a money decision like the set-aside one: nothing changes without the
    /// desktop's approval for money actions, the audit comes first, a second
    /// tap changes nothing, and the Z is released.
    #[test]
    fn resolving_a_charged_payment_not_saved_needs_the_money_action_approval() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "term-sa"),
            ("branch_id", "branch-sa"),
        ]);
        let db = set_aside_test_db();
        let key = "terminal-card:txn-not-saved";
        {
            let conn = db.conn.lock().unwrap();
            let entry = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
                "ord-sa",
                &serde_json::json!({
                    "orderId": "ord-sa",
                    "method": "card",
                    "amount": 13.0,
                    "transactionRef": "txn-not-saved",
                    "terminalApproved": true,
                }),
                None,
                "2026-09-30T10:07:00Z",
            )
            .unwrap();
            crate::unsaved_payments::record(&conn, &entry).unwrap();
        }
        let remaining =
            |db: &db::DbState| crate::unsaved_payments::count(&db.conn.lock().unwrap()).unwrap();
        let auth = crate::auth::AuthState::new();

        let refused = resolve_unsaved_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "idempotencyKey": key })),
        )
        .expect_err("no session, no decision");
        assert!(matches!(
            refused,
            crate::auth::GuardedCommandError::Structured(ref error) if error.code == "AUTH_SESSION_REQUIRED"
        ));
        assert_eq!(remaining(&db), 1);

        {
            let conn = db.conn.lock().unwrap();
            let hash = bcrypt::hash("4321", 4).unwrap();
            db::set_setting(&conn, "staff", "staff_pin_hash", &hash).unwrap();
            db::set_setting(&conn, "terminal", "terminal_id", "term-sa").unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id,
                    role_type, check_in_time, status, created_at, updated_at)
                 VALUES ('shift-sa', '11111111-1111-4111-8111-111111111111', 'Cashier', 'branch-sa', 'term-sa',
                         'cashier', '2026-09-30T09:00:00Z', 'active',
                         '2026-09-30T09:00:00Z', '2026-09-30T09:00:00Z')",
                [],
            )
            .unwrap();
        }
        crate::auth::login(Some(serde_json::json!({ "pin": "4321" })), &db, &auth)
            .expect("staff login");
        let stale = resolve_unsaved_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "idempotencyKey": key })),
        )
        .expect_err("a session alone is not the approval");
        assert!(matches!(
            stale,
            crate::auth::GuardedCommandError::Structured(ref error) if error.code == "REAUTH_REQUIRED"
        ));
        assert_eq!(remaining(&db), 1);

        seed_roster(
            &db,
            "11111111-1111-4111-8111-111111111111",
            &["pos.refunds.process"],
        );
        let resolved = resolve_unsaved_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({
                "idempotencyKey": key,
                "outcome": "returned_to_customer",
            })),
        )
        .expect("resolved");
        assert_eq!(resolved["result"], "resolved");
        assert_eq!(resolved["orderId"], "ord-sa");
        assert_eq!(resolved["remainingUnsavedPayments"], 0, "the Z is released");
        let resolved_by: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT actor_staff_id FROM recovery_action_log
                 WHERE action_id = 'payment_not_saved_resolved'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(resolved_by, "11111111-1111-4111-8111-111111111111");

        let again = resolve_unsaved_payment_guarded(
            &db,
            &auth,
            Some(serde_json::json!({ "idempotencyKey": key })),
        )
        .expect("a second tap changes nothing");
        assert_eq!(again["result"], "already_resolved");
    }
}
