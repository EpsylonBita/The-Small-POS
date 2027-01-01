//! Void and refund management for The Small POS.
//!
//! Implements offline-first payment adjustments (voids and partial refunds).
//! Adjustments are stored in `payment_adjustments` and enqueued for sync to
//! the admin dashboard via `/api/pos/payments/adjustments/sync`.
//!
//! **Rules:**
//! - Cannot refund more than the remaining balance (paid − prior refunds)
//! - Void only if payment status is still `completed`
//! - Works fully offline; syncs when connectivity returns

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};
use tracing::{info, warn};
use uuid::Uuid;

use crate::db::DbState;
use crate::money::Cents;
use crate::payments;
use crate::storage;
use crate::support::app_commands::SupportPaymentApproval;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefundMethod {
    Cash,
    Card,
    /// Any other tender (shared rule R5, round 3 review 01/10/2026): the
    /// refund of an `other` payment names it, never a guessed cash.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CashHandler {
    CashierDrawer,
    DriverShift,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdjustmentContext {
    Manual,
    EditSettlement,
}

impl RefundMethod {
    fn as_str(self) -> &'static str {
        match self {
            RefundMethod::Cash => "cash",
            RefundMethod::Card => "card",
            RefundMethod::Other => "other",
        }
    }

    /// The tender the server's adjustment endpoint is told: cash or card
    /// only, as Android sends (`SyncService` filters the same way). An
    /// `other` refund is stored here and sent without one; the server reads
    /// the payment's own tender.
    fn wire_value(self) -> Option<&'static str> {
        match self {
            RefundMethod::Cash | RefundMethod::Card => Some(self.as_str()),
            RefundMethod::Other => None,
        }
    }
}

impl CashHandler {
    fn as_str(self) -> &'static str {
        match self {
            CashHandler::CashierDrawer => "cashier_drawer",
            CashHandler::DriverShift => "driver_shift",
        }
    }
}

impl AdjustmentContext {
    fn as_str(self) -> &'static str {
        match self {
            AdjustmentContext::Manual => "manual",
            AdjustmentContext::EditSettlement => "edit_settlement",
        }
    }
}

fn normalize_refund_method(value: Option<&str>) -> Option<RefundMethod> {
    match value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("cash") => Some(RefundMethod::Cash),
        Some("card") => Some(RefundMethod::Card),
        Some("other") => Some(RefundMethod::Other),
        _ => None,
    }
}

/// The tender a refund names when the caller names none (shared rule R5,
/// round 3 review 01/10/2026; Android `resolveRefundCashHandlingAsync`,
/// `paymentTenderBucket`): the payment's own, cash, card, or `other` for any
/// other tender. A refund always names its tender and is never guessed as
/// cash. Symptom before: an `other` payment's refund stored no tender here
/// while Android stored `other`, so the two apps wrote different records for
/// the same refund. (A gift card row never gets here: refused before.)
fn default_refund_method_for_tender(payment_method: &str) -> RefundMethod {
    match payment_method.trim().to_ascii_lowercase().as_str() {
        "cash" => RefundMethod::Cash,
        "card" | "credit_card" | "debit_card" => RefundMethod::Card,
        _ => RefundMethod::Other,
    }
}

/// Only an open earning can spend cash the courier still carries for this order.
pub(crate) fn driver_cash_available_cents(
    conn: &Connection,
    order_id: &str,
) -> Result<i64, String> {
    let active: bool = conn
        .query_row(
            "SELECT EXISTS(
             SELECT 1 FROM driver_earnings de
             JOIN staff_shifts ss ON ss.id = de.staff_shift_id
              WHERE de.order_id = ?1
                AND ss.role_type = 'driver' AND ss.status = 'active' AND ss.check_out_time IS NULL
                AND COALESCE(de.settled, 0) = 0
                AND COALESCE(de.is_transferred, 0) = 0
         )",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    if !active {
        return Ok(0);
    }
    Ok(
        crate::order_ownership::courier_order_tender_cents(conn, order_id)?
            .cash_cents
            .max(0),
    )
}

pub(crate) fn courier_still_holds_order_cash(
    conn: &Connection,
    order_id: &str,
    amount_cents: i64,
) -> Result<bool, String> {
    Ok(amount_cents > 0 && driver_cash_available_cents(conn, order_id)? >= amount_cents)
}

fn cash_handler_by_rule(
    conn: &Connection,
    order_id: &str,
    amount_cents: i64,
) -> Result<CashHandler, String> {
    Ok(
        if courier_still_holds_order_cash(conn, order_id, amount_cents)? {
            CashHandler::DriverShift
        } else {
            CashHandler::CashierDrawer
        },
    )
}

/// SQL predicate over a refund adjustment aliased `pa` of a payment aliased
/// `op` (`op` may be NULL through a LEFT JOIN): the refund paid out cash.
/// Its own `refund_method`, else the payment's own tender (shared rule R5: a
/// refund that names no tender is never read as cash for an `other` or gift
/// tender); with neither (a pre-v37 refund whose payment row is gone), the
/// legacy cash reading.
pub(crate) fn refund_counts_as_cash_sql(pa: &str, op: &str) -> String {
    format!(
        "((COALESCE({pa}.imported_remote, 0) = 0 OR
           ({pa}.staff_shift_id IS NOT NULL AND {pa}.cash_handler='cashier_drawer')) AND LOWER(COALESCE(NULLIF(TRIM({pa}.refund_method), ''), NULLIF(TRIM({op}.method), ''), 'cash')) = 'cash')"
    )
}

/// SQL predicate over a cash refund aliased `pa` on the order aliased `o`:
/// the DRAWER paid it (shared rule R2): `cash_handler = 'cashier_drawer'`
/// on any order type, or a legacy refund that names no handler on an order
/// no courier earning carries. A `driver_shift` refund, or a handler-less one
/// on a courier's order, is the courier's
/// ([`crate::order_ownership::courier_order_tender_cents`]): once, never
/// both.
pub(crate) fn refund_paid_by_drawer_sql(pa: &str, o: &str) -> String {
    format!(
        "(LOWER(TRIM(COALESCE({pa}.cash_handler, ''))) = 'cashier_drawer' \
          OR (TRIM(COALESCE({pa}.cash_handler, '')) = '' \
              AND NOT EXISTS (SELECT 1 FROM driver_earnings de_refund \
                               WHERE de_refund.order_id = {o}.id)))"
    )
}

fn normalize_cash_handler(value: Option<&str>) -> Option<CashHandler> {
    match value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("cashier_drawer") => Some(CashHandler::CashierDrawer),
        Some("driver_shift") => Some(CashHandler::DriverShift),
        _ => None,
    }
}

fn normalize_adjustment_context(value: Option<&str>) -> AdjustmentContext {
    match value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("edit_settlement") => AdjustmentContext::EditSettlement,
        _ => AdjustmentContext::Manual,
    }
}

fn normalize_non_empty_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
}

fn normalize_uuid_text(value: Option<&str>) -> Option<String> {
    normalize_non_empty_text(value).and_then(|candidate| {
        if Uuid::parse_str(&candidate).is_ok() {
            Some(candidate)
        } else {
            None
        }
    })
}

