//! Payment management for The Small POS.
//!
//! Implements offline-first payment recording, voiding, querying, and
//! receipt preview generation. Payments are stored in `order_payments`
//! and enqueued for sync to the admin dashboard via `/api/pos/payments`.

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::commands::gift_cards::{self, OriginalGiftSplit};
use crate::db::DbState;
use crate::money::Cents;
use crate::{
    business_day, order_ownership, payment_integrity, print, printers, receipt_renderer,
    resolve_order_id, shifts,
};

/// Prefix on the error a drawer-tender collection gets when the platform is
/// holding the money (see the guard in [`record_payment_in_connection`]).
///
/// Callers and the renderer match on this to show the operator «the platform
/// already has this money» instead of a generic payment failure. It is a
/// refusal, not a transient error: retrying cannot make the money appear in
/// this till.
pub const PLATFORM_HELD_COLLECTION_ERROR: &str = "PLATFORM_HELD_NOT_COLLECTABLE";

fn load_payment_items_for_payment(
    conn: &rusqlite::Connection,
    payment_id: &str,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            // W4b: read item_amount_cents with COALESCE fallback to
            // CAST(ROUND(item_amount * 100)) for any pre-W4c row that
            // still has NULL cents. Shim removed in 4e.
            "SELECT item_index, item_name, item_quantity,
                    COALESCE(item_amount_cents, CAST(ROUND(item_amount * 100) AS INTEGER), 0),
                    created_at, order_item_id
             FROM payment_items
             WHERE payment_id = ?1
             ORDER BY item_index ASC, created_at ASC",
        )
        .map_err(|e| format!("prepare payment_items lookup: {e}"))?;

    let rows = stmt
        .query_map(params![payment_id], |row| {
            // W4d-i: emit BOTH `itemAmount` (legacy float, what
            // admin-dashboard reads) AND `item_amount_cents` (new
            // integer). 4d-cleanup removes the float key after admin
            // switches to cents.
            let item_amount_cents = row.get::<_, i64>(3)?;
            let mut item = serde_json::json!({
                "itemIndex": row.get::<_, i32>(0)?,
                "itemName": row.get::<_, String>(1)?,
                "itemQuantity": row.get::<_, i32>(2)?,
                "itemAmount": Cents::new(item_amount_cents).to_f64_dp2(),
                "item_amount_cents": item_amount_cents,
                "createdAt": row.get::<_, String>(4)?,
            });
            if let Some(id) = row.get::<_, Option<String>>(5)? {
                item["order_item_id"] = Value::String(id);
            }
            Ok(item)
        })
        .map_err(|e| format!("query payment_items lookup: {e}"))?;

    let mut items = Vec::new();
    for row in rows {
        match row {
            Ok(item) => items.push(item),
            Err(e) => warn!("skipping malformed payment_items lookup row: {e}"),
        }
    }

    Ok(items)
}

fn load_edit_settlement_refund_proof_for_payment(
    conn: &rusqlite::Connection,
    payment_id: &str,
    order_id: &str,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, payment_id, order_id,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    refund_method, cash_handler, adjustment_context, idempotency_key
             FROM payment_adjustments
             WHERE payment_id = ?1
               AND order_id = ?2
               AND adjustment_type = 'refund'
               AND COALESCE(adjustment_context, '') = 'edit_settlement'
               AND COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0) > 0
               AND sync_state IN ('waiting_parent', 'pending', 'syncing', 'failed')
             ORDER BY created_at ASC, id ASC",
        )
        .map_err(|e| format!("prepare settlement refund proof lookup: {e}"))?;

    let rows = stmt
        .query_map(params![payment_id, order_id], |row| {
            let adjustment_id: String = row.get(0)?;
            let payment_id: String = row.get(1)?;
            let order_id: String = row.get(2)?;
            let amount_cents: i64 = row.get(3)?;
            let refund_method: Option<String> = row.get(4)?;
            let cash_handler: Option<String> = row.get(5)?;
            let adjustment_context: Option<String> = row.get(6)?;
            let idempotency_key: Option<String> = row.get(7)?;
            let stable_idempotency_key = idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("adjustment:{adjustment_id}"));
            Ok(serde_json::json!({
                "adjustment_id": adjustment_id.clone(),
                "adjustmentId": adjustment_id,
                "payment_id": payment_id.clone(),
                "paymentId": payment_id.clone(),
                "local_payment_id": payment_id,
                "order_id": order_id.clone(),
                "orderId": order_id.clone(),
                "client_order_id": order_id.clone(),
                "clientOrderId": order_id.clone(),
                "local_order_id": order_id,
                "adjustment_type": "refund",
                "adjustmentType": "refund",
                "adjustment_context": adjustment_context.unwrap_or_else(|| "edit_settlement".to_string()),
                "adjustmentContext": "edit_settlement",
                "amount": Cents::new(amount_cents).to_f64_dp2(),
                "amount_cents": amount_cents,
                "idempotency_key": stable_idempotency_key.clone(),
                "idempotencyKey": stable_idempotency_key,
                "refund_method": refund_method.clone(),
                "refundMethod": refund_method,
                "cash_handler": cash_handler.clone(),
                "cashHandler": cash_handler,
            }))
        })
        .map_err(|e| format!("query settlement refund proof rows: {e}"))?;

    let mut adjustments = Vec::new();
    for row in rows {
        match row {
            Ok(adjustment) => adjustments.push(adjustment),
            Err(e) => warn!("skipping malformed settlement refund proof row: {e}"),
        }
    }

    Ok(adjustments)
}

#[derive(Clone, Debug)]
struct HistoricalPaymentRepairContext {
    shift_id: String,
    staff_id: String,
    shift_status: String,
    recorded_at: String,
}

impl HistoricalPaymentRepairContext {
    fn recounts_collections(&self, conn: &Connection) -> Result<bool, String> {
        Ok(self.shift_status == "closed"
            && shifts::gift_opening_key_for_shift(conn, &self.shift_id)?.is_none())
    }
}

fn load_shift_role_status_and_staff(
    conn: &Connection,
    shift_id: &str,
) -> Result<Option<(String, String, String)>, String> {
    conn.query_row(
        "SELECT role_type, staff_id, status
         FROM staff_shifts
         WHERE id = ?1
         LIMIT 1",
        params![shift_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )
    .optional()
    .map_err(crate::edit_settlement_recovery::storage_error)
}

fn blocker_is_resolvable_from_z_report(
    blocker: &payment_integrity::UnsettledPaymentBlocker,
) -> bool {
    blocker.reason_code != "unsupported_payment_method"
}

fn build_payment_blocker_failure(
    error: impl Into<String>,
    blockers: &[payment_integrity::UnsettledPaymentBlocker],
) -> Value {
    let message = error.into();
    serde_json::json!({
        "success": false,
        "errorCode": payment_integrity::UNSETTLED_PAYMENT_BLOCKER_ERROR_CODE,
        "error": message,
        "message": message,
        "blockers": blockers,
    })
}

fn resolve_historical_cashier_repair_context(
    conn: &Connection,
    order_id: &str,
) -> Result<HistoricalPaymentRepairContext, String> {
    let (branch_id, order_type, order_staff_shift_id): (String, String, Option<String>) = conn
        .query_row(
            "SELECT COALESCE(branch_id, ''),
                    COALESCE(order_type, 'dine-in'),
                    staff_shift_id
             FROM orders
             WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| format!("load order context for payment repair: {e}"))?;

    let recorded_at = business_day::resolve_order_financial_effective_at(conn, order_id)?;

    let delivery_driver_owned = if order_type.eq_ignore_ascii_case("delivery") {
        order_staff_shift_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|driver_shift_id| {
                load_shift_role_status_and_staff(conn, driver_shift_id).map(|shift| {
                    shift
                        .map(|(role_type, _, _)| role_type == "driver")
                        .unwrap_or(false)
                })
            })
            .transpose()?
            .unwrap_or(false)
    } else {
        false
    };

    if let Some(shift_id) = order_staff_shift_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some((role_type, staff_id, shift_status)) =
            load_shift_role_status_and_staff(conn, shift_id)?
        {
            if matches!(role_type.as_str(), "cashier" | "manager")
                && business_day::shift_contains_timestamp(conn, shift_id, &recorded_at)?
            {
                return Ok(HistoricalPaymentRepairContext {
                    shift_id: shift_id.to_string(),
                    staff_id,
                    shift_status,
                    recorded_at,
                });
            }
        }
    }

    if branch_id.trim().is_empty() {
        return Err(
            "No historical cashier drawer was found for this blocked order. Reopen the order or ask support to repair it."
                .to_string(),
        );
    }

    let Some((shift_id, staff_id)) =
        business_day::find_cashier_owner_for_timestamp(conn, &branch_id, &recorded_at)?
    else {
        if delivery_driver_owned {
            return Err(
                "This blocked delivery order is attached to a driver shift, and no cashier drawer covered the original financial timestamp."
                    .to_string(),
            );
        }
        return Err(
            "No historical cashier drawer was found for this blocked order. Reopen the order or ask support to repair it."
                .to_string(),
        );
    };

    let Some((role_type, _, shift_status)) = load_shift_role_status_and_staff(conn, &shift_id)?
    else {
        return Err(format!(
            "Historical cashier shift {shift_id} is missing and cannot receive the repaired payment"
        ));
    };

    if role_type != "cashier" && role_type != "manager" {
        if delivery_driver_owned {
            return Err(
                "This blocked delivery order is attached to a driver shift, and the historical owner is not a cashier drawer."
                    .to_string(),
            );
        }
        return Err(
            "The original business-day owner is not a cashier drawer, so this blocker cannot be repaired automatically from Z-report."
                .to_string(),
        );
    }

    Ok(HistoricalPaymentRepairContext {
        shift_id,
        staff_id,
        shift_status,
        recorded_at,
    })
}

fn resolve_checkout_cashier_repair_context(
    conn: &Connection,
    order_id: &str,
    shift_id: &str,
    requested_staff_id: Option<String>,
) -> Result<HistoricalPaymentRepairContext, String> {
    let shift_id = shift_id.trim();
    if shift_id.is_empty() {
        return Err("Missing cashier shift for payment repair".to_string());
    }

    let financial_at = business_day::resolve_order_financial_effective_at(conn, order_id)?;
    let order_branch_id: String = conn
        .query_row(
            "SELECT COALESCE(branch_id, '')
             FROM orders
             WHERE id = ?1
             LIMIT 1",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("load order branch for payment repair: {e}"))?;

    let (role_type, shift_staff_id, shift_status, shift_branch_id): (
        String,
        String,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT role_type, staff_id, status, COALESCE(branch_id, '')
             FROM staff_shifts
             WHERE id = ?1
             LIMIT 1",
            params![shift_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|e| format!("load cashier shift for payment repair: {e}"))?
        .ok_or_else(|| format!("Cashier shift {shift_id} was not found"))?;

    if role_type != "cashier" && role_type != "manager" {
        return Err(
            "Payment repair from checkout requires a cashier or manager drawer".to_string(),
        );
    }
    if !order_branch_id.trim().is_empty()
        && !shift_branch_id.trim().is_empty()
        && order_branch_id != shift_branch_id
    {
        return Err("Payment repair shift belongs to a different branch".to_string());
    }

    let staff_id = requested_staff_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or(shift_staff_id);
    let recorded_at = if business_day::shift_contains_timestamp(conn, shift_id, &financial_at)? {
        financial_at
    } else {
        Utc::now().to_rfc3339()
    };

    Ok(HistoricalPaymentRepairContext {
        shift_id: shift_id.to_string(),
        staff_id,
        shift_status,
        recorded_at,
    })
}

#[derive(Clone, Debug)]
struct PaymentItemInput {
    order_item_id: Option<String>,
    item_index: i32,
    item_name: String,
    item_quantity: i32,
    item_amount: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct PaymentRecordInput {
    pub order_id: String,
    pub method: String,
    pub amount: f64,
    pub currency: String,
    pub tip_amount: f64,
    register_card_pending: bool,
    pub cash_received: Option<f64>,
    pub change_given: Option<f64>,
    pub transaction_ref: Option<String>,
    pub idempotency_key: Option<String>,
    pub discount_amount: f64,
    pub payment_origin: String,
    pub terminal_device_id: Option<String>,
    pub table_session_id: Option<String>,
    pub seat_number: Option<i64>,
    pub requested_staff_id: Option<String>,
    pub requested_staff_shift_id: Option<String>,
    pub table_collector_shift_id: Option<String>,
    pub requested_tip_recipient_role: Option<String>,
    pub requested_tip_recipient_staff_id: Option<String>,
    pub requested_tip_recipient_staff_shift_id: Option<String>,
    pub collected_by: Option<String>,
    pub metadata: Option<Value>,
    items: Vec<PaymentItemInput>,
}

impl PaymentRecordInput {
    pub(crate) fn table_allocation(&self) -> Value {
        let items: Vec<_> = self
            .items
            .iter()
            .map(|item| {
                serde_json::json!({
                    "orderItemId": item.order_item_id,
                    "quantity": item.item_quantity,
                    "amountCents": Cents::round_half_even(item.item_amount).as_i64(),
                })
            })
            .collect();
        serde_json::json!({"seatNumber": self.seat_number, "items": items})
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AppliedCanonicalPaymentProvenance {
    pub staff_id: Option<String>,
    pub staff_shift_id: Option<String>,
    pub metadata: Option<Value>,
}

#[derive(Clone, Debug)]
pub(crate) struct PaymentInsertOptions {
    pub payment_id: Option<String>,
    pub remote_payment_id: Option<String>,
    pub sync_status: String,
    pub sync_state: Option<String>,
    pub enqueue_sync: bool,
    pub update_cash_drawer: bool,
    pub mark_order_sync_pending_on_owner_change: bool,
    pub sync_order_owner_with_payment: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    /// Internal pull evidence for a NEW receipt, never a renderer JSON mode.
    pub applied_canonical_provenance: Option<AppliedCanonicalPaymentProvenance>,
    /// Record the payment set aside for review instead of as a collection
    /// (`payment_review`): money that moved but found the order covered.
    pub set_aside: Option<SetAsideInsert>,
    /// A reviewed receipt keeps the original collector, even after checkout.
    pub reviewed_collector: Option<(Option<String>, Option<String>)>,
    /// Internal platform bookkeeping, never deserialized from renderer input.
    platform_settlement: bool,
}

/// How a payment recorded set aside found its order (see
/// [`PaymentInsertOptions::set_aside`]).
#[derive(Clone, Debug)]
pub(crate) struct SetAsideInsert {
    pub reason: crate::payment_review::SetAsideReason,
    pub amount_due_cents: i64,
    pub order_total_cents: i64,
    pub order_settled_cents: i64,
}

impl PaymentInsertOptions {
    pub(crate) fn local() -> Self {
        Self {
            payment_id: None,
            remote_payment_id: None,
            sync_status: "pending".to_string(),
            sync_state: None,
            enqueue_sync: true,
            update_cash_drawer: true,
            mark_order_sync_pending_on_owner_change: true,
            sync_order_owner_with_payment: true,
            created_at: None,
            updated_at: None,
            applied_canonical_provenance: None,
            set_aside: None,
            reviewed_collector: None,
            platform_settlement: false,
        }
    }

    pub(crate) fn applied(remote_payment_id: Option<String>) -> Self {
        Self {
            payment_id: None,
            remote_payment_id,
            sync_status: "synced".to_string(),
            sync_state: Some("applied".to_string()),
            enqueue_sync: false,
            update_cash_drawer: false,
            mark_order_sync_pending_on_owner_change: false,
            sync_order_owner_with_payment: true,
            created_at: None,
            updated_at: None,
            applied_canonical_provenance: None,
            set_aside: None,
            reviewed_collector: None,
            platform_settlement: false,
        }
    }

    pub(crate) fn applied_canonical(
        remote_payment_id: String,
        provenance: AppliedCanonicalPaymentProvenance,
    ) -> Self {
        Self {
            sync_order_owner_with_payment: false,
            applied_canonical_provenance: Some(provenance),
            ..Self::applied(Some(remote_payment_id))
        }
    }

    /// Money that moved (a card the terminal approved) but found its order
    /// already covered: kept exactly as taken, counted nowhere, never sent,
    /// never touching the drawer, the driver earning or the order's owner.
    pub(crate) fn set_aside(set_aside: SetAsideInsert) -> Self {
        Self {
            payment_id: None,
            remote_payment_id: None,
            sync_status: "synced".to_string(),
            sync_state: Some("applied".to_string()),
            enqueue_sync: false,
            update_cash_drawer: false,
            mark_order_sync_pending_on_owner_change: false,
            sync_order_owner_with_payment: false,
            created_at: None,
            updated_at: None,
            applied_canonical_provenance: None,
            set_aside: Some(set_aside),
            reviewed_collector: None,
            platform_settlement: false,
        }
    }

    fn platform_settlement() -> Self {
        Self {
            platform_settlement: true,
            update_cash_drawer: false,
            sync_order_owner_with_payment: false,
            mark_order_sync_pending_on_owner_change: false,
            ..Self::local()
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RecordedPayment {
    pub payment_id: String,
    pub payment_origin: String,
    pub sync_status: String,
    pub sync_state: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OrderPaymentBalanceSnapshot {
    pub order_total: f64,
    pub net_paid: f64,
    pub outstanding_amount: f64,
    pub completed_payment_count: i64,
    pub ledger_generation: [u8; 32],
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OrderSettlementSnapshot {
    pub order_total: f64,
    pub net_paid: f64,
    pub outstanding_amount: f64,
    pub completed_payments: Vec<Value>,
    pub ledger_generation: [u8; 32],
}

fn parse_payment_items(payload: &Value) -> Vec<PaymentItemInput> {
    payload
        .get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item_val| PaymentItemInput {
                    order_item_id: item_val
                        .get("order_item_id")
                        .or_else(|| item_val.get("orderItemId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(ToString::to_string),
                    item_index: item_val
                        .get("itemIndex")
                        .or_else(|| item_val.get("item_index"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32,
                    item_name: item_val
                        .get("itemName")
                        .or_else(|| item_val.get("item_name"))
                        .or_else(|| item_val.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("Item")
                        .to_string(),
                    item_quantity: item_val
                        .get("itemQuantity")
                        .or_else(|| item_val.get("item_quantity"))
                        .or_else(|| item_val.get("quantity"))
                        .and_then(Value::as_i64)
                        .unwrap_or(1) as i32,
                    item_amount: item_val
                        .get("itemAmount")
                        .or_else(|| item_val.get("item_amount"))
                        .or_else(|| item_val.get("amount"))
                        .and_then(Value::as_f64)
                        .filter(|value| value.is_finite())
                        .unwrap_or(0.0),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_payment_items_json(items: &[PaymentItemInput]) -> Option<Value> {
    if items.is_empty() {
        return None;
    }

    Some(Value::Array(
        items
            .iter()
            .map(|item| {
                let mut value = serde_json::json!({
                    "itemIndex": item.item_index,
                    "itemName": item.item_name,
                    "itemQuantity": item.item_quantity,
                    "itemAmount": item.item_amount,
                });
                if let Some(id) = &item.order_item_id {
                    value["order_item_id"] = Value::String(id.clone());
                }
                value
            })
            .collect(),
    ))
}

/// The keys a manual card keeps on its payment for the admin's read-time review
/// (founder 01/11/2026, «Ναι, και offline»; Android `manualCardAdmissionMetadata`).
const MANUAL_CARD_ADMISSION_KEYS: [&str; 3] =
    ["payment_origin", "admission_basis", "admission_checked_at"];

/// A manual card's admission: how the till admitted it (`live`, or `cached`:
/// the last known server answer, offline) and when that answer was read, with
/// its origin. None for any other payment, or without a well-formed admission.
/// Only these keys are kept from the renderer: the row's metadata is read by
/// the platform-settlement and review predicates, which a renderer value must
/// never reach.
pub(crate) fn manual_card_admission_metadata(input: &PaymentRecordInput) -> Option<Value> {
    if input.method != "card" || input.payment_origin != "manual" {
        return None;
    }
    let supplied = input.metadata.as_ref()?.as_object()?;
    let basis = supplied
        .get("admission_basis")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|basis| matches!(*basis, "live" | "cached"))?;
    let checked_at = supplied
        .get("admission_checked_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())?;
    Some(serde_json::json!({
        "payment_origin": "manual",
        "admission_basis": basis,
        "admission_checked_at": checked_at,
    }))
}

/// The admission a manual card row kept, for a sync payload rebuilt from the row.
fn stored_manual_card_admission(raw: Option<&str>) -> Option<Value> {
    let stored = serde_json::from_str::<Value>(raw?).ok()?;
    stored.get("admission_basis").and_then(Value::as_str)?;
    let kept: serde_json::Map<String, Value> = MANUAL_CARD_ADMISSION_KEYS
        .iter()
        .filter_map(|key| {
            stored
                .get(*key)
                .filter(|value| value.is_string())
                .map(|value| (key.to_string(), value.clone()))
        })
        .collect();
    Some(Value::Object(kept))
}

fn normalize_local_payment_origin(requested: &str, method: &str) -> String {
    match requested.trim().to_ascii_lowercase().as_str() {
        "terminal" if method == "card" => "terminal".to_string(),
        "manual_recovery" => "manual_recovery".to_string(),
        "sync_reconstructed" => "sync_reconstructed".to_string(),
        _ => "manual".to_string(),
    }
}

fn normalize_collected_by(value: Option<String>) -> Option<String> {
    match value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("cashier_drawer") => Some("cashier_drawer".to_string()),
        Some("driver_shift") => Some("driver_shift".to_string()),
        _ => None,
    }
}

pub(crate) fn normalize_external_payment_method(method: &str) -> Option<String> {
    match method.trim().to_ascii_lowercase().as_str() {
        "cash" => Some("cash".to_string()),
        "card" => Some("card".to_string()),
        "twint" => Some("twint".to_string()),
        "room_charge" | "room-charge" => Some("room_charge".to_string()),
        "other" | "online" | "digital_wallet" | "digital-wallet" | "wallet" | "split" | "mixed"
        | "pending" => Some("other".to_string()),
        _ => None,
    }
}

pub(crate) fn payload_collects_outstanding_balance(payload: &Value) -> bool {
    payload
        .get("collectOutstandingBalance")
        .or_else(|| payload.get("collect_outstanding_balance"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Replace renderer-supplied money with the current native balance before a
/// missing-payment collection enters fiscal checkout or local persistence.
/// Cash tender is still operator supplied, but its change is recalculated from
/// integer cents so stale renderer totals cannot leak into the ledger.
pub(crate) fn prepare_outstanding_collection_payload(
    payload: &mut Value,
    snapshot: OrderPaymentBalanceSnapshot,
) -> Result<(), String> {
    let method = str_field(payload, "method")
        .map(|value| value.trim().to_ascii_lowercase())
        .ok_or("Missing method")?;
    if !matches!(method.as_str(), "cash" | "card" | "twint") {
        return Err("Outstanding balance collection requires cash or card".to_string());
    }

    let outstanding_cents = Cents::round_half_even(snapshot.outstanding_amount).as_i64();
    if outstanding_cents <= 0 {
        return Err("Order has no outstanding balance to collect".to_string());
    }
    // The receipt collects exactly the outstanding balance. A tip the screen
    // carries here is the checkout's own tip, which the order total already
    // contains (tip-inclusive rule, `load_principal_paid_for_order`), so it
    // is recorded inside this amount, never charged on top of it: the
    // Outstanding modal shows and the TWINT QR asks for the outstanding
    // balance alone. Symptom before (1.4.122–1.4.123): a tipped split closed
    // unpaid charged the tip twice in cash or card, and its TWINT receipt
    // never saved (TWINT_RECEIPT_OUTSTANDING_AMOUNT_CHANGED). The ledger
    // write keeps only the part of the tip still inside the order's tip
    // (`record_payment_with_expected_balance`).
    let tip_cents = Cents::round_half_even(
        num_field(payload, "tipAmount")
            .or_else(|| num_field(payload, "tip_amount"))
            .unwrap_or(0.0)
            .max(0.0),
    )
    .as_i64()
    .min(outstanding_cents);
    let gross_cents = outstanding_cents;
    let outstanding_amount = Cents::new(gross_cents).to_f64_dp2();
    if method == "twint"
        && payload
            .get("amount")
            .and_then(Value::as_f64)
            .map(|amount| Cents::round_half_even(amount).as_i64())
            != Some(gross_cents)
    {
        return Err("TWINT_RECEIPT_OUTSTANDING_AMOUNT_CHANGED".into());
    }
    let payment = payload.as_object_mut().ok_or("Invalid payment payload")?;
    payment.insert("amount".to_string(), serde_json::json!(outstanding_amount));
    for key in ["tipAmount", "tip_amount"] {
        if payment.contains_key(key) {
            payment.insert(
                key.to_string(),
                serde_json::json!(Cents::new(tip_cents).to_f64_dp2()),
            );
        }
    }

    if method == "cash" {
        let cash_received = payment
            .get("cashReceived")
            .or_else(|| payment.get("cash_received"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .ok_or("Missing cashReceived for outstanding cash collection")?;
        let cash_received_cents = Cents::round_half_even(cash_received).as_i64();
        if cash_received_cents < gross_cents {
            return Err(format!(
                "Cash received {:.2} is below outstanding balance {:.2}",
                Cents::new(cash_received_cents).to_f64_dp2(),
                outstanding_amount,
            ));
        }
        payment.insert(
            "cashReceived".to_string(),
            serde_json::json!(Cents::new(cash_received_cents).to_f64_dp2()),
        );
        payment.insert(
            "changeGiven".to_string(),
            serde_json::json!(Cents::new(cash_received_cents - gross_cents).to_f64_dp2()),
        );
    } else {
        payment.remove("cashReceived");
        payment.remove("cash_received");
        payment.remove("changeGiven");
        payment.remove("change_given");
        payment.remove("change");
    }

    Ok(())
}

/// Method of canonical gift card payments. The server's atomic redemption is
/// the only writer; this terminal mirrors those rows as applied, and a
/// renderer payload can never record one (`build_payment_record_input`
/// rejects the method).
pub(crate) const GIFT_CARD_METHOD: &str = "gift_card";
pub(crate) const GIFT_CARD_REVERSAL_UNSUPPORTED: &str = "GIFT_CARD_REVERSAL_UNSUPPORTED: Gift card payments cannot be refunded or voided on the POS yet. Nothing was changed; ask a manager to settle it with the customer.";
pub(crate) const GIFT_CARD_PAYMENT_IMMUTABLE: &str = "GIFT_CARD_PAYMENT_IMMUTABLE: A gift card payment cannot be changed to another payment method. Nothing was changed.";

/// Insert input for a canonical server payment mirrored as applied. Gift card
/// rows keep their own method; every other method follows
/// `build_payment_record_input`.
pub(crate) fn build_applied_canonical_payment_record_input(
    payload: &Value,
) -> Result<PaymentRecordInput, String> {
    let is_gift = str_field(payload, "method")
        .is_some_and(|method| method.trim().eq_ignore_ascii_case(GIFT_CARD_METHOD));
    if !is_gift {
        return build_payment_record_input(payload);
    }
    let mut stand_in = payload.clone();
    if let Some(fields) = stand_in.as_object_mut() {
        fields.insert("method".to_string(), Value::String("other".to_string()));
    }
    let mut input = build_payment_record_input(&stand_in)?;
    input.method = GIFT_CARD_METHOD.to_string();
    Ok(input)
}

pub(crate) fn build_payment_record_input(payload: &Value) -> Result<PaymentRecordInput, String> {
    let order_id = str_field(payload, "orderId")
        .or_else(|| str_field(payload, "order_id"))
        .ok_or("PAYMENT_INVALID_REQUEST")?;
    let raw_method = str_field(payload, "method").ok_or("PAYMENT_INVALID_REQUEST")?;
    let method = match raw_method.trim().to_ascii_lowercase().as_str() {
        "cash" => "cash".to_string(),
        "card" => "card".to_string(),
        "twint" => "twint".to_string(),
        "other" => "other".to_string(),
        "room_charge" | "room-charge" => "room_charge".to_string(),
        _ => {
            return Err("PAYMENT_INVALID_REQUEST".into());
        }
    };
    let amount = num_field(payload, "amount").ok_or("PAYMENT_INVALID_REQUEST")?;
    if amount <= 0.0 {
        return Err("PAYMENT_INVALID_REQUEST".into());
    }
    let tip_amount = num_field(payload, "tipAmount")
        .or_else(|| num_field(payload, "tip_amount"))
        .unwrap_or(0.0)
        .max(0.0);
    // Outstanding collection replaces the provisional UI amount with the due
    // balance, its tip inside it, before persistence or dispatch. Its final
    // coverage guard still validates the prepared receipt.
    if !payload_collects_outstanding_balance(payload)
        && Cents::round_half_even(tip_amount).as_i64() > Cents::round_half_even(amount).as_i64()
    {
        return Err("PAYMENT_INVALID_REQUEST".into());
    }
    let requested_tip_recipient_role = str_field(payload, "tipRecipientRole")
        .or_else(|| str_field(payload, "tip_recipient_role"))
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    if let Some(role) = requested_tip_recipient_role.as_deref() {
        if !matches!(role, "waiter" | "cashier" | "driver" | "staff") {
            return Err("PAYMENT_INVALID_REQUEST".into());
        }
    }

    let cash_received =
        num_field(payload, "cashReceived").or_else(|| num_field(payload, "cash_received"));
    let change_given = num_field(payload, "changeGiven")
        .or_else(|| num_field(payload, "change_given"))
        .or_else(|| num_field(payload, "change"));
    let transaction_ref = str_field(payload, "transactionRef")
        .or_else(|| str_field(payload, "transaction_ref"))
        .or_else(|| str_field(payload, "transactionId"))
        .or_else(|| str_field(payload, "transaction_id"));
    let idempotency_key = str_field(payload, "idempotencyKey")
        .or_else(|| str_field(payload, "idempotency_key"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let discount_amount = num_field(payload, "discountAmount")
        .or_else(|| num_field(payload, "discount_amount"))
        .unwrap_or(0.0)
        .max(0.0);
    let terminal_approved = payload
        .get("terminalApproved")
        .or_else(|| payload.get("terminal_approved"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let requested_payment_origin = str_field(payload, "paymentOrigin")
        .or_else(|| str_field(payload, "payment_origin"))
        .unwrap_or_else(|| {
            if terminal_approved {
                "terminal".to_string()
            } else {
                "manual".to_string()
            }
        });
    let payment_origin = normalize_local_payment_origin(&requested_payment_origin, &method);
    let terminal_device_id = if payment_origin == "terminal" {
        str_field(payload, "terminalDeviceId")
            .or_else(|| str_field(payload, "terminal_device_id"))
            .or_else(|| str_field(payload, "deviceId"))
            .or_else(|| str_field(payload, "device_id"))
    } else {
        None
    };
    let collected_by = normalize_collected_by(
        str_field(payload, "collectedBy")
            .or_else(|| str_field(payload, "collected_by"))
            .or_else(|| str_field(payload, "cashHandler"))
            .or_else(|| str_field(payload, "cash_handler")),
    );

    Ok(PaymentRecordInput {
        order_id,
        method,
        amount,
        currency: str_field(payload, "currency").unwrap_or_default(),
        tip_amount,
        cash_received,
        change_given,
        transaction_ref,
        idempotency_key,
        discount_amount,
        payment_origin,
        terminal_device_id,
        table_session_id: str_field(payload, "tableSessionId")
            .or_else(|| str_field(payload, "table_session_id")),
        seat_number: payload
            .get("seatNumber")
            .or_else(|| payload.get("seat_number"))
            .and_then(Value::as_i64)
            .filter(|value| *value > 0),
        requested_staff_id: str_field(payload, "staffId")
            .or_else(|| str_field(payload, "staff_id")),
        requested_staff_shift_id: str_field(payload, "staffShiftId")
            .or_else(|| str_field(payload, "staff_shift_id")),
        table_collector_shift_id: str_field(payload, "tableCollectorShiftId")
            .or_else(|| str_field(payload, "tipCollectorShiftId")),
        requested_tip_recipient_role,
        requested_tip_recipient_staff_id: str_field(payload, "tipRecipientStaffId")
            .or_else(|| str_field(payload, "tip_recipient_staff_id")),
        requested_tip_recipient_staff_shift_id: str_field(payload, "tipRecipientStaffShiftId")
            .or_else(|| str_field(payload, "tip_recipient_staff_shift_id")),
        collected_by,
        metadata: payload
            .get("metadata")
            .filter(|value| value.is_object())
            .cloned(),
        register_card_pending: payload["registerCardPending"] == true,
        items: parse_payment_items(payload),
    })
}

/// SQL predicate over an `order_payments` row aliased `alias`: a placeholder
/// 1.4.119 invented from a pulled order's own label and total
/// (`payment_origin = 'sync_reconstructed'` with no server payment id). Such
/// a row records no money anyone saw; it only hid a missing record. It is
/// never counted as coverage, net paid or drawer money (founder rule
/// 30/09/2026: no order is registered paid without its payment record), and
/// it is never deleted here: the ledger restore adopts it with the server's
/// real payment, which gives it a `remote_payment_id`. A real server payment
/// mirrored here also carries `sync_reconstructed`, always WITH its id.
pub(crate) fn placeholder_payment_sql(alias: &str) -> String {
    format!(
        "(COALESCE({alias}.payment_origin, '') = 'sync_reconstructed' \
          AND TRIM(COALESCE({alias}.remote_payment_id, '')) = '')"
    )
}

/// Refusal of a refund or void of a [`placeholder_payment_sql`] row (item
/// D3, round 2 review): it records no money, so nothing is paid out or taken
/// back against it; the server ledger restore adopts or replaces it.
pub(crate) const PLACEHOLDER_PAYMENT_NOT_MONEY_ERROR: &str = "PAYMENT_PLACEHOLDER_NOT_MONEY: this payment row records no money (the till guessed it from the order's label). It cannot be refunded or voided. Restore the order's payments from the server (Sync Now).";

/// Is this payment row a [`placeholder_payment_sql`] placeholder?
pub(crate) fn payment_is_placeholder(conn: &Connection, payment_id: &str) -> Result<bool, String> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM order_payments op WHERE op.id = ?1 AND {})",
            placeholder_payment_sql("op")
        ),
        params![payment_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("read whether payment {payment_id} is a placeholder: {e}"))
}

/// SQL predicate: a completed row that counts as money (completed, and not a
/// [`placeholder_payment_sql`] placeholder).
pub(crate) fn counted_completed_payment_sql(alias: &str) -> String {
    format!(
        "({alias}.status = 'completed' AND NOT {})",
        placeholder_payment_sql(alias)
    )
}

/// Only the canonical importer writes this financial status. Keep the original
/// receipt status for this till's custody/Z; financial readers exclude final
/// canonical returns just as master excludes locally voided/refunded rows.
/// Minimal fiscal/legacy schemas have no metadata column and use master SQL.
pub(crate) fn counted_financial_payment_sql(
    conn: &Connection,
    alias: &str,
) -> Result<String, String> {
    let counted = counted_completed_payment_sql(alias);
    if !crate::db::column_exists(conn, "order_payments", "metadata")? {
        return Ok(counted);
    }
    Ok(format!("({counted} AND ({alias}.method = 'gift_card' OR COALESCE(CASE WHEN json_valid({alias}.metadata)
        THEN json_extract({alias}.metadata,'$.canonical_return_status') END,'') NOT IN ('voided','refunded')))"))
}

pub(crate) fn canonical_return_status(
    conn: &Connection,
    payment_id: &str,
) -> Result<Option<String>, String> {
    if !crate::db::column_exists(conn, "order_payments", "metadata")? {
        return Ok(None);
    }
    let status:Option<String> = conn.query_row(
        "SELECT CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.canonical_return_status') END FROM order_payments WHERE id=?1",
        [payment_id], |r| r.get(0),
    ).optional().map_err(|e| format!("read imported return status: {e}"))?.flatten();
    Ok(status.filter(|s| matches!(s.as_str(), "voided" | "refunded")))
}

/// Financial consumers that also read refunded receipt history need the
/// canonical status, without changing the stored status used by custody.
pub(crate) fn financial_payment_status_sql(
    conn: &Connection,
    alias: &str,
) -> Result<String, String> {
    if !crate::db::column_exists(conn, "order_payments", "metadata")? {
        return Ok(format!("{alias}.status"));
    }
    let canonical = format!("CASE WHEN json_valid({alias}.metadata) THEN json_extract({alias}.metadata,'$.canonical_return_status') END");
    Ok(format!(
        "CASE WHEN {alias}.status='completed' AND {alias}.method <> 'gift_card'
        AND ({canonical}) IN ('voided','refunded') THEN ({canonical}) ELSE {alias}.status END"
    ))
}

/// SQL predicate: the server already holds this row (it answered with its id,
/// or the row was mirrored from it). An unsynced row is money this till took
/// that the server has not recorded yet.
pub(crate) fn server_held_payment_sql(alias: &str) -> String {
    format!(
        "(COALESCE({alias}.sync_state, '') = 'applied' \
          OR TRIM(COALESCE({alias}.remote_payment_id, '')) <> '')"
    )
}

/// Orders with a placeholder row whose one-shot ledger restore (requested by
/// migration v92 in `metadata.placeholder_ledger_restore.requested_at`) has
/// not run yet. Orders never tried come first, then the one whose last
/// failure is oldest ([`mark_placeholder_ledger_restore_failed`]): an order
/// whose restore always fails goes to the back of the line, never ahead of
/// every other (round 2 review, 01/10/2026: a fixed order let one failing
/// order block every later restore).
pub(crate) fn orders_awaiting_placeholder_ledger_restore(
    conn: &Connection,
    limit: i64,
) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT op.order_id
             FROM order_payments op
             JOIN orders o ON o.id = op.order_id
             WHERE {placeholder}
               AND op.status = 'completed'
               AND (CASE WHEN json_valid(op.metadata)
                         THEN json_extract(op.metadata, '$.placeholder_ledger_restore.requested_at')
                    END) IS NOT NULL
               AND (CASE WHEN json_valid(op.metadata)
                         THEN json_extract(op.metadata, '$.placeholder_ledger_restore.restored_at')
                    END) IS NULL
               AND lower(trim(COALESCE(o.order_context, ''))) <> 'repair_settlement'
             GROUP BY op.order_id
             ORDER BY MAX(CASE WHEN json_valid(op.metadata)
                               THEN json_extract(op.metadata, '$.placeholder_ledger_restore.last_failed_at')
                          END) IS NOT NULL,
                      MAX(CASE WHEN json_valid(op.metadata)
                               THEN json_extract(op.metadata, '$.placeholder_ledger_restore.last_failed_at')
                          END),
                      op.order_id
             LIMIT ?1",
            placeholder = placeholder_payment_sql("op")
        ))
        .map_err(|e| format!("prepare placeholder ledger restore scan: {e}"))?;
    let rows = statement
        .query_map(params![limit.max(1)], |row| row.get::<_, String>(0))
        .map_err(|e| format!("query placeholder ledger restore scan: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read placeholder ledger restore scan: {e}"))
}

/// Stamp the order's pending placeholder restore: this pass could not mirror
/// its server ledger. The order goes to the back of the line
/// ([`orders_awaiting_placeholder_ledger_restore`]) and is tried again later.
pub(crate) fn mark_placeholder_ledger_restore_failed(
    conn: &Connection,
    order_id: &str,
    failed_at: &str,
) -> Result<usize, String> {
    conn.execute(
        "UPDATE order_payments
         SET metadata = json_set(
                 CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END,
                 '$.placeholder_ledger_restore.last_failed_at',
                 ?1
             )
         WHERE order_id = ?2
           AND (CASE WHEN json_valid(metadata)
                     THEN json_extract(metadata, '$.placeholder_ledger_restore.requested_at')
                END) IS NOT NULL
           AND (CASE WHEN json_valid(metadata)
                     THEN json_extract(metadata, '$.placeholder_ledger_restore.restored_at')
                END) IS NULL",
        params![failed_at, order_id],
    )
    .map_err(|e| format!("stamp placeholder ledger restore failure: {e}"))
}

/// Stamp the order's placeholder rows: its server ledger was mirrored. A
/// placeholder the server adopted has a server id by now and is no longer
/// one; the rest keep their row, uncounted.
pub(crate) fn mark_placeholder_ledger_restored(
    conn: &Connection,
    order_id: &str,
    restored_at: &str,
) -> Result<usize, String> {
    conn.execute(
        "UPDATE order_payments
         SET metadata = json_set(
                 CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END,
                 '$.placeholder_ledger_restore.restored_at',
                 ?1
             )
         WHERE order_id = ?2
           AND (CASE WHEN json_valid(metadata)
                     THEN json_extract(metadata, '$.placeholder_ledger_restore.requested_at')
                END) IS NOT NULL
           AND (CASE WHEN json_valid(metadata)
                     THEN json_extract(metadata, '$.placeholder_ledger_restore.restored_at')
                END) IS NULL",
        params![restored_at, order_id],
    )
    .map_err(|e| format!("stamp placeholder ledger restore: {e}"))
}

pub(crate) fn load_net_paid_for_order(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<f64, String> {
    load_net_paid_cents_matching(
        conn,
        order_id,
        &counted_financial_payment_sql(conn, "op")?,
        false,
    )
    .map(|cents| Cents::new(cents).to_f64_dp2())
}

/// What the order's counted receipts cover, after effective refunds, under
/// the tip-inclusive rule (06/10/2026; shared `tipInclusiveCoveredCents`,
/// admin `summarizeCanonicalPayments`, Android `principalCoveredCentsOfRowSql`
/// and the SQL guards apply the same one):
///
///   covered = Σ max(gross − reversed − tip, 0)
///           + min(Σ min(tip, max(gross − reversed, 0)), order tip)
///
/// where the order tip is `orders.tip_amount`, the tip the total already
/// contains ([`load_order_tip_inside_total_cents`]). A receipt's principal
/// always covers the order; its own tip covers only the tip inside the total.
/// A desktop checkout puts the chosen tip in `orders.total_amount` and on its
/// receipt, so one 22.00 receipt (tip 2.00) pays a 22.00 order. Table checks
/// keep the order tip at 0, so their tips stay receipt money on top of the
/// check, and a refund comes off a receipt's principal before its tip.
/// Symptom before (1.4.122–1.4.123): every tipped checkout read as
/// `partially_paid`, the Z asked for the tip again as "Record the remaining
/// cash payment" and the paid-order edit asked to collect it once more.
/// Gross received-money readers remain separate for reporting and cancellation.
pub(crate) fn load_principal_paid_for_order(
    conn: &Connection,
    order_id: &str,
) -> Result<f64, String> {
    load_net_paid_cents_matching(
        conn,
        order_id,
        &counted_financial_payment_sql(conn, "op")?,
        true,
    )
    .map(|cents| Cents::new(cents).to_f64_dp2())
}

/// `orders.tip_amount`, the tip the order total already contains, in cents:
/// never below zero nor above the total. 0 for an order this till does not
/// hold. Read the way the total is read (cents first, REAL fallback).
pub(crate) fn load_order_tip_inside_total_cents(
    conn: &Connection,
    order_id: &str,
) -> Result<i64, String> {
    conn.query_row(
        "SELECT MAX(0, MIN(
                    COALESCE(tip_amount_cents, CAST(ROUND(tip_amount * 100) AS INTEGER), 0),
                    COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0)))
           FROM orders
          WHERE id = ?1",
        params![order_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|cents| cents.unwrap_or(0))
    .map_err(crate::edit_settlement_recovery::storage_error)
}

/// How much of the order's own tip ([`load_order_tip_inside_total_cents`]) no
/// counted receipt carries yet, in cents. A new receipt's tip covers the order
/// only up to this; any more of it is receipt money on top.
pub(crate) fn load_order_tip_capacity_cents(
    conn: &Connection,
    order_id: &str,
) -> Result<i64, String> {
    let coverage =
        load_coverage_cents_matching(conn, order_id, &counted_financial_payment_sql(conn, "op")?)?;
    Ok((coverage.order_tip_cents - coverage.retained_tip_cents).max(0))
}

/// SQL predicate over an `order_payments` row aliased `alias`: a delivery
/// platform's settlement, written by the server at ingest
/// (`ensurePlatformSettlementPayment`: method `other`, external id
/// `platform_settlement:{online|cod}:{order}`, key `platform-settle-{order}`,
/// `metadata.platform_settlement`) or by THE-437's
/// [`auto_settle_platform_order`]. Money the platform banks to the store,
/// never money the store took at its till: it never counts for the
/// cancel/decline refusal, the till never voids or refunds it
/// ([`PLATFORM_SETTLEMENT_NOT_REVERSIBLE`]), while it stays the order's
/// payment record (coverage, the paid label, the Z).
///
/// One classifier in both apps (shared rule R1, round 3 review 01/10/2026;
/// Android `platformSettlementRowSql`): the row names a method other than
/// cash or card, AND one of the server's marks says so: the external id
/// (`transaction_ref` here) or the idempotency key starts with
/// `platform_settlement:`, the key starts with `platform-settle-`, or its
/// metadata names `payment_origin = 'platform_settlement'` or carries
/// `platform_settlement`. A cash or card row is always money a till took,
/// whatever its reference says (the Z and the drawer read it so too).
/// Symptom before: desktop matched the prefix on any method, so a cash or
/// card row carrying it let a cancel through that Android refused, and an
/// `other` row marked only by key or metadata was store money here and the
/// platform's on Android. `substr`, not LIKE: `_` is a LIKE wildcard.
/// Always 0 or 1, never NULL (a NULL inside `NOT (...)` drops every row).
pub(crate) fn platform_settlement_row_sql(alias: &str) -> String {
    format!(
        "(COALESCE((LOWER(TRIM(COALESCE({alias}.method, ''))) NOT IN ('cash', 'card', 'twint') \
          AND (LOWER(TRIM(COALESCE({alias}.payment_origin, ''))) = 'platform_settlement' \
               OR substr(COALESCE({alias}.transaction_ref, ''), 1, 20) = 'platform_settlement:' \
               OR substr(COALESCE({alias}.idempotency_key, ''), 1, 20) = 'platform_settlement:' \
               OR substr(COALESCE({alias}.idempotency_key, ''), 1, 16) = 'platform-settle-' \
               OR (CASE WHEN json_valid({alias}.metadata) \
                        THEN COALESCE(json_extract({alias}.metadata, '$.payment_origin'), '') = 'platform_settlement' \
                             OR json_extract({alias}.metadata, '$.platform_settlement') IS NOT NULL \
                        ELSE 0 END) = 1)), 0) = 1)"
    )
}

/// Refusal of a void or refund of a delivery platform's settlement row
/// ([`platform_settlement_row_sql`]; shared rule R1, round 3 review
/// 01/10/2026; Android `PLATFORM_SETTLEMENT_NOT_REVERSIBLE`). The row is the
/// platform's money, mirrored from the server: the till never reverses it,
/// the server decides what becomes of it (a store decline voids it there).
/// Symptom before: the refund screen offered Void and Refund on it, and the
/// adjustment synced to the server against its canonical settlement payment.
pub(crate) const PLATFORM_SETTLEMENT_NOT_REVERSIBLE: &str = "PLATFORM_SETTLEMENT_NOT_REVERSIBLE: the delivery platform's settlement cannot be voided or refunded at the till. The server decides what becomes of it.";

/// Is this payment row a delivery platform's settlement
/// ([`platform_settlement_row_sql`])?
pub(crate) fn payment_is_platform_settlement(
    conn: &Connection,
    payment_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM order_payments op WHERE op.id = ?1 AND {})",
            platform_settlement_row_sql("op")
        ),
        params![payment_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("read whether payment {payment_id} is a platform settlement: {e}"))
}

/// SQL predicate over an `order_payments` row aliased `alias`: a payment the
/// server refused because the delivery platform holds the order's money
/// (`409 PLATFORM_HELD_ORDER`, set aside with reason `platform_held` by
/// [`crate::payment_review::set_aside_platform_held_payment`]). Android
/// `platformHeldSetAsideRowSql`.
pub(crate) fn platform_held_set_aside_row_sql(alias: &str) -> String {
    format!(
        "(COALESCE((CASE WHEN json_valid({alias}.metadata) \
                        THEN json_extract({alias}.metadata, '$.duplicate_review.reason') END) \
                   = 'platform_held', 0) = 1)"
    )
}

/// Is this payment row one the server refused as platform-held money
/// ([`platform_held_set_aside_row_sql`])?
pub(crate) fn payment_is_platform_held_set_aside(
    conn: &Connection,
    payment_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM order_payments op WHERE op.id = ?1 AND {})",
            platform_held_set_aside_row_sql("op")
        ),
        params![payment_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("read whether payment {payment_id} was refused as platform-held: {e}"))
}

/// Did the server refuse a payment of this order because the delivery
/// platform holds its money ([`platform_held_set_aside_row_sql`])? Then the
/// order's money is the platform's, whatever this till's metadata says
/// (shared rule R4, round 3 review 01/10/2026; Android
/// `hasPlatformHeldSetAsideAsync`): no cash, card or gift collection, no
/// "Record the payment", and no "paid but not recorded" cancel refusal.
pub(crate) fn order_has_platform_held_set_aside(conn: &Connection, order_id: &str) -> bool {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM order_payments op WHERE op.order_id = ?1 AND {})",
            platform_held_set_aside_row_sql("op")
        ),
        params![order_id],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

/// Is the order a hotel folio charge (shared rule R6, round 3, 01/10/2026)?
/// The server stamps `payment_method = 'room_charge'` when
/// `folio_charge_order` moves the order onto a guest folio, and this till
/// keeps that as `orders.folio_charged` (v93,
/// [`crate::sync::stamp_remote_folio_charge`]); a completed `room_charge`
/// row says the same. The folio charge is the order's record: such an order
/// is never refused a cancel as paid without a payment record, and its paid
/// label is never withheld from an order write.
pub(crate) fn order_is_folio_charged(conn: &Connection, order_id: &str) -> Result<bool, String> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1 FROM orders o
                  WHERE o.id = ?1 AND COALESCE(o.folio_charged, 0) = 1
             ) OR EXISTS(
                 SELECT 1 FROM order_payments op
                  WHERE op.order_id = ?1
                    AND LOWER(TRIM(COALESCE(op.method, ''))) = 'room_charge'
                    AND {}
             )",
            counted_financial_payment_sql(conn, "op")?
        ),
        params![order_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("read the folio charge of {order_id}: {e}"))
}

/// The completed money the STORE took on the order, net of refunds, in
/// cents: [`load_net_paid_for_order`] without the platform's settlement rows
/// ([`platform_settlement_row_sql`]). What a cancel of a platform order the
/// platform holds is refused for.
pub(crate) fn load_store_taken_net_paid_cents(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<i64, String> {
    let filter = format!(
        "{} AND NOT {}",
        counted_financial_payment_sql(conn, "op")?,
        platform_settlement_row_sql("op")
    );
    load_net_paid_cents_matching(conn, order_id, &filter, false)
}

/// Completed money net of refunds over the rows `row_filter` (an SQL
/// predicate over `op`) selects, in cents: the received money itself, or,
/// with `exclude_tips`, what it covers of the order under the tip-inclusive
/// rule ([`load_principal_paid_for_order`]).
fn load_net_paid_cents_matching(
    conn: &rusqlite::Connection,
    order_id: &str,
    row_filter: &str,
    exclude_tips: bool,
) -> Result<i64, String> {
    let coverage = load_coverage_cents_matching(conn, order_id, row_filter)?;
    Ok(if exclude_tips {
        coverage.covered_cents()
    } else {
        coverage.retained_cents
    })
}

/// One order's counted receipts, in cents, as the coverage rule reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CoverageCents {
    /// Σ max(gross − reversed, 0): received money net of refunds, tips included.
    retained_cents: i64,
    /// Σ max(gross − reversed − tip, 0): each receipt's principal.
    principal_cents: i64,
    /// Σ min(tip, max(gross − reversed, 0)): the tips the receipts still hold.
    retained_tip_cents: i64,
    /// The tip the order total contains ([`load_order_tip_inside_total_cents`]).
    order_tip_cents: i64,
}

impl CoverageCents {
    /// Principal, plus receipt tips up to the tip inside the order total.
    fn covered_cents(&self) -> i64 {
        self.principal_cents + self.retained_tip_cents.min(self.order_tip_cents.max(0))
    }
}

/// Which refunds a coverage read takes off the receipts (Ω12, 22/10/2026).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefundScope {
    /// Every refund: the money the receipts still hold. The balance, the
    /// admission of a new payment, the refundable remainder, cancellation,
    /// the edit math and the Z read this.
    Net,
    /// The order's payment LABEL only: an ordinary receipt loses just its
    /// `edit_settlement` refunds. A customer return (`manual`, an old NULL
    /// context counts as manual) on a receipt that is still `completed` keeps
    /// the sale paid; voided and fully refunded receipts drop out by status as
    /// before, and gift card rows keep their netting. Server
    /// `summarizeCanonicalPayments` and Android `orderPaymentLabel` read the
    /// label the same way. Symptom before: a 10.00 order paid 10.00 with a
    /// 6.00 return read `partially_paid`, and staff were offered to collect
    /// money the customer had paid and got back on purpose.
    Label,
}

fn load_coverage_cents_matching(
    conn: &rusqlite::Connection,
    order_id: &str,
    row_filter: &str,
) -> Result<CoverageCents, String> {
    load_coverage_cents_scoped(conn, order_id, row_filter, RefundScope::Net)
}

fn load_coverage_cents_scoped(
    conn: &rusqlite::Connection,
    order_id: &str,
    row_filter: &str,
    scope: RefundScope,
) -> Result<CoverageCents, String> {
    let load_err = |e: rusqlite::Error| format!("load net paid for order {order_id}: {e}");
    let tip_cents_sql =
        "MAX(COALESCE(op.tip_amount_cents, CAST(ROUND(op.tip_amount * 100) AS INTEGER), 0), 0)";
    let gross_cents_sql = "COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0)";
    let adjustment_cents_sql = "COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))";
    // A schema without the v37 context column keeps the net reading.
    let label_refunds_only = scope == RefundScope::Label
        && crate::db::column_exists(conn, "payment_adjustments", "adjustment_context")?;
    let (label_refund_sql, reversed_sql) = if label_refunds_only {
        (
            // Server `adjustmentLowersPaymentLabel`: trimmed, case-insensitive.
            format!(
                "CASE WHEN LOWER(TRIM(COALESCE(adjustment_context, 'manual'))) = 'edit_settlement' \
                 THEN {adjustment_cents_sql} ELSE 0 END"
            ),
            // A receipt whose refunds of any context add up to its whole
            // amount counts nothing, also while it still reads `completed`
            // (several partial returns, an imported adjustment): a full return
            // stays `pending` (D4; Android `giftRowCoverage` label mode).
            format!(
                "(CASE WHEN COALESCE(refunds.refunded_cents, 0) >= {gross_cents_sql} \
                 THEN {gross_cents_sql} ELSE COALESCE(refunds.label_refunded_cents, 0) END)"
            ),
        )
    } else {
        (
            adjustment_cents_sql.to_string(),
            "COALESCE(refunds.refunded_cents, 0)".to_string(),
        )
    };
    let (retained_cents, principal_cents, retained_tip_cents): (i64, i64, i64) = conn
        .query_row(
            // W4b: aggregate using cents-with-real-fallback shim. The shim
            // (`COALESCE(*_cents, CAST(ROUND(*_real * 100) AS INTEGER))`)
            // tolerates any row whose cents was never populated (pre-W4c
            // production rows or test fixtures). 4e removes the shim when
            // the REAL columns are dropped.
            &format!(
                "SELECT COALESCE(SUM(
                        MAX({gross_cents_sql} - {reversed_sql}, 0)
                    ), 0),
                    COALESCE(SUM(
                        MAX({gross_cents_sql} - {reversed_sql} - {tip_cents_sql}, 0)
                    ), 0),
                    COALESCE(SUM(
                        MIN({tip_cents_sql}, MAX({gross_cents_sql} - {reversed_sql}, 0))
                    ), 0)
                 FROM order_payments op
                 LEFT JOIN (
                     SELECT payment_id,
                            SUM({adjustment_cents_sql}) AS refunded_cents,
                            SUM({label_refund_sql}) AS label_refunded_cents
                     FROM payment_adjustments
                     WHERE adjustment_type = 'refund'
                     GROUP BY payment_id
                 ) refunds ON refunds.payment_id = op.id
                 WHERE op.order_id = ?1
                   AND {row_filter}
                   AND op.method IS NOT ?2"
            ),
            params![order_id, GIFT_CARD_METHOD],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(load_err)?;
    let mut coverage = CoverageCents {
        retained_cents,
        principal_cents,
        retained_tip_cents,
        order_tip_cents: load_order_tip_inside_total_cents(conn, order_id)?,
    };
    // Gift card rows are read one by one: each nets max(refunds, proven
    // return floor), and an unreadable amount or proof fails closed.
    let mut statement = conn
        .prepare(&format!(
            "SELECT op.id,
                    {gross_cents_sql},
                    COALESCE((
                        SELECT SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)))
                        FROM payment_adjustments pa
                        WHERE pa.payment_id = op.id
                          AND pa.adjustment_type = 'refund'
                    ), 0), {tip_cents_sql}
             FROM order_payments op
             WHERE op.order_id = ?1
               AND {row_filter}
               AND op.method = ?2"
        ))
        .map_err(load_err)?;
    let rows = statement
        .query_map(params![order_id, GIFT_CARD_METHOD], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(load_err)?;
    for row in rows {
        let (payment_id, gross_cents, refunded_cents, tip_cents) = row.map_err(load_err)?;
        let reversed_cents = effective_reversed_cents(
            conn,
            &payment_id,
            order_id,
            GIFT_CARD_METHOD,
            gross_cents,
            refunded_cents,
        )?;
        let kept_cents = (gross_cents - reversed_cents).max(0);
        coverage.retained_cents += kept_cents;
        coverage.principal_cents += (kept_cents - tip_cents).max(0);
        coverage.retained_tip_cents += tip_cents.min(kept_cents);
    }
    Ok(coverage)
}

/// What the order's counted receipts cover for its payment LABEL, in cents
/// ([`RefundScope::Label`]): [`load_principal_paid_for_order`] without the
/// customer returns of receipts that still stand. Never a money reader.
pub(crate) fn load_label_covered_cents(conn: &Connection, order_id: &str) -> Result<i64, String> {
    load_coverage_cents_scoped(
        conn,
        order_id,
        &counted_financial_payment_sql(conn, "op")?,
        RefundScope::Label,
    )
    .map(|coverage| coverage.covered_cents())
}

/// [`load_net_paid_for_order`] for the LABEL ([`RefundScope::Label`]): the
/// received money, tips included, that a paid label proved, in cents.
pub(crate) fn load_label_retained_cents(conn: &Connection, order_id: &str) -> Result<i64, String> {
    load_coverage_cents_scoped(
        conn,
        order_id,
        &counted_financial_payment_sql(conn, "op")?,
        RefundScope::Label,
    )
    .map(|coverage| coverage.retained_cents)
}

/// The order total and its label coverage ([`load_label_covered_cents`]), in
/// cents. The total is read as [`load_order_payment_balance_snapshot`] reads it.
fn load_order_label_cents(conn: &Connection, order_id: &str) -> Result<(i64, i64), String> {
    let order_total_cents: i64 = conn
        .query_row(
            "SELECT COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0)
             FROM orders
             WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    Ok((order_total_cents, load_label_covered_cents(conn, order_id)?))
}

/// Cents a payment row no longer covers. An ordinary row: its recorded
/// adjustments as the caller summed them, unchanged. A gift card row: the
/// larger of those and the cumulative its completed original-card returns
/// proved (`gift_card_returns::proven_return_floor_cents`), never their sum,
/// so an earlier return made on another terminal counts once, also after its
/// real adjustment is imported. A read-only coverage value; nothing is recorded.
pub(crate) fn effective_reversed_cents(
    conn: &Connection,
    payment_id: &str,
    order_id: &str,
    method: &str,
    gross_cents: i64,
    adjusted_cents: i64,
) -> Result<i64, String> {
    if method != GIFT_CARD_METHOD {
        return Ok(adjusted_cents);
    }
    let floor = crate::commands::gift_card_returns::proven_return_floor_cents(
        conn,
        payment_id,
        order_id,
        gross_cents,
    )?;
    Ok(adjusted_cents.max(floor))
}

pub(crate) fn load_order_payment_balance_snapshot(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<OrderPaymentBalanceSnapshot, String> {
    let order_total: f64 = conn
        .query_row(
            // W4b: cents-with-real-fallback shim (removed in 4e).
            "SELECT COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0)
             FROM orders
             WHERE id = ?1",
            params![order_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let net_paid = load_principal_paid_for_order(conn, order_id)?;
    let completed_payment_count = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM order_payments op WHERE op.order_id = ?1 AND {}",
                counted_financial_payment_sql(conn, "op")?
            ),
            params![order_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let order_total_cents = Cents::round_half_even(order_total).as_i64();
    let ledger_generation =
        load_completed_payment_ledger_generation(conn, order_id, order_total_cents)?;
    Ok(OrderPaymentBalanceSnapshot {
        order_total,
        net_paid,
        outstanding_amount: (order_total - net_paid).max(0.0),
        completed_payment_count,
        ledger_generation,
    })
}

fn load_completed_payment_ledger_generation(
    conn: &rusqlite::Connection,
    order_id: &str,
    order_total_cents: i64,
) -> Result<[u8; 32], String> {
    let mut statement = conn
        .prepare(
            &"SELECT op.id, op.method,
                    COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0),
                    op.transaction_ref, COALESCE(op.payment_origin, 'manual'),
                    COALESCE((
                        SELECT SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)))
                        FROM payment_adjustments pa
                        WHERE pa.payment_id = op.id
                          AND pa.adjustment_type = 'refund'
                    ), 0),
                    MAX(COALESCE(op.tip_amount_cents, CAST(ROUND(op.tip_amount * 100) AS INTEGER), 0), 0)
             FROM order_payments op
             WHERE op.order_id = ?1
               AND $COUNTED
             ORDER BY op.id ASC"
                .replace("$COUNTED", &counted_financial_payment_sql(conn, "op")?),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let rows = statement
        .query_map(params![order_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(crate::edit_settlement_recovery::storage_error)?;

    let mut digest = Sha256::new();
    // Keep the original zero-tip generation stable for already held receipts.
    digest.update(b"order-settlement-v1\0");
    digest.update((order_id.len() as u64).to_le_bytes());
    digest.update(order_id.as_bytes());
    digest.update(order_total_cents.to_le_bytes());
    let mut receipts_carry_tips = false;
    for row in rows {
        let (payment_id, method, gross_cents, reference, origin, refunded_cents, tip_cents) =
            row.map_err(crate::edit_settlement_recovery::storage_error)?;
        receipts_carry_tips |= tip_cents > 0;
        // A gift row fingerprints its effective reversal, so a newly proven
        // return floor invalidates a held settlement; other rows hash as before.
        let reversed_cents = effective_reversed_cents(
            conn,
            &payment_id,
            order_id,
            &method,
            gross_cents,
            refunded_cents,
        )?;
        let encoded = serde_json::to_vec(&(
            payment_id,
            method,
            gross_cents,
            reference,
            origin,
            reversed_cents,
        ))
        .map_err(|_| "EDIT_INVALID_REQUEST".to_string())?;
        digest.update((encoded.len() as u64).to_le_bytes());
        digest.update(encoded);
        if tip_cents > 0 {
            digest.update(b"receipt-tip-cents\0");
            digest.update(tip_cents.to_le_bytes());
        }
    }
    // Receipt tips cover only the tip inside the total, so that tip is part
    // of the settlement once a receipt carries one. Generations of orders
    // whose receipts carry no tip stay as they were for held receipts.
    if receipts_carry_tips {
        let order_tip_cents = load_order_tip_inside_total_cents(conn, order_id)?;
        if order_tip_cents > 0 {
            digest.update(b"order-tip-inside-total-cents\0");
            digest.update(order_tip_cents.to_le_bytes());
        }
    }
    let finalized = digest.finalize();
    let mut generation = [0_u8; 32];
    generation.copy_from_slice(&finalized);
    Ok(generation)
}

pub(crate) fn settlement_generation_token(generation: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(64);
    for byte in generation {
        token.push(HEX[(byte >> 4) as usize] as char);
        token.push(HEX[(byte & 0x0f) as usize] as char);
    }
    token
}

pub(crate) fn settlement_snapshot_json(snapshot: OrderSettlementSnapshot) -> Value {
    serde_json::json!({
        "orderTotal": snapshot.order_total,
        "netPaid": snapshot.net_paid,
        "outstandingAmount": snapshot.outstanding_amount,
        "completedPayments": snapshot.completed_payments,
        "generation": settlement_generation_token(&snapshot.ledger_generation),
    })
}

fn should_enforce_local_outstanding_guard(
    input: &PaymentRecordInput,
    options: &PaymentInsertOptions,
) -> bool {
    if input
        .payment_origin
        .eq_ignore_ascii_case("sync_reconstructed")
    {
        return false;
    }

    options
        .remote_payment_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none()
}

fn validate_payment_amount_against_outstanding(
    conn: &rusqlite::Connection,
    input: &PaymentRecordInput,
    options: &PaymentInsertOptions,
) -> Result<(), String> {
    if !should_enforce_local_outstanding_guard(input, options) {
        return Ok(());
    }

    let snapshot = load_order_payment_balance_snapshot(conn, &input.order_id)?;
    // W4e: integer-cent comparison. The half-cent epsilon that the float
    // path required (Wave 2a C3) goes away because integer comparison
    // is exact by construction. Both sides round half-even at the
    // f64-to-Cents boundary, then compare as i64.
    let input_amount_cents = payment_coverage_contribution_cents(conn, input)?;
    let outstanding_cents = Cents::round_half_even(snapshot.outstanding_amount).as_i64();
    if outstanding_cents <= 0 || input_amount_cents > outstanding_cents {
        return Err(format!(
            "Payment amount {:.2} exceeds outstanding balance {:.2} for order {} (total {:.2}, settled {:.2})",
            Cents::new(input_amount_cents).to_f64_dp2(),
            snapshot.outstanding_amount,
            input.order_id,
            snapshot.order_total,
            snapshot.net_paid,
        ));
    }

    Ok(())
}

fn payment_principal_cents(input: &PaymentRecordInput) -> Result<i64, String> {
    let gross = Cents::round_half_even(input.amount).as_i64();
    let tip = Cents::round_half_even(input.tip_amount.max(0.0)).as_i64();
    if tip > gross {
        return Err("Tip amount cannot exceed the gross payment amount".into());
    }
    Ok((gross - tip).max(0))
}

/// What a new receipt adds to its order's coverage (tip-inclusive rule,
/// [`load_principal_paid_for_order`]): its principal, plus the part of its own
/// tip that still falls inside the order's tip. A checkout receipt of 22.00
/// carrying the 2.00 tip of a 22.00 order adds 22.00; a tip on top of a table
/// check adds nothing.
fn payment_coverage_contribution_cents(
    conn: &Connection,
    input: &PaymentRecordInput,
) -> Result<i64, String> {
    let principal_cents = payment_principal_cents(input)?;
    let tip_cents = Cents::round_half_even(input.tip_amount.max(0.0)).as_i64();
    if tip_cents <= 0 {
        return Ok(principal_cents);
    }
    let capacity_cents = load_order_tip_capacity_cents(conn, &input.order_id)?;
    Ok(principal_cents + tip_cents.min(capacity_cents))
}

/// Derive the effective payment method for an order from its completed
/// `order_payments` rows.
///
/// Wave 6 C8 / H13 canonical reader: every consumer that used to read
/// `orders.payment_method` routes through this helper. Returns `None`
/// when no completed payments exist yet (pending order); returns
/// `"split"` for multi-method completions; otherwise returns the single
/// completed method's name (lowercased, trimmed), even when that method was
/// collected across multiple rows such as an edit top-up.
///
/// The stored `orders.payment_method` column was dropped in migration
/// v55 — no reader or writer touches it anymore.
pub(crate) fn derive_payment_method(
    conn: &Connection,
    order_id: &str,
) -> Result<Option<String>, String> {
    // Distinct completed methods for the order, lowercased so "Cash"/"CASH"
    // don't produce a false "split" classification.
    let mut stmt = conn
        .prepare(&format!(
            "SELECT DISTINCT LOWER(TRIM(COALESCE(method, '')))
             FROM order_payments
             WHERE order_id = ?1
               AND ({status}) = 'completed'
               AND TRIM(COALESCE(method, '')) != ''",
            status = financial_payment_status_sql(conn, "order_payments")?
        ))
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let methods: Vec<String> = stmt
        .query_map(params![order_id], |row| row.get::<_, String>(0))
        .map_err(crate::edit_settlement_recovery::storage_error)?
        .filter_map(Result::ok)
        .collect();

    Ok(match methods.as_slice() {
        [] => None,
        [single] => Some(single.clone()),
        _ => Some("split".to_string()),
    })
}

/// The payment status the counted ledger proves, in integer cents (no
/// tolerance): no coverage is `pending`, the whole total or more is `paid`,
/// anything between is `partially_paid`. The callers pass the label
/// coverage ([`load_label_covered_cents`], Ω12), so a customer return on a
/// receipt that still stands keeps a paid order paid. The one ladder of
/// [`recompute_order_payment_state`], the downgrade in
/// [`enforce_paid_status_requires_ledger_coverage`] and
/// [`settle_order_label_down_to_counted_rows`].
///
/// Equal to the shared `coverageBackedPaymentStatus`
/// (`shared/platforms/payment-coverage.ts`) for every positive total. A zero
/// total is the callers' own call: the guard and the label settle exempt it,
/// while `recompute_order_payment_state` asks this ladder, which answers
/// `pending` without money where the shared rule answers `paid` (decision
/// A2, connectivity plan 21/10/2026, not decided). The shared vectors
/// (`shared/platforms/__fixtures__/payment-coverage-vectors.json`, test
/// `payment_coverage_vectors_pin_recompute_order_payment_state`) pin both.
pub(crate) fn ledger_proven_payment_status(
    order_total_cents: i64,
    net_paid_cents: i64,
) -> &'static str {
    if net_paid_cents <= 0 {
        "pending"
    } else if net_paid_cents >= order_total_cents {
        "paid"
    } else {
        "partially_paid"
    }
}

pub(crate) fn recompute_order_payment_state(
    conn: &Connection,
    order_id: &str,
    now: &str,
    payment_id: &str,
) -> Result<(), String> {
    // W4e: integer-cent comparison. Wave 2a C3's symmetric MONEY_EPSILON
    // is no longer needed — the tolerance was a workaround for f64
    // aggregation drift, and integer cents have neither. Ω12 (22/10/2026):
    // the label reads label coverage, so a customer return on a receipt that
    // still stands keeps the order paid; the balance stays net.
    let (order_total_cents, label_cents) = load_order_label_cents(conn, order_id)?;
    let new_payment_status = ledger_proven_payment_status(order_total_cents, label_cents);

    // W6: `orders.payment_method` was dropped in migration v55. The
    // method classification is now derived on read via
    // `derive_payment_method(conn, order_id)` and never persisted.
    conn.execute(
        "UPDATE orders SET
            payment_status = ?1,
            payment_transaction_id = ?2,
            updated_at = ?3
         WHERE id = ?4",
        params![new_payment_status, payment_id, now, order_id],
    )
    .map_err(crate::edit_settlement_recovery::storage_error)?;

    Ok(())
}

/// Outcome of [`enforce_paid_status_requires_ledger_coverage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PaidStatusGuardOutcome {
    /// The order never claimed to be paid, or the ledger already backs it.
    AlreadyConsistent,
    /// A platform settlement row was written, and the claim now holds. No
    /// money was invented: the amount and tender come from the platform's own
    /// disposition in `ghost_metadata.food_delivery`.
    SettledFromPlatformDisposition,
    /// The claim was not backed by anything and was downgraded to what the
    /// ledger can actually prove.
    Downgraded { from: String, to: String },
}

/// The founder's invariant, as one function (16/09/2026):
///
/// > «Αν ένα order θεωρείται οικονομικά `paid`, πρέπει να υπάρχει αντίστοιχη
/// > canonical completed payment κάλυψη για το ποσό του.»
///
/// Every LOCAL write path that can persist `orders.payment_status` from
/// caller-supplied input must end here before committing. The Z-report
/// incident of 16/09/2026 (37 POS orders worth €385,93 and 13 efood orders
/// worth €145,20 marked paid with no completed payment) happened because
/// `sync::create_order` persisted whatever `paymentStatus` the payload
/// carried whenever no `initialPayment` came with it — the order claimed the
/// money, the ledger never saw it, and order-level turnover ran €531,13 ahead
/// of payment-level turnover.
///
/// The guard NEVER invents a tender. It resolves the claim in exactly two
/// ways:
///
///  1. the order is platform-settled — prepaid online, or COD the platform's
///     own rider collected. That money is real, its amount is the order
///     total, and its tender is fixed by the platform's disposition, so
///     [`auto_settle_platform_order`] writes the canonical row. Nothing is
///     guessed: a platform order OUR driver delivers is deliberately not
///     eligible, because that cash genuinely belongs in the drawer and only
///     the operator can say whether it arrived as cash or card;
///  2. otherwise the claim is downgraded to whatever the ledger can prove
///     (`pending`, or `partially_paid`). The operator is then asked to
///     collect — which is the honest outcome, and is reversible, whereas a
///     fabricated cash row is neither.
///
/// Remote-authoritative paths (a server snapshot that says a sibling terminal
/// already collected) must NOT call this: there the money is real and merely
/// un-mirrored, so the correct response is to pull the canonical rows. See
/// `sync::flag_order_for_payment_mirror_repair`.
pub(crate) fn enforce_paid_status_requires_ledger_coverage(
    conn: &Connection,
    order_id: &str,
    now: &str,
) -> Result<PaidStatusGuardOutcome, String> {
    let claimed: String = conn
        .query_row(
            "SELECT LOWER(TRIM(COALESCE(payment_status, 'pending'))) FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("load claimed payment status for {order_id}: {e}"))?;

    if !matches!(claimed.as_str(), "paid" | "partially_paid") {
        return Ok(PaidStatusGuardOutcome::AlreadyConsistent);
    }

    if ledger_backs_claimed_status(conn, order_id, &claimed)? {
        return Ok(PaidStatusGuardOutcome::AlreadyConsistent);
    }

    // (1) Platform-held money: deterministic amount, deterministic tender.
    //
    // A settlement failure must never fail the ORDER. The order is real and
    // the customer is waiting; the worst case is that the claim falls through
    // to the downgrade below, the operator sees an uncollected order, and the
    // Z-report integrity gate names it. Propagating the error here would roll
    // back the whole create.
    match auto_settle_platform_order(conn, order_id) {
        Ok(true) if ledger_backs_claimed_status(conn, order_id, &claimed)? => {
            tracing::info!(
                order_id = %order_id,
                claimed_status = %claimed,
                "Paid-status guard settled a platform order from its own disposition"
            );
            return Ok(PaidStatusGuardOutcome::SettledFromPlatformDisposition);
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                order_id = %order_id,
                error = %error,
                "Platform settlement failed inside the paid-status guard; falling back to the ledger's own answer"
            );
        }
    }

    // (2) Nothing backs the claim. Downgrade to what the ledger proves, read
    // as the label reads it (Ω12).
    let (order_total_cents, net_paid_cents) = load_order_label_cents(conn, order_id)?;
    let derived = ledger_proven_payment_status(order_total_cents, net_paid_cents);

    if derived == claimed {
        return Ok(PaidStatusGuardOutcome::AlreadyConsistent);
    }

    conn.execute(
        "UPDATE orders SET payment_status = ?1, updated_at = ?2 WHERE id = ?3",
        params![derived, now, order_id],
    )
    .map_err(|e| format!("downgrade unbacked payment status for {order_id}: {e}"))?;

    tracing::warn!(
        order_id = %order_id,
        claimed_status = %claimed,
        persisted_status = %derived,
        order_total_cents,
        net_paid_cents,
        "Paid-status guard refused an order that claimed payment with no ledger coverage"
    );

    Ok(PaidStatusGuardOutcome::Downgraded {
        from: claimed,
        to: derived.to_string(),
    })
}

/// Does the completed ledger back this exact claim? `paid` needs the whole
/// total, `partially_paid` needs some money to exist at all. Read as the
/// label reads it ([`RefundScope::Label`]): a customer return on a receipt
/// that still stands does not undo the claim.
pub(crate) fn ledger_backs_claimed_status(
    conn: &Connection,
    order_id: &str,
    claimed: &str,
) -> Result<bool, String> {
    let (order_total_cents, net_paid_cents) = load_order_label_cents(conn, order_id)?;
    // A zero-total order (comp, fully discounted) is coherent as paid with an
    // empty ledger — there is no money to record.
    if order_total_cents <= 0 {
        return Ok(true);
    }
    Ok(match claimed {
        "paid" => net_paid_cents >= order_total_cents,
        "partially_paid" => net_paid_cents > 0,
        _ => true,
    })
}

/// Lower the order's payment label to what its counted completed rows prove,
/// never raise it (item D4, founder rule 30/09 and 01/10/2026). Called in the
/// same write that takes money off the order without a local void or refund:
/// a payment set aside for review. The label is the screen's and the Z's
/// claim; a paid label left over a payment that no longer counts claimed money
/// no record backs. The background ledger restore and the next pull raise it
/// again from the server's own rows. `updated_at` is left alone, like the
/// set-aside itself (`payment_review::repoint_order_payment_reference`), so
/// the order never moves between Z windows. A zero total needs no money.
/// Answers the new label when it changed.
pub(crate) fn settle_order_label_down_to_counted_rows(
    conn: &Connection,
    order_id: &str,
) -> Result<Option<&'static str>, String> {
    fn rank(label: &str) -> u8 {
        match label {
            "paid" | "completed" => 2,
            "partially_paid" | "partial" => 1,
            _ => 0,
        }
    }
    let current: Option<String> = conn
        .query_row(
            "SELECT LOWER(TRIM(COALESCE(payment_status, ''))) FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load the payment label of {order_id}: {e}"))?;
    let Some(current) = current else {
        return Ok(None);
    };
    let current_rank = rank(&current);
    if current_rank == 0 {
        return Ok(None);
    }
    // Label coverage (Ω12): a customer return never lowers the label here.
    let (order_total_cents, net_paid_cents) = load_order_label_cents(conn, order_id)?;
    if order_total_cents <= 0 {
        return Ok(None);
    }
    let proven = ledger_proven_payment_status(order_total_cents, net_paid_cents);
    if rank(proven) >= current_rank {
        return Ok(None);
    }
    conn.execute(
        "UPDATE orders SET payment_status = ?1 WHERE id = ?2",
        params![proven, order_id],
    )
    .map_err(|e| format!("settle the payment label of {order_id}: {e}"))?;
    Ok(Some(proven))
}

/// Does the money the SERVER already holds back this claim? The claim an
/// order write may carry to `PATCH /api/pos/orders` (founder rule
/// 30/09/2026, the sequence order → payment → grid): `paid` needs the
/// server-held completed rows, net of refunds, to cover the total;
/// `partially_paid` needs some of them. A row this till took and has not
/// sent yet does not count: its own POST moves the server's order, and a
/// claim sent ahead of it labelled field incident 7c2f75dd (30/09/2026, 10.20 held
/// + 5.00 unsent of 15.20) paid for 10 s with the difference unrecorded.
///
/// Exempt, as on Android (`paymentClaim.paymentStatusForServerWrite`) and on
/// the server: a zero total (nothing to record) and a room-folio charge
/// ([`order_is_folio_charged`]: the folio charge is its record).
pub(crate) fn server_ledger_backs_claimed_status(
    conn: &Connection,
    order_id: &str,
    claimed: &str,
) -> Result<bool, String> {
    if !matches!(claimed, "paid" | "partially_paid") {
        return Ok(true);
    }
    let order_total_cents: Option<i64> = conn
        .query_row(
            "SELECT COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0)
             FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load order total for server-held claim {order_id}: {e}"))?;
    let Some(order_total_cents) = order_total_cents else {
        return Ok(false);
    };
    if order_total_cents <= 0 {
        return Ok(true);
    }
    if order_is_folio_charged(conn, order_id)? {
        return Ok(true);
    }
    // The server reads its label the same way (Ω12): only `edit_settlement`
    // refunds come off a receipt that still stands.
    let held_cents = load_coverage_cents_scoped(
        conn,
        order_id,
        &format!(
            "{} AND {}",
            counted_financial_payment_sql(conn, "op")?,
            server_held_payment_sql("op")
        ),
        RefundScope::Label,
    )?
    .covered_cents();
    Ok(match claimed {
        "paid" => held_cents >= order_total_cents,
        _ => held_cents > 0,
    })
}

/// Whether an order's own lines name this staff member (`staff_id`, its
/// camelCase twin, or `metadata.staff_id`): the only people a `staff` tip
/// may go to (salon walk-in and appointment lines, 21/10/2026).
fn order_lines_name_staff(
    conn: &Connection,
    order_id: &str,
    staff_id: &str,
) -> Result<bool, String> {
    let items: Option<String> = conn
        .query_row(
            "SELECT items FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load order lines for staff tip: {e}"))?
        .flatten();
    let lines = items
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    Ok(lines.iter().any(|line| {
        [
            line.get("staff_id"),
            line.get("staffId"),
            line.pointer("/metadata/staff_id"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|value| value.trim() == staff_id)
    }))
}

/// Payment attribution is optional. Read the existing transaction's local
/// shift rows, and treat any absent or unreadable context as no recipient.
fn active_waiter_tip_shift(
    conn: &Connection,
    branch_id: &str,
    shift_id: Option<&str>,
    staff_id: Option<&str>,
) -> Option<(String, String)> {
    if shift_id.is_none() && staff_id.is_none() {
        return None;
    }
    conn.query_row(
        "SELECT id, staff_id FROM staff_shifts
         WHERE branch_id = ?1 AND status = 'active' AND role_type IN ('server', 'waiter')
           AND (?2 IS NULL OR id = ?2) AND (?3 IS NULL OR staff_id = ?3)
         ORDER BY check_in_time DESC LIMIT 1",
        params![branch_id, shift_id, staff_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

fn active_table_waiter_collector(
    conn: &Connection,
    input: &PaymentRecordInput,
    branch_id: &str,
    currency: &str,
) -> Option<(String, String)> {
    if input.collected_by.as_deref() == Some("cashier_drawer") {
        return None;
    }
    let requested = input.table_collector_shift_id.as_deref()?;
    let (shift, staff) = active_waiter_tip_shift(conn, branch_id, Some(requested), None)?;
    (crate::shifts::recorded_operating_currency(conn, "staff_shifts", &shift)
        .ok()
        .flatten()
        .as_deref()
        == Some(currency))
    .then_some((shift, staff))
}

fn may_stamp_waiter_tip(input: &PaymentRecordInput) -> bool {
    Cents::round_half_even(input.tip_amount).as_i64() > 0
        && input.payment_origin != "sync_reconstructed"
        && !matches!(
            input.requested_tip_recipient_role.as_deref(),
            Some("driver" | "staff")
        )
}

fn resolve_waiter_tip_recipient(
    conn: &Connection,
    input: &PaymentRecordInput,
    branch_id: &str,
    terminal_id: &str,
    collector: &str,
    is_table_check: bool,
) -> Option<(String, String)> {
    let (role, staff, collector_terminal): (String, String, String) = conn
        .query_row(
            "SELECT collector.role_type, collector.staff_id, collector.terminal_id
             FROM staff_shifts collector
             WHERE collector.id = ?1 AND collector.branch_id = ?2 AND collector.status = 'active'
               AND (collector.role_type IN ('waiter', 'server')
                 OR (?3 AND collector.role_type IN ('cashier', 'manager') AND EXISTS (
                     SELECT 1 FROM staff_shifts waiter
                     WHERE waiter.branch_id = collector.branch_id
                       AND waiter.terminal_id = collector.terminal_id
                       AND waiter.status = 'active' AND waiter.role_type IN ('waiter', 'server')
                 )))",
            params![collector, branch_id, is_table_check],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()?;
    let local_terminal = crate::db::get_setting(conn, "terminal", "terminal_id")?;
    if collector_terminal != local_terminal {
        return None;
    }
    if matches!(role.as_str(), "waiter" | "server") {
        return Some((collector.to_owned(), staff));
    }
    let assigned = crate::table_session_cache::cached_waiter_for_order(
        conn,
        branch_id,
        terminal_id,
        &input.order_id,
    )?;
    conn.query_row(
        "SELECT id, staff_id FROM staff_shifts
         WHERE branch_id = ?1 AND terminal_id = ?2 AND staff_id = ?3
           AND status = 'active' AND role_type IN ('waiter', 'server')
         ORDER BY check_in_time DESC LIMIT 1",
        params![branch_id, local_terminal, assigned],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

fn resolve_tip_recipient(
    conn: &Connection,
    input: &PaymentRecordInput,
    order_type: &str,
    branch_id: &str,
    terminal_id: &str,
    driver_id: Option<&str>,
    resolved_payment_shift_id: Option<&str>,
    resolved_payment_staff_id: Option<&str>,
) -> Result<(Option<String>, Option<String>, Option<String>), String> {
    if Cents::round_half_even(input.tip_amount).as_i64() <= 0 {
        return Ok((None, None, None));
    }

    let role = input
        .requested_tip_recipient_role
        .clone()
        .unwrap_or_else(|| {
            if order_type.eq_ignore_ascii_case("delivery") {
                "driver".to_string()
            } else {
                "cashier".to_string()
            }
        });

    match role.as_str() {
        "driver" => {
            if !order_type.eq_ignore_ascii_case("delivery") {
                return Err("Driver tips are only valid for delivery orders".to_string());
            }
            let Some(actual_driver_id) = driver_id.map(str::trim).filter(|value| !value.is_empty())
            else {
                // Delivery tips are intentionally durable before dispatch. The
                // driver-assignment command fills these two nullable fields.
                return Ok((Some(role), None, None));
            };
            let shift_id = order_ownership::resolve_driver_shift_id(
                conn,
                actual_driver_id,
                input.requested_tip_recipient_staff_shift_id.as_deref(),
            )?;
            Ok((Some(role), Some(actual_driver_id.to_string()), shift_id))
        }
        "waiter" => {
            let waiter_id = input
                .requested_tip_recipient_staff_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string);

            let waiter_shift_id = if let Some(requested_shift_id) = input
                .requested_tip_recipient_staff_shift_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let Some((shift_role, shift_staff_id, shift_status)) =
                    load_shift_role_status_and_staff(conn, requested_shift_id)?
                else {
                    return Err(format!(
                        "Requested waiter shift {requested_shift_id} does not exist"
                    ));
                };
                if shift_role != "server" || shift_status != "active" {
                    return Err(format!(
                        "Requested waiter shift {requested_shift_id} is not an active waiter shift"
                    ));
                }
                if waiter_id.as_deref().is_some_and(|id| id != shift_staff_id) {
                    return Err(
                        "Requested waiter tip staff does not match the waiter shift".to_string()
                    );
                }
                Some(requested_shift_id.to_string())
            } else if let Some(waiter_id_value) = waiter_id.as_deref() {
                conn.query_row(
                    "SELECT id
                     FROM staff_shifts
                     WHERE staff_id = ?1
                       AND role_type = 'server'
                       AND status = 'active'
                     ORDER BY check_in_time DESC
                     LIMIT 1",
                    params![waiter_id_value],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            } else {
                None
            };

            Ok((Some(role), waiter_id, waiter_shift_id))
        }
        "cashier" => {
            if let Some(requested_shift_id) = input
                .requested_tip_recipient_staff_shift_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let Some((shift_role, shift_staff_id, shift_status)) =
                    load_shift_role_status_and_staff(conn, requested_shift_id)?
                else {
                    return Err(format!(
                        "Requested cashier tip shift {requested_shift_id} does not exist"
                    ));
                };
                if !matches!(shift_role.as_str(), "cashier" | "manager") || shift_status != "active"
                {
                    return Err(format!(
                        "Requested cashier tip shift {requested_shift_id} is not an active cashier shift"
                    ));
                }
                return Ok((
                    Some(role),
                    Some(
                        input
                            .requested_tip_recipient_staff_id
                            .clone()
                            .unwrap_or(shift_staff_id),
                    ),
                    Some(requested_shift_id.to_string()),
                ));
            }

            let cashier_assignment =
                order_ownership::resolve_active_cashier_assignment(conn, branch_id, terminal_id)?
                    .or(
                        order_ownership::resolve_active_cashier_assignment_for_branch(
                            conn, branch_id,
                        )?,
                    )
                    .or_else(|| {
                        resolved_payment_shift_id
                            .zip(resolved_payment_staff_id)
                            .map(|(shift_id, staff_id)| {
                                (shift_id.to_string(), staff_id.to_string())
                            })
                    });

            let (shift_id, staff_id) =
                cashier_assignment.ok_or("No active cashier is available to receive this tip")?;
            Ok((Some(role), Some(staff_id), Some(shift_id)))
        }
        "staff" => {
            // One stylist of the order's own lines; their active shift if they
            // have one, else none (a stylist without a shift shows in the Z only).
            let staff_id = input
                .requested_tip_recipient_staff_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or("A staff tip must name the staff member who receives it")?;
            if !order_lines_name_staff(conn, &input.order_id, staff_id)? {
                return Err(format!(
                    "Tip staff member {staff_id} is not on this order's lines"
                ));
            }
            if !crate::db::order_payments_support_staff_tips(conn)? {
                return Err(
                    "Staff tips are unavailable on this terminal: its payment ledger could not be upgraded"
                        .to_string(),
                );
            }
            let shift_id = if let Some(requested_shift_id) = input
                .requested_tip_recipient_staff_shift_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let shift_is_in_branch: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id = ?1 AND branch_id = ?2)",
                    params![requested_shift_id, branch_id], |row| row.get(0),
                ).map_err(|e| format!("load tip staff shift branch: {e}"))?;
                match load_shift_role_status_and_staff(conn, requested_shift_id)? {
                    Some((_, shift_staff_id, status))
                        if shift_is_in_branch && shift_staff_id == staff_id && status == "active" =>
                    {
                        Some(requested_shift_id.to_string())
                    }
                    _ => {
                        return Err(format!(
                            "Requested shift {requested_shift_id} is not an active shift of tip staff member {staff_id}"
                        ))
                    }
                }
            } else {
                conn.query_row(
                    "SELECT id
                     FROM staff_shifts
                    WHERE staff_id = ?1
                       AND branch_id = ?2
                       AND status = 'active'
                     ORDER BY check_in_time DESC
                     LIMIT 1",
                    params![staff_id, branch_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| format!("load tip staff shift: {e}"))?
            };
            Ok((Some(role), Some(staff_id.to_string()), shift_id))
        }
        _ => Err(format!("Unsupported tip recipient role: {role}")),
    }
}

fn retained_currency_matches_input(
    conn: &Connection,
    entry: &crate::unsaved_payments::UnsavedChargedPayment,
    input: &PaymentRecordInput,
) -> Result<bool, String> {
    let same_order = entry.order_id == input.order_id
        || (entry.is_new_order_checkout()
            && conn
                .query_row(
                    "SELECT client_request_id FROM orders WHERE id = ?1",
                    params![input.order_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .flatten()
                .as_deref()
                == Some(entry.order_id.as_str()));
    if !same_order
        || entry.method != input.method
        || entry.amount_cents != Cents::round_half_even(input.amount).as_i64()
    {
        return Ok(false);
    }
    let mut payload = if entry.is_new_order_checkout() {
        entry
            .request
            .get("initialPayment")
            .or_else(|| entry.request.get("initial_payment"))
            .cloned()
            .ok_or("PAYMENT_RECOVERY_IDENTITY_MISMATCH")?
    } else {
        entry.request.clone()
    };
    payload
        .as_object_mut()
        .ok_or("PAYMENT_RECOVERY_IDENTITY_MISMATCH")?
        .insert("orderId".into(), serde_json::json!(input.order_id));
    let original = build_payment_record_input(&payload)?;
    Ok(original.tip_amount == input.tip_amount
        && original.transaction_ref == input.transaction_ref
        && original.discount_amount == input.discount_amount
        && original.terminal_device_id == input.terminal_device_id)
}

/// Resolve before charging and again inside the durable write. Already approved
/// terminal money uses the original ECR row, even after the store country changes.
pub(crate) fn resolve_local_payment_currency(
    conn: &Connection,
    input: &PaymentRecordInput,
) -> Result<String, String> {
    resolve_local_payment_currency_and_collector(conn, input, &mut None)
}

fn resolve_local_payment_currency_and_collector(
    conn: &Connection,
    input: &PaymentRecordInput,
    collecting_cashier: &mut Option<(String, String)>,
) -> Result<String, String> {
    use crate::fiscal::payload_builder::{normalize_currency_code, resolve_order_payment_currency};
    if let Some(reference) = input.transaction_ref.as_deref() {
        let original: Option<(String, Option<String>, String, i64, String)> = conn.query_row(
            "SELECT currency, order_id, transaction_type, amount, device_id FROM ecr_transactions WHERE id = ?1 AND status = 'approved' LIMIT 1",
            params![reference], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        ).optional().map_err(crate::edit_settlement_recovery::storage_error)?;
        if let Some((currency, original_order, kind, cents, device)) = original {
            let client_request_id: Option<String> = conn
                .query_row(
                    "SELECT client_request_id FROM orders WHERE id = ?1",
                    params![input.order_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(crate::edit_settlement_recovery::storage_error)?
                .flatten();
            let same_order = original_order.as_deref().is_some_and(|original| {
                original == input.order_id
                    || client_request_id.as_deref() == Some(original)
                    || (kind == "fiscal_receipt"
                        && original
                            .starts_with(&format!("{}:collect-outstanding:", input.order_id)))
            });
            if !same_order
                || (kind == "sale"
                    && (input.method != "card"
                        || cents != Cents::round_half_even(input.amount).as_i64()
                        || input
                            .terminal_device_id
                            .as_deref()
                            .is_some_and(|requested| requested != device)))
                || !matches!(kind.as_str(), "sale" | "fiscal_receipt")
            {
                return Err("PAYMENT_RECOVERY_IDENTITY_MISMATCH".into());
            }
            return normalize_currency_code(&currency)
                .ok_or_else(|| "PAYMENT_CURRENCY_UNAVAILABLE".to_string());
        }
    }
    // A durable recovery record is evidence of money already confirmed. Its
    // original key, order, method, amount, tip and reference must still match.
    if let Some(key) = input.idempotency_key.as_deref() {
        if let Some(entry) = crate::unsaved_payments::load(conn, key)? {
            if retained_currency_matches_input(conn, &entry, input)? {
                return entry
                    .currency
                    .as_deref()
                    .and_then(normalize_currency_code)
                    .ok_or_else(|| "PAYMENT_CURRENCY_UNAVAILABLE".to_string());
            }
            return Err("PAYMENT_RECOVERY_IDENTITY_MISMATCH".into());
        }
    }
    if let Some(key) = input.idempotency_key.as_deref() {
        let original: Option<(String, String, i64, i64, String, Option<String>)> = conn.query_row(
            "SELECT order_id, method, COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER)), COALESCE(tip_amount_cents, CAST(ROUND(tip_amount * 100) AS INTEGER), 0), currency, transaction_ref FROM order_payments WHERE idempotency_key = ?1 AND status = 'completed' LIMIT 1",
            params![key], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
        ).optional().map_err(crate::edit_settlement_recovery::storage_error)?;
        if let Some((order, method, amount, tip, currency, reference)) = original {
            if order != input.order_id
                || method != input.method
                || amount != Cents::round_half_even(input.amount).as_i64()
                || tip != Cents::round_half_even(input.tip_amount).as_i64()
                || reference != input.transaction_ref
            {
                // Currency resolution runs before the tender-specific replay
                // checks. Preserve TWINT's established conflict contract here.
                return Err(if input.method == "twint" {
                    "TWINT_IDEMPOTENCY_CONFLICT"
                } else {
                    "PAYMENT_RECOVERY_IDENTITY_MISMATCH"
                }
                .into());
            }
            return normalize_currency_code(&currency)
                .ok_or_else(|| "PAYMENT_CURRENCY_UNAVAILABLE".to_string());
        }
    }
    // A retry of a reserved fiscal checkout has an immutable currency even
    // when the response/ledger write was interrupted before a ref reached UI.
    let fiscal_currency: Option<String> = conn.query_row(
        "SELECT currency FROM ecr_transactions WHERE order_id = ?1
         AND transaction_type = 'fiscal_receipt' AND status IN ('pending','processing','timeout','approved')
         ORDER BY created_at DESC LIMIT 1",
        params![input.order_id], |row| row.get(0),
    ).optional().map_err(crate::edit_settlement_recovery::storage_error)?;
    if let Some(currency) = fiscal_currency {
        return normalize_currency_code(&currency)
            .ok_or_else(|| "PAYMENT_CURRENCY_UNAVAILABLE".to_string());
    }
    if input.payment_origin == "terminal" {
        // External approved terminal evidence has its own immutable unit.
        if let Some(code) = normalize_currency_code(&input.currency) {
            return Ok(code);
        }
        return Err("PAYMENT_CURRENCY_UNAVAILABLE".into());
    }
    // New money is admitted only in its order and collecting shift's recorded unit.
    // Approved ECR/fiscal originals and durable recovery journals returned above.
    let (order_branch, order_shift, table_session, order_type): (
        String,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT COALESCE(branch_id, ''),
                    CASE WHEN ?2='cash' AND LOWER(order_type)='delivery'
                         THEN (SELECT s.id FROM staff_shifts s WHERE s.id=orders.staff_shift_id
                               AND s.branch_id=orders.branch_id)
                         ELSE staff_shift_id END, table_session_id,
                    COALESCE(order_type, 'dine-in') FROM orders WHERE id = ?1",
            params![input.order_id, input.method],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => "PAYMENT_ORDER_NOT_FOUND".to_string(),
            other => crate::edit_settlement_recovery::storage_error(other),
        })?;
    let order_currency =
        crate::shifts::recorded_operating_currency(conn, "orders", &input.order_id)?;
    let ledger_currency = resolve_order_payment_currency(conn, &input.order_id)?;
    if order_currency
        .as_ref()
        .zip(ledger_currency.as_ref())
        .is_some_and(|(order, ledger)| order != ledger)
    {
        return Err("ORDER_CURRENCY_MISMATCH".to_string());
    }
    let currency = order_currency
        .or(ledger_currency)
        .ok_or_else(|| "ORDER_CURRENCY_UNAVAILABLE".to_string())?;
    if crate::shifts::require_operating_currency(conn, &order_branch)? != currency {
        return Err("ORDER_CURRENCY_MISMATCH".to_string());
    }
    let fresh_table_collection = input.payment_origin == "manual"
        && order_type.eq_ignore_ascii_case("dine-in")
        && table_session
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
    // field incident #00055 (27/10/2026): a paid edit's card difference sent without
    // collector IDs fell back to the order's historical shift, which this
    // till no longer had, and the currency lookup refused with free text.
    // New money at the till belongs to the cashier now collecting it, so the
    // terminal's active cashier comes before the order's shift. Only the
    // choice of shift changes for ordinary sales: no new refusal is added.
    let drawer_collection_without_collector = input.payment_origin == "manual"
        && input.collected_by.as_deref() == Some("cashier_drawer")
        && input.requested_staff_shift_id.is_none();
    let table_waiter = if fresh_table_collection {
        active_table_waiter_collector(conn, input, &order_branch, &currency)
    } else {
        None
    };
    let current_terminal = ((fresh_table_collection && table_waiter.is_none())
        || drawer_collection_without_collector)
        .then(|| crate::terminal_helpers::resolve_canonical_terminal_identity_in_connection(conn))
        .flatten();
    let current_cashier = match current_terminal.as_deref() {
        Some(terminal) => {
            order_ownership::resolve_active_cashier_assignment(conn, &order_branch, terminal)?
        }
        None => None,
    };
    let payment_shift = if let Some((shift, _)) = &table_waiter {
        Some(shift.clone())
    } else if fresh_table_collection {
        match input.requested_staff_shift_id.as_deref() {
            Some(id) => Some(id.to_string()),
            None => current_cashier.as_ref().map(|(shift, _)| shift.clone()),
        }
    } else if let Some((shift, staff)) = current_cashier
        .clone()
        .filter(|_| drawer_collection_without_collector)
    {
        *collecting_cashier = Some((shift.clone(), staff));
        Some(shift)
    } else {
        input.requested_staff_shift_id.clone().or(order_shift).or_else(|| conn.query_row(
            "SELECT id FROM staff_shifts WHERE branch_id = ?1 AND status = 'active' AND role_type IN ('cashier', 'manager') ORDER BY check_in_time DESC LIMIT 1",
            params![order_branch], |row| row.get::<_, String>(0),
        ).optional().ok().flatten())
    };
    let payment_shift = payment_shift.ok_or_else(|| "SHIFT_CURRENCY_UNAVAILABLE".to_string())?;
    if fresh_table_collection && table_waiter.is_none() {
        let (role, staff, status, terminal, branch): (String, String, String, String, String) = conn
            .query_row(
                "SELECT role_type, staff_id, status, COALESCE(terminal_id, ''), COALESCE(branch_id, '')
             FROM staff_shifts WHERE id = ?1",
                params![payment_shift],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()
            .map_err(crate::edit_settlement_recovery::storage_error)?
            .ok_or("EDIT_PAYMENT_COLLECTOR_UNAVAILABLE")?;
        if status != "active" || !matches!(role.as_str(), "cashier" | "manager") {
            return Err("SHIFT_CURRENCY_UNAVAILABLE".into());
        }
        if branch != order_branch {
            return Err("OPERATING_CURRENCY_BRANCH_MISMATCH".into());
        }
        if current_terminal.as_deref() != Some(terminal.as_str()) {
            return Err("PAYMENT_COLLECTOR_TERMINAL_MISMATCH".into());
        }
        if input
            .requested_staff_id
            .as_deref()
            .is_some_and(|id| id != staff)
        {
            return Err("PAYMENT_COLLECTOR_STAFF_MISMATCH".into());
        }
        *collecting_cashier = Some((payment_shift.clone(), staff));
    } else if input.collected_by.as_deref() == Some("cashier_drawer") {
        // A named collector shift this till does not have refused before as
        // free text from the currency lookup; it keeps refusing, with a code.
        let known: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id = ?1)",
                params![payment_shift],
                |row| row.get(0),
            )
            .map_err(crate::edit_settlement_recovery::storage_error)?;
        if !known {
            return Err("EDIT_PAYMENT_COLLECTOR_UNAVAILABLE".into());
        }
    }
    if crate::shifts::require_shift_operating_currency(conn, &payment_shift)? != currency {
        return Err("SHIFT_CURRENCY_MISMATCH".to_string());
    }
    if !input.currency.trim().is_empty()
        && normalize_currency_code(&input.currency).as_deref() != Some(currency.as_str())
    {
        return Err("PAYMENT_CURRENCY_MISMATCH".into());
    }
    Ok(currency)
}

pub(crate) fn prepare_local_payment_currency(
    conn: &Connection,
    payload: &mut Value,
) -> Result<(), String> {
    let mut input = build_payment_record_input(payload)?;
    input.order_id = resolve_order_id(conn, &input.order_id).unwrap_or(input.order_id);
    let mut collecting_cashier = None;
    let currency =
        resolve_local_payment_currency_and_collector(conn, &input, &mut collecting_cashier)?;
    let fields = payload.as_object_mut().ok_or("PAYMENT_INVALID_REQUEST")?;
    fields.insert("currency".to_string(), Value::String(currency));
    // This balance already includes the unpaid tip. Never increase the charge.
    if fields.remove("includeOutstandingTip") == Some(Value::Bool(true)) && input.tip_amount == 0.0
    {
        if let Ok(tip) = load_order_tip_capacity_cents(conn, &input.order_id) {
            if tip > 0 && tip <= Cents::round_half_even(input.amount).as_i64() {
                fields.insert("tipAmount".into(), serde_json::json!(tip as f64 / 100.0));
            }
        }
    }
    if let Some((shift, staff)) = collecting_cashier {
        // Freeze the validated collector before fiscal/card dispatch. Recovery
        // then retains this original context instead of a later active cashier.
        fields.insert("staffShiftId".into(), Value::String(shift));
        fields.insert("staffId".into(), Value::String(staff));
        fields.insert("collectedBy".into(), Value::String("cashier_drawer".into()));
    }
    Ok(())
}

fn insert_payment_row(conn: &Connection, values: impl rusqlite::Params) -> Result<(), String> {
    conn.execute(
        "INSERT INTO order_payments (
            id, order_id, method, amount, amount_cents, currency, status,
            cash_received, cash_received_cents, change_given, change_given_cents,
            transaction_ref, discount_amount, discount_amount_cents,
            tip_amount, tip_amount_cents, tip_recipient_role,
            tip_recipient_staff_id, tip_recipient_staff_shift_id,
            payment_origin, terminal_device_id,
            remote_payment_id, idempotency_key, staff_id, staff_shift_id, sync_status,
            sync_state, created_at, updated_at, table_session_id, seat_number, metadata
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?31, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21,
            ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?32
        )",
        values,
    )
    .map(|_| ())
    .map_err(crate::edit_settlement_recovery::storage_error)
}

/// Insert the canonical receipt without recording a collection or changing order state.
pub(crate) fn insert_applied_receipt_row(
    conn: &Connection,
    input: &PaymentRecordInput,
    options: &PaymentInsertOptions,
) -> Result<String, String> {
    // Contract guards for the one caller (the ledger-mirror restore): it must
    // hold a transaction and pass the server provenance. Never reached by a sale.
    if conn.is_autocommit() {
        return Err("PAYMENT_INVALID_REQUEST".into());
    }
    let provenance = options
        .applied_canonical_provenance
        .as_ref()
        .ok_or("PAYMENT_INVALID_REQUEST")?;
    let payment_id = options
        .payment_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    insert_payment_row(
        conn,
        params![
            payment_id,
            input.order_id,
            input.method,
            input.amount,
            Cents::round_half_even(input.amount).as_i64(),
            input.currency,
            None::<f64>,
            None::<i64>,
            None::<f64>,
            None::<i64>,
            input.transaction_ref,
            0.0,
            0i64,
            input.tip_amount,
            Cents::round_half_even(input.tip_amount).as_i64(),
            input.requested_tip_recipient_role,
            input.requested_tip_recipient_staff_id,
            input.requested_tip_recipient_staff_shift_id,
            "sync_reconstructed",
            None::<String>,
            options.remote_payment_id,
            input.idempotency_key,
            provenance.staff_id,
            provenance.staff_shift_id,
            "synced",
            "applied",
            options.created_at,
            options.updated_at,
            input.table_session_id,
            input.seat_number,
            "completed",
            provenance.metadata.as_ref().map(Value::to_string),
        ],
    )?;
    Ok(payment_id)
}

/// Only the two explicit manual TWINT contracts, without provider evidence.
pub(crate) fn valid_manual_twint_metadata(metadata: &Value) -> bool {
    let Some(fields) = metadata.as_object() else {
        return false;
    };
    metadata["provider"] == "twint"
        && ((fields.len() == 3
            && metadata["qr_mode"] == "shop_sticker"
            && metadata["confirmation"] == "none")
            || (fields.len() == 4
                && metadata["qr_mode"] == "static_qr_manual"
                && metadata["confirmation"] == "cashier"
                && matches!(
                    metadata["confirmation_action"].as_str(),
                    Some("confirm" | "skip")
                )))
}

pub(crate) fn record_drawer_collection(
    conn: &Connection,
    shift: &str,
    drawer: Option<&str>,
    method: &str,
    amount: f64,
    cents: i64,
    at: &str,
) -> Result<(), String> {
    let column = match method {
        "cash" => "total_cash_sales",
        "card" => "total_card_sales",
        _ => return Ok(()),
    };
    let changed = conn
        .execute(
            &format!(
                "UPDATE cash_drawer_sessions SET
            {column}=COALESCE({column},0)+?1,
            {column}_cents=COALESCE({column}_cents,0)+?2,
            updated_at=?3 WHERE staff_shift_id=?4 AND (?5 IS NULL OR id=?5)"
            ),
            params![amount, cents, at, shift, drawer],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    if drawer.is_some() && changed != 1 {
        return Err("PAID_EDIT_DRAWER_UNAVAILABLE".into());
    }
    Ok(())
}

pub(crate) fn record_payment_in_connection(
    conn: &Connection,
    input: &PaymentRecordInput,
    options: &PaymentInsertOptions,
) -> Result<RecordedPayment, String> {
    let is_folio = crate::hotel_folio::is_local(conn, &input.order_id)?;
    let mut folio_options = options.clone();
    if is_folio {
        folio_options.mark_order_sync_pending_on_owner_change = false;
    }
    let options = if is_folio { &folio_options } else { options };
    if let Some(provenance) = options.applied_canonical_provenance.as_ref() {
        if input.payment_origin != "sync_reconstructed"
            || options
                .remote_payment_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            || options.sync_status != "synced"
            || options.sync_state.as_deref() != Some("applied")
            || options.enqueue_sync
            || options.update_cash_drawer
            || options.sync_order_owner_with_payment
            || options.mark_order_sync_pending_on_owner_change
            || options.set_aside.is_some()
            || options.platform_settlement
            || provenance
                .metadata
                .as_ref()
                .is_some_and(|metadata| !metadata.is_object())
        {
            return Err("CANONICAL_PAYMENT_PROVENANCE_MODE_INVALID".into());
        }
    }
    if options.enqueue_sync {
        crate::edit_settlement_recovery::require_original_financial_attempt(
            conn,
            &input.order_id,
            input.idempotency_key.as_deref(),
        )?;
    }
    let mut resolved_input = input.clone();
    if options.platform_settlement {
        let kind = platform_settlement_kind(conn, &input.order_id)
            .ok_or("PLATFORM_SETTLEMENT_IDENTITY_INVALID")?;
        if input.method != "other"
            || input.payment_origin != "manual"
            || input.transaction_ref.as_deref()
                != Some(kind.transaction_ref(&input.order_id).as_str())
            || input.idempotency_key.as_deref()
                != Some(format!("platform-settle-{}", input.order_id).as_str())
            || input.tip_amount != 0.0
        {
            return Err("PLATFORM_SETTLEMENT_IDENTITY_INVALID".into());
        }
        let original =
            crate::fiscal::payload_builder::resolve_order_document_currency(conn, &input.order_id)?;
        if input.currency != original {
            return Err("PAYMENT_CURRENCY_MISMATCH".into());
        }
        resolved_input.currency = original;
    } else if options.reviewed_collector.is_some() {
        // Money already received belongs to the original ledger, even after checkout.
        if input.currency
            != crate::fiscal::payload_builder::resolve_order_document_currency(
                conn,
                &input.order_id,
            )?
        {
            return Err("PAYMENT_CURRENCY_MISMATCH".into());
        }
    } else if options.enqueue_sync {
        let mut collecting_cashier = None;
        resolved_input.currency =
            resolve_local_payment_currency_and_collector(conn, input, &mut collecting_cashier)?;
        if let Some((shift, staff)) = collecting_cashier {
            resolved_input.requested_staff_shift_id = Some(shift);
            resolved_input.requested_staff_id = Some(staff);
            resolved_input.collected_by = Some("cashier_drawer".into());
        }
    } else if crate::fiscal::payload_builder::normalize_currency_code(&input.currency).is_none() {
        return Err("PAYMENT_CURRENCY_UNAVAILABLE".into());
    }
    let input = &resolved_input;
    if input.method == "twint" && options.enqueue_sync {
        if !crate::db::order_payments_support_twint(conn)? {
            return Err("TWINT_PAYMENT_CAPABILITY_UNAVAILABLE".into());
        }
        let metadata = input
            .metadata
            .as_ref()
            .ok_or("TWINT_MANUAL_CONFIRMATION_REQUIRED")?;
        if input.currency != "CHF"
            || input.payment_origin != "manual"
            || !valid_manual_twint_metadata(metadata)
            || input
                .transaction_ref
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
            || input
                .idempotency_key
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
        {
            return Err("TWINT_MANUAL_CONFIRMATION_REQUIRED".to_string());
        }
        let prior: Option<(String, String, String, i64, String, String, Option<String>)> = conn.query_row(
            "SELECT id, order_id, method, COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER)), currency, status, metadata FROM order_payments WHERE idempotency_key = ?1",
            params![input.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
        ).optional().map_err(crate::edit_settlement_recovery::storage_error)?;
        if let Some((id, order, method, cents, currency, status, prior_metadata)) = prior {
            if order != input.order_id
                || method != "twint"
                || cents != Cents::round_half_even(input.amount).as_i64()
                || currency != "CHF"
                || status != "completed"
                || prior_metadata
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<Value>(value).ok())
                    .as_ref()
                    != Some(metadata)
            {
                return Err("TWINT_IDEMPOTENCY_CONFLICT".into());
            }
            return Ok(RecordedPayment {
                payment_id: id,
                payment_origin: "manual".into(),
                sync_status: "pending".into(),
                sync_state: "pending".into(),
            });
        }
        let retained = input
            .idempotency_key
            .as_deref()
            .map(|key| crate::unsaved_payments::load(conn, key))
            .transpose()?
            .flatten();
        let original_confirmed = match retained.as_ref() {
            Some(entry) if entry.is_manual_twint() && entry.currency.as_deref() == Some("CHF") => {
                retained_currency_matches_input(conn, entry, input)?
            }
            _ => false,
        };
        if crate::fiscal::payload_builder::resolve_store_currency_code(conn).as_deref()
            != Some("CHF")
            && !original_confirmed
        {
            return Err("TWINT_MANUAL_CONFIRMATION_REQUIRED".into());
        }
        let balance = load_order_payment_balance_snapshot(conn, &input.order_id)?;
        if balance.outstanding_amount <= 0.0
            || payment_coverage_contribution_cents(conn, input)?
                > Cents::round_half_even(balance.outstanding_amount).as_i64()
        {
            return Err("TWINT_AMOUNT_EXCEEDS_OUTSTANDING".into());
        }
    }
    let (
        supabase_id,
        order_type,
        branch_id,
        terminal_id,
        driver_id,
        order_staff_shift_id,
        order_staff_id,
        is_ghost,
        is_table_check,
    ): (
        Option<String>,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        bool,
    ) = conn
        .query_row(
            "SELECT
                supabase_id,
                COALESCE(order_type, 'dine-in'),
                COALESCE(branch_id, ''),
                COALESCE(terminal_id, ''),
                driver_id,
                staff_shift_id,
                staff_id,
                COALESCE(is_ghost, 0),
                (LOWER(COALESCE(order_type, 'dine-in')) = 'dine-in'
                 AND TRIM(COALESCE(table_session_id, '')) <> '')
             FROM orders
             WHERE id = ?1",
            params![input.order_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get::<_, i64>(7)? != 0,
                    row.get::<_, bool>(8)?,
                ))
            },
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => "PAYMENT_ORDER_NOT_FOUND".to_string(),
            other => crate::edit_settlement_recovery::storage_error(other),
        })?;

    if is_ghost {
        return Err("PAYMENT_GHOST_ORDER".into());
    }

    // Store collectability is decided by the platform's own disposition, NOT
    // by `orders.payment_status` (founder review, 16/09/2026).
    //
    // Before this, the only thing standing between the operator and a second
    // collection was the order reading `paid` — so a failed settlement, which
    // honestly downgrades the status, also re-opened the Collect button on
    // money efood/Wolt is already holding. That cash is unrecoverable at the
    // counter and invisible at the Z, because the second collection
    // reconciles perfectly.
    //
    // `method = 'other'` is how settlement itself is recorded
    // (`auto_settle_platform_order`), so only DRAWER tenders are refused:
    // prepaid money and platform-rider COD never enter this till, whatever
    // the order row says. A platform order OUR driver carries resolves to
    // `None` here and collects normally.
    // Only the native canonical mirror owner can supply these insert options.
    // payment_origin arrives in renderer input and cannot authorize a collection.
    let canonical_ecommerce_mirror = options
        .remote_payment_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
        && !options.enqueue_sync
        && !options.update_cash_drawer
        && options.sync_state.as_deref() == Some("applied")
        && options.sync_status == "synced";
    if !canonical_ecommerce_mirror && ecommerce_holds_payment(conn, &input.order_id)? {
        return Err(
            "ECOMMERCE_EXTERNAL_PAYMENT_REQUIRED: payment is handled in the online store".into(),
        );
    }
    if matches!(
        input.method.trim().to_ascii_lowercase().as_str(),
        "cash" | "card" | "twint"
    ) {
        if let Some(_kind) = platform_settlement_kind(conn, &input.order_id) {
            return Err(PLATFORM_HELD_COLLECTION_ERROR.into());
        }
        // Shared rule R4 (round 3 review, 01/10/2026; Android
        // `assertOrderIsStoreCollectable`): the server already refused a till
        // payment on this order because the platform holds its money (a
        // payment set aside as `platform_held`). Whatever this till's
        // metadata says, a new cash or card row (a collection, or "Record
        // the payment" from the dashboard or the Z) would be refused again
        // and set aside again: never taken here. A mirror of a row the
        // server itself holds (`sync_reconstructed`) is the server's record,
        // not a till collection.
        if !input
            .payment_origin
            .trim()
            .eq_ignore_ascii_case("sync_reconstructed")
            && order_has_platform_held_set_aside(conn, &input.order_id)
        {
            return Err(PLATFORM_HELD_COLLECTION_ERROR.into());
        }
    }

    let sync_state = options.sync_state.clone().unwrap_or_else(|| {
        if supabase_id.as_deref().unwrap_or("").trim().is_empty() {
            "waiting_parent".to_string()
        } else {
            "pending".to_string()
        }
    });
    let payment_id = options
        .payment_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let created_at = options
        .created_at
        .clone()
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let updated_at = options
        .updated_at
        .clone()
        .unwrap_or_else(|| created_at.clone());

    let keep_delivery_unassigned = order_type.eq_ignore_ascii_case("delivery")
        && driver_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none();

    // A screen's drawer default names the operator. Historical repairs carry
    // their own timestamp and retain the recorded collector.
    let delivery_cash = order_type.eq_ignore_ascii_case("delivery")
        && input.method == "cash"
        && options.enqueue_sync
        && input.payment_origin != "sync_reconstructed"
        && options.reviewed_collector.is_none()
        && options.created_at.is_none();
    let carrying_driver = driver_id
        .as_deref()
        .filter(|_| delivery_cash)
        .and_then(|driver| {
            order_ownership::delivery_cash_shift(conn, &input.order_id, driver)
                .map(|shift| (shift, driver.to_owned()))
        });
    let delivery_drawer = delivery_cash && carrying_driver.is_none();
    let explicit_cashier_drawer_shift =
        matches!(input.collected_by.as_deref(), Some("cashier_drawer"))
            && input
                .requested_staff_shift_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_some();

    // Mirrored/reconstructed payments ('sync_reconstructed' origin) describe
    // money that changed hands on ANOTHER terminal — e.g. a waiter phone that
    // collected cash at the table. They must keep the ORDER's own shift
    // attribution: routing them through resolve_order_owner stamped THIS
    // register's active cashier onto satellite money, pulling it into the
    // local drawer's expected cash before any handover (field 30/08, geminix
    // org — the +53€ that was never in the drawer). Every at-the-till flow
    // ('terminal' AND 'manual' origins) keeps today's ownership resolution.
    let mirrored_with_order_shift = input.payment_origin == "sync_reconstructed"
        && order_staff_shift_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some();

    let dine_in = order_type.eq_ignore_ascii_case("dine-in");
    let waiter_tip =
        dine_in && may_stamp_waiter_tip(input) && options.applied_canonical_provenance.is_none();
    // An explicitly selected table collector still owns untipped cash.
    let collecting_waiter = if is_table_check && options.enqueue_sync {
        active_table_waiter_collector(conn, input, &branch_id, &input.currency)
    } else {
        None
    };
    let (resolved_shift_id, resolved_staff_id) =
        if let Some(collector) = &options.reviewed_collector {
            collector.clone()
        } else if let Some(provenance) = options.applied_canonical_provenance.as_ref() {
            // A canonical receipt already names its collector. Missing historical
            // provenance stays unknown, even if this till has an active cashier.
            (
                provenance.staff_shift_id.clone(),
                provenance.staff_id.clone(),
            )
        } else if options.platform_settlement {
            // A later cashier or country change cannot take ownership of an old
            // platform receivable that is only now reaching this terminal.
            (order_staff_shift_id.clone(), order_staff_id.clone())
        } else if let Some((shift, driver)) = &carrying_driver {
            (Some(shift.clone()), Some(driver.clone()))
        } else if delivery_drawer {
            // A signed-in driver is not a drawer owner.
            conn.query_row(
                "SELECT s.id,s.staff_id FROM staff_shifts s
                 LEFT JOIN cash_drawer_sessions d ON d.staff_shift_id=s.id
                 WHERE s.branch_id=?2 AND s.role_type IN ('cashier','manager')
                   AND s.status='active' AND s.check_out_time IS NULL
                   AND s.closing_cash_amount IS NULL AND s.closing_cash_amount_cents IS NULL
                   AND d.closed_at IS NULL AND COALESCE(d.reconciled,0)=0
                   AND d.closing_amount IS NULL AND d.closing_amount_cents IS NULL
                 ORDER BY (s.id=?1) DESC, (s.terminal_id=?3) DESC,
                          (d.id IS NOT NULL) DESC, s.check_in_time DESC, s.id LIMIT 1",
                params![input.requested_staff_shift_id, branch_id, terminal_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or_default()
        } else if explicit_cashier_drawer_shift {
            let shift_id = input
                .requested_staff_shift_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string())
                .ok_or("PAYMENT_COLLECTOR_SHIFT_REQUIRED")?;
            let Some((role_type, shift_staff_id, _)) =
                load_shift_role_status_and_staff(conn, &shift_id)?
            else {
                return Err("EDIT_PAYMENT_COLLECTOR_UNAVAILABLE".into());
            };
            if role_type != "cashier" && role_type != "manager" {
                return Err("PAYMENT_COLLECTOR_NOT_DRAWER_OWNER".into());
            }
            let staff_id = input
                .requested_staff_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string())
                .or(Some(shift_staff_id));
            (Some(shift_id), staff_id)
        } else if let Some((shift_id, staff_id)) = collecting_waiter {
            (Some(shift_id), Some(staff_id))
        } else if mirrored_with_order_shift {
            (order_staff_shift_id.clone(), order_staff_id.clone())
        } else if keep_delivery_unassigned {
            (None, None)
        } else {
            order_ownership::resolve_order_owner(
                conn,
                &order_type,
                &branch_id,
                &terminal_id,
                driver_id.as_deref(),
                input
                    .requested_staff_shift_id
                    .as_deref()
                    .or(order_staff_shift_id.as_deref()),
                input
                    .requested_staff_id
                    .as_deref()
                    .or(order_staff_id.as_deref()),
            )?
        };
    let waiter_recipient = if waiter_tip {
        let tip_collector = if is_table_check {
            resolved_shift_id.as_deref()
        } else if explicit_cashier_drawer_shift {
            None
        } else {
            input.requested_staff_shift_id.as_deref().or_else(|| {
                resolved_shift_id
                    .as_deref()
                    .filter(|shift| Some(*shift) == order_staff_shift_id.as_deref())
            })
        };
        tip_collector.and_then(|collector| {
            resolve_waiter_tip_recipient(
                conn,
                input,
                &branch_id,
                &terminal_id,
                collector,
                is_table_check,
            )
        })
    } else {
        None
    };
    let (tip_recipient_role, tip_recipient_staff_id, tip_recipient_staff_shift_id) =
        if options.reviewed_collector.is_some() {
            // A later shift cannot take the original employee's tip.
            (
                input.requested_tip_recipient_role.clone(),
                input.requested_tip_recipient_staff_id.clone(),
                input.requested_tip_recipient_staff_shift_id.clone(),
            )
        } else if let Some((shift, staff)) = waiter_recipient {
            (Some("waiter".to_string()), Some(staff), Some(shift))
        } else {
            resolve_tip_recipient(
                conn,
                input,
                &order_type,
                &branch_id,
                &terminal_id,
                driver_id.as_deref(),
                resolved_shift_id.as_deref(),
                resolved_staff_id.as_deref(),
            )?
        };

    // A payment recorded set aside already failed this very check: it is kept
    // because its money moved, not because the order had room for it.
    if options.set_aside.is_none() {
        validate_payment_amount_against_outstanding(conn, input, options)?;
    }

    if options.sync_order_owner_with_payment
        && !is_table_check
        && !delivery_drawer
        && (resolved_shift_id != order_staff_shift_id || resolved_staff_id != order_staff_id)
    {
        let update_sql = if options.mark_order_sync_pending_on_owner_change {
            "UPDATE orders
             SET staff_shift_id = ?1,
                 staff_id = ?2,
                 sync_status = 'pending',
                 updated_at = ?3
             WHERE id = ?4"
        } else {
            "UPDATE orders
             SET staff_shift_id = ?1,
                 staff_id = ?2,
                 updated_at = ?3
             WHERE id = ?4"
        };
        conn.execute(
            update_sql,
            params![
                resolved_shift_id,
                resolved_staff_id,
                updated_at,
                input.order_id
            ],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    }

    // W4c dual-write: every monetary REAL column gets its `_cents` sibling
    // populated from the same input value via `Cents::round_half_even`.
    let amount_cents = Cents::round_half_even(input.amount).as_i64();
    let cash_received_cents = input
        .cash_received
        .map(|v| Cents::round_half_even(v).as_i64());
    let change_given_cents = input
        .change_given
        .map(|v| Cents::round_half_even(v).as_i64());
    let discount_amount_cents = Cents::round_half_even(input.discount_amount).as_i64();
    let tip_amount_cents = Cents::round_half_even(input.tip_amount).as_i64();
    let (payment_status, payment_metadata) = match options.set_aside.as_ref() {
        Some(set_aside) => (
            crate::payment_review::DUPLICATE_REVIEW_PAYMENT_STATUS,
            Some(
                serde_json::json!({
                    "duplicate_review": {
                        "reason": set_aside.reason.as_str(),
                        "server_payment_id": Value::Null,
                        "detected_at": created_at,
                        "previous_sync_state": Value::Null,
                        "amount_due_cents": set_aside.amount_due_cents,
                        "order_total_cents": set_aside.order_total_cents,
                        "order_settled_cents": set_aside.order_settled_cents,
                    }
                })
                .to_string(),
            ),
        ),
        None => (
            "completed",
            if let Some(provenance) = options.applied_canonical_provenance.as_ref() {
                provenance.metadata.as_ref().map(Value::to_string)
            } else if input.method == "twint" || options.reviewed_collector.is_some() {
                input.metadata.as_ref().map(Value::to_string)
            } else {
                manual_card_admission_metadata(input).map(|metadata| metadata.to_string())
            },
        ),
    };
    insert_payment_row(
        conn,
        params![
            payment_id,
            input.order_id,
            input.method,
            input.amount,
            amount_cents,
            input.currency,
            input.cash_received,
            cash_received_cents,
            input.change_given,
            change_given_cents,
            input.transaction_ref,
            input.discount_amount,
            discount_amount_cents,
            input.tip_amount,
            tip_amount_cents,
            tip_recipient_role,
            tip_recipient_staff_id,
            tip_recipient_staff_shift_id,
            input.payment_origin,
            input.terminal_device_id,
            options.remote_payment_id,
            input.idempotency_key,
            resolved_staff_id,
            resolved_shift_id,
            options.sync_status,
            sync_state,
            created_at,
            updated_at,
            input.table_session_id,
            input.seat_number,
            payment_status,
            payment_metadata,
        ],
    )?;

    if options.applied_canonical_provenance.is_some()
        && input.method == "cash"
        && order_type.eq_ignore_ascii_case("delivery")
    {
        if let Some(driver) = driver_id.as_deref() {
            if let Some(shift) = order_ownership::delivery_cash_shift(conn, &input.order_id, driver)
            {
                order_ownership::move_delivery_receipts(
                    conn,
                    &input.order_id,
                    (&branch_id, order_staff_shift_id.as_deref()),
                    (&shift, driver),
                    true,
                    Some(&payment_id),
                    &updated_at,
                )?;
            }
        }
    }

    if input.register_card_pending
        && input.method == "card"
        && input.payment_origin == "manual"
        && options.set_aside.is_none()
    {
        // Local reminder only. It is committed with the receipt and never sent to a device.
        crate::db::set_setting(conn, "register_card_pending", &payment_id, &branch_id)?;
    }

    for item in &input.items {
        let item_id = Uuid::new_v4().to_string();
        // W4c dual-write: populate `item_amount_cents` alongside REAL.
        let item_amount_cents = Cents::round_half_even(item.item_amount).as_i64();
        conn.execute(
            "INSERT INTO payment_items (id, payment_id, order_id, item_index, item_name, item_quantity, item_amount, item_amount_cents, order_item_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                item_id,
                payment_id,
                input.order_id,
                item.item_index,
                item.item_name,
                item.item_quantity,
                item.item_amount,
                item_amount_cents,
                item.order_item_id,
            ],
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    }

    if options.set_aside.is_some() {
        // Counted nowhere: the order's payment state, the driver's earning
        // and the drawer (options) stay exactly as they were.
        return Ok(RecordedPayment {
            payment_id,
            payment_origin: input.payment_origin.clone(),
            sync_status: options.sync_status.clone(),
            sync_state,
        });
    }

    recompute_order_payment_state(conn, &input.order_id, &updated_at, &payment_id)?;
    if is_folio && options.enqueue_sync {
        let balance = load_order_payment_balance_snapshot(conn, &input.order_id)?;
        if balance.outstanding_amount <= 0.0 {
            crate::fiscal::dispatcher::enqueue_for_order(conn, &input.order_id)?;
        }
    }

    if order_type.eq_ignore_ascii_case("delivery")
        && options.applied_canonical_provenance.is_none()
        && input.collected_by.as_deref() == Some("driver_shift")
        && (input.method != "cash" || carrying_driver.is_some())
    {
        match input.method.as_str() {
            "cash" => {
                // Checkout reads receipts. A missing or stale earning must
                // never roll the payment back.
                let _ = conn.execute(
                    "UPDATE driver_earnings
                     SET cash_collected = COALESCE(cash_collected, 0) + ?1,
                         cash_collected_cents = COALESCE(cash_collected_cents, 0) + ?2,
                         cash_to_return = COALESCE(cash_to_return, 0) + ?1,
                         cash_to_return_cents = COALESCE(cash_to_return_cents, 0) + ?2,
                         payment_method = CASE
                            WHEN COALESCE(card_amount, 0) > 0 THEN 'mixed'
                            ELSE 'cash'
                         END,
                         updated_at = ?3
                     WHERE order_id = ?4 AND staff_shift_id = ?5 AND driver_id = ?6
                       AND COALESCE(settled, 0) = 0
                       AND COALESCE(is_transferred, 0) = 0",
                    params![
                        input.amount,
                        amount_cents,
                        updated_at,
                        input.order_id,
                        resolved_shift_id,
                        resolved_staff_id
                    ],
                );
            }
            "card" => {
                // W4c dual-write: mirror card_amount onto cents.
                let updated = conn
                    .execute(
                        "UPDATE driver_earnings
                     SET card_amount = COALESCE(card_amount, 0) + ?1,
                         card_amount_cents = COALESCE(card_amount_cents, 0) + ?2,
                         payment_method = CASE
                            WHEN COALESCE(cash_collected, 0) > 0 THEN 'mixed'
                            ELSE 'card'
                         END,
                         updated_at = ?3
                     WHERE order_id = ?4
                       AND COALESCE(settled, 0) = 0
                       AND COALESCE(is_transferred, 0) = 0",
                        params![input.amount, amount_cents, updated_at, input.order_id],
                    )
                    .map_err(crate::edit_settlement_recovery::storage_error)?;
                if updated == 0 {
                    return Err("PAYMENT_DRIVER_EARNING_REQUIRED".into());
                }
            }
            _ => {}
        }
    }

    if options.update_cash_drawer {
        if let Some(ref sid) = resolved_shift_id {
            record_drawer_collection(
                conn,
                sid,
                None,
                &input.method,
                input.amount,
                amount_cents,
                &updated_at,
            )?;
        }
    }

    if options.enqueue_sync {
        let queue_status = if sync_state == "waiting_parent" {
            "deferred"
        } else {
            "pending"
        };
        // W4d-i: additive cents emission alongside legacy float keys.
        // Admin-dashboard still reads the float keys; cents keys are
        // forward-compat for the wire-format cutover follow-up.
        // A manual card sends the admission its row kept, nothing else.
        let queued_metadata =
            manual_card_admission_metadata(input).or_else(|| input.metadata.clone());
        let collected_by = if carrying_driver.is_some() {
            Some("driver_shift")
        } else if delivery_drawer && resolved_shift_id.is_some() {
            Some("cashier_drawer")
        } else {
            input.collected_by.as_deref()
        };
        let sync_payload = serde_json::json!({
            "paymentId": payment_id,
            "orderId": input.order_id,
            "method": input.method,
            "amount": input.amount,
            "amount_cents": Cents::round_half_even(input.amount).as_i64(),
            "tipAmount": input.tip_amount,
            "tip_amount": input.tip_amount,
            "tip_amount_cents": Cents::round_half_even(input.tip_amount).as_i64(),
            "tipRecipientRole": tip_recipient_role,
            "tip_recipient_role": tip_recipient_role,
            "tipRecipientStaffId": tip_recipient_staff_id,
            "tip_recipient_staff_id": tip_recipient_staff_id,
            "tipRecipientStaffShiftId": tip_recipient_staff_shift_id,
            "tip_recipient_staff_shift_id": tip_recipient_staff_shift_id,
            "currency": input.currency,
            "metadata": queued_metadata,
            "cashReceived": input.cash_received,
            "cash_received_cents": input.cash_received
                .map(|v| Cents::round_half_even(v).as_i64()),
            "changeGiven": input.change_given,
            "change_given_cents": input.change_given
                .map(|v| Cents::round_half_even(v).as_i64()),
            "transactionRef": input.transaction_ref,
            "discountAmount": input.discount_amount,
            "discount_amount_cents": Cents::round_half_even(input.discount_amount).as_i64(),
            "paymentOrigin": input.payment_origin,
            "terminalDeviceId": input.terminal_device_id,
            "tableSessionId": input.table_session_id,
            "table_session_id": input.table_session_id,
            "seatNumber": input.seat_number,
            "seat_number": input.seat_number,
            "collectedBy": collected_by,
            "staffId": resolved_staff_id,
            "staffShiftId": resolved_shift_id,
            "items": build_payment_items_json(&input.items),
        });
        crate::sync::upsert_payment_sync_queue_row(
            conn,
            &payment_id,
            &sync_payload.to_string(),
            queue_status,
            0,
            None,
            None,
            None,
            &updated_at,
        )
        .map_err(crate::edit_settlement_recovery::storage_message)?;
        if let Some((shift, driver)) = &carrying_driver {
            // The first upload already names the driver. A later unsent move
            // must start with that same collector, even after a week offline.
            crate::sync_queue::queue_delivery_cash(
                conn,
                &payment_id,
                order_ownership::cash_collector(driver, shift, true),
            );
        }
        // Wave 5 Session 7 PR 0: removed the defensive
        // `DELETE FROM parity_sync_queue WHERE table_name = 'payments'`
        // that used to sit here — with the producer cutover it would
        // delete the very row `upsert_payment_sync_queue_row` just
        // enqueued (`table_name='payments'` is now the canonical key,
        // not a legacy-shape marker). `sync_queue::clear_unsynced_items`
        // inside the producer already clears stale pending rows
        // atomically with the enqueue.
    }

    Ok(RecordedPayment {
        payment_id,
        payment_origin: input.payment_origin.clone(),
        sync_status: options.sync_status.clone(),
        sync_state,
    })
}

// ---------------------------------------------------------------------------
// Record payment
// ---------------------------------------------------------------------------

/// Record a payment for an order.
///
/// Inserts into `order_payments`, updates the order's `payment_status`
/// and `payment_method`, and enqueues a sync entry.
/// THE-437: how a food-delivery platform order settles from the store's side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PlatformSettlementKind {
    /// The customer paid the platform online — the money arrives by bank
    /// settlement, never through this till.
    PrepaidOnline,
    /// Cash on delivery collected by the PLATFORM's own rider — same as
    /// prepaid from the store's point of view: the platform banks it.
    /// COD carried by the STORE's driver is deliberately NOT here; that cash
    /// really does enter the drawer through the normal collection flow.
    PlatformCollectedCod,
}

impl PlatformSettlementKind {
    /// Order-specific reference: sync forwards transaction_ref as the server's
    /// org-wide `external_transaction_id`, so a constant here would 409 every
    /// settlement after the first. The Z-report classifier matches on the
    /// `platform_settlement:{kind}` prefix.
    fn transaction_ref(self, order_id: &str) -> String {
        match self {
            PlatformSettlementKind::PrepaidOnline => {
                format!("platform_settlement:online:{order_id}")
            }
            PlatformSettlementKind::PlatformCollectedCod => {
                format!("platform_settlement:cod:{order_id}")
            }
        }
    }
}

/// Reads the order's platform payment disposition from
/// `ghost_metadata.food_delivery` (written by the aggregator ingest, PR #155).
/// Returns None for non-platform orders and for platform COD carried by the
/// store's own driver — those must go through real payment collection.
pub(crate) fn platform_settlement_kind(
    conn: &Connection,
    order_id: &str,
) -> Option<PlatformSettlementKind> {
    let (plugin, external_order_id, ghost_metadata): (String, String, String) = conn
        .query_row(
            "SELECT COALESCE(plugin, ''), COALESCE(external_plugin_order_id, ''),
                    COALESCE(ghost_metadata, '')
             FROM orders WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()?;

    let food_delivery = serde_json::from_str::<Value>(&ghost_metadata)
        .ok()
        .and_then(|value| value.get("food_delivery").cloned());
    // A platform order announces itself through any of: a recognized plugin
    // id, a provider-side order id, or the aggregator metadata the ingest
    // writes. Legacy local rows can miss the first two — the realtime ingest
    // read the broadcast's `plugin` field while the server column is
    // `platform`, and databases predating migrate_v75 had no
    // external_plugin_order_id column at all — so the metadata alone must be
    // sufficient (live diagnosis, a live shop 31/08/2026: every efood
    // order classified as non-platform and THE-437 never settled).
    let is_platform_order = crate::print::is_food_delivery_plugin(&plugin)
        || !external_order_id.trim().is_empty()
        || food_delivery.is_some();
    if !is_platform_order {
        return None;
    }

    let food_delivery = food_delivery?;
    let prepaid = food_delivery.get("prepaid").and_then(Value::as_bool) == Some(true);
    let method = food_delivery
        .get("payment_method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let provider = food_delivery
        .get("delivery_provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if prepaid || method == "online" {
        return Some(PlatformSettlementKind::PrepaidOnline);
    }
    if method == "cash" && provider == "platform_delivery" {
        return Some(PlatformSettlementKind::PlatformCollectedCod);
    }
    None
}

/// Automatic assignment cash requires an explicit, consistent store-driver declaration.
pub(crate) fn platform_declares_store_driver_cash(conn: &Connection, order_id: &str) -> bool {
    let Some((plugin, food_delivery)) = platform_food_delivery(conn, order_id) else {
        return false;
    };
    let store_driver = food_delivery
        .get("delivery_provider")
        .and_then(Value::as_str)
        == Some("vendor_delivery");
    let consistent_daas = if plugin == "box" {
        food_delivery.get("box_daas") == Some(&Value::Bool(false))
            && food_delivery
                .get("box_daas_declared")
                .is_none_or(|declared| declared.as_str() == Some("absent"))
    } else {
        matches!(
            food_delivery.get("box_daas"),
            None | Some(Value::Bool(false))
        )
    };
    store_driver
        && consistent_daas
        && food_delivery.get("payment_type").is_none_or(|tender| {
            tender
                .as_str()
                .is_some_and(|method| method.trim().eq_ignore_ascii_case("cash"))
        })
        && platform_cash_is_store_collectable(conn, order_id, &food_delivery)
}

fn is_vendor_delivery(food_delivery: &serde_json::Map<String, Value>) -> bool {
    food_delivery
        .get("delivery_provider")
        .and_then(Value::as_str)
        == Some("vendor_delivery")
}

/// Read the declared fleet as in shared/platforms/order-cancellation.ts.
pub(crate) fn platform_uses_store_driver(
    platform: &str,
    food_delivery: &serde_json::Map<String, Value>,
) -> bool {
    if crate::platforms::normalize_platform_slug(platform).as_deref() == Some("box") {
        if let Some(daas) = food_delivery.get("box_daas").and_then(Value::as_bool) {
            return !daas;
        }
    }
    is_vendor_delivery(food_delivery)
}

pub(crate) fn platform_delivery_uses_store_driver(
    platform: &str,
    order_type: &str,
    food_delivery: &serde_json::Map<String, Value>,
) -> bool {
    order_type == "delivery"
        && crate::platforms::is_external_delivery_platform(platform)
        && platform_uses_store_driver(platform, food_delivery)
}

pub(crate) fn platform_food_delivery(
    conn: &Connection,
    order_id: &str,
) -> Option<(String, serde_json::Map<String, Value>)> {
    let (plugin, metadata) = conn
        .query_row(
            "SELECT COALESCE(plugin, ''), COALESCE(ghost_metadata, '') FROM orders WHERE id = ?1",
            [order_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .ok()?;
    if !crate::platforms::is_external_delivery_platform(&plugin) {
        return None;
    }
    Some((
        crate::platforms::normalize_platform_slug(&plugin)?,
        food_delivery_from_metadata(metadata)?,
    ))
}

pub(crate) fn food_delivery_from_metadata(
    metadata: String,
) -> Option<serde_json::Map<String, Value>> {
    let food_delivery =
        read_platform_cash_record(Value::String(metadata))?.remove("food_delivery")?;
    read_platform_cash_record(food_delivery)
}

fn platform_cash_is_store_collectable(
    conn: &Connection,
    order_id: &str,
    food_delivery: &serde_json::Map<String, Value>,
) -> bool {
    matches!(
        food_delivery.get("prepaid"),
        None | Some(Value::Null | Value::Bool(false))
    ) && food_delivery
        .get("payment_method")
        .and_then(Value::as_str)
        .is_some_and(|method| method.trim().eq_ignore_ascii_case("cash"))
        && order_money_is_store_collectable(conn, order_id)
}

/// Platform snapshots can encode each metadata object as JSON text.
fn read_platform_cash_record(mut value: Value) -> Option<serde_json::Map<String, Value>> {
    loop {
        match value {
            Value::Object(fields) => return Some(fields),
            Value::String(raw) => value = serde_json::from_str(&raw).ok()?,
            _ => return None,
        }
    }
}

/// Does the store itself collect this order's money? The shared contract
/// (`shared/platforms/payment-coverage.ts` `isStoreCollectableOrder`, founder
/// review 16/09/2026: "unknown means ask the operator, never assume"), as on
/// Android: no only on real evidence that the delivery platform holds it,
/// that is its disposition ([`platform_settlement_kind`]: prepaid online, or
/// cash the platform's own rider collected) or the server's refusal of a
/// till payment on it ([`order_has_platform_held_set_aside`], shared rule
/// R4). Yes for every store order, a platform order the store's own driver
/// carries, and a platform order whose disposition this till does not know.
///
/// Symptom before (round 3 review, 01/10/2026): desktop also answered no for
/// a platform order of unknown disposition (a marketplace slug or an external
/// id without `ghost_metadata.food_delivery`), so such an order labelled paid
/// with no payment record was cancelled here and refused on Android; and the
/// `platform_held` set-aside was ignored, so the cancel of an order the
/// server had called platform-held was refused as "record the payment".
pub(crate) fn order_money_is_store_collectable(conn: &Connection, order_id: &str) -> bool {
    !ecommerce_holds_payment(conn, order_id).unwrap_or(true)
        && platform_settlement_kind(conn, order_id).is_none()
        && !order_has_platform_held_set_aside(conn, order_id)
}

pub(crate) fn ecommerce_disposition(
    conn: &Connection,
    order_id: &str,
) -> Result<Option<String>, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT ghost_metadata FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(|_| "ECOMMERCE_METADATA_UNAVAILABLE".to_string())?;
    let Some(raw) = raw.as_deref().filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let metadata: Value =
        serde_json::from_str(raw).map_err(|_| "ECOMMERCE_METADATA_UNAVAILABLE".to_string())?;
    if metadata.is_null() {
        return Ok(None);
    }
    if !metadata.is_object() {
        return Err("ECOMMERCE_METADATA_UNAVAILABLE".into());
    }
    let Some(ecommerce) = metadata.get("ecommerce").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if !ecommerce.is_object() {
        return Err("ECOMMERCE_METADATA_UNAVAILABLE".into());
    }
    if !matches!(
        ecommerce.get("provider").and_then(Value::as_str),
        Some("woocommerce" | "shopify")
    ) {
        return Ok(None);
    }
    Ok(Some(
        ecommerce
            .get("payment_disposition")
            .and_then(Value::as_str)
            .unwrap_or("awaiting_external")
            .to_string(),
    ))
}

pub(crate) fn ecommerce_holds_payment(conn: &Connection, order_id: &str) -> Result<bool, String> {
    Ok(ecommerce_disposition(conn, order_id)?.is_some_and(|value| value != "merchant_cod"))
}

pub(crate) fn ensure_ecommerce_order_mutation_allowed(
    conn: &Connection,
    order_id: &str,
    next_status: Option<&str>,
) -> Result<(), String> {
    if ecommerce_disposition(conn, order_id)?.is_none() {
        return Ok(());
    }
    if let Some(next) = next_status {
        let current: String = conn
            .query_row(
                "SELECT status FROM orders WHERE id = ?1",
                params![order_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("read ecommerce order status: {error}"))?;
        let final_statuses = ["cancelled", "canceled", "refunded"];
        if next == current
            || (!final_statuses.contains(&next) && !final_statuses.contains(&current.as_str()))
        {
            return Ok(());
        }
    }
    Err(
        "ECOMMERCE_ORDER_ROUTE_REQUIRED: edit, cancel or refund this order in the online store"
            .into(),
    )
}

pub(crate) fn ensure_ecommerce_payment_reversal_allowed(
    conn: &Connection,
    payment_id: &str,
) -> Result<(), String> {
    let reference: Option<String> = conn
        .query_row(
            "SELECT transaction_ref FROM order_payments WHERE id = ?1",
            params![payment_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("read ecommerce payment receipt: {error}"))?;
    if reference.is_some_and(|value| {
        (value.starts_with("woocommerce:") && value.ends_with(":payment"))
            || (value.starts_with("shopify:") && value.contains(":transaction:"))
    }) {
        return Err(
            "ECOMMERCE_EXTERNAL_PAYMENT_REQUIRED: refund the original online payment".into(),
        );
    }
    Ok(())
}

/// The completed cash/card rows on an order the PLATFORM settles.
///
/// Eligibility is the order's own disposition, never a guess:
/// [`platform_settlement_kind`] answers `Some` only for prepaid-online and
/// platform-rider COD — the two cases where the store's own terminal cannot
/// have taken the money, which is exactly why [`record_payment`] already
/// REFUSES a fresh drawer tender on them. A completed cash/card row on such an
/// order is therefore a mistake, or predates that refusal; either way it is the
/// row that counts the same euros twice at close, once as bank settlement and
/// once as drawer takings.
///
/// Returns an empty vector for every other order, so a caller cannot use this
/// to reach money the store really did collect.
pub(crate) fn platform_held_drawer_payment_ids(
    conn: &Connection,
    order_id: &str,
) -> Result<Vec<String>, String> {
    if platform_settlement_kind(conn, order_id).is_none() {
        return Ok(Vec::new());
    }

    let mut statement = conn
        .prepare(
            "SELECT id
             FROM order_payments
             WHERE order_id = ?1
               AND status = 'completed'
               AND LOWER(TRIM(COALESCE(method, ''))) IN ('cash', 'card')
             ORDER BY created_at ASC, id ASC",
        )
        .map_err(|e| format!("prepare platform-held drawer rows: {e}"))?;
    let rows = statement
        .query_map(params![order_id], |row| row.get::<_, String>(0))
        .map_err(|e| format!("query platform-held drawer rows: {e}"))?;

    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read platform-held drawer rows: {e}"))
}

/// THE-437: settle a platform-settled order automatically when it is marked
/// delivered/completed. The operator must never be asked to "collect" money
/// the platform is holding — prepaid orders and COD carried by the platform's
/// rider both arrive by bank settlement. Records the outstanding balance as
/// `method='other'`, which by construction never credits
/// `cash_drawer_sessions.total_cash_sales`, so the drawer expectation stays
/// untouched. Returns Ok(true) when a payment row was written.
pub(crate) fn auto_settle_platform_order(
    conn: &Connection,
    order_id: &str,
) -> Result<bool, String> {
    let Some(kind) = platform_settlement_kind(conn, order_id) else {
        return Ok(false);
    };
    // A cancelled or refunded order is never settled here (item D8,
    // 01/10/2026): a stale Ready on an order the platform cancelled could
    // record a settlement on a cancelled order. The server's own settlement
    // row, when there is one, is mirrored like any other payment.
    let order_status: Option<String> = conn
        .query_row(
            "SELECT LOWER(TRIM(COALESCE(status, ''))) FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load order status before platform settlement: {e}"))?;
    if matches!(
        order_status.as_deref(),
        Some("cancelled" | "canceled" | "refunded" | "declined" | "rejected")
    ) {
        return Ok(false);
    }
    let snapshot = load_order_payment_balance_snapshot(conn, order_id)?;
    if Cents::round_half_even(snapshot.outstanding_amount).as_i64() <= 0 {
        return Ok(false);
    }

    let input = PaymentRecordInput {
        order_id: order_id.to_string(),
        method: "other".to_string(),
        amount: snapshot.outstanding_amount,
        currency: crate::fiscal::payload_builder::resolve_order_document_currency(conn, order_id)?,
        tip_amount: 0.0,
        cash_received: None,
        change_given: None,
        transaction_ref: Some(kind.transaction_ref(order_id)),
        idempotency_key: Some(format!("platform-settle-{order_id}")),
        discount_amount: 0.0,
        payment_origin: "manual".to_string(),
        terminal_device_id: None,
        table_session_id: None,
        seat_number: None,
        requested_staff_id: None,
        requested_staff_shift_id: None,
        table_collector_shift_id: None,
        requested_tip_recipient_role: None,
        requested_tip_recipient_staff_id: None,
        requested_tip_recipient_staff_shift_id: None,
        collected_by: None,
        metadata: None,
        register_card_pending: false,
        items: Vec::new(),
    };

    // The sync path can call this from inside an open transaction; only manage
    // one of our own when the connection is in autocommit mode.
    let own_transaction = conn.is_autocommit();
    if own_transaction {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin platform settlement: {e}"))?;
    }
    let outcome =
        record_payment_in_connection(conn, &input, &PaymentInsertOptions::platform_settlement());
    match outcome {
        Ok(_) => {
            if own_transaction {
                conn.execute_batch("COMMIT")
                    .map_err(|e| format!("commit platform settlement: {e}"))?;
            }
            Ok(true)
        }
        Err(error) => {
            if own_transaction {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(error)
        }
    }
}

/// Verify the platform payment and the remaining balance using the ledger.
pub(crate) fn verified_platform_settlement_ids(
    conn: &Connection,
    order_id: &str,
) -> Result<Vec<String>, String> {
    if Cents::round_half_even(
        load_order_payment_balance_snapshot(conn, order_id)?.outstanding_amount,
    )
    .as_i64()
        > 0
    {
        return Err("PLATFORM_SETTLEMENT_NOT_VERIFIED".into());
    }
    let settlement = platform_settlement_row_sql("p");
    let mut statement = conn
        .prepare(&format!(
            "SELECT p.id FROM order_payments p
         WHERE p.order_id = ?1 AND p.status = 'completed' AND {settlement}
         ORDER BY p.id"
        ))
        .map_err(|e| e.to_string())?;
    let ids = statement
        .query_map([order_id], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    if ids.is_empty() {
        return Err("PLATFORM_SETTLEMENT_NOT_VERIFIED".into());
    }
    Ok(ids)
}

/// The tender a kiosk customer chose (`ghost_metadata.kiosk.paymentMethod`)
/// when the store itself takes that money at its counter: `cash` or `card`,
/// on a kiosk order that is not a table, room or delivery order. `None` for
/// everything else, so no other order is ever touched by
/// [`auto_record_kiosk_requested_payment`]. A table check is settled through
/// its table, a room order through its folio, and a delivery order by the
/// driver who carries it ([`kiosk_delivery_requested_tender`]). Android
/// mirrors this in `shared/pos/orders/kiosk-order.ts`.
pub(crate) fn kiosk_requested_tender(
    raw_metadata: Option<&str>,
    order_type: &str,
    table_session_id: Option<&str>,
) -> Option<&'static str> {
    let (entry_mode, method) = kiosk_entry_and_tender(raw_metadata)?;
    if matches!(entry_mode.as_str(), "table" | "room" | "delivery")
        || order_type.trim().eq_ignore_ascii_case("delivery")
        || table_session_id.is_some_and(|id| !id.trim().is_empty())
    {
        return None;
    }
    Some(method)
}

/// The tender a kiosk customer chose for a DELIVERY the store's own driver
/// carries: `cash` or `card`. The driver takes that money at the door, so it
/// is recorded on the driver's shift when the order is given to the driver
/// (`platform_cash_assignment`), never in the cashier's drawer.
pub(crate) fn kiosk_delivery_requested_tender(
    raw_metadata: Option<&str>,
    order_type: &str,
    table_session_id: Option<&str>,
) -> Option<&'static str> {
    let (entry_mode, method) = kiosk_entry_and_tender(raw_metadata)?;
    if matches!(entry_mode.as_str(), "table" | "room")
        || !order_type.trim().eq_ignore_ascii_case("delivery")
        || table_session_id.is_some_and(|id| !id.trim().is_empty())
    {
        return None;
    }
    Some(method)
}

fn kiosk_entry_and_tender(raw_metadata: Option<&str>) -> Option<(String, &'static str)> {
    let metadata: Value = serde_json::from_str(raw_metadata?.trim()).ok()?;
    let kiosk = metadata.get("kiosk")?.as_object()?;
    let entry_mode = kiosk
        .get("entryMode")
        .or_else(|| kiosk.get("entry_mode"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let method = kiosk
        .get("paymentMethod")
        .or_else(|| kiosk.get("payment_method"))
        .and_then(Value::as_str)?
        .trim()
        .to_ascii_lowercase();
    match method.as_str() {
        "cash" => Some((entry_mode, "cash")),
        "card" => Some((entry_mode, "card")),
        _ => None,
    }
}

/// The card terminal answer that makes a card a plain record, when this till
/// kept one (the admin reviews a manual card by it).
pub(crate) fn manual_card_metadata(conn: &Connection) -> Option<Value> {
    crate::device_admission::last_known(conn, crate::device_admission::CARD_TERMINAL).map(
        |admission| {
            serde_json::json!({
                "payment_origin": "manual",
                "admission_basis": "cached",
                "admission_checked_at": admission.fetched_at,
            })
        },
    )
}

pub(crate) fn unpaid_order_header_sql(column: &str) -> String {
    format!("LOWER(TRIM(COALESCE({column}, ''))) IN ('', 'pending', 'unpaid')")
}

/// Founder, 09/11/2026 (a live shop): «θα έπρεπε να καταγράφεται
/// μετρητά/κάρτα ανάλογα τι έχει επιλέξει ο πελάτης, και όταν το κατάστημα
/// την στέλνει στις ολοκληρωμένες σημαίνει πως έχει πληρωθεί χωρίς να
/// χρειάζεται έξτρα κουμπιά.» A kiosk order paid at the counter is completed
/// as paid with the tender the customer chose on the kiosk.
///
/// Symptom before: the order completed only after the cashier collected it
/// again through the payment screen (desktop) or ended completed and unpaid
/// (Android «Complete anyway»), and the unpaid kiosk orders held the Z.
///
/// Runs where [`auto_settle_platform_order`] runs, before the payment
/// blockers of a completed/delivered transition. It records one ordinary
/// till payment (the payment row first, then the paid label, as every
/// collection) only when all of these hold, and otherwise leaves the order
/// to the normal collection:
/// - [`kiosk_requested_tender`] names cash or card;
/// - the order is open, labelled unpaid (`pending`/`unpaid`) and has no
///   payment row at all (a partly paid order is collected normally; a paid
///   label with no local row keeps its missing-payment blocker);
/// - card: no card-terminal plugin is admitted on this till (founder
///   01/11/2026: without one, card is a plain record, like cash; with one,
///   the terminal must charge it). Only the mark already kept decides; no
///   network;
/// - no fiscal cash register is admitted (its checkout prints the fiscal
///   document, which only the normal collection runs).
///
/// The drawer is the default. Assigned delivery cash follows the driver.
/// The key `kiosk-requested-{order_id}` makes a retry the
/// same payment. Returns Ok(true) when a payment row was written.
pub(crate) fn auto_record_kiosk_requested_payment(
    conn: &Connection,
    order_id: &str,
) -> Result<bool, String> {
    let row: Option<(Option<String>, String, String, Option<String>, bool)> = conn
        .query_row(
            &format!(
                "SELECT ghost_metadata, COALESCE(order_type, ''),
                    LOWER(TRIM(COALESCE(status, ''))), table_session_id,
                    {}
                 FROM orders WHERE id = ?1",
                unpaid_order_header_sql("payment_status")
            ),
            params![order_id],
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
        .map_err(|e| format!("load kiosk order before recording its tender: {e}"))?;
    let Some((metadata, order_type, status, table_session_id, unpaid_header)) = row else {
        return Ok(false);
    };
    // Only an order nobody has been paid for yet. A paid or partly paid label
    // whose local rows are missing is a missing-payment case: it keeps its
    // blocker and is restored from the server or recorded by a manager, never
    // collected again here as new money in today's drawer (PR #432 review).
    if !unpaid_header {
        return Ok(false);
    }
    let Some(method) = kiosk_requested_tender(
        metadata.as_deref(),
        &order_type,
        table_session_id.as_deref(),
    ) else {
        return Ok(false);
    };
    if matches!(
        status.as_str(),
        "cancelled" | "canceled" | "refunded" | "declined" | "rejected"
    ) {
        return Ok(false);
    }
    if method == "card"
        && crate::device_admission::is_admitted(conn, crate::device_admission::CARD_TERMINAL)
    {
        return Ok(false);
    }
    if crate::device_admission::is_admitted(conn, crate::device_admission::CASH_REGISTER) {
        return Ok(false);
    }
    if !order_money_is_store_collectable(conn, order_id) {
        return Ok(false);
    }
    let any_payment_row: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM order_payments WHERE order_id = ?1)",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("read kiosk order payments: {e}"))?;
    if any_payment_row {
        return Ok(false);
    }
    let snapshot = load_order_payment_balance_snapshot(conn, order_id)?;
    if snapshot.completed_payment_count != 0
        || Cents::round_half_even(snapshot.net_paid).as_i64() != 0
        || Cents::round_half_even(snapshot.outstanding_amount).as_i64() <= 0
    {
        return Ok(false);
    }

    let metadata = if method == "card" {
        manual_card_metadata(conn)
    } else {
        None
    };
    let input = PaymentRecordInput {
        order_id: order_id.to_string(),
        method: method.to_string(),
        amount: snapshot.outstanding_amount,
        currency: String::new(),
        tip_amount: 0.0,
        cash_received: None,
        change_given: None,
        transaction_ref: None,
        idempotency_key: Some(format!("kiosk-requested-{order_id}")),
        discount_amount: 0.0,
        payment_origin: "manual".to_string(),
        terminal_device_id: None,
        table_session_id: None,
        seat_number: None,
        requested_staff_id: None,
        requested_staff_shift_id: None,
        table_collector_shift_id: None,
        requested_tip_recipient_role: None,
        requested_tip_recipient_staff_id: None,
        requested_tip_recipient_staff_shift_id: None,
        collected_by: Some("cashier_drawer".to_string()),
        metadata,
        register_card_pending: false,
        items: Vec::new(),
    };

    // The status path can call this inside an open transaction; only manage
    // one of our own in autocommit mode (as `auto_settle_platform_order`).
    let own_transaction = conn.is_autocommit();
    if own_transaction {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin kiosk tender record: {e}"))?;
    }
    match record_payment_in_connection(conn, &input, &PaymentInsertOptions::local()) {
        Ok(_) => {
            if own_transaction {
                conn.execute_batch("COMMIT")
                    .map_err(|e| format!("commit kiosk tender record: {e}"))?;
            }
            Ok(true)
        }
        Err(error) => {
            if own_transaction {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(error)
        }
    }
}

fn payload_reports_terminal_approval(payload: &Value) -> bool {
    payload
        .get("terminalApproved")
        .or_else(|| payload.get("terminal_approved"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// A collection recorded set aside (see [`decide_moved_money_collection`]).
#[derive(Clone, Debug)]
struct SetAsideCollection {
    payment_id: String,
    reason: crate::payment_review::SetAsideReason,
    amount_due_cents: i64,
}

enum MovedMoneyDecision {
    /// The order still has room: an ordinary collection.
    Collect,
    /// The order is covered: record it set aside.
    SetAside(SetAsideInsert),
    /// This very approval was already recorded set aside.
    AlreadySetAside(SetAsideCollection),
}

/// Money that moved (a terminal-approved card) and the order it pays.
///
/// Fix review 30/09/2026 (Android 1.0.13): a restore, or another terminal's
/// payment, can land while the customer is at the card terminal. The
/// outstanding check then refused the charged card and it existed only on
/// the terminal. Now: an order that still has room records it as usual; an
/// order already covered records it set aside (`order_already_covered`, or
/// `exceeds_amount_due` when part was still due: the whole payment is set
/// aside and the order keeps what it owed), counted nowhere, for a manager to
/// give back. The same approval (transaction reference) is never recorded
/// twice: a set-aside one is answered again, a collected one takes the
/// ordinary path (and its refusal) as before. Without a transaction
/// reference nothing proves it is not a retry, so the ordinary path decides.
fn decide_moved_money_collection(
    conn: &Connection,
    input: &PaymentRecordInput,
) -> Result<MovedMoneyDecision, String> {
    let Some(transaction_ref) = input
        .transaction_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(MovedMoneyDecision::Collect);
    };
    let existing: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT id, LOWER(TRIM(COALESCE(status, ''))), metadata
             FROM order_payments
             WHERE order_id = ?1
               AND TRIM(COALESCE(transaction_ref, '')) = ?2
             ORDER BY created_at ASC, id ASC
             LIMIT 1",
            params![input.order_id, transaction_ref],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| format!("look up the approved payment's earlier record: {e}"))?;
    if let Some((payment_id, status, metadata)) = existing {
        let review = metadata
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.get("duplicate_review").cloned());
        return Ok(match review {
            Some(review)
                if status == crate::payment_review::DUPLICATE_REVIEW_PAYMENT_STATUS
                    || status == "voided" =>
            {
                let reason = match review.get("reason").and_then(Value::as_str) {
                    Some("exceeds_amount_due") => {
                        crate::payment_review::SetAsideReason::ExceedsAmountDue
                    }
                    Some("already_paid") => crate::payment_review::SetAsideReason::AlreadyPaid,
                    _ => crate::payment_review::SetAsideReason::OrderAlreadyCovered,
                };
                MovedMoneyDecision::AlreadySetAside(SetAsideCollection {
                    payment_id,
                    reason,
                    amount_due_cents: review
                        .get("amount_due_cents")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                })
            }
            _ => MovedMoneyDecision::Collect,
        });
    }

    let balance = load_order_payment_balance_snapshot(conn, &input.order_id)?;
    let amount_cents = payment_coverage_contribution_cents(conn, input)?;
    let outstanding_cents = Cents::round_half_even(balance.outstanding_amount).as_i64();
    if outstanding_cents > 0 && amount_cents <= outstanding_cents {
        return Ok(MovedMoneyDecision::Collect);
    }
    Ok(MovedMoneyDecision::SetAside(SetAsideInsert {
        reason: if outstanding_cents <= 0 {
            crate::payment_review::SetAsideReason::OrderAlreadyCovered
        } else {
            crate::payment_review::SetAsideReason::ExceedsAmountDue
        },
        amount_due_cents: outstanding_cents.max(0),
        order_total_cents: Cents::round_half_even(balance.order_total).as_i64(),
        order_settled_cents: Cents::round_half_even(balance.net_paid).as_i64(),
    }))
}

/// The answer to money recorded set aside: not a collection (no paid
/// status, no drawer, no receipt), a typed refusal the renderer words in the
/// operator's language.
fn set_aside_collection_response(
    input: &PaymentRecordInput,
    collection: &SetAsideCollection,
    settlement: Value,
) -> Value {
    let amount_cents = Cents::round_half_even(input.amount).as_i64();
    let message = match collection.reason {
        crate::payment_review::SetAsideReason::ExceedsAmountDue => format!(
            "Only {:.2} was still due on this order. The {:.2} just taken is recorded for a manager to give back and is not counted. Collect only what is due.",
            Cents::new(collection.amount_due_cents).to_f64_dp2(),
            input.amount
        ),
        _ => format!(
            "This order was already paid. The {:.2} just taken is recorded for a manager to give back and is not counted. Do not charge it again.",
            input.amount
        ),
    };
    serde_json::json!({
        "success": false,
        "errorCode": crate::payment_review::PAYMENT_SET_ASIDE_ERROR_CODE,
        "paymentSetAside": true,
        "paymentApproved": true,
        "paymentPersisted": true,
        "requiresReconciliation": false,
        "orderId": input.order_id,
        "paymentId": collection.payment_id,
        "method": input.method,
        "amount": input.amount,
        "amountCents": amount_cents,
        "amountDue": Cents::new(collection.amount_due_cents).to_f64_dp2(),
        "amountDueCents": collection.amount_due_cents,
        "reason": collection.reason.as_str(),
        "settlement": settlement,
        "error": message,
        "message": message,
    })
}

#[allow(clippy::type_complexity)]
pub fn record_payment(db: &DbState, payload: &Value) -> Result<Value, String> {
    record_payment_with_expected_balance(db, payload, None)
}

/// Persist a payment and return a settlement snapshot captured before the same
/// write transaction commits. `expected_balance` is supplied by the
/// command layer after fiscal checkout; if another mutation changed the
/// balance while hardware was processing, persistence fails closed instead of
/// attaching the approval reference to a different amount.
pub(crate) fn record_payment_with_expected_balance(
    db: &DbState,
    payload: &Value,
    expected_balance: Option<OrderPaymentBalanceSnapshot>,
) -> Result<Value, String> {
    let mut prepared_payload = payload.clone();
    {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        prepare_local_payment_currency(&conn, &mut prepared_payload)?;
    }
    let mut input = build_payment_record_input(&prepared_payload)?;
    if input.method != "cash"
        && input.method != "card"
        && input.method != "room_charge"
        && input.method != "twint"
    {
        return Err(
            "Only cash, card, and room_charge payments can be recorded locally".to_string(),
        );
    }
    let mut options = PaymentInsertOptions::local();
    if matches!(input.collected_by.as_deref(), Some("cashier_drawer")) {
        options.sync_order_owner_with_payment = false;
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    input.order_id = resolve_order_id(&conn, &input.order_id)
        .ok_or_else(|| format!("Order not found: {}", input.order_id))?;
    let collect_outstanding = payload_collects_outstanding_balance(&prepared_payload);
    // A card the directly integrated terminal already approved: its money
    // has moved, so it is never refused into thin air. The collect-outstanding
    // flow strips the flag and holds the ledger with the v74 interlock
    // instead (see `commands::payments::payment_record`).
    let money_moved = !collect_outstanding
        && input.method == "card"
        && payload_reports_terminal_approval(&prepared_payload);
    let manual_receipt = input.method == "twint";
    let mut set_aside_collection: Option<SetAsideCollection> = None;
    let mut persist_transaction =
        || -> Result<(RecordedPayment, OrderSettlementSnapshot), String> {
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(|e| format!("begin transaction: {e}"))?;
            let outcome = (|| -> Result<(RecordedPayment, OrderSettlementSnapshot), String> {
                // A saved terminal retry bypasses the command's original admission.
                if input.method == "card"
                    && input.payment_origin == "terminal"
                    && input.transaction_ref.is_some()
                {
                    crate::commands::ecr::direct_sale_admission(
                        &conn,
                        &input.order_id,
                        Some(&input),
                    )?;
                }
                if input.method == "twint" {
                    crate::unsaved_payments::validate_manual_payment_context_in_connection(
                        &conn,
                        &input.order_id,
                        &prepared_payload,
                    )?;
                    crate::commands::ecr::direct_sale_admission(&conn, &input.order_id, None)?;
                    let unresolved:i64=conn.query_row("SELECT count(*) FROM gift_card_redemption_attempts WHERE local_order_id=?1 AND status IN ('pending','remote_applied')",params![input.order_id],|r|r.get(0)).map_err(|e|e.to_string())?;
                    if unresolved != 0 {
                        return Err("An earlier gift debit is unresolved; reconcile it before saving the confirmed TWINT receipt".into());
                    }
                }
                if collect_outstanding || (input.method == "twint" && expected_balance.is_some()) {
                    let current = load_order_payment_balance_snapshot(&conn, &input.order_id)?;
                    if let Some(expected) = expected_balance {
                        let expected_generation = (
                            Cents::round_half_even(expected.order_total).as_i64(),
                            Cents::round_half_even(expected.net_paid).as_i64(),
                            Cents::round_half_even(expected.outstanding_amount).as_i64(),
                            expected.completed_payment_count,
                            expected.ledger_generation,
                        );
                        let current_generation = (
                            Cents::round_half_even(current.order_total).as_i64(),
                            Cents::round_half_even(current.net_paid).as_i64(),
                            Cents::round_half_even(current.outstanding_amount).as_i64(),
                            current.completed_payment_count,
                            current.ledger_generation,
                        );
                        if expected_generation != current_generation {
                            return Err(format!(
                        "Outstanding balance changed during payment collection (expected {:.2}, current {:.2})",
                        expected.outstanding_amount,
                        current.outstanding_amount,
                    ));
                        }
                    }
                    if collect_outstanding {
                        prepare_outstanding_collection_payload(&mut prepared_payload, current)?;
                        input = build_payment_record_input(&prepared_payload)?;
                        input.order_id = resolve_order_id(&conn, &input.order_id)
                            .ok_or_else(|| "Order not found".to_string())?;
                        // The collected amount is the balance itself; its
                        // receipt keeps only the tip the order's own tip still
                        // leaves room for, so the receipt settles exactly the
                        // balance it collected.
                        let capacity_cents = load_order_tip_capacity_cents(&conn, &input.order_id)?;
                        let tip_cents = Cents::round_half_even(input.tip_amount.max(0.0))
                            .as_i64()
                            .min(capacity_cents);
                        input.tip_amount = Cents::new(tip_cents).to_f64_dp2();
                    }
                }

                let outstanding_attempt_id = if collect_outstanding {
                    match (
                        input.transaction_ref.as_deref(),
                        input.idempotency_key.as_deref(),
                    ) {
                        (Some(transaction_ref), Some(idempotency_key))
                            if transaction_ref.starts_with("fiscal-outstanding-")
                                && transaction_ref == idempotency_key =>
                        {
                            Some(transaction_ref.to_string())
                        }
                        (Some(transaction_ref), _)
                            if transaction_ref.starts_with("fiscal-outstanding-") =>
                        {
                            return Err(
                        "Outstanding fiscal payment identity does not match its durable attempt"
                            .to_string(),
                    );
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(attempt_id) = outstanding_attempt_id.as_deref() {
                    crate::db::ecr_begin_outstanding_payment_persist(
                        &conn,
                        attempt_id,
                        &input.order_id,
                    )?;
                }
                let insert_options = if money_moved {
                    match decide_moved_money_collection(&conn, &input)? {
                        MovedMoneyDecision::Collect => options.clone(),
                        MovedMoneyDecision::AlreadySetAside(existing) => {
                            // The same approval, sent again: answer as the
                            // first time, record nothing new.
                            let recorded = RecordedPayment {
                                payment_id: existing.payment_id.clone(),
                                payment_origin: input.payment_origin.clone(),
                                sync_status: "synced".to_string(),
                                sync_state: "applied".to_string(),
                            };
                            set_aside_collection = Some(existing);
                            let settlement =
                                load_order_settlement_snapshot(&conn, &input.order_id)?;
                            return Ok((recorded, settlement));
                        }
                        MovedMoneyDecision::SetAside(insert) => {
                            set_aside_collection = Some(SetAsideCollection {
                                payment_id: String::new(),
                                reason: insert.reason,
                                amount_due_cents: insert.amount_due_cents,
                            });
                            PaymentInsertOptions::set_aside(insert)
                        }
                    }
                } else {
                    options.clone()
                };
                let recorded = record_payment_in_connection(&conn, &input, &insert_options)?;
                if let Some(collection) = set_aside_collection.as_mut() {
                    collection.payment_id = recorded.payment_id.clone();
                    crate::payment_review::audit_recorded_set_aside(
                        &conn,
                        &recorded.payment_id,
                        &input.order_id,
                        collection.reason,
                        &input.method,
                        Cents::round_half_even(input.amount).as_i64(),
                        collection.amount_due_cents,
                        &Utc::now().to_rfc3339(),
                    )?;
                }
                if let Some(attempt_id) = outstanding_attempt_id.as_deref() {
                    crate::db::ecr_finish_outstanding_payment_persist(
                        &conn,
                        attempt_id,
                        &input.order_id,
                    )?;
                }
                let settlement = load_order_settlement_snapshot(&conn, &input.order_id)?;
                Ok((recorded, settlement))
            })();

            match outcome {
                Ok(outcome) => match conn.execute_batch("COMMIT") {
                    Ok(()) => Ok(outcome),
                    Err(error) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        Err(format!("commit: {error}"))
                    }
                },
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        };
    let (recorded, settlement) = if collect_outstanding || manual_receipt {
        // Both the exact payment representation and the attempt finalization
        // must survive power loss together. The rest of the POS stays on the
        // normal WAL policy; only this high-value commit opts into FULL sync.
        crate::db::with_full_sync(&conn, |_| persist_transaction())?
    } else {
        persist_transaction()?
    };
    if let Some(collection) = set_aside_collection {
        return Ok(set_aside_collection_response(
            &input,
            &collection,
            settlement_snapshot_json(settlement),
        ));
    }
    info!(
        payment_id = %recorded.payment_id,
        order_id = %input.order_id,
        method = %input.method,
        amount = %input.amount,
        "Payment recorded"
    );
    let settlement_json = settlement_snapshot_json(settlement);

    Ok(serde_json::json!({
        "success": true,
        "orderId": input.order_id,
        "paymentId": recorded.payment_id,
        "method": input.method,
        "amount": input.amount,
        "settlement": settlement_json,
        "paymentOrigin": recorded.payment_origin,
        "syncStatus": recorded.sync_status,
        "syncState": recorded.sync_state,
        "message": format!("Payment of {:.2} recorded", input.amount),
    }))
}

pub fn resolve_unsettled_payment_blocker_payment(
    db: &DbState,
    payload: &Value,
) -> Result<Value, String> {
    let order_id_raw = str_field(payload, "orderId")
        .or_else(|| str_field(payload, "order_id"))
        .ok_or("Missing orderId")?;
    let method = match str_field(payload, "method")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "cash" => "cash",
        "card" => "card",
        _ => return Err("Invalid method. Must be cash or card".to_string()),
    };

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let actual_order_id =
        resolve_order_id(&conn, &order_id_raw).ok_or_else(|| "Order not found".to_string())?;
    resolve_blocker_payment_on_connection(&conn, &actual_order_id, method, payload, None)
}

pub(crate) fn support_blocker_repair_shift(
    conn: &Connection,
    order_id: &str,
) -> Result<(String, bool), String> {
    let context = resolve_historical_cashier_repair_context(conn, order_id)?;
    let recount = context.recounts_collections(conn)?;
    Ok((context.shift_id, recount))
}

/// The staff repair owner on the caller's support transaction.
pub(crate) fn support_record_blocker_payment(
    conn: &Connection,
    order_id: &str,
    method: &str,
    cents: i64,
    approval: &crate::support::app_commands::BusinessApproval<'_>,
) -> Result<Value, String> {
    let actor = approval.actor(conn, "payment.record")?;
    resolve_blocker_payment_on_connection(
        conn,
        order_id,
        method,
        &serde_json::json!({"amountCents": cents,"approvalVia":"support_founder_confirmed"}),
        Some(actor),
    )
}

fn resolve_blocker_payment_on_connection(
    conn: &Connection,
    actual_order_id: &str,
    method: &str,
    payload: &Value,
    support_actor: Option<&str>,
) -> Result<Value, String> {
    // Item F: the amount the operator confirmed keys the payment
    // (`z-record:<order>:<cents>`), so a second tap, or a replayed request,
    // finds the payment it already recorded instead of recording it twice.
    let confirmed_cents = payload
        .get("amountCents")
        .and_then(Value::as_i64)
        .filter(|cents| *cents > 0);
    if let Some(cents) = confirmed_cents {
        let key = format!("z-record:{actual_order_id}:{cents}");
        if let Some((payment_id, recorded_cents)) = conn
            .query_row(
                "SELECT id, COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0)
                 FROM order_payments WHERE idempotency_key = ?1 LIMIT 1",
                params![key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|e| format!("look up a recorded blocker payment: {e}"))?
        {
            let remaining = payment_integrity::load_order_payment_blockers(conn, actual_order_id)?;
            return Ok(serde_json::json!({
                "success": true,
                "alreadyRecorded": true,
                "orderId": actual_order_id,
                "paymentId": payment_id,
                "method": method,
                "amount": Cents::new(recorded_cents).to_f64_dp2(),
                "idempotencyKey": key,
                "charged": false,
                "remainingBlockers": remaining,
            }));
        }
    }
    let blockers = payment_integrity::load_order_payment_blockers(conn, actual_order_id)?;
    let Some(blocker) = blockers.first() else {
        return Ok(build_payment_blocker_failure(
            "This order no longer has a payment blocker. Refresh the payment blockers and try again.",
            &[],
        ));
    };

    if !blocker_is_resolvable_from_z_report(blocker) {
        return Ok(build_payment_blocker_failure(
            "This blocker needs manual review and cannot be repaired automatically from this screen.",
            &blockers,
        ));
    }

    let balance_snapshot = load_order_payment_balance_snapshot(conn, actual_order_id)?;
    let outstanding_amount = balance_snapshot.outstanding_amount;
    let outstanding_cents = Cents::round_half_even(outstanding_amount).as_i64();
    let idempotency_key = format!(
        "z-record:{actual_order_id}:{}",
        confirmed_cents.unwrap_or(outstanding_cents)
    );
    // W4e: integer-cent zero check. The bare-literal regression (Wave 2a C3
    // commentary) is now structurally impossible because `Cents` doesn't
    // permit arbitrary literals — every comparison goes through
    // `round_half_even`.
    if support_actor.is_some() && confirmed_cents != Some(outstanding_cents) {
        return Err("EDIT_COLLECTION_AMOUNT_MISMATCH".into());
    }
    if outstanding_cents <= 0 {
        return Ok(build_payment_blocker_failure(
            "This order no longer has a collectible outstanding balance. Refresh the payment blockers and try again.",
            &blockers,
        ));
    }
    if confirmed_cents.is_some_and(|cents| cents != outstanding_cents) {
        return Ok(build_payment_blocker_failure(
            "The outstanding balance changed since it was confirmed. Refresh the payment blockers and try again.",
            &blockers,
        ));
    }
    let blocker_reason_code = blocker.reason_code.clone();
    let recorded_by = str_field(payload, "recordedBy");
    let approval_via = str_field(payload, "approvalVia");
    let requested_shift_id = str_field(payload, "staffShiftId")
        .or_else(|| str_field(payload, "staff_shift_id").or_else(|| str_field(payload, "shiftId")));
    let requested_staff_id =
        str_field(payload, "staffId").or_else(|| str_field(payload, "staff_id"));
    let repair_context = match requested_shift_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(shift_id) => match resolve_checkout_cashier_repair_context(
            conn,
            actual_order_id,
            shift_id,
            requested_staff_id,
        ) {
            Ok(context) => context,
            Err(error) => return Ok(build_payment_blocker_failure(error, &blockers)),
        },
        None => match resolve_historical_cashier_repair_context(conn, actual_order_id) {
            Ok(context) => context,
            Err(error) => return Ok(build_payment_blocker_failure(error, &blockers)),
        },
    };

    let now = repair_context.recorded_at.clone();
    if support_actor.is_none() {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin transaction: {e}"))?;
    }

    let result = (|| -> Result<Value, String> {
        let record_payload = serde_json::json!({
            "orderId": actual_order_id,
            "method": method,
            "amount": outstanding_amount,
            "cashReceived": if method == "cash" { Some(outstanding_amount) } else { None::<f64> },
            "changeGiven": if method == "cash" { Some(0.0) } else { None::<f64> },
            "paymentOrigin": "manual",
            "staffId": repair_context.staff_id.clone(),
            "staffShiftId": repair_context.shift_id.clone(),
            "collectedBy": "cashier_drawer",
            "idempotencyKey": idempotency_key.clone(),
        });
        let input = build_payment_record_input(&record_payload)?;
        let mut options = PaymentInsertOptions::local();
        options.sync_order_owner_with_payment = false;
        options.mark_order_sync_pending_on_owner_change = false;
        // The same transaction recounts a closed ordinary drawer from receipts.
        options.update_cash_drawer = !repair_context.recounts_collections(conn)?;
        options.created_at = Some(now.clone());
        options.updated_at = Some(now.clone());

        let recorded = record_payment_in_connection(conn, &input, &options)?;
        write_blocker_record_audit(
            conn,
            BlockerRecordAudit {
                order_id: actual_order_id,
                payment_id: &recorded.payment_id,
                blocker_reason_code: &blocker_reason_code,
                method,
                amount_cents: outstanding_cents,
                idempotency_key: &idempotency_key,
                cashier_shift_id: &repair_context.shift_id,
                recorded_by: recorded_by.as_deref(),
                support_actor,
                approval_via: approval_via.as_deref(),
                recorded_at: &now,
            },
        )?;

        if repair_context.shift_status == "closed" {
            shifts::refresh_drawer_after_receipt(conn, &repair_context.shift_id, &now)?;
        }

        let remaining_blockers =
            payment_integrity::load_order_payment_blockers(conn, actual_order_id)?;

        Ok(serde_json::json!({
            "success": true,
            "orderId": actual_order_id,
            "paymentId": recorded.payment_id,
            "method": method,
            "amount": outstanding_amount,
            "recordedAt": now,
            "cashierShiftId": repair_context.shift_id.clone(),
            "idempotencyKey": idempotency_key.clone(),
            "charged": false,
            "remainingBlockers": remaining_blockers,
        }))
    })();

    if support_actor.is_some() {
        return result;
    }
    match result {
        Ok(value) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

struct BlockerRecordAudit<'a> {
    order_id: &'a str,
    payment_id: &'a str,
    blocker_reason_code: &'a str,
    method: &'a str,
    amount_cents: i64,
    idempotency_key: &'a str,
    cashier_shift_id: &'a str,
    recorded_by: Option<&'a str>,
    support_actor: Option<&'a str>,
    /// How the money approval was given: `shift_session`, or `manager_pin`
    /// with nobody on shift at this terminal.
    approval_via: Option<&'a str>,
    recorded_at: &'a str,
}

/// The audit entry of a payment recorded from a blocker (item F): who, when,
/// which blocker, the tender, and `charged: false`: nothing was charged, the
/// operator recorded money already taken. Written with the payment, in its
/// transaction.
fn write_blocker_record_audit(
    conn: &Connection,
    audit: BlockerRecordAudit<'_>,
) -> Result<(), String> {
    if !crate::payment_review::table_exists(conn, "recovery_action_log")? {
        return Err("recovery_action_log is missing; the audit entry cannot be written".into());
    }
    let order_number: Option<String> = conn
        .query_row(
            "SELECT NULLIF(TRIM(COALESCE(order_number, '')), '') FROM orders WHERE id = ?1",
            params![audit.order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load the order number for the record audit: {e}"))?
        .flatten();
    let message = format!(
        "A {:.2} {} payment the customer already paid was recorded from a payment blocker; nothing was charged",
        Cents::new(audit.amount_cents).to_f64_dp2(),
        audit.method
    );
    let actor = if audit.support_actor.is_some() {
        order_ownership::AuditActor::default()
    } else {
        order_ownership::resolve_audit_actor(conn, audit.recorded_by)
    };
    conn.execute(
        "INSERT INTO recovery_action_log (
             id, action_id, issue_code, entity_type, entity_id, order_id, order_number,
             success, message, actor_staff_id, actor_staff_name, payload_json, created_at
         ) VALUES (?1, 'z_record_payment', ?2, 'order', ?3, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9)",
        params![
            uuid::Uuid::new_v4().to_string(),
            audit.blocker_reason_code,
            audit.order_id,
            order_number,
            message,
            actor.staff_id,
            actor.staff_name,
            serde_json::json!({
                "blockerReasonCode": audit.blocker_reason_code,
                "paymentId": audit.payment_id,
                "method": audit.method,
                "amountCents": audit.amount_cents,
                "idempotencyKey": audit.idempotency_key,
                "cashierShiftId": audit.cashier_shift_id,
                "recordedBy": audit.support_actor.or(actor.staff_id.as_deref()),
                "approvalVia": audit.approval_via,
                "recordedAt": audit.recorded_at,
                "charged": false,
            })
            .to_string(),
            audit.recorded_at,
        ],
    )
    .map_err(|e| format!("write the record audit entry: {e}"))?;
    Ok(())
}

pub(crate) fn build_payment_sync_payload_for_payment(
    conn: &Connection,
    payment_id: &str,
) -> Result<String, String> {
    type PaymentSyncRow = (
        String,
        String,
        f64,
        String,
        Option<f64>,
        Option<f64>,
        Option<String>,
        f64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        f64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    );

    let (
        order_id,
        method,
        amount,
        currency,
        cash_received,
        change_given,
        transaction_ref,
        discount_amount,
        payment_origin,
        remote_payment_id,
        idempotency_key,
        terminal_device_id,
        staff_id,
        staff_shift_id,
        tip_amount,
        tip_recipient_role,
        tip_recipient_staff_id,
        tip_recipient_staff_shift_id,
        table_session_id,
        seat_number,
    ): PaymentSyncRow = conn
        .query_row(
            // W4b: cols 2 (amount), 4 (cash_received), 5 (change_given),
            // and 7 (discount_amount) read cents-with-real-fallback shim
            // so legacy fixtures keep working until 4e. Each is exposed
            // as f64 to keep PaymentSyncRow's existing types.
            "SELECT order_id, method,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    currency,
                    COALESCE(cash_received_cents, CAST(ROUND(cash_received * 100) AS INTEGER)),
                    COALESCE(change_given_cents, CAST(ROUND(change_given * 100) AS INTEGER)),
                    transaction_ref,
                    COALESCE(discount_amount_cents, CAST(ROUND(discount_amount * 100) AS INTEGER), 0),
                    COALESCE(payment_origin, 'manual'), remote_payment_id, idempotency_key, terminal_device_id,
                    staff_id, staff_shift_id,
                    COALESCE(tip_amount_cents, CAST(ROUND(tip_amount * 100) AS INTEGER), 0),
                    tip_recipient_role, tip_recipient_staff_id, tip_recipient_staff_shift_id, table_session_id, seat_number
             FROM order_payments
             WHERE id = ?1",
            params![payment_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                    row.get(3)?,
                    row.get::<_, Option<i64>>(4)?
                        .map(|c| Cents::new(c).to_f64_dp2()),
                    row.get::<_, Option<i64>>(5)?
                        .map(|c| Cents::new(c).to_f64_dp2()),
                    row.get(6)?,
                    Cents::new(row.get::<_, i64>(7)?).to_f64_dp2(),
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                    Cents::new(row.get::<_, i64>(14)?).to_f64_dp2(),
                    row.get(15)?,
                    row.get(16)?,
                    row.get(17)?,
                    row.get(18)?,
                    row.get(19)?,
                ))
            },
        )
        .map_err(|e| format!("load payment sync payload context: {e}"))?;

    let items = load_payment_items_for_payment(conn, payment_id)?;
    let settlement_adjustments =
        load_edit_settlement_refund_proof_for_payment(conn, payment_id, order_id.as_str())?;
    let manual_card_admission = if method == "card" && payment_origin == "manual" {
        let raw: Option<String> = conn
            .query_row(
                "SELECT metadata FROM order_payments WHERE id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("load manual card admission: {e}"))?;
        stored_manual_card_admission(raw.as_deref())
    } else {
        None
    };
    // W4d-i: additive cents emission alongside legacy float keys.
    // Admin-dashboard's Zod schema currently requires `amount` (float);
    // adding `amount_cents` (integer) lets a follow-up admin update
    // switch to cents preference. 4d-cleanup later removes the float keys.
    let mut payload = serde_json::json!({
        "paymentId": payment_id,
        "payment_id": payment_id,
        "local_payment_id": payment_id,
        "remote_payment_id": remote_payment_id,
        "canonical_payment_id": remote_payment_id,
        "idempotency_key": idempotency_key,
        "orderId": order_id,
        "tableSessionId": table_session_id,
        "table_session_id": table_session_id,
        "seatNumber": seat_number,
        "seat_number": seat_number,
        "method": method,
        "amount": amount,
        "amount_cents": Cents::round_half_even(amount).as_i64(),
        "currency": currency,
        "cashReceived": cash_received,
        "cash_received_cents": cash_received.map(|v| Cents::round_half_even(v).as_i64()),
        "changeGiven": change_given,
        "change_given_cents": change_given.map(|v| Cents::round_half_even(v).as_i64()),
        "transactionRef": transaction_ref,
        "discountAmount": discount_amount,
        "discount_amount_cents": Cents::round_half_even(discount_amount).as_i64(),
        "paymentOrigin": payment_origin,
        "terminalDeviceId": terminal_device_id,
        "staffId": staff_id,
        "staffShiftId": staff_shift_id,
        "tipAmount": tip_amount,
        "tip_amount": tip_amount,
        "tip_amount_cents": Cents::round_half_even(tip_amount).as_i64(),
        "tipRecipientRole": tip_recipient_role,
        "tip_recipient_role": tip_recipient_role,
        "tipRecipientStaffId": tip_recipient_staff_id,
        "tip_recipient_staff_id": tip_recipient_staff_id,
        "tipRecipientStaffShiftId": tip_recipient_staff_shift_id,
        "tip_recipient_staff_shift_id": tip_recipient_staff_shift_id,
        "items": if items.is_empty() { Value::Null } else { Value::Array(items) },
        "settlement_adjustments": if settlement_adjustments.is_empty() {
            Value::Null
        } else {
            Value::Array(settlement_adjustments)
        },
    });
    if let Some(admission) = manual_card_admission {
        payload["metadata"] = admission;
    }
    if method == "cash" {
        // A rebuilt tender must not leave the former card's drawer hint on the server.
        if let Ok(handler) = conn.query_row(
            "SELECT CASE WHEN s.role_type='driver' THEN 'driver_shift' ELSE 'cashier_drawer' END
             FROM orders o JOIN staff_shifts s ON s.branch_id=o.branch_id
             WHERE o.id=?1 AND o.order_type='delivery' AND s.id=?2 AND s.staff_id=?3
               AND s.role_type IN ('driver','cashier','manager')",
            params![order_id, staff_shift_id, staff_id],
            |row| row.get::<_, String>(0),
        ) {
            payload["collectedBy"] = Value::String(handler);
        }
    }
    Ok(payload.to_string())
}

pub(crate) fn refresh_payment_sync_queue_entry(
    conn: &Connection,
    payment_id: &str,
) -> Result<(), String> {
    // A payment set aside for review is never re-sent (see `payment_review`).
    if crate::payment_review::payment_is_set_aside(conn, payment_id)? {
        return Ok(());
    }
    let (order_id, has_supabase_id): (String, i64) = conn
        .query_row(
            "SELECT op.order_id,
                    CASE WHEN COALESCE(o.supabase_id, '') != '' THEN 1 ELSE 0 END
             FROM order_payments op
             JOIN orders o ON o.id = op.order_id
             WHERE op.id = ?1",
            params![payment_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("load payment queue context: {e}"))?;
    let now = Utc::now().to_rfc3339();
    let sync_state = if has_supabase_id == 1 {
        "pending"
    } else {
        "waiting_parent"
    };
    let sync_payload =
        serde_json::from_str::<Value>(&build_payment_sync_payload_for_payment(conn, payment_id)?)
            .map_err(|e| format!("parse refreshed payment sync payload: {e}"))?;

    let queue_status = if sync_state == "waiting_parent" {
        "deferred"
    } else {
        "pending"
    };
    crate::sync::upsert_payment_sync_queue_row(
        conn,
        payment_id,
        &sync_payload.to_string(),
        queue_status,
        0,
        None,
        None,
        None,
        &now,
    )
    .map_err(|e| format!("refresh canonical payment queue row: {e}"))?;
    // Wave 5 Session 7 PR 0: removed the defensive
    // `DELETE FROM parity_sync_queue WHERE table_name = 'payments'`
    // that used to sit here. Same reasoning as in `record_payment`:
    // with the producer cutover the row has become canonical and
    // deleting it right after enqueue would reproduce the 2026-04-22
    // dual-queue regression. The producer's own `clear_unsynced_items`
    // call handles stale-row cleanup.

    conn.execute(
        "UPDATE order_payments
         SET sync_status = 'pending',
             sync_state = ?1,
             sync_retry_count = 0,
             sync_last_error = NULL,
             sync_next_retry_at = NULL,
             updated_at = ?2
         WHERE id = ?3",
        params![sync_state, now, payment_id],
    )
    .map_err(|e| format!("mark payment pending sync: {e}"))?;

    conn.execute(
        "UPDATE orders
         SET sync_status = 'pending',
             updated_at = ?1
         WHERE id = ?2",
        params![now, order_id],
    )
    .map_err(|e| format!("mark order pending sync after payment method edit: {e}"))?;

    Ok(())
}

fn payment_sync_queue_needs_retry(conn: &Connection, payment_id: &str) -> Result<bool, String> {
    // Wave 5 Session 7 PR 0: canonical payment queue rows live on
    // `parity_sync_queue` under `(table_name='payments', record_id=payment_id)`.
    // Column names differ from the legacy `sync_queue` schema:
    //   - `attempts` replaces `retry_count`
    //   - `error_message` replaces `last_error`
    // Status precedence in the ORDER BY mirrors the legacy intent —
    // inspect `failed`/`conflict` rows first if multiple history rows
    // sit in the same `(table_name, record_id)` bucket. Parity's
    // `processing` replaces legacy `in_progress`; `queued_remote` has
    // no direct parity analogue and falls to the `_ => 9` tail.
    let queue_row: Option<(String, i64, Option<String>, Option<String>)> = match conn.query_row(
        "SELECT status,
                COALESCE(attempts, 0),
                next_retry_at,
                error_message
         FROM parity_sync_queue
         WHERE table_name = 'payments'
           AND record_id = ?1
         ORDER BY
           CASE status
             WHEN 'failed' THEN 0
             WHEN 'conflict' THEN 1
             WHEN 'deferred' THEN 2
             WHEN 'pending' THEN 3
             WHEN 'processing' THEN 4
             ELSE 9
           END,
           datetime(created_at) DESC,
           id DESC
         LIMIT 1",
        params![payment_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ) {
        Ok(row) => Some(row),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(format!("load payment queue retry state: {e}")),
    };

    let Some((status, attempts, next_retry_at, error_message)) = queue_row else {
        return Ok(false);
    };

    let normalized_status = status.trim().to_ascii_lowercase();
    if normalized_status == "failed" || normalized_status == "conflict" {
        return Ok(true);
    }

    if normalized_status == "pending" {
        let has_error_message = error_message
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        return Ok(attempts > 0 || next_retry_at.is_some() || has_error_message);
    }

    Ok(false)
}

fn enqueue_order_payment_snapshot_sync(
    conn: &Connection,
    order_id: &str,
    payment_status: &str,
    payment_method: &str,
) -> Result<(), String> {
    let mut payload = serde_json::json!({
        "orderId": order_id,
        "paymentStatus": payment_status,
        "paymentMethod": payment_method,
    });
    crate::order_ownership::add_order_organization(conn, order_id, &mut payload);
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
    .map_err(|e| format!("enqueue order payment snapshot parity sync: {e}"))?;

    Ok(())
}

fn refresh_driver_earning_for_payment_method_edit(
    conn: &Connection,
    order_id: &str,
    now: &str,
) -> Result<(), String> {
    let Some(earning_id) =
        crate::order_ownership::refresh_existing_driver_earning_payment_snapshot(
            conn, order_id, now,
        )?
    else {
        return Ok(());
    };
    let payload = crate::order_ownership::build_driver_earning_sync_payload(conn, &earning_id)?;
    crate::order_ownership::enqueue_or_refresh_driver_earning_sync_row(conn, &earning_id, &payload)
}

/// Also true for an order holding a payment set aside for review
/// (`duplicate_review`): its tender is a decision for the Z review, never a
/// method edit, and the "no local payment row" snapshot fallback must not
/// write a method for it (fix review 30/09/2026).
pub(crate) fn order_has_adjustment_or_finalized_payment(
    conn: &Connection,
    order_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT CASE WHEN
            EXISTS(
                SELECT 1 FROM payment_adjustments
                WHERE order_id = ?1
            ) OR EXISTS(
                SELECT 1 FROM order_payments
                WHERE order_id = ?1
                  AND LOWER(TRIM(COALESCE(status, ''))) IN ('refunded', 'voided', 'duplicate_review')
            )
            THEN 1 ELSE 0 END",
        params![order_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .map_err(|e| format!("check payment adjustments before method edit: {e}"))
}

fn order_has_driver_earning(conn: &Connection, order_id: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM driver_earnings WHERE order_id = ?1)",
        params![order_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .map_err(|e| format!("check courier earning before payment snapshot fallback: {e}"))
}

pub(crate) fn ensure_driver_earning_sync_is_not_processing(
    conn: &Connection,
    order_id: &str,
) -> Result<(), String> {
    let is_processing = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM driver_earnings de
                JOIN parity_sync_queue q
                  ON q.table_name = 'driver_earnings'
                 AND q.record_id = de.id
                WHERE de.order_id = ?1
                  AND LOWER(TRIM(q.status)) = 'processing'
            )",
            params![order_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| format!("check courier earning sync barrier: {e}"))?
        != 0;

    if is_processing {
        return Err("DRIVER_EARNING_SYNC_IN_PROGRESS".into());
    }
    Ok(())
}

#[cfg(test)]
pub fn update_payment_method(
    db: &DbState,
    order_id_raw: &str,
    next_method: &str,
) -> Result<Value, String> {
    update_payment_method_for_payment(db, order_id_raw, None, next_method)
}

pub(crate) fn ensure_manual_payment_method_edit(
    conn: &Connection,
    order: &str,
    payment: &str,
) -> Result<(), String> {
    crate::edit_settlement_recovery::require_original_financial_attempt(conn, order, None)?;
    let pending:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE json_valid(data) AND ((table_name='orders' AND record_id=?1 AND json_extract(data,'$.settlement_context.kind')='pos_edit_settlement') OR (table_name IN ('payments','payment_adjustments') AND json_extract(data,'$.parentEditOrderId')=?1)))",[order],|r|r.get(0)).map_err(|e|e.to_string())?;
    if pending {
        return Err("ORDER_EDIT_SETTLEMENT_PENDING".into());
    }
    let (method,origin,device,reference,metadata):(String,String,String,String,Option<String>)=conn.query_row(
        "SELECT LOWER(TRIM(method)),LOWER(TRIM(COALESCE(payment_origin,''))),TRIM(COALESCE(terminal_device_id,'')),TRIM(COALESCE(transaction_ref,'')),metadata FROM order_payments WHERE id=?1 AND order_id=?2",
        params![payment,order],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).map_err(|e|e.to_string())?;
    let legacy_cash =
        origin.is_empty() && method == "cash" && device.is_empty() && reference.is_empty();
    let legacy_reference = origin.is_empty()
        && reference
            .strip_prefix("CASH-")
            .is_some_and(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()));
    let normalized_origin = if legacy_cash || legacy_reference {
        "manual"
    } else {
        &origin
    };
    if !crate::manual_order_cancellation::original_is_manual_with_metadata(
        &method,
        normalized_origin,
        &device,
        &reference,
        metadata.as_deref(),
    ) || payment_is_platform_settlement(conn, payment)?
        || payment_is_placeholder(conn, payment)?
    {
        return Err("PAYMENT_METHOD_EDIT_PROVIDER_PAYMENT_IMMUTABLE".into());
    }
    let provider:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id=?1 AND LOWER(transaction_type)='sale')",[order],|r|r.get(0)).map_err(|e|e.to_string())?;
    if provider {
        return Err("PAYMENT_METHOD_EDIT_PROVIDER_PAYMENT_IMMUTABLE".into());
    }
    Ok(())
}

#[cfg(test)]
pub fn update_payment_method_for_payment(
    db: &DbState,
    order_id_raw: &str,
    target_payment_id: Option<&str>,
    next_method: &str,
) -> Result<Value, String> {
    update_payment_method_for_payment_with_actor(
        db,
        order_id_raw,
        target_payment_id,
        next_method,
        None,
    )
}

pub(crate) enum PaymentMethodContext<'a> {
    Staff(&'a DbState),
    Support(
        &'a Connection,
        &'a crate::support::app_commands::SupportPaymentApproval<'a>,
    ),
}

impl<'a> From<&'a DbState> for PaymentMethodContext<'a> {
    fn from(db: &'a DbState) -> Self {
        Self::Staff(db)
    }
}

pub(crate) fn update_payment_method_for_payment_with_actor<'a>(
    context: impl Into<PaymentMethodContext<'a>>,
    order_id_raw: &str,
    target_payment_id: Option<&str>,
    next_method: &str,
    actor: Option<&str>,
) -> Result<Value, String> {
    let next_method = match next_method.trim().to_ascii_lowercase().as_str() {
        "cash" => "cash".to_string(),
        "card" => "card".to_string(),
        _ => return Err("Payment method edits only support cash or card".into()),
    };

    let staff_conn;
    let (conn, order_id, support) = match context.into() {
        PaymentMethodContext::Staff(db) => {
            staff_conn = db.conn.lock().map_err(|e| e.to_string())?;
            let order = resolve_order_id(&staff_conn, order_id_raw).ok_or("Order not found")?;
            (&*staff_conn, order, None)
        }
        PaymentMethodContext::Support(conn, approval) => {
            approval.require_target(
                conn,
                "payment.change_method",
                order_id_raw,
                target_payment_id.ok_or("PAYMENT_METHOD_EDIT_TARGET_NOT_FOUND")?,
            )?;
            if approval.args()["tender_to"] != next_method {
                return Err("PAYMENT_METHOD_EDIT_APPROVAL_MISMATCH".into());
            }
            (conn, order_id_raw.to_owned(), Some(approval))
        }
    };
    if ecommerce_holds_payment(conn, &order_id)? {
        return Err(
            "ECOMMERCE_EXTERNAL_PAYMENT_REQUIRED: Online-store payment evidence is immutable"
                .into(),
        );
    }
    let (order_status, current_payment_status): (String, String) = conn
        .query_row(
            "SELECT COALESCE(status, 'pending'),
                    COALESCE(payment_status, 'pending')
             FROM orders
             WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("load order payment context for method edit: {e}"))?;
    let normalized_status = order_status.trim().to_ascii_lowercase();
    if normalized_status == "cancelled" || normalized_status == "canceled" {
        return Err("Cannot edit payment method for cancelled orders".into());
    }
    let normalized_payment_status = current_payment_status.trim().to_ascii_lowercase();

    ensure_driver_earning_sync_is_not_processing(conn, &order_id)?;

    type CompletedPaymentRow = (String, String, i64);
    let completed_payments = {
        let mut stmt = conn
            .prepare(
                "SELECT op.id,
                        LOWER(TRIM(op.method)),
                        COALESCE((
                            SELECT COUNT(*)
                            FROM payment_items pi
                            WHERE pi.payment_id = op.id
                        ), 0) AS item_assignment_count
                 FROM order_payments op
                 WHERE op.order_id = ?1
                   AND LOWER(TRIM(op.status)) = 'completed'
                 ORDER BY op.created_at ASC",
            )
            .map_err(|e| format!("prepare payment edit lookup: {e}"))?;
        let rows = stmt
            .query_map(params![order_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|e| format!("query payment edit lookup: {e}"))?;

        let mut payments = Vec::new();
        for row in rows {
            payments.push(row.map_err(|e| format!("read payment edit lookup row: {e}"))?);
        }
        payments
    };

    let target_payment_id = target_payment_id
        .map(str::trim)
        .filter(|payment_id| !payment_id.is_empty());

    // A gift card row mirrors an immutable server payment; converting it would
    // relabel card value as cash or card.
    if completed_payments.iter().any(|(payment_id, method, _)| {
        method == "twint" && target_payment_id.is_none_or(|target| target == payment_id)
    }) {
        return Err(
            "TWINT_PAYMENT_METHOD_IMMUTABLE: A TWINT payment cannot be changed to cash or card"
                .into(),
        );
    }
    if completed_payments.iter().any(|(payment_id, method, _)| {
        method == GIFT_CARD_METHOD && target_payment_id.is_none_or(|target| target == payment_id)
    }) {
        return Err(GIFT_CARD_PAYMENT_IMMUTABLE.into());
    }

    if order_has_adjustment_or_finalized_payment(conn, &order_id)? {
        return Err("PAYMENT_METHOD_EDIT_ADJUSTED_ORDER_NOT_EDITABLE".into());
    }

    if completed_payments.is_empty() {
        if target_payment_id.is_some() {
            return Err("PAYMENT_METHOD_EDIT_TARGET_NOT_FOUND".into());
        }
        if normalized_payment_status != "paid" {
            return Err(
                "Payment method can only be edited for fully paid orders when no local payment record exists"
                    .into(),
            );
        }
        if order_has_driver_earning(conn, &order_id)? {
            return Err("DRIVER_REQUIRES_LOCAL_PAYMENT".into());
        }

        // W6: the stored `orders.payment_method` column was dropped in
        // migration v55. The snapshot fallback no longer has anything to
        // persist locally — the admin-side sync payload is the sole
        // carrier of the edit intent. The local derived value stays at
        // `None` (→ "pending") until a remote payment row lands.
        let now = Utc::now().to_rfc3339();
        let tx = crate::db::immediate_transaction(conn)
            .map_err(|e| format!("begin payment snapshot fallback transaction: {e}"))?;
        tx.execute(
            "UPDATE orders
             SET sync_status = 'pending',
                 updated_at = ?1
             WHERE id = ?2",
            params![now, order_id],
        )
        .map_err(|e| format!("update order payment snapshot fallback: {e}"))?;
        enqueue_order_payment_snapshot_sync(&tx, &order_id, &current_payment_status, &next_method)?;
        tx.commit()
            .map_err(|e| format!("commit payment snapshot fallback: {e}"))?;

        info!(
            order_id = %order_id,
            method = %next_method,
            "Payment method updated via order snapshot fallback"
        );

        return Ok(serde_json::json!({
            "success": true,
            "data": {
                "orderId": order_id,
                "paymentId": Value::Null,
                "paymentMethod": next_method,
                "paymentStatus": current_payment_status,
                "retriedSync": false,
                "usedOrderSnapshotFallback": true,
            }
        }));
    }

    let (payment_id, current_method, _item_assignment_count): CompletedPaymentRow =
        if let Some(target_payment_id) = target_payment_id {
            completed_payments
                .iter()
                .find(|(payment_id, _, _)| payment_id == target_payment_id)
                .cloned()
                .ok_or("PAYMENT_METHOD_EDIT_TARGET_NOT_FOUND")?
        } else {
            if completed_payments.len() != 1 {
                return Err("PAYMENT_METHOD_EDIT_REQUIRES_SINGLE_COMPLETED_PAYMENT".into());
            }
            completed_payments[0].clone()
        };

    ensure_manual_payment_method_edit(conn, &order_id, &payment_id)?;
    if current_method == next_method {
        if support.is_some() {
            return Err("PAYMENT_METHOD_EDIT_APPROVAL_MISMATCH".into());
        }
        let has_earning: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM driver_earnings WHERE order_id=?1)",
                [&order_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !has_earning && !payment_sync_queue_needs_retry(conn, &payment_id)? {
            let payment_status: String = conn
                .query_row(
                    "SELECT COALESCE(payment_status,'pending') FROM orders WHERE id=?1",
                    [&order_id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            return Ok(
                serde_json::json!({"success":true,"data":{"orderId":order_id,"paymentId":payment_id,"paymentMethod":current_method,"paymentStatus":payment_status,"retriedSync":false}}),
            );
        }
        let now = Utc::now().to_rfc3339();
        let tx = crate::db::immediate_transaction(conn)
            .map_err(|e| format!("begin same-method payment edit transaction: {e}"))?;
        refresh_driver_earning_for_payment_method_edit(&tx, &order_id, &now)?;
        let retried_sync = if payment_sync_queue_needs_retry(&tx, &payment_id)? {
            refresh_payment_sync_queue_entry(&tx, &payment_id)?;
            true
        } else {
            false
        };
        let payment_status: String = tx
            .query_row(
                "SELECT COALESCE(payment_status, 'pending') FROM orders WHERE id = ?1",
                params![order_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("reload payment status after same-method edit: {e}"))?;
        tx.commit()
            .map_err(|e| format!("commit same-method payment edit: {e}"))?;

        return Ok(serde_json::json!({
            "success": true,
            "data": {
                "orderId": order_id,
                "paymentId": payment_id,
                "paymentMethod": current_method,
                "paymentStatus": payment_status,
                "retriedSync": retried_sync,
            }
        }));
    }

    let now = Utc::now().to_rfc3339();
    let staff_transaction = if support.is_none() {
        Some(
            crate::db::immediate_transaction(conn)
                .map_err(|e| format!("begin payment method update transaction: {e}"))?,
        )
    } else {
        None
    };
    let conn = staff_transaction.as_deref().unwrap_or(conn);
    conn.execute(
        "UPDATE order_payments
         SET method = ?1,
             payment_origin = CASE WHEN TRIM(COALESCE(payment_origin,''))='' THEN 'manual' ELSE payment_origin END,
             cash_received = CASE
                WHEN ?1 = 'cash' THEN CAST(
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER)) AS REAL
                ) / 100.0
                ELSE NULL
             END,
             cash_received_cents = CASE
                WHEN ?1 = 'cash' THEN COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))
                ELSE NULL
             END,
             change_given = CASE WHEN ?1 = 'cash' THEN 0 ELSE NULL END,
             change_given_cents = CASE WHEN ?1 = 'cash' THEN 0 ELSE NULL END,
             updated_at = ?2
         WHERE id = ?3",
        params![next_method, now, payment_id],
    )
    .map_err(|e| format!("update local payment method: {e}"))?;
    let mut evidence:Value=conn.query_row("SELECT json_object('paymentId',id,'orderId',order_id,'idempotencyKey',idempotency_key,'amountCents',COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)),'currency',currency,'fromMethod',?2,'toMethod',?3,'charged',json('false')) FROM order_payments WHERE id=?1",params![payment_id,current_method,next_method],|r| { let raw:String=r.get(0)?;Ok(serde_json::from_str(&raw).unwrap_or(Value::Null)) }).map_err(|e|e.to_string())?;
    let (audit_id, actor) = if let Some(approval) = support {
        evidence["support"] = approval.audit_payload();
        (
            approval.command_id().to_owned(),
            order_ownership::AuditActor::default(),
        )
    } else {
        (
            Uuid::new_v4().to_string(),
            order_ownership::resolve_audit_actor(conn, actor),
        )
    };
    conn.execute(
        "INSERT INTO recovery_action_log (
            id, action_id, issue_code, entity_type, entity_id, order_id, success,
            payload_json, created_at, actor_staff_id, actor_staff_name
         ) VALUES (?1, 'manual_payment_method_correction', 'MANUAL_PAYMENT_METHOD_CORRECTION',
            'payment', ?2, ?3, 1, ?4, ?5, ?6, ?7)",
        params![
            audit_id,
            payment_id,
            order_id,
            evidence.to_string(),
            now,
            actor.staff_id,
            actor.staff_name
        ],
    )
    .map_err(|e| format!("Write manual tender correction audit: {e}"))?;
    if next_method == "cash" {
        order_ownership::correct_delivery_cash_tender(conn, &order_id, &payment_id, &now)?;
    } else {
        // An old server can treat a stale cash replay as another method edit.
        let _ = crate::db::delete_setting(
            conn,
            "local",
            &format!("delivery_cash_custody:{payment_id}"),
        );
    }
    recompute_order_payment_state(conn, &order_id, &now, &payment_id)?;
    refresh_driver_earning_for_payment_method_edit(conn, &order_id, &now)?;
    refresh_payment_sync_queue_entry(conn, &payment_id)?;
    let payment_status: String = conn
        .query_row(
            "SELECT COALESCE(payment_status, 'pending') FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("reload payment status after method edit: {e}"))?;
    if let Some(tx) = staff_transaction {
        tx.commit()
            .map_err(|e| format!("commit payment method update: {e}"))?;
    }

    info!(
        order_id = %order_id,
        payment_id = %payment_id,
        method = %next_method,
        "Payment method updated"
    );

    Ok(serde_json::json!({
        "success": true,
        "data": {
            "orderId": order_id,
            "paymentId": payment_id,
            "paymentMethod": next_method,
            "paymentStatus": payment_status,
            "retriedSync": false,
        }
    }))
}

// ---------------------------------------------------------------------------
// Void payment
// ---------------------------------------------------------------------------

/// Void a previously-recorded payment.
///
/// Delegates to `refunds::void_payment_with_adjustment` which marks the
/// payment as voided, reverts the order status, and creates a
/// `payment_adjustments` audit record in a single transaction.
pub fn void_payment(
    db: &DbState,
    payment_id: &str,
    reason: &str,
    voided_by: Option<&str>,
    voided_by_shift_id: Option<&str>,
) -> Result<Value, String> {
    crate::refunds::void_payment_with_adjustment(
        db,
        payment_id,
        reason,
        voided_by,
        voided_by_shift_id,
    )
}

// ---------------------------------------------------------------------------
// Query payments
// ---------------------------------------------------------------------------

type PaymentRow = (
    String,
    String,
    String,
    f64,
    String,
    String,
    Option<f64>,
    Option<f64>,
    Option<String>,
    f64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    f64,
    Option<String>,
    Option<i64>,
    f64,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// Additive projection on a canonical gift row: `split` and `full` only when
/// the gift journal proved them, otherwise `unavailable` with a safe reason.
/// Secret-free and money-free by construction.
fn original_gift_split_json(split: &OriginalGiftSplit) -> Value {
    match split {
        OriginalGiftSplit::Split {
            group_id,
            portion_id,
        } => serde_json::json!({
            "classification": "split",
            "splitGroupId": group_id,
            "splitPortionId": portion_id,
        }),
        OriginalGiftSplit::Full => serde_json::json!({ "classification": "full" }),
        OriginalGiftSplit::Unavailable(reason) => serde_json::json!({
            "classification": "unavailable",
            "reason": reason,
        }),
    }
}

/// A read-only original-provenance proof for routing a restored order to a new
/// collection. Never use the display origin's legacy `manual` default as proof.
fn is_proven_manual_original(
    conn: &Connection,
    order_id: &str,
    payment_id: &str,
) -> Result<bool, String> {
    let (method, origin, device, reference, metadata): (
        String,
        String,
        String,
        String,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT LOWER(TRIM(method)), LOWER(TRIM(COALESCE(payment_origin,''))),
                TRIM(COALESCE(terminal_device_id,'')), TRIM(COALESCE(transaction_ref,'')), metadata
         FROM order_payments WHERE id=?1 AND order_id=?2",
            params![payment_id, order_id],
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
        .map_err(|error| error.to_string())?;
    if !crate::manual_order_cancellation::original_is_manual_with_metadata(
        &method,
        &origin,
        &device,
        &reference,
        metadata.as_deref(),
    ) || payment_is_placeholder(conn, payment_id)?
        || payment_is_platform_settlement(conn, payment_id)?
        || payment_is_platform_held_set_aside(conn, payment_id)?
    {
        return Ok(false);
    }
    let has_provider_sale: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ecr_transactions
         WHERE order_id=?1 AND LOWER(transaction_type)='sale')",
            [order_id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    Ok(!has_provider_sale)
}

fn load_order_payment_rows(conn: &Connection, order_id: &str) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            // W4b: cols 3 (amount), 6 (cash_received), 7 (change_given),
            // 9 (discount_amount), and 20 (refunds aggregate) read from
            // cents-with-real-fallback shim (removed in 4e).
            "SELECT op.id, op.order_id, op.method,
                    COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0),
                    op.currency, op.status,
                    COALESCE(op.cash_received_cents, CAST(ROUND(op.cash_received * 100) AS INTEGER)),
                    COALESCE(op.change_given_cents, CAST(ROUND(op.change_given * 100) AS INTEGER)),
                    op.transaction_ref,
                    COALESCE(op.discount_amount_cents, CAST(ROUND(op.discount_amount * 100) AS INTEGER), 0),
                    COALESCE(op.payment_origin, 'manual'),
                    op.terminal_device_id,
                    op.staff_id, op.staff_shift_id, op.voided_at, op.voided_by,
                    op.void_reason, op.sync_status, op.created_at, op.updated_at,
                    COALESCE((
                        SELECT SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)))
                        FROM payment_adjustments pa
                        WHERE pa.payment_id = op.id
                          AND pa.adjustment_type = 'refund'
                    ), 0), op.table_session_id, op.seat_number,
                    COALESCE(op.tip_amount_cents, CAST(ROUND(op.tip_amount * 100) AS INTEGER), 0),
                    op.remote_payment_id,
                    CASE WHEN typeof(op.amount_cents) = 'integer' THEN op.amount_cents END,
                    CASE WHEN op.payment_origin='terminal' AND json_valid(op.metadata)
                         THEN CAST(json_extract(op.metadata,'$.excess_reversal') AS TEXT) END
             FROM order_payments op
             WHERE op.order_id = ?1
             ORDER BY op.created_at DESC",
        )
        .map_err(|error| error.to_string())?;

    let mut has_unreadable_rows = false;
    let rows: Vec<PaymentRow> = stmt
        .query_map(params![order_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<i64>>(6)?
                    .map(|c| Cents::new(c).to_f64_dp2()),
                row.get::<_, Option<i64>>(7)?
                    .map(|c| Cents::new(c).to_f64_dp2()),
                row.get::<_, Option<String>>(8)?,
                Cents::new(row.get::<_, i64>(9)?).to_f64_dp2(),
                row.get::<_, String>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, String>(17)?,
                row.get::<_, String>(18)?,
                row.get::<_, String>(19)?,
                Cents::new(row.get::<_, i64>(20)?).to_f64_dp2(),
                row.get(21)?,
                row.get(22)?,
                Cents::new(row.get::<_, i64>(23)?).to_f64_dp2(),
                row.get(24)?,
                row.get(25)?,
                row.get(26)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .filter_map(|row| match row {
            Ok(payment) => Some(payment),
            Err(error) => {
                has_unreadable_rows = true;
                warn!("skipping malformed payment row: {error}");
                None
            }
        })
        .collect();
    drop(stmt);

    // Resolved once, and only when a gift row needs its original split proven.
    let gift_scope = if rows.iter().any(|row| row.2 == GIFT_CARD_METHOD) {
        gift_cards::resolve_trusted_scope(conn)
    } else {
        None
    };

    rows.into_iter()
        .map(|row| {
            let items = load_payment_items_for_payment(conn, &row.0)?;
            let financial_status = if row.5 == "completed" && row.2 != GIFT_CARD_METHOD {
                canonical_return_status(conn, &row.0)?.unwrap_or_else(|| row.5.clone())
            } else {
                row.5.clone()
            };
            // Read-only coverage view: a gift row's refunded amount is its
            // effective reversal, proven return floor included, not a payout.
            let refunded_amount = if row.2 == GIFT_CARD_METHOD {
                Cents::new(effective_reversed_cents(
                    conn,
                    &row.0,
                    &row.1,
                    &row.2,
                    Cents::round_half_even(row.3).as_i64(),
                    Cents::round_half_even(row.20).as_i64(),
                )?)
                .to_f64_dp2()
            } else {
                row.20
            };
            let remaining_refundable = ((row.3 - refunded_amount).max(0.0) * 100.0).round() / 100.0;
            // Proven by the gift journal against the stored integer gross (col
            // 25); money, refunds and status stay this canonical row's own.
            let original_gift_split = (row.2 == GIFT_CARD_METHOD).then(|| {
                original_gift_split_json(&gift_cards::original_gift_split(
                    conn,
                    gift_scope.as_ref(),
                    &gift_cards::CanonicalGiftRow {
                        method: &row.2,
                        local_payment_id: &row.0,
                        remote_payment_id: row.24.as_deref(),
                        local_order_id: &row.1,
                        currency: &row.4,
                        gross_cents: row.25,
                    },
                ))
            });
            let mut payment = serde_json::json!({
                "id": row.0,
                "orderId": row.1,
                "method": row.2,
                "amount": row.3,
                "currency": row.4,
                "status": financial_status,
                "cashReceived": row.6,
                "changeGiven": row.7,
                "transactionRef": row.8,
                "discountAmount": row.9,
                "paymentOrigin": row.10,
                "terminalApproved": row.10 == "terminal",
                "terminalDeviceId": row.11,
                "staffId": row.12,
                "staffShiftId": row.13,
                "voidedAt": row.14,
                "voidedBy": row.15,
                "voidReason": row.16,
                "syncStatus": row.17,
                "createdAt": row.18,
                "updatedAt": row.19,
                "refundedAmount": refunded_amount,
                "tableSessionId": row.21,
                "table_session_id": row.21,
                "seatNumber": row.22,
                "tipAmount": row.23,
                "remotePaymentId": row.24,
                "remainingRefundable": remaining_refundable,
                "isProvenManualOriginal": !has_unreadable_rows
                    && is_proven_manual_original(conn, order_id, &row.0)?,
                "items": items,
            });
            if row.2 == "card" && row.10 == "terminal" {
                if let Some(link) = row
                    .26
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .filter(Value::is_object)
                {
                    payment["excessReversal"] = link;
                }
            }
            if row.2 == "twint" {
                // A manual receipt is identified by its retained operation,
                // never by a fabricated provider transaction reference.
                let (key, metadata): (Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT idempotency_key,metadata FROM order_payments WHERE id=?1",
                        params![row.0],
                        |record| Ok((record.get(0)?, record.get(1)?)),
                    )
                    .map_err(|e| e.to_string())?;
                payment["idempotencyKey"] = serde_json::json!(key);
                payment["metadata"] = metadata
                    .and_then(|value| serde_json::from_str::<Value>(&value).ok())
                    .unwrap_or(Value::Null);
            }
            if let Some(original_gift_split) = original_gift_split {
                payment["originalGiftSplit"] = original_gift_split;
            }
            // Shared rule R1 (round 3 review, 01/10/2026): the delivery
            // platform's settlement row is never voided or refunded at the
            // till; the refund screen offers neither on it. Named only on
            // such a row, so every other row keeps its JSON shape.
            if payment_is_platform_settlement(conn, &row.0)? {
                payment["platformSettlement"] = Value::Bool(true);
            }
            // Shared rule R4: the server refused this till payment because
            // the platform holds the order's money. The payment edit never
            // offers to collect or record the order's money again.
            if payment_is_platform_held_set_aside(conn, &row.0)? {
                payment["platformHeldSetAside"] = Value::Bool(true);
            }
            Ok(payment)
        })
        .collect()
}

/// One completed payment as a settled gift card fiscal receipt reads it.
#[derive(Debug, Clone)]
pub(crate) struct SettledFiscalTender {
    pub id: String,
    pub method: String,
    /// The stored ISO currency, unconverted; `None` when the row has none.
    pub currency: Option<String>,
    /// Amount less its refund and void adjustments (a gift card row: or its
    /// proven return floor when larger), in cents.
    pub net_cents: i64,
}

/// Strict read of an order's completed payments for a settled gift card
/// fiscal receipt. Unlike `load_order_payment_rows`, a row that cannot be read
/// is an error, never an omitted tender, and currencies are returned as
/// stored. Read-only: nothing is recorded or converted.
pub(crate) fn load_settled_fiscal_tenders(
    conn: &Connection,
    order_id: &str,
) -> Result<Vec<SettledFiscalTender>, String> {
    let mut stmt = conn
        .prepare(
            &format!("SELECT op.id, op.method, op.currency,
                    COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)),
                    COALESCE((
                        SELECT SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)))
                        FROM payment_adjustments pa
                        WHERE pa.payment_id = op.id
                          AND pa.adjustment_type IN ('refund', 'void')
                    ), 0)
             FROM order_payments op
             WHERE op.order_id = ?1 AND ({status}) = 'completed'
             ORDER BY op.created_at ASC, op.id ASC",status=financial_payment_status_sql(conn,"op")?),
        )
        .map_err(|error| format!("prepare settled fiscal tenders: {error}"))?;
    let rows = stmt
        .query_map(params![order_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .map_err(|error| format!("read settled fiscal tenders: {error}"))?;
    let mut tenders = Vec::new();
    for row in rows {
        let (id, method, currency, amount_cents, adjusted_cents) =
            row.map_err(|error| format!("read settled fiscal tender: {error}"))?;
        let amount_cents =
            amount_cents.ok_or_else(|| format!("payment {id} has no readable amount"))?;
        let reversed_cents =
            effective_reversed_cents(conn, &id, order_id, &method, amount_cents, adjusted_cents)?;
        tenders.push(SettledFiscalTender {
            id,
            method,
            currency,
            net_cents: amount_cents - reversed_cents,
        });
    }
    Ok(tenders)
}

pub(crate) fn load_order_settlement_snapshot(
    conn: &Connection,
    order_id: &str,
) -> Result<OrderSettlementSnapshot, String> {
    let balance = load_order_payment_balance_snapshot(conn, order_id)?;
    let completed_payments = load_order_payment_rows(conn, order_id)?
        .into_iter()
        .filter(|payment| payment.get("status").and_then(Value::as_str) == Some("completed"))
        .collect();
    Ok(OrderSettlementSnapshot {
        order_total: balance.order_total,
        net_paid: balance.net_paid,
        outstanding_amount: balance.outstanding_amount,
        completed_payments,
        ledger_generation: balance.ledger_generation,
    })
}

/// Return one read-transaction view of the order total, completed payment rows,
/// refunds, and remaining balance. The distinct API avoids changing the legacy
/// `get_order_payments` array contract used by existing renderer screens.
pub fn get_order_settlement_snapshot(db: &DbState, order_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    conn.execute_batch("BEGIN DEFERRED")
        .map_err(|error| format!("begin settlement snapshot transaction: {error}"))?;
    let result = (|| -> Result<(String, OrderSettlementSnapshot), String> {
        let actual_order_id =
            resolve_order_id(&conn, order_id).ok_or_else(|| "Order not found".to_string())?;
        let snapshot = load_order_settlement_snapshot(&conn, &actual_order_id)?;
        Ok((actual_order_id, snapshot))
    })();

    match result {
        Ok((actual_order_id, snapshot)) => {
            conn.execute_batch("COMMIT")
                .map_err(|error| format!("commit settlement snapshot transaction: {error}"))?;
            let values = settlement_snapshot_json(snapshot);
            Ok(serde_json::json!({
                "success": true,
                "orderId": actual_order_id,
                "orderTotal": values["orderTotal"],
                "netPaid": values["netPaid"],
                "outstandingAmount": values["outstandingAmount"],
                "completedPayments": values["completedPayments"],
                "generation": values["generation"],
            }))
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Get all payments for an order.
pub fn get_order_payments(db: &DbState, order_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    Ok(serde_json::json!(load_order_payment_rows(&conn, order_id)?))
}

/// Get items already paid for in an order (used by split-by-items UI).
pub fn get_paid_items(db: &DbState, order_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare(
            "SELECT pi.id, pi.payment_id, pi.order_id, pi.item_index,
                    pi.item_name, pi.item_quantity, pi.item_amount, pi.created_at,
                    op.method AS payment_method, op.status AS payment_status,
                    pi.order_item_id, op.table_session_id
             FROM payment_items pi
             JOIN order_payments op ON op.id = pi.payment_id
             WHERE pi.order_id = ?1 AND op.status = 'completed'
             ORDER BY pi.item_index ASC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map(params![order_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "paymentId": row.get::<_, String>(1)?,
                "orderId": row.get::<_, String>(2)?,
                "itemIndex": row.get::<_, i32>(3)?,
                "itemName": row.get::<_, String>(4)?,
                "itemQuantity": row.get::<_, i32>(5)?,
                "itemAmount": row.get::<_, f64>(6)?,
                "createdAt": row.get::<_, String>(7)?,
                "paymentMethod": row.get::<_, String>(8)?,
                "paymentStatus": row.get::<_, String>(9)?,
                "order_item_id": row.get::<_, Option<String>>(10)?,
                "table_session_id": row.get::<_, Option<String>>(11)?,
            }))
        })
        .map_err(|e| e.to_string())?;

    let mut items = Vec::new();
    for row in rows {
        match row {
            Ok(item) => items.push(item),
            Err(e) => warn!("skipping malformed payment_item row: {e}"),
        }
    }

    Ok(serde_json::json!(items))
}

// ---------------------------------------------------------------------------
// Receipt preview
// ---------------------------------------------------------------------------

/// Build an HTML receipt preview from the order using the same renderer as the print pipeline.
///
/// This ensures the in-app preview matches the physical printed receipt exactly.
pub fn get_receipt_preview(db: &DbState, order_id: &str) -> Result<Value, String> {
    // Build the same document used by the print pipeline
    let doc = receipt_renderer::ReceiptDocument::OrderReceipt(print::build_order_receipt_doc(
        db, order_id,
    )?);

    // Resolve layout config (template, store info, currency, etc.)
    let profile = printers::resolve_printer_profile_for_role(db, None, Some("receipt"))?
        .unwrap_or_else(|| serde_json::json!({}));
    let mut layout = print::resolve_layout_config(db, &profile, "order_receipt")?;
    print::apply_order_currency_to_layout(db, order_id, &mut layout)?;

    // Render using the canonical receipt renderer
    let html = receipt_renderer::render_html(&doc, &layout);

    Ok(serde_json::json!({
        "success": true,
        "html": html,
    }))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

fn num_field(v: &Value, key: &str) -> Option<f64> {
    // Reject NaN and ±Infinity at the field-reading layer so downstream
    // comparisons like `amount <= 0.0` (which are NaN-unsafe) stay sound.
    v.get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

#[allow(dead_code)]
fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use rusqlite::{params, Connection};

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        // Tests model a configured store; legacy/missing authority is tested explicitly.
        for (category, key, value) in [
            ("terminal", "branch_id", "b1"),
            ("restaurant", "store_currency_branch_id", "b1"),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            db::set_setting(&conn, category, key, value).unwrap();
        }
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    /// Fresh-collection fixtures must name a trusted store and an active owner.
    /// Individual SQL rows below explicitly carry their original currency; this
    /// helper never fills historical rows or changes a recorded money snapshot.
    fn configure_current_money_fixture(
        db: &DbState,
        branch: &str,
        currency: &str,
        seed_cashier: bool,
    ) {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "terminal", "branch_id", branch).unwrap();
        db::set_setting(&conn, "restaurant", "store_currency_branch_id", branch).unwrap();
        db::set_setting(&conn, "restaurant", "currency", currency).unwrap();
        if seed_cashier {
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, branch_id, terminal_id, role_type, check_in_time, status, currency, created_at, updated_at)
                 VALUES ('configured-payment-cashier', 'configured-cashier', ?1, 'test-terminal', 'cashier', 'now', 'active', ?2, 'now', 'now')",
                params![branch, currency],
            ).unwrap();
        }
    }

    #[path = "waiter_tip_scenarios.rs"]
    mod waiter_tip_scenarios;

    // Test-only SQLite C API authorizer: denies the real metadata-column read
    // while ordinary order headers remain readable. No dependency feature,
    // fake statement result, production handle, or live database is involved.
    fn deny_ecommerce_metadata_read(conn: &Connection) {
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

    #[test]
    fn ecommerce_unavailable_metadata_refuses_mutation_with_readable_header() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        deny_ecommerce_metadata_read(&conn);
        let total: f64 = conn
            .query_row(
                "SELECT total_amount FROM orders WHERE id='principal-tip-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(total, 12.0);
        assert!(conn
            .query_row(
                "SELECT ghost_metadata FROM orders WHERE id='principal-tip-order'",
                [],
                |row| row.get::<_, Option<String>>(0)
            )
            .is_err());
        for status in [None, Some("pending"), Some("cancelled")] {
            assert!(
                ensure_ecommerce_order_mutation_allowed(&conn, "principal-tip-order", status)
                    .is_err(),
                "metadata observation failure must never authorize an order mutation"
            );
        }
    }

    #[test]
    fn ecommerce_unavailable_metadata_never_reports_store_collectable() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        deny_ecommerce_metadata_read(&conn);
        assert!(
            !order_money_is_store_collectable(&conn, "principal-tip-order"),
            "an unavailable ownership read cannot establish store money authority"
        );
    }

    #[test]
    fn ecommerce_corrupt_metadata_never_authorizes_mutation_or_collection() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET ghost_metadata='{' WHERE id='principal-tip-order'",
            [],
        )
        .unwrap();
        assert!(
            ensure_ecommerce_order_mutation_allowed(&conn, "principal-tip-order", None).is_err()
        );
        assert!(!order_money_is_store_collectable(
            &conn,
            "principal-tip-order"
        ));
    }

    #[test]
    fn ecommerce_ordinary_missing_metadata_keeps_existing_authority() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        for raw in [
            None,
            Some(""),
            Some("   "),
            Some("null"),
            Some("{}"),
            Some(r#"{"ecommerce":null}"#),
        ] {
            conn.execute(
                "UPDATE orders SET ghost_metadata=?1 WHERE id='principal-tip-order'",
                [raw],
            )
            .unwrap();
            assert_eq!(
                ecommerce_disposition(&conn, "principal-tip-order").unwrap(),
                None
            );
            assert!(order_money_is_store_collectable(
                &conn,
                "principal-tip-order"
            ));
            ensure_ecommerce_order_mutation_allowed(&conn, "principal-tip-order", None).unwrap();
        }
    }

    #[test]
    fn operating_currency_fresh_payment_requires_original_order_and_shift_units() {
        let db = test_db();
        principal_tip_order(&db);
        let mut input = build_payment_record_input(
            &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":12}),
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            resolve_local_payment_currency(&conn, &input).unwrap(),
            "EUR"
        );
        conn.execute("INSERT INTO staff_shifts(id,staff_id,branch_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('other-unit','other-staff','b1','driver','now','active','CHF','now','now')", []).unwrap();
        input.requested_staff_shift_id = Some("other-unit".into());
        assert_eq!(
            resolve_local_payment_currency(&conn, &input).unwrap_err(),
            "SHIFT_CURRENCY_MISMATCH"
        );
        conn.execute("INSERT INTO orders(id,items,total_amount,status,order_type,payment_status,branch_id,created_at,updated_at) VALUES('legacy-unit','[]',12,'pending','pickup','pending','b1','old','old')", []).unwrap();
        input.order_id = "legacy-unit".into();
        input.requested_staff_shift_id = None;
        assert_eq!(
            resolve_local_payment_currency(&conn, &input).unwrap_err(),
            "ORDER_CURRENCY_UNAVAILABLE"
        );
    }

    fn waiter_check_cashier_fixture() -> DbState {
        waiter_check_cashier_fixture_with_currency("CHF")
    }

    fn waiter_check_cashier_fixture_with_currency(collector_currency: &str) -> DbState {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "CHF", false);
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "terminal", "terminal_id", "main-terminal").unwrap();
        conn.execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('collecting-shift','collecting-cashier','b1','main-terminal','cashier','now','active',?1,'now','now')", params![collector_currency]).unwrap();
        conn.execute("INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,currency,opened_at,created_at,updated_at) VALUES('collecting-drawer','collecting-shift','collecting-cashier','b1','main-terminal',100,10000,?1,'now','now','now')", params![collector_currency]).unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,order_type,payment_status,branch_id,terminal_id,staff_shift_id,staff_id,table_session_id,currency,created_at,updated_at) VALUES('waiter-check','[]',10.5,1050,'pending','dine-in','pending','b1','waiter-terminal','foreign-waiter-shift','original-waiter','table-session','CHF','now','now')", []).unwrap();
        drop(conn);
        db
    }

    fn waiter_check_cash_payload() -> Value {
        serde_json::json!({"orderId":"waiter-check","method":"cash","amount":10.5,"idempotencyKey":"waiter-check-original-cash"})
    }

    #[test]
    fn cashier_currency_waiter_check_uses_collector_without_reassigning_waiter() {
        let db = waiter_check_cashier_fixture();
        record_payment(&db, &waiter_check_cash_payload()).unwrap();
        let conn = db.conn.lock().unwrap();
        let receipt: (String, String, String) = conn.query_row("SELECT currency,staff_shift_id,staff_id FROM order_payments WHERE order_id='waiter-check'", [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
        assert_eq!(
            receipt,
            (
                "CHF".into(),
                "collecting-shift".into(),
                "collecting-cashier".into()
            )
        );
        let owner: (String, String, String) = conn
            .query_row(
                "SELECT staff_shift_id,staff_id,terminal_id FROM orders WHERE id='waiter-check'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            owner,
            (
                "foreign-waiter-shift".into(),
                "original-waiter".into(),
                "waiter-terminal".into()
            )
        );
        let cash: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE id='collecting-drawer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cash, 10.5);
    }

    #[test]
    fn cashier_currency_explicit_missing_shift_does_not_fall_back() {
        let db = waiter_check_cashier_fixture();
        let mut payload = waiter_check_cash_payload();
        payload["staffShiftId"] = serde_json::json!("explicit-missing-shift");
        assert_eq!(
            record_payment(&db, &payload).unwrap_err(),
            "EDIT_PAYMENT_COLLECTOR_UNAVAILABLE"
        );
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn cashier_currency_known_collector_mismatch_is_refused() {
        let db = waiter_check_cashier_fixture_with_currency("EUR");
        assert_eq!(
            record_payment(&db, &waiter_check_cash_payload()).unwrap_err(),
            "SHIFT_CURRENCY_MISMATCH"
        );
    }

    #[test]
    fn cashier_currency_no_active_cashier_does_not_use_order_waiter() {
        let db = waiter_check_cashier_fixture();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET status='closed' WHERE id='collecting-shift'",
                [],
            )
            .unwrap();
        assert_eq!(
            record_payment(&db, &waiter_check_cash_payload()).unwrap_err(),
            "SHIFT_CURRENCY_UNAVAILABLE"
        );
    }

    #[test]
    fn cashier_currency_explicit_shift_branch_fence_remains() {
        let db = waiter_check_cashier_fixture();
        db.conn.lock().unwrap().execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('foreign-branch-shift','other-cashier','other-branch','other-terminal','cashier','now','active','CHF','now','now')", []).unwrap();
        let mut payload = waiter_check_cash_payload();
        payload["staffShiftId"] = serde_json::json!("foreign-branch-shift");
        assert_eq!(
            record_payment(&db, &payload).unwrap_err(),
            "OPERATING_CURRENCY_BRANCH_MISMATCH"
        );
    }

    #[test]
    fn cashier_currency_current_terminal_takes_precedence_over_other_cashier() {
        let db = waiter_check_cashier_fixture();
        db.conn.lock().unwrap().execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('other-till-shift','other-cashier','b1','other-terminal','cashier','zz-later','active','EUR','now','now')", []).unwrap();
        record_payment(&db, &waiter_check_cash_payload()).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT staff_shift_id FROM order_payments WHERE order_id='waiter-check'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "collecting-shift"
        );
    }

    #[test]
    fn cashier_currency_original_receipt_replay_preflight_keeps_collector_and_currency() {
        let db = waiter_check_cashier_fixture();
        let payload = waiter_check_cash_payload();
        record_payment(&db, &payload).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE staff_shifts SET status='closed' WHERE id='collecting-shift'",
                [],
            )
            .unwrap();
            db::set_setting(&conn, "restaurant", "currency", "USD").unwrap();
        }
        {
            let conn = db.conn.lock().unwrap();
            let mut retry = payload.clone();
            prepare_local_payment_currency(&conn, &mut retry).unwrap();
            assert_eq!(retry["currency"], "CHF");
            assert!(retry.get("staffShiftId").is_none());
        }
        // Generic cash already refuses a fully covered second save. The
        // currency preflight must retain original money without reopening it.
        assert!(record_payment(&db, &payload)
            .unwrap_err()
            .contains("exceeds outstanding balance"));
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE order_id='waiter-check'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT currency,staff_shift_id FROM order_payments WHERE order_id='waiter-check'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            )
            .unwrap(),
            ("CHF".into(), "collecting-shift".into())
        );
    }

    #[test]
    fn cashier_currency_explicit_ineligible_collector_never_falls_back() {
        for (role, status, terminal, expected) in [
            (
                "cashier",
                "closed",
                "main-terminal",
                "SHIFT_CURRENCY_UNAVAILABLE",
            ),
            (
                "server",
                "active",
                "main-terminal",
                "SHIFT_CURRENCY_UNAVAILABLE",
            ),
            (
                "cashier",
                "active",
                "other-terminal",
                "PAYMENT_COLLECTOR_TERMINAL_MISMATCH",
            ),
        ] {
            let db = waiter_check_cashier_fixture();
            db.conn.lock().unwrap().execute(
                "INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at)
                 VALUES('explicit-shift','explicit-staff','b1',?1,?2,'now',?3,'CHF','now','now')",
                params![terminal, role, status],
            ).unwrap();
            let mut payload = waiter_check_cash_payload();
            payload["staffShiftId"] = serde_json::json!("explicit-shift");
            assert_eq!(record_payment(&db, &payload).unwrap_err(), expected);
            assert_eq!(
                db.conn
                    .lock()
                    .unwrap()
                    .query_row("SELECT count(*) FROM order_payments", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn cashier_currency_staff_identity_must_match_explicit_shift() {
        let db = waiter_check_cashier_fixture();
        let mut payload = waiter_check_cash_payload();
        payload["staffShiftId"] = serde_json::json!("collecting-shift");
        payload["staffId"] = serde_json::json!("different-staff");
        assert_eq!(
            record_payment(&db, &payload).unwrap_err(),
            "PAYMENT_COLLECTOR_STAFF_MISMATCH"
        );
    }

    #[test]
    fn cashier_currency_preflight_freezes_collector_and_remote_mirror_keeps_waiter() {
        let db = waiter_check_cashier_fixture();
        let conn = db.conn.lock().unwrap();
        let mut payload = waiter_check_cash_payload();
        prepare_local_payment_currency(&conn, &mut payload).unwrap();
        assert_eq!(payload["currency"], "CHF");
        assert_eq!(payload["staffShiftId"], "collecting-shift");
        assert_eq!(payload["staffId"], "collecting-cashier");
        assert_eq!(payload["collectedBy"], "cashier_drawer");

        payload["paymentOrigin"] = serde_json::json!("sync_reconstructed");
        payload.as_object_mut().unwrap().remove("staffShiftId");
        payload.as_object_mut().unwrap().remove("staffId");
        payload.as_object_mut().unwrap().remove("collectedBy");
        let input = build_payment_record_input(&payload).unwrap();
        let recorded = record_payment_in_connection(
            &conn,
            &input,
            &PaymentInsertOptions::applied(Some("remote-table-payment".into())),
        )
        .unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT staff_shift_id,staff_id FROM order_payments WHERE id=?1",
                params![recorded.payment_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            )
            .unwrap(),
            ("foreign-waiter-shift".into(), "original-waiter".into())
        );
        assert_eq!(
            conn.query_row(
                "SELECT staff_shift_id FROM orders WHERE id='waiter-check'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "foreign-waiter-shift"
        );
    }

    #[test]
    fn new_payments_use_country_currency_and_existing_money_keeps_its_unit() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "restaurant", "currency", "CHF").unwrap();
        }
        principal_tip_order(&db);
        record_payment(&db, &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":6,"idempotencyKey":"country-first"})).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                crate::fiscal::payload_builder::resolve_order_payment_currency(
                    &conn,
                    "principal-tip-order"
                )
                .unwrap()
                .as_deref(),
                Some("CHF")
            );
            db::set_setting(&conn, "restaurant", "currency", "EUR").unwrap();
        }
        assert_eq!(record_payment(&db, &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":6,"idempotencyKey":"country-remaining"})).unwrap_err(), "ORDER_CURRENCY_MISMATCH");
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            crate::fiscal::payload_builder::resolve_order_payment_currency(
                &conn,
                "principal-tip-order"
            )
            .unwrap()
            .as_deref(),
            Some("CHF")
        );
    }

    #[test]
    fn explicit_stale_currency_cannot_override_a_new_store_payment() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "restaurant", "currency", "CHF").unwrap();
        }
        principal_tip_order(&db);
        let error = record_payment(&db, &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":12,"currency":"EUR"})).unwrap_err();
        assert_eq!(error, "PAYMENT_CURRENCY_MISMATCH");
    }

    #[test]
    fn approved_terminal_currency_survives_country_change_before_recording() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO ecr_devices (id,name,device_type,brand,protocol,connection_type,connection_details) VALUES ('device-1','Card','payment_terminal','generic','generic','network','{}')", []).unwrap();
        db::ecr_insert_transaction(
            &conn,
            &serde_json::json!({
                "id":"country-approved","deviceId":"device-1","orderId":"principal-tip-order",
                "transactionType":"sale","amount":1200,"currency":"CHF","status":"approved",
                "startedAt":"2026-10-04T10:00:00Z"
            }),
        )
        .unwrap();
        db::set_setting(&conn, "restaurant", "store_currency_available", "false").unwrap();
        let input = build_payment_record_input(&serde_json::json!({"orderId":"principal-tip-order","method":"card","amount":12,"paymentOrigin":"terminal","transactionRef":"country-approved"})).unwrap();
        assert_eq!(
            resolve_local_payment_currency(&conn, &input).unwrap(),
            "CHF"
        );
    }

    #[test]
    fn durable_cash_recovery_keeps_original_currency_when_store_becomes_unavailable() {
        let db = test_db();
        principal_tip_order(&db);
        let payload = serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":12,"currency":"CHF","idempotencyKey":"confirmed-cash"});
        let entry = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
            "principal-tip-order",
            &payload,
            None,
            "now",
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            crate::unsaved_payments::record(&conn, &entry).unwrap();
            db::set_setting(&conn, "restaurant", "store_currency_available", "false").unwrap();
        }
        crate::unsaved_payments::write_recorded_payment(&db, &entry).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            crate::fiscal::payload_builder::resolve_order_payment_currency(
                &conn,
                "principal-tip-order"
            )
            .unwrap()
            .as_deref(),
            Some("CHF")
        );
    }

    #[test]
    fn another_orders_ecr_reference_cannot_supply_payment_currency() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO ecr_devices (id,name,device_type,brand,protocol,connection_type,connection_details) VALUES ('device-other','Card','payment_terminal','generic','generic','network','{}')", []).unwrap();
        db::ecr_insert_transaction(&conn, &serde_json::json!({"id":"foreign-approved","deviceId":"device-other","orderId":"other-order","transactionType":"sale","amount":1200,"currency":"CHF","status":"approved","startedAt":"now"})).unwrap();
        let input = build_payment_record_input(&serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":12,"transactionRef":"foreign-approved"})).unwrap();
        assert_eq!(
            resolve_local_payment_currency(&conn, &input).unwrap_err(),
            "PAYMENT_RECOVERY_IDENTITY_MISMATCH"
        );
    }

    #[test]
    fn missing_country_currency_refuses_a_new_payment_without_ledger_writes() {
        let db = test_db();
        principal_tip_order(&db);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "restaurant", "store_currency_available", "false").unwrap();
        }
        let error = record_payment(
            &db,
            &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":12}),
        )
        .unwrap_err();
        assert_eq!(error, "STORE_CURRENCY_UNAVAILABLE");
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    fn principal_tip_order(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        let currency = crate::shifts::require_operating_currency(&conn, "b1").unwrap();
        conn.execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('principal-tip-cashier','principal-cashier','b1','test-terminal','cashier','now','active',?1,'now','now')", [&currency]).unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,branch_id,currency,created_at,updated_at) VALUES ('principal-tip-order','[]',12,1200,'completed','delivery','pending','pending','b1',?1,'now','now')", [&currency]).unwrap();
    }

    #[test]
    fn payment_principal_tip_partial_then_topup_and_duplicate_guard() {
        let db = test_db();
        principal_tip_order(&db);
        let first = record_payment(&db, &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":14,"tipAmount":8,"idempotencyKey":"tip-first"})).unwrap();
        assert_eq!(first["success"], true);
        {
            let conn = db.conn.lock().unwrap();
            let balance =
                load_order_payment_balance_snapshot(&conn, "principal-tip-order").unwrap();
            assert_eq!((balance.net_paid, balance.outstanding_amount), (6.0, 6.0));
            assert_eq!(
                conn.query_row(
                    "SELECT payment_status FROM orders WHERE id='principal-tip-order'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                "partially_paid"
            );
            assert_eq!(
                load_net_paid_for_order(&conn, "principal-tip-order").unwrap(),
                14.0
            );
        }
        record_payment(&db, &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":6,"idempotencyKey":"tip-topup"})).unwrap();
        assert!(record_payment(&db, &serde_json::json!({"orderId":"principal-tip-order","method":"cash","amount":2,"tipAmount":2,"idempotencyKey":"tip-duplicate"})).is_err());
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT payment_status FROM orders WHERE id='principal-tip-order'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "paid"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(conn.query_row("SELECT amount_cents,tip_amount_cents FROM order_payments WHERE idempotency_key='tip-first'", [], |r| Ok((r.get::<_, i64>(0)?,r.get::<_, i64>(1)?))).unwrap(), (1400,800));
        assert_eq!(
            load_store_taken_net_paid_cents(&conn, "principal-tip-order").unwrap(),
            2000
        );
    }

    #[test]
    fn payment_principal_tip_refund_and_legacy_real_reader() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,tip_amount,status,created_at,updated_at) VALUES ('tip-legacy','principal-tip-order','cash',14,8,'completed','now','now')", []).unwrap();
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,created_at,updated_at) VALUES ('tip-refund','tip-legacy','principal-tip-order','refund',2,200,'tip test refund','now','now')", []).unwrap();
        let balance = load_order_payment_balance_snapshot(&conn, "principal-tip-order").unwrap();
        assert_eq!((balance.net_paid, balance.outstanding_amount), (4.0, 8.0));
        assert_eq!(
            load_net_paid_for_order(&conn, "principal-tip-order").unwrap(),
            12.0
        );
    }

    #[test]
    fn payment_principal_tip_generation_fences_tip_only_changes() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,created_at,updated_at) VALUES ('tip-generation','principal-tip-order','cash',2,200,2,200,'completed','now','now')", []).unwrap();
        let before = load_order_payment_balance_snapshot(&conn, "principal-tip-order").unwrap();
        conn.execute(
            "UPDATE order_payments SET tip_amount=3,tip_amount_cents=300 WHERE id='tip-generation'",
            [],
        )
        .unwrap();
        let after = load_order_payment_balance_snapshot(&conn, "principal-tip-order").unwrap();
        assert_eq!(before.net_paid, after.net_paid);
        assert_ne!(before.ledger_generation, after.ledger_generation);
    }

    #[test]
    fn payment_principal_tip_server_claim_and_approved_card_admission() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        let mut input = collection_input("principal-tip-order", "card");
        input.amount = 14.0;
        input.tip_amount = 8.0;
        input.transaction_ref = Some("tip-approved-card".into());
        assert!(matches!(
            decide_moved_money_collection(&conn, &input).unwrap(),
            MovedMoneyDecision::Collect
        ));
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,sync_status,sync_state,created_at,updated_at) VALUES ('tip-held','principal-tip-order','card',14,1400,8,800,'completed','synced','applied','now','now')", []).unwrap();
        assert!(!server_ledger_backs_claimed_status(&conn, "principal-tip-order", "paid").unwrap());
        assert!(
            server_ledger_backs_claimed_status(&conn, "principal-tip-order", "partially_paid")
                .unwrap()
        );
    }

    /// The outstanding collection collects exactly the balance the Outstanding
    /// modal shows. On an order whose total holds no tip (order tip 0) a
    /// carried tip has no room inside the balance, so the receipt records
    /// none and the change follows the balance shown (06/10/2026; before, the
    /// receipt was the balance plus the tip, more than the screen asked for).
    #[test]
    fn payment_outstanding_collection_charges_only_the_balance_shown() {
        let db = test_db();
        principal_tip_order(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,created_at,updated_at) VALUES ('tip-prepaid','principal-tip-order','cash',6,600,'completed','now','now')", []).unwrap();
        drop(conn);
        let result = record_payment(
            &db,
            &serde_json::json!({
                "orderId":"principal-tip-order", "method":"cash", "amount":1,
                "tipAmount":2, "cashReceived":10, "collectOutstandingBalance":true,
                "idempotencyKey":"tip-outstanding",
            }),
        )
        .unwrap();
        assert_eq!(result["success"], true);
        let conn = db.conn.lock().unwrap();
        assert_eq!(conn.query_row("SELECT amount_cents,tip_amount_cents,change_given_cents FROM order_payments WHERE idempotency_key='tip-outstanding'", [], |row| Ok((row.get::<_, i64>(0)?,row.get::<_, i64>(1)?,row.get::<_, i64>(2)?))).unwrap(), (600,0,400));
        let balance = load_order_payment_balance_snapshot(&conn, "principal-tip-order").unwrap();
        assert_eq!((balance.net_paid, balance.outstanding_amount), (12.0, 0.0));
    }

    /// A desktop checkout (OrderFlow, NewOrderPage, OrderDashboard, the
    /// server's create path): the 2.00 tip is inside the 22.00 total, recorded
    /// as `orders.tip_amount`, and carried by the receipt.
    fn tip_inside_total_order(db: &DbState, order_id: &str) {
        let conn = db.conn.lock().unwrap();
        let currency = crate::shifts::require_operating_currency(&conn, "b1").unwrap();
        conn.execute("INSERT OR IGNORE INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('tip-inside-cashier','tip-inside-staff','b1','test-terminal','cashier','now','active',?1,'now','now')", [&currency]).unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,tip_amount,tip_amount_cents,status,order_type,payment_status,sync_status,branch_id,currency,created_at,updated_at) VALUES (?1,'[]',22,2200,2,200,'completed','delivery','pending','pending','b1',?2,'now','now')", params![order_id, currency]).unwrap();
    }

    fn stored_payment_status(conn: &Connection, order_id: &str) -> String {
        conn.query_row(
            "SELECT payment_status FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    }

    #[test]
    fn single_card_preserves_the_unallocated_tip_without_adding_it_to_gross() {
        let db = test_db();
        tip_inside_total_order(&db, "single-tip");
        db.conn.lock().unwrap().execute("UPDATE orders SET total_amount=24.65,total_amount_cents=2465,tip_amount=1,tip_amount_cents=100 WHERE id='single-tip'", []).unwrap();
        record_payment(&db, &serde_json::json!({"orderId":"single-tip","method":"card","amount":24.65,"includeOutstandingTip":true,"idempotencyKey":"single-tip-card"})).unwrap();
        let conn = db.conn.lock().unwrap();
        let actual: (i64,i64,Option<String>) = conn.query_row("SELECT amount_cents,tip_amount_cents,tip_recipient_role FROM order_payments WHERE order_id='single-tip'", [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
        assert_eq!(actual, (2465, 100, Some("driver".into())));
    }

    #[test]
    fn pending_register_card_instruction_is_durable_for_the_remaining_portion() {
        let db = test_db();
        tip_inside_total_order(&db, "register-tip");
        db.conn.lock().unwrap().execute("UPDATE orders SET total_amount=24.65,total_amount_cents=2465,tip_amount=1,tip_amount_cents=100 WHERE id='register-tip'", []).unwrap();
        record_payment(&db, &serde_json::json!({"orderId":"register-tip","method":"cash","amount":10,"idempotencyKey":"cash-first"})).unwrap();
        let payload = serde_json::json!({"orderId":"register-tip","method":"card","amount":14.65,"tipAmount":1,"registerCardPending":true,"idempotencyKey":"remaining-card"});
        record_payment(&db, &payload).unwrap();
        let conn = db.conn.lock().unwrap();
        let amounts: i64 = conn.query_row("SELECT COALESCE(sum(amount_cents),0) FROM order_payments p JOIN local_settings s ON s.setting_key=p.id WHERE s.setting_category='register_card_pending'", [], |row| row.get(0)).unwrap();
        assert_eq!(amounts, 1465);
        db::set_setting(&conn, "terminal", "organization_id", "org").unwrap();
        db::set_setting(&conn, "terminal", "terminal_id", "test-terminal").unwrap();
        let list = crate::commands::payments::register_card_reminders;
        let reminders = list(&conn, None).unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!(reminders[0]["amountCents"], 1465);
        let id = reminders[0]["paymentId"].as_str().unwrap();
        assert!(list(&conn, Some(id)).unwrap().is_empty());
        assert!(list(&conn, Some(id)).unwrap().is_empty());
        assert_eq!(stored_payment_status(&conn, "register-tip"), "paid");
    }

    #[test]
    fn tip_inside_total_checkout_receipt_pays_the_order_once() {
        let db = test_db();
        tip_inside_total_order(&db, "tip-inside");
        let paid = record_payment(&db, &serde_json::json!({"orderId":"tip-inside","method":"cash","amount":22,"tipAmount":2,"cashReceived":22,"idempotencyKey":"tip-inside-checkout"})).unwrap();
        assert_eq!(paid["success"], true);
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(stored_payment_status(&conn, "tip-inside"), "paid");
            let balance = load_order_payment_balance_snapshot(&conn, "tip-inside").unwrap();
            assert_eq!((balance.net_paid, balance.outstanding_amount), (22.0, 0.0));
            assert!(ledger_backs_claimed_status(&conn, "tip-inside", "paid").unwrap());
            assert!(
                crate::payment_integrity::load_order_payment_blockers(&conn, "tip-inside")
                    .unwrap()
                    .is_empty(),
                "a fully paid tipped checkout must not hold the Z"
            );
            assert_eq!(conn.query_row("SELECT amount_cents,tip_amount_cents FROM order_payments WHERE idempotency_key='tip-inside-checkout'", [], |r| Ok((r.get::<_, i64>(0)?,r.get::<_, i64>(1)?))).unwrap(), (2200,200));
            assert_eq!(
                load_order_tip_capacity_cents(&conn, "tip-inside").unwrap(),
                0
            );
        }
        // "Record the remaining cash payment" for the tip: nothing is owed.
        assert!(record_payment(&db, &serde_json::json!({"orderId":"tip-inside","method":"cash","amount":2,"idempotencyKey":"tip-inside-again"})).is_err());
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE order_id='tip-inside'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn tip_inside_total_split_closed_unpaid_collects_the_outstanding_balance_once() {
        let db = test_db();
        tip_inside_total_order(&db, "tip-split");
        // Split portions never carry the tip: it is an "Adjustment" line.
        record_payment(&db, &serde_json::json!({"orderId":"tip-split","method":"cash","amount":10,"cashReceived":10,"idempotencyKey":"tip-split-portion"})).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(stored_payment_status(&conn, "tip-split"), "partially_paid");
            let balance = load_order_payment_balance_snapshot(&conn, "tip-split").unwrap();
            assert_eq!(balance.outstanding_amount, 12.0);
            // TWINT: the QR shows the outstanding balance and the screen sends
            // it with the carried checkout tip; that is the amount native keeps.
            let mut twint = serde_json::json!({"orderId":"tip-split","method":"twint","amount":12,"tipAmount":2,"collectOutstandingBalance":true});
            prepare_outstanding_collection_payload(&mut twint, balance).unwrap();
            assert_eq!(twint["amount"], 12.0);
            assert_eq!(twint["tipAmount"], 2.0);
        }
        // Cash: the customer pays the 12.00 shown, never the tip a second time.
        record_payment(&db, &serde_json::json!({"orderId":"tip-split","method":"cash","amount":12,"tipAmount":2,"cashReceived":20,"collectOutstandingBalance":true,"idempotencyKey":"tip-split-outstanding"})).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(conn.query_row("SELECT amount_cents,tip_amount_cents,change_given_cents FROM order_payments WHERE idempotency_key='tip-split-outstanding'", [], |row| Ok((row.get::<_, i64>(0)?,row.get::<_, i64>(1)?,row.get::<_, i64>(2)?))).unwrap(), (1200,200,800));
        assert_eq!(stored_payment_status(&conn, "tip-split"), "paid");
        let balance = load_order_payment_balance_snapshot(&conn, "tip-split").unwrap();
        assert_eq!((balance.net_paid, balance.outstanding_amount), (22.0, 0.0));
        assert!(
            crate::payment_integrity::load_order_payment_blockers(&conn, "tip-split")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn tip_inside_total_counts_receipt_tips_only_up_to_the_order_tip() {
        let db = test_db();
        tip_inside_total_order(&db, "tip-cap");
        let conn = db.conn.lock().unwrap();
        // 21.00 carrying a 5.00 tip: 16.00 principal plus 2.00 of the order's tip.
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,created_at,updated_at) VALUES ('tip-cap-pay','tip-cap','card',21,2100,5,500,'completed','now','now')", []).unwrap();
        let balance = load_order_payment_balance_snapshot(&conn, "tip-cap").unwrap();
        assert_eq!((balance.net_paid, balance.outstanding_amount), (18.0, 4.0));
        // A full return takes the principal first, then the tip: nothing covers.
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,created_at,updated_at) VALUES ('tip-cap-return','tip-cap-pay','tip-cap','refund',21,2100,'tip test refund','now','now')", []).unwrap();
        let returned = load_order_payment_balance_snapshot(&conn, "tip-cap").unwrap();
        assert_eq!(
            (returned.net_paid, returned.outstanding_amount),
            (0.0, 22.0)
        );
        assert_eq!(
            load_order_tip_capacity_cents(&conn, "tip-cap").unwrap(),
            200
        );
    }

    #[test]
    fn tip_inside_total_generation_fences_the_order_tip_once_receipts_carry_tips() {
        let db = test_db();
        tip_inside_total_order(&db, "tip-fence");
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,created_at,updated_at) VALUES ('tip-fence-portion','tip-fence','cash',10,1000,'completed','now','now')", []).unwrap();
        let untipped = load_order_payment_balance_snapshot(&conn, "tip-fence").unwrap();
        conn.execute(
            "UPDATE orders SET tip_amount=3,tip_amount_cents=300 WHERE id='tip-fence'",
            [],
        )
        .unwrap();
        // No receipt carries a tip: held receipts keep their generation.
        assert_eq!(
            untipped.ledger_generation,
            load_order_payment_balance_snapshot(&conn, "tip-fence")
                .unwrap()
                .ledger_generation
        );
        conn.execute("UPDATE order_payments SET tip_amount=1,tip_amount_cents=100 WHERE id='tip-fence-portion'", []).unwrap();
        let tipped = load_order_payment_balance_snapshot(&conn, "tip-fence").unwrap();
        conn.execute(
            "UPDATE orders SET tip_amount=2,tip_amount_cents=200 WHERE id='tip-fence'",
            [],
        )
        .unwrap();
        assert_ne!(
            tipped.ledger_generation,
            load_order_payment_balance_snapshot(&conn, "tip-fence")
                .unwrap()
                .ledger_generation
        );
    }

    #[test]
    fn payment_principal_tip_cannot_exceed_received_gross() {
        assert!(build_payment_record_input(
            &serde_json::json!({"orderId":"tip-order","method":"cash","amount":2,"tipAmount":3})
        )
        .is_err());
    }

    /// Founder 01/11/2026 («Ναι, και offline»): a manual card keeps how it was
    /// admitted and when, on its row, its queued payload, a payload rebuilt from
    /// the row and the metadata of the body sent to the server, as Android's do.
    /// Nothing else the renderer put in its metadata is kept.
    #[test]
    fn manual_card_admission_survives_to_the_sync_payload() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO orders (currency, branch_id, id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,created_at,updated_at) VALUES ('EUR', 'b1', 'manual-card-order','[]',12,1200,'completed','takeaway','pending','pending','now','now')", []).unwrap();
        }
        let recorded = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "manual-card-order", "method": "card", "amount": 12,
                "paymentOrigin": "manual", "idempotencyKey": "manual-card-offline",
                "metadata": {
                    "admission_basis": "cached",
                    "admission_checked_at": "2026-11-01T09:00:00.000Z",
                    "payment_origin": "platform_settlement",
                    "terminal_processed": true,
                },
            }),
        )
        .unwrap();
        let payment_id = recorded["paymentId"].as_str().unwrap().to_string();
        let expected = serde_json::json!({
            "payment_origin": "manual",
            "admission_basis": "cached",
            "admission_checked_at": "2026-11-01T09:00:00.000Z",
        });

        let conn = db.conn.lock().unwrap();
        let (origin, stored): (String, String) = conn
            .query_row(
                "SELECT payment_origin, metadata FROM order_payments WHERE id=?1",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(origin, "manual");
        assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), expected);

        let queued: Value = serde_json::from_str(
            &conn
                .query_row(
                    "SELECT data FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1",
                    params![payment_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(queued["metadata"], expected);
        let rebuilt: Value = serde_json::from_str(
            &build_payment_sync_payload_for_payment(&conn, &payment_id).unwrap(),
        )
        .unwrap();
        assert_eq!(rebuilt["metadata"], expected);

        // The metadata of the body POSTed to /api/pos/payments.
        for data in [&queued, &rebuilt] {
            let body = crate::sync::merge_recorded_payment_sync_metadata(
                data,
                serde_json::json!({
                    "terminal_id": "terminal-1",
                    "local_payment_id": payment_id,
                    "payment_origin": data["paymentOrigin"],
                }),
            );
            assert_eq!(body["payment_origin"], "manual");
            assert_eq!(body["admission_basis"], "cached");
            assert_eq!(body["admission_checked_at"], "2026-11-01T09:00:00.000Z");
            assert!(body.get("terminal_processed").is_none());
        }
    }

    #[test]
    fn a_card_without_a_well_formed_admission_keeps_no_metadata() {
        let input = |method: &str, origin: &str, metadata: Value| {
            build_payment_record_input(&serde_json::json!({
                "orderId": "o", "method": method, "amount": 5, "paymentOrigin": origin,
                "transactionRef": "ref", "metadata": metadata,
            }))
            .unwrap()
        };
        let admission = serde_json::json!({"admission_basis":"live","admission_checked_at":"2026-11-01T09:00:00Z"});
        assert!(
            manual_card_admission_metadata(&input("card", "manual", admission.clone())).is_some()
        );
        assert!(
            manual_card_admission_metadata(&input("card", "terminal", admission.clone())).is_none()
        );
        assert!(manual_card_admission_metadata(&input("cash", "manual", admission)).is_none());
        for metadata in [
            serde_json::json!({}),
            serde_json::json!({"admission_basis":"guess","admission_checked_at":"2026-11-01T09:00:00Z"}),
            serde_json::json!({"admission_basis":"cached","admission_checked_at":"yesterday"}),
            serde_json::json!({"admission_basis":"cached"}),
        ] {
            assert!(manual_card_admission_metadata(&input("card", "manual", metadata)).is_none());
        }
    }

    fn twint_manual_fixture() -> (DbState, Value) {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "CHF", true);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "restaurant", "currency", "CHF").unwrap();
            conn.execute("INSERT INTO orders (currency, branch_id, id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,created_at,updated_at) VALUES ('CHF', 'b1', 'twint-order','[]',12,1200,'completed','takeaway','pending','pending','now','now')", []).unwrap();
        }
        let payload = serde_json::json!({ "orderId":"twint-order", "method":"twint", "amount":12, "currency":"CHF", "idempotencyKey":"twint-manual-original", "paymentOrigin":"manual", "metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"confirm","qr_mode":"static_qr_manual"} });
        (db, payload)
    }

    #[test]
    fn twint_manual_confirmation_keeps_distinct_tender_and_replays_once() {
        let (db, payload) = twint_manual_fixture();
        let first = record_payment(&db, &payload).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "restaurant", "store_currency_available", "false").unwrap();
        }
        let second = record_payment(&db, &payload).unwrap();
        assert_eq!(first["paymentId"], second["paymentId"]);
        let conn = db.conn.lock().unwrap();
        let row: (String, String, String, Option<String>, String) = conn.query_row("SELECT method,currency,payment_origin,transaction_ref,metadata FROM order_payments WHERE order_id='twint-order'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
        assert_eq!(
            (&row.0, &row.1, &row.2),
            (&"twint".into(), &"CHF".into(), &"manual".into())
        );
        assert!(row.3.is_none());
        assert_eq!(
            serde_json::from_str::<Value>(&row.4).unwrap()["confirmation_action"],
            "confirm"
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE order_id='twint-order'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            derive_payment_method(&conn, "twint-order").unwrap(),
            Some("twint".into())
        );
    }

    #[test]
    fn twint_sticker_records_once_without_confirmation_or_provider_reference() {
        let (db, mut payload) = twint_manual_fixture();
        let sticker =
            serde_json::json!({"provider":"twint","confirmation":"none","qr_mode":"shop_sticker"});
        payload["metadata"] = sticker.clone();
        let first = record_payment(&db, &payload).unwrap();
        let retry = record_payment(&db, &payload).unwrap();
        assert_eq!(first["paymentId"], retry["paymentId"]);
        let row: (String, String, Option<String>, String) = db.conn.lock().unwrap().query_row(
            "SELECT method,payment_origin,transaction_ref,metadata FROM order_payments WHERE order_id='twint-order'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(
            (row.0.as_str(), row.1.as_str(), row.2),
            ("twint", "manual", None)
        );
        assert_eq!(serde_json::from_str::<Value>(&row.3).unwrap(), sticker);
        payload["metadata"]["confirmation_action"] = serde_json::json!("skip");
        assert!(!valid_manual_twint_metadata(&payload["metadata"]));
    }

    #[test]
    fn twint_rejects_fabricated_provider_reference_and_missing_cashier_confirmation() {
        for mutate in ["reference", "metadata", "currency"] {
            let (db, mut payload) = twint_manual_fixture();
            if mutate == "reference" {
                payload["transactionRef"] = serde_json::json!("TWINT-FAKE-PROVIDER");
            }
            if mutate == "metadata" {
                payload["metadata"] = Value::Null;
            }
            if mutate == "currency" {
                payload["currency"] = serde_json::json!("EUR");
            }
            let error = record_payment(&db, &payload).unwrap_err();
            assert!(error.contains(if mutate == "currency" {
                "PAYMENT_CURRENCY_MISMATCH"
            } else {
                "TWINT_MANUAL_CONFIRMATION_REQUIRED"
            }));
            assert_eq!(
                db.conn
                    .lock()
                    .unwrap()
                    .query_row("SELECT count(*) FROM order_payments", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn twint_refuses_replacement_key_after_full_coverage_and_conflicting_original() {
        let (db, mut payload) = twint_manual_fixture();
        record_payment(&db, &payload).unwrap();
        payload["amount"] = serde_json::json!(10);
        assert_eq!(
            record_payment(&db, &payload).unwrap_err(),
            "TWINT_IDEMPOTENCY_CONFLICT"
        );
        payload["amount"] = serde_json::json!(12);
        payload["tipAmount"] = serde_json::json!(1);
        assert_eq!(
            record_payment(&db, &payload).unwrap_err(),
            "TWINT_IDEMPOTENCY_CONFLICT"
        );
        payload["tipAmount"] = serde_json::json!(0);
        payload["idempotencyKey"] = serde_json::json!("new-twint-key");
        assert!(record_payment(&db, &payload)
            .unwrap_err()
            .contains("TWINT_AMOUNT_EXCEEDS_OUTSTANDING"));
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*), SUM(amount_cents), SUM(tip_amount_cents) FROM order_payments WHERE order_id='twint-order'",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
            ).unwrap(),
            (1, 1200, 0)
        );
    }

    #[test]
    fn twint_never_collects_platform_held_money_or_changes_tender_to_cash() {
        let (db, payload) = twint_manual_fixture();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE orders SET plugin='efood', ghost_metadata=?1 WHERE id='twint-order'", [r#"{"food_delivery":{"payment_method":"card","prepaid":true,"delivery_provider":"platform_delivery"}}"#]).unwrap();
        }
        assert!(record_payment(&db, &payload)
            .unwrap_err()
            .contains(PLATFORM_HELD_COLLECTION_ERROR));
        {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE orders SET plugin=NULL, ghost_metadata=NULL WHERE id='twint-order'",
                    [],
                )
                .unwrap();
        }
        let paid = record_payment(&db, &payload).unwrap();
        assert!(update_payment_method(&db, "twint-order", "cash")
            .unwrap_err()
            .contains("TWINT_PAYMENT_METHOD_IMMUTABLE"));
        let payment_id = paid["paymentId"].as_str().unwrap();
        assert!(crate::refunds::refund_payment(&db,&serde_json::json!({"paymentId":payment_id,"amount":12,"reason":"refund","refundMethod":"cash"})).unwrap_err().contains("TWINT_ORIGINAL_PROVIDER_REFUND_REQUIRED"));
        assert!(
            crate::refunds::void_payment_with_adjustment(&db, payment_id, "void", None, None)
                .unwrap_err()
                .contains("TWINT_ORIGINAL_PROVIDER_REFUND_REQUIRED")
        );
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM payment_adjustments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT status FROM order_payments WHERE id=?1",
                [payment_id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "completed"
        );
    }
    #[test]
    fn ordinary_payment_rows_keep_the_legacy_json_contract_with_manual_proof() {
        let db = test_db();
        {
            let conn = db.conn.lock().expect("lock legacy seed database");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, order_type,
                     payment_status, sync_status, created_at, updated_at
                 ) VALUES ('order-legacy', '[]', 10.0, 1000, 'completed', 'takeaway',
                           'paid', 'synced', '2026-09-28T10:00:00Z', '2026-09-28T10:00:00Z')",
                [],
            )
            .expect("insert legacy order");
            conn.execute(
                "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     payment_origin, sync_status, sync_state, created_at, updated_at
                 ) VALUES ('pay-cash', 'order-legacy', 'cash', 10.0, 1000, 'EUR', 'completed',
                           'manual', 'synced', 'applied',
                           '2026-09-28T10:01:00Z', '2026-09-28T10:01:00Z')",
                [],
            )
            .expect("insert legacy cash payment");
        }

        let rows = get_order_payments(&db, "order-legacy").expect("legacy payments");
        let mut keys: Vec<&str> = rows[0]
            .as_object()
            .expect("payment row object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut legacy = vec![
            "amount",
            "cashReceived",
            "changeGiven",
            "createdAt",
            "currency",
            "discountAmount",
            "id",
            "isProvenManualOriginal",
            "items",
            "method",
            "orderId",
            "paymentOrigin",
            "refundedAmount",
            "remainingRefundable",
            "remotePaymentId",
            "seatNumber",
            "staffId",
            "staffShiftId",
            "status",
            "syncStatus",
            "tableSessionId",
            "table_session_id",
            "terminalApproved",
            "terminalDeviceId",
            "tipAmount",
            "transactionRef",
            "updatedAt",
            "voidReason",
            "voidedAt",
            "voidedBy",
        ];
        legacy.sort_unstable();
        assert_eq!(keys, legacy, "a non-gift row gains only the manual proof");
        assert_eq!(rows[0]["amount"], serde_json::json!(10.0));
        assert_eq!(rows[0]["isProvenManualOriginal"], true);
        let snapshot =
            get_order_settlement_snapshot(&db, "order-legacy").expect("legacy settlement");
        assert_eq!(snapshot["completedPayments"], rows);
    }

    #[test]
    fn cancelled_restore_payment_projection_proves_manual_originals_without_writes() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,payment_status,created_at,updated_at) VALUES('restored-proof','[]',10,1000,'pending','pending','now','now')", []).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,payment_origin,created_at,updated_at) VALUES('original-proof','restored-proof','cash',10,1000,'EUR','refunded','manual','now','now')", []).unwrap();
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,created_at,updated_at) VALUES('return-proof','original-proof','restored-proof','refund',10,1000,'First cancellation','now','now')", []).unwrap();
        for (method, origin, device, reference, metadata, proven) in [
            ("cash", "manual", "", "CASH-123", None, true),
            (
                "card",
                "manual",
                "",
                "CARD-456",
                Some(r#"{"collected_by":"cashier_drawer"}"#),
                true,
            ),
            ("card", "manual_recovery", "", "CASH-123", None, true),
            ("cash", "", "", "CASH-123", None, false),
            ("card", "terminal", "", "CARD-456", None, false),
            ("cash", "sync_reconstructed", "", "", None, false),
            ("card", "manual", "provider-device", "CARD-456", None, false),
            ("card", "manual", "", "provider-reference", None, false),
            (
                "card",
                "manual",
                "",
                "CARD-456",
                Some(r#"{"provider":"stripe"}"#),
                false,
            ),
            (
                "card",
                "manual",
                "",
                "CARD-456",
                Some(r#"{"paymentOrigin":"terminal"}"#),
                false,
            ),
            (
                "card",
                "manual",
                "",
                "CARD-456",
                Some(r#"{"terminalProcessed":true}"#),
                false,
            ),
            (
                "card",
                "manual",
                "",
                "CARD-456",
                Some(r#"{"terminalDeviceId":"reader"}"#),
                false,
            ),
            ("cash", "manual", "", "CASH-123", Some("not-json"), false),
            ("other", "manual", "", "", None, false),
        ] {
            // Reproduce a legacy empty origin; today's writes still enforce the schema.
            conn.execute_batch("PRAGMA ignore_check_constraints=ON")
                .unwrap();
            conn.execute("UPDATE order_payments SET method=?1,payment_origin=?2,terminal_device_id=?3,transaction_ref=?4,metadata=?5 WHERE id='original-proof'",params![method,origin,device,reference,metadata]).unwrap();
            conn.execute_batch("PRAGMA ignore_check_constraints=OFF")
                .unwrap();
            for status in ["refunded", "completed"] {
                conn.execute(
                    "UPDATE order_payments SET status=?1 WHERE id='original-proof'",
                    [status],
                )
                .unwrap();
                let before = conn.total_changes();
                let rows = load_order_payment_rows(&conn, "restored-proof").unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    rows[0]["isProvenManualOriginal"], proven,
                    "{method}/{origin}/{status}/{metadata:?}"
                );
                assert_eq!(rows[0]["status"], status);
                assert_eq!(rows[0]["amount"], 10.0);
                assert_eq!(rows[0]["refundedAmount"], 10.0);
                assert_eq!(rows[0]["remainingRefundable"], 0.0);
                assert!(rows[0].get("metadata").is_none());
                assert_eq!(
                    conn.total_changes(),
                    before,
                    "projection must not mutate history"
                );
            }
        }
        conn.execute("UPDATE order_payments SET method='cash',payment_origin='manual',terminal_device_id=NULL,transaction_ref='CASH-123',metadata=NULL WHERE id='original-proof'",[]).unwrap();
        conn.execute("INSERT INTO ecr_devices(id,name,device_type,brand,protocol,connection_type,connection_details) VALUES('restore-reader','Reader','payment_terminal','generic','generic','network','{}')",[]).unwrap();
        db::ecr_insert_transaction(&conn, &serde_json::json!({
            "id":"original-provider-attempt","deviceId":"restore-reader","orderId":"restored-proof",
            "transactionType":"sale","amount":1000,"currency":"EUR","status":"failed","startedAt":"now"
        })).unwrap();
        let before = conn.total_changes();
        let rows = load_order_payment_rows(&conn, "restored-proof").unwrap();
        assert_eq!(
            rows[0]["isProvenManualOriginal"], false,
            "failed provider sale is not proof of no charge"
        );
        assert_eq!(conn.total_changes(), before);
    }

    fn seed_driver_delivery_with_completed_payments(
        db: &DbState,
        order_id: &str,
        payments: &[(&str, i64)],
        shift_status: &str,
        settled: i64,
        is_transferred: i64,
    ) -> Vec<String> {
        let total_cents: i64 = payments.iter().map(|(_, cents)| cents).sum();
        let total_amount = Cents::new(total_cents).to_f64_dp2();
        let shift_id = format!("shift-{order_id}");
        let now = "2026-08-12T00:00:00Z";
        let conn = db.conn.lock().expect("lock delivery seed database");

        conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, branch_id, terminal_id, role_type, check_in_time,
                 status, sync_status, created_at, updated_at
             ) VALUES (?1, 'driver-1', 'branch-1', 'terminal-1', 'driver', ?2, ?3, 'pending', ?2, ?2)",
            params![shift_id, now, shift_status],
        )
        .expect("insert driver shift");
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, order_type,
                 driver_id, staff_shift_id, branch_id, terminal_id, payment_status,
                 sync_status, supabase_id, delivery_fee, delivery_fee_cents,
                 tip_amount, tip_amount_cents, created_at, updated_at
             ) VALUES (
                 ?1, '[]', ?2, ?3, 'completed', 'delivery',
                 'driver-1', ?4, 'branch-1', 'terminal-1', 'paid',
                 'synced', ?5, 2.0, 200, 0.0, 0, ?6, ?6
             )",
            params![
                order_id,
                total_amount,
                total_cents,
                shift_id,
                format!("remote-{order_id}"),
                now,
            ],
        )
        .expect("insert completed delivery order");

        let payment_ids: Vec<String> = payments
            .iter()
            .enumerate()
            .map(|(index, (method, cents))| {
                let payment_id = format!("payment-{order_id}-{index}");
                conn.execute(
                    "INSERT INTO order_payments (
                         id, order_id, method, amount, amount_cents, currency, status,
                         payment_origin, sync_status, sync_state, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'EUR', 'completed',
                               'manual', 'synced', 'applied', ?6, ?6)",
                    params![
                        payment_id,
                        order_id,
                        method,
                        Cents::new(*cents).to_f64_dp2(),
                        cents,
                        now,
                    ],
                )
                .expect("insert completed delivery payment");
                payment_id
            })
            .collect();

        let cash_cents: i64 = payments
            .iter()
            .filter(|(method, _)| *method == "cash")
            .map(|(_, cents)| cents)
            .sum();
        let card_cents: i64 = payments
            .iter()
            .filter(|(method, _)| *method == "card")
            .map(|(_, cents)| cents)
            .sum();
        let method = if cash_cents > 0 && card_cents > 0 {
            "mixed"
        } else if card_cents > 0 {
            "card"
        } else {
            "cash"
        };
        conn.execute(
            "INSERT INTO driver_earnings (
                 id, driver_id, staff_shift_id, order_id, branch_id,
                 delivery_fee, delivery_fee_cents, tip_amount, tip_amount_cents,
                 total_earning, total_earning_cents, payment_method,
                 cash_collected, cash_collected_cents, card_amount, card_amount_cents,
                 cash_to_return, cash_to_return_cents, settled, is_transferred,
                 created_at, updated_at
             ) VALUES (
                 ?1, 'driver-1', ?2, ?3, 'branch-1',
                 2.0, 200, 0.0, 0, 2.0, 200, ?4,
                 ?5, ?6, ?7, ?8, ?5, ?6, ?9, ?10,
                 '2026-08-11T00:00:00Z', ?11
             )",
            params![
                format!("earning-{order_id}"),
                shift_id,
                order_id,
                method,
                Cents::new(cash_cents).to_f64_dp2(),
                cash_cents,
                Cents::new(card_cents).to_f64_dp2(),
                card_cents,
                settled,
                is_transferred,
                now,
            ],
        )
        .expect("insert courier settlement projection");

        payment_ids
    }

    fn driver_earning_payment_snapshot(
        db: &DbState,
        order_id: &str,
    ) -> (String, f64, i64, f64, i64, f64, i64, String, String) {
        let conn = db.conn.lock().expect("lock snapshot database");
        conn.query_row(
            "SELECT payment_method,
                    cash_collected, cash_collected_cents,
                    card_amount, card_amount_cents,
                    cash_to_return, cash_to_return_cents,
                    created_at, updated_at
             FROM driver_earnings WHERE order_id = ?1",
            params![order_id],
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
        .expect("read courier settlement snapshot")
    }

    #[derive(Debug, PartialEq)]
    struct DeliveryEarningEditState {
        id: String,
        driver_id: String,
        staff_shift_id: Option<String>,
        branch_id: String,
        settled: i64,
        is_transferred: i64,
        payment_method: String,
        cash_collected: f64,
        cash_collected_cents: i64,
        card_amount: f64,
        card_amount_cents: i64,
        cash_to_return: f64,
        cash_to_return_cents: i64,
        updated_at: String,
    }

    #[derive(Debug, PartialEq)]
    struct DeliveryPaymentEditState {
        payment: (
            String,
            f64,
            Option<i64>,
            Option<f64>,
            Option<i64>,
            Option<f64>,
            Option<i64>,
            String,
            String,
            String,
        ),
        order: (String, String, String, Option<String>, Option<String>),
        earning: DeliveryEarningEditState,
        outboxes: Vec<(
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
            Option<String>,
            Option<String>,
        )>,
    }

    fn delivery_payment_edit_state(
        db: &DbState,
        order_id: &str,
        payment_id: &str,
    ) -> DeliveryPaymentEditState {
        let conn = db.conn.lock().expect("lock payment edit snapshot database");
        let payment = conn
            .query_row(
                "SELECT method, amount, amount_cents,
                        cash_received, cash_received_cents,
                        change_given, change_given_cents,
                        sync_status, sync_state, updated_at
                 FROM order_payments WHERE id = ?1",
                params![payment_id],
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
            .expect("read payment edit snapshot");
        let order = conn
            .query_row(
                "SELECT status, payment_status, sync_status, driver_id, staff_shift_id
                 FROM orders WHERE id = ?1",
                params![order_id],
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
            .expect("read order edit snapshot");
        let earning = conn
            .query_row(
                "SELECT id, driver_id, staff_shift_id, branch_id,
                        settled, is_transferred, payment_method,
                        cash_collected, cash_collected_cents,
                        card_amount, card_amount_cents,
                        cash_to_return, cash_to_return_cents, updated_at
                 FROM driver_earnings WHERE order_id = ?1",
                params![order_id],
                |row| {
                    Ok(DeliveryEarningEditState {
                        id: row.get(0)?,
                        driver_id: row.get(1)?,
                        staff_shift_id: row.get(2)?,
                        branch_id: row.get(3)?,
                        settled: row.get(4)?,
                        is_transferred: row.get(5)?,
                        payment_method: row.get(6)?,
                        cash_collected: row.get(7)?,
                        cash_collected_cents: row.get(8)?,
                        card_amount: row.get(9)?,
                        card_amount_cents: row.get(10)?,
                        cash_to_return: row.get(11)?,
                        cash_to_return_cents: row.get(12)?,
                        updated_at: row.get(13)?,
                    })
                },
            )
            .expect("read courier earning edit snapshot");
        let mut stmt = conn
            .prepare(
                "SELECT id, table_name, record_id, operation, status, data,
                        attempts, next_retry_at, error_message
                 FROM parity_sync_queue
                 WHERE table_name IN ('orders', 'payments', 'driver_earnings')
                 ORDER BY id",
            )
            .expect("prepare outbox edit snapshot");
        let outboxes = stmt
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
                ))
            })
            .expect("query outbox edit snapshot")
            .collect::<Result<Vec<_>, _>>()
            .expect("read outbox edit snapshot");

        DeliveryPaymentEditState {
            payment,
            order,
            earning,
            outboxes,
        }
    }

    #[test]
    fn cancellation_pr_guard_tender_correction_rejects_provider_metadata() {
        for metadata in [
            serde_json::json!({"provider":"stripe"}),
            serde_json::json!({"terminalProcessed":true}),
            serde_json::json!({"terminalDeviceId":"provider-device"}),
            serde_json::json!({"paymentOrigin":"terminal"}),
        ] {
            let db = test_db();
            let payment = seed_driver_delivery_with_completed_payments(
                &db,
                "metadata-provider",
                &[("card", 600)],
                "active",
                0,
                0,
            )[0]
            .clone();
            db.conn.lock().unwrap().execute("UPDATE order_payments SET payment_origin='manual',transaction_ref='CARD-1791226924826',metadata=?1 WHERE id=?2",params![metadata.to_string(),payment]).unwrap();
            assert_eq!(
                update_payment_method_for_payment(&db, "metadata-provider", Some(&payment), "cash")
                    .unwrap_err(),
                "PAYMENT_METHOD_EDIT_PROVIDER_PAYMENT_IMMUTABLE",
                "{metadata}"
            );
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT method FROM order_payments WHERE id=?1",
                    [&payment],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                "card"
            );
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM recovery_action_log WHERE action_id='manual_payment_method_correction'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        }
    }

    #[test]
    fn payment_method_edit_audit_names_the_cashier_for_a_shared_pin_session() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let payment = seed_driver_delivery_with_completed_payments(
            &db,
            "method-edit-actor",
            &[("cash", 600)],
            "active",
            0,
            0,
        )[0]
        .clone();
        let cashier_id = "11111111-1111-4111-8111-111111111111";
        {
            let conn = db.conn.lock().unwrap();
            crate::db::set_setting(&conn, "terminal", "terminal_id", "audit-till").unwrap();
            crate::db::set_setting(&conn, "terminal", "branch_id", "audit-branch").unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id,
                   role_type, check_in_time, status, created_at, updated_at)
                 VALUES ('cashier-shift', ?1, 'Alexandra', 'audit-branch', 'audit-till',
                   'cashier', datetime('now'), 'active', datetime('now'), datetime('now'))",
                [cashier_id],
            )
            .unwrap();
        }
        update_payment_method_for_payment_with_actor(
            &db,
            "method-edit-actor",
            Some(&payment),
            "card",
            Some("staff-user"),
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        let actor = conn
            .query_row(
                "SELECT actor_staff_id, actor_staff_name FROM recovery_action_log
             WHERE action_id = 'manual_payment_method_correction'",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            actor,
            (Some(cashier_id.to_string()), Some("Alexandra".to_string()))
        );
    }

    #[test]
    fn payment_method_edit_provenance_pending_and_audit_regression() {
        for (origin, reference, device, allowed) in [
            ("manual", "CASH-123", "", true),
            ("terminal", "proof", "", false),
            ("manual", "CASH-123", "device", false),
            ("manual", "provider-proof", "", false),
            ("", "", "", false),
        ] {
            let db = test_db();
            let payment = seed_driver_delivery_with_completed_payments(
                &db,
                "method-proof",
                &[("card", 600)],
                "active",
                0,
                0,
            )[0]
            .clone();
            {
                let conn = db.conn.lock().unwrap();
                // Legacy files may contain the historical blank origin. Seed that
                // old shape only; enforce today's schema for the operation.
                conn.execute_batch("PRAGMA ignore_check_constraints=ON")
                    .unwrap();
                conn.execute("UPDATE order_payments SET payment_origin=?1,transaction_ref=?2,terminal_device_id=?3 WHERE id=?4",params![origin,reference,device,payment]).unwrap();
                conn.execute_batch("PRAGMA ignore_check_constraints=OFF")
                    .unwrap();
            }
            let result =
                update_payment_method_for_payment(&db, "method-proof", Some(&payment), "cash");
            assert_eq!(
                result.is_ok(),
                allowed,
                "{origin}/{reference}/{device}: {result:?}"
            );
            let conn = db.conn.lock().unwrap();
            let (amount,count):(i64,i64)=conn.query_row("SELECT amount_cents,(SELECT COUNT(*) FROM recovery_action_log WHERE action_id='manual_payment_method_correction') FROM order_payments WHERE id=?1",[&payment],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(amount, 600);
            assert_eq!(count, if allowed { 1 } else { 0 });
        }
        let db = test_db();
        let payment = seed_driver_delivery_with_completed_payments(
            &db,
            "pending-method",
            &[("cash", 600)],
            "active",
            0,
            0,
        )[0]
        .clone();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO parity_sync_queue(id,organization_id,table_name,record_id,operation,data,status,created_at) VALUES('pending-header','test-org','orders','pending-method','UPDATE','{\"settlement_context\":{\"kind\":\"pos_edit_settlement\"}}','pending','now')",[]).unwrap();
        }
        assert_eq!(
            update_payment_method_for_payment(&db, "pending-method", Some(&payment), "card")
                .unwrap_err(),
            "ORDER_EDIT_SETTLEMENT_PENDING"
        );
    }

    #[test]
    fn payment_method_edit_rebuilds_active_delivery_courier_cash_snapshot_and_checkout() {
        let db = test_db();
        let payment_id = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-cash-to-card",
            &[("cash", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();

        update_payment_method_for_payment(
            &db,
            "delivery-cash-to-card",
            Some(payment_id.as_str()),
            "card",
        )
        .expect("change completed delivery payment from cash to card");

        let earning = driver_earning_payment_snapshot(&db, "delivery-cash-to-card");
        assert_eq!(earning.0, "card");
        assert_eq!(
            (earning.1, earning.2, earning.3, earning.4, earning.5, earning.6),
            (0.0, 0, 24.0, 2400, 0.0, 0),
            "all real/cents driver settlement fields must match the complete payment snapshot"
        );
        assert_eq!(earning.7, "2026-08-11T00:00:00Z");
        assert_ne!(
            earning.8, earning.7,
            "payment refresh must update the earning timestamp"
        );

        let checkout = crate::shifts::get_shift_summary(&db, "shift-delivery-cash-to-card")
            .expect("build courier checkout from materialized earnings");
        assert_eq!(checkout["amountToReturn"], 0.0);

        let conn = db.conn.lock().expect("lock outbox database");
        let (queue_count, queue_status, operation, payload): (i64, String, String, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(status), MAX(operation), MAX(data)
                 FROM parity_sync_queue
                 WHERE table_name = 'driver_earnings'
                   AND record_id = 'earning-delivery-cash-to-card'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("load refreshed courier earning outbox row");
        assert_eq!(queue_count, 1);
        assert_eq!(queue_status, "pending");
        assert_eq!(operation, "INSERT");
        let payload: Value = serde_json::from_str(&payload).expect("parse earning outbox payload");
        assert_eq!(payload["payment_method"], "card");
        assert_eq!(payload["cash_collected_cents"], 0);
        assert_eq!(payload["card_amount_cents"], 2400);
        assert_eq!(payload["cash_to_return_cents"], 0);
        assert_eq!(payload["createdAt"], "2026-08-11T00:00:00Z");
        assert_eq!(payload["updatedAt"], earning.8);
    }

    #[test]
    fn payment_method_edit_rebuilds_full_split_snapshot_and_same_method_repair_is_idempotent() {
        let db = test_db();
        let payment_ids = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-split-repair",
            &[("card", 400), ("cash", 600)],
            "active",
            0,
            0,
        );
        {
            let conn = db.conn.lock().expect("lock stale projection database");
            conn.execute(
                "UPDATE driver_earnings
                 SET payment_method = 'cash', cash_collected = 99.0,
                     cash_collected_cents = 9900, card_amount = 0.0,
                     card_amount_cents = 0, cash_to_return = 99.0,
                     cash_to_return_cents = 9900
                 WHERE order_id = 'delivery-split-repair'",
                [],
            )
            .expect("make courier projection stale");
        }

        update_payment_method_for_payment(
            &db,
            "delivery-split-repair",
            Some(payment_ids[0].as_str()),
            "card",
        )
        .expect("same-method edit repairs stale courier projection");
        let repaired = driver_earning_payment_snapshot(&db, "delivery-split-repair");
        assert_eq!(repaired.0, "mixed");
        assert_eq!(
            (repaired.1, repaired.2, repaired.3, repaired.4, repaired.5, repaired.6),
            (6.0, 600, 4.0, 400, 6.0, 600)
        );

        update_payment_method_for_payment(
            &db,
            "delivery-split-repair",
            Some(payment_ids[0].as_str()),
            "card",
        )
        .expect("repeating same-method repair remains idempotent");
        let repeated = driver_earning_payment_snapshot(&db, "delivery-split-repair");
        assert_eq!(
            (repeated.1, repeated.2, repeated.3, repeated.4, repeated.5, repeated.6),
            (6.0, 600, 4.0, 400, 6.0, 600)
        );

        let conn = db.conn.lock().expect("lock split outbox database");
        let outbox_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'driver_earnings'
                   AND record_id = 'earning-delivery-split-repair'",
                [],
                |row| row.get(0),
            )
            .expect("count idempotent courier earning outbox rows");
        assert_eq!(
            outbox_count, 1,
            "same-method replay must replace, not duplicate, the courier earning outbox row"
        );
    }

    #[test]
    fn payment_method_edit_rebuilds_active_delivery_card_to_cash_snapshot_exactly_once() {
        let db = test_db();
        let payment_id = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-card-to-cash",
            &[("card", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();

        update_payment_method_for_payment(
            &db,
            "delivery-card-to-cash",
            Some(payment_id.as_str()),
            "cash",
        )
        .expect("change completed delivery payment from card to cash");
        let earning = driver_earning_payment_snapshot(&db, "delivery-card-to-cash");
        assert_eq!(earning.0, "cash");
        assert_eq!(
            (earning.1, earning.2, earning.3, earning.4, earning.5, earning.6),
            (24.0, 2400, 0.0, 0, 24.0, 2400)
        );
        let checkout = crate::shifts::get_shift_summary(&db, "shift-delivery-card-to-cash")
            .expect("build courier checkout after card to cash edit");
        assert_eq!(checkout["amountToReturn"], 24.0);
        let conn = db.conn.lock().expect("lock card to cash outbox database");
        let outbox_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'driver_earnings'
                   AND record_id = 'earning-delivery-card-to-cash'",
                [],
                |row| row.get(0),
            )
            .expect("count card to cash courier outboxes");
        assert_eq!(outbox_count, 1);
    }

    #[test]
    fn targeted_split_payment_edit_rebuilds_complete_delivery_snapshot_as_mixed() {
        let db = test_db();
        let payment_ids = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-targeted-split",
            &[("cash", 400), ("cash", 600)],
            "active",
            0,
            0,
        );

        update_payment_method_for_payment(
            &db,
            "delivery-targeted-split",
            Some(payment_ids[0].as_str()),
            "card",
        )
        .expect("retarget one split payment to card");
        let earning = driver_earning_payment_snapshot(&db, "delivery-targeted-split");
        assert_eq!(earning.0, "mixed");
        assert_eq!(
            (earning.1, earning.2, earning.3, earning.4, earning.5, earning.6),
            (6.0, 600, 4.0, 400, 6.0, 600)
        );
    }

    #[test]
    fn same_method_edit_repairs_stale_delivery_projection_and_retries_existing_payment_sync() {
        let db = test_db();
        let payment_id = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-same-method-retry",
            &[("card", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();
        {
            let conn = db.conn.lock().expect("lock same-method retry database");
            conn.execute(
                "UPDATE driver_earnings
                 SET payment_method = 'cash', cash_collected = 24.0,
                     cash_collected_cents = 2400, card_amount = 0.0,
                     card_amount_cents = 0, cash_to_return = 24.0,
                     cash_to_return_cents = 2400
                 WHERE order_id = 'delivery-same-method-retry'",
                [],
            )
            .expect("make card earning projection stale");
            crate::sync_queue::enqueue_payload_item(
                &conn,
                "payments",
                payment_id.as_str(),
                "INSERT",
                &serde_json::json!({ "id": payment_id, "orderId": "delivery-same-method-retry" }),
                Some(1),
                Some("payment"),
                Some("manual"),
                Some(1),
            )
            .expect("seed failed payment outbox");
            conn.execute(
                "UPDATE parity_sync_queue
                 SET status = 'failed', attempts = 2, error_message = 'temporary failure'
                 WHERE table_name = 'payments' AND record_id = ?1",
                params![payment_id],
            )
            .expect("mark payment outbox failed");
        }

        let result = update_payment_method_for_payment(
            &db,
            "delivery-same-method-retry",
            Some(payment_id.as_str()),
            "card",
        )
        .expect("same method retries payment sync and repairs courier projection");
        assert_eq!(result["data"]["retriedSync"], true);
        let earning = driver_earning_payment_snapshot(&db, "delivery-same-method-retry");
        assert_eq!(earning.0, "card");
        assert_eq!(
            (earning.1, earning.2, earning.3, earning.4, earning.5, earning.6),
            (0.0, 0, 24.0, 2400, 0.0, 0)
        );
        let conn = db
            .conn
            .lock()
            .expect("lock payment retry assertions database");
        let payment_queue_status: String = conn
            .query_row(
                "SELECT status FROM parity_sync_queue
                 WHERE table_name = 'payments' AND record_id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .expect("read retried payment outbox status");
        assert_eq!(payment_queue_status, "pending");
    }

    #[test]
    fn same_method_edit_rejects_closed_settled_and_transferred_courier_settlements() {
        for (suffix, shift_status, settled, is_transferred) in [
            ("closed", "closed", 0, 0),
            ("settled", "active", 1, 0),
            ("transferred", "active", 0, 1),
        ] {
            let db = test_db();
            let order_id = format!("delivery-same-method-{suffix}");
            let payment_id = seed_driver_delivery_with_completed_payments(
                &db,
                order_id.as_str(),
                &[("cash", 2400)],
                shift_status,
                settled,
                is_transferred,
            )[0]
            .clone();
            let before = delivery_payment_edit_state(&db, &order_id, &payment_id);

            let error = update_payment_method_for_payment(
                &db,
                order_id.as_str(),
                Some(payment_id.as_str()),
                "cash",
            )
            .expect_err("same method must not bypass finalized courier settlement boundary");
            assert_eq!(error, "DRIVER_SETTLEMENT_NOT_EDITABLE");
            assert_eq!(
                delivery_payment_edit_state(&db, &order_id, &payment_id),
                before,
                "same-method rejection must leave every local financial and outbox field unchanged"
            );
        }
    }

    #[test]
    fn payment_method_edit_rejects_adjusted_delivery_without_resurrecting_refunded_cash() {
        let db = test_db();
        let payment_id = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-adjusted-payment",
            &[("cash", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();
        {
            let conn = db.conn.lock().expect("lock adjusted delivery database");
            conn.execute(
                "INSERT INTO payment_adjustments (
                     id, payment_id, order_id, adjustment_type, amount, amount_cents,
                     reason, refund_method, cash_handler, adjustment_context,
                     sync_state, created_at, updated_at
                 ) VALUES (
                     'adjustment-delivery-refund', ?1, 'delivery-adjusted-payment',
                     'refund', 5.0, 500, 'partial cash refund', 'cash', 'driver_shift',
                     'manual', 'pending', '2026-08-12T00:00:00Z', '2026-08-12T00:00:00Z'
                 )",
                params![payment_id],
            )
            .expect("seed driver-handled partial refund");
            conn.execute(
                "UPDATE driver_earnings
                 SET cash_collected = 19.0, cash_collected_cents = 1900,
                     cash_to_return = 19.0, cash_to_return_cents = 1900
                 WHERE order_id = 'delivery-adjusted-payment'",
                [],
            )
            .expect("mirror settled partial refund onto courier projection");
        }

        let error = update_payment_method_for_payment(
            &db,
            "delivery-adjusted-payment",
            Some(payment_id.as_str()),
            "card",
        )
        .expect_err(
            "adjusted delivery payment edit must fail closed until tender accounting is explicit",
        );
        assert_eq!(error, "PAYMENT_METHOD_EDIT_ADJUSTED_ORDER_NOT_EDITABLE");
        let earning = driver_earning_payment_snapshot(&db, "delivery-adjusted-payment");
        assert_eq!(
            (earning.0, earning.2, earning.4, earning.6),
            ("cash".to_string(), 1900, 0, 1900)
        );
    }

    #[test]
    fn payment_method_edit_rejects_refunded_and_voided_status_only_siblings() {
        for sibling_status in ["refunded", "voided"] {
            let db = test_db();
            let order_id = format!("delivery-status-only-{sibling_status}");
            let payment_id = seed_driver_delivery_with_completed_payments(
                &db,
                order_id.as_str(),
                &[("cash", 2400)],
                "active",
                0,
                0,
            )[0]
            .clone();
            {
                let conn = db
                    .conn
                    .lock()
                    .expect("lock status-only adjustment database");
                conn.execute(
                    "INSERT INTO order_payments (
                         id, order_id, method, amount, amount_cents, currency, status,
                         payment_origin, sync_status, sync_state, created_at, updated_at
                     ) VALUES (?1, ?2, 'cash', 1.0, 100, 'EUR', ?3, 'manual', 'synced',
                               'applied', '2026-08-12T00:00:00Z', '2026-08-12T00:00:00Z')",
                    params![
                        format!("payment-status-only-{sibling_status}"),
                        order_id,
                        sibling_status,
                    ],
                )
                .expect("insert status-only finalized sibling");
            }
            let before = delivery_payment_edit_state(&db, &order_id, &payment_id);

            let error = update_payment_method_for_payment(
                &db,
                order_id.as_str(),
                Some(payment_id.as_str()),
                "cash",
            )
            .expect_err("same-method edit must reject finalized sibling before returning");
            assert_eq!(error, "PAYMENT_METHOD_EDIT_ADJUSTED_ORDER_NOT_EDITABLE");
            assert_eq!(
                delivery_payment_edit_state(&db, &order_id, &payment_id),
                before,
                "status-only rejection must preserve order, payment, earning, and outboxes"
            );
        }
    }

    #[test]
    fn payment_method_snapshot_fallback_rejects_delivery_earning_without_local_payment() {
        let db = test_db();
        seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-fallback-earning",
            &[("cash", 2400)],
            "active",
            0,
            0,
        );
        {
            let conn = db.conn.lock().expect("lock fallback earning database");
            conn.execute(
                "DELETE FROM order_payments WHERE order_id = 'delivery-fallback-earning'",
                [],
            )
            .expect("remove local completed payment to emulate remote-only snapshot");
        }

        let error =
            update_payment_method_for_payment(&db, "delivery-fallback-earning", None, "card")
                .expect_err(
                    "fallback must not diverge a driver earning from a missing local payment",
                );
        assert_eq!(error, "DRIVER_REQUIRES_LOCAL_PAYMENT");
        let conn = db.conn.lock().expect("lock fallback assertions database");
        let (sync_status, outbox_count): (String, i64) = conn
            .query_row(
                "SELECT o.sync_status,
                        (SELECT COUNT(*) FROM parity_sync_queue
                         WHERE table_name IN ('orders', 'payments', 'driver_earnings'))
                 FROM orders o WHERE o.id = 'delivery-fallback-earning'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read unchanged fallback state");
        assert_eq!(sync_status, "synced");
        assert_eq!(outbox_count, 0);
    }

    #[test]
    fn payment_method_edit_propagates_courier_lookup_error_and_rolls_back_payment() {
        let db = test_db();
        let payment_id = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-lookup-error",
            &[("cash", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();
        {
            let conn = db.conn.lock().expect("lock lookup-error database");
            conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE staff_shifts;")
                .expect("remove courier shift table to inject lookup error");
        }

        let error = update_payment_method_for_payment(
            &db,
            "delivery-lookup-error",
            Some(payment_id.as_str()),
            "card",
        )
        .expect_err("lookup failure must not be treated as a missing courier earning");
        assert!(error.contains("load courier settlement context"));
        let conn = db
            .conn
            .lock()
            .expect("lock lookup-error assertions database");
        let (method, outbox_count): (String, i64) = conn
            .query_row(
                "SELECT op.method,
                        (SELECT COUNT(*) FROM parity_sync_queue
                         WHERE table_name IN ('payments', 'driver_earnings'))
                 FROM order_payments op WHERE op.id = ?1",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read rolled-back lookup-error payment");
        assert_eq!(method, "cash");
        assert_eq!(outbox_count, 0);
    }

    #[test]
    fn payment_method_edit_rejects_mismatched_courier_settlement_identity() {
        for (suffix, sql) in [
            (
                "shift-role",
                "UPDATE staff_shifts SET role_type = 'cashier' WHERE id = 'shift-delivery-mismatch-shift-role'",
            ),
            (
                "shift-staff",
                "UPDATE staff_shifts SET staff_id = 'another-driver' WHERE id = 'shift-delivery-mismatch-shift-staff'",
            ),
            (
                "earning-branch",
                "UPDATE driver_earnings SET branch_id = 'another-branch' WHERE order_id = 'delivery-mismatch-earning-branch'",
            ),
            (
                "order-branch",
                "UPDATE orders SET branch_id = 'another-branch' WHERE id = 'delivery-mismatch-order-branch'",
            ),
            (
                "order-driver",
                "UPDATE orders SET driver_id = 'another-driver' WHERE id = 'delivery-mismatch-order-driver'",
            ),
            (
                "order-shift",
                "UPDATE orders SET staff_shift_id = 'another-shift' WHERE id = 'delivery-mismatch-order-shift'",
            ),
            (
                "order-unassigned",
                "UPDATE orders SET driver_id = NULL, staff_shift_id = NULL WHERE id = 'delivery-mismatch-order-unassigned'",
            ),
        ] {
            let db = test_db();
            let order_id = format!("delivery-mismatch-{suffix}");
            let payment_id = seed_driver_delivery_with_completed_payments(
                &db,
                order_id.as_str(),
                &[("cash", 2400)],
                "active",
                0,
                0,
            )[0]
            .clone();
            {
                let conn = db.conn.lock().expect("lock mismatch seed database");
                conn.execute(sql, [])
                    .expect("inject courier settlement identity mismatch");
            }
            let before = delivery_payment_edit_state(&db, &order_id, &payment_id);

            let error = update_payment_method_for_payment(
                &db,
                order_id.as_str(),
                Some(payment_id.as_str()),
                "card",
            )
            .expect_err("courier settlement identity mismatch must reject payment edit");
            assert_eq!(error, "DRIVER_SETTLEMENT_NOT_EDITABLE");
            assert_eq!(
                delivery_payment_edit_state(&db, &order_id, &payment_id),
                before,
                "identity mismatch must roll back order, tender, earning, and every outbox"
            );
        }
    }

    #[test]
    fn payment_method_edit_reclassifies_cash_tender_metadata_without_losing_transaction_reference()
    {
        let db = test_db();
        let cash_payment_id = seed_driver_delivery_with_completed_payments(
            &db,
            "delivery-tender-cash-to-card",
            &[("cash", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();
        let card_db = test_db();
        let card_payment_id = seed_driver_delivery_with_completed_payments(
            &card_db,
            "delivery-tender-card-to-cash",
            &[("card", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();
        {
            let conn = db.conn.lock().expect("lock tender metadata database");
            conn.execute(
                "UPDATE order_payments
                 SET cash_received = 30.0, cash_received_cents = 3000,
                     change_given = 6.0, change_given_cents = 600,
                     transaction_ref = 'CASH-123'
                 WHERE id = ?1",
                params![cash_payment_id],
            )
            .expect("seed cash tender metadata");
        }
        {
            let conn = card_db
                .conn
                .lock()
                .expect("lock card tender metadata database");
            conn.execute(
                "UPDATE order_payments
                 SET amount = 99.99, amount_cents = 2400,
                     transaction_ref = 'CASH-456'
                 WHERE id = ?1",
                params![card_payment_id],
            )
            .expect("seed divergent legacy REAL amount and card transaction reference");
        }

        update_payment_method_for_payment(
            &db,
            "delivery-tender-cash-to-card",
            Some(cash_payment_id.as_str()),
            "card",
        )
        .expect("reclassify cash payment as card");
        update_payment_method_for_payment(
            &card_db,
            "delivery-tender-card-to-cash",
            Some(card_payment_id.as_str()),
            "cash",
        )
        .expect("reclassify card payment as exact cash tender");

        let conn = db
            .conn
            .lock()
            .expect("lock card reclassification result database");
        let cash_to_card: (Option<i64>, Option<i64>, String) = conn
            .query_row(
                "SELECT cash_received_cents, change_given_cents, transaction_ref
                 FROM order_payments WHERE id = ?1",
                params![cash_payment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read card reclassification metadata");
        drop(conn);
        let conn = card_db
            .conn
            .lock()
            .expect("lock cash reclassification result database");
        let card_to_cash: (Option<f64>, Option<i64>, Option<f64>, Option<i64>, String) = conn
            .query_row(
                "SELECT cash_received, cash_received_cents,
                        change_given, change_given_cents, transaction_ref
                 FROM order_payments WHERE id = ?1",
                params![card_payment_id],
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
            .expect("read cash reclassification metadata");
        assert_eq!(cash_to_card, (None, None, "CASH-123".to_string()));
        assert_eq!(
            card_to_cash,
            (
                Some(24.0),
                Some(2400),
                Some(0.0),
                Some(0),
                "CASH-456".to_string()
            ),
            "authoritative cents must drive both REAL and cents cash tender fields"
        );
    }

    #[test]
    fn payment_method_edit_waits_for_processing_driver_earning_sync_then_retries_safely() {
        for (suffix, next_method) in [("different", "card"), ("same", "cash")] {
            let db = test_db();
            let order_id = format!("delivery-processing-{suffix}");
            let payment_id = seed_driver_delivery_with_completed_payments(
                &db,
                order_id.as_str(),
                &[("cash", 2400)],
                "active",
                0,
                0,
            )[0]
            .clone();
            let earning_id = format!("earning-{order_id}");
            {
                let conn = db
                    .conn
                    .lock()
                    .expect("lock processing outbox seed database");
                let payload =
                    crate::order_ownership::build_driver_earning_sync_payload(&conn, &earning_id)
                        .expect("build processing courier earning payload");
                crate::sync_queue::enqueue_payload_item(
                    &conn,
                    "driver_earnings",
                    &earning_id,
                    "INSERT",
                    &payload,
                    Some(1),
                    Some("financial"),
                    Some("manual"),
                    Some(1),
                )
                .expect("seed courier earning outbox");
                conn.execute(
                    "UPDATE parity_sync_queue
                     SET status = 'processing'
                     WHERE table_name = 'driver_earnings' AND record_id = ?1",
                    params![earning_id],
                )
                .expect("mark courier earning outbox processing");
            }
            let before = delivery_payment_edit_state(&db, &order_id, &payment_id);

            let error = update_payment_method_for_payment(
                &db,
                order_id.as_str(),
                Some(payment_id.as_str()),
                next_method,
            )
            .expect_err("payment edit must wait while the courier earning payload is in flight");
            assert_eq!(error, "DRIVER_EARNING_SYNC_IN_PROGRESS");
            assert_eq!(
                delivery_payment_edit_state(&db, &order_id, &payment_id),
                before,
                "processing barrier must preserve payment, tender, order, earning, and exact outbox"
            );

            {
                let conn = db.conn.lock().expect("lock completed outbox database");
                conn.execute(
                    "DELETE FROM parity_sync_queue
                     WHERE table_name = 'driver_earnings'
                       AND record_id = ?1
                       AND status = 'processing'",
                    params![earning_id],
                )
                .expect("simulate completed courier earning sync removal");
            }
            update_payment_method_for_payment(
                &db,
                order_id.as_str(),
                Some(payment_id.as_str()),
                next_method,
            )
            .expect("edit retries once no courier earning payload is processing");
        }
    }

    #[test]
    fn payment_method_edit_refuses_a_recorded_driver_checkout() {
        let _keys = crate::tests::fake_keyring::install_empty();
        for (from, to) in [("cash", "card"), ("card", "cash")] {
            let db = test_db();
            let id = seed_driver_delivery_with_completed_payments(
                &db,
                "checked-out",
                &[(from, 2400)],
                "active",
                0,
                0,
            )[0]
            .clone();
            db.conn.lock().unwrap().execute("UPDATE staff_shifts SET check_out_time=datetime('now') WHERE role_type='driver'",[]).unwrap();
            assert_eq!(
                update_payment_method_for_payment(&db, "checked-out", Some(&id), to).unwrap_err(),
                "DRIVER_SETTLEMENT_NOT_EDITABLE"
            );
        }
    }

    #[test]
    fn payment_method_edit_rejects_finalized_courier_settlements_without_partial_writes() {
        for (suffix, shift_status, settled, is_transferred) in [
            ("closed", "closed", 0, 0),
            ("settled", "active", 1, 0),
            ("transferred", "active", 0, 1),
        ] {
            let db = test_db();
            let order_id = format!("delivery-final-{suffix}");
            let payment_id = seed_driver_delivery_with_completed_payments(
                &db,
                order_id.as_str(),
                &[("cash", 2400)],
                shift_status,
                settled,
                is_transferred,
            )[0]
            .clone();

            let error = update_payment_method_for_payment(
                &db,
                order_id.as_str(),
                Some(payment_id.as_str()),
                "card",
            )
            .expect_err("finalized courier settlement must reject payment method edit");
            assert_eq!(error, "DRIVER_SETTLEMENT_NOT_EDITABLE");

            let conn = db.conn.lock().expect("lock finalized settlement database");
            let payment_method: String = conn
                .query_row(
                    "SELECT method FROM order_payments WHERE id = ?1",
                    params![payment_id],
                    |row| row.get(0),
                )
                .expect("read unchanged payment method");
            let outbox_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM parity_sync_queue
                     WHERE table_name IN ('payments', 'driver_earnings')",
                    [],
                    |row| row.get(0),
                )
                .expect("count rolled back outbox rows");
            assert_eq!(payment_method, "cash");
            assert_eq!(
                outbox_count, 0,
                "rejected finalized settlement must roll back every outbox mutation"
            );
        }
    }

    #[test]
    fn payment_method_edit_leaves_non_delivery_without_courier_earning_and_rolls_back_outbox_failure(
    ) {
        let db = test_db();
        {
            let conn = db.conn.lock().expect("lock non-delivery database");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, order_type,
                     payment_status, sync_status, supabase_id, created_at, updated_at
                 ) VALUES ('non-delivery-payment-edit', '[]', 12.0, 1200, 'completed', 'takeaway',
                           'paid', 'synced', 'remote-non-delivery', ?1, ?1)",
                params!["2026-08-12T00:00:00Z"],
            )
            .expect("insert non-delivery order");
            conn.execute(
                "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     payment_origin, sync_status, sync_state, created_at, updated_at
                 ) VALUES ('payment-non-delivery', 'non-delivery-payment-edit', 'cash', 12.0, 1200,
                           'EUR', 'completed', 'manual', 'synced', 'applied', ?1, ?1)",
                params!["2026-08-12T00:00:00Z"],
            )
            .expect("insert non-delivery payment");
        }
        update_payment_method_for_payment(
            &db,
            "non-delivery-payment-edit",
            Some("payment-non-delivery"),
            "card",
        )
        .expect("non-delivery payment edit remains supported");
        {
            let conn = db.conn.lock().expect("lock non-delivery result database");
            let driver_earning_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM driver_earnings WHERE order_id = 'non-delivery-payment-edit'",
                    [],
                    |row| row.get(0),
                )
                .expect("count non-delivery courier earnings");
            assert_eq!(
                driver_earning_count, 0,
                "payment edit must not invent courier earnings"
            );
        }

        let rollback_db = test_db();
        let payment_id = seed_driver_delivery_with_completed_payments(
            &rollback_db,
            "delivery-outbox-rollback",
            &[("cash", 2400)],
            "active",
            0,
            0,
        )[0]
        .clone();
        {
            let conn = rollback_db
                .conn
                .lock()
                .expect("lock rollback trigger database");
            conn.execute_batch(
                "CREATE TRIGGER abort_driver_earning_outbox
                 BEFORE INSERT ON parity_sync_queue
                 WHEN NEW.table_name = 'driver_earnings'
                 BEGIN
                    SELECT RAISE(ABORT, 'forced driver earning outbox failure');
                 END;",
            )
            .expect("install outbox rollback trigger");
        }
        let error = update_payment_method_for_payment(
            &rollback_db,
            "delivery-outbox-rollback",
            Some(payment_id.as_str()),
            "card",
        )
        .expect_err("driver earning outbox failure must abort the complete payment edit");
        assert!(error.contains("forced driver earning outbox failure"));
        let conn = rollback_db
            .conn
            .lock()
            .expect("lock rollback assertions database");
        let (payment_method, cash_cents, card_cents): (String, i64, i64) = conn
            .query_row(
                "SELECT op.method, de.cash_collected_cents, de.card_amount_cents
                 FROM order_payments op
                 JOIN driver_earnings de ON de.order_id = op.order_id
                 WHERE op.id = ?1",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read rolled back payment and courier state");
        let outbox_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name IN ('payments', 'driver_earnings')",
                [],
                |row| row.get(0),
            )
            .expect("count rolled back payment and courier outboxes");
        assert_eq!(
            (payment_method, cash_cents, card_cents),
            ("cash".to_string(), 2400, 0)
        );
        assert_eq!(
            outbox_count, 0,
            "failed courier enqueue must roll back payment and all canonical outboxes"
        );
    }

    #[test]
    fn build_payment_sync_payload_includes_edit_settlement_refund_proof() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-settlement-proof', '[]', 4.89, 489, 'completed', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents,
                 tip_amount, tip_amount_cents, tip_recipient_role,
                 tip_recipient_staff_id, tip_recipient_staff_shift_id,
                 status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-settlement-proof', 'order-settlement-proof', 'card', 15.19, 1519,
                 1.25, 125, 'waiter', 'staff-waiter-1', 'shift-waiter-1',
                 'completed', 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed payment");
        conn.execute(
            "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                 refund_method, adjustment_context, idempotency_key, sync_state, created_at, updated_at
             ) VALUES (
                 'adj-settlement-proof', 'pay-settlement-proof', 'order-settlement-proof',
                 'refund', 10.30, 1030, 'Order edit settlement', 'card',
                 'edit_settlement', 'adjustment:adj-settlement-proof',
                 'waiting_parent', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed adjustment");

        let payload = serde_json::from_str::<Value>(
            &build_payment_sync_payload_for_payment(&conn, "pay-settlement-proof")
                .expect("build payload"),
        )
        .expect("parse payload");
        let adjustments = payload
            .get("settlement_adjustments")
            .and_then(Value::as_array)
            .expect("settlement adjustments");

        assert_eq!(adjustments.len(), 1);
        assert_eq!(
            adjustments[0]
                .get("adjustment_type")
                .and_then(Value::as_str),
            Some("refund")
        );
        assert_eq!(
            adjustments[0]
                .get("adjustment_context")
                .and_then(Value::as_str),
            Some("edit_settlement")
        );
        assert_eq!(
            adjustments[0].get("amount_cents").and_then(Value::as_i64),
            Some(1030)
        );
        assert_eq!(
            adjustments[0]
                .get("idempotency_key")
                .and_then(Value::as_str),
            Some("adjustment:adj-settlement-proof")
        );
        assert_eq!(
            payload.get("tip_amount_cents").and_then(Value::as_i64),
            Some(125)
        );
        assert_eq!(
            payload.get("tipRecipientRole").and_then(Value::as_str),
            Some("waiter")
        );
        assert_eq!(
            payload.get("tipRecipientStaffId").and_then(Value::as_str),
            Some("staff-waiter-1")
        );
        assert_eq!(
            payload
                .get("tipRecipientStaffShiftId")
                .and_then(Value::as_str),
            Some("shift-waiter-1")
        );
    }

    #[test]
    fn offline_queue_at_capacity_keeps_both_legs_of_a_sale() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let c = db.conn.lock().unwrap();
            c.execute_batch("INSERT INTO orders(currency,branch_id,id,items,total_amount,total_amount_cents,status,sync_status,created_at,updated_at) VALUES ('EUR','b1','table-sale','[]',12,1200,'pending','pending',datetime('now'),datetime('now'))").unwrap();
            c.execute("WITH RECURSIVE backlog(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM backlog WHERE i<?1)
                INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,status)
                SELECT 'old-'||i,'orders',i,'INSERT','{}','org',datetime('now'),'pending' FROM backlog",[crate::sync_queue::MAX_QUEUE_SIZE]).unwrap();
        }
        for (method, amount) in [("cash", 5), ("card", 7)] {
            let result = record_payment(
                &db,
                &serde_json::json!({"orderId":"table-sale","method":method,"amount":amount}),
            )
            .unwrap();
            assert_eq!(result["success"], true);
        }
        let c = db.conn.lock().unwrap();
        assert_eq!(
            c.query_row(
                "SELECT payment_status FROM orders WHERE id='table-sale'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "paid"
        );
        assert_eq!(c.query_row("SELECT SUM(p.amount_cents) FROM order_payments p JOIN parity_sync_queue q ON q.record_id=p.id AND q.table_name='payments' WHERE p.order_id='table-sale'",[],|r|r.get::<_,i64>(0)).unwrap(),1200);
        assert!(
            crate::sync_queue::capacity_warning(&c)
                .unwrap()
                .unwrap()
                .replayable
                >= crate::sync_queue::MAX_QUEUE_SIZE + 2
        );
    }

    #[test]
    fn test_record_payment_and_query() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();

        // Insert an order — W4e Step 0: dual-populate (25.0 → 2500).
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-1', '[{\"name\":\"Pizza\",\"quantity\":2,\"totalPrice\":20.0}]', 25.0, 2500, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order");
        drop(conn);

        // Record payment
        let payload = serde_json::json!({
            "orderId": "ord-1",
            "method": "cash",
            "amount": 25.0,
            "cashReceived": 30.0,
            "changeGiven": 5.0,
            "transactionRef": "CASH-123",
        });
        let result = record_payment(&db, &payload).expect("record_payment");
        assert_eq!(result["success"], true);
        let payment_id = result["paymentId"].as_str().unwrap();

        // Verify order updated
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "paid");

        // Wave 5 Session 7 PR 0: canonical payment rows now live on
        // `parity_sync_queue` under `(table_name='payments', record_id=...)`;
        // the legacy `sync_queue` is drain-only until the v56 drop.
        let canonical_queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(canonical_queue_count, 1);

        let legacy_queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_queue
                 WHERE entity_type = 'payment'
                   AND entity_id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_queue_count, 0);
        drop(conn);

        // Query payments
        let payments = get_order_payments(&db, "ord-1").expect("get_order_payments");
        let arr = payments.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["method"], "cash");
        assert_eq!(arr[0]["amount"], 25.0);
        assert_eq!(arr[0]["refundedAmount"], 0.0);
        assert_eq!(arr[0]["remainingRefundable"], 25.0);
        assert_eq!(arr[0]["cashReceived"], 30.0);
        assert_eq!(arr[0]["changeGiven"], 5.0);
        assert_eq!(arr[0]["id"], payment_id);
    }

    #[test]
    fn workflow_audit_table_payment_preserves_session_item_and_tip_identity() {
        let tmp = crate::tests::harness::TempDir::new();
        let db_path = tmp.path().join("payment-upgrade.db");
        let conn = Connection::open(&db_path).unwrap();
        crate::db::run_migrations_for_test(&conn);
        for (category, key, value) in [
            ("terminal", "branch_id", "branch-1"),
            ("restaurant", "store_currency_branch_id", "branch-1"),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            db::set_setting(&conn, category, key, value).unwrap();
        }
        let db = DbState {
            conn: std::sync::Mutex::new(conn),
            db_path,
        };
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, order_type, total_amount, total_amount_cents, status) VALUES ('EUR', 'branch-1', 'qa-table-payment', '[]', 'dine-in', 20, 2000, 'pending')", [],
            ).unwrap();
        }
        let session_id = "4112057f-4000-4000-8000-000000000001";
        let source_item_id = "4112057f-4000-4000-8000-000000000002";
        db.conn.lock().unwrap().execute(
            "INSERT INTO staff_shifts (currency, branch_id, id,staff_id,role_type,check_in_time,status,created_at,updated_at) VALUES ('EUR', 'branch-1', 'qa-tip-shift','qa-cashier','cashier',datetime('now'),'active',datetime('now'),datetime('now'))", [],
        ).unwrap();
        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "qa-table-payment", "method": "card", "amount": 10,
                "tipAmount": 2, "tableSessionId": session_id, "seatNumber": 2,
                "tipRecipientStaffShiftId": "qa-tip-shift",
                "items": [{"itemIndex": 0, "itemName": "QA", "itemQuantity": 1,
                           "itemAmount": 10, "order_item_id": source_item_id}]
            }),
        )
        .unwrap();
        let payments = get_order_payments(&db, "qa-table-payment").unwrap();
        assert_eq!(payments[0]["tableSessionId"], session_id);
        assert_eq!(payments[0]["seatNumber"], 2);
        assert_eq!(payments[0]["tipAmount"], 2.0);
        assert_eq!(payments[0]["items"][0]["order_item_id"], source_item_id);
        let paid_items = get_paid_items(&db, "qa-table-payment").unwrap();
        assert_eq!(paid_items[0]["table_session_id"], session_id);
        assert_eq!(paid_items[0]["order_item_id"], source_item_id);
        let conn = db.conn.lock().unwrap();
        let queued: String = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1",
                params![payments[0]["id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        let queued: Value = serde_json::from_str(&queued).unwrap();
        assert_eq!(queued["items"][0]["order_item_id"], source_item_id);
        let rebuilt: Value = serde_json::from_str(
            &build_payment_sync_payload_for_payment(&conn, payments[0]["id"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rebuilt["tableSessionId"], session_id);
        assert_eq!(rebuilt["seatNumber"], 2);
        assert_eq!(rebuilt["items"][0]["order_item_id"], source_item_id);

        // Upgrade a real pre-v81 shape, then rerun the migration after restart.
        conn.execute_batch(
            "DROP INDEX idx_payment_table_session;
            ALTER TABLE order_payments DROP COLUMN table_session_id;
            ALTER TABLE order_payments DROP COLUMN seat_number;
            ALTER TABLE payment_items DROP COLUMN order_item_id;
            DELETE FROM schema_version WHERE version = 81;",
        )
        .unwrap();
        crate::db::run_migrations_for_test(&conn);
        crate::db::run_migrations_for_test(&conn);
        let restored: Value = serde_json::from_str(
            &build_payment_sync_payload_for_payment(&conn, payments[0]["id"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(restored["tableSessionId"], session_id);
        assert_eq!(restored["seatNumber"], 2);
        assert_eq!(restored["items"][0]["order_item_id"], source_item_id);
    }

    #[test]
    fn test_record_delivery_tip_stays_pending_until_driver_assignment() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();

        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                 id, items, order_type, total_amount, total_amount_cents,
                 tip_amount, tip_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES ('EUR', 'b1',
                 'ord-delivery-tip', '[]', 'delivery', 12.0, 1200,
                 2.0, 200, 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert delivery tip order");
        drop(conn);

        let recorded = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-delivery-tip",
                "method": "cash",
                "amount": 12.0,
                "cashReceived": 12.0,
                "changeGiven": 0.0,
                "tipAmount": 2.0,
                "tipRecipientRole": "driver",
            }),
        )
        .expect("record delivery payment with pending driver tip");
        let payment_id = recorded["paymentId"].as_str().expect("payment id");

        let conn = db.conn.lock().unwrap();
        let (tip_cents, role, staff_id, shift_id): (
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT tip_amount_cents, tip_recipient_role,
                        tip_recipient_staff_id, tip_recipient_staff_shift_id
                 FROM order_payments
                 WHERE id = ?1",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("load durable tip allocation");

        assert_eq!(tip_cents, 200);
        assert_eq!(role.as_deref(), Some("driver"));
        assert_eq!(staff_id, None);
        assert_eq!(shift_id, None);
    }

    #[test]
    fn staff_tip_records_only_an_order_stylist_and_their_active_branch_shift() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "test-terminal"),
            ("branch_id", "b1"),
            ("organization_id", "org-test"),
        ]);
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, currency, branch_id, items, order_type, total_amount,
                     total_amount_cents, tip_amount, tip_amount_cents, status, created_at, updated_at)
                 VALUES ('salon-tip', 'EUR', 'b1', ?1, 'pickup', 12, 1200, 2, 200, 'pending', 'now', 'now')",
                [serde_json::json!([{ "service_id": "haircut", "staff_id": "stylist",
                    "metadata": { "staff_name": "Maria" } }]).to_string()],
            ).unwrap();
        }
        let payload = |staff: Option<&str>| {
            serde_json::json!({
                "orderId": "salon-tip", "method": "cash", "amount": 12,
                "tipAmount": 2, "tipRecipientRole": "staff", "tipRecipientStaffId": staff,
            })
        };
        for staff in [None, Some("not-on-lines")] {
            assert!(record_payment(&db, &payload(staff)).is_err());
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT payment_status FROM orders WHERE id='salon-tip'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                "pending"
            );
        }
        // A stylist need not have checked in. Another branch's active shift
        // must not receive this branch's tip.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO staff_shifts (id, staff_id, branch_id, role_type, check_in_time, status, created_at, updated_at)
                VALUES ('foreign-shift', 'stylist', 'b2', 'cashier', '2026-10-21T09:00:00Z', 'active', 'now', 'now')", []).unwrap();
        }
        let first = record_payment(&db, &payload(Some("stylist"))).unwrap();
        let payments = get_order_payments(&db, "salon-tip").unwrap();
        assert_eq!(payments[0]["id"], first["paymentId"]);
        assert_eq!(payments[0]["tipAmount"], 2.0);
        {
            let conn = db.conn.lock().unwrap();
            let allocation: (String, String, Option<String>) = conn.query_row(
                "SELECT tip_recipient_role, tip_recipient_staff_id, tip_recipient_staff_shift_id
                 FROM order_payments WHERE id = ?1",
                [first["paymentId"].as_str().unwrap()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!(allocation, ("staff".into(), "stylist".into(), None));
            let sync: Value = serde_json::from_str(
                &build_payment_sync_payload_for_payment(
                    &conn,
                    first["paymentId"].as_str().unwrap(),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(sync["tipRecipientRole"], "staff");
            assert_eq!(sync["tipRecipientStaffId"], "stylist");
            assert!(sync["tipRecipientStaffShiftId"].is_null());
        }
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT payment_status FROM orders WHERE id='salon-tip'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "paid"
        );

        // Resolve another payment's allocation after the stylist checks in.
        let conn = db.conn.lock().unwrap();
        // A staff member can have only one active shift, across branches.
        conn.execute(
            "UPDATE staff_shifts SET status = 'closed', check_out_time = '2026-10-21T09:59:00Z'
             WHERE id = 'foreign-shift'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, branch_id, role_type, check_in_time, status, created_at, updated_at)
            VALUES ('stylist-shift', 'stylist', 'b1', 'cashier', '2026-10-21T10:00:00Z', 'active', 'now', 'now')",
            [],
        )
        .unwrap();
        let input = build_payment_record_input(&payload(Some("stylist"))).unwrap();
        let resolved = resolve_tip_recipient(
            &conn,
            &input,
            "pickup",
            "b1",
            "test-terminal",
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            resolved,
            (
                Some("staff".into()),
                Some("stylist".into()),
                Some("stylist-shift".into())
            )
        );
    }

    #[test]
    fn test_record_payment_accepts_supabase_order_id() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();

        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'local-table-order', 'remote-table-order', '[]', 22.0, 2200, 'pending', 'synced',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert synced table order");
        drop(conn);

        let result = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "remote-table-order",
                "method": "card",
                "amount": 22.0,
                "transactionRef": "CARD-TABLE-REMOTE-ID",
            }),
        )
        .expect("record payment using remote order id");

        assert_eq!(result["success"], true);
        let conn = db.conn.lock().unwrap();
        let payment_order_id: String = conn
            .query_row(
                "SELECT order_id FROM order_payments WHERE transaction_ref = 'CARD-TABLE-REMOTE-ID'",
                [],
                |row| row.get(0),
            )
            .expect("load recorded payment order id");
        assert_eq!(payment_order_id, "local-table-order");
    }

    #[test]
    fn test_get_order_payments_includes_refund_balances() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (12.8 → 1280).
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-refund-balance', '[]', 12.8, 1280, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert refund balance order");
        drop(conn);

        let payment = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-refund-balance",
                "method": "card",
                "amount": 12.8,
                "transactionRef": "CARD-REFUND-BALANCE",
            }),
        )
        .expect("record refund balance payment");
        let payment_id = payment["paymentId"]
            .as_str()
            .expect("payment id")
            .to_string();

        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate amount + amount_cents (10.9 → 1090).
        conn.execute(
            "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, amount_cents,
                 reason, staff_id, sync_state, created_at, updated_at
             ) VALUES (
                 'adj-refund-balance', ?1, 'ord-refund-balance', 'refund', 10.9, 1090,
                 'test refund', NULL, 'pending', datetime('now'), datetime('now')
             )",
            params![payment_id],
        )
        .expect("insert refund adjustment");
        drop(conn);

        let payments =
            get_order_payments(&db, "ord-refund-balance").expect("get refund balance payments");
        let arr = payments.as_array().expect("payments array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["amount"], 12.8);
        assert_eq!(arr[0]["refundedAmount"], 10.9);
        assert_eq!(arr[0]["remainingRefundable"], 1.9);
    }

    #[test]
    fn test_record_split_payment_items_and_status_transitions() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (16.0 → 1600).
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1',
                'ord-split',
                '[{\"name\":\"Burger\",\"quantity\":1,\"totalPrice\":6.0},{\"name\":\"Fries\",\"quantity\":1,\"totalPrice\":4.0},{\"name\":\"Drink\",\"quantity\":1,\"totalPrice\":6.0}]',
                16.0,
                1600,
                'pending',
                'pending',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert split order");
        drop(conn);

        let first_payment = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-split",
                "method": "cash",
                "amount": 10.0,
                "cashReceived": 10.0,
                "changeGiven": 0.0,
                "transactionRef": "SPLIT-CASH-1",
                "items": [
                    {
                        "itemIndex": 0,
                        "itemName": "Burger",
                        "itemQuantity": 1,
                        "itemAmount": 6.0
                    },
                    {
                        "itemIndex": 1,
                        "itemName": "Fries",
                        "itemQuantity": 1,
                        "itemAmount": 4.0
                    }
                ]
            }),
        )
        .expect("record first split payment");
        let first_payment_id = first_payment["paymentId"]
            .as_str()
            .expect("first payment id")
            .to_string();

        let conn = db.conn.lock().unwrap();
        let first_status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-split'",
                [],
                |row| row.get(0),
            )
            .expect("query partial payment state");
        assert_eq!(first_status, "partially_paid");
        // W6: a partially-paid order with a single completed cash row
        // now classifies as "cash" via derive_payment_method (no stored
        // column to read). The pre-W6 stored column wrote "split" because
        // of the `partially_paid` stickiness logic in recompute; post-drop
        // we rely on derive semantics — one row, one method, single label.
        let first_method =
            derive_payment_method(&conn, "ord-split").expect("derive partial payment method");
        assert_eq!(first_method.as_deref(), Some("cash"));
        drop(conn);

        let paid_items_after_first =
            get_paid_items(&db, "ord-split").expect("get first paid items");
        let first_items = paid_items_after_first
            .as_array()
            .expect("first paid items array");
        assert_eq!(first_items.len(), 2);
        assert_eq!(first_items[0]["paymentId"], first_payment_id);
        assert_eq!(first_items[0]["itemIndex"], 0);
        assert_eq!(first_items[1]["itemIndex"], 1);

        let second_payment = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-split",
                "method": "card",
                "amount": 6.0,
                "transactionRef": "SPLIT-CARD-2",
                "discountAmount": 1.5,
                "paymentOrigin": "terminal",
                "currency": "EUR",
                "terminalDeviceId": "device-1",
                "items": [
                    {
                        "itemIndex": 2,
                        "itemName": "Drink",
                        "itemQuantity": 1,
                        "itemAmount": 6.0
                    }
                ]
            }),
        )
        .expect("record second split payment");
        let second_payment_id = second_payment["paymentId"]
            .as_str()
            .expect("second payment id")
            .to_string();

        let conn = db.conn.lock().unwrap();
        let final_status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-split'",
                [],
                |row| row.get(0),
            )
            .expect("query final payment state");
        assert_eq!(final_status, "paid");
        let final_method =
            derive_payment_method(&conn, "ord-split").expect("derive final payment method");
        assert_eq!(final_method.as_deref(), Some("split"));
        drop(conn);

        let paid_items_after_second =
            get_paid_items(&db, "ord-split").expect("get second paid items");
        let second_items = paid_items_after_second
            .as_array()
            .expect("second paid items array");
        assert_eq!(second_items.len(), 3);
        assert_eq!(second_items[2]["paymentId"], second_payment_id);
        assert_eq!(second_items[2]["itemIndex"], 2);

        let payments = get_order_payments(&db, "ord-split").expect("get split order payments");
        let payment_rows = payments.as_array().expect("split payments array");
        assert_eq!(payment_rows.len(), 2);
        let card_payment = payment_rows
            .iter()
            .find(|payment| payment["id"] == second_payment_id)
            .expect("card payment row");
        assert_eq!(card_payment["discountAmount"], 1.5);
        assert_eq!(card_payment["paymentOrigin"], "terminal");
        assert_eq!(card_payment["terminalApproved"], true);
        assert_eq!(card_payment["terminalDeviceId"], "device-1");
        assert_eq!(
            card_payment["items"]
                .as_array()
                .expect("nested payment items")
                .len(),
            1
        );
    }

    #[test]
    fn test_record_payment_rejects_amount_above_outstanding_balance() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (9.7 → 970).
        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, items, total_amount, total_amount_cents, status, payment_status, sync_status, created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'ord-fully-paid', '[]', 9.7, 970, 'completed', 'pending', 'pending',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert fully paid order");
        drop(conn);

        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-fully-paid",
                "method": "cash",
                "amount": 9.7,
                "cashReceived": 10.0,
                "changeGiven": 0.3,
                "transactionRef": "CASH-FULLY-PAID-1",
            }),
        )
        .expect("record initial payment");

        let error = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-fully-paid",
                "method": "card",
                "amount": 0.25,
                "transactionRef": "CARD-OVERPAY-1",
            }),
        )
        .expect_err("second payment should be rejected locally");
        assert!(error.contains("exceeds outstanding balance"));

        let conn = db.conn.lock().unwrap();
        let payment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id = 'ord-fully-paid'",
                [],
                |row| row.get(0),
            )
            .expect("count payments after rejected overpay");
        assert_eq!(payment_count, 1);
    }

    #[test]
    fn test_sync_reconstructed_payment_bypasses_local_outstanding_guard() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (5.0 → 500).
        conn.execute(
            "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'ord-sync-reconstructed', '[]', 5.0, 500, 'completed', 'paid', 'synced',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert reconstructed order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, remote_payment_id,
                sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'payment-sync-existing', 'ord-sync-reconstructed', 'cash', 5.0, 500, 'completed',
                'remote-payment-existing', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert canonical existing payment");

        let payload = serde_json::json!({
            "orderId": "ord-sync-reconstructed",
            "method": "cash",
            "amount": 5.0,
            "transactionRef": "REMOTE-MIRROR-1",
            "paymentOrigin": "sync_reconstructed",
            "currency": "EUR",
        });
        let input = build_payment_record_input(&payload).expect("prepare reconstructed payment");
        let mut options =
            PaymentInsertOptions::applied(Some("remote-payment-reconstructed".into()));
        options.created_at = Some("2026-04-16T09:39:05Z".to_string());
        options.updated_at = Some("2026-04-16T09:39:05Z".to_string());

        let recorded =
            record_payment_in_connection(&conn, &input, &options).expect("insert remote mirror");

        let (payment_origin, remote_payment_id, sync_state): (String, Option<String>, String) =
            conn.query_row(
                "SELECT payment_origin, remote_payment_id, sync_state
                 FROM order_payments
                 WHERE id = ?1",
                params![recorded.payment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query mirrored payment");
        assert_eq!(payment_origin, "sync_reconstructed");
        assert_eq!(
            remote_payment_id.as_deref(),
            Some("remote-payment-reconstructed")
        );
        assert_eq!(sync_state, "applied");
    }

    #[test]
    fn test_build_payment_record_input_preserves_table_service_metadata() {
        let payload = serde_json::json!({
            "orderId": "ord-table-payment",
            "method": "cash",
            "amount": 11.0,
            "tipAmount": 1.5,
            "tipRecipientRole": "waiter",
            "tipRecipientStaffId": "staff-waiter-1",
            "tipRecipientStaffShiftId": "shift-waiter-1",
            "tableSessionId": "local-table-session:ord-table-payment",
            "seatNumber": 2,
            "idempotencyKey": "table-payment-idempotency-1",
            "items": [{
                "order_item_id": "order-item-1",
                "itemIndex": 0,
                "itemName": "Pasta",
                "itemQuantity": 1,
                "itemAmount": 11.0
            }]
        });

        let input = build_payment_record_input(&payload).expect("prepare table payment");

        assert_eq!(input.order_id, "ord-table-payment");
        assert_eq!(input.method, "cash");
        assert_eq!(input.tip_amount, 1.5);
        assert_eq!(
            input.requested_tip_recipient_role.as_deref(),
            Some("waiter")
        );
        assert_eq!(
            input.requested_tip_recipient_staff_id.as_deref(),
            Some("staff-waiter-1")
        );
        assert_eq!(
            input.requested_tip_recipient_staff_shift_id.as_deref(),
            Some("shift-waiter-1")
        );
        assert_eq!(
            input.table_session_id.as_deref(),
            Some("local-table-session:ord-table-payment")
        );
        assert_eq!(input.seat_number, Some(2));
        assert_eq!(input.items.len(), 1);
        assert_eq!(input.items[0].item_index, 0);
        assert_eq!(input.items[0].item_quantity, 1);
        assert_eq!(input.items[0].item_amount, 11.0);
    }

    #[test]
    fn k2c_update_payment_method_during_cash_post_keeps_card_correction_pending() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO orders (currency,branch_id,id,items,total_amount,total_amount_cents,
                status,sync_status,payment_status,supabase_id,created_at,updated_at)
                VALUES ('EUR','b1','tender-race','[]',12,1200,'completed','synced','pending','remote-tender-race',datetime('now'),datetime('now'))", []).unwrap();
        }
        let recorded = record_payment(
            &db,
            &serde_json::json!({
                "orderId":"tender-race", "method":"cash", "amount":12.0,
                "cashReceived":12.0, "changeGiven":0.0, "transactionRef":"CASH-1760000001001"
            }),
        )
        .unwrap();
        let payment_id = recorded["paymentId"].as_str().unwrap();
        let sent: Value = {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE parity_sync_queue SET status='processing',claim_generation=1 WHERE table_name='payments' AND record_id=?1", [payment_id]).unwrap();
            serde_json::from_str(
                &build_payment_sync_payload_for_payment(&conn, payment_id).unwrap(),
            )
            .unwrap()
        };
        update_payment_method(&db, "tender-race", "card").unwrap();
        let conn = db.conn.lock().unwrap();
        assert!(
            !crate::sync::mark_local_payment_applied_if_tender_unchanged(
                &conn,
                payment_id,
                "2026-11-11T01:00:00Z",
                Some("remote-payment"),
                &sent,
            )
            .unwrap()
        );
        let state: (String, String, String) = conn
            .query_row(
                "SELECT method,sync_status,sync_state FROM order_payments WHERE id=?1",
                [payment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, ("card".into(), "pending".into(), "pending".into()));
        let pending: String = conn.query_row("SELECT data FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1 AND status='pending'", [payment_id], |row| row.get(0)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&pending).unwrap()["method"],
            "card"
        );
        let processing: i64 = conn.query_row("SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1 AND status='processing'", [payment_id], |row| row.get(0)).unwrap();
        assert_eq!(processing, 1);
    }

    #[test]
    fn test_update_payment_method_requeues_payment_sync_and_updates_snapshot() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (12.0 → 1200).
        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, items, total_amount, total_amount_cents, status, sync_status, payment_status,
                supabase_id, created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'ord-method-edit',
                '[]',
                12.0,
                1200,
                'completed',
                'synced',
                'pending',
                'remote-order-1',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert order for payment method edit");
        drop(conn);

        let recorded = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-edit",
                "method": "cash",
                "amount": 12.0,
                "cashReceived": 12.0,
                "changeGiven": 0.0,
                // Model a proven local manual original, not an unknown provider reference.
                "transactionRef": "CASH-1760000001001",
            }),
        )
        .expect("record initial payment");
        let payment_id = recorded["paymentId"]
            .as_str()
            .expect("payment id")
            .to_string();

        let conn = db.conn.lock().unwrap();
        // Wave 5 Session 7 PR 0: clear the canonical parity row left by
        // `record_payment` so the assertion below directly reflects what
        // `refresh_payment_sync_queue_entry` re-enqueues post-update.
        conn.execute(
            "DELETE FROM parity_sync_queue
             WHERE table_name = 'payments'
               AND record_id = ?1",
            params![payment_id.clone()],
        )
        .expect("clear healthy canonical payment parity row");
        conn.execute(
            "UPDATE order_payments
             SET sync_status = 'synced',
                 sync_state = 'applied',
                 remote_payment_id = 'remote-payment-1'
             WHERE id = ?1",
            params![payment_id.clone()],
        )
        .expect("mark local payment as mirrored");
        drop(conn);

        update_payment_method(&db, "ord-method-edit", "card").expect("update payment method");

        let conn = db.conn.lock().unwrap();
        let (order_status, order_sync_status): (String, String) = conn
            .query_row(
                "SELECT payment_status, sync_status
                 FROM orders
                 WHERE id = 'ord-method-edit'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query updated order snapshot");
        let order_method =
            derive_payment_method(&conn, "ord-method-edit").expect("derive method after edit");
        assert_eq!(order_method.as_deref(), Some("card"));
        assert_eq!(order_status, "paid");
        assert_eq!(order_sync_status, "pending");

        let (payment_method, payment_sync_status, payment_sync_state, remote_payment_id): (
            String,
            String,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT method, sync_status, sync_state, remote_payment_id
                 FROM order_payments
                 WHERE id = ?1",
                params![payment_id.clone()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("query updated payment row");
        assert_eq!(payment_method, "card");
        assert_eq!(payment_sync_status, "pending");
        assert_eq!(payment_sync_state, "pending");
        assert_eq!(remote_payment_id.as_deref(), Some("remote-payment-1"));

        // Wave 5 Session 7 PR 0: canonical payment rows now live on
        // `parity_sync_queue`. `data` is the parity column name for what
        // the legacy schema called `payload`.
        let (queue_status, payload): (String, String) = conn
            .query_row(
                "SELECT status, data
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = ?1
                 ORDER BY created_at DESC
                 LIMIT 1",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query refreshed canonical payment parity row");
        assert_eq!(queue_status, "pending");
        assert!(payload.contains("\"method\":\"card\""));
        let payload_json: Value = serde_json::from_str(&payload).expect("payment payload json");
        assert_eq!(
            payload_json
                .get("remote_payment_id")
                .and_then(Value::as_str),
            Some("remote-payment-1")
        );
        assert_eq!(
            payload_json
                .get("canonical_payment_id")
                .and_then(Value::as_str),
            Some("remote-payment-1")
        );
        assert_eq!(
            payload_json.get("payment_id").and_then(Value::as_str),
            Some(payment_id.as_str())
        );
        assert!(
            payload_json
                .get("idempotency_key")
                .and_then(Value::as_str)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false),
            "payment payload should include persisted local idempotency identity"
        );
    }

    #[test]
    fn test_update_payment_method_rejects_multiple_completed_payments_with_stable_code() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, items, total_amount, total_amount_cents, status, sync_status, payment_status,
                created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'ord-method-split',
                '[]',
                10.0,
                1000,
                'completed',
                'pending',
                'pending',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert split order for payment method edit");
        drop(conn);

        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-split",
                "method": "cash",
                "amount": 4.0,
                "cashReceived": 4.0,
                "changeGiven": 0.0,
                "transactionRef": "SPLIT-METHOD-CASH-1",
            }),
        )
        .expect("record first split payment");
        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-split",
                "method": "card",
                "amount": 6.0,
                "transactionRef": "SPLIT-METHOD-CARD-2",
            }),
        )
        .expect("record second split payment");

        let error = update_payment_method(&db, "ord-method-split", "card")
            .expect_err("split payments must not be rewritten as one payment");
        assert_eq!(
            error,
            "PAYMENT_METHOD_EDIT_REQUIRES_SINGLE_COMPLETED_PAYMENT"
        );

        let conn = db.conn.lock().unwrap();
        let methods: Vec<String> = conn
            .prepare(
                "SELECT method
                 FROM order_payments
                 WHERE order_id = 'ord-method-split'
                   AND status = 'completed'
                 ORDER BY created_at ASC",
            )
            .expect("prepare split payment method query")
            .query_map([], |row| row.get(0))
            .expect("query split payment methods")
            .collect::<Result<Vec<_>, _>>()
            .expect("read split payment methods");
        assert_eq!(methods, vec!["cash".to_string(), "card".to_string()]);
    }

    #[test]
    fn test_update_payment_method_targets_one_completed_split_payment() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, items, total_amount, total_amount_cents, status, sync_status, payment_status,
                created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'ord-method-targeted-split',
                '[]',
                10.0,
                1000,
                'completed',
                'pending',
                'pending',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert split order for targeted payment method edit");
        drop(conn);

        let first = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-targeted-split",
                "method": "cash",
                "amount": 4.0,
                "cashReceived": 4.0,
                "changeGiven": 0.0,
                // Each manual portion retains its own local timestamp reference.
                "transactionRef": "CASH-1760000001002",
            }),
        )
        .expect("record first targeted split payment");
        let first_payment_id = first["paymentId"]
            .as_str()
            .expect("first payment id")
            .to_string();
        let second = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-targeted-split",
                "method": "cash",
                "amount": 6.0,
                "cashReceived": 6.0,
                "changeGiven": 0.0,
                "transactionRef": "CASH-1760000001003",
            }),
        )
        .expect("record second targeted split payment");
        let second_payment_id = second["paymentId"]
            .as_str()
            .expect("second payment id")
            .to_string();

        let result = update_payment_method_for_payment(
            &db,
            "ord-method-targeted-split",
            Some(first_payment_id.as_str()),
            "card",
        )
        .expect("targeted split payment method edit");
        assert_eq!(result["data"]["paymentId"], first_payment_id);
        assert_eq!(result["data"]["paymentMethod"], "card");

        let conn = db.conn.lock().unwrap();
        let first_method: String = conn
            .query_row(
                "SELECT method FROM order_payments WHERE id = ?1",
                params![first_payment_id],
                |row| row.get(0),
            )
            .expect("read targeted payment method");
        let second_method: String = conn
            .query_row(
                "SELECT method FROM order_payments WHERE id = ?1",
                params![second_payment_id],
                |row| row.get(0),
            )
            .expect("read untouched payment method");
        assert_eq!(first_method, "card");
        assert_eq!(second_method, "cash");
    }

    /// An order holding a payment set aside for review has no tender to
    /// guess: the "no local payment row" snapshot fallback must not write a
    /// method for it, and no method edit changes it while it is reviewed.
    #[test]
    fn a_method_edit_never_writes_a_tender_for_an_order_holding_a_set_aside_payment() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (
                    id, items, total_amount, total_amount_cents, status, sync_status,
                    payment_status, supabase_id, created_at, updated_at
                 ) VALUES ('ord-set-aside-edit', '[]', 13.0, 1300, 'completed', 'synced',
                           'paid', 'remote-set-aside-edit', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                    status, sync_status, sync_state, created_at, updated_at)
                 VALUES ('pay-set-aside-edit', 'ord-set-aside-edit', 'cash', 13.0, 1300,
                         'completed', 'pending', 'syncing', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
            crate::payment_review::set_aside_already_paid_payment(
                &conn,
                "pay-set-aside-edit",
                Some("srv-card"),
                "2026-09-30T10:06:00Z",
            )
            .unwrap();
        }

        let refused = update_payment_method(&db, "ord-set-aside-edit", "card")
            .expect_err("the tender of an order under review is not edited");
        assert_eq!(refused, "PAYMENT_METHOD_EDIT_ADJUSTED_ORDER_NOT_EDITABLE");
        let conn = db.conn.lock().unwrap();
        let queued: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE record_id = 'ord-set-aside-edit'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(queued, 0, "no order snapshot carrying a guessed method");
    }

    #[test]
    fn test_update_payment_method_falls_back_to_order_snapshot_when_payment_row_missing() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (18.5 → 1850).
        conn.execute(
            "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, status, sync_status, payment_status,
                supabase_id, created_at, updated_at
             ) VALUES (
                'ord-method-fallback',
                '[]',
                18.5,
                1850,
                'completed',
                'synced',
                'paid',
                'remote-order-fallback',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert order for payment snapshot fallback");
        drop(conn);

        let result = update_payment_method(&db, "ord-method-fallback", "card")
            .expect("update payment method via order snapshot fallback");
        assert_eq!(result["data"]["paymentMethod"], "card");
        assert_eq!(result["data"]["paymentStatus"], "paid");
        assert_eq!(result["data"]["paymentId"], Value::Null);
        assert_eq!(result["data"]["usedOrderSnapshotFallback"], true);

        let conn = db.conn.lock().unwrap();
        let (order_status, order_sync_status): (String, String) = conn
            .query_row(
                "SELECT payment_status, sync_status
                 FROM orders
                 WHERE id = 'ord-method-fallback'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query fallback-updated order snapshot");
        // W6: the snapshot fallback no longer persists `payment_method`
        // locally — the column is gone. With zero completed payment rows
        // `derive_payment_method` returns None. The edit intent lives in
        // the sync payload only (asserted below).
        let order_method = derive_payment_method(&conn, "ord-method-fallback")
            .expect("derive method after fallback edit");
        assert_eq!(order_method, None);
        assert_eq!(order_status, "paid");
        assert_eq!(order_sync_status, "pending");

        let payment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id = 'ord-method-fallback'",
                [],
                |row| row.get(0),
            )
            .expect("query payment count for fallback order");
        assert_eq!(payment_count, 0);

        let (queue_status, payload): (String, String) = conn
            .query_row(
                "SELECT status, data
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'ord-method-fallback'
                 LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query fallback order sync row");
        assert_eq!(queue_status, "pending");
        assert!(payload.contains("\"paymentMethod\":\"card\""));
        assert!(payload.contains("\"paymentStatus\":\"paid\""));
    }

    #[test]
    fn test_update_payment_method_same_method_requeues_failed_payment_sync() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (9.5 → 950).
        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, items, total_amount, total_amount_cents, status, sync_status, payment_status,
                supabase_id, created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'ord-method-retry',
                '[]',
                9.5,
                950,
                'completed',
                'synced',
                'paid',
                'remote-order-retry',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert order for same-method retry");
        drop(conn);

        let recorded = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-retry",
                "method": "cash",
                "amount": 9.5,
                "cashReceived": 10.0,
                "changeGiven": 0.5,
                // Sync retry keeps the same proven manual original.
                "transactionRef": "CASH-1760000001004",
            }),
        )
        .expect("record payment for same-method retry");
        let payment_id = recorded["paymentId"]
            .as_str()
            .expect("payment id")
            .to_string();

        let conn = db.conn.lock().unwrap();
        // Wave 5 Session 7 PR 0: simulate a failed sync attempt on the
        // canonical parity row (not legacy `sync_queue`). Parity column
        // names differ: `attempts` for retry count, `error_message` for
        // last error.
        conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 5,
                 error_message = 'Internal server error',
                 next_retry_at = datetime('now', '+10 minutes')
             WHERE table_name = 'payments'
               AND record_id = ?1",
            params![payment_id.clone()],
        )
        .expect("mark canonical parity row failed");
        conn.execute(
            "UPDATE order_payments
             SET sync_status = 'failed',
                 sync_state = 'failed',
                 sync_retry_count = 5,
                 sync_last_error = 'Internal server error',
                 sync_next_retry_at = datetime('now', '+10 minutes')
             WHERE id = ?1",
            params![payment_id.clone()],
        )
        .expect("mark payment sync metadata failed");
        drop(conn);

        let result = update_payment_method(&db, "ord-method-retry", "cash")
            .expect("retry failed payment sync with same method");
        assert_eq!(result["data"]["retriedSync"], true);
        assert_eq!(result["data"]["paymentMethod"], "cash");

        let conn = db.conn.lock().unwrap();
        // Wave 5 Session 7 PR 0: `clear_unsynced_items` drops the failed
        // row and `enqueue_payload_item` inserts a fresh pending row
        // with `attempts=0`, `error_message=NULL`. `ORDER BY created_at
        // DESC LIMIT 1` picks the freshly-enqueued row rather than any
        // historical synced row in the same (table_name, record_id)
        // bucket (there shouldn't be one here, but belt and braces).
        let (queue_status, attempts, error_message): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = ?1
                 ORDER BY created_at DESC
                 LIMIT 1",
                params![payment_id.clone()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query refreshed canonical parity row");
        assert_eq!(queue_status, "pending");
        assert_eq!(attempts, 0);
        assert_eq!(error_message, None);

        let (payment_sync_status, payment_sync_state): (String, String) = conn
            .query_row(
                "SELECT sync_status, sync_state
                 FROM order_payments
                 WHERE id = ?1",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query refreshed payment sync metadata");
        assert_eq!(payment_sync_status, "pending");
        assert_eq!(payment_sync_state, "pending");
    }

    #[test]
    fn test_update_payment_method_same_method_noop_when_sync_is_healthy() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let fixture = crate::tests::harness::TestDb::open();
        let db = &fixture.state;
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "restaurant", "store_currency_available", "true").unwrap();
        db::set_setting(
            &conn,
            "restaurant",
            "store_currency_source",
            "branch_country",
        )
        .unwrap();
        // W4e Step 0: dual-populate (6.25 → 625).
        conn.execute(
            "INSERT INTO orders (currency, branch_id,
                id, items, total_amount, total_amount_cents, status, sync_status, payment_status,
                supabase_id, created_at, updated_at
             ) VALUES ('EUR', 'b1',
                'ord-method-noop',
                '[]',
                6.25,
                625,
                'completed',
                'synced',
                'paid',
                'remote-order-noop',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .expect("insert order for same-method noop");
        drop(conn);

        let recorded = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-method-noop",
                "method": "cash",
                "amount": 6.25,
                "cashReceived": 6.5,
                "changeGiven": 0.25,
                // A healthy manual original remains a no-op under the provenance guard.
                "transactionRef": "CASH-1760000001005",
            }),
        )
        .expect("record payment for same-method noop");
        let payment_id = recorded["paymentId"]
            .as_str()
            .expect("payment id")
            .to_string();

        let conn = db.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM sync_queue
             WHERE entity_type = 'payment'
               AND entity_id = ?1",
            params![payment_id.clone()],
        )
        .expect("clear healthy canonical payment row");
        conn.execute(
            "UPDATE order_payments
             SET sync_status = 'synced',
                 sync_state = 'applied',
                 sync_retry_count = 0,
                 sync_last_error = NULL,
                 sync_next_retry_at = NULL
             WHERE id = ?1",
            params![payment_id.clone()],
        )
        .expect("mark payment sync metadata synced");
        drop(conn);

        let _writer = crate::admission_tests::writer(fixture.db_path());
        let before = db.conn.lock().unwrap().total_changes();
        let at = std::time::Instant::now();
        let result =
            update_payment_method(&db, "ord-method-noop", "cash").expect("same-method no-op");
        assert!(at.elapsed() < std::time::Duration::from_millis(250));
        assert_eq!(db.conn.try_lock().unwrap().total_changes(), before);
        assert_eq!(result["data"]["retriedSync"], false);
        assert_eq!(result["data"]["paymentMethod"], "cash");

        let conn = db.conn.lock().unwrap();
        let queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM sync_queue
                 WHERE entity_type = 'payment'
                   AND entity_id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .expect("query unchanged canonical payment queue rows");
        assert_eq!(queue_count, 0);
    }

    #[test]
    fn test_void_payment() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (10.0 → 1000).
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-2', '[]', 10.0, 1000, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        drop(conn);

        let payload = serde_json::json!({
            "orderId": "ord-2",
            "method": "card",
            "amount": 10.0,
        });
        let result = record_payment(&db, &payload).unwrap();
        let payment_id = result["paymentId"].as_str().unwrap().to_string();

        // Void it
        let void_result = void_payment(
            &db,
            &payment_id,
            "Customer changed mind",
            Some("staff-1"),
            None,
        )
        .unwrap();
        assert_eq!(void_result["success"], true);

        // Check order reverted
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending");

        // Check payment is voided
        let pay_status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pay_status, "voided");

        // Wave 5 Session 7 PR 0: the original payment canonical queue row
        // now lives on parity (not legacy `sync_queue`). The void adds a
        // `payment_adjustments` row on parity — both rows are on parity.
        let payment_queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payment_queue_count, 1);

        let adjustment_queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'payment_adjustments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adjustment_queue_count, 1);
    }

    #[test]
    fn test_record_payment_updates_drawer_cash_sales() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", false);
        let conn = db.conn.lock().unwrap();

        // Create shift + drawer + order
        conn.execute(
            "INSERT INTO staff_shifts (currency, branch_id, id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'shift-cs', 'staff-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        // W4e Step 0: dual-populate (100.0 → 10000, 25.0 → 2500).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency, id, staff_shift_id, cashier_id, branch_id, terminal_id, opening_amount, opening_amount_cents, opened_at, created_at, updated_at) VALUES ('EUR', 'cd-1', 'shift-cs', 'staff-1', 'b1', 't1', 100.0, 10000, datetime('now'), datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-cs1', '[]', 25.0, 2500, 'pending', 'pending', 'shift-cs', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        drop(conn);

        // Record cash payment
        let payload = serde_json::json!({
            "orderId": "ord-cs1",
            "method": "cash",
            "amount": 25.0,
            "staffShiftId": "shift-cs",
        });
        record_payment(&db, &payload).unwrap();

        // Verify drawer updated
        let conn = db.conn.lock().unwrap();
        let cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-cs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cash_sales, 25.0, "total_cash_sales should be 25.0");

        let card_sales: f64 = conn
            .query_row(
                "SELECT total_card_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-cs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(card_sales, 0.0, "total_card_sales should remain 0.0");
    }

    #[test]
    fn test_record_payment_updates_drawer_card_sales() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", false);
        let conn = db.conn.lock().unwrap();

        // Create shift + drawer + order
        conn.execute(
            "INSERT INTO staff_shifts (currency, branch_id, id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'shift-cd', 'staff-2', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        // W4e Step 0: dual-populate (100.0 → 10000, 30.0 → 3000).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency, id, staff_shift_id, cashier_id, branch_id, terminal_id, opening_amount, opening_amount_cents, opened_at, created_at, updated_at) VALUES ('EUR', 'cd-2', 'shift-cd', 'staff-2', 'b1', 't1', 100.0, 10000, datetime('now'), datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-cd1', '[]', 30.0, 3000, 'pending', 'pending', 'shift-cd', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        drop(conn);

        // Record card payment
        let payload = serde_json::json!({
            "orderId": "ord-cd1",
            "method": "card",
            "amount": 30.0,
            "staffShiftId": "shift-cd",
        });
        record_payment(&db, &payload).unwrap();

        // Verify drawer updated
        let conn = db.conn.lock().unwrap();
        let card_sales: f64 = conn
            .query_row(
                "SELECT total_card_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-cd'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(card_sales, 30.0, "total_card_sales should be 30.0");

        let cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'shift-cd'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cash_sales, 0.0, "total_cash_sales should remain 0.0");
    }

    #[test]
    fn test_resolve_unsettled_payment_blocker_backfills_historical_cashier_payment() {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-z", "EUR", false);
        let conn = db.conn.lock().unwrap();
        let check_in = "2026-03-26T08:00:00Z";
        let historical_at = "2026-03-26T21:15:00Z";
        let check_out = "2026-03-26T23:30:00Z";

        // W4e Step 0: dual-populate every monetary column (100.0/113.7/13.7 → 10000/11370/1370).
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time, check_out_time,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'shift-z-block', 'cashier-z', 'cashier', 'branch-z', 'terminal-z', ?1, ?2,
                100.0, 10000, 113.7, 11370, 100.0, 10000, 13.7, 1370,
                'closed', 2, 'synced', ?1, ?2
            )",
            params![check_in, check_out],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                opened_at, closed_at, reconciled, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-z-block', 'shift-z-block', 'cashier-z', 'branch-z', 'terminal-z',
                100.0, 10000, 113.7, 11370, 100.0, 10000, 13.7, 1370,
                0.0, 0, 0.0, 0, ?1, ?2, 1, ?1, ?2
            )",
            params![check_in, check_out],
        )
        .unwrap();
        conn.execute(
            // W4e Step 0: dual-populate (13.7 → 1370).
            "INSERT INTO orders (currency,
                id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                sync_status, branch_id, terminal_id, staff_shift_id, created_at, updated_at
            ) VALUES ('EUR',
                'ord-z-block', 'ORD-20260326-0049', '[]', 13.7, 1370, 'completed', 'pending',
                'synced', 'branch-z', 'terminal-z', 'shift-z-block', ?1, ?1
            )",
            params![historical_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES (
                'shift', 'shift-z-block', 'update', '{}', 'shift:z-block:stale', 'pending'
            )",
            [],
        )
        .unwrap();
        drop(conn);

        let result = resolve_unsettled_payment_blocker_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-z-block",
                "method": "cash",
            }),
        )
        .expect("repair blocked payment from z-report");
        assert_eq!(result["success"], true);
        assert_eq!(result["amount"], 13.7);

        let conn = db.conn.lock().unwrap();
        let (payment_method, payment_amount, payment_created_at, payment_shift_id): (
            String,
            f64,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT method, amount, created_at, staff_shift_id
                 FROM order_payments
                 WHERE order_id = 'ord-z-block'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(payment_method, "cash");
        assert_eq!(payment_amount, 13.7);
        assert_eq!(payment_created_at, historical_at);
        assert_eq!(payment_shift_id.as_deref(), Some("shift-z-block"));

        let order_payment_status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-z-block'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(order_payment_status, "paid");
        let order_payment_method =
            derive_payment_method(&conn, "ord-z-block").expect("derive method for z-block order");
        assert_eq!(order_payment_method.as_deref(), Some("cash"));

        let effective_at =
            crate::business_day::resolve_order_financial_effective_at(&conn, "ord-z-block")
                .expect("resolve repaired financial timestamp");
        assert_eq!(effective_at, historical_at);

        let (
            drawer_cash_sales,
            drawer_expected,
            drawer_variance,
            shift_total_orders,
            shift_total_sales,
            shift_cash_sales,
        ): (f64, f64, f64, i64, f64, f64) = conn
            .query_row(
                "SELECT cds.total_cash_sales, cds.expected_amount, cds.variance_amount,
                        ss.total_orders_count, ss.total_sales_amount, ss.total_cash_sales
                 FROM cash_drawer_sessions cds
                 JOIN staff_shifts ss ON ss.id = cds.staff_shift_id
                 WHERE cds.staff_shift_id = 'shift-z-block'",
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
        assert_eq!(drawer_cash_sales, 13.7);
        assert_eq!(drawer_expected, 113.7);
        assert_eq!(drawer_variance, 0.0);
        assert_eq!(shift_total_orders, 1);
        assert_eq!(shift_total_sales, 13.7);
        assert_eq!(shift_cash_sales, 13.7);

        // Wave 5 Session 6: replace_unfinished_shift_sync_rows_with_current_snapshot
        // now writes the fresh snapshot to parity_sync_queue and clears the
        // stale legacy row through clear_unfinished_sync_queue_rows (which
        // scrubs BOTH tables). Assert both halves: legacy empty, parity
        // carries the single canonical UPDATE.
        let legacy_shift_sync_count: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM sync_queue
                 WHERE entity_type = 'shift'
                   AND entity_id = 'shift-z-block'
                   AND status IN ('pending', 'in_progress', 'failed', 'deferred')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parity_shift_sync_count: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'staff_shifts'
                   AND record_id = 'shift-z-block'
                   AND status IN ('pending', 'processing', 'failed', 'conflict')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            legacy_shift_sync_count, 0,
            "closed shift repair should clear the stale legacy-queue row"
        );
        assert_eq!(
            parity_shift_sync_count, 1,
            "closed shift repair should land a single fresh snapshot on parity_sync_queue"
        );

        let blockers = payment_integrity::load_order_payment_blockers(&conn, "ord-z-block")
            .expect("load blockers after repair");
        assert!(blockers.is_empty(), "repair should clear payment blockers");
    }

    #[test]
    fn test_resolve_unsettled_payment_blocker_uses_checkout_cashier_shift_for_delivery_delta() {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-repair", "EUR", false);
        let conn = db.conn.lock().unwrap();
        let check_in = "2026-04-27T17:00:00Z";
        let order_at = "2026-04-27T20:00:00Z";

        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'shift-checkout-repair', 'cashier-repair', 'cashier', 'branch-repair', 'terminal-repair', ?1,
                100.0, 10000, 'active', 2, 'synced', ?1, ?1
            )",
            params![check_in],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                opened_at, reconciled, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-checkout-repair', 'shift-checkout-repair', 'cashier-repair', 'branch-repair', 'terminal-repair',
                100.0, 10000, 0.0, 0, 0.0, 0, ?1, 0, ?1, ?1
            )",
            params![check_in],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (currency,
                id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                order_type, sync_status, branch_id, terminal_id, created_at, updated_at
            ) VALUES ('EUR',
                'ord-delivery-delta', 'ORD-DELTA', '[]', 6.40, 640, 'completed', 'partially_paid',
                'delivery', 'synced', 'branch-repair', 'terminal-repair', ?1, ?1
            )",
            params![order_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                cash_received, cash_received_cents, change_given, change_given_cents,
                sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-delivery-existing', 'ord-delivery-delta', 'cash', 6.0, 600, 'EUR', 'completed',
                6.0, 600, 0.0, 0, 'synced', 'applied', ?1, ?1
            )",
            params![order_at],
        )
        .unwrap();
        drop(conn);

        let result = resolve_unsettled_payment_blocker_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-delivery-delta",
                "method": "cash",
                "staffShiftId": "shift-checkout-repair",
                "staffId": "cashier-repair",
            }),
        )
        .expect("repair delivery delta from cashier checkout");
        assert_eq!(result["success"], true);
        let repaired_amount = result["amount"].as_f64().expect("repair amount");
        assert!(
            (repaired_amount - 0.4).abs() < 0.001,
            "expected 0.40 repair amount, got {repaired_amount}"
        );

        let conn = db.conn.lock().unwrap();
        let (payment_shift_id, payment_staff_id, amount_cents): (
            Option<String>,
            Option<String>,
            i64,
        ) = conn
            .query_row(
                "SELECT staff_shift_id, staff_id, amount_cents
                 FROM order_payments
                 WHERE order_id = 'ord-delivery-delta'
                   AND id != 'pay-delivery-existing'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(payment_shift_id.as_deref(), Some("shift-checkout-repair"));
        assert_eq!(payment_staff_id.as_deref(), Some("cashier-repair"));
        assert_eq!(amount_cents, 40);

        let drawer_cash_sales_cents: i64 = conn
            .query_row(
                "SELECT total_cash_sales_cents
                 FROM cash_drawer_sessions
                 WHERE staff_shift_id = 'shift-checkout-repair'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(drawer_cash_sales_cents, 40);

        let blockers = payment_integrity::load_order_payment_blockers(&conn, "ord-delivery-delta")
            .expect("load blockers after delivery repair");
        assert!(blockers.is_empty(), "repair should clear payment blockers");
    }

    #[test]
    fn test_resolve_unsettled_payment_blocker_checkout_shift_repairs_driver_delivery_delta() {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-repair", "EUR", false);
        let conn = db.conn.lock().unwrap();
        let check_in = "2026-04-27T17:00:00Z";
        let order_at = "2026-04-27T20:00:00Z";

        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'shift-driver-owner', 'driver-owner', 'driver', 'branch-repair', 'terminal-repair', ?1,
                20.0, 2000, 'active', 2, 'synced', ?1, ?1
            )",
            params![check_in],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'shift-cashier-owner', 'cashier-owner', 'cashier', 'branch-repair', 'terminal-repair', ?1,
                100.0, 10000, 'active', 2, 'synced', ?1, ?1
            )",
            params![check_in],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                opened_at, reconciled, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-cashier-owner', 'shift-cashier-owner', 'cashier-owner', 'branch-repair', 'terminal-repair',
                100.0, 10000, 0.0, 0, 0.0, 0, ?1, 0, ?1, ?1
            )",
            params![check_in],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (currency,
                id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                order_type, driver_id, sync_status, branch_id, terminal_id, staff_shift_id,
                created_at, updated_at
            ) VALUES ('EUR',
                'ord-driver-delta', 'ORD-DRIVER-DELTA', '[]', 6.40, 640, 'completed', 'partially_paid',
                'delivery', 'driver-owner', 'synced', 'branch-repair', 'terminal-repair', 'shift-driver-owner',
                ?1, ?1
            )",
            params![order_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                cash_received, cash_received_cents, change_given, change_given_cents,
                staff_shift_id, staff_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-driver-existing', 'ord-driver-delta', 'cash', 6.0, 600, 'EUR', 'completed',
                6.0, 600, 0.0, 0, 'shift-driver-owner', 'driver-owner', 'synced', 'applied', ?1, ?1
            )",
            params![order_at],
        )
        .unwrap();
        drop(conn);

        let result = resolve_unsettled_payment_blocker_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-driver-delta",
                "method": "cash",
                "staffShiftId": "shift-cashier-owner",
                "staffId": "cashier-owner",
            }),
        )
        .expect("repair driver delivery delta from cashier checkout");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let (payment_shift_id, amount_cents): (Option<String>, i64) = conn
            .query_row(
                "SELECT staff_shift_id, amount_cents
                 FROM order_payments
                 WHERE order_id = 'ord-driver-delta'
                   AND id != 'pay-driver-existing'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(payment_shift_id.as_deref(), Some("shift-cashier-owner"));
        assert_eq!(amount_cents, 40);

        let blockers = payment_integrity::load_order_payment_blockers(&conn, "ord-driver-delta")
            .expect("load blockers after driver delivery repair");
        assert!(
            blockers.is_empty(),
            "repair should clear driver delivery blockers"
        );
    }

    #[test]
    fn test_resolve_unsettled_payment_blocker_z_report_uses_cashier_drawer_for_driver_delivery_delta(
    ) {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-z-delivery", "EUR", false);
        let conn = db.conn.lock().unwrap();
        let check_in = "2026-04-22T20:00:00Z";
        let driver_check_in = "2026-04-27T16:00:00Z";
        let order_at = "2026-04-27T19:08:38Z";
        let checkout_at = "2026-04-28T20:08:01Z";

        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                check_out_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'shift-z-cashier-delivery', 'cashier-z-delivery', 'cashier', 'branch-z-delivery', 'terminal-z-delivery', ?1,
                ?2, 100.0, 10000, 'closed', 2, 'synced', ?1, ?2
            )",
            params![check_in, checkout_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                check_out_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'shift-z-driver-delivery', 'driver-z-delivery', 'driver', 'branch-z-delivery', 'terminal-z-delivery', ?1,
                ?2, 20.0, 2000, 'closed', 2, 'synced', ?1, ?2
            )",
            params![driver_check_in, checkout_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                opened_at, closed_at, reconciled, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-z-cashier-delivery', 'shift-z-cashier-delivery', 'cashier-z-delivery', 'branch-z-delivery', 'terminal-z-delivery',
                100.0, 10000, 0.0, 0, 0.0, 0, ?1, ?2, 1, ?1, ?2
            )",
            params![check_in, checkout_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (currency,
                id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                order_type, driver_id, sync_status, branch_id, terminal_id, staff_shift_id,
                created_at, updated_at
            ) VALUES ('EUR',
                'ord-z-driver-delivery', 'ORD-Z-DRIVER-DELIVERY', '[]', 6.40, 640, 'delivered', 'partially_paid',
                'delivery', 'driver-z-delivery', 'synced', 'branch-z-delivery', 'terminal-z-delivery', 'shift-z-driver-delivery',
                ?1, ?1
            )",
            params![order_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                cash_received, cash_received_cents, change_given, change_given_cents,
                staff_shift_id, staff_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-z-driver-base', 'ord-z-driver-delivery', 'cash', 6.0, 600, 'EUR', 'completed',
                6.0, 600, 0.0, 0, 'shift-z-driver-delivery', 'driver-z-delivery', 'synced', 'applied', ?1, ?1
            )",
            params![order_at],
        )
        .unwrap();
        drop(conn);

        let result = resolve_unsettled_payment_blocker_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-z-driver-delivery",
                "method": "cash",
            }),
        )
        .expect("repair driver delivery delta from z-report");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let (payment_shift_id, payment_staff_id, amount_cents): (
            Option<String>,
            Option<String>,
            i64,
        ) = conn
            .query_row(
                "SELECT staff_shift_id, staff_id, amount_cents
                 FROM order_payments
                 WHERE order_id = 'ord-z-driver-delivery'
                   AND id != 'pay-z-driver-base'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            payment_shift_id.as_deref(),
            Some("shift-z-cashier-delivery")
        );
        assert_eq!(payment_staff_id.as_deref(), Some("cashier-z-delivery"));
        assert_eq!(amount_cents, 40);

        let drawer_cash_sales_cents: i64 = conn
            .query_row(
                "SELECT total_cash_sales_cents
                 FROM cash_drawer_sessions
                 WHERE staff_shift_id = 'shift-z-cashier-delivery'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(drawer_cash_sales_cents, 40);

        let blockers =
            payment_integrity::load_order_payment_blockers(&conn, "ord-z-driver-delivery")
                .expect("load blockers after z-report delivery repair");
        assert!(
            blockers.is_empty(),
            "z-report repair should clear driver delivery blockers when a cashier drawer covered the timestamp"
        );
    }

    #[test]
    fn test_receipt_preview() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (14.50/14.50/0.0 → 1450/1450/0; 14.50/20.0/5.50 → 1450/2000/550).
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, subtotal, subtotal_cents, tax_amount, tax_amount_cents, status, order_type, sync_status, created_at, updated_at)
             VALUES ('ord-3', 'ORD-001', '[{\"name\":\"Burger\",\"quantity\":1,\"totalPrice\":8.50},{\"name\":\"Fries\",\"quantity\":2,\"totalPrice\":6.00}]', 14.50, 1450, 14.50, 1450, 0.0, 0, 'completed', 'dine-in', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, cash_received, cash_received_cents, change_given, change_given_cents, sync_status, created_at, updated_at)
             VALUES ('pay-3', 'ord-3', 'cash', 14.50, 1450, 20.0, 2000, 5.50, 550, 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        drop(conn);

        let result = get_receipt_preview(&db, "ord-3").expect("get_receipt_preview");
        assert_eq!(result["success"], true);
        let html = result["html"].as_str().unwrap();
        assert!(html.contains("ORD-001"));
        assert!(html.contains("Burger"));
        assert!(html.contains("Fries"));
        assert!(html.contains("14.50"));
        assert!(html.contains("Cash"));
        assert!(html.contains("20.00")); // received
        assert!(html.contains("5.50")); // change
    }

    #[test]
    fn test_receipt_preview_escapes_html_content() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (8.50/8.50/0.0 → 850/850/0).
        conn.execute(
            "INSERT INTO orders (id, order_number, customer_name, items, total_amount, total_amount_cents, subtotal, subtotal_cents, tax_amount, tax_amount_cents, status, order_type, sync_status, created_at, updated_at)
             VALUES ('ord-4', '<script>alert(1)</script>', '<img src=x onerror=alert(2)>', '[{\"name\":\"<b>Burger</b>\",\"quantity\":1,\"totalPrice\":8.50}]', 8.50, 850, 8.50, 850, 0.0, 0, 'completed', 'dine-in', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        drop(conn);

        let result = get_receipt_preview(&db, "ord-4").expect("get_receipt_preview");
        let html = result["html"].as_str().unwrap();
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;b&gt;Burger&lt;/b&gt;"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("<b>Burger</b>"));
    }

    #[test]
    fn test_record_pickup_payment_reassigns_to_active_cashier_from_driver_shift_context() {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-1", "EUR", false);
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (100.0 → 10000).
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents, status, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'cash-shift', 'cashier-1', 'Cashier', 'branch-1', 'terminal-1', 'cashier',
                datetime('now'), 100.0, 10000, 'active', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-1', 'cash-shift', 'cashier-1', 'branch-1', 'terminal-1',
                100.0, 10000, datetime('now'), datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        // W4e Step 0: dual-populate (20.0/18.0 → 2000/1800).
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents, status, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'driver-shift', 'driver-1', 'Driver', 'branch-1', 'terminal-1', 'driver',
                datetime('now'), 20.0, 2000, 'active', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (currency,
                id, items, total_amount, total_amount_cents, status, order_type, sync_status,
                branch_id, terminal_id, staff_shift_id, staff_id, driver_id,
                created_at, updated_at
            ) VALUES ('EUR',
                'pickup-order', '[]', 18.0, 1800, 'pending', 'pickup', 'pending',
                'branch-1', 'terminal-1', 'driver-shift', 'driver-1', 'driver-1',
                datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        drop(conn);

        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "pickup-order",
                "method": "cash",
                "amount": 18.0,
                "staffShiftId": "driver-shift",
                "staffId": "driver-1",
            }),
        )
        .unwrap();

        let conn = db.conn.lock().unwrap();
        let order_shift_id: String = conn
            .query_row(
                "SELECT staff_shift_id FROM orders WHERE id = 'pickup-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payment_shift_id: String = conn
            .query_row(
                "SELECT staff_shift_id FROM order_payments WHERE order_id = 'pickup-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let cashier_cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'cash-shift'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(order_shift_id, "cash-shift");
        assert_eq!(payment_shift_id, "cash-shift");
        assert_eq!(cashier_cash_sales, 18.0);
    }

    #[test]
    fn test_record_delivery_payment_stays_with_driver_shift() {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-2", "EUR", false);
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (100.0/20.0/24.0 → 10000/2000/2400).
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents, status, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'cash-shift-2', 'cashier-2', 'Cashier', 'branch-2', 'terminal-2', 'cashier',
                datetime('now'), 100.0, 10000, 'active', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-2', 'cash-shift-2', 'cashier-2', 'branch-2', 'terminal-2',
                100.0, 10000, datetime('now'), datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents, status, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'driver-shift-2', 'driver-2', 'Driver', 'branch-2', 'terminal-2', 'driver',
                datetime('now'), 20.0, 2000, 'active', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (currency,
                id, items, total_amount, total_amount_cents, status, order_type, sync_status,
                branch_id, terminal_id, staff_shift_id, staff_id, driver_id,
                created_at, updated_at
            ) VALUES ('EUR',
                'delivery-order', '[]', 24.0, 2400, 'pending', 'delivery', 'pending',
                'branch-2', 'terminal-2', 'cash-shift-2', 'cashier-2', 'driver-2',
                datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        drop(conn);

        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "delivery-order",
                "method": "cash",
                "amount": 24.0,
                "staffShiftId": "cash-shift-2",
                "staffId": "cashier-2",
            }),
        )
        .unwrap();

        let conn = db.conn.lock().unwrap();
        let order_shift_id: String = conn
            .query_row(
                "SELECT staff_shift_id FROM orders WHERE id = 'delivery-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payment_shift_id: String = conn
            .query_row(
                "SELECT staff_shift_id FROM order_payments WHERE order_id = 'delivery-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let cashier_cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'cash-shift-2'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(order_shift_id, "driver-shift-2");
        assert_eq!(payment_shift_id, "driver-shift-2");
        assert_eq!(cashier_cash_sales, 0.0);
    }

    #[test]
    fn delivery_cash_unassigned_zero_becomes_drawer_1900_without_assigning_the_order() {
        let db = test_db();
        configure_current_money_fixture(&db, "branch-neutral", "EUR", false);
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (100.0/19.0 → 10000/1900).
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents, status, sync_status, created_at, updated_at
            ) VALUES ('EUR',
                'cash-shift-neutral', 'cashier-neutral', 'Cashier Neutral', 'branch-neutral', 'terminal-neutral', 'cashier',
                datetime('now'), 100.0, 10000, 'active', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at
            ) VALUES ('EUR',
                'drawer-neutral', 'cash-shift-neutral', 'cashier-neutral', 'branch-neutral', 'terminal-neutral',
                100.0, 10000, datetime('now'), datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (currency,
                id, items, total_amount, total_amount_cents, status, order_type, sync_status,
                branch_id, terminal_id, created_at, updated_at
            ) VALUES ('EUR',
                'delivery-neutral-order', '[]', 19.0, 1900, 'pending', 'delivery', 'pending',
                'branch-neutral', 'terminal-neutral', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
        drop(conn);

        record_payment(
            &db,
            &serde_json::json!({
                "orderId": "delivery-neutral-order",
                "method": "cash",
                "amount": 19.0,
                "staffShiftId": "cash-shift-neutral",
                "staffId": "cashier-neutral",
            }),
        )
        .unwrap();

        let conn = db.conn.lock().unwrap();
        let (order_shift_id, order_staff_id): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT staff_shift_id, staff_id FROM orders WHERE id = 'delivery-neutral-order'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let (payment_shift_id, payment_staff_id): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT staff_shift_id, staff_id FROM order_payments WHERE order_id = 'delivery-neutral-order'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let cashier_cash_sales: f64 = conn
            .query_row(
                "SELECT total_cash_sales FROM cash_drawer_sessions WHERE staff_shift_id = 'cash-shift-neutral'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(order_shift_id, None);
        assert_eq!(order_staff_id, None);
        assert_eq!(payment_shift_id.as_deref(), Some("cash-shift-neutral"));
        assert_eq!(payment_staff_id.as_deref(), Some("cashier-neutral"));
        assert_eq!(cashier_cash_sales, 19.0);
    }

    // =======================================================================
    // Wave 0 regression tests for Critical C3 (asymmetric money epsilon).
    //
    // The original C3 finding identified asymmetric float thresholds
    // (`+ 0.01` vs `- 0.01` and `0.009`) that left a one-cent dead-band.
    // Wave 2a fixed that with a shared `MONEY_EPSILON = 0.005`. W4e then
    // removed the epsilon entirely — comparisons now go through integer
    // cents (`Cents::round_half_even(value).as_i64()`), so the asymmetry
    // and the dead-band are both structurally impossible.
    // =======================================================================

    #[test]
    fn paying_exactly_one_cent_short_is_not_marked_paid() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            // W4e Step 0: dual-populate (10.00 → 1000).
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-1c-short', '[]', 10.00, 1000, 'pending', 'pending', ?1, ?1)",
                params![now],
            )
            .expect("insert 10.00 order");
        }

        // Pay 9.99 — strictly one cent short of 10.00.
        let payload = serde_json::json!({
            "orderId": "ord-1c-short",
            "method": "cash",
            "amount": 9.99_f64,
        });
        let result = record_payment(&db, &payload).expect("record 9.99 payment");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-1c-short'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "partially_paid",
            "Paying 9.99 against a 10.00 order must NOT be marked 'paid' — asymmetric epsilon bug (Wave 2a C3)."
        );
    }

    #[test]
    fn total_paid_exactly_equals_total_is_paid() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            // W4e Step 0: dual-populate (10.00 → 1000).
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-exact', '[]', 10.00, 1000, 'pending', 'pending', ?1, ?1)",
                params![now],
            )
            .expect("insert exact-total order");
        }

        let payload = serde_json::json!({
            "orderId": "ord-exact",
            "method": "cash",
            "amount": 10.00_f64,
        });
        record_payment(&db, &payload).expect("record exact payment");

        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-exact'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "paid",
            "Exact payment (total_paid == order_total) must be marked 'paid' under both current and symmetric-epsilon regimes."
        );
    }

    #[test]
    fn overpaying_by_sub_half_cent_rounds_to_outstanding_and_is_accepted() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            // W4e Step 0: dual-populate (10.00 → 1000).
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', 'ord-half-cent-over', '[]', 10.00, 1000, 'pending', 'pending', ?1, ?1)",
                params![now],
            )
            .expect("insert overpay order");
        }

        // W4e: under the previous f64 + MONEY_EPSILON regime this test
        // used `10.005` (exactly half a cent over) as the boundary.
        // Integer cents is exact: `Cents::round_half_even(10.005)` is
        // sensitive to IEEE-754 representation drift (10.005 is stored
        // slightly above 10.005, so it rounds up to 1001, NOT down to
        // 1000 as the abstract "ties to even" rule would suggest).
        // Use 10.004 instead — unambiguously below 1000.5 cents,
        // rounds to 1000, comparison `1000 > 1000` is false, accepted.
        // Semantic preserved: sub-half-cent overpayments are absorbed
        // by the rounding boundary.
        let payload = serde_json::json!({
            "orderId": "ord-half-cent-over",
            "method": "cash",
            "amount": 10.004_f64,
        });
        let result = record_payment(&db, &payload);
        assert!(
            result.is_ok(),
            "Sub-half-cent overpayment (rounds to outstanding) must be accepted. Got: {:?}",
            result
        );
    }

    // ----------------------------------------------------------------------
    // Wave 6 C8/H13 — derive_payment_method
    // ----------------------------------------------------------------------

    fn seed_order_with_payments(
        conn: &Connection,
        order_id: &str,
        payments: &[(&str, &str, f64, &str)], // (payment_id, method, amount, status)
    ) {
        // W4e Step 0: dual-populate (10.00 → 1000; payment amount → cents via helper).
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at) VALUES ('EUR', 'b1', ?1, '[]', 10.00, 1000, 'pending', 'pending', datetime('now'), datetime('now'))",
            params![order_id],
        )
        .expect("seed order");
        for (pid, method, amount, status) in payments {
            let amount_cents = Cents::round_half_even(*amount).as_i64();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, sync_status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', datetime('now'), datetime('now'))",
                params![pid, order_id, method, amount, amount_cents, status],
            )
            .expect("seed payment");
        }
    }

    #[test]
    fn local_and_imported_voids_match_master_pending_status_and_due() {
        let mut generations = Vec::new();
        for imported in [false, true] {
            let db = test_db();
            {
                let conn = db.conn.lock().unwrap();
                seed_order_with_payments(
                    &conn,
                    "void-equivalence",
                    &[("void-equivalence-payment", "cash", 10.0, "completed")],
                );
                if imported {
                    crate::sync::sync_remote_payment_into_local_for_test(&conn,&serde_json::json!({"id":"void-canonical","order_id":"void-equivalence","metadata":{"local_payment_id":"void-equivalence-payment"},"payment_method":"cash","amount":10,"currency":"EUR","status":"voided","adjustments":[{"id":"void-equivalence-adjustment","adjustment_type":"void","amount_cents":1000,"currency":"EUR","created_at":"2026-10-20T12:00:00Z"}]})).unwrap();
                }
            }
            if !imported {
                crate::refunds::void_payment_with_adjustment(
                    &db,
                    "void-equivalence-payment",
                    "void",
                    None,
                    None,
                )
                .unwrap();
            }
            let conn = db.conn.lock().unwrap();
            let balance = load_order_payment_balance_snapshot(&conn, "void-equivalence").unwrap();
            assert_eq!((balance.net_paid, balance.outstanding_amount), (0.0, 10.0));
            assert_eq!(stored_payment_status(&conn, "void-equivalence"), "pending");
            assert_eq!(
                derive_payment_method(&conn, "void-equivalence").unwrap(),
                None
            );
            assert!(!ledger_backs_claimed_status(&conn, "void-equivalence", "paid").unwrap());
            generations.push(balance.ledger_generation);
        }
        assert_eq!(generations[0], generations[1]);
    }

    fn open_return_drawer(db: &DbState) {
        configure_current_money_fixture(db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "terminal", "terminal_id", "test-terminal").unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
                currency,opening_amount,opening_amount_cents,opened_at,created_at,updated_at)
             VALUES('return-drawer','configured-payment-cashier','configured-cashier','b1',
                'test-terminal','EUR',100,10000,datetime('now'),datetime('now'),datetime('now'))",
            [],
        )
        .unwrap();
    }

    #[test]
    fn local_and_imported_refunds_match_master_balances_remainders_and_fingerprints() {
        for context in ["manual", "edit_settlement"] {
            for amount in [6.0, 10.0] {
                let mut states = Vec::new();
                for imported in [false, true] {
                    let db = test_db();
                    {
                        let conn = db.conn.lock().unwrap();
                        seed_order_with_payments(
                            &conn,
                            "refund-equivalence",
                            &[("refund-equivalence-payment", "cash", 10.0, "completed")],
                        );
                        if imported {
                            crate::sync::sync_remote_payment_into_local_for_test(&conn,&serde_json::json!({"id":"refund-canonical","order_id":"refund-equivalence","metadata":{"local_payment_id":"refund-equivalence-payment"},"payment_method":"cash","amount":10,"currency":"EUR","status":if amount==10.0 {"refunded"}else{"completed"},"adjustments":[{"id":"refund-equivalence-adjustment","adjustment_type":"refund","adjustment_context":context,"amount_cents":Cents::round_half_even(amount).as_i64(),"currency":"EUR","created_at":"2026-10-20T12:00:00Z"}]})).unwrap();
                        }
                    }
                    if !imported {
                        open_return_drawer(&db);
                        crate::refunds::refund_payment(&db,&serde_json::json!({"paymentId":"refund-equivalence-payment","amount":amount,"reason":"return","refundMethod":"cash","adjustmentContext":context})).unwrap();
                    }
                    let remainder =
                        crate::refunds::get_payment_balance(&db, "refund-equivalence-payment")
                            .unwrap()["balance"]
                            .as_f64()
                            .unwrap();
                    let conn = db.conn.lock().unwrap();
                    let balance =
                        load_order_payment_balance_snapshot(&conn, "refund-equivalence").unwrap();
                    let snapshot =
                        load_order_settlement_snapshot(&conn, "refund-equivalence").unwrap();
                    let status = stored_payment_status(&conn, "refund-equivalence");
                    assert_eq!(
                        (balance.net_paid, balance.outstanding_amount, remainder),
                        (10.0 - amount, amount, 10.0 - amount)
                    );
                    // Ω12: only the label changes. A customer return keeps
                    // the sale paid, an edit settlement refund lowers it, a
                    // full return still reads pending (D4).
                    assert_eq!(
                        status,
                        if amount == 10.0 {
                            "pending"
                        } else if context == "manual" {
                            "paid"
                        } else {
                            "partially_paid"
                        }
                    );
                    assert_eq!(
                        snapshot.completed_payments.len(),
                        if amount == 10.0 { 0 } else { 1 }
                    );
                    states.push((
                        balance.net_paid,
                        balance.outstanding_amount,
                        balance.ledger_generation,
                        status,
                        remainder,
                    ));
                }
                assert_eq!(states[0], states[1], "{context} return {amount}");
            }
        }
    }

    /// Ω12 (22/10/2026): a 10.00 sale paid 10.00 with a 6.00 customer return
    /// read `partially_paid`, and the till offered to collect again. A return
    /// on a receipt that still stands keeps the label paid and raises a stale
    /// `pending` header, local or imported; the money stays net.
    #[test]
    fn a_customer_return_keeps_the_sale_paid_and_raises_a_stale_pending_label() {
        for imported in [false, true] {
            for header in ["paid", "pending"] {
                let db = test_db();
                {
                    let conn = db.conn.lock().unwrap();
                    seed_order_with_payments(
                        &conn,
                        "return-label",
                        &[("return-label-payment", "cash", 10.0, "completed")],
                    );
                    conn.execute(
                        "UPDATE orders SET payment_status = ?1 WHERE id = 'return-label'",
                        params![header],
                    )
                    .unwrap();
                    if imported {
                        // No context on the wire counts as a customer return.
                        crate::sync::sync_remote_payment_into_local_for_test(&conn, &serde_json::json!({"id":"return-label-canonical","order_id":"return-label","metadata":{"local_payment_id":"return-label-payment"},"payment_method":"cash","amount":10,"currency":"EUR","status":"completed","adjustments":[{"id":"return-label-adjustment","adjustment_type":"refund","amount_cents":600,"currency":"EUR","created_at":"2026-10-22T12:00:00Z"}]})).unwrap();
                    }
                }
                if !imported {
                    open_return_drawer(&db);
                    crate::refunds::refund_payment(&db, &serde_json::json!({"paymentId":"return-label-payment","amount":6.0,"reason":"customer return","refundMethod":"cash"})).unwrap();
                }
                let conn = db.conn.lock().unwrap();
                let case = format!("{header} header, imported {imported}");
                assert_eq!(
                    stored_payment_status(&conn, "return-label"),
                    "paid",
                    "{case}"
                );
                let balance = load_order_payment_balance_snapshot(&conn, "return-label").unwrap();
                assert_eq!(
                    (balance.net_paid, balance.outstanding_amount),
                    (4.0, 6.0),
                    "{case}"
                );
                assert_eq!(
                    load_label_covered_cents(&conn, "return-label").unwrap(),
                    1000
                );
                assert!(ledger_backs_claimed_status(&conn, "return-label", "paid").unwrap());
                assert_eq!(
                    settle_order_label_down_to_counted_rows(&conn, "return-label").unwrap(),
                    None,
                    "{case}"
                );
                assert_eq!(
                    enforce_paid_status_requires_ledger_coverage(&conn, "return-label", "now")
                        .unwrap(),
                    PaidStatusGuardOutcome::AlreadyConsistent,
                    "{case}"
                );
            }
        }
    }

    /// Ω12: the label rule is the label's only. An `edit_settlement` refund
    /// still lowers it, a void still empties it, and a gift card return keeps
    /// today's netting (D6).
    #[test]
    fn label_coverage_still_nets_edit_settlement_refunds_and_voids() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "label-scope",
            &[
                ("label-scope-edit", "cash", 5.0, "completed"),
                ("label-scope-return", "card", 5.0, "completed"),
            ],
        );
        conn.execute_batch(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, adjustment_context, created_at, updated_at)
             VALUES ('label-edit-refund', 'label-scope-edit', 'label-scope', 'refund', 2, 200, 'edit', 'edit_settlement', 'now', 'now'),
                    ('label-return', 'label-scope-return', 'label-scope', 'refund', 3, 300, 'return', 'manual', 'now', 'now');",
        )
        .unwrap();
        assert_eq!(load_label_covered_cents(&conn, "label-scope").unwrap(), 800);
        assert_eq!(
            load_label_retained_cents(&conn, "label-scope").unwrap(),
            800
        );
        assert_eq!(
            Cents::round_half_even(load_net_paid_for_order(&conn, "label-scope").unwrap()).as_i64(),
            500
        );
        recompute_order_payment_state(&conn, "label-scope", "now", "label-scope-edit").unwrap();
        assert_eq!(
            stored_payment_status(&conn, "label-scope"),
            "partially_paid"
        );
        conn.execute(
            "UPDATE order_payments SET status = 'voided' WHERE id = 'label-scope-return'",
            [],
        )
        .unwrap();
        assert_eq!(load_label_covered_cents(&conn, "label-scope").unwrap(), 300);
        assert_eq!(ledger_proven_payment_status(1000, 0), "pending");
        assert_eq!(ledger_proven_payment_status(1000, 1000), "paid");
        assert_eq!(ledger_proven_payment_status(1000, 999), "partially_paid");
    }

    /// Ω12 parity with Android (W11, 22/10/2026): a receipt still `completed`
    /// whose customer returns add up to its whole amount (several partial
    /// returns, or an imported adjustment) is a full return. It counts nothing
    /// for the label, which stays `pending` like a void or a full return (D4).
    /// Before: the label ignored every manual refund and read it `paid`.
    #[test]
    fn partial_returns_adding_up_to_the_whole_receipt_leave_the_label_pending() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "returned-in-parts",
            &[("returned-in-parts-payment", "cash", 10.0, "completed")],
        );
        conn.execute(
            "UPDATE orders SET payment_status = 'paid' WHERE id = 'returned-in-parts'",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, adjustment_context, created_at, updated_at)
             VALUES ('return-part-1', 'returned-in-parts-payment', 'returned-in-parts', 'refund', 4, 400, 'return', 'manual', 'now', 'now');",
        )
        .unwrap();
        // One partial return: the sale stays paid, the money is net.
        assert_eq!(
            load_label_covered_cents(&conn, "returned-in-parts").unwrap(),
            1000
        );
        conn.execute_batch(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, adjustment_context, created_at, updated_at)
             VALUES ('return-part-2', 'returned-in-parts-payment', 'returned-in-parts', 'refund', 6, 600, 'return', 'manual', 'now', 'now');",
        )
        .unwrap();
        // The receipt still reads `completed`, but nothing of it is kept.
        assert_eq!(
            load_label_covered_cents(&conn, "returned-in-parts").unwrap(),
            0
        );
        assert_eq!(
            load_label_retained_cents(&conn, "returned-in-parts").unwrap(),
            0
        );
        assert!(!ledger_backs_claimed_status(&conn, "returned-in-parts", "paid").unwrap());
        recompute_order_payment_state(
            &conn,
            "returned-in-parts",
            "now",
            "returned-in-parts-payment",
        )
        .unwrap();
        assert_eq!(stored_payment_status(&conn, "returned-in-parts"), "pending");
        let balance = load_order_payment_balance_snapshot(&conn, "returned-in-parts").unwrap();
        assert_eq!((balance.net_paid, balance.outstanding_amount), (0.0, 10.0));
    }

    #[test]
    fn imported_void_reduces_coverage_and_invalidates_settlement_generation() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "remote-void-order",
            &[("void-receipt", "cash", 10.0, "completed")],
        );
        let before = load_order_payment_balance_snapshot(&conn, "remote-void-order").unwrap();
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,sync_state,imported_remote,created_at,updated_at) VALUES('imported-void','void-receipt','remote-void-order','void',10,1000,'','applied',1,'now','now')",[]).unwrap();
        conn.execute("UPDATE order_payments SET metadata=json_object('canonical_return_status','voided') WHERE id='void-receipt'", []).unwrap();
        let after = load_order_payment_balance_snapshot(&conn, "remote-void-order").unwrap();
        assert_eq!(after.net_paid, 0.0);
        assert_eq!(after.outstanding_amount, 10.0);
        assert_ne!(before.ledger_generation, after.ledger_generation);
    }

    #[test]
    fn canonical_final_return_matches_master_exclusion_with_incomplete_details() {
        for status in ["refunded", "voided"] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            seed_order_with_payments(
                &conn,
                "final-return-order",
                &[("final-receipt", "cash", 10.0, "completed")],
            );
            let before = load_order_payment_balance_snapshot(&conn, "final-return-order").unwrap();
            conn.execute("UPDATE order_payments SET metadata=json_object('canonical_return_status',?1) WHERE id='final-receipt'",[status]).unwrap();
            let after = load_order_payment_balance_snapshot(&conn, "final-return-order").unwrap();
            assert_eq!(after.net_paid, 0.0);
            assert_ne!(before.ledger_generation, after.ledger_generation);
        }
    }

    #[test]
    fn ordinary_return_readers_preserve_master_without_payment_metadata() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE order_payments(id TEXT, order_id TEXT);")
            .unwrap();
        assert_eq!(
            counted_financial_payment_sql(&conn, "op").unwrap(),
            counted_completed_payment_sql("op")
        );
        assert_eq!(canonical_return_status(&conn, "p").unwrap(), None);
        assert_eq!(
            financial_payment_status_sql(&conn, "op").unwrap(),
            "op.status"
        );
        assert_eq!(
            effective_reversed_cents(&conn, "p", "o", "cash", 1000, 600).unwrap(),
            600
        );
    }

    #[test]
    fn derive_payment_method_none_when_no_payments() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(&conn, "ord-dpm-empty", &[]);
        let result = derive_payment_method(&conn, "ord-dpm-empty").unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn derive_payment_method_single_completed_returns_that_method() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "ord-dpm-single",
            &[("p1", "cash", 10.00, "completed")],
        );
        let result = derive_payment_method(&conn, "ord-dpm-single").unwrap();
        assert_eq!(result.as_deref(), Some("cash"));
    }

    #[test]
    fn derive_payment_method_ignores_voided_rows() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "ord-dpm-voided",
            &[
                ("p1", "cash", 10.00, "voided"),
                ("p2", "card", 10.00, "completed"),
            ],
        );
        let result = derive_payment_method(&conn, "ord-dpm-voided").unwrap();
        assert_eq!(
            result.as_deref(),
            Some("card"),
            "voided rows must be ignored; only the single completed row counts"
        );
    }

    #[test]
    fn derive_payment_method_multi_method_returns_split() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "ord-dpm-multi",
            &[
                ("p1", "cash", 5.00, "completed"),
                ("p2", "card", 5.00, "completed"),
            ],
        );
        let result = derive_payment_method(&conn, "ord-dpm-multi").unwrap();
        assert_eq!(result.as_deref(), Some("split"));
    }

    #[test]
    fn derive_payment_method_multi_row_same_method_returns_single_method() {
        // Edit top-ups can produce multiple completed rows using the same
        // method. They should still present as that method, not as a split
        // payment, because no mixed tender was used.
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        seed_order_with_payments(
            &conn,
            "ord-dpm-double-cash",
            &[
                ("p1", "cash", 5.00, "completed"),
                ("p2", "cash", 5.00, "completed"),
            ],
        );
        let result = derive_payment_method(&conn, "ord-dpm-double-cash").unwrap();
        assert_eq!(result.as_deref(), Some("cash"));
    }

    #[test]
    fn collect_outstanding_cash_uses_authoritative_balance_and_returns_post_insert_snapshot() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id,
                    id, items, total_amount, total_amount_cents, status, sync_status,
                    payment_status, created_at, updated_at
                 ) VALUES ('EUR', 'b1',
                    'ord-collect-outstanding', '[]', 42.50, 4250, 'pending', 'pending',
                    'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed unpaid order");
        }

        let result = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-collect-outstanding",
                "method": "cash",
                "amount": 1.00,
                "cashReceived": 50.00,
                "changeGiven": 49.00,
                "collectOutstandingBalance": true,
            }),
        )
        .expect("collect the current outstanding balance");

        assert_eq!(result["success"], true);
        assert_eq!(result["orderId"], "ord-collect-outstanding");
        assert_eq!(result["method"], "cash");
        assert_eq!(result["amount"], 42.50);
        assert_eq!(result["settlement"]["orderTotal"], 42.50);
        assert_eq!(result["settlement"]["netPaid"], 42.50);
        assert_eq!(result["settlement"]["outstandingAmount"], 0.0);
        assert_eq!(
            result["settlement"]["completedPayments"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        let conn = db.conn.lock().unwrap();
        let (amount, cash_received, change_given): (f64, f64, f64) = conn
            .query_row(
                "SELECT amount, cash_received, change_given
                 FROM order_payments
                 WHERE order_id = 'ord-collect-outstanding'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("load recorded tender values");
        assert_eq!((amount, cash_received, change_given), (42.50, 50.00, 7.50));
    }

    #[test]
    fn collect_outstanding_cash_rejects_tender_below_authoritative_balance() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id,
                    id, items, total_amount, total_amount_cents, status, sync_status,
                    payment_status, created_at, updated_at
                 ) VALUES ('EUR', 'b1',
                    'ord-collect-insufficient', '[]', 42.50, 4250, 'pending', 'pending',
                    'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed unpaid order");
        }

        let error = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-collect-insufficient",
                "method": "cash",
                "amount": 1.00,
                "cashReceived": 40.00,
                "collectOutstandingBalance": true,
            }),
        )
        .expect_err("cash tender below the live balance must fail");

        assert_eq!(
            error,
            "Cash received 40.00 is below outstanding balance 42.50"
        );
        let conn = db.conn.lock().unwrap();
        let payment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id = 'ord-collect-insufficient'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payment_count, 0);
    }

    #[test]
    fn collect_outstanding_card_uses_the_authoritative_remaining_partial_balance() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            seed_order_with_payments(
                &conn,
                "ord-collect-partial-card",
                &[("existing-partial", "cash", 4.00, "completed")],
            );
        }

        let result = record_payment(
            &db,
            &serde_json::json!({
                "orderId": "ord-collect-partial-card",
                "method": "card",
                "amount": 6.00,
                "collectOutstandingBalance": true,
            }),
        )
        .expect("collect the remaining partial balance");

        assert_eq!(result["success"], true);
        assert_eq!(result["amount"], 6.00);
        assert_eq!(result["method"], "card");
        assert_eq!(result["settlement"]["netPaid"], 10.00);
        assert_eq!(result["settlement"]["outstandingAmount"], 0.00);
        assert_eq!(
            result["settlement"]["completedPayments"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn authoritative_collection_rolls_back_when_ledger_generation_changed() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id,
                    id, items, total_amount, total_amount_cents, status, sync_status,
                    payment_status, created_at, updated_at
                 ) VALUES ('EUR', 'b1',
                    'ord-collect-generation-change', '[]', 42.50, 4250, 'pending', 'pending',
                    'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed changed-generation order");
        }

        let error = record_payment_with_expected_balance(
            &db,
            &serde_json::json!({
                "orderId": "ord-collect-generation-change",
                "method": "cash",
                "amount": 40.00,
                "cashReceived": 50.00,
                "collectOutstandingBalance": true,
            }),
            Some(OrderPaymentBalanceSnapshot {
                order_total: 40.00,
                net_paid: 0.00,
                outstanding_amount: 40.00,
                completed_payment_count: 0,
                ledger_generation: [0; 32],
            }),
        )
        .expect_err("changed native ledger generation must fail closed");

        assert!(error.contains("Outstanding balance changed during payment collection"));
        let conn = db.conn.lock().unwrap();
        let payment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id = 'ord-collect-generation-change'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payment_count, 0);
    }

    #[test]
    fn balance_snapshot_generation_changes_for_equal_value_ledger_replacement() {
        let db = test_db();
        let first = {
            let conn = db.conn.lock().unwrap();
            seed_order_with_payments(
                &conn,
                "ord-ledger-fingerprint",
                &[("payment-original", "cash", 4.00, "completed")],
            );
            load_order_payment_balance_snapshot(&conn, "ord-ledger-fingerprint")
                .expect("load first ledger generation")
        };
        let second = {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments
                 SET id = 'payment-replacement', updated_at = '2026-08-13T12:00:00Z'
                 WHERE id = 'payment-original'",
                [],
            )
            .expect("replace payment identity without changing balance");
            load_order_payment_balance_snapshot(&conn, "ord-ledger-fingerprint")
                .expect("load replacement ledger generation")
        };

        assert_eq!(first.order_total, second.order_total);
        assert_eq!(first.net_paid, second.net_paid);
        assert_eq!(first.outstanding_amount, second.outstanding_amount);
        assert_eq!(
            first.completed_payment_count,
            second.completed_payment_count
        );
        assert_ne!(first.ledger_generation, second.ledger_generation);
    }

    #[test]
    fn settlement_generation_ignores_sync_only_timestamp_updates() {
        let db = test_db();
        let first = {
            let conn = db.conn.lock().unwrap();
            seed_order_with_payments(
                &conn,
                "ord-ledger-sync-only",
                &[("payment-sync-only", "cash", 4.00, "completed")],
            );
            load_order_payment_balance_snapshot(&conn, "ord-ledger-sync-only")
                .expect("load initial settlement generation")
        };
        let second = {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments
                 SET sync_status = 'synced', updated_at = '2026-08-13T12:00:00Z'
                 WHERE id = 'payment-sync-only'",
                [],
            )
            .expect("apply sync-only metadata update");
            load_order_payment_balance_snapshot(&conn, "ord-ledger-sync-only")
                .expect("load generation after sync-only update")
        };

        assert_eq!(first.ledger_generation, second.ledger_generation);
    }

    #[test]
    fn settlement_snapshot_reports_completed_rows_and_net_refunds_together() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (
                    id, items, total_amount, total_amount_cents, status, sync_status,
                    payment_status, created_at, updated_at
                 ) VALUES (
                    'ord-settlement-snapshot', '[]', 20.00, 2000, 'pending', 'pending',
                    'partially_paid', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed snapshot order");
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, sync_status,
                    created_at, updated_at
                 ) VALUES (
                    'pay-settlement-snapshot', 'ord-settlement-snapshot', 'cash',
                    12.00, 1200, 'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed completed payment");
            conn.execute(
                "INSERT INTO payment_adjustments (
                    id, payment_id, order_id, adjustment_type, amount, amount_cents,
                    reason, created_at, updated_at
                 ) VALUES (
                    'refund-settlement-snapshot', 'pay-settlement-snapshot',
                    'ord-settlement-snapshot', 'refund', 2.00, 200,
                    'test refund', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed refund adjustment");
        }

        let snapshot = get_order_settlement_snapshot(&db, "ord-settlement-snapshot")
            .expect("load atomic settlement snapshot");

        assert_eq!(snapshot["success"], true);
        assert_eq!(snapshot["orderId"], "ord-settlement-snapshot");
        assert_eq!(snapshot["orderTotal"], 20.00);
        assert_eq!(snapshot["netPaid"], 10.00);
        assert_eq!(snapshot["outstandingAmount"], 10.00);
        assert_eq!(
            snapshot["generation"].as_str().map(str::len),
            Some(64),
            "settlement generation is an opaque full SHA-256 token"
        );
        let completed = snapshot["completedPayments"]
            .as_array()
            .expect("completed payment rows");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0]["id"], "pay-settlement-snapshot");
        assert_eq!(completed[0]["method"], "cash");
        assert_eq!(completed[0]["amount"], 12.00);
        assert_eq!(completed[0]["refundedAmount"], 2.00);
        assert_eq!(completed[0]["remainingRefundable"], 10.00);
    }

    /// Minimal `PaymentRecordInput` for a collection test.
    fn collection_input(order_id: &str, method: &str) -> PaymentRecordInput {
        PaymentRecordInput {
            order_id: order_id.to_string(),
            method: method.to_string(),
            amount: 12.0,
            currency: "EUR".to_string(),
            tip_amount: 0.0,
            cash_received: None,
            change_given: None,
            transaction_ref: None,
            idempotency_key: None,
            discount_amount: 0.0,
            payment_origin: "manual".to_string(),
            terminal_device_id: None,
            table_session_id: None,
            seat_number: None,
            requested_staff_id: None,
            requested_staff_shift_id: None,
            table_collector_shift_id: None,
            requested_tip_recipient_role: None,
            requested_tip_recipient_staff_id: None,
            requested_tip_recipient_staff_shift_id: None,
            collected_by: None,
            metadata: None,
            register_card_pending: false,
            items: Vec::new(),
        }
    }

    /// Founder review, 16/09/2026, test 5: «σε όλες τις failure περιπτώσεις
    /// Cash/Card collection να είναι αδύνατη».
    ///
    /// Collectability must come from the platform's disposition, not from
    /// `orders.payment_status`. These orders are deliberately left `pending`
    /// with NO settlement row — exactly the state a failed settlement leaves
    /// behind — and the till must still refuse to take the money.
    #[test]
    fn platform_held_money_cannot_be_collected_as_cash_or_card() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "EUR", true);
        let conn = db.conn.lock().unwrap();

        let insert = |id: &str, metadata: &str| {
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status,
                    payment_status, sync_status, plugin, external_plugin_order_id,
                    ghost_metadata, created_at, updated_at) VALUES ('EUR', 'b1', ?1, '[]', 12.0, 1200, 'in_transit', 'pending', 'pending', 'efood',
                         'ext-1', ?2, datetime('now'), datetime('now'))",
                params![id, metadata],
            )
            .unwrap();
        };

        insert(
            "ord-prepaid-fail",
            r#"{"food_delivery":{"payment_method":"online","prepaid":true}}"#,
        );
        insert(
            "ord-platcod-fail",
            r#"{"food_delivery":{"payment_method":"cash","prepaid":false,"delivery_provider":"platform_delivery"}}"#,
        );
        // Control: a platform order OUR driver carries. That cash really is
        // ours, so collection must still work.
        insert(
            "ord-ourdriver",
            r#"{"food_delivery":{"payment_method":"cash","prepaid":false,"delivery_provider":"vendor_delivery"}}"#,
        );

        for order_id in ["ord-prepaid-fail", "ord-platcod-fail"] {
            for method in ["cash", "card", "CASH", " Card "] {
                let input = collection_input(order_id, method);
                let error =
                    record_payment_in_connection(&conn, &input, &PaymentInsertOptions::local())
                        .expect_err("platform-held money must never be collectible at the till");
                assert!(
                    error.contains(PLATFORM_HELD_COLLECTION_ERROR),
                    "{order_id}/{method}: expected a platform-held refusal, got: {error}"
                );
            }
            // And nothing was written.
            let rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM order_payments WHERE order_id = ?1",
                    params![order_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                rows, 0,
                "{order_id}: a refused collection must write nothing"
            );
        }

        // The settlement itself is `other`, and must NOT be refused — that is
        // the one write that legitimately records this money.
        assert!(
            auto_settle_platform_order(&conn, "ord-prepaid-fail").unwrap(),
            "the guard must not block platform settlement itself"
        );

        // Our own driver's cash still collects normally.
        let input = collection_input("ord-ourdriver", "cash");
        record_payment_in_connection(&conn, &input, &PaymentInsertOptions::local())
            .expect("a platform order our own driver carries is collected by us");
    }

    #[test]
    fn test_platform_settlement_kind_reads_the_order_disposition() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        let insert = |id: &str, plugin: &str, metadata: &str| {
            conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, plugin, external_plugin_order_id, ghost_metadata, created_at, updated_at)
                 VALUES (?1, '[]', 5.9, 590, 'in_transit', 'pending', ?2, 'ext-1', ?3, datetime('now'), datetime('now'))",
                params![id, plugin, metadata],
            )
            .unwrap();
        };

        // COD carried by the platform's own rider: the platform banks it.
        insert(
            "ord-plat-cod",
            "efood",
            r#"{"food_delivery":{"payment_method":"cash","prepaid":false,"delivery_provider":"platform_delivery","short_code":"42"}}"#,
        );
        assert_eq!(
            platform_settlement_kind(&conn, "ord-plat-cod"),
            Some(PlatformSettlementKind::PlatformCollectedCod)
        );

        // Prepaid online platform order.
        insert(
            "ord-plat-online",
            "efood",
            r#"{"food_delivery":{"payment_method":"online","prepaid":true}}"#,
        );
        assert_eq!(
            platform_settlement_kind(&conn, "ord-plat-online"),
            Some(PlatformSettlementKind::PrepaidOnline)
        );

        // COD carried by the STORE's driver: real cash enters the drawer, the
        // operator must collect it — no auto settlement.
        insert(
            "ord-store-cod",
            "efood",
            r#"{"food_delivery":{"payment_method":"cash","prepaid":false,"delivery_provider":"restaurant_delivery"}}"#,
        );
        assert_eq!(platform_settlement_kind(&conn, "ord-store-cod"), None);

        // Non-platform order: metadata never consulted.
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-local', '[]', 5.9, 590, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        assert_eq!(platform_settlement_kind(&conn, "ord-local"), None);
    }

    #[test]
    fn test_platform_settlement_kind_classifies_metadata_only_legacy_rows() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        // Legacy terminals: the realtime ingest read the broadcast's `plugin`
        // field (the server sends `platform`) and pre-v75 databases had no
        // external_plugin_order_id column — platform orders arrived with BOTH
        // identity columns empty. The aggregator metadata alone must classify
        // them, or THE-437 never settles (a live shop, 31/08/2026).
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, ghost_metadata, created_at, updated_at)
             VALUES ('ord-anon-platform', '[]', 12.1, 1210, 'ready', 'pending',
                     '{\"food_delivery\":{\"payment_method\":\"online\",\"prepaid\":true,\"delivery_provider\":\"platform_delivery\"}}',
                     datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        assert_eq!(
            platform_settlement_kind(&conn, "ord-anon-platform"),
            Some(PlatformSettlementKind::PrepaidOnline)
        );

        // Same anonymity, platform-rider COD.
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, ghost_metadata, created_at, updated_at)
             VALUES ('ord-anon-cod', '[]', 8.7, 870, 'ready', 'pending',
                     '{\"food_delivery\":{\"payment_method\":\"cash\",\"prepaid\":false,\"delivery_provider\":\"platform_delivery\"}}',
                     datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        assert_eq!(
            platform_settlement_kind(&conn, "ord-anon-cod"),
            Some(PlatformSettlementKind::PlatformCollectedCod)
        );
    }

    #[test]
    fn platform_settlement_first_delivery_after_country_change_keeps_original_unit_and_owner() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "restaurant", "currency", "USD").unwrap();
        conn.execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,check_in_time,status,currency,created_at,updated_at) VALUES('original-platform-shift','original-staff','b1','t1','cashier','old','closed','CHF','old','old'),('current-platform-shift','current-staff','b1','t1','cashier','now','active','USD','now','now')", []).unwrap();
        conn.execute("INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,currency,opened_at,created_at,updated_at) VALUES('current-platform-drawer','current-platform-shift','current-staff','b1','t1',100,10000,'USD','now','now','now')", []).unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,order_type,payment_status,branch_id,terminal_id,staff_shift_id,staff_id,currency,ghost_metadata,created_at,updated_at) VALUES('original-platform-order','[]',12,1200,'delivered','delivery','pending','b1','t1','original-platform-shift','original-staff','CHF','{\"food_delivery\":{\"payment_method\":\"online\",\"prepaid\":true}}','old','old')", []).unwrap();

        assert!(auto_settle_platform_order(&conn, "original-platform-order").unwrap());
        assert!(!auto_settle_platform_order(&conn, "original-platform-order").unwrap());
        let payment: (String, String, String) = conn.query_row(
            "SELECT method,currency,staff_shift_id FROM order_payments WHERE order_id='original-platform-order'", [],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).unwrap();
        assert_eq!(
            payment,
            (
                "other".into(),
                "CHF".into(),
                "original-platform-shift".into()
            )
        );
        assert_eq!(
            conn.query_row(
                "SELECT staff_shift_id FROM orders WHERE id='original-platform-order'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "original-platform-shift"
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id='original-platform-order'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(conn.query_row("SELECT COALESCE(total_cash_sales_cents,0)+COALESCE(total_card_sales_cents,0) FROM cash_drawer_sessions WHERE id='current-platform-drawer'", [], |row|row.get::<_,i64>(0)).unwrap(), 0);
        let queued: String = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE table_name='payments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&queued).unwrap()["currency"],
            "CHF"
        );
    }

    #[test]
    fn platform_settlement_refuses_unknown_or_conflicting_original_currency() {
        for known_order in [false, true] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,payment_status,branch_id,currency,ghost_metadata,created_at,updated_at) VALUES('uncertain-platform-order','[]',12,1200,'delivered','pending','b1',?1,'{\"food_delivery\":{\"payment_method\":\"online\",\"prepaid\":true}}','old','old')", [known_order.then_some("CHF")]).unwrap();
            if known_order {
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,created_at,updated_at) VALUES('conflicting-platform-payment','uncertain-platform-order','other',1,100,'EUR','completed','old','old')", []).unwrap();
            }
            let error = auto_settle_platform_order(&conn, "uncertain-platform-order").unwrap_err();
            assert_eq!(
                error,
                if known_order {
                    "PAYMENT_CURRENCY_MISMATCH"
                } else {
                    "PAYMENT_CURRENCY_UNAVAILABLE"
                }
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                i64::from(known_order)
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='payments'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
    }

    #[test]
    fn renderer_cannot_claim_platform_settlement_to_bypass_fresh_money_admission() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,payment_status,branch_id,currency,created_at,updated_at) VALUES('ordinary-original-order','[]',12,1200,'completed','pending','b1','CHF','old','old')", []).unwrap();
        }
        let error = record_payment(
            &db,
            &serde_json::json!({
                "orderId":"ordinary-original-order", "method":"other", "amount":12,
                "platformSettlement":true, "platform_settlement":true,
                "transactionRef":"platform_settlement:online:ordinary-original-order",
                "idempotencyKey":"platform-settle-ordinary-original-order",
            }),
        )
        .unwrap_err();
        assert_eq!(error, "ORDER_CURRENCY_MISMATCH");
        let conn = db.conn.lock().unwrap();
        let mut input = collection_input("ordinary-original-order", "other");
        input.currency = "CHF".into();
        assert_eq!(
            record_payment_in_connection(
                &conn,
                &input,
                &PaymentInsertOptions::platform_settlement()
            )
            .unwrap_err(),
            "PLATFORM_SETTLEMENT_IDENTITY_INVALID"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_platform_auto_settlement_books_bank_money_not_drawer_cash() {
        let db = test_db();
        configure_current_money_fixture(&db, "b1", "CHF", false);
        let conn = db.conn.lock().unwrap();

        db::set_setting(&conn, "restaurant", "currency", "CHF").unwrap();
        db::set_setting(&conn, "organization", "currency", "EUR").unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (currency, branch_id, id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at) VALUES ('CHF', 'b1', 'shift-ps', 'staff-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency, id, staff_shift_id, cashier_id, branch_id, terminal_id, opening_amount, opening_amount_cents, opened_at, created_at, updated_at) VALUES ('CHF', 'cd-ps', 'shift-ps', 'staff-1', 'b1', 't1', 100.0, 10000, datetime('now'), datetime('now'), datetime('now'))",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO orders (currency, branch_id, id, items, total_amount, total_amount_cents, status, sync_status, staff_shift_id, plugin, external_plugin_order_id, ghost_metadata, created_at, updated_at) VALUES ('CHF', 'b1', 'ord-ps1', '[]', 25.0, 2500, 'in_transit', 'pending', 'shift-ps', 'efood', 'ext-ps1',
                     '{\"food_delivery\":{\"payment_method\":\"cash\",\"prepaid\":false,\"delivery_provider\":\"platform_delivery\"}}',
                     datetime('now'), datetime('now'))",
            [],
        ).unwrap();

        assert!(auto_settle_platform_order(&conn, "ord-ps1").unwrap());

        // The settlement row: method 'other', tagged as platform COD.
        let (method, tx_ref, amount): (String, String, f64) = conn
            .query_row(
                "SELECT method, COALESCE(transaction_ref, ''), amount FROM order_payments WHERE order_id = 'ord-ps1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(method, "other");
        assert_eq!(tx_ref, "platform_settlement:cod:ord-ps1");
        assert!((amount - 25.0).abs() < 0.001);

        assert_eq!(
            crate::fiscal::payload_builder::resolve_order_payment_currency(&conn, "ord-ps1")
                .unwrap()
                .as_deref(),
            Some("CHF")
        );

        // The order is settled.
        let payment_status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'ord-ps1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payment_status, "paid");

        // The drawer never expects this money.
        let cash_sales: f64 = conn
            .query_row(
                "SELECT COALESCE(total_cash_sales, 0) FROM cash_drawer_sessions WHERE id = 'cd-ps'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cash_sales, 0.0);

        // Fully settled: a second delivered/completed transition is a no-op.
        assert!(!auto_settle_platform_order(&conn, "ord-ps1").unwrap());
    }

    const PAYMENT_COVERAGE_VECTORS: &str =
        include_str!("../../../shared/platforms/__fixtures__/payment-coverage-vectors.json");

    /// The shared "paid" vectors (connectivity plan Σ3, 21/10/2026) through
    /// [`recompute_order_payment_state`]: each neutral case stored as this till
    /// stores it (`orders`, `order_payments`, refund `payment_adjustments`),
    /// then the label the ledger proves. The server, Android and the shared
    /// rule run the same file. `desktopExpected` pins where the desktop answers
    /// differently today (decision A2: a zero total without money is
    /// `pending` here, `paid` in the shared rule). Deciding A2 for `paid`
    /// means dropping those `desktopExpected` lines and giving
    /// `recompute_order_payment_state` a zero-total branch.
    #[test]
    fn payment_coverage_vectors_pin_recompute_order_payment_state() {
        let vectors: Value = serde_json::from_str(PAYMENT_COVERAGE_VECTORS)
            .expect("parse shared payment coverage vectors");
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let cents = |value: &Value, key: &str| value.get(key).and_then(Value::as_i64).unwrap_or(0);
        let text =
            |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let json_text = |value: &Value, key: &str| {
            value
                .get(key)
                .filter(|inner| !inner.is_null())
                .map(Value::to_string)
        };
        let mut ran = 0;
        for (index, case) in vectors["cases"]
            .as_array()
            .expect("vector cases")
            .iter()
            .enumerate()
        {
            let name = case["name"].as_str().expect("vector name");
            if case.pointer("/notStorableOn/desktop").is_some() {
                continue;
            }
            let order = &case["input"]["order"];
            let order_id = format!("vector-order-{index}");
            let total = cents(order, "totalCents");
            let tip = cents(order, "tipCents");
            conn.execute(
                "INSERT INTO orders(id,items,total_amount,total_amount_cents,tip_amount,tip_amount_cents,status,order_type,payment_status,sync_status,branch_id,currency,plugin,external_plugin_order_id,ghost_metadata,created_at,updated_at)
                 VALUES (?1,'[]',?2,?3,?4,?5,'completed','takeaway','pending','pending','b1','EUR',?6,?7,?8,'now','now')",
                params![
                    order_id,
                    Cents::new(total).to_f64_dp2(),
                    total,
                    Cents::new(tip).to_f64_dp2(),
                    tip,
                    text(order, "platform"),
                    text(order, "externalPlatformOrderId"),
                    json_text(order, "ghostMetadata"),
                ],
            )
            .unwrap_or_else(|error| panic!("vector {name}: insert order: {error}"));
            for payment in case["input"]["payments"]
                .as_array()
                .expect("vector payments")
            {
                let payment_id = format!(
                    "{order_id}-{}",
                    payment["id"].as_str().expect("vector payment id")
                );
                let amount = cents(payment, "amountCents");
                let payment_tip = cents(payment, "tipCents");
                conn.execute(
                    "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,currency,status,transaction_ref,idempotency_key,metadata,created_at,updated_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,'EUR',?8,?9,?10,?11,'now','now')",
                    params![
                        payment_id,
                        order_id,
                        payment["method"].as_str().expect("vector payment method"),
                        Cents::new(amount).to_f64_dp2(),
                        amount,
                        Cents::new(payment_tip).to_f64_dp2(),
                        payment_tip,
                        payment["status"].as_str().expect("vector payment status"),
                        text(payment, "transactionRef"),
                        text(payment, "idempotencyKey"),
                        json_text(payment, "metadata"),
                    ],
                )
                .unwrap_or_else(|error| panic!("vector {name}: insert payment: {error}"));
                let refunded = cents(payment, "refundedCents");
                if refunded > 0 {
                    conn.execute(
                        "INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,adjustment_context,amount,amount_cents,reason,created_at,updated_at)
                         VALUES (?1,?2,?3,'refund',?4,?5,?6,'payment coverage vector','now','now')",
                        params![
                            format!("{payment_id}-refund"),
                            payment_id,
                            order_id,
                            // A refund without a context reads as a customer
                            // return, like a legacy row (NOT NULL here).
                            text(payment, "refundContext").unwrap_or_else(|| "manual".to_string()),
                            Cents::new(refunded).to_f64_dp2(),
                            refunded,
                        ],
                    )
                    .unwrap_or_else(|error| panic!("vector {name}: insert refund: {error}"));
                }
            }

            recompute_order_payment_state(&conn, &order_id, "now", "vector-recompute")
                .unwrap_or_else(|error| panic!("vector {name}: recompute: {error}"));

            let expected = case
                .get("desktopExpected")
                .and_then(Value::as_str)
                .or_else(|| case["expected"].as_str())
                .expect("vector expected status");
            assert_eq!(
                stored_payment_status(&conn, &order_id),
                expected,
                "vector {name}"
            );
            ran += 1;
        }
        assert!(
            ran >= 12,
            "only {ran} payment coverage vectors ran on the desktop"
        );
    }
}