fn resolve_staff_id_from_shift(conn: &Connection, staff_shift_id: Option<&str>) -> Option<String> {
    let normalized_shift_id = normalize_uuid_text(staff_shift_id)?;
    conn.query_row(
        "SELECT staff_id
         FROM staff_shifts
         WHERE id = ?1
         LIMIT 1",
        params![normalized_shift_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
    .and_then(|candidate| normalize_uuid_text(Some(candidate.as_str())))
}

fn resolve_adjustment_staff_context(
    conn: &Connection,
    requested_staff_id: Option<&str>,
    requested_staff_shift_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let staff_shift_id = normalize_uuid_text(requested_staff_shift_id);
    let staff_id = normalize_uuid_text(requested_staff_id)
        .or_else(|| resolve_staff_id_from_shift(conn, staff_shift_id.as_deref()));
    (staff_id, staff_shift_id)
}

fn load_adjustment_remote_order_id(conn: &Connection, local_order_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT supabase_id FROM orders WHERE id = ?1",
        params![local_order_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
    .and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Names the server payment a refund or void reverses in its own queue
/// record (review 06/10/2026). Should the parent payment row ever leave this
/// till before the adjustment is sent, the sync still sends it from this
/// record (`sync_queue::prepare_orphan_adjustment_request`) instead of
/// parking it as ADJUSTMENT_PARENT_PAYMENT_MISSING. Not yet synced: nothing.
fn stamp_canonical_payment_id(payload: &mut Value, remote_payment_id: Option<&str>) {
    let Some(id) = remote_payment_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "canonicalPaymentId".to_string(),
            Value::String(id.to_string()),
        );
    }
}

fn build_adjustment_queue_payload(
    adjustment_id: &str,
    payment_id: &str,
    local_order_id: &str,
    remote_order_id: Option<&str>,
    adjustment_type: &str,
    amount: f64,
    reason: &str,
    staff_id: Option<&str>,
    staff_shift_id: Option<&str>,
    terminal_id: &str,
    branch_id: &str,
    refund_method: Option<&str>,
    cash_handler: Option<&str>,
    adjustment_context: Option<&str>,
    idempotency_key: Option<&str>,
) -> String {
    let mut payload = Map::new();
    payload.insert(
        "adjustmentId".to_string(),
        Value::String(adjustment_id.to_string()),
    );
    payload.insert(
        "paymentId".to_string(),
        Value::String(payment_id.to_string()),
    );
    payload.insert(
        "orderId".to_string(),
        Value::String(remote_order_id.unwrap_or(local_order_id).trim().to_string()),
    );
    payload.insert(
        "clientOrderId".to_string(),
        Value::String(local_order_id.to_string()),
    );
    payload.insert(
        "adjustmentType".to_string(),
        Value::String(adjustment_type.to_string()),
    );
    // W4d-i: emit BOTH float `amount` (legacy, what admin-dashboard's Zod
    // schema currently requires) AND integer `amount_cents` (forward-compat
    // for the wire-format cutover). Admin-dashboard switches its preference
    // to `amount_cents` in a follow-up; this commit is purely additive on
    // pos-tauri's emit side.
    payload.insert("amount".to_string(), Value::from(amount));
    payload.insert(
        "amount_cents".to_string(),
        Value::from(Cents::round_half_even(amount).as_i64()),
    );
    payload.insert("reason".to_string(), Value::String(reason.to_string()));
    payload.insert(
        "terminalId".to_string(),
        Value::String(terminal_id.to_string()),
    );
    payload.insert("branchId".to_string(), Value::String(branch_id.to_string()));

    if let Some(staff_id) = staff_id {
        payload.insert("staffId".to_string(), Value::String(staff_id.to_string()));
    }
    if let Some(staff_shift_id) = staff_shift_id {
        payload.insert(
            "staffShiftId".to_string(),
            Value::String(staff_shift_id.to_string()),
        );
    }
    if let Some(refund_method) = refund_method {
        payload.insert(
            "refundMethod".to_string(),
            Value::String(refund_method.to_string()),
        );
    }
    if let Some(cash_handler) = cash_handler {
        payload.insert(
            "cashHandler".to_string(),
            Value::String(cash_handler.to_string()),
        );
    }
    if let Some(adjustment_context) = adjustment_context {
        payload.insert(
            "adjustmentContext".to_string(),
            Value::String(adjustment_context.to_string()),
        );
    }
    if let Some(idempotency_key) = idempotency_key {
        payload.insert(
            "idempotencyKey".to_string(),
            Value::String(idempotency_key.to_string()),
        );
        payload.insert(
            "idempotency_key".to_string(),
            Value::String(idempotency_key.to_string()),
        );
    }

    Value::Object(payload).to_string()
}

// Wave 5 Session 7 PR 2: `build_adjustment_sync_payload_for_adjustment`
// deleted together with `upsert_payment_adjustment_sync_queue_row` and
// the reconcile bridge. The two underlying helpers
// (`load_adjustment_remote_order_id` at :150, `build_adjustment_queue_payload`
// at :170) stay — they have other live callers at :463, :569, :737, :883
// inside the refund-path entry points.

/// Who records a refund, and how to attribute it.
#[derive(Clone, Copy)]
enum RefundCaller<'a> {
    Ordinary,
    ManualCancellation,
    SupportedCancellation(&'a crate::gift_financial_opening::OpeningScope),
    Support(&'a SupportPaymentApproval<'a>),
    AppliedSupportEdit {
        adjustment_id: &'a str,
        at: &'a str,
        drawer: Option<&'a str>,
    },
}

pub(crate) enum RefundRequest<'a> {
    Staff(&'a Value),
    Support(&'a Value, &'a SupportPaymentApproval<'a>),
}

impl<'a> From<&'a Value> for RefundRequest<'a> {
    fn from(payload: &'a Value) -> Self {
        Self::Staff(payload)
    }
}

pub(crate) fn refund_payment_in_connection<'a>(
    conn: &Connection,
    request: impl Into<RefundRequest<'a>>,
) -> Result<Value, String> {
    match request.into() {
        RefundRequest::Staff(payload) => {
            refund_payment_with_cash_handler(conn, payload, RefundCaller::Ordinary)
        }
        RefundRequest::Support(payload, approval) => {
            refund_payment_with_cash_handler(conn, payload, RefundCaller::Support(approval))
        }
    }
}

/// Only the atomic manual-cancellation service may use the explicitly selected
/// cashier drawer. Ordinary refunds retain the existing courier-custody rule.
///
/// Two rules differ from an ordinary refund (review 06/10/2026):
/// - A Bank (`card`) return linked to a staff cash handback names
///   `cashHandler: "cashier_drawer"`: the cashier received the staff cash and
///   the server's atomic handback (`record_staff_order_cash_return`) refuses
///   any other handler. It records who is accountable only; a non-cash return
///   never debits the drawer.
/// - The actor is the approving staff member exactly, or nobody (the
///   terminal's own admin session). It is never replaced by the shift owner:
///   the server checks the named actor's cancellation right.
pub(crate) fn refund_manual_cancellation_in_connection(
    conn: &Connection,
    payload: &Value,
) -> Result<Value, String> {
    refund_payment_with_cash_handler(conn, payload, RefundCaller::ManualCancellation)
}

pub(crate) fn refund_supported_cancellation_in_connection(
    conn: &Connection,
    payload: &Value,
    scope: &crate::gift_financial_opening::OpeningScope,
) -> Result<Value, String> {
    refund_payment_with_cash_handler(conn, payload, RefundCaller::SupportedCancellation(scope))
}

pub(crate) fn record_drawer_refund(
    conn: &Connection,
    shift: &str,
    drawer: Option<&str>,
    amount: f64,
    cents: i64,
    at: &str,
) -> Result<(), String> {
    let changed = conn
        .execute(
            "UPDATE cash_drawer_sessions SET
            total_refunds=COALESCE(total_refunds,0)+?1,
            total_refunds_cents=COALESCE(total_refunds_cents,0)+?2,
            updated_at=?3 WHERE staff_shift_id=?4 AND (?5 IS NULL OR id=?5)",
            params![amount, cents, at, shift, drawer],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    if changed != 1 {
        return Err("REFUND_CASH_DRAWER_REQUIRED".into());
    }
    Ok(())
}

pub(crate) fn mirror_support_edit_refund(
    conn: &Connection,
    payload: &Value,
    adjustment_id: &str,
    at: &str,
    drawer: Option<&str>,
) -> Result<Value, String> {
    refund_payment_with_cash_handler(
        conn,
        payload,
        RefundCaller::AppliedSupportEdit {
            adjustment_id,
            at,
            drawer,
        },
    )
}

fn refund_payment_with_cash_handler(
    conn: &Connection,
    payload: &Value,
    caller: RefundCaller<'_>,
) -> Result<Value, String> {
    let payment_id = str_field(payload, "paymentId")
        .or_else(|| str_field(payload, "payment_id"))
        .ok_or("REFUND_INVALID_REQUEST")?;
    let amount = num_field(payload, "amount").ok_or("REFUND_INVALID_REQUEST")?;
    if amount <= 0.0 {
        return Err("REFUND_INVALID_REQUEST".into());
    }
    let reason = str_field(payload, "reason").ok_or("REFUND_INVALID_REQUEST")?;
    let requested_idempotency_key = str_field(payload, "idempotencyKey")
        .or_else(|| str_field(payload, "idempotency_key"))
        .or_else(|| str_field(payload, "clientRequestId"))
        .or_else(|| str_field(payload, "client_request_id"));
    let client_idempotency_key = normalize_non_empty_text(requested_idempotency_key.as_deref());
    let requested_staff_id =
        str_field(payload, "staffId").or_else(|| str_field(payload, "staff_id"));
    let requested_staff_shift_id =
        str_field(payload, "staffShiftId").or_else(|| str_field(payload, "staff_shift_id"));
    let requested_refund_method = normalize_refund_method(
        str_field(payload, "refundMethod")
            .or_else(|| str_field(payload, "refund_method"))
            .as_deref(),
    );
    let requested_cash_handler = normalize_cash_handler(
        str_field(payload, "cashHandler")
            .or_else(|| str_field(payload, "cash_handler"))
            .as_deref(),
    );
    let adjustment_context = normalize_adjustment_context(
        str_field(payload, "adjustmentContext")
            .or_else(|| str_field(payload, "adjustment_context"))
            .as_deref(),
    );

    let (
        order_id,
        original_amount,
        pay_status,
        payment_method,
        payment_shift_id,
        remote_payment_id,
    ): (String, f64, String, String, Option<String>, Option<String>) = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT order_id,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    status, method, staff_shift_id, remote_payment_id
             FROM order_payments
             WHERE id = ?1",
            params![payment_id],
            |row| {
                Ok((
                    row.get(0)?,
                    // W4b: cents column -> f64 boundary conversion.
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => "REFUND_PAYMENT_NOT_FOUND".to_string(),
            other => crate::edit_settlement_recovery::storage_error(other),
        })?;

    let support = match caller {
        RefundCaller::Support(approval) => {
            approval.require_target(conn, "order.refund", &order_id, &payment_id)?;
            let cents = Cents::round_half_even(amount).as_i64();
            if approval.args()["amount_minor"].as_i64() != Some(cents)
                || requested_refund_method.map(RefundMethod::as_str)
                    != approval.args()["tender"].as_str()
                || requested_cash_handler
                    != Some(
                        if requested_refund_method == Some(RefundMethod::Cash)
                            && approval.drawer().is_none()
                        {
                            CashHandler::DriverShift
                        } else {
                            CashHandler::CashierDrawer
                        },
                    )
                || client_idempotency_key.as_deref() != Some(approval.refund_key()?.as_str())
            {
                return Err("REFUND_APPROVAL_MISMATCH".into());
            }
            Some(approval)
        }
        _ => None,
    };

    let canonical_return = payments::canonical_return_status(conn, &payment_id)?;
    let pay_status = canonical_return.as_deref().unwrap_or(&pay_status);
    // Shared rule R1 (round 3 review, 01/10/2026; Android
    // `assertOrderPaymentCanBeReversed`): the delivery platform's settlement
    // row is the platform's money, mirrored from the server. The till never
    // refunds it; the server decides what becomes of it. Refused before any
    // refund row, drawer or courier entry, or queued adjustment.
    crate::edit_settlement_recovery::require_original_financial_attempt(
        conn,
        &order_id,
        client_idempotency_key.as_deref(),
    )?;

    crate::payments::ensure_ecommerce_payment_reversal_allowed(conn, &payment_id)?;
    if crate::payments::payment_is_platform_settlement(conn, &payment_id)? {
        return Err(crate::payments::PLATFORM_SETTLEMENT_NOT_REVERSIBLE.into());
    }
    // Gift card value moves only through the server's atomic redemption and no
    // atomic reversal exists yet: refuse before any refund row or cash entry.
    if payment_method
        .trim()
        .eq_ignore_ascii_case(crate::payments::GIFT_CARD_METHOD)
    {
        return Err(crate::payments::GIFT_CARD_REVERSAL_UNSUPPORTED.into());
    }
    if payment_method.trim().eq_ignore_ascii_case("twint") {
        return Err("TWINT_ORIGINAL_PROVIDER_REFUND_REQUIRED: Return TWINT money through the original provider; no cash or card refund was performed".into());
    }
    if pay_status == "voided" {
        return Err("REFUND_PAYMENT_VOIDED".into());
    }
    // A 1.4.119 placeholder records no money (item D3, round 2 review): it
    // counts nowhere as money in, so nothing is paid out against it.
    if crate::payments::payment_is_placeholder(conn, &payment_id)? {
        return Err(crate::payments::PLACEHOLDER_PAYMENT_NOT_MONEY_ERROR.into());
    }
    // A payment set aside for review is money nowhere: a refund of it would
    // count money leaving that never counted as arriving. It is given back
    // only through its own resolution (fix review 30/09/2026).
    if pay_status == crate::payment_review::DUPLICATE_REVIEW_PAYMENT_STATUS {
        return Err("REFUND_PAYMENT_SET_ASIDE".into());
    }
    if let Some(idempotency_key) = client_idempotency_key.as_deref() {
        let existing = conn
            .query_row(
                "SELECT id, payment_id, amount
                 FROM payment_adjustments
                 WHERE idempotency_key = ?1
                   AND adjustment_type = 'refund'
                 LIMIT 1",
                params![idempotency_key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, f64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(crate::edit_settlement_recovery::storage_error)?;
        if let Some((existing_id, existing_payment_id, existing_amount)) = existing {
            if existing_payment_id != payment_id {
                return Err("REFUND_IDEMPOTENCY_CONFLICT".into());
            }
            return Ok(serde_json::json!({
                "success": true,
                "duplicate": true,
                "adjustmentId": existing_id,
                "paymentId": existing_payment_id,
                "amount": existing_amount,
                "message": "Refund already recorded",
            }));
        }
    }

    // This is a new return: the exact saved adjustment returned above remains
    // recoverable even when parent ownership is no longer observable.
    if canonical_return.as_deref() == Some("refunded") {
        return Err("PAYMENT_CANONICAL_RETURN_FINAL: Cannot refund a refunded payment".into());
    }
    let _ = crate::payments::ecommerce_disposition(conn, &order_id)?;

    // R5: a refund always names its tender: the caller's, else the
    // payment's own (cash, card or other).
    let refund_method = requested_refund_method
        .unwrap_or_else(|| default_refund_method_for_tender(&payment_method));
    // R2: every new cash refund records who handed the money back, by the
    // rule only: the courier while they still hold the order's cash, else
    // the drawer. A caller's answer never overrides it.
    let manual_cancellation = matches!(
        caller,
        RefundCaller::ManualCancellation | RefundCaller::SupportedCancellation(_)
    );
    let applied_edit = matches!(caller, RefundCaller::AppliedSupportEdit { .. });
    let cash_handler = match refund_method {
        RefundMethod::Cash if manual_cancellation || applied_edit => {
            Some(CashHandler::CashierDrawer)
        }
        // A Bank return of a payment whose staff cash the cashier received in
        // the same cancellation: the handback's accountable drawer. Never a
        // drawer debit (see the movements below).
        RefundMethod::Card | RefundMethod::Other
            if manual_cancellation
                && requested_cash_handler == Some(CashHandler::CashierDrawer) =>
        {
            Some(CashHandler::CashierDrawer)
        }
        RefundMethod::Cash => {
            let by_rule =
                cash_handler_by_rule(conn, &order_id, Cents::round_half_even(amount).as_i64())?;
            if let Some(approval) = support {
                if approval.drawer().is_some() != (by_rule == CashHandler::CashierDrawer) {
                    return Err("REFUND_APPROVAL_MISMATCH".into());
                }
            }
            if let Some(requested) = requested_cash_handler.filter(|handler| *handler != by_rule) {
                info!(
                    payment_id = %payment_id,
                    requested = requested.as_str(),
                    by_rule = by_rule.as_str(),
                    "A cash refund's handler follows the rule, not the caller"
                );
            }
            Some(by_rule)
        }
        RefundMethod::Card | RefundMethod::Other => None,
    };
    // The local record names `other` once this till's schema accepts it
    // (v94); a till whose widening could not apply stores no tender, which
    // every reader reads as the payment's own (`refund_counts_as_cash_sql`).
    let stored_refund_method = match refund_method {
        RefundMethod::Other if !crate::db::payment_adjustments_accept_other_refund(conn) => {
            warn!(
                payment_id = %payment_id,
                "payment_adjustments.refund_method does not accept 'other' yet; the refund names no tender"
            );
            None
        }
        method => Some(method.as_str()),
    };

    let prior_refund_cents: i64 = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
             FROM payment_adjustments
             WHERE payment_id = ?1 AND adjustment_type = 'refund'",
            params![payment_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let prior_refunds = Cents::new(prior_refund_cents).to_f64_dp2();

    let remaining = original_amount - prior_refunds;
    // W4e: integer-cent comparison. Half-cent epsilon no longer needed.
    let requested_cents = Cents::round_half_even(amount).as_i64();
    let remaining_cents = if support.is_some() {
        Cents::round_half_even(original_amount)
            .as_i64()
            .saturating_sub(prior_refund_cents)
    } else {
        Cents::round_half_even(remaining).as_i64()
    };
    if requested_cents > remaining_cents {
        return Err("REFUND_AMOUNT_EXCEEDS_BALANCE".into());
    }

    let pay_sync_state: String = conn
        .query_row(
            "SELECT sync_state FROM order_payments WHERE id = ?1",
            params![payment_id],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "pending".to_string());

    let initial_sync_state = if applied_edit {
        "applied"
    } else if pay_sync_state == "applied" {
        "pending"
    } else {
        "waiting_parent"
    };

    let (adjustment_id, now) = match caller {
        RefundCaller::AppliedSupportEdit {
            adjustment_id, at, ..
        } => (adjustment_id.to_owned(), at.to_owned()),
        _ => (Uuid::new_v4().to_string(), Utc::now().to_rfc3339()),
    };
    let new_total_refunds = prior_refunds + amount;
    // W4e: integer-cent equality replaces the float-distance epsilon.
    let is_fully_refunded = if support.is_some() {
        requested_cents == remaining_cents
    } else {
        Cents::round_half_even(new_total_refunds).as_i64()
            == Cents::round_half_even(original_amount).as_i64()
    };
    let order_shift_id: Option<String> = conn
        .query_row(
            "SELECT staff_shift_id FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();

    // A local drawer can have a non-UUID key. Keep that link even if sync omits it.
    let drawer_shift = if cash_handler == Some(CashHandler::CashierDrawer)
        && refund_method == RefundMethod::Cash
    {
        if let Some(approval) = support {
            approval.drawer().map(|(_, shift)| shift.to_owned())
        } else if applied_edit {
            requested_staff_shift_id.clone()
        } else {
            let terminal = crate::db::get_setting(conn, "terminal", "terminal_id")
                .or_else(|| crate::storage::get_credential("terminal_id"));
            let branch = crate::db::get_setting(conn, "terminal", "branch_id");
            let owner = conn.query_row(
                "SELECT ss.id FROM cash_drawer_sessions d
                 JOIN staff_shifts ss ON ss.id=d.staff_shift_id JOIN orders o ON o.id=?1
                 WHERE ss.status='active' AND ss.check_out_time IS NULL
                   AND ss.role_type IN ('cashier','manager') AND d.closed_at IS NULL
                   AND d.cashier_id=ss.staff_id AND d.branch_id=ss.branch_id
                   AND (o.branch_id IS NULL OR o.branch_id=ss.branch_id)
                   AND (?2 IS NULL OR d.branch_id=?2) AND (?3 IS NULL OR d.terminal_id=?3)
                   AND (ss.terminal_id IS NULL OR ss.terminal_id=d.terminal_id)
                 ORDER BY (ss.id=?4) DESC, (ss.role_type='cashier') DESC, julianday(ss.check_in_time) DESC, ss.id LIMIT 1",
                params![order_id,branch,terminal,requested_staff_shift_id], |r|r.get::<_,String>(0)
            ).optional().map_err(crate::edit_settlement_recovery::storage_error)?;
            Some(owner.ok_or("REFUND_CASH_DRAWER_REQUIRED")?)
        }
    } else {
        None
    };
    let (resolved_staff_id, resolved_staff_shift_id) = if let Some(approval) = support {
        // A shift identifies the payout drawer only. It does not identify the actor.
        (None, approval.drawer().map(|(_, shift)| shift.to_owned()))
    } else if applied_edit {
        (None, requested_staff_shift_id.clone())
    } else if manual_cancellation {
        // The approving actor exactly, or nobody for the terminal's admin
        // session; never the shift owner, whose cancellation right the
        // server would otherwise check (review 06/10/2026).
        (
            normalize_uuid_text(requested_staff_id.as_deref()),
            normalize_uuid_text(
                requested_staff_shift_id
                    .as_deref()
                    .or(payment_shift_id.as_deref())
                    .or(order_shift_id.as_deref()),
            ),
        )
    } else {
        resolve_adjustment_staff_context(
            conn,
            requested_staff_id.as_deref(),
            requested_staff_shift_id
                .as_deref()
                .or(payment_shift_id.as_deref())
                .or(order_shift_id.as_deref()),
        )
    };
    let sync_shift_id = match drawer_shift.as_ref() {
        Some(shift) => normalize_uuid_text(Some(shift)),
        None => resolved_staff_shift_id.clone(),
    };
    let remote_order_id = load_adjustment_remote_order_id(conn, &order_id);

    // W4c dual-write: populate `amount_cents` alongside REAL `amount`.
    let amount_cents = Cents::round_half_even(amount).as_i64();
    conn.execute(
        "INSERT INTO payment_adjustments (
            id, payment_id, order_id, adjustment_type, amount, amount_cents,
            reason, staff_id, staff_shift_id, sync_state, refund_method, cash_handler,
            adjustment_context, idempotency_key, created_at, updated_at
        ) VALUES (?1, ?2, ?3, 'refund', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
        params![
            adjustment_id,
            payment_id,
            order_id,
            amount,
            amount_cents,
            reason,
            resolved_staff_id,
            drawer_shift.as_ref().or(resolved_staff_shift_id.as_ref()),
            initial_sync_state,
            stored_refund_method,
            cash_handler.map(CashHandler::as_str),
            adjustment_context.as_str(),
            client_idempotency_key,
            now,
        ],
    )
    .map_err(crate::edit_settlement_recovery::storage_error)?;

    // For an applied support edit, the server's adjustment is the return
    // record. Its original receipt keeps the server's status.
    if is_fully_refunded && !applied_edit {
        conn.execute(
            "UPDATE order_payments SET status = 'refunded', updated_at = ?1 WHERE id = ?2",
            params![now, payment_id],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    }

    // The money that moves follows the refund's tender first: only a cash
    // refund pays cash out of a drawer or a courier's pocket. A Bank return
    // that names the cashier drawer (a handback-linked manual cancellation)
    // moves no drawer cash.
    match (refund_method, cash_handler) {
        (RefundMethod::Cash, Some(CashHandler::CashierDrawer)) => {
            if let Some(approval) = support {
                let (drawer, shift) = approval.drawer().ok_or("REFUND_CASH_DRAWER_REQUIRED")?;
                let scope = approval.scope();
                let updated = conn
                    .execute(
                        "UPDATE cash_drawer_sessions SET
                        total_refunds = COALESCE(total_refunds, 0) + ?1,
                        total_refunds_cents = COALESCE(total_refunds_cents, 0) + ?2,
                        updated_at = ?3
                     WHERE id = ?4 AND staff_shift_id = ?5 AND closed_at IS NULL
                       AND branch_id = ?6 AND terminal_id = ?7",
                        params![
                            amount,
                            amount_cents,
                            now,
                            drawer,
                            shift,
                            scope.branch_id,
                            scope.terminal_id
                        ],
                    )
                    .map_err(crate::edit_settlement_recovery::storage_error)?;
                if updated != 1 {
                    return Err("REFUND_CASH_DRAWER_REQUIRED".into());
                }
            } else if let Some(ref sid) = drawer_shift {
                let drawer = match caller {
                    RefundCaller::AppliedSupportEdit { drawer, .. } => drawer,
                    _ => None,
                };
                record_drawer_refund(conn, sid, drawer, amount, amount_cents, &now)?;
            }
        }
        (RefundMethod::Cash, Some(CashHandler::DriverShift)) => {
            // W4c dual-write: mirror `cash_collected`/`cash_to_return` updates
            // onto their `_cents` siblings. The legacy REAL columns keep their
            // `payment_method` derivation read-source unchanged.
            let updated = conn
                .execute(
                    "UPDATE driver_earnings
                     SET cash_collected = CASE
                            WHEN COALESCE(cash_collected, 0) - ?1 < 0 THEN 0
                            ELSE COALESCE(cash_collected, 0) - ?1
                         END,
                         cash_collected_cents = CASE
                            WHEN COALESCE(cash_collected_cents, 0) - ?2 < 0 THEN 0
                            ELSE COALESCE(cash_collected_cents, 0) - ?2
                         END,
                         cash_to_return = CASE
                            WHEN COALESCE(cash_to_return, 0) - ?1 < 0 THEN 0
                            ELSE COALESCE(cash_to_return, 0) - ?1
                         END,
                         cash_to_return_cents = CASE
                            WHEN COALESCE(cash_to_return_cents, 0) - ?2 < 0 THEN 0
                            ELSE COALESCE(cash_to_return_cents, 0) - ?2
                         END,
                         payment_method = CASE
                            WHEN COALESCE(card_amount, 0) > 0 AND
                                 CASE WHEN COALESCE(cash_collected, 0) - ?1 < 0 THEN 0 ELSE COALESCE(cash_collected, 0) - ?1 END > 0
                                THEN 'mixed'
                            WHEN COALESCE(card_amount, 0) > 0 THEN 'card'
                            ELSE 'cash'
                         END,
                         updated_at = ?3
                     WHERE order_id = ?4
                       AND COALESCE(settled, 0) = 0
                       AND COALESCE(is_transferred, 0) = 0
                       AND staff_shift_id IN (SELECT id FROM staff_shifts
                           WHERE role_type='driver' AND status='active' AND check_out_time IS NULL)",
                    params![amount, amount_cents, now, order_id],
                )
                .map_err(crate::edit_settlement_recovery::storage_error)?;
            if updated == 0 {
                return Err("REFUND_DRIVER_EARNING_REQUIRED".into());
            }
        }
        // A non-cash refund (card or other) of a CARD row lowers the card
        // money the courier's earning carries, as the recount does
        // (`order_ownership::courier_order_tender_cents`). A card refund of a
        // cash row leaves the courier's cash and card alone (no cash left
        // anyone's hands; the recount agrees), so it writes nothing here.
        (RefundMethod::Card | RefundMethod::Other, _)
            if payment_method.trim().eq_ignore_ascii_case("card") =>
        {
            // W4c dual-write: mirror `card_amount` clamp onto `card_amount_cents`.
            let _ = conn.execute(
                "UPDATE driver_earnings
                 SET card_amount = CASE
                        WHEN COALESCE(card_amount, 0) - ?1 < 0 THEN 0
                        ELSE COALESCE(card_amount, 0) - ?1
                     END,
                     card_amount_cents = CASE
                        WHEN COALESCE(card_amount_cents, 0) - ?2 < 0 THEN 0
                        ELSE COALESCE(card_amount_cents, 0) - ?2
                     END,
                     payment_method = CASE
                        WHEN CASE WHEN COALESCE(card_amount, 0) - ?1 < 0 THEN 0 ELSE COALESCE(card_amount, 0) - ?1 END > 0
                             AND COALESCE(cash_collected, 0) > 0
                            THEN 'mixed'
                        WHEN COALESCE(cash_collected, 0) > 0 THEN 'cash'
                        ELSE 'card'
                     END,
                     updated_at = ?3
                 WHERE order_id = ?4
                   AND COALESCE(settled, 0) = 0
                   AND COALESCE(is_transferred, 0) = 0
                   AND staff_shift_id IN (SELECT id FROM staff_shifts
                       WHERE role_type='driver' AND status='active' AND check_out_time IS NULL)",
                params![amount, amount_cents, now, order_id],
            );
        }
        // Any other refund (R5): no drawer, courier or card money here.
        _ => {}
    }

    if applied_edit {
        payments::recompute_order_payment_state(conn, &order_id, &now, &payment_id)?;
        return Ok(serde_json::json!({"success":true,"adjustmentId":adjustment_id}));
    }

    let (terminal_id, branch_id) = if let Some(approval) = support {
        (
            approval.scope().terminal_id.clone(),
            approval.scope().branch_id.clone(),
        )
    } else if let RefundCaller::SupportedCancellation(scope) = caller {
        (scope.terminal_id.clone(), scope.branch_id.clone())
    } else {
        (
            storage::get_credential("terminal_id").unwrap_or_default(),
            storage::get_credential("branch_id").unwrap_or_default(),
        )
    };
    let sync_payload = build_adjustment_queue_payload(
        &adjustment_id,
        &payment_id,
        &order_id,
        remote_order_id.as_deref(),
        "refund",
        amount,
        &reason,
        resolved_staff_id.as_deref(),
        sync_shift_id.as_deref(),
        &terminal_id,
        &branch_id,
        refund_method.wire_value(),
        cash_handler.map(CashHandler::as_str),
        Some(adjustment_context.as_str()),
        client_idempotency_key.as_deref(),
    );

    payments::recompute_order_payment_state(conn, &order_id, &now, &payment_id)?;

    let mut sync_payload_value = serde_json::from_str::<Value>(&sync_payload)
        .map_err(|_| "REFUND_INVALID_REQUEST".to_string())?;
    stamp_canonical_payment_id(&mut sync_payload_value, remote_payment_id.as_deref());
    if let RefundCaller::SupportedCancellation(scope) = caller {
        sync_payload_value["organizationId"] = Value::from(scope.organization_id.clone());
    }
    if let Some(approval) = support {
        sync_payload_value["organizationId"] =
            Value::from(approval.scope().organization_id.clone());
        let audit = serde_json::json!({"support":approval.audit_payload(), "paymentId":payment_id,
            "amountCents":amount_cents, "refundMethod":refund_method.as_str(),
            "idempotencyKey":client_idempotency_key});
        conn.execute(
            "INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,
              success,payload_json,created_at) VALUES(?1,'support.order.refund','support.order.refund',
              'payment_adjustment',?2,?3,1,?4,?5)",
            params![approval.command_id(), adjustment_id, order_id, audit.to_string(), now],
        ).map_err(crate::edit_settlement_recovery::storage_error)?;
    }

    crate::sync_queue::enqueue_payload_item(
        conn,
        "payment_adjustments",
        &adjustment_id,
        "INSERT",
        &sync_payload_value,
        Some(1),
        Some("financial"),
        Some("manual"),
        Some(1),
    )
    .map_err(crate::edit_settlement_recovery::storage_message)?;

    let parent_payment_missing_canonical_id = remote_payment_id
        .as_deref()
        .map(str::trim)
        .map_or(true, str::is_empty);
    if adjustment_context == AdjustmentContext::EditSettlement
        && (pay_sync_state != "applied" || parent_payment_missing_canonical_id)
    {
        payments::refresh_payment_sync_queue_entry(conn, &payment_id)
            .map_err(crate::edit_settlement_recovery::storage_message)?;
    }

    Ok(serde_json::json!({
        "success": true,
        "adjustmentId": adjustment_id,
        "paymentId": payment_id,
        "amount": amount,
        "remainingBalance": original_amount - new_total_refunds,
        "fullyRefunded": is_fully_refunded,
        "refundMethod": refund_method.as_str(),
        "cashHandler": cash_handler.map(CashHandler::as_str),
        "adjustmentContext": adjustment_context.as_str(),
        "message": format!("Refund of {amount:.2} recorded"),
    }))
}

// ---------------------------------------------------------------------------
// Refund payment
// ---------------------------------------------------------------------------

/// Record a partial (or full) refund against a payment.
///
/// Inserts a `payment_adjustments` row with `adjustment_type = 'refund'`,
/// validates the refund does not exceed the remaining balance, and enqueues
/// a sync entry.  If the total refunds equal the original payment amount,
/// the payment status is set to `'refunded'`.
pub fn refund_payment(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = refund_payment_in_connection(&conn, payload);

    match result {
        Ok(value) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
            let payment_id = value
                .get("paymentId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let adjustment_id = value
                .get("adjustmentId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let amount = value.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
            info!(
                adjustment_id = %adjustment_id,
                payment_id = %payment_id,
                amount = %amount,
                "Refund recorded"
            );
            Ok(value)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Void payment (with adjustment audit trail)
// ---------------------------------------------------------------------------

/// Void a payment, recording the adjustment in `payment_adjustments`.
///
/// This extends the existing `payments::void_payment` flow by also writing
/// an adjustment record for the full amount, providing a unified audit trail
/// for both voids and refunds.
pub fn void_payment_with_adjustment(
    db: &DbState,
    payment_id: &str,
    reason: &str,
    staff_id: Option<&str>,
    staff_shift_id: Option<&str>,
) -> Result<Value, String> {
    let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("begin void: {e}"))?;
    let result = void_payment_with_adjustment_in_transaction(
        &tx,
        payment_id,
        reason,
        staff_id,
        staff_shift_id,
    )?;
    tx.commit().map_err(|e| format!("commit void: {e}"))?;
    Ok(result)
}

pub(crate) fn void_payment_with_adjustment_in_transaction(
    conn: &Connection,
    payment_id: &str,
    reason: &str,
    staff_id: Option<&str>,
    staff_shift_id: Option<&str>,
) -> Result<Value, String> {
    if conn.is_autocommit() {
        return Err("PAYMENT_VOID_TRANSACTION_REQUIRED".into());
    }
    // Fetch the payment in any state so we can return a precise, typed error
    // rather than a misleading "not found". A completed payment is the only
    // voidable state; other states each surface their own error message.
    let (order_id, amount, pay_method, pay_status, remote_payment_id): (
        String,
        f64,
        String,
        String,
        Option<String>,
    ) = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT order_id,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    method, status, remote_payment_id
             FROM order_payments WHERE id = ?1",
            params![payment_id],
            |row| {
                Ok((
                    row.get(0)?,
                    // W4b: cents column → f64 boundary conversion.
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(|_| format!("Payment not found: {payment_id}"))?;

    // Shared rule R1 (round 3 review): the platform's settlement row is never
    // voided at the till (see `refund_payment_in_connection`).
    crate::payments::ensure_ecommerce_payment_reversal_allowed(conn, payment_id)?;
    if crate::payments::payment_is_platform_settlement(conn, payment_id)? {
        return Err(crate::payments::PLATFORM_SETTLEMENT_NOT_REVERSIBLE.into());
    }
    if pay_method
        .trim()
        .eq_ignore_ascii_case(crate::payments::GIFT_CARD_METHOD)
    {
        return Err(crate::payments::GIFT_CARD_REVERSAL_UNSUPPORTED.into());
    }
    if pay_method.trim().eq_ignore_ascii_case("twint") {
        return Err("TWINT_ORIGINAL_PROVIDER_REFUND_REQUIRED: Return TWINT money through the original provider; no cash or card refund was performed".into());
    }
    let pay_status = payments::canonical_return_status(conn, payment_id)?.unwrap_or(pay_status);
    match pay_status.as_str() {
        "completed" => {}
        "voided" => return Err(format!("Payment {payment_id} is already voided")),
        "refunded" => {
            return Err(format!(
                "Payment {payment_id} has been refunded and cannot be voided"
            ))
        }
        other => {
            return Err(format!(
                "Payment {payment_id} has status '{other}' and cannot be voided"
            ))
        }
    }
    // Only a still-completed receipt reaches fresh void admission. Preserve
    // the precise already-voided/refunded result above for original recovery.
    let _ = crate::payments::ecommerce_disposition(conn, &order_id)?;

    // A 1.4.119 placeholder records no money (item D3, round 2 review): a
    // void would take money out of an order that never counted it in.
    if crate::payments::payment_is_placeholder(conn, payment_id)? {
        return Err(crate::payments::PLACEHOLDER_PAYMENT_NOT_MONEY_ERROR.into());
    }

    // Reconciliation guard: a completed payment must have no prior refund
    // adjustments. If any exist, the payment is in a partially-materialized
    // state — voiding it now would compound monetary drift because the void
    // reverses the full amount while refunds have already been paid out.
    let prior_refunds: f64 = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
             FROM payment_adjustments
             WHERE payment_id = ?1 AND adjustment_type = 'refund'",
            params![payment_id],
            // W4b: SUM returns INTEGER (cents); expose as f64 for the
            // existing f64-typed local var.
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .map_err(|e| format!("read prior refunds before void: {e}"))?;
    // W4e: integer-cent positive check.
    if Cents::round_half_even(prior_refunds).as_i64() > 0 {
        return Err(format!(
            "Payment {payment_id} has {prior_refunds:.2} in prior refunds; \
             complete the remaining balance as a refund instead of voiding"
        ));
    }

    let order_shift_id: Option<String> = conn
        .query_row(
            "SELECT staff_shift_id FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let (resolved_staff_id, resolved_staff_shift_id) = resolve_adjustment_staff_context(
        conn,
        staff_id,
        staff_shift_id.or(order_shift_id.as_deref()),
    );
    let remote_order_id = load_adjustment_remote_order_id(conn, &order_id);

    let now = Utc::now().to_rfc3339();
    let adjustment_id = Uuid::new_v4().to_string();

    let pay_sync_state: String = conn
        .query_row(
            "SELECT sync_state FROM order_payments WHERE id = ?1",
            params![payment_id],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "pending".to_string());
    let initial_sync_state = if pay_sync_state == "applied" {
        "pending"
    } else {
        "waiting_parent"
    };

    // Mark payment as voided
    conn.execute(
        "UPDATE order_payments SET
            status = 'voided', voided_at = ?1, voided_by = ?2,
            void_reason = ?3, sync_status = 'pending', updated_at = ?1
         WHERE id = ?4",
        params![now, resolved_staff_id, reason, payment_id],
    )
    .map_err(|e| format!("void payment: {e}"))?;

    payments::recompute_order_payment_state(conn, &order_id, &now, payment_id)?;
    // A voided payment is money the courier no longer holds (founder,
    // 30/09/2026): a delivery's earning drops it now.
    crate::order_ownership::release_driver_earning_money_for_payment(conn, payment_id, &now)?;

    // Insert adjustment audit record (W4c dual-write).
    let void_amount_cents = Cents::round_half_even(amount).as_i64();
    conn.execute(
        "INSERT INTO payment_adjustments (
            id, payment_id, order_id, adjustment_type, amount, amount_cents,
            reason, staff_id, staff_shift_id, sync_state, created_at, updated_at
        ) VALUES (?1, ?2, ?3, 'void', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            adjustment_id,
            payment_id,
            order_id,
            amount,
            void_amount_cents,
            reason,
            resolved_staff_id,
            resolved_staff_shift_id,
            initial_sync_state,
            now,
        ],
    )
    .map_err(|e| format!("insert void adjustment: {e}"))?;

    // Reverse the original payment's drawer entry.
    // Voids reverse the sale (not add to refunds).
    //
    // Wave 6 H18: the subtraction is guarded with a `MAX(…, 0)` floor.
    // The driver-earnings refund path at lines ~502–511 already clamps
    // this way, but the void path here used to subtract unconditionally.
    // If concurrent voids or a pre-existing drawer-counter drift produced
    // `total_cash_sales < 0`, the cashier's expected-cash formula in
    // `shifts.rs:877` would emit a negative expected total and close-out
    // variance would be corrupted. Clamping at zero keeps the counter
    // non-negative at the cost of one arithmetic op per void.
    if let Some(ref sid) = order_shift_id {
        if pay_method == "cash" {
            // W4c dual-write: clamp the cents sibling alongside REAL.
            conn.execute(
                "UPDATE cash_drawer_sessions SET
                    total_cash_sales = MAX(COALESCE(total_cash_sales, 0) - ?1, 0),
                    total_cash_sales_cents = MAX(COALESCE(total_cash_sales_cents, 0) - ?2, 0),
                    updated_at = ?3
                 WHERE staff_shift_id = ?4",
                params![amount, void_amount_cents, now, sid],
            )
            .map_err(|e| format!("reverse drawer cash_sales: {e}"))?;
        } else if pay_method == "card" {
            // Wave 6 H18: same `MAX(…, 0)` floor for card sales as cash.
            // W4c dual-write: clamp the cents sibling alongside REAL.
            conn.execute(
                "UPDATE cash_drawer_sessions SET
                    total_card_sales = MAX(COALESCE(total_card_sales, 0) - ?1, 0),
                    total_card_sales_cents = MAX(COALESCE(total_card_sales_cents, 0) - ?2, 0),
                    updated_at = ?3
                 WHERE staff_shift_id = ?4",
                params![amount, void_amount_cents, now, sid],
            )
            .map_err(|e| format!("reverse drawer card_sales: {e}"))?;
        }
    }

    // Enqueue adjustment sync
    let terminal_id = storage::get_credential("terminal_id").unwrap_or_default();
    let branch_id = storage::get_credential("branch_id").unwrap_or_default();
    let adj_payload = build_adjustment_queue_payload(
        &adjustment_id,
        payment_id,
        &order_id,
        remote_order_id.as_deref(),
        "void",
        amount,
        reason,
        resolved_staff_id.as_deref(),
        resolved_staff_shift_id.as_deref(),
        &terminal_id,
        &branch_id,
        None,
        None,
        None,
        None,
    );

    let mut adj_payload_value = serde_json::from_str::<Value>(&adj_payload)
        .map_err(|e| format!("parse void adjustment payload: {e}"))?;
    stamp_canonical_payment_id(&mut adj_payload_value, remote_payment_id.as_deref());
    crate::sync_queue::enqueue_payload_item(
        conn,
        "payment_adjustments",
        &adjustment_id,
        "INSERT",
        &adj_payload_value,
        Some(1),
        Some("financial"),
        Some("manual"),
        Some(1),
    )
    .map_err(|e| format!("enqueue void adjustment parity sync: {e}"))?;

    info!(
        payment_id = %payment_id,
        adjustment_id = %adjustment_id,
        reason = %reason,
        "Payment voided with adjustment"
    );

    Ok(serde_json::json!({
        "success": true,
        "paymentId": payment_id,
        "adjustmentId": adjustment_id,
        "message": "Payment voided",
    }))
}

// ---------------------------------------------------------------------------
// Query adjustments
// ---------------------------------------------------------------------------

/// List all adjustments (voids and refunds) for an order.
pub fn list_order_adjustments(db: &DbState, order_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT id, payment_id, order_id, adjustment_type,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    reason, staff_id, staff_shift_id, sync_state, sync_last_error,
                    refund_method, cash_handler, adjustment_context,
                    created_at, updated_at
             FROM payment_adjustments
             WHERE order_id = ?1
             ORDER BY created_at DESC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map(params![order_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "paymentId": row.get::<_, String>(1)?,
                "orderId": row.get::<_, String>(2)?,
                "adjustmentType": row.get::<_, String>(3)?,
                // W4b: cents column → f64-dp2 for the existing JSON shape.
                // Renderer/admin still expect float `amount` until 4d
                // cuts the wire format over.
                "amount": Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                "reason": row.get::<_, String>(5)?,
                "staffId": row.get::<_, Option<String>>(6)?,
                "staffShiftId": row.get::<_, Option<String>>(7)?,
                "syncState": row.get::<_, String>(8)?,
                "syncLastError": row.get::<_, Option<String>>(9)?,
                "refundMethod": row.get::<_, Option<String>>(10)?,
                "cashHandler": row.get::<_, Option<String>>(11)?,
                "adjustmentContext": row.get::<_, Option<String>>(12)?,
                "createdAt": row.get::<_, String>(13)?,
                "updatedAt": row.get::<_, String>(14)?,
            }))
        })
        .map_err(|e| e.to_string())?;

    let mut adjustments = Vec::new();
    for row in rows {
        match row {
            Ok(a) => adjustments.push(a),
            Err(e) => warn!("skipping malformed adjustment row: {e}"),
        }
    }

    Ok(serde_json::json!({
        "success": true,
        "adjustments": adjustments,
    }))
}

/// Get the effective balance for a payment: original amount minus refunds.
///
/// Voided payments return a balance of 0.
pub fn get_payment_balance(db: &DbState, payment_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let (original_amount, status, order_id, payment_method): (f64, String, String, String) = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0), status,
                    order_id, COALESCE(method, '')
             FROM order_payments WHERE id = ?1",
            params![payment_id],
            |row| {
                Ok((
                    // W4b: cents column → f64 for existing local var.
                    Cents::new(row.get::<_, i64>(0)?).to_f64_dp2(),
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                ))
            },
        )
        .map_err(|_| format!("Payment not found: {payment_id}"))?;
    // What the refund screen starts from (R2, R5): the tender the refund
    // names when the cashier picks none, and who hands cash back by the rule
    // (shown, never chosen).
    let default_refund_method = default_refund_method_for_tender(&payment_method).as_str();
    let platform_settlement = crate::payments::payment_is_platform_settlement(&conn, payment_id)?;

    let total_refunds: f64 = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
             FROM payment_adjustments
             WHERE payment_id = ?1 AND adjustment_type = 'refund'",
            params![payment_id],
            // W4b: SUM returns INTEGER (cents); expose as f64 for the
            // existing f64-typed local var.
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0);

    let canonical_return = payments::canonical_return_status(&conn, payment_id)?;
    let status = canonical_return.clone().unwrap_or(status);
    if status == "voided" || canonical_return.as_deref() == Some("refunded") {
        // Preserve the return kind: a canonical full refund is refunded,
        // even when its adjustment details are not all available locally.
        // Wave 10 medium: surface the actual refund total even for voided
        // payments so callers can distinguish "voided" from "voided after
        // partial refund". `balance` is still forced to 0 — a voided
        // payment is not refundable further, regardless of prior refunds.
        return Ok(serde_json::json!({
            "success": true,
            "paymentId": payment_id,
            "originalAmount": original_amount,
            "totalRefunds": total_refunds,
            "balance": 0.0,
            "remaining": 0.0,
            "status": status,
        }));
    }

    // Wave 6: clamp to zero. If `total_refunds` accidentally exceeds
    // `original_amount` (DB inconsistency, historical corruption,
    // over-refund guard misconfiguration), a negative balance would
    // render as e.g. "-€0.01 refundable" in the UI and confuse the
    // cashier. The source-of-truth stays in the underlying rows; we
    // only prevent surfacing a meaningless negative to the operator.
    let balance = (original_amount - total_refunds).max(0.0);
    let available = driver_cash_available_cents(&conn, &order_id)?;
    let refund = Cents::round_half_even(balance).as_i64();
    let cash_handler_by_rule = if refund > 0 && available >= refund {
        CashHandler::DriverShift
    } else {
        CashHandler::CashierDrawer
    };

    Ok(serde_json::json!({
        "success": true,
        "paymentId": payment_id,
        "originalAmount": original_amount,
        "totalRefunds": total_refunds,
        "balance": balance,
        "remaining": balance,
        "status": status,
        "defaultRefundMethod": default_refund_method,
        "cashHandlerByRule": cash_handler_by_rule.as_str(),
        "driverCashAvailableCents": available,
        "platformSettlement": platform_settlement,
    }))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

fn num_field(v: &Value, key: &str) -> Option<f64> {
    // Reject NaN and ±Infinity at the field-reading layer. `Value::as_f64`
    // returns `Some` for any JSON number that fits in f64, including
    // representations that parse to NaN or Infinity through edge encodings.
    // Downstream guards like `amount <= 0.0` are NOT NaN-safe (every NaN
    // comparison returns false), so a non-finite value would silently
    // bypass the positive-amount check.
    v.get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use rusqlite::Connection;

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn open_refund_drawer(conn: &Connection) {
        conn.execute_batch(
            "INSERT OR IGNORE INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,check_in_time,created_at,updated_at)
             VALUES('refund-shift','cashier','branch','till','cashier','active',datetime('now'),datetime('now'),datetime('now'));
             INSERT OR IGNORE INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opened_at,created_at,updated_at)
             VALUES('refund-drawer','refund-shift','cashier','branch','till',100,datetime('now'),datetime('now'),datetime('now'));"
        ).unwrap();
    }

    /// Insert a test order + payment and return (order_id, payment_id).
    fn seed_order_and_payment(db: &DbState, order_id: &str, amount: f64) -> String {
        let conn = db.conn.lock().unwrap();
        open_refund_drawer(&conn);
        // W4e Step 0: dual-populate REAL + cents columns. amount_cents is
        // computed via Cents::round_half_even at the bind site so the
        // fixture tracks the same rounding rule production code uses.
        let amount_cents = Cents::round_half_even(amount).as_i64();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES (?1, '[]', ?2, ?3, 'completed', 'synced', '11111111-1111-4111-8111-111111111111', datetime('now'), datetime('now'))",
            params![order_id, amount, amount_cents],
        )
        .expect("insert order");

        let pay_id = format!("pay-{order_id}");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES (?1, ?2, 'cash', ?3, ?4, 'synced', 'applied', datetime('now'), datetime('now'))",
            params![pay_id, order_id, amount, amount_cents],
        )
        .expect("insert payment");

        pay_id
    }

    fn deny_ecommerce_parent_metadata_read(conn: &Connection) {
        unsafe extern "C" fn deny(
            _: *mut std::ffi::c_void,
            action: std::ffi::c_int,
            table: *const std::ffi::c_char,
            column: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
        ) -> std::ffi::c_int {
            if action == rusqlite::ffi::SQLITE_READ && !table.is_null() && !column.is_null() {
                let table = unsafe { std::ffi::CStr::from_ptr(table) }.to_bytes();
                let column = unsafe { std::ffi::CStr::from_ptr(column) }.to_bytes();
                if table == b"orders" && column == b"ghost_metadata" {
                    return rusqlite::ffi::SQLITE_DENY;
                }
            }
            rusqlite::ffi::SQLITE_OK
        }
        // The callback is static and has no borrowed state; the handle stays
        // alive under the fixture lock for every statement that uses it.
        let code = unsafe {
            rusqlite::ffi::sqlite3_set_authorizer(conn.handle(), Some(deny), std::ptr::null_mut())
        };
        assert_eq!(code, rusqlite::ffi::SQLITE_OK);
    }

    fn unavailable_ecommerce_parent(db: &DbState, order: &str, read_denied: bool) {
        let conn = db.conn.lock().unwrap();
        if read_denied {
            deny_ecommerce_parent_metadata_read(&conn);
        } else {
            conn.execute("UPDATE orders SET ghost_metadata='{' WHERE id=?1", [order])
                .unwrap();
        }
        let amount: f64 = conn
            .query_row(
                "SELECT total_amount FROM orders WHERE id=?1",
                [order],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(amount, 12.0);
    }

    fn ecommerce_return_snapshot(db: &DbState, payment: &str) -> (String, i64, i64, i64) {
        let conn = db.conn.lock().unwrap();
        let (status, cents) = conn
            .query_row(
                "SELECT status,amount_cents FROM order_payments WHERE id=?1",
                [payment],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let adjustments = conn
            .query_row("SELECT count(*) FROM payment_adjustments", [], |row| {
                row.get(0)
            })
            .unwrap();
        let queue = conn
            .query_row(
                "SELECT count(*) FROM parity_sync_queue WHERE table_name='payment_adjustments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (status, cents, adjustments, queue)
    }

    #[test]
    fn cross_till_refund_import_limits_balance_without_drawer_or_queue_movement() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let payment = seed_order_and_payment(&db, "cross-till", 10.0);
        let remote = serde_json::json!({
            "id":"remote-cross-till", "order_id":"11111111-1111-4111-8111-111111111111",
            "payment_method":"cash", "amount":10, "currency":"EUR", "status":"completed",
            "metadata":{"local_payment_id":payment}, "created_at":"2026-10-20T10:00:00Z",
            "updated_at":"2026-10-20T10:01:00Z",
            "adjustments":[{"id":"till-a-refund", "adjustment_type":"refund", "amount_cents":600,
                "currency":"EUR", "terminal_id":"till-a", "created_at":"2026-10-20T10:01:00Z"}]
        });
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments SET currency='EUR' WHERE id=?1",
                [&payment],
            )
            .unwrap();
            conn.execute_batch("INSERT INTO staff_shifts(id,staff_id,role_type,check_in_time,created_at,updated_at) VALUES('till-b-shift','cashier-b','cashier',datetime('now'),datetime('now'),datetime('now'));
                INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,total_cash_sales,total_cash_sales_cents,total_refunds,total_refunds_cents,opened_at,created_at,updated_at)
                VALUES('drawer-b','till-b-shift','cashier-b','branch','till-b',100,10000,10,1000,0,0,datetime('now'),datetime('now'),datetime('now'));
                UPDATE orders SET staff_shift_id='till-b-shift' WHERE id='cross-till';").unwrap();
            let before: String = conn.query_row("SELECT COALESCE(json_group_array(json_object('id',id,'refunds',total_refunds_cents,'sales',total_cash_sales_cents)),'[]') FROM cash_drawer_sessions", [], |r| r.get(0)).unwrap();
            for _ in 0..2 {
                crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
            }
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='payment_adjustments'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            let after: String = conn.query_row("SELECT COALESCE(json_group_array(json_object('id',id,'refunds',total_refunds_cents,'sales',total_cash_sales_cents)),'[]') FROM cash_drawer_sessions", [], |r| r.get(0)).unwrap();
            assert_eq!(before, after);
            let cash_predicate = refund_counts_as_cash_sql("pa", "op");
            assert_eq!(conn.query_row(&format!("SELECT COUNT(*) FROM payment_adjustments pa JOIN order_payments op ON op.id=pa.payment_id WHERE {cash_predicate}"),[],|r|r.get::<_,i64>(0)).unwrap(),0);
        }
        assert_eq!(get_payment_balance(&db, &payment).unwrap()["balance"], 4.0);
        let error=refund_payment(&db,&serde_json::json!({"paymentId":payment,"amount":5,"reason":"return","refundMethod":"cash"})).unwrap_err();
        assert_eq!(error, "REFUND_AMOUNT_EXCEEDS_BALANCE");
        assert_eq!(
            list_order_adjustments(&db, "cross-till").unwrap()["adjustments"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn ecommerce_unavailable_parent_refuses_fresh_refund_and_void() {
        for read_denied in [false, true] {
            for refund in [false, true] {
                let _keyring = crate::tests::fake_keyring::install_empty();
                let db = test_db();
                let payment = seed_order_and_payment(&db, "ecommerce-fresh-return", 12.0);
                let before = ecommerce_return_snapshot(&db, &payment);
                unavailable_ecommerce_parent(&db, "ecommerce-fresh-return", read_denied);
                let error = if refund {
                    refund_payment(&db, &serde_json::json!({"paymentId":payment,"amount":1,"reason":"QA", "idempotencyKey":"ecommerce-new-return"})).unwrap_err()
                } else {
                    void_payment_with_adjustment(&db, &payment, "QA", None, None).unwrap_err()
                };
                assert!(error.contains("ECOMMERCE_METADATA_UNAVAILABLE"), "{error}");
                assert_eq!(ecommerce_return_snapshot(&db, &payment), before);
            }
        }
    }

    #[test]
    fn ecommerce_saved_refund_replays_with_unavailable_parent_without_new_money() {
        for read_denied in [false, true] {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let payment = seed_order_and_payment(&db, "ecommerce-saved-return", 12.0);
            let input = serde_json::json!({"paymentId":payment,"amount":1,"reason":"QA", "idempotencyKey":"ecommerce-original-return"});
            let original = refund_payment(&db, &input).unwrap();
            let before = ecommerce_return_snapshot(&db, &payment);
            unavailable_ecommerce_parent(&db, "ecommerce-saved-return", read_denied);
            let replay = refund_payment(&db, &input).unwrap();
            assert_eq!(replay["duplicate"], true);
            assert_eq!(replay["adjustmentId"], original["adjustmentId"]);
            assert_eq!(replay["amount"], original["amount"]);
            assert_eq!(ecommerce_return_snapshot(&db, &payment), before);
        }
    }

    #[test]
    fn ecommerce_saved_void_retains_original_status_with_unavailable_parent() {
        for read_denied in [false, true] {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let payment = seed_order_and_payment(&db, "ecommerce-saved-void", 12.0);
            void_payment_with_adjustment(&db, &payment, "QA", None, None).unwrap();
            let before = ecommerce_return_snapshot(&db, &payment);
            unavailable_ecommerce_parent(&db, "ecommerce-saved-void", read_denied);
            let error = void_payment_with_adjustment(&db, &payment, "QA", None, None).unwrap_err();
            assert!(error.contains("already voided"), "{error}");
            assert_eq!(ecommerce_return_snapshot(&db, &payment), before);
        }
    }

    #[test]
    fn ecommerce_original_provider_receipt_refusal_precedes_unavailable_parent() {
        for reference in [
            "woocommerce:11111111-1111-4111-8111-111111111111:42:payment",
            "shopify:11111111-1111-4111-8111-111111111111:transaction:42",
        ] {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = test_db();
            let payment = seed_order_and_payment(&db, "ecommerce-provider-return", 12.0);
            {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE order_payments SET transaction_ref=?1 WHERE id=?2",
                    params![reference, payment],
                )
                .unwrap();
            }
            let before = ecommerce_return_snapshot(&db, &payment);
            unavailable_ecommerce_parent(&db, "ecommerce-provider-return", true);
            let error = refund_payment(
                &db,
                &serde_json::json!({"paymentId":payment,"amount":1,"reason":"QA"}),
            )
            .unwrap_err();
            assert!(
                error.contains("ECOMMERCE_EXTERNAL_PAYMENT_REQUIRED"),
                "{error}"
            );
            assert_eq!(ecommerce_return_snapshot(&db, &payment), before);
        }
    }

    /// A payment set aside for review is never refunded or voided through the
    /// ordinary money actions: it is money nowhere, so a refund would take
    /// uncounted money out of the drawer's expected cash (30/09/2026).
    #[test]
    fn a_set_aside_payment_is_never_refunded_or_voided() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-sa", 13.0);
        {
            let conn = db.conn.lock().unwrap();
            crate::payment_review::set_aside_already_paid_payment(
                &conn,
                &pay_id,
                Some("srv-card"),
                "2026-09-30T10:06:00Z",
            )
            .unwrap();
        }

        let refused = refund_payment(
            &db,
            &serde_json::json!({ "paymentId": pay_id, "amount": 13.0, "reason": "Duplicate" }),
        )
        .expect_err("a set-aside payment is not refundable");
        assert_eq!(refused, "REFUND_PAYMENT_SET_ASIDE");
        assert!(void_payment_with_adjustment(&db, &pay_id, "Duplicate", None, None).is_err());

        let conn = db.conn.lock().unwrap();
        let adjustments: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payment_adjustments WHERE payment_id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adjustments, 0, "nothing recorded, nothing queued");
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "duplicate_review");
    }

    #[test]
    fn a_closed_drawer_cannot_receive_a_new_refund() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay = seed_order_and_payment(&db, "closed-drawer", 20.0);
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "UPDATE staff_shifts SET status='closed',check_out_time=datetime('now');
            UPDATE cash_drawer_sessions SET closed_at=datetime('now');",
            )
            .unwrap();
        let result = refund_payment(
            &db,
            &serde_json::json!({"paymentId":pay,"staffShiftId":"refund-shift",
            "amount":5,"reason":"Customer return","refundMethod":"cash"}),
        );
        assert_eq!(result.unwrap_err(), "REFUND_CASH_DRAWER_REQUIRED");
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM payment_adjustments", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_refund_partial() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-r1", 50.0);

        let payload = serde_json::json!({
            "paymentId": pay_id,
            "amount": 15.0,
            "reason": "Item returned",
        });
        let result = refund_payment(&db, &payload).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["amount"], 15.0);
        assert_eq!(result["remainingBalance"], 35.0);
        assert_eq!(result["fullyRefunded"], false);

        // Payment should still be completed
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "completed");

        // parity_sync_queue should have an adjustment entry
        let sq_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name = 'payment_adjustments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sq_count, 1);
    }

    /// Review 06/10/2026: an orphaned refund (its parent payment row gone
    /// before it was sent) could only park, because its own record never
    /// named the server payment. Refunds and voids now carry it when known.
    #[test]
    fn refund_and_void_records_name_the_server_payment_they_reverse() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let refunded = seed_order_and_payment(&db, "ord-canon-r", 20.0);
        let voided = seed_order_and_payment(&db, "ord-canon-v", 9.0);
        let unsynced = seed_order_and_payment(&db, "ord-canon-u", 7.0);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "UPDATE order_payments SET remote_payment_id='44444444-4444-4444-8444-444444444444' WHERE id='pay-ord-canon-r';
                 UPDATE order_payments SET remote_payment_id='55555555-5555-4555-8555-555555555555' WHERE id='pay-ord-canon-v';",
            )
            .unwrap();
        }
        refund_payment(
            &db,
            &serde_json::json!({ "paymentId": refunded, "amount": 5.0, "reason": "Item returned" }),
        )
        .unwrap();
        void_payment_with_adjustment(&db, &voided, "Duplicate", None, None).unwrap();
        refund_payment(
            &db,
            &serde_json::json!({ "paymentId": unsynced, "amount": 1.0, "reason": "Item returned" }),
        )
        .unwrap();

        let conn = db.conn.lock().unwrap();
        let named = |payment_id: &str| -> Option<String> {
            let raw: String = conn
                .query_row(
                    "SELECT q.data FROM parity_sync_queue q JOIN payment_adjustments a ON a.id = q.record_id
                     WHERE q.table_name = 'payment_adjustments' AND a.payment_id = ?1",
                    params![payment_id],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str::<Value>(&raw).unwrap()["canonicalPaymentId"]
                .as_str()
                .map(str::to_string)
        };
        assert_eq!(
            named(&refunded).as_deref(),
            Some("44444444-4444-4444-8444-444444444444")
        );
        assert_eq!(
            named(&voided).as_deref(),
            Some("55555555-5555-4555-8555-555555555555")
        );
        assert_eq!(
            named(&unsynced),
            None,
            "not synced yet: no server payment to name"
        );
    }

    #[test]
    fn edit_settlement_refund_refreshes_parent_payment_payload_with_proof() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-edit-proof", 25.3);

        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments
                 SET sync_status = 'pending',
                     sync_state = 'pending',
                     remote_payment_id = NULL
                 WHERE id = ?1",
                params![pay_id],
            )
            .expect("mark parent payment pending");
        }

        let payload = serde_json::json!({
            "paymentId": pay_id,
            "amount": 1.0,
            "reason": "Edit settlement refund",
            "adjustmentContext": "edit_settlement",
            "refundMethod": "cash",
        });
        refund_payment(&db, &payload).expect("record edit settlement refund");

        let conn = db.conn.lock().unwrap();
        let payment_payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = ?1
                 LIMIT 1",
                params![pay_id],
                |row| row.get(0),
            )
            .expect("parent payment queue row");
        let parsed: Value =
            serde_json::from_str(&payment_payload).expect("parse parent payment payload");
        let settlement_adjustments = parsed
            .get("settlement_adjustments")
            .and_then(Value::as_array)
            .expect("settlement adjustment proof");

        assert_eq!(settlement_adjustments.len(), 1);
        assert_eq!(
            settlement_adjustments[0]
                .get("amount_cents")
                .and_then(Value::as_i64),
            Some(100)
        );
        assert_eq!(
            settlement_adjustments[0]
                .get("adjustment_context")
                .and_then(Value::as_str),
            Some("edit_settlement")
        );
    }

    #[test]
    fn test_refund_idempotency_client_request_id_returns_duplicate() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-idem", 50.0);

        let payload = serde_json::json!({
            "paymentId": pay_id,
            "amount": 15.0,
            "reason": "Item returned",
            "clientRequestId": "client-refund-1",
        });

        let first = refund_payment(&db, &payload).unwrap();
        let second = refund_payment(&db, &payload).unwrap();

        assert_eq!(second["success"], true);
        assert_eq!(second["duplicate"], true);
        assert_eq!(second["adjustmentId"], first["adjustmentId"]);

        let conn = db.conn.lock().unwrap();
        let adjustment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payment_adjustments WHERE payment_id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adjustment_count, 1);
    }

    #[test]
    fn test_refund_adjustment_queue_payload_prefers_remote_order_id_and_keeps_client_order_id() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-r1-queue", 50.0);

        let payload = serde_json::json!({
            "paymentId": pay_id,
            "amount": 5.0,
            "reason": "Queue payload check",
        });
        refund_payment(&db, &payload).unwrap();

        let conn = db.conn.lock().unwrap();
        let payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payment_adjustments'
                 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payload_json: Value = serde_json::from_str(&payload).unwrap();

        assert_eq!(
            payload_json.get("orderId").and_then(Value::as_str),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            payload_json.get("clientOrderId").and_then(Value::as_str),
            Some("ord-r1-queue")
        );
    }

    #[test]
    fn test_refund_full_marks_refunded() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-r2", 30.0);

        let payload = serde_json::json!({
            "paymentId": pay_id,
            "amount": 30.0,
            "reason": "Full refund",
        });
        let result = refund_payment(&db, &payload).unwrap();
        assert_eq!(result["fullyRefunded"], true);
        assert_eq!(result["remainingBalance"], 0.0);

        // Payment status should be refunded
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "refunded");
    }

    #[test]
    fn test_refund_exceeds_balance_rejected() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-r3", 20.0);

        // First refund: 15
        let p1 = serde_json::json!({ "paymentId": pay_id, "amount": 15.0, "reason": "Partial" });
        refund_payment(&db, &p1).unwrap();

        // Second refund: 10 — exceeds remaining 5
        let p2 = serde_json::json!({ "paymentId": pay_id, "amount": 10.0, "reason": "Too much" });
        let err = refund_payment(&db, &p2).unwrap_err();
        assert_eq!(err, "REFUND_AMOUNT_EXCEEDS_BALANCE");
    }

    #[test]
    fn test_refund_voided_payment_rejected() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-r4", 25.0);

        // Void the payment first
        void_payment_with_adjustment(&db, &pay_id, "Wrong order", None, None).unwrap();

        // Try to refund — should fail
        let payload = serde_json::json!({ "paymentId": pay_id, "amount": 10.0, "reason": "test" });
        let err = refund_payment(&db, &payload).unwrap_err();
        assert_eq!(err, "REFUND_PAYMENT_VOIDED");
    }

    #[test]
    fn test_void_creates_adjustment() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-v1", 40.0);

        let result =
            void_payment_with_adjustment(&db, &pay_id, "Customer complaint", Some("staff-1"), None)
                .unwrap();
        assert_eq!(result["success"], true);
        assert!(result["adjustmentId"].as_str().is_some());

        // Verify adjustment record
        let conn = db.conn.lock().unwrap();
        let adj_type: String = conn
            .query_row(
                "SELECT adjustment_type FROM payment_adjustments WHERE payment_id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adj_type, "void");

        let adj_amount: f64 = conn
            .query_row(
                "SELECT amount FROM payment_adjustments WHERE payment_id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adj_amount, 40.0);

        // Payment should be voided
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "voided");

        // This fixture seeds the payment directly, so the void only adds the
        // adjustment parity row.
        let sq_payment: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name = 'payments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sq_payment, 0);

        let sq_adj: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name = 'payment_adjustments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sq_adj, 1);
    }

    #[test]
    fn test_list_order_adjustments() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-la", 100.0);

        // Two refunds
        let p1 = serde_json::json!({ "paymentId": pay_id, "amount": 20.0, "reason": "Item 1" });
        refund_payment(&db, &p1).unwrap();
        let p2 = serde_json::json!({ "paymentId": pay_id, "amount": 30.0, "reason": "Item 2" });
        refund_payment(&db, &p2).unwrap();

        let result = list_order_adjustments(&db, "ord-la").unwrap();
        let adjustments = result["adjustments"].as_array().unwrap();
        assert_eq!(adjustments.len(), 2);
        // Most recent first
        assert_eq!(adjustments[0]["amount"], 30.0);
        assert_eq!(adjustments[1]["amount"], 20.0);
    }

    #[test]
    fn test_get_payment_balance() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-gb", 60.0);

        // No refunds yet
        let b1 = get_payment_balance(&db, &pay_id).unwrap();
        assert_eq!(b1["originalAmount"], 60.0);
        assert_eq!(b1["totalRefunds"], 0.0);
        assert_eq!(b1["balance"], 60.0);

        // Refund 25
        let p = serde_json::json!({ "paymentId": pay_id, "amount": 25.0, "reason": "Partial" });
        refund_payment(&db, &p).unwrap();

        let b2 = get_payment_balance(&db, &pay_id).unwrap();
        assert_eq!(b2["originalAmount"], 60.0);
        assert_eq!(b2["totalRefunds"], 25.0);
        assert_eq!(b2["balance"], 35.0);
    }

    #[test]
    fn test_get_payment_balance_voided() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-gbv", 45.0);

        void_payment_with_adjustment(&db, &pay_id, "Cancelled", None, None).unwrap();

        let b = get_payment_balance(&db, &pay_id).unwrap();
        assert_eq!(b["balance"], 0.0);
        assert_eq!(b["status"], "voided");
    }

    /// Wave 10 medium: a voided payment may carry prior refund adjustments
    /// in the database (from data migrations, manual cleanup, or historical
    /// rows that pre-date the current `void_payment_with_adjustment` guard
    /// that refuses to void payments with any prior refund). The voided
    /// branch of `get_payment_balance` previously returned hardcoded
    /// `totalRefunds: 0.0` — callers could not distinguish "voided after
    /// prior refund" from "voided cleanly". `balance` must remain 0 (a
    /// voided payment is not refundable further regardless of prior
    /// refunds).
    ///
    /// We seed the (voided payment + refund adjustment) state directly in
    /// SQL because the production void path now refuses to construct
    /// this state (and we don't want to flip the guard off for the
    /// purpose of the test).
    #[test]
    fn test_get_payment_balance_voided_after_partial_refund() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-gbvr", 50.0);

        let conn = db.conn.lock().unwrap();
        // Force the payment to voided status.
        conn.execute(
            "UPDATE order_payments SET status = 'voided' WHERE id = ?1",
            params![pay_id],
        )
        .expect("force voided status");
        // Seed a refund adjustment that pre-existed the void (the
        // historical state H32 cares about).
        conn.execute(
            // W4e Step 0: dual-populate amount + amount_cents (12.0 → 1200).
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                sync_state, created_at, updated_at
             ) VALUES ('adj-historic', ?1, 'ord-gbvr', 'refund', 12.0, 1200,
                'Historic partial refund', 'pending',
                datetime('now'), datetime('now'))",
            params![pay_id],
        )
        .expect("seed historic refund adjustment");
        drop(conn);

        let b = get_payment_balance(&db, &pay_id).unwrap();
        assert_eq!(b["status"], "voided", "payment must be marked voided");
        assert_eq!(
            b["totalRefunds"], 12.0,
            "voided branch must surface prior refund total, not hardcoded 0.0"
        );
        assert_eq!(
            b["balance"], 0.0,
            "voided payment is not refundable further regardless of prior refunds"
        );
        assert_eq!(b["originalAmount"], 50.0);
    }

    #[test]
    fn test_refund_waiting_parent_sync_state() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();

        // Create order + payment where payment hasn't synced yet
        let conn = db.conn.lock().unwrap();
        open_refund_drawer(&conn);
        // W4e Step 0: dual-populate (20.0 → 2000 cents).
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-wp', '[]', 20.0, 2000, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-wp', 'ord-wp', 'cash', 20.0, 2000, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        drop(conn);

        let payload = serde_json::json!({
            "paymentId": "pay-wp",
            "amount": 5.0,
            "reason": "Partial refund before sync",
        });
        let result = refund_payment(&db, &payload).unwrap();
        assert_eq!(result["success"], true);

        // Adjustment should have sync_state = waiting_parent
        let conn = db.conn.lock().unwrap();
        let sync_state: String = conn
            .query_row(
                "SELECT sync_state FROM payment_adjustments WHERE payment_id = 'pay-wp'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sync_state, "waiting_parent");

        // parity queue rows still enter as pending; the adjustment itself stays
        // marked waiting_parent until the parent payment syncs.
        let sq_status: String = conn
            .query_row(
                "SELECT status FROM parity_sync_queue WHERE table_name = 'payment_adjustments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sq_status, "pending");
    }

    #[test]
    fn test_void_reverses_drawer_totals() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        // Create shift + drawer + order
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at)
             VALUES ('shift-vr', 'staff-vr', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        // W4e Step 0: dual-populate (100.0 → 10000, 40.0 → 4000).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (id, staff_shift_id, cashier_id, branch_id, terminal_id,
                                                opening_amount, opening_amount_cents,
                                                total_cash_sales, total_cash_sales_cents,
                                                opened_at, created_at, updated_at)
             VALUES ('cd-vr', 'shift-vr', 'staff-vr', 'b1', 't1', 100.0, 10000, 40.0, 4000,
                     datetime('now'), datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, supabase_id, created_at, updated_at)
             VALUES ('ord-vr', '[]', 40.0, 4000, 'completed', 'synced', 'shift-vr', 'sup-vr', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-vr', 'ord-vr', 'cash', 40.0, 4000, 'completed', 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        drop(conn);

        // Void the payment
        void_payment_with_adjustment(&db, "pay-vr", "Wrong order", None, None).unwrap();

        // Verify drawer cash_sales was reversed
        let conn = db.conn.lock().unwrap();
        let cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-vr'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            cash_sales, 0.0,
            "total_cash_sales should be reversed to 0.0"
        );

        // total_refunds should NOT be affected by a void
        let refunds: f64 = conn
            .query_row(
                "SELECT total_refunds FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-vr'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(refunds, 0.0, "total_refunds should remain 0.0 for voids");
    }

    #[test]
    fn test_refund_updates_drawer_refunds() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        // Create shift + drawer + order
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, branch_id, terminal_id, role_type, check_in_time, status, sync_status, created_at, updated_at)
             VALUES ('shift-rdr', 'staff-rdr', 'b1', 't1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        // W4e Step 0: dual-populate (100.0 → 10000, 50.0 → 5000).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (id, staff_shift_id, cashier_id, branch_id, terminal_id,
                                                opening_amount, opening_amount_cents,
                                                total_cash_sales, total_cash_sales_cents,
                                                opened_at, created_at, updated_at)
             VALUES ('cd-rdr', 'shift-rdr', 'staff-rdr', 'b1', 't1', 100.0, 10000, 50.0, 5000,
                     datetime('now'), datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, supabase_id, created_at, updated_at)
             VALUES ('ord-rdr', '[]', 50.0, 5000, 'completed', 'synced', 'shift-rdr', 'sup-rdr', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-rdr', 'ord-rdr', 'cash', 50.0, 5000, 'completed', 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        drop(conn);

        // Refund 15.0
        let payload = serde_json::json!({
            "paymentId": "pay-rdr",
            "amount": 15.0,
            "reason": "Item returned",
        });
        refund_payment(&db, &payload).unwrap();

        // Verify drawer total_refunds was updated
        let conn = db.conn.lock().unwrap();
        let refunds: f64 = conn
            .query_row(
                "SELECT total_refunds FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-rdr'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(refunds, 15.0, "total_refunds should be 15.0");

        // total_cash_sales should NOT be affected by a refund
        let cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-rdr'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cash_sales, 50.0, "total_cash_sales should remain 50.0");
    }

    #[test]
    fn test_multiple_refunds_then_void_rejected() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-mrv", 50.0);

        // Refund 20 — payment stays status='completed' (fully-refunded threshold
        // not yet reached) but now has a non-zero prior refund total.
        let p = serde_json::json!({ "paymentId": pay_id, "amount": 20.0, "reason": "Partial" });
        refund_payment(&db, &p).unwrap();

        // Void must now be rejected: the payment is partially materialized via
        // the prior refund, so voiding (which reverses the full sale) would
        // double-count the already-paid-out refund. The correct operator flow
        // is to process the remaining 30.0 as another refund, not a void.
        let err = void_payment_with_adjustment(&db, &pay_id, "Cancel rest", None, None)
            .expect_err("void of partially-refunded payment must be rejected");
        assert!(
            err.contains("prior refunds"),
            "error should mention prior refunds, got: {err}"
        );

        // Payment status must remain 'completed' — no void was applied.
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "completed");

        // Only the one prior refund adjustment exists; no void row was inserted.
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM payment_adjustments WHERE payment_id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_refund_resolves_staff_uuid_from_valid_shift_id() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let staff_shift_id = "8576c26a-c6bc-4d8c-bf6a-1f58f903081f";
        let database_staff_id = "159496f0-f218-4d08-bca8-1d8c8d28f7ef";

        conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, branch_id, terminal_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, 'b1', 't1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            params![staff_shift_id, database_staff_id],
        )
        .unwrap();
        // W4e Step 0: dual-populate (50.0 → 5000, 20.0 → 2000).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                 id, staff_shift_id, cashier_id, branch_id, terminal_id,
                 opening_amount, opening_amount_cents,
                 total_cash_sales, total_cash_sales_cents,
                 opened_at, created_at, updated_at
             ) VALUES (
                 'cd-adjustment-staff', ?1, ?2, 'b1', 't1', 50.0, 5000, 20.0, 2000,
                 datetime('now'), datetime('now'), datetime('now')
             )",
            params![staff_shift_id, database_staff_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, supabase_id, created_at, updated_at)
             VALUES ('ord-adjustment-staff', '[]', 20.0, 2000, 'completed', 'synced', ?1, 'sup-adjustment-staff', datetime('now'), datetime('now'))",
            params![staff_shift_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adjustment-staff', 'ord-adjustment-staff', 'cash', 20.0, 2000, 'completed', 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        drop(conn);

        let payload = serde_json::json!({
            "paymentId": "pay-adjustment-staff",
            "amount": 5.0,
            "reason": "Operator correction",
            "staffId": "STF0008",
            "staffShiftId": staff_shift_id,
        });
        refund_payment(&db, &payload).unwrap();

        let conn = db.conn.lock().unwrap();
        let stored_staff_id: Option<String> = conn
            .query_row(
                "SELECT staff_id FROM payment_adjustments WHERE payment_id = 'pay-adjustment-staff'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let stored_staff_shift_id: Option<String> = conn
            .query_row(
                "SELECT staff_shift_id FROM payment_adjustments WHERE payment_id = 'pay-adjustment-staff'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_staff_id.as_deref(), Some(database_staff_id));
        assert_eq!(stored_staff_shift_id.as_deref(), Some(staff_shift_id));

        let queued_payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payment_adjustments'
                   AND record_id IN (
                     SELECT id FROM payment_adjustments WHERE payment_id = 'pay-adjustment-staff'
                   )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parsed_payload: Value = serde_json::from_str(&queued_payload).unwrap();
        assert_eq!(parsed_payload["staffId"], database_staff_id);
        assert_eq!(parsed_payload["staffShiftId"], staff_shift_id);
    }

    #[test]
    fn test_void_persists_resolved_staff_shift_id() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let staff_shift_id = "343000e2-3d0d-4140-b8db-dd7b9e437f34";
        let database_staff_id = "6ecb4b36-9e70-41ad-b8f2-fb393e10a043";

        conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            params![staff_shift_id, database_staff_id],
        )
        .unwrap();
        // W4e Step 0: dual-populate amount + amount_cents (18.0 → 1800).
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, created_at, updated_at
             ) VALUES (
                 'ord-void-adjustment-staff', '[]', 18.0, 1800, 'completed', 'synced', ?1, datetime('now'), datetime('now')
             )",
            params![staff_shift_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-void-adjustment-staff', 'ord-void-adjustment-staff', 'cash', 18.0, 1800, 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
        drop(conn);

        void_payment_with_adjustment(
            &db,
            "pay-void-adjustment-staff",
            "Operator correction",
            Some("STF0008"),
            Some(staff_shift_id),
        )
        .unwrap();

        let conn = db.conn.lock().unwrap();
        let (stored_staff_id, stored_staff_shift_id): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT staff_id, staff_shift_id
                 FROM payment_adjustments
                 WHERE payment_id = 'pay-void-adjustment-staff'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_staff_id.as_deref(), Some(database_staff_id));
        assert_eq!(stored_staff_shift_id.as_deref(), Some(staff_shift_id));

        let queued_payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payment_adjustments'
                   AND record_id IN (
                     SELECT id FROM payment_adjustments WHERE payment_id = 'pay-void-adjustment-staff'
                   )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parsed_payload: Value = serde_json::from_str(&queued_payload).unwrap();
        assert_eq!(parsed_payload["staffId"], database_staff_id);
        assert_eq!(parsed_payload["staffShiftId"], staff_shift_id);
    }

    #[test]
    fn test_refund_omits_invalid_staff_identifiers_from_sync_payload() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let pay_id = seed_order_and_payment(&db, "ord-invalid-adjustment-staff", 30.0);

        let payload = serde_json::json!({
            "paymentId": pay_id,
            "amount": 10.0,
            "reason": "Operator correction",
            "staffId": "STF0008",
            "staffShiftId": "shift-not-a-uuid",
        });
        refund_payment(&db, &payload).unwrap();

        let conn = db.conn.lock().unwrap();
        let stored_staff_id: Option<String> = conn
            .query_row(
                "SELECT staff_id FROM payment_adjustments WHERE payment_id = ?1",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_staff_id, None);

        let queued_payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payment_adjustments'
                   AND record_id IN (
                     SELECT id FROM payment_adjustments WHERE payment_id = ?1
                   )",
                params![pay_id],
                |row| row.get(0),
            )
            .unwrap();
        let parsed_payload: Value = serde_json::from_str(&queued_payload).unwrap();
        assert!(parsed_payload.get("staffId").is_none());
        assert!(parsed_payload.get("staffShiftId").is_none());
    }
}
