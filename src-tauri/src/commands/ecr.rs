use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{hash_map::DefaultHasher, HashSet};
use std::hash::{Hash, Hasher};
use std::time::Duration;
use tauri::{Emitter, Manager};
use tracing::{info, warn};

use crate::database_lock::run_blocking_command;
use crate::{db, device_admission, ecr, payload_arg0_as_string, value_str};

/// A direct EFT sale whose exact card payment is not in the ledger.
/// Legacy rows are held too, but only a pre-dispatch v89 original can be
/// offered for in-app recovery without guessing what the terminal did.
///
/// The SALE is represented by its one exact card row in ANY status (schema
/// 91, 30/09/2026): completed, set aside for review (`duplicate_review`), or
/// voided/refunded later, that row records this money, and booking the SALE
/// again would count it twice. A SALE a manager recorded as given back to the
/// customer (`receiptData.returnedToCustomer`, `unsaved_payments`) is settled
/// and never booked.
#[derive(Clone, Debug)]
pub(crate) struct UnresolvedDirectSale {
    pub id: String,
    pub device_id: String,
    pub amount_cents: i64,
    pub currency: String,
    pub status: String,
    pub terminal_reference: Option<String>,
    pub authorization_code: Option<String>,
    pub card_type: Option<String>,
    pub card_last_four: Option<String>,
    pub recoverable_original: bool,
    pub tip_allocation: Value,
    pub table_session_id: Option<String>,
    pub table_allocation: Value,
}

pub(crate) fn unresolved_direct_sales(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<Vec<UnresolvedDirectSale>, String> {
    let aliases: (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT supabase_id, client_request_id FROM orders WHERE id = ?1",
            [order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| format!("read direct-sale order aliases: {error}"))?;
    let mut stmt = conn
        .prepare(
            "SELECT id, device_id, amount, currency, status, terminal_reference,
                    authorization_code, card_type, card_last_four, receipt_data
             FROM ecr_transactions
             WHERE LOWER(TRIM(transaction_type)) = 'sale'
               AND (order_id = ?1 OR order_id = ?2 OR order_id = ?3)
               AND LOWER(TRIM(status)) <> 'declined'
               AND (CASE WHEN json_valid(receipt_data)
                         THEN json_extract(receipt_data, '$.returnedToCustomer') END) IS NULL
             ORDER BY created_at ASC, id ASC",
        )
        .map_err(|error| format!("prepare direct-sale admission: {error}"))?;
    let rows = stmt
        .query_map(rusqlite::params![order_id, aliases.0, aliases.1], |row| {
            let receipt_data: Option<String> = row.get(9)?;
            let receipt = receipt_data
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or_default();
            let marker = receipt["directSaleAdmissionVersion"].as_i64() == Some(1);
            Ok(UnresolvedDirectSale {
                id: row.get(0)?,
                device_id: row.get(1)?,
                amount_cents: row.get(2)?,
                currency: row.get(3)?,
                status: row.get(4)?,
                terminal_reference: row.get(5)?,
                authorization_code: row.get(6)?,
                card_type: row.get(7)?,
                card_last_four: row.get(8)?,
                recoverable_original: marker
                    && (receipt["tableSessionId"].is_null()
                        || (receipt["tableAllocation"]["items"].is_array()
                            && receipt["tableAllocation"].get("seatNumber").is_some())),
                table_allocation: receipt["tableAllocation"].clone(),
                tip_allocation: receipt["tipAllocation"].clone(),
                table_session_id: receipt["tableSessionId"].as_str().map(str::to_owned),
            })
        })
        .map_err(|error| format!("query direct-sale admission: {error}"))?;
    let mut unresolved = Vec::new();
    for row in rows {
        let sale = row.map_err(|error| format!("read direct-sale admission: {error}"))?;
        let represented: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments
                 WHERE order_id = ?1
                   AND LOWER(TRIM(method)) = 'card'
                   AND transaction_ref = ?2 AND amount_cents = ?3
                   AND UPPER(TRIM(currency)) = UPPER(TRIM(?4))
                   AND LOWER(TRIM(payment_origin)) = 'terminal'
                   AND (terminal_device_id IS NULL OR terminal_device_id = ?5)",
                rusqlite::params![
                    order_id,
                    sale.id,
                    sale.amount_cents,
                    sale.currency,
                    sale.device_id
                ],
                |row| row.get(0),
            )
            .map_err(|error| format!("match direct SALE to completed card payment: {error}"))?;
        if represented != 1 {
            unresolved.push(sale);
        }
    }
    Ok(unresolved)
}

pub(crate) fn direct_sale_admission(
    conn: &rusqlite::Connection,
    order_id: &str,
    original: Option<&crate::payments::PaymentRecordInput>,
) -> Result<(), String> {
    if original.is_none() {
        if crate::payments::ecommerce_holds_payment(conn, order_id)? {
            return Err(
                "ECOMMERCE_EXTERNAL_PAYMENT_REQUIRED: payment is handled in the online store"
                    .into(),
            );
        }
        // Hotel simulation #48 (28/11/2026): a room charge whose outcome this till did not know
        // refused every cash and card payment here (while Android took them), which a till must
        // never do (repo-core: never stop a till from taking a payment). The server owns the
        // outcome (folio_charge_order records it on the order). Only an order the folio is known
        // to hold takes no till money, as on the server (ORDINARY_PAYMENT_ROOM_CHARGED); the
        // platform cash auto-assignment relies on this.
        let folio_holds_order: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orders WHERE id = ?1
               AND json_valid(ghost_metadata)
               AND json_type(ghost_metadata, '$.room_charge.currency') = 'text'
               AND json_type(ghost_metadata, '$.room_charge.applied') = 'true')",
                [order_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("read room charge admission: {error}"))?;
        if folio_holds_order {
            return Err("FOLIO_CHARGE_RECONCILIATION_REQUIRED".to_string());
        }
    }
    let sales = unresolved_direct_sales(conn, order_id)?;
    if sales.is_empty() {
        return Ok(());
    }
    if let ([sale], Some(input)) = (sales.as_slice(), original) {
        let cents = crate::money::Cents::round_half_even(input.amount).as_i64();
        if sale.recoverable_original
            && sale.status.eq_ignore_ascii_case("approved")
            && (sale.table_session_id.is_none()
                || (input.table_session_id == sale.table_session_id
                    && input.table_allocation() == sale.table_allocation
                    && sale.tip_allocation["tipAmount"].as_f64() == Some(input.tip_amount)
                    && sale.tip_allocation["tipRecipientStaffShiftId"].as_str()
                        == input.table_collector_shift_id.as_deref()))
            && input.method == "card"
            && input.payment_origin == "terminal"
            && input.transaction_ref.as_deref() == Some(sale.id.as_str())
            && cents == sale.amount_cents
            && input.currency.eq_ignore_ascii_case(&sale.currency)
            && input.terminal_device_id.as_deref() == Some(sale.device_id.as_str())
        {
            return Ok(());
        }
    }
    Err("An earlier direct card SALE is not represented by its exact completed payment; reconcile it before collecting more money".to_string())
}

pub(crate) fn direct_sale_projection(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<serde_json::Value, String> {
    let sales = unresolved_direct_sales(conn, order_id)?;
    Ok(match sales.as_slice() {
        [] => serde_json::Value::Null,
        [sale] if sale.recoverable_original && sale.status.eq_ignore_ascii_case("approved") => {
            serde_json::json!({
                "recoverable": true, "id": sale.id, "deviceId": sale.device_id,
                "tipAllocation": sale.tip_allocation, "tableSessionId": sale.table_session_id,
                "tableAllocation": sale.table_allocation,
                "amount": sale.amount_cents as f64 / 100.0, "amountCents": sale.amount_cents,
                "currency": sale.currency, "status": sale.status,
                "terminalReference": sale.terminal_reference,
                "authorizationCode": sale.authorization_code,
                "cardType": sale.card_type, "cardLastFour": sale.card_last_four,
            })
        }
        _ => serde_json::json!({ "recoverable": false, "requiresReconciliation": true }),
    })
}

/// The direct SALEs of a new-order checkout (founder 01/11/2026, «Τίποτα»): a split from the menu has no order
/// until its first portion is paid, so that portion's card SALE is bound to the checkout id, which the order then
/// carries as its `client_request_id`. Once the order exists, its own unresolved SALEs (through that alias) are
/// the answer. Before, every SALE of the checkout that is not declined or given back is unresolved: nothing can
/// represent it yet.
pub(crate) fn unresolved_checkout_direct_sales(
    conn: &rusqlite::Connection,
    checkout_request_id: &str,
) -> Result<Vec<UnresolvedDirectSale>, String> {
    let order_id: Option<String> = conn
        .query_row(
            "SELECT id FROM orders WHERE client_request_id = ?1 LIMIT 1",
            [checkout_request_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("read the order of a checkout: {error}"))?;
    if let Some(order_id) = order_id {
        return unresolved_direct_sales(conn, &order_id);
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, device_id, amount, currency, status, terminal_reference,
                    authorization_code, card_type, card_last_four, receipt_data
             FROM ecr_transactions
             WHERE LOWER(TRIM(transaction_type)) = 'sale'
               AND order_id = ?1
               AND LOWER(TRIM(status)) <> 'declined'
               AND (CASE WHEN json_valid(receipt_data)
                         THEN json_extract(receipt_data, '$.returnedToCustomer') END) IS NULL
             ORDER BY created_at ASC, id ASC",
        )
        .map_err(|error| format!("prepare checkout direct-sale read: {error}"))?;
    let rows = stmt
        .query_map([checkout_request_id], |row| {
            let receipt_data: Option<String> = row.get(9)?;
            let receipt = receipt_data
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or_default();
            let marker = receipt["directSaleAdmissionVersion"].as_i64() == Some(1);
            Ok(UnresolvedDirectSale {
                id: row.get(0)?,
                device_id: row.get(1)?,
                amount_cents: row.get(2)?,
                currency: row.get(3)?,
                status: row.get(4)?,
                terminal_reference: row.get(5)?,
                authorization_code: row.get(6)?,
                card_type: row.get(7)?,
                card_last_four: row.get(8)?,
                recoverable_original: marker,
                table_allocation: Value::Null,
                tip_allocation: receipt["tipAllocation"].clone(),
                table_session_id: receipt["tableSessionId"].as_str().map(str::to_owned),
            })
        })
        .map_err(|error| format!("query checkout direct sales: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read checkout direct sale: {error}"))
}

/// The unresolved SALEs a split reserved for this checkout (`reserve_checkout_direct_sale`). With no order yet, only
/// that reservation writes the versioned direct-sale marker under a checkout id; a card attempt of the ordinary
/// checkout (no marker) keeps its own recovery (unsaved payments, the checkout inspection), never this one.
pub(crate) fn reserved_checkout_direct_sales(
    conn: &rusqlite::Connection,
    checkout_request_id: &str,
) -> Result<Vec<UnresolvedDirectSale>, String> {
    Ok(unresolved_checkout_direct_sales(conn, checkout_request_id)?
        .into_iter()
        .filter(|sale| sale.recoverable_original)
        .collect())
}

/// What a split on a cart shows for its checkout's SALE: nothing, the one approved original to record (never to
/// charge again), or a SALE whose outcome is not known yet (no new SALE and no back-out until it is reconciled).
pub(crate) fn checkout_direct_sale_projection(
    conn: &rusqlite::Connection,
    checkout_request_id: &str,
) -> Result<serde_json::Value, String> {
    let sales = reserved_checkout_direct_sales(conn, checkout_request_id)?;
    Ok(match sales.as_slice() {
        [] => serde_json::Value::Null,
        [sale] if sale.recoverable_original && sale.status.eq_ignore_ascii_case("approved") => {
            serde_json::json!({
                "recoverable": true, "id": sale.id, "deviceId": sale.device_id,
                "tipAllocation": sale.tip_allocation, "tableSessionId": sale.table_session_id,
                "amount": sale.amount_cents as f64 / 100.0, "amountCents": sale.amount_cents,
                "currency": sale.currency, "status": sale.status,
                "terminalReference": sale.terminal_reference,
                "authorizationCode": sale.authorization_code,
                "cardType": sale.card_type, "cardLastFour": sale.card_last_four,
            })
        }
        sales => serde_json::json!({
            "recoverable": false,
            "requiresReconciliation": true,
            "amountCents": sales.iter().map(|sale| sale.amount_cents).sum::<i64>(),
            "currency": sales.first().map(|sale| sale.currency.clone()),
            "status": sales.first().map(|sale| sale.status.clone()),
        }),
    })
}

/// Reserves a checkout's SALE durably before the terminal can move money, in one short `BEGIN IMMEDIATE`. Refused
/// while the checkout already has its order (the card is then charged on that order), a charged payment held as
/// not saved, or a SALE in flight, approved and not recorded, or unknown: never a second charge, across restarts.
fn reserve_checkout_direct_sale(
    db: &db::DbState,
    attempt: &serde_json::Value,
    checkout_request_id: &str,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    db::with_full_sync(&conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| format!("begin checkout direct-sale reservation: {error}"))?;
        let reserved = (|| {
            let has_order: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orders WHERE client_request_id = ?1)",
                    [checkout_request_id],
                    |row| row.get(0),
                )
                .map_err(|error| format!("read the order of a checkout: {error}"))?;
            if has_order {
                return Err("CHECKOUT_ORDER_EXISTS: this checkout's order is saved; take the card on that order".to_string());
            }
            if !crate::unsaved_payments::list(conn, Some(checkout_request_id))?.is_empty() {
                return Err(
                    crate::unsaved_payments::PAYMENT_NOT_SAVED_PENDING_ERROR_CODE.to_string(),
                );
            }
            if !unresolved_checkout_direct_sales(conn, checkout_request_id)?.is_empty() {
                return Err("CHECKOUT_DIRECT_SALE_UNRESOLVED: an earlier card SALE of this checkout must be recorded or reconciled first".to_string());
            }
            db::ecr_insert_transaction(conn, attempt)
        })();
        match reserved {
            Ok(()) => conn
                .execute_batch("COMMIT")
                .map_err(|error| format!("commit checkout direct-sale reservation: {error}")),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
}

/// The checkout counterpart of [`dispatch_after_durable_direct_sale`]: reserve and commit, then the device I/O with
/// no writer held. The outcome is recorded afterwards in its own short transaction.
async fn dispatch_after_durable_checkout_sale<T, Dispatch, Future>(
    db: &db::DbState,
    attempt: &serde_json::Value,
    checkout_request_id: &str,
    dispatch: Dispatch,
) -> Result<T, String>
where
    Dispatch: FnOnce() -> Future,
    Future: std::future::Future<Output = T>,
{
    reserve_checkout_direct_sale(db, attempt, checkout_request_id)?;
    Ok(dispatch().await)
}

fn reserve_direct_sale(
    db: &db::DbState,
    attempt: &serde_json::Value,
    order_id: Option<&str>,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    let mut bound_attempt = attempt.clone();
    db::with_full_sync(&conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| format!("begin direct-sale reservation: {error}"))?;
        let reserved = (|| {
            if let Some(order_id) = order_id {
                direct_sale_admission(conn, order_id, None)?;
                crate::unsaved_payments::refuse_new_collection_while_manual_receipt(
                    conn, order_id,
                )?;
                let unresolved_gift: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM gift_card_redemption_attempts
                     WHERE local_order_id = ?1 AND status IN ('pending', 'remote_applied')",
                        [order_id],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("inspect gift debit before direct SALE: {error}"))?;
                if unresolved_gift != 0 {
                    return Err(
                        "An earlier gift card debit must be reconciled before a direct card SALE"
                            .to_string(),
                    );
                }
                let requested_cents = attempt
                    .get("amount")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or("Direct SALE has no exact amount")?;
                let balance = crate::payments::load_order_payment_balance_snapshot(conn, order_id)?;
                let remaining_cents =
                    crate::money::Cents::round_half_even(balance.outstanding_amount).as_i64();
                // A table tip is on top of the check. Only its principal uses the balance.
                let outside_tip = if attempt["receiptData"]["tableSessionId"].is_string() {
                    let tip = attempt["receiptData"]["tipAllocation"]["tipAmount"]
                        .as_f64()
                        .unwrap_or_default();
                    let capacity = crate::payments::load_order_tip_capacity_cents(conn, order_id)?;
                    (crate::money::Cents::round_half_even(tip).as_i64() - capacity).max(0)
                } else {
                    0
                };
                if requested_cents <= outside_tip || requested_cents - outside_tip > remaining_cents
                {
                    return Err("The order balance changed before the direct card SALE".to_string());
                }
                if attempt["receiptData"]["requestReference"].as_str()
                    == Some(format!("{order_id}:single-payment").as_str())
                    && attempt["receiptData"]["tipAllocation"].is_null()
                {
                    let tip = crate::payments::load_order_tip_capacity_cents(conn, order_id)?;
                    bound_attempt["receiptData"]["tipAllocation"] =
                        serde_json::json!({"tipAmount":tip.min(requested_cents) as f64/100.0});
                }
                let outstanding_prefix = format!("{order_id}:collect-outstanding:");
                let prior_fiscal: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM ecr_transactions et
                         WHERE et.transaction_type = 'fiscal_receipt'
                           AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                           AND substr(et.order_id, 1, length(?1)) = ?1
                           AND NOT EXISTS (
                             SELECT 1 FROM order_payments p
                             WHERE p.order_id = ?2 AND p.status = 'completed'
                               AND p.transaction_ref = et.id AND p.idempotency_key = et.id
                           )",
                        rusqlite::params![outstanding_prefix, order_id],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("inspect prior fiscal collection: {error}"))?;
                if prior_fiscal != 0 {
                    return Err("An earlier fiscal collection needs reconciliation before a direct card SALE".to_string());
                }
            }
            db::ecr_insert_transaction(conn, &bound_attempt)
        })();
        match reserved {
            Ok(()) => conn
                .execute_batch("COMMIT")
                .map_err(|error| format!("commit direct-sale reservation: {error}")),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
}

async fn dispatch_after_durable_direct_sale<T, Dispatch, Future>(
    db: &db::DbState,
    attempt: &serde_json::Value,
    order_id: Option<&str>,
    dispatch: Dispatch,
) -> Result<T, String>
where
    Dispatch: FnOnce() -> Future,
    Future: std::future::Future<Output = T>,
{
    reserve_direct_sale(db, attempt, order_id)?;
    Ok(dispatch().await)
}

fn persist_direct_sale_outcome(
    db: &db::DbState,
    attempt_id: &str,
    status: &str,
    response: Option<&ecr::protocol::TransactionResponse>,
    error_message: Option<&str>,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    db::with_full_sync(&conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| format!("begin direct-sale outcome: {error}"))?;
        let stored = conn
            .execute(
                "UPDATE ecr_transactions SET status = ?2,
                    authorization_code = ?3, terminal_reference = ?4,
                    card_type = ?5, card_last_four = ?6, entry_method = ?7,
                    error_message = ?8, raw_response = ?9, completed_at = ?10
                 WHERE id = ?1 AND transaction_type = 'sale' AND status = 'processing'",
                rusqlite::params![
                    attempt_id,
                    status,
                    response.and_then(|r| r.authorization_code.as_deref()),
                    response.and_then(|r| r.terminal_reference.as_deref()),
                    response.and_then(|r| r.card_type.as_deref()),
                    response.and_then(|r| r.card_last_four.as_deref()),
                    response.and_then(|r| r.entry_method.as_deref()),
                    error_message.or_else(|| response.and_then(|r| r.error_message.as_deref())),
                    response
                        .and_then(|r| r.raw_response.as_ref())
                        .map(serde_json::Value::to_string),
                    chrono::Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|error| format!("persist direct-sale outcome: {error}"));
        match stored {
            Ok(1) => conn
                .execute_batch("COMMIT")
                .map_err(|error| format!("commit direct-sale outcome: {error}")),
            Ok(_) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err("The reserved direct SALE changed before its outcome was saved".to_string())
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct EcrDiscoverCompatPayload {
    #[serde(default, alias = "connection_types", alias = "connectionTypes")]
    types: Vec<String>,
    #[serde(default, alias = "connection_type", alias = "connectionType")]
    connection_type: Option<String>,
    #[serde(default, alias = "timeout_ms", alias = "timeoutMs")]
    timeout: Option<u64>,
}

#[derive(Debug)]
struct EcrUpdateCompatPayload {
    device_id: String,
    updates: serde_json::Value,
}

#[derive(Debug)]
struct AmountOptionsCompatPayload {
    amount: f64,
    options: serde_json::Value,
}

#[derive(Debug)]
struct VoidTransactionCompatPayload {
    transaction_id: String,
    device_id: Option<String>,
}

const DEFAULT_DISCOVERY_TYPES: [&str; 3] = ["serial_usb", "network", "bluetooth"];
const DEFAULT_SERIAL_BAUD_RATE: u32 = 9600;
const DEFAULT_NETWORK_DISCOVERY_TIMEOUT_MS: u64 = 180;
const BLUETOOTH_DISCOVERY_ONLY_WARNING_KEY: &str = "ecr.discovery.warnings.bluetoothDiscoveryOnly";
const BLUETOOTH_WINDOWS_ONLY_WARNING_KEY: &str = "ecr.discovery.warnings.bluetoothWindowsOnly";
const NETWORK_WINDOWS_ONLY_WARNING_KEY: &str = "ecr.discovery.warnings.networkWindowsOnly";
const BLUETOOTH_UNSUPPORTED_REASON_KEY: &str = "ecr.discovery.unsupportedBluetooth";
const NETWORK_DISCOVERY_PORTS: [u16; 2] = [20007, 10009];

#[derive(Default, Clone)]
struct ConfiguredEcrLookup {
    names: HashSet<String>,
    addresses: HashSet<String>,
}

fn value_to_string(value: serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn value_to_f64(value: serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_to_u64(value: serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn value_ref_to_u16(value: &serde_json::Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|parsed| u16::try_from(parsed).ok())
        .or_else(|| {
            value
                .as_str()
                .and_then(|parsed| parsed.trim().parse::<u16>().ok())
        })
}

fn normalize_lookup_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    Some(trimmed.to_ascii_lowercase())
}

fn format_mac_address(hex12: &str) -> String {
    let upper = hex12.to_ascii_uppercase();
    let parts: Vec<String> = upper
        .chars()
        .collect::<Vec<char>>()
        .chunks(2)
        .map(|chunk| chunk.iter().collect::<String>())
        .collect();
    parts.join(":")
}

fn extract_mac_from_instance_id(instance_id: &str) -> Option<String> {
    let upper = instance_id.to_ascii_uppercase();
    if let Some(start) = upper.find("DEV_") {
        let candidate = upper.get(start + 4..start + 16)?;
        if candidate.len() == 12 && candidate.chars().all(|value| value.is_ascii_hexdigit()) {
            return Some(format_mac_address(candidate));
        }
    }

    if upper.contains("BTH") {
        for token in upper.split(|value: char| !value.is_ascii_hexdigit()) {
            if token.len() == 12 && token.chars().all(|value| value.is_ascii_hexdigit()) {
                return Some(format_mac_address(token));
            }
        }
    }

    None
}

fn stable_bt_fallback_address(instance_id: &str, name: &str) -> String {
    let seed = if !instance_id.trim().is_empty() {
        instance_id
    } else if !name.trim().is_empty() {
        name
    } else {
        "unknown"
    };

    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    format!("bt-instance-{:016x}", hasher.finish())
}

fn normalize_address_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(mac) = extract_mac_from_instance_id(trimmed) {
        return Some(mac.to_ascii_lowercase());
    }

    Some(trimmed.to_ascii_lowercase())
}

fn normalize_mac_address(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let hex_only: String = trimmed.chars().filter(|c| c.is_ascii_hexdigit()).collect();

    if hex_only.len() == 12
        && hex_only.len()
            == trimmed
                .chars()
                .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
                .count()
    {
        return Some(hex_only.to_ascii_lowercase());
    }

    None
}

fn connection_detail_string(
    connection_details: &serde_json::Value,
    keys: &[&str],
) -> Option<String> {
    for key in keys {
        let Some(value) = connection_details.get(*key) else {
            continue;
        };
        if let Some(text) = value.as_str() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }

        if value.is_number() {
            return Some(value.to_string());
        }
    }

    None
}

fn connection_detail_u16(connection_details: &serde_json::Value, keys: &[&str]) -> Option<u16> {
    for key in keys {
        let Some(value) = connection_details.get(*key) else {
            continue;
        };
        if let Some(parsed) = value_ref_to_u16(value) {
            return Some(parsed);
        }
    }

    None
}

fn normalize_discovery_type(value: &str) -> Option<&'static str> {
    let normalized = value
        .trim()
        .to_ascii_lowercase()
        .replace(['-', ' ', '/'], "_");

    match normalized.as_str() {
        "serial_usb" | "serial" | "usb" | "usb_serial" => Some("serial_usb"),
        "bluetooth" | "bt" => Some("bluetooth"),
        "network" | "tcp" | "lan" => Some("network"),
        _ => None,
    }
}

fn resolve_requested_discovery_types(types: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut requested = Vec::new();

    for value in types {
        if let Some(normalized) = normalize_discovery_type(&value) {
            if seen.insert(normalized.to_string()) {
                requested.push(normalized.to_string());
            }
        }
    }

    if requested.is_empty() {
        DEFAULT_DISCOVERY_TYPES
            .iter()
            .map(|value| (*value).to_string())
            .collect()
    } else {
        requested
    }
}

fn build_discovery_warning_keys(requested_types: &[String]) -> Vec<String> {
    let mut warnings = Vec::new();

    if requested_types.iter().any(|value| value == "bluetooth") {
        if cfg!(target_os = "windows") {
            warnings.push(BLUETOOTH_DISCOVERY_ONLY_WARNING_KEY.to_string());
        } else {
            warnings.push(BLUETOOTH_WINDOWS_ONLY_WARNING_KEY.to_string());
        }
    }

    if !cfg!(target_os = "windows") && requested_types.iter().any(|value| value == "network") {
        warnings.push(NETWORK_WINDOWS_ONLY_WARNING_KEY.to_string());
    }

    warnings
}

fn configured_ecr_lookup_from_devices(devices: &[serde_json::Value]) -> ConfiguredEcrLookup {
    let mut lookup = ConfiguredEcrLookup::default();

    for device in devices {
        if let Some(name) = value_str(device, &["name", "terminalName", "terminal_name"]) {
            if let Some(token) = normalize_lookup_token(&name) {
                lookup.names.insert(token);
            }
        }

        let connection_details = device
            .get("connectionDetails")
            .or_else(|| device.get("connection_details"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        for key in [
            "port",
            "serialPort",
            "portName",
            "comPort",
            "path",
            "address",
            "ip",
            "host",
            "hostname",
            "macAddress",
            "mac_address",
        ] {
            if let Some(value) = connection_detail_string(&connection_details, &[key]) {
                if let Some(token) = normalize_address_token(&value) {
                    lookup.addresses.insert(token);
                }
            }
        }

        let connection_type = value_str(device, &["connectionType", "connection_type"])
            .unwrap_or_default()
            .to_ascii_lowercase();
        if connection_type == "network" {
            if let (Some(ip), Some(port)) = (
                connection_detail_string(&connection_details, &["ip", "host", "hostname"]),
                connection_detail_u16(&connection_details, &["port", "tcpPort", "tcp_port"]),
            ) {
                if let Some(token) = normalize_address_token(&format!("{ip}:{port}")) {
                    lookup.addresses.insert(token);
                }
            }
        }
    }

    lookup
}

fn is_configured_terminal(configured: &ConfiguredEcrLookup, name: &str, address: &str) -> bool {
    let normalized_name = normalize_lookup_token(name).unwrap_or_default();
    let normalized_address = normalize_address_token(address).unwrap_or_default();

    (!normalized_name.is_empty() && configured.names.contains(&normalized_name))
        || (!normalized_address.is_empty() && configured.addresses.contains(&normalized_address))
}

fn build_serial_terminal_candidate(
    port_name: &str,
    manufacturer: Option<&str>,
    model: Option<&str>,
    configured: &ConfiguredEcrLookup,
) -> serde_json::Value {
    let manufacturer = manufacturer
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let model = model
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let name = model
        .clone()
        .or_else(|| {
            manufacturer
                .clone()
                .map(|value| format!("{value} Terminal"))
        })
        .unwrap_or_else(|| format!("Serial Terminal ({port_name})"));
    let is_configured = is_configured_terminal(configured, &name, port_name);

    serde_json::json!({
        "name": name,
        "deviceType": "payment_terminal",
        "connectionType": "serial_usb",
        "connectionDetails": {
            "type": "serial_usb",
            "port": port_name,
            "baudRate": DEFAULT_SERIAL_BAUD_RATE,
        },
        "manufacturer": manufacturer,
        "model": model,
        "isConfigured": is_configured,
        "isSupported": true,
        "unsupportedReason": serde_json::Value::Null,
        "discoverySource": "serial-enum",
    })
}

fn build_network_terminal_candidate(
    ip: &str,
    port: u16,
    configured: &ConfiguredEcrLookup,
    discovery_source: &str,
) -> serde_json::Value {
    let address = format!("{ip}:{port}");
    let name = format!("Network Terminal ({address})");
    let is_configured = is_configured_terminal(configured, &name, &address);

    serde_json::json!({
        "name": name,
        "deviceType": "payment_terminal",
        "connectionType": "network",
        "connectionDetails": {
            "type": "network",
            "ip": ip,
            "port": port,
        },
        "manufacturer": serde_json::Value::Null,
        "model": serde_json::Value::Null,
        "isConfigured": is_configured,
        "isSupported": true,
        "unsupportedReason": serde_json::Value::Null,
        "discoverySource": discovery_source,
    })
}

fn build_bluetooth_terminal_candidate(
    name: &str,
    address: &str,
    manufacturer: Option<&str>,
    model: Option<&str>,
    configured: &ConfiguredEcrLookup,
    discovery_source: &str,
) -> serde_json::Value {
    let resolved_name = if name.trim().is_empty() {
        format!("Bluetooth Terminal ({address})")
    } else {
        name.trim().to_string()
    };
    let manufacturer = manufacturer
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let model = model
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let is_configured = is_configured_terminal(configured, &resolved_name, address);

    serde_json::json!({
        "name": resolved_name,
        "deviceType": "payment_terminal",
        "connectionType": "bluetooth",
        "connectionDetails": {
            "type": "bluetooth",
            "address": address,
            "channel": 1,
        },
        "manufacturer": manufacturer,
        "model": model,
        "isConfigured": is_configured,
        "isSupported": false,
        "unsupportedReason": BLUETOOTH_UNSUPPORTED_REASON_KEY,
        "discoverySource": discovery_source,
    })
}

fn discovery_identity(entry: &serde_json::Value) -> String {
    let connection_type = value_str(entry, &["connectionType", "connection_type"])
        .unwrap_or_else(|| "unknown".to_string())
        .to_ascii_lowercase();
    let connection_details = entry
        .get("connectionDetails")
        .or_else(|| entry.get("connection_details"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let identity = match connection_type.as_str() {
        "serial_usb" => connection_detail_string(
            &connection_details,
            &["port", "serialPort", "portName", "comPort", "path"],
        )
        .and_then(|value| normalize_lookup_token(&value)),
        "network" => match (
            connection_detail_string(&connection_details, &["ip", "host", "hostname"]),
            connection_detail_u16(&connection_details, &["port", "tcpPort", "tcp_port"]),
        ) {
            (Some(ip), Some(port)) => normalize_address_token(&format!("{ip}:{port}")),
            (Some(ip), None) => normalize_address_token(&ip),
            _ => None,
        },
        "bluetooth" => connection_detail_string(
            &connection_details,
            &["address", "macAddress", "mac_address"],
        )
        .and_then(|value| {
            normalize_mac_address(&value).or_else(|| normalize_address_token(&value))
        }),
        _ => None,
    }
    .or_else(|| value_str(entry, &["name"]).and_then(|value| normalize_lookup_token(&value)))
    .unwrap_or_default();

    format!("{connection_type}:{identity}")
}

fn dedupe_discovered_terminals(terminals: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();

    for terminal in terminals {
        if seen.insert(discovery_identity(&terminal)) {
            deduped.push(terminal);
        }
    }

    deduped
}

fn discover_serial_terminals_native(configured: &ConfiguredEcrLookup) -> Vec<serde_json::Value> {
    let mut discovered = Vec::new();

    let ports = match serialport::available_ports() {
        Ok(ports) => ports,
        Err(error) => {
            warn!(error = %error, "ECR serial discovery failed to enumerate ports");
            return discovered;
        }
    };

    for port in ports {
        match &port.port_type {
            serialport::SerialPortType::BluetoothPort => {}
            serialport::SerialPortType::UsbPort(usb) => {
                discovered.push(build_serial_terminal_candidate(
                    &port.port_name,
                    usb.manufacturer.as_deref(),
                    usb.product.as_deref(),
                    configured,
                ));
            }
            _ => {
                discovered.push(build_serial_terminal_candidate(
                    &port.port_name,
                    None,
                    None,
                    configured,
                ));
            }
        }
    }

    dedupe_discovered_terminals(discovered)
}

fn parse_powershell_device_rows(parsed: serde_json::Value) -> Vec<serde_json::Value> {
    if let Some(arr) = parsed.as_array() {
        arr.clone()
    } else if parsed.is_object() {
        vec![parsed]
    } else {
        vec![]
    }
}

#[cfg(target_os = "windows")]
fn detect_primary_ipv4() -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("1.1.1.1:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if ip.is_private() && !ip.is_loopback() && !ip.is_link_local() => {
            Some(ip)
        }
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn parse_lan_ipv4_values(parsed: &serde_json::Value) -> Vec<std::net::Ipv4Addr> {
    let values: Vec<String> = match parsed {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|value| value_to_string(value.clone()))
            .collect(),
        serde_json::Value::String(value) => vec![value.clone()],
        serde_json::Value::Object(obj) => obj
            .get("IPAddress")
            .and_then(serde_json::Value::as_str)
            .map(|value| vec![value.to_string()])
            .unwrap_or_default(),
        _ => vec![],
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values {
        let parsed_ip = match value.trim().parse::<std::net::Ipv4Addr>() {
            Ok(ip) if ip.is_private() && !ip.is_loopback() && !ip.is_link_local() => ip,
            _ => continue,
        };
        if seen.insert(parsed_ip) {
            out.push(parsed_ip);
        }
    }

    out
}

#[cfg(target_os = "windows")]
fn detect_local_ipv4s() -> Vec<std::net::Ipv4Addr> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    if let Some(primary) = detect_primary_ipv4() {
        seen.insert(primary);
        out.push(primary);
    }

    let script = r#"
$ErrorActionPreference = 'Stop'
$rows = Get-NetIPAddress -AddressFamily IPv4 | Where-Object {
  $_.IPAddress -and
  $_.IPAddress -notlike '127.*' -and
  $_.IPAddress -notlike '169.254.*' -and
  $_.SkipAsSource -ne $true
} | Sort-Object -Property InterfaceMetric | Select-Object -ExpandProperty IPAddress
$rows | ConvertTo-Json -Compress
"#;

    let output = match run_hidden_powershell(script) {
        Ok(output) => output,
        Err(error) => {
            warn!(error = %error, "ECR network discovery failed to enumerate local IPv4 addresses");
            return out;
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        warn!(
            stderr = %stderr,
            "ECR network discovery PowerShell IPv4 enumeration returned a non-success status"
        );
        return out;
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() || stdout == "null" {
        return out;
    }

    match serde_json::from_str::<serde_json::Value>(&stdout) {
        Ok(parsed) => {
            for ip in parse_lan_ipv4_values(&parsed) {
                if seen.insert(ip) {
                    out.push(ip);
                }
            }
        }
        Err(error) => {
            warn!(
                error = %error,
                output = %stdout,
                "ECR network discovery PowerShell IPv4 enumeration returned invalid JSON"
            );
        }
    }

    out
}

#[cfg(target_os = "windows")]
fn lan_subnet_hosts(primary_ip: std::net::Ipv4Addr) -> Vec<std::net::Ipv4Addr> {
    let [a, b, c, host] = primary_ip.octets();
    (1u8..=254u8)
        .filter(|candidate| *candidate != host)
        .map(|candidate| std::net::Ipv4Addr::new(a, b, c, candidate))
        .collect()
}

#[cfg(target_os = "windows")]
async fn probe_lan_terminal_host(ip: std::net::Ipv4Addr, timeout_ms: u64) -> Vec<u16> {
    let mut open_ports = Vec::new();

    for port in NETWORK_DISCOVERY_PORTS {
        let addr = std::net::SocketAddr::from((std::net::IpAddr::V4(ip), port));
        if tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .is_some()
        {
            open_ports.push(port);
        }
    }

    open_ports
}

#[cfg(target_os = "windows")]
async fn discover_network_terminals_native(
    configured: &ConfiguredEcrLookup,
    timeout_ms: u64,
) -> Vec<serde_json::Value> {
    let local_ips = detect_local_ipv4s();
    if local_ips.is_empty() {
        warn!("ECR network discovery skipped: no private IPv4 address could be detected");
        return vec![];
    }

    let mut hosts = Vec::new();
    let mut seen_hosts = HashSet::new();
    for local_ip in &local_ips {
        for host in lan_subnet_hosts(*local_ip) {
            if seen_hosts.insert(host) {
                hosts.push(host);
            }
        }
    }

    let bounded_timeout_ms = timeout_ms.clamp(80, 1000);
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(48));
    let mut set = tokio::task::JoinSet::new();

    for ip in hosts {
        let semaphore = semaphore.clone();
        set.spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok()?;
            let open_ports = probe_lan_terminal_host(ip, bounded_timeout_ms).await;
            if open_ports.is_empty() {
                None
            } else {
                Some((ip, open_ports))
            }
        });
    }

    let mut discovered = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(Some((ip, ports))) = joined {
            let ip_string = ip.to_string();
            for port in ports {
                discovered.push(build_network_terminal_candidate(
                    &ip_string,
                    port,
                    configured,
                    "lan-port-scan",
                ));
            }
        }
    }

    let deduped = dedupe_discovered_terminals(discovered);
    info!(
        local_ips = ?local_ips,
        discovered = deduped.len(),
        "ECR network discovery completed"
    );
    deduped
}

#[cfg(not(target_os = "windows"))]
async fn discover_network_terminals_native(
    _configured: &ConfiguredEcrLookup,
    _timeout_ms: u64,
) -> Vec<serde_json::Value> {
    vec![]
}

#[cfg(target_os = "windows")]
fn run_hidden_powershell(script: &str) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x08000000;
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| format!("Failed to execute PowerShell command: {error}"))
}

#[cfg(target_os = "windows")]
fn run_hidden_powershell_json_rows(script: &str, context: &str) -> Vec<serde_json::Value> {
    let output = match run_hidden_powershell(script) {
        Ok(output) => output,
        Err(error) => {
            warn!(error = %error, context = %context, "PowerShell discovery command failed to start");
            return vec![];
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        warn!(
            stderr = %stderr,
            context = %context,
            "PowerShell discovery command returned a non-success status"
        );
        return vec![];
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() || stdout == "null" {
        return vec![];
    }

    match serde_json::from_str::<serde_json::Value>(&stdout) {
        Ok(parsed) => parse_powershell_device_rows(parsed),
        Err(error) => {
            warn!(
                error = %error,
                output = %stdout,
                context = %context,
                "PowerShell discovery output was not valid JSON"
            );
            vec![]
        }
    }
}

fn is_internal_bluetooth_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }

    [
        "adapter",
        "enumerator",
        "protocol",
        "transport",
        "radio",
        "personal area network",
        "wireless bluetooth",
        "host controller",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_internal_bluetooth_instance(instance_id: &str) -> bool {
    let upper = instance_id.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }

    [
        "BTH\\MS_BTHBRB",
        "BTH\\MS_BTHLE",
        "BTH\\MS_RFCOMM",
        "BTH\\MS_BTHPAN",
        "SWD\\RADIO\\",
    ]
    .iter()
    .any(|needle| upper.starts_with(needle))
}

fn resolve_bluetooth_address(device: &serde_json::Value, instance_id: &str, name: &str) -> String {
    let explicit = value_str(
        device,
        &[
            "Address",
            "address",
            "MacAddress",
            "macAddress",
            "BluetoothAddress",
            "bluetoothAddress",
        ],
    );
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Some(mac) = extract_mac_from_instance_id(trimmed) {
                return mac;
            }
            if trimmed.len() == 12 && trimmed.chars().all(|value| value.is_ascii_hexdigit()) {
                return format_mac_address(trimmed);
            }
            return trimmed.to_string();
        }
    }

    extract_mac_from_instance_id(instance_id)
        .unwrap_or_else(|| stable_bt_fallback_address(instance_id, name))
}

fn build_bluetooth_terminals_from_rows(
    rows: Vec<serde_json::Value>,
    configured: &ConfiguredEcrLookup,
) -> Vec<serde_json::Value> {
    let mut discovered = Vec::new();

    for device in rows {
        let instance_id = value_str(&device, &["InstanceId", "instanceId"]).unwrap_or_default();
        if is_internal_bluetooth_instance(&instance_id) {
            continue;
        }

        let name = value_str(&device, &["FriendlyName", "friendlyName", "name"])
            .unwrap_or_else(|| "Bluetooth Terminal".to_string());
        if is_internal_bluetooth_name(&name) {
            continue;
        }

        let address = resolve_bluetooth_address(&device, &instance_id, &name);
        let source =
            value_str(&device, &["Source", "source"]).unwrap_or_else(|| "windows-pnp".to_string());
        let manufacturer = value_str(&device, &["Manufacturer", "manufacturer"]);
        let model = value_str(&device, &["Model", "model"]);

        discovered.push(build_bluetooth_terminal_candidate(
            &name,
            &address,
            manufacturer.as_deref(),
            model.as_deref(),
            configured,
            &source,
        ));
    }

    dedupe_discovered_terminals(discovered)
}

#[cfg(target_os = "windows")]
fn discover_bluetooth_pnp_rows() -> Vec<serde_json::Value> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$devices = Get-PnpDevice | Where-Object {
  (
    ($_.Class -like '*Bluetooth*') -or
    ($_.InstanceId -like 'BTH*') -or
    ($_.InstanceId -like 'SWD\RADIO\*')
  ) -and
  ($_.FriendlyName -notlike '*Adapter*') -and
  ($_.FriendlyName -notlike '*Enumerator*') -and
  ($_.FriendlyName -notlike '*Protocol*') -and
  ($_.FriendlyName -notlike '*Transport*')
}
$devices |
  Select-Object `
    @{Name='FriendlyName';Expression={ if ($_.FriendlyName) { $_.FriendlyName } elseif ($_.Name) { $_.Name } else { 'Bluetooth Device' } }}, `
    InstanceId, Class, Status, @{Name='Source';Expression={'windows-pnp'}} |
  ConvertTo-Json -Depth 6 -Compress
"#;

    run_hidden_powershell_json_rows(script, "ecr-bluetooth-pnp")
}

#[cfg(target_os = "windows")]
fn discover_bluetooth_ble_rows() -> Vec<serde_json::Value> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$watcher = [Windows.Devices.Bluetooth.Advertisement.BluetoothLEAdvertisementWatcher, Windows, ContentType=WindowsRuntime]::new()
$watcher.ScanningMode = [Windows.Devices.Bluetooth.Advertisement.BluetoothLEScanningMode, Windows, ContentType=WindowsRuntime]::Active
$devices = [hashtable]::Synchronized(@{})
$handler = [Windows.Foundation.TypedEventHandler[Windows.Devices.Bluetooth.Advertisement.BluetoothLEAdvertisementWatcher, Windows.Devices.Bluetooth.Advertisement.BluetoothLEAdvertisementReceivedEventArgs]] {
  param($sender, $args)
  $hex = ('{0:X12}' -f $args.BluetoothAddress)
  if ([string]::IsNullOrWhiteSpace($hex)) { return }
  $address = ($hex -replace '(..)(?=.)', '$1:')
  $name = $args.Advertisement.LocalName
  if ([string]::IsNullOrWhiteSpace($name)) {
    $name = \"Bluetooth Terminal ($address)\"
  }

  if (-not $devices.ContainsKey($address)) {
    $devices[$address] = [pscustomobject]@{
      FriendlyName = $name
      InstanceId = \"BLE::$address\"
      Address = $address
      Class = 'BluetoothLE'
      Status = 'Discovered'
      Source = 'windows-ble'
    }
  } elseif ($devices[$address].FriendlyName -like 'Bluetooth Terminal*' -and -not [string]::IsNullOrWhiteSpace($args.Advertisement.LocalName)) {
    $devices[$address].FriendlyName = $args.Advertisement.LocalName
  }
}

$token = $watcher.add_Received($handler)
try {
  $watcher.Start()
  Start-Sleep -Milliseconds 4500
} finally {
  try { $watcher.Stop() } catch {}
  $watcher.remove_Received($token)
}

$devices.Values | ConvertTo-Json -Depth 6 -Compress
"#;

    run_hidden_powershell_json_rows(script, "ecr-bluetooth-ble")
}

#[cfg(target_os = "windows")]
fn discover_bluetooth_terminals_native(configured: &ConfiguredEcrLookup) -> Vec<serde_json::Value> {
    let mut candidates = discover_bluetooth_pnp_rows();
    let ble_rows = discover_bluetooth_ble_rows();
    if !ble_rows.is_empty() {
        candidates.extend(ble_rows);
    }

    if candidates.is_empty() {
        info!("ECR bluetooth discovery returned no candidate devices");
        return vec![];
    }

    let deduped = build_bluetooth_terminals_from_rows(candidates, configured);
    info!(
        discovered = deduped.len(),
        "ECR bluetooth discovery completed"
    );
    deduped
}

#[cfg(not(target_os = "windows"))]
fn discover_bluetooth_terminals_native(
    _configured: &ConfiguredEcrLookup,
) -> Vec<serde_json::Value> {
    vec![]
}

fn parse_required_device_id(arg0: Option<serde_json::Value>) -> Result<String, String> {
    payload_arg0_as_string(arg0, &["deviceId", "device_id", "id"]).ok_or("Missing deviceId".into())
}

fn parse_optional_device_id(arg0: Option<serde_json::Value>) -> Option<String> {
    payload_arg0_as_string(arg0, &["deviceId", "device_id", "id"])
}

fn parse_required_order_id(arg0: Option<serde_json::Value>) -> Result<String, String> {
    payload_arg0_as_string(arg0, &["orderId", "order_id", "id"]).ok_or("Missing orderId".into())
}

fn parse_optional_order_id(arg0: Option<serde_json::Value>) -> Option<String> {
    payload_arg0_as_string(arg0, &["orderId", "order_id", "id"])
}

/// Save the register's answer on the attempt reserved before it was asked, and
/// queue the receipt number for the server's copy of the order.
fn save_register_receipt_outcome(
    conn: &mut rusqlite::Connection,
    transaction_id: &str,
    status: &str,
    response: Option<&ecr::protocol::TransactionResponse>,
    error: Option<&str>,
    order_id: &str,
    fiscal_receipt_number: Option<&str>,
) -> Result<(), String> {
    let tx = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin fiscal receipt transaction: {e}"))?;

    let raw_response = response
        .and_then(|response| response.raw_response.as_ref())
        .map(serde_json::Value::to_string);
    let completed_at = response
        .map(|response| response.completed_at.clone())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    let updated = tx
        .execute(
            "UPDATE ecr_transactions
             SET status = ?2, fiscal_receipt_number = ?3, terminal_reference = ?4,
                 error_message = ?5, raw_response = ?6, completed_at = ?7
             WHERE id = ?1 AND status = 'processing'",
            rusqlite::params![
                transaction_id,
                status,
                fiscal_receipt_number,
                response.and_then(|response| response.terminal_reference.as_deref()),
                error,
                raw_response,
                completed_at,
            ],
        )
        .map_err(|e| format!("save register receipt result: {e}"))?;
    if updated != 1 {
        return Err("The reserved register receipt was not found".into());
    }

    if let Some(fiscal_receipt_number) = fiscal_receipt_number
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let status = tx
            .query_row(
                "SELECT COALESCE(NULLIF(TRIM(status), ''), 'completed')
                 FROM orders
                 WHERE id = ?1
                 LIMIT 1",
                rusqlite::params![order_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("load fiscal receipt order status: {e}"))?
            .unwrap_or_else(|| "completed".to_string());

        let mut backfill_payload = serde_json::json!({
            "orderId": order_id,
            "status": status,
            "fiscalReceiptNumber": fiscal_receipt_number,
            "fiscal_receipt_number": fiscal_receipt_number,
        });

        crate::order_ownership::add_order_organization(&tx, order_id, &mut backfill_payload);
        crate::sync_queue::enqueue_payload_item(
            &tx,
            "orders",
            order_id,
            "UPDATE",
            &backfill_payload,
            Some(1),
            Some("orders"),
            Some("server-wins"),
            Some(1),
        )
        .map_err(|e| format!("enqueue fiscal receipt order backfill: {e}"))?;
    }

    tx.commit()
        .map_err(|e| format!("commit fiscal receipt transaction: {e}"))
}

fn parse_discover_args(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> (Vec<String>, Option<u64>) {
    let legacy_timeout = arg1.and_then(value_to_u64);
    let mut types: Vec<String> = Vec::new();
    let mut timeout = legacy_timeout;

    match arg0 {
        Some(serde_json::Value::Array(arr)) => {
            types = arr.into_iter().filter_map(value_to_string).collect();
        }
        Some(serde_json::Value::String(value)) => {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                types.push(trimmed.to_string());
            }
        }
        Some(serde_json::Value::Object(obj)) => {
            let payload = serde_json::Value::Object(obj.clone());
            let parsed: EcrDiscoverCompatPayload =
                serde_json::from_value(payload).unwrap_or_default();
            types = parsed.types;
            if let Some(single) = parsed.connection_type {
                types.push(single);
            }
            timeout = parsed.timeout.or(timeout);
            if timeout.is_none() {
                timeout = obj.get("timeout").cloned().and_then(value_to_u64);
            }
        }
        _ => {}
    }

    let normalized_types = types
        .into_iter()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .collect();
    (normalized_types, timeout)
}

fn parse_update_device_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<EcrUpdateCompatPayload, String> {
    let device_id = parse_required_device_id(arg0.clone())?;
    let updates = match arg1 {
        Some(v) => v,
        None => match arg0 {
            Some(serde_json::Value::Object(mut obj)) => {
                if let Some(nested) = obj.remove("updates") {
                    nested
                } else {
                    obj.remove("deviceId");
                    obj.remove("device_id");
                    obj.remove("id");
                    serde_json::Value::Object(obj)
                }
            }
            _ => serde_json::json!({}),
        },
    };
    let updates = if updates.is_null() {
        serde_json::json!({})
    } else {
        updates
    };

    Ok(EcrUpdateCompatPayload { device_id, updates })
}

fn parse_amount_and_options_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> AmountOptionsCompatPayload {
    let mut amount = arg0.clone().and_then(value_to_f64).unwrap_or(0.0);
    let mut options = arg1.unwrap_or_else(|| serde_json::json!({}));

    if let Some(serde_json::Value::Object(mut obj)) = arg0 {
        if let Some(parsed_amount) = obj
            .get("amount")
            .cloned()
            .and_then(value_to_f64)
            .or_else(|| obj.get("total").cloned().and_then(value_to_f64))
        {
            amount = parsed_amount;
        }

        if let Some(nested) = obj.remove("options") {
            options = nested;
        } else {
            obj.remove("amount");
            obj.remove("total");
            if !obj.is_empty() {
                options = serde_json::Value::Object(obj);
            }
        }
    }

    if options.is_null() {
        options = serde_json::json!({});
    }

    AmountOptionsCompatPayload { amount, options }
}

fn validate_ecr_amount(amount: f64) -> Result<i64, String> {
    if !amount.is_finite() {
        return Err("Invalid ECR amount: amount must be finite".to_string());
    }
    if amount <= 0.0 {
        return Err("Invalid ECR amount: amount must be positive".to_string());
    }

    let amount_cents = (amount * 100.0).round();
    if amount_cents <= 0.0 || amount_cents > 99_999_999.0 {
        return Err("Invalid ECR amount: amount is outside supported bounds".to_string());
    }

    Ok(amount_cents as i64)
}

fn parse_void_transaction_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<VoidTransactionCompatPayload, String> {
    let legacy_device_id = arg1.and_then(value_to_string);
    let payload = arg0.clone().unwrap_or(serde_json::Value::Null);

    let transaction_id = payload_arg0_as_string(
        arg0.clone(),
        &[
            "transactionId",
            "transaction_id",
            "originalTransactionId",
            "original_transaction_id",
            "id",
        ],
    )
    .ok_or("Missing transactionId")?;

    let device_id = if let serde_json::Value::Object(_) = payload {
        value_str(&payload, &["deviceId", "device_id"]).or(legacy_device_id)
    } else {
        legacy_device_id
    };

    Ok(VoidTransactionCompatPayload {
        transaction_id,
        device_id,
    })
}

fn parse_recent_transactions_limit(arg0: Option<serde_json::Value>) -> i64 {
    match arg0 {
        Some(serde_json::Value::Object(obj)) => obj
            .get("limit")
            .and_then(|value| value_to_u64(value.clone()))
            .map(|value| value as i64)
            .unwrap_or(50),
        Some(value) => value_to_u64(value).map(|v| v as i64).unwrap_or(50),
        None => 50,
    }
}

fn parse_query_filters_payload(arg0: Option<serde_json::Value>) -> serde_json::Value {
    match arg0 {
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(serde_json::Value::String(device_id)) => serde_json::json!({ "deviceId": device_id }),
        Some(serde_json::Value::Number(limit)) => serde_json::json!({ "limit": limit }),
        _ => serde_json::json!({}),
    }
}

#[tauri::command]
pub async fn ecr_discover_devices(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let (requested_types_raw, timeout) = parse_discover_args(arg0, arg1);
    let requested_types = resolve_requested_discovery_types(requested_types_raw);
    let warnings = build_discovery_warning_keys(&requested_types);

    let configured_devices = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        db::ecr_list_devices(&conn)
    };
    let configured_lookup = configured_ecr_lookup_from_devices(&configured_devices);

    let mut devices = Vec::new();
    if requested_types.iter().any(|value| value == "serial_usb") {
        devices.extend(discover_serial_terminals_native(&configured_lookup));
    }
    if requested_types.iter().any(|value| value == "network") {
        devices.extend(
            discover_network_terminals_native(
                &configured_lookup,
                timeout.unwrap_or(DEFAULT_NETWORK_DISCOVERY_TIMEOUT_MS),
            )
            .await,
        );
    }
    if requested_types.iter().any(|value| value == "bluetooth") {
        devices.extend(discover_bluetooth_terminals_native(&configured_lookup));
    }

    let devices = dedupe_discovered_terminals(devices);
    Ok(serde_json::json!({
        "success": true,
        "devices": devices,
        "warnings": warnings,
    }))
}

#[tauri::command]
pub async fn ecr_get_devices(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_devices", move || {
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let devices = with_admission(&conn, db::ecr_list_devices(&conn));
        Ok(serde_json::json!({
            "success": true,
            "devices": devices
        }))
    })
    .await
}

/// Each device carries `admitted`: whether its plugin is active, configured
/// and finished for this till (`crate::device_admission`). Settings shows a
/// device that is not as needing its plugin.
fn with_admission(conn: &rusqlite::Connection, devices: Vec<Value>) -> Vec<Value> {
    devices
        .into_iter()
        .map(|mut device| {
            let admitted = device_admission::device_admitted(conn, &device);
            if let Some(object) = device.as_object_mut() {
                object.insert("admitted".into(), Value::Bool(admitted));
            }
            device
        })
        .collect()
}

/// The device type a device payload names (`deviceType` or `device_type`).
fn payload_device_type(payload: &Value) -> Option<&str> {
    payload
        .get("deviceType")
        .or_else(|| payload.get("device_type"))
        .and_then(Value::as_str)
        .map(str::trim)
}

/// A device row's stored `enabled` flag (an integer column, a bool in JSON).
fn device_enabled(device: &Value) -> bool {
    device
        .get("enabled")
        .and_then(|value| value.as_bool().or_else(|| value.as_i64().map(|n| n != 0)))
        .unwrap_or(false)
}

/// Founder rule 08/10/2026: enabling a device whose plugin is not active,
/// configured and finished is refused. `Some(refusal)` when `device_type`
/// would end up enabled without admission.
fn refuse_unadmitted_enable(
    conn: &rusqlite::Connection,
    device_type: &str,
    enabled: bool,
) -> Option<Value> {
    (enabled && !device_admission::is_admitted(conn, device_type))
        .then(|| device_admission::not_admitted_response(device_type))
}

/// A new device is saved only under an explicit, known type (a missing type is
/// never silently a card terminal: 08/10/2026, a fiscal cash register saved as
/// one blocked every manual return), and enabled only when admitted. Saving it
/// disabled stays possible, so a fiscal device can be verified before the
/// server marks its plugin finished.
fn admitted_new_device_type(
    conn: &rusqlite::Connection,
    config: &Value,
) -> Result<&'static str, Value> {
    let device_type = payload_device_type(config)
        .and_then(device_admission::known_device_type)
        .ok_or_else(|| device_admission::not_admitted_response(""))?;
    let enabled = config
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    match refuse_unadmitted_enable(conn, device_type, enabled) {
        Some(refusal) => Err(refusal),
        None => Ok(device_type),
    }
}

/// Enabling a device, or retyping an enabled one, needs its plugin admitted.
/// Disabling, renaming and other edits stay possible, so an inert legacy
/// device can always be corrected or switched off.
fn refuse_unadmitted_update(
    conn: &rusqlite::Connection,
    existing: &Value,
    updates: &Value,
) -> Option<Value> {
    let stored_type = payload_device_type(existing).unwrap_or_default();
    // An edit form resends the unchanged type; only a different one retypes.
    let requested_type = payload_device_type(updates).filter(|requested| *requested != stored_type);
    let requested_enabled = updates.get("enabled").and_then(Value::as_bool);
    if requested_enabled != Some(true) && requested_type.is_none() {
        return None;
    }
    let resulting_type = match requested_type {
        Some(requested) => match device_admission::known_device_type(requested) {
            Some(known) => known,
            None => return Some(device_admission::not_admitted_response("")),
        },
        None => stored_type,
    };
    let resulting_enabled = requested_enabled.unwrap_or_else(|| device_enabled(existing));
    refuse_unadmitted_enable(conn, resulting_type, resulting_enabled)
}

/// Charging, refunding, voiding or settling goes only through an enabled
/// device of an admitted type; `Some(refusal)` otherwise. Nothing reaches the
/// hardware before this answers `None`.
fn refuse_unadmitted_device(db: &db::DbState, device_id: &str) -> Result<Option<Value>, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let device = db::ecr_get_device(&conn, device_id);
    Ok(match device {
        Some(device)
            if device_enabled(&device) && device_admission::device_admitted(&conn, &device) =>
        {
            None
        }
        Some(device) => Some(device_admission::not_admitted_response(
            payload_device_type(&device).unwrap_or_default(),
        )),
        None => Some(device_admission::not_admitted_response("")),
    })
}

/// Both device admissions (card terminal, cash register) with their fetch
/// times; `{ refresh: true }` re-reads them from the server first (a failed
/// read keeps the last known answers).
#[tauri::command]
pub async fn ecr_get_device_admission(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let refresh = arg0
        .as_ref()
        .and_then(|options| options.get("refresh"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let refreshed = if refresh {
        match device_admission::refresh(&db).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(error = %error, "ECR device admission refresh failed");
                false
            }
        }
    } else {
        false
    };
    let binding = crate::repairs::acquire_terminal_binding_lease();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let view = device_admission::snapshot(&conn);
    drop(conn);
    if binding.is_err() {
        // The terminal is changing. This answer may belong to the previous one.
        device_admission::forget_register();
    }
    if refreshed {
        device_admission::publish_snapshot(&app, &view);
    }
    Ok(view)
}

#[cfg(test)]
mod device_admission_gate_tests {
    use super::*;
    use crate::device_admission::{admit_for_test, CARD_TERMINAL, CASH_REGISTER};
    use serde_json::json;

    fn state() -> db::DbState {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::run_migrations_for_test(&conn);
        db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    /// The store of 08/10/2026: a fiscal cash register saved as an enabled
    /// card terminal, no payment plugin, MyData in fiscal_device but pending.
    fn incident_device(conn: &rusqlite::Connection) {
        db::ecr_insert_device(
            conn,
            &json!({ "id": "rbs", "name": "Rbs Elio CR", "deviceType": "payment_terminal",
                "brand": "RBS", "connectionType": "network", "isDefault": true, "enabled": true }),
        )
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_free_card_sale_and_outstanding_skip_register_reads() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let db = state();
        static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        {
            let mut conn = db.conn.lock().unwrap();
            crate::device_admission::snapshot(&conn);
            use rusqlite::trace::{TraceEvent, TraceEventCodes};
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(|event: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(stmt, _) = event {
                        let sql = stmt.expanded_sql().unwrap_or_default();
                        if sql.contains("device_admission") || sql.contains("ecr_devices") {
                            READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }),
            )
            .unwrap();
            db::ecr_get_default_device(&conn, Some(CASH_REGISTER));
            assert!(READS.swap(0, std::sync::atomic::Ordering::Relaxed) > 0);
        }
        let mut reads = Vec::new();
        for prior in [None, Some(&[][..])] {
            let result = fiscal_checkout_for_order_payload(
                &db,
                &ecr::DeviceManager::new(),
                "order",
                &json!({}),
                &json!({"method":"card","amount":24.65,"tipAmount":1}),
                prior,
            )
            .await
            .unwrap();
            assert_eq!(result["skipped"], true);
            reads.push(READS.swap(0, std::sync::atomic::Ordering::Relaxed));
        }
        assert_eq!(reads, [0, 0]);
    }

    #[test]
    #[serial_test::serial]
    fn an_unknown_register_is_read_and_only_a_known_absence_skips_it() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let db = state();
        // Nothing read since the start of the application.
        assert!(!device_admission::register_absent());
        device_admission::snapshot(&db.conn.lock().unwrap());
        assert!(device_admission::register_absent());
        admit_for_test(&db.conn.lock().unwrap(), &[CASH_REGISTER]);
        assert!(!device_admission::register_absent());

        let other = state();
        device_admission::snapshot(&other.conn.lock().unwrap());
        assert!(device_admission::register_absent());
        let reading = crate::repairs::acquire_terminal_binding_lease().unwrap();
        crate::repairs::close_terminal_binding_for_test();
        assert!(!device_admission::register_absent());
        // An old snapshot can finish while the binding writer drains readers.
        device_admission::snapshot(&other.conn.lock().unwrap());
        drop(reading);
        assert!(!device_admission::register_absent());
    }

    #[test]
    fn a_device_without_its_plugin_is_never_the_default_device() {
        let db = state();
        let conn = db.conn.lock().unwrap();
        incident_device(&conn);
        db::ecr_insert_device(
            &conn,
            &json!({ "id": "cr", "name": "Register", "deviceType": "cash_register",
                "protocol": "cap_driver", "enabled": true }),
        )
        .unwrap();
        assert!(db::ecr_get_default_device(&conn, None).is_none());
        assert!(db::ecr_get_default_device(&conn, Some(CARD_TERMINAL)).is_none());
        assert!(db::ecr_get_default_device(&conn, Some(CASH_REGISTER)).is_none());
        assert_eq!(
            db::ecr_try_get_default_device(&conn, Some(CASH_REGISTER)).unwrap(),
            None
        );
        assert!(!crate::fiscal::receipt_vat::mydata_fiscal_device_configured(&conn));
        let listed = with_admission(&conn, db::ecr_list_devices(&conn));
        assert!(listed.iter().all(|device| device["admitted"] == false));

        admit_for_test(&conn, &[CASH_REGISTER]);
        assert!(db::ecr_get_default_device(&conn, Some(CARD_TERMINAL)).is_none());
        // An untyped lookup is a card-terminal lookup: the admitted register
        // is never the default terminal.
        assert!(db::ecr_get_default_device(&conn, None).is_none());
        assert_eq!(
            db::ecr_try_get_default_device(&conn, Some(CASH_REGISTER))
                .unwrap()
                .unwrap()["id"],
            "cr"
        );
        assert!(crate::fiscal::receipt_vat::mydata_fiscal_device_configured(
            &conn
        ));

        admit_for_test(&conn, &[CARD_TERMINAL]);
        assert_eq!(
            db::ecr_get_default_device(&conn, Some(CARD_TERMINAL)).unwrap()["id"],
            "rbs"
        );
    }

    /// Review of PR #335: payment plugin off, MyData admits the register.
    /// The untyped default lookup (`ecr_get_default_terminal`) must not answer
    /// with the register, even when it is the default device; with both
    /// admitted it answers with the card terminal.
    #[test]
    fn the_default_terminal_lookup_never_returns_a_cash_register() {
        let db = state();
        let conn = db.conn.lock().unwrap();
        db::ecr_insert_device(
            &conn,
            &json!({ "id": "cr", "name": "Register", "deviceType": "cash_register",
                "protocol": "cap_driver", "isDefault": true, "enabled": true }),
        )
        .unwrap();
        admit_for_test(&conn, &[CASH_REGISTER]);
        assert!(db::ecr_get_default_device(&conn, None).is_none());
        assert_eq!(db::ecr_try_get_default_device(&conn, None).unwrap(), None);
        assert_eq!(
            db::ecr_get_default_device(&conn, Some(CASH_REGISTER)).unwrap()["id"],
            "cr"
        );

        db::ecr_insert_device(
            &conn,
            &json!({ "id": "eft", "name": "EFT", "deviceType": "payment_terminal",
                "isDefault": false, "enabled": true }),
        )
        .unwrap();
        assert!(db::ecr_get_default_device(&conn, None).is_none());
        admit_for_test(&conn, &[CARD_TERMINAL, CASH_REGISTER]);
        assert_eq!(
            db::ecr_get_default_device(&conn, None).unwrap()["id"],
            "eft"
        );
        assert_eq!(
            db::ecr_try_get_default_device(&conn, None)
                .unwrap()
                .unwrap()["id"],
            "eft"
        );
    }

    #[test]
    fn adding_or_enabling_needs_an_explicit_type_and_an_admitted_plugin() {
        let db = state();
        let conn = db.conn.lock().unwrap();
        let refused =
            admitted_new_device_type(&conn, &json!({ "name": "Rbs Elio CR" })).unwrap_err();
        assert_eq!(refused["code"], device_admission::TYPE_REQUIRED_CODE);
        for device_type in [CARD_TERMINAL, CASH_REGISTER] {
            let refused =
                admitted_new_device_type(&conn, &json!({ "deviceType": device_type })).unwrap_err();
            assert_eq!(refused["code"], device_admission::NOT_ADMITTED_CODE);
            assert_eq!(refused["deviceType"], device_type);
            // Saved disabled (verification before the plugin is finished).
            assert_eq!(
                admitted_new_device_type(
                    &conn,
                    &json!({ "deviceType": device_type, "enabled": false })
                ),
                Ok(device_type)
            );
        }

        incident_device(&conn);
        let existing = db::ecr_get_device(&conn, "rbs").unwrap();
        for updates in [
            json!({ "enabled": true }),
            json!({ "deviceType": "cash_register" }),
            json!({ "deviceType": "cash_register", "enabled": true }),
        ] {
            assert_eq!(
                refuse_unadmitted_update(&conn, &existing, &updates).unwrap()["code"],
                device_admission::NOT_ADMITTED_CODE,
                "{updates}"
            );
        }
        assert_eq!(
            refuse_unadmitted_update(&conn, &existing, &json!({ "deviceType": "other" })).unwrap()
                ["code"],
            device_admission::TYPE_REQUIRED_CODE
        );
        // Switching it off or correcting it while off is always possible.
        for updates in [
            json!({ "enabled": false }),
            json!({ "enabled": false, "isDefault": false }),
            json!({ "deviceType": "cash_register", "enabled": false }),
            json!({ "name": "Rbs Elio" }),
            // An edit form resending the unchanged type is not a retype.
            json!({ "name": "Rbs Elio", "deviceType": "payment_terminal" }),
        ] {
            assert_eq!(
                refuse_unadmitted_update(&conn, &existing, &updates),
                None,
                "{updates}"
            );
        }

        admit_for_test(&conn, &[CASH_REGISTER]);
        assert_eq!(
            refuse_unadmitted_update(&conn, &existing, &json!({ "deviceType": "cash_register" })),
            None
        );
        assert!(refuse_unadmitted_update(&conn, &existing, &json!({ "enabled": true })).is_some());
    }

    #[test]
    fn a_device_without_its_plugin_never_charges_or_refunds() {
        let db = state();
        {
            let conn = db.conn.lock().unwrap();
            incident_device(&conn);
        }
        let refused = refuse_unadmitted_device(&db, "rbs").unwrap().unwrap();
        assert_eq!(refused["code"], device_admission::NOT_ADMITTED_CODE);
        assert_eq!(refused["success"], false);
        assert!(refuse_unadmitted_device(&db, "missing").unwrap().is_some());
        {
            let conn = db.conn.lock().unwrap();
            admit_for_test(&conn, &[CARD_TERMINAL]);
        }
        assert_eq!(refuse_unadmitted_device(&db, "rbs").unwrap(), None);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE ecr_devices SET enabled=0 WHERE id='rbs'", [])
                .unwrap();
        }
        assert!(refuse_unadmitted_device(&db, "rbs").unwrap().is_some());
    }
}

#[tauri::command]
pub async fn ecr_get_device(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_device", move || {
        let db = app.state::<db::DbState>();
        let device_id = parse_required_device_id(arg0)?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let device = db::ecr_get_device(&conn, &device_id);
        Ok(serde_json::json!({
            "success": device.is_some(),
            "device": device,
            "error": if device.is_none() { serde_json::json!("Device not found") } else { serde_json::Value::Null }
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_add_device(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_add_device", move || {
        let db = app.state::<db::DbState>();
        let mut config = arg0.unwrap_or(serde_json::json!({}));
        let device_id = config
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("ecr-{}", &uuid::Uuid::new_v4().to_string()[..8]));
        if let Some(obj) = config.as_object_mut() {
            obj.insert("id".to_string(), serde_json::json!(device_id));
            obj.entry("status".to_string())
                .or_insert(serde_json::json!("disconnected"));
            obj.entry("enabled".to_string())
                .or_insert(serde_json::json!(true));
        } else {
            config = serde_json::json!({
                "id": device_id,
                "status": "disconnected",
                "enabled": true
            });
        }

        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let device_type = match admitted_new_device_type(&conn, &config) {
            Ok(device_type) => device_type,
            Err(refusal) => return Ok(refusal),
        };
        if let Some(object) = config.as_object_mut() {
            object.insert("deviceType".into(), serde_json::json!(device_type));
        }
        db::ecr_insert_device(&conn, &config)?;
        let device = db::ecr_get_device(&conn, &device_id);

        Ok(serde_json::json!({
            "success": true,
            "device": device.unwrap_or(config)
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_update_device(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_update_device", move || {
        let db = app.state::<db::DbState>();
        let parsed = parse_update_device_payload(arg0, arg1)?;
        let device_id = parsed.device_id;
        let updates = parsed.updates;

        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let Some(existing) = db::ecr_get_device(&conn, &device_id) else {
            return Ok(serde_json::json!({
                "success": false,
                "error": "Device not found"
            }));
        };
        if let Some(refusal) = refuse_unadmitted_update(&conn, &existing, &updates) {
            return Ok(refusal);
        }

        db::ecr_update_device(&conn, &device_id, &updates)?;
        let updated_device = db::ecr_get_device(&conn, &device_id);

        let _ = app.emit(
            "ecr_event_device_status_changed",
            serde_json::json!({
                "deviceId": device_id,
                "device": updated_device
            }),
        );

        Ok(serde_json::json!({
            "success": true,
            "device": updated_device
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_remove_device(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_remove_device", move || {
        let db = app.state::<db::DbState>();
        let mgr = app.state::<ecr::DeviceManager>();
        let device_id = parse_required_device_id(arg0)?;
        // Disconnect from DeviceManager if connected
        let _ = mgr.disconnect_device(&device_id);
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let removed = db::ecr_delete_device(&conn, &device_id)?;
        Ok(serde_json::json!({
            "success": removed,
            "removed": if removed { 1 } else { 0 }
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_get_default_terminal(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_default_terminal", move || {
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        // The default *card* terminal only: a cash register admitted by MyData is
        // never a bank terminal (manual card admission, `ecr_process_payment`).
        let default_device =
            db::ecr_get_default_device(&conn, Some(device_admission::CARD_TERMINAL));
        Ok(serde_json::json!({
            "success": default_device.is_some(),
            "device": default_device
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_connect_device(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let device_id = parse_required_device_id(arg0)?;

    // Load the connection config under the DB lock, then drop the guard
    // before the device handshake below: the transport connect +
    // `initialize()` can stall for seconds on absent hardware, and the
    // guard must not be held across the await (it is not `Send`).
    let (connection_type, connection_details, protocol_name, settings) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let device = db::ecr_get_device(&conn, &device_id)
            .ok_or_else(|| format!("Device {device_id} not found"))?;

        let connection_type = device
            .get("connectionType")
            .and_then(|v| v.as_str())
            .unwrap_or("serial_usb")
            .to_string();
        let connection_details = device
            .get("connectionDetails")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let protocol_name = device
            .get("protocol")
            .and_then(|v| v.as_str())
            .unwrap_or("generic")
            .to_string();
        let settings = device
            .get("settings")
            .cloned()
            .unwrap_or(serde_json::json!({}));

        (connection_type, connection_details, protocol_name, settings)
        // MutexGuard drops here; DB lock released.
    };

    // Attempt real protocol connection via DeviceManager
    match mgr
        .connect_device_offloaded(
            &device_id,
            &connection_type,
            &connection_details,
            &protocol_name,
            &settings,
        )
        .await
    {
        Ok(()) => {
            let now = chrono::Utc::now().to_rfc3339();
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            db::ecr_update_device(
                &conn,
                &device_id,
                &serde_json::json!({"status": "connected", "lastConnectedAt": now, "lastError": null}),
            )?;
            let _ = app.emit(
                "ecr_event_device_connected",
                serde_json::json!({ "deviceId": device_id }),
            );
            let _ = app.emit(
                "ecr_event_device_status_changed",
                serde_json::json!({
                    "deviceId": device_id,
                    "status": "connected"
                }),
            );
            Ok(serde_json::json!({ "success": true }))
        }
        Err(e) => {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            db::ecr_update_device(
                &conn,
                &device_id,
                &serde_json::json!({"status": "error", "lastError": e}),
            )?;
            let _ = app.emit(
                "ecr_event_device_status_changed",
                serde_json::json!({
                    "deviceId": device_id,
                    "status": "error",
                    "error": e
                }),
            );
            Ok(serde_json::json!({ "success": false, "error": e }))
        }
    }
}

#[tauri::command]
pub async fn ecr_disconnect_device(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_disconnect_device", move || {
        let db = app.state::<db::DbState>();
        let mgr = app.state::<ecr::DeviceManager>();
        let device_id = parse_required_device_id(arg0)?;
        let _ = mgr.disconnect_device(&device_id);

        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        db::ecr_update_device(
            &conn,
            &device_id,
            &serde_json::json!({"status": "disconnected"}),
        )?;
        let _ = app.emit(
            "ecr_event_device_disconnected",
            serde_json::json!({ "deviceId": device_id }),
        );
        let _ = app.emit(
            "ecr_event_device_status_changed",
            serde_json::json!({
                "deviceId": device_id,
                "status": "disconnected"
            }),
        );
        Ok(serde_json::json!({ "success": true }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_get_device_status(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_device_status", move || {
        let db = app.state::<db::DbState>();
        let mgr = app.state::<ecr::DeviceManager>();
        let device_id = parse_required_device_id(arg0)?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let device = db::ecr_get_device(&conn, &device_id);
        let connected = mgr.is_connected(&device_id);
        let db_status = device
            .as_ref()
            .and_then(|d| d.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("disconnected");
        let live_status = if connected {
            Some(mgr.get_device_status(&device_id))
        } else {
            None
        };
        let (
            status,
            ready,
            busy,
            error,
            firmware_version,
            serial_number,
            fiscal_receipt_counter,
            fiscal_z_counter,
        ) = match live_status {
            Some(Ok(status)) => {
                let status_label = if status.error.is_some() {
                    "error"
                } else if status.busy {
                    "busy"
                } else {
                    "connected"
                };
                (
                    status_label,
                    status.ready,
                    status.busy,
                    status.error,
                    status.firmware_version,
                    status.serial_number,
                    status.fiscal_receipt_counter,
                    status.fiscal_z_counter,
                )
            }
            Some(Err(error)) => ("error", false, false, Some(error), None, None, None, None),
            None => (db_status, false, false, None, None, None, None, None),
        };

        Ok(serde_json::json!({
            "success": device.is_some(),
            "deviceId": device_id,
            "connected": connected,
            "status": status,
            "ready": ready,
            "busy": busy,
            "error": error,
            "firmwareVersion": firmware_version,
            "serialNumber": serial_number,
            "fiscalReceiptCounter": fiscal_receipt_counter,
            "fiscalZCounter": fiscal_z_counter,
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_get_all_statuses(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_all_statuses", move || {
        let db = app.state::<db::DbState>();
        let mgr = app.state::<ecr::DeviceManager>();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let devices = db::ecr_list_devices(&conn);
        let statuses: Vec<serde_json::Value> = devices
            .iter()
            .map(|d| {
                let device_id = d
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let connected = mgr.is_connected(&device_id);
                let db_status = d
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("disconnected");
                serde_json::json!({
                    "deviceId": device_id,
                    "connected": connected,
                    "status": if connected { "connected" } else { db_status }
                })
            })
            .collect();
        Ok(serde_json::json!({
            "success": true,
            "statuses": statuses
        }))
    })
    .await
}

fn original_ecr_currency(
    conn: &rusqlite::Connection,
    transaction_id: &str,
) -> Result<String, String> {
    let value: String = conn
        .query_row(
            "SELECT currency FROM ecr_transactions WHERE id = ?1",
            [transaction_id],
            |row| row.get(0),
        )
        .map_err(|_| "PAYMENT_CURRENCY_UNAVAILABLE".to_string())?;
    crate::fiscal::payload_builder::normalize_currency_code(&value)
        .ok_or_else(|| "PAYMENT_CURRENCY_UNAVAILABLE".to_string())
}

fn resolve_new_ecr_currency(
    conn: &rusqlite::Connection,
    order_id: Option<&str>,
    requested: Option<&str>,
) -> Result<String, String> {
    use crate::fiscal::payload_builder::{
        normalize_currency_code, resolve_order_payment_currency, resolve_store_currency_code,
    };
    let original = order_id
        .map(|id| {
            resolve_order_payment_currency(
                conn,
                &crate::resolve_order_id(conn, id).unwrap_or_else(|| id.to_string()),
            )
        })
        .transpose()?
        .flatten();
    let currency = original
        .or_else(|| resolve_store_currency_code(conn))
        .ok_or("STORE_CURRENCY_UNAVAILABLE")?;
    if requested
        .is_some_and(|value| normalize_currency_code(value).as_deref() != Some(currency.as_str()))
    {
        return Err("PAYMENT_CURRENCY_MISMATCH".into());
    }
    Ok(currency)
}

/// The answer to a direct SALE, recorded in its own short transaction after the device I/O: an order's SALE and a
/// checkout's SALE alike.
fn direct_sale_answer(
    app: &tauri::AppHandle,
    db: &db::DbState,
    tx_id: &str,
    did: &str,
    amount: f64,
    options: &serde_json::Value,
    dispatched: Result<ecr::protocol::TransactionResponse, String>,
) -> Result<serde_json::Value, String> {
    match dispatched {
        Ok(resp) => {
            if resp.transaction_id != tx_id {
                return Err("The terminal returned a different direct SALE identity; reconcile the reserved attempt".to_string());
            }
            let status_str = format!("{:?}", resp.status).to_lowercase();
            persist_direct_sale_outcome(db, tx_id, &status_str, Some(&resp), None)?;
            let transaction = serde_json::json!({
                "id": resp.transaction_id,
                "amount": amount,
                "status": status_str,
                "authorizationCode": resp.authorization_code,
                "terminalReference": resp.terminal_reference,
                "cardType": resp.card_type,
                "cardLastFour": resp.card_last_four,
                "entryMethod": resp.entry_method,
                "errorMessage": resp.error_message,
                "startedAt": resp.started_at,
                "completedAt": resp.completed_at,
            });
            let _ = app.emit("ecr_event_transaction_completed", transaction.clone());
            Ok(serde_json::json!({
                "success": status_str == "approved",
                "transaction": transaction,
                "options": options
            }))
        }
        Err(e) => {
            let _ = app.emit(
                "ecr_event_error",
                serde_json::json!({ "error": e, "deviceId": did }),
            );
            // The device error may hide an approval. Keep the
            // reserved row blocking fresh money even after restart.
            persist_direct_sale_outcome(db, tx_id, "error", None, Some(&e))?;
            Ok(serde_json::json!({
                "success": false,
                "error": e,
                "options": options
            }))
        }
    }
}

#[tauri::command]
pub async fn ecr_process_payment(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Card,
    );
    let parsed = parse_amount_and_options_payload(arg0, arg1);
    let amount = parsed.amount;
    let amount_cents = validate_ecr_amount(amount)?;
    let options = parsed.options;
    let device_id = options
        .get("deviceId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let order_id = options
        .get("orderId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    // A split's first portion of a new order: the SALE is bound to the checkout until its order exists.
    let checkout_request_id = if order_id.is_none() {
        options
            .get("checkoutRequestId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 255)
            .map(str::to_string)
    } else {
        None
    };
    let currency = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        resolve_new_ecr_currency(
            &conn,
            order_id.as_deref(),
            options.get("currency").and_then(Value::as_str),
        )?
    };

    let _ = app.emit(
        "ecr_event_transaction_started",
        serde_json::json!({ "type": "payment", "amount": amount }),
    );

    let tx_id = format!("txn-{}", uuid::Uuid::new_v4());
    let started = chrono::Utc::now().to_rfc3339();

    // Resolve device: explicit > default > first connected
    let resolved_device_id = if let Some(ref did) = device_id {
        Some(did.clone())
    } else {
        mgr.connected_device_ids().into_iter().next()
    };

    if let Some(ref did) = resolved_device_id {
        if let Some(refusal) = refuse_unadmitted_device(&db, did)? {
            let _ = app.emit(
                "ecr_event_error",
                serde_json::json!({ "error": refusal["error"], "deviceId": did }),
            );
            return Ok(refusal);
        }
        if mgr.is_connected(did) {
            if let Some(checkout) = checkout_request_id.as_deref() {
                // One press at a time per checkout: a second press, or the checkout's own create, waits.
                let Some(_checkout) = crate::commands::orders::claim_checkout(&db, checkout)?
                else {
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": "CHECKOUT_IN_PROGRESS",
                        "options": options
                    }));
                };
                let request = ecr::protocol::TransactionRequest {
                    transaction_id: tx_id.clone(),
                    transaction_type: ecr::protocol::TransactionType::Sale,
                    amount: amount_cents,
                    currency: currency.clone(),
                    order_id: Some(checkout.to_string()),
                    tip_amount: None,
                    original_transaction_id: None,
                    fiscal_data: None,
                };
                let attempt = serde_json::json!({
                    "id": tx_id,
                    "deviceId": did,
                    "orderId": checkout,
                    "transactionType": "sale",
                    "amount": amount_cents,
                    "currency": currency,
                    "status": "processing",
                    "startedAt": started,
                    "receiptData": { "directSaleAdmissionVersion": 1, "checkoutRequestId": checkout,
                        "tipAllocation": options.get("tipAllocation"),
                        "requestReference": options.get("reference").and_then(|v| v.as_str()) },
                });
                let dispatched =
                    dispatch_after_durable_checkout_sale(&db, &attempt, checkout, || {
                        mgr.process_transaction_offloaded(did, request)
                    })
                    .await?;
                return Ok(direct_sale_answer(
                    &app, &db, &tx_id, did, amount, &options, dispatched,
                )?);
            }
            let canonical_order_id = if let Some(requested) = order_id.as_deref() {
                let conn = db.conn.lock().map_err(|error| error.to_string())?;
                Some(
                    crate::resolve_order_id(&conn, requested)
                        .ok_or("Order not found for direct card SALE")?,
                )
            } else {
                None
            };
            // Share the existing per-order physical collection gate with
            // payment_record's fiscal checkout while the SALE is in flight.
            let _order_collection_guard = canonical_order_id
                .as_deref()
                .map(crate::commands::payments::reserve_payment_record)
                .transpose()?;
            let request = ecr::protocol::TransactionRequest {
                transaction_id: tx_id.clone(),
                transaction_type: ecr::protocol::TransactionType::Sale,
                amount: amount_cents,
                currency: currency.clone(),
                order_id: canonical_order_id.clone(),
                tip_amount: options
                    .get("tipAmount")
                    .and_then(|v| v.as_f64())
                    .map(|t| (t * 100.0).round() as i64),
                original_transaction_id: None,
                fiscal_data: None,
            };
            let attempt = serde_json::json!({
                "id": tx_id,
                "deviceId": did,
                "orderId": canonical_order_id,
                "transactionType": "sale",
                "amount": amount_cents,
                "currency": currency,
                "status": "processing",
                "startedAt": started,
                "receiptData": { "directSaleAdmissionVersion": 1,
                    "tipAllocation": options.get("tipAllocation"), "tableSessionId": options.get("tableSessionId"),
                    "tableAllocation": options.get("tableAllocation"),
                    "requestReference": options.get("reference").and_then(|v| v.as_str()) },
            });
            // The row and its order binding survive before the hardware can
            // move money. A failed reservation never reaches the device.
            // The card exchange runs on the blocking pool inside this seam.
            let dispatched = dispatch_after_durable_direct_sale(
                &db,
                &attempt,
                canonical_order_id.as_deref(),
                || mgr.process_transaction_offloaded(did, request),
            )
            .await?;
            return direct_sale_answer(&app, &db, &tx_id, did, amount, &options, dispatched);
        }
    }

    let error = resolved_device_id
        .as_ref()
        .map(|did| format!("ECR device '{did}' is not connected"))
        .unwrap_or_else(|| "No ECR device connected".to_string());
    let _ = app.emit(
        "ecr_event_error",
        serde_json::json!({ "error": error, "deviceId": resolved_device_id }),
    );
    Ok(serde_json::json!({
        "success": false,
        "error": error,
        "options": options
    }))
}

/// Founder 01/11/2026: what a split on a cart shows for its checkout's card SALE (see
/// [`checkout_direct_sale_projection`]).
#[tauri::command]
pub async fn ecr_checkout_direct_sale(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_checkout_direct_sale", move || {
        let checkout = arg0
            .as_ref()
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("checkoutRequestId").and_then(|v| v.as_str()))
            })
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 255)
            .ok_or("CHECKOUT_REQUEST_ID_REQUIRED")?
            .to_string();
        let db = app.state::<db::DbState>();
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        Ok(serde_json::json!({
            "success": true,
            "directSale": checkout_direct_sale_projection(&conn, &checkout)?,
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_process_refund(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Card,
    );
    let parsed = parse_amount_and_options_payload(arg0, arg1);
    let amount = parsed.amount;
    let amount_cents = validate_ecr_amount(amount)?;
    let options = parsed.options;
    let device_id = options
        .get("deviceId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let order_id = options
        .get("orderId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let original_tx_id = options
        .get("originalTransactionId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let currency = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let original = original_tx_id
            .as_deref()
            .map(|id| original_ecr_currency(&conn, id))
            .transpose()?;
        original
            .or_else(|| {
                options
                    .get("currency")
                    .and_then(Value::as_str)
                    .and_then(crate::fiscal::payload_builder::normalize_currency_code)
            })
            .ok_or("PAYMENT_CURRENCY_UNAVAILABLE")?
    };

    let _ = app.emit(
        "ecr_event_transaction_started",
        serde_json::json!({ "type": "refund", "amount": amount }),
    );

    let tx_id = format!("txn-{}", uuid::Uuid::new_v4());
    let started = chrono::Utc::now().to_rfc3339();

    let resolved_device_id = if let Some(ref did) = device_id {
        Some(did.clone())
    } else {
        mgr.connected_device_ids().into_iter().next()
    };

    if let Some(ref did) = resolved_device_id {
        if let Some(refusal) = refuse_unadmitted_device(&db, did)? {
            let _ = app.emit(
                "ecr_event_error",
                serde_json::json!({ "error": refusal["error"], "deviceId": did }),
            );
            return Ok(refusal);
        }
        if mgr.is_connected(did) {
            let request = ecr::protocol::TransactionRequest {
                transaction_id: tx_id.clone(),
                transaction_type: ecr::protocol::TransactionType::Refund,
                amount: amount_cents,
                currency: currency.clone(),
                order_id: order_id.clone(),
                tip_amount: None,
                original_transaction_id: original_tx_id,
                fiscal_data: None,
            };
            match mgr.process_transaction_offloaded(did, request).await {
                Ok(resp) => {
                    let status_str = format!("{:?}", resp.status).to_lowercase();
                    let transaction = serde_json::json!({
                        "id": resp.transaction_id,
                        "amount": amount,
                        "status": status_str,
                        "authorizationCode": resp.authorization_code,
                        "terminalReference": resp.terminal_reference,
                        "errorMessage": resp.error_message,
                    });
                    let conn = db.conn.lock().map_err(|e| e.to_string())?;
                    let _ = db::ecr_insert_transaction(
                        &conn,
                        &serde_json::json!({
                            "id": resp.transaction_id,
                            "deviceId": did,
                            "orderId": order_id,
                            "transactionType": "refund",
                            "amount": amount_cents,
                            "currency": currency,
                            "status": status_str,
                            "authorizationCode": resp.authorization_code,
                            "terminalReference": resp.terminal_reference,
                            "errorMessage": resp.error_message,
                            "rawResponse": resp.raw_response,
                            "startedAt": resp.started_at,
                            "completedAt": resp.completed_at,
                        }),
                    );
                    let _ = app.emit("ecr_event_transaction_completed", transaction.clone());
                    return Ok(serde_json::json!({
                        "success": status_str == "approved",
                        "transaction": transaction,
                        "options": options
                    }));
                }
                Err(e) => {
                    let conn = db.conn.lock().map_err(|e| e.to_string())?;
                    let _ = db::ecr_insert_transaction(
                        &conn,
                        &serde_json::json!({
                            "id": tx_id,
                            "deviceId": did,
                            "orderId": order_id,
                            "transactionType": "refund",
                            "amount": amount_cents,
                            "currency": currency,
                            "status": "error",
                            "errorMessage": e,
                            "startedAt": started,
                            "completedAt": chrono::Utc::now().to_rfc3339(),
                        }),
                    );
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": e,
                        "options": options
                    }));
                }
            }
        }
    }

    let error = resolved_device_id
        .as_ref()
        .map(|did| format!("ECR device '{did}' is not connected"))
        .unwrap_or_else(|| "No ECR device connected".to_string());
    let _ = app.emit(
        "ecr_event_error",
        serde_json::json!({ "error": error, "deviceId": resolved_device_id }),
    );
    Ok(serde_json::json!({
        "success": false,
        "error": error,
        "options": options
    }))
}

#[tauri::command]
pub async fn ecr_void_transaction(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Card,
    );
    let parsed = parse_void_transaction_payload(arg0, arg1)?;
    let txid = parsed.transaction_id;
    if txid.trim().is_empty() {
        let _ = app.emit(
            "ecr_event_error",
            serde_json::json!({ "error": "Missing transactionId" }),
        );
        return Err("Missing transactionId".into());
    }
    // If a device is specified and connected, try to void through protocol
    if let Some(ref did) = parsed.device_id {
        if let Some(refusal) = refuse_unadmitted_device(&db, did)? {
            return Ok(refusal);
        }
        if mgr.is_connected(did) {
            let request = ecr::protocol::TransactionRequest {
                transaction_id: format!("void-{}", uuid::Uuid::new_v4()),
                transaction_type: ecr::protocol::TransactionType::Void,
                amount: 0,
                currency: {
                    let conn = db.conn.lock().map_err(|error| error.to_string())?;
                    original_ecr_currency(&conn, &txid)?
                },
                order_id: None,
                tip_amount: None,
                original_transaction_id: Some(txid.clone()),
                fiscal_data: None,
            };
            if let Err(e) = mgr.process_transaction_offloaded(did, request).await {
                tracing::warn!("ECR void failed: {e}");
            }
        }
    }
    let _ = app.emit(
        "ecr_event_transaction_status",
        serde_json::json!({ "status": "voided", "transactionId": txid }),
    );
    Ok(serde_json::json!({
        "success": true,
        "transactionId": txid,
        "deviceId": parsed.device_id
    }))
}

#[tauri::command]
pub async fn ecr_cancel_transaction(
    arg0: Option<serde_json::Value>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Card,
    );
    let device_id = parse_optional_device_id(arg0);
    // If a device ID is provided and connected, attempt protocol-level cancel
    if let Some(ref did) = device_id {
        if mgr.is_connected(did) {
            // DeviceManager doesn't have a direct cancel yet; best-effort abort
            let _ = mgr.disconnect_device(did);
        }
    }
    let _ = app.emit(
        "ecr_event_transaction_status",
        serde_json::json!({ "status": "cancelled", "deviceId": device_id.clone() }),
    );
    Ok(serde_json::json!({
        "success": true,
        "deviceId": device_id,
        "cancelled": true
    }))
}

#[tauri::command]
pub async fn ecr_settlement(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Card,
    );
    let device_id = parse_optional_device_id(arg0);
    if let Some(ref did) = device_id {
        if let Some(refusal) = refuse_unadmitted_device(&db, did)? {
            return Ok(refusal);
        }
    }
    let _ = app.emit(
        "ecr_event_display_message",
        serde_json::json!({ "message": "Settlement started", "deviceId": device_id.clone() }),
    );
    if let Some(ref did) = device_id {
        if mgr.is_connected(did) {
            match mgr.settlement_offloaded(did).await {
                Ok(result) => {
                    return Ok(serde_json::json!({
                        "success": result.success,
                        "deviceId": did,
                        "transactionCount": result.transaction_count,
                        "totalAmount": result.total_amount,
                        "zNumber": result.z_number,
                        "errorMessage": result.error_message,
                    }));
                }
                Err(e) => {
                    return Ok(serde_json::json!({
                        "success": false,
                        "deviceId": did,
                        "error": e
                    }));
                }
            }
        }
    }
    Ok(serde_json::json!({ "success": true, "deviceId": device_id }))
}

#[tauri::command]
pub async fn ecr_get_recent_transactions(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_recent_transactions", move || {
        let db = app.state::<db::DbState>();
        let limit = parse_recent_transactions_limit(arg0);
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let transactions = db::ecr_list_transactions(&conn, None, Some(limit as u32));
        Ok(serde_json::json!({
            "success": true,
            "transactions": transactions
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_query_transactions(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_query_transactions", move || {
        let db = app.state::<db::DbState>();
        let filters = parse_query_filters_payload(arg0);
        let device_id = filters
            .get("deviceId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let limit = filters.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as u32;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let transactions = db::ecr_list_transactions(&conn, device_id.as_deref(), Some(limit));
        Ok(serde_json::json!({
            "success": true,
            "transactions": transactions
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_get_transaction_stats(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_transaction_stats", move || {
        let db = app.state::<db::DbState>();
        let filters = parse_query_filters_payload(arg0);
        let device_filter = value_str(&filters, &["deviceId", "device_id"]);
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let transactions = db::ecr_list_transactions(&conn, device_filter.as_deref(), None);
        let count = transactions.len();
        let total: i64 = transactions
            .iter()
            .filter_map(|t| t.get("amount").and_then(|v| v.as_i64()))
            .sum();
        Ok(serde_json::json!({
            "success": true,
            "count": count,
            "totalAmount": total
        }))
    })
    .await
}

#[tauri::command]
pub async fn ecr_get_transaction_for_order(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("ecr_get_transaction_for_order", move || {
        let db = app.state::<db::DbState>();
        if let Some(order_id) = parse_optional_order_id(arg0) {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let all = db::ecr_list_transactions(&conn, None, None);
            let matched = all.into_iter().find(|t| {
                t.get("orderId")
                    .and_then(|v| v.as_str())
                    .map(|oid| oid == order_id)
                    .unwrap_or(false)
            });
            return Ok(serde_json::json!({
                "success": true,
                "transaction": matched
            }));
        }
        Ok(serde_json::json!({
            "success": true,
            "transaction": serde_json::Value::Null
        }))
    })
    .await
}

// -- ECR new commands --------------------------------------------------------

#[tauri::command]
pub async fn ecr_test_connection(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
) -> Result<serde_json::Value, String> {
    let device_id = parse_required_device_id(arg0)?;

    // Load the connection config under the DB lock, then drop the guard
    // before the status inquiry below: it is synchronous device I/O (and
    // can queue behind an in-flight transaction on a connected device),
    // and the guard must not be held across the await (it is not `Send`).
    let (connection_type, connection_details, protocol_name, settings) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let device = db::ecr_get_device(&conn, &device_id)
            .ok_or_else(|| format!("Device {device_id} not found"))?;

        let connection_type = device
            .get("connectionType")
            .and_then(|v| v.as_str())
            .unwrap_or("serial_usb")
            .to_string();
        let connection_details = device
            .get("connectionDetails")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let protocol_name = device
            .get("protocol")
            .and_then(|v| v.as_str())
            .unwrap_or("generic")
            .to_string();
        let settings = device
            .get("settings")
            .cloned()
            .unwrap_or(serde_json::json!({}));

        (connection_type, connection_details, protocol_name, settings)
        // MutexGuard drops here; DB lock released.
    };

    match mgr
        .test_connection_offloaded(
            &device_id,
            &connection_type,
            &connection_details,
            &protocol_name,
            &settings,
        )
        .await
    {
        Ok(ok) => Ok(serde_json::json!({
            "success": true,
            "connected": ok
        })),
        Err(e) => Ok(serde_json::json!({
            "success": false,
            "connected": false,
            "error": e
        })),
    }
}

#[tauri::command]
pub async fn ecr_test_print(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
) -> Result<serde_json::Value, String> {
    let device_id = parse_required_device_id(arg0)?;

    // If connected, send a short test via raw bytes
    if mgr.is_connected(&device_id) {
        // Read the print mode under the DB lock, then drop the guard
        // before the printer write below: the guard must not be held
        // across the await (it is not `Send`).
        let (print_mode, store_time_zone) = {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            let device = db::ecr_get_device(&conn, &device_id)
                .ok_or_else(|| format!("Device {device_id} not found"))?;
            let print_mode = device
                .get("printMode")
                .and_then(|v| v.as_str())
                .unwrap_or("register_prints")
                .to_string();
            (
                print_mode,
                crate::store_time::resolve_store_time_zone(&conn),
            )
            // MutexGuard drops here; DB lock released.
        };

        if print_mode == "pos_sends_receipt" {
            // Build a simple ESC/POS test receipt
            let mut b = crate::escpos::EscPosBuilder::new();
            b.init();
            b.center();
            b.bold(true);
            b.text("=== TEST PRINT ===");
            b.bold(false);
            b.feed(1);
            b.text("Cash Register Test OK");
            b.feed(1);
            let now = crate::store_time::format_now(store_time_zone, "%d/%m/%Y %H:%M");
            b.text(&now);
            b.feed(3);
            b.cut();
            let data = b.build();
            mgr.send_raw_offloaded(&device_id, data).await?;
        } else {
            // A fiscal cashier must print a real, non-closing test document.
            // The old path sent a Datecs status frame to every protocol,
            // ignored errors, and then falsely reported "printed".
            mgr.x_report_offloaded(&device_id).await?;
        }

        return Ok(serde_json::json!({ "success": true, "printed": true }));
    }

    Ok(serde_json::json!({
        "success": false,
        "error": "Device not connected"
    }))
}

pub(crate) fn find_approved_fiscal_transaction(
    conn: &rusqlite::Connection,
    order_reference: &str,
) -> Result<Option<serde_json::Value>, String> {
    let persisted = conn
        .query_row(
            "SELECT id, device_id, authorization_code, terminal_reference,
                fiscal_receipt_number, card_type, card_last_four, entry_method,
                receipt_data, currency
         FROM ecr_transactions
         WHERE order_id = ?1
           AND transaction_type = 'fiscal_receipt'
           AND status = 'approved'
         ORDER BY created_at DESC
         LIMIT 1",
            rusqlite::params![order_reference],
            |row| {
                let receipt_data = row
                    .get::<_, Option<String>>(8)?
                    .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
                Ok(serde_json::json!({
                    "transactionId": row.get::<_, String>(0)?,
                    "deviceId": row.get::<_, String>(1)?,
                    "currency": row.get::<_, Option<String>>(9)?,
                    "authorizationCode": row.get::<_, Option<String>>(2)?,
                    "terminalReference": row.get::<_, Option<String>>(3)?,
                    "fiscalReceiptNumber": row.get::<_, Option<String>>(4)?,
                    "cardType": row.get::<_, Option<String>>(5)?,
                    "cardLastFour": row.get::<_, Option<String>>(6)?,
                    "entryMethod": row.get::<_, Option<String>>(7)?,
                    "intendedMethod": receipt_data
                        .as_ref()
                        .and_then(|value| value.get("intendedMethod"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                }))
            },
        )
        .optional()
        .map_err(|e| format!("find approved fiscal transaction: {e}"))?;
    if persisted.is_some() {
        return Ok(persisted);
    }

    // If the fiscal device committed but the relational ECR audit INSERT
    // failed, the checkout stores a minimal recovery marker in local_settings.
    // Consult it before contacting hardware again so a retry cannot issue a
    // duplicate fiscal receipt.
    let orphan = db::get_setting(conn, "ecr_orphaned_receipts", order_reference)
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(|value| value.get("status").and_then(|status| status.as_str()) == Some("approved"))
        .map(|value| {
            serde_json::json!({
                "transactionId": value.get("id").cloned().unwrap_or(serde_json::Value::Null),
                "deviceId": value.get("deviceId").cloned().unwrap_or(serde_json::Value::Null),
                "currency": value.get("currency").cloned().unwrap_or(serde_json::Value::Null),
                "authorizationCode": value.get("authorizationCode").cloned().unwrap_or(serde_json::Value::Null),
                "terminalReference": value.get("terminalReference").cloned().unwrap_or(serde_json::Value::Null),
                "fiscalReceiptNumber": value.get("fiscalReceiptNumber").cloned().unwrap_or(serde_json::Value::Null),
                "cardType": value.get("cardType").cloned().unwrap_or(serde_json::Value::Null),
                "cardLastFour": value.get("cardLastFour").cloned().unwrap_or(serde_json::Value::Null),
                "entryMethod": value.get("entryMethod").cloned().unwrap_or(serde_json::Value::Null),
                "intendedMethod": value
                    .get("receiptData")
                    .and_then(|data| data.get("intendedMethod"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
                "orphanedLocally": true,
            })
        });
    Ok(orphan)
}

fn find_ambiguous_fiscal_transaction(
    conn: &rusqlite::Connection,
    order_reference: &str,
) -> Result<Option<serde_json::Value>, String> {
    conn.query_row(
        "SELECT id, device_id, status, terminal_reference, error_message, raw_response
         FROM ecr_transactions
         WHERE order_id = ?1
           AND transaction_type = 'fiscal_receipt'
           AND status IN ('pending', 'processing', 'timeout')
         ORDER BY created_at DESC
         LIMIT 1",
        rusqlite::params![order_reference],
        |row| {
            let raw: Option<String> = row.get(5)?;
            Ok(serde_json::json!({
                "transactionId": row.get::<_, String>(0)?,
                "deviceId": row.get::<_, String>(1)?,
                "status": row.get::<_, String>(2)?,
                "terminalReference": row.get::<_, Option<String>>(3)?,
                "errorMessage": row.get::<_, Option<String>>(4)?,
                "rawResponse": raw.and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok()),
            }))
        },
    )
    .optional()
    .map_err(|error| format!("find ambiguous fiscal transaction: {error}"))
}

fn find_definite_failed_fiscal_transaction(
    conn: &rusqlite::Connection,
    order_reference: &str,
) -> Result<Option<serde_json::Value>, String> {
    conn.query_row(
        &format!(
            "SELECT id, device_id, status, error_message, receipt_data
         FROM ecr_transactions
         WHERE order_id = ?1
           AND transaction_type = 'fiscal_receipt'
           AND status IN ('declined', 'error', 'cancelled', 'not_sent')
           AND NOT {UNSENT_PRINT_SQL}
         ORDER BY created_at DESC LIMIT 1"
        ),
        rusqlite::params![order_reference],
        |row| {
            let receipt_data = row
                .get::<_, Option<String>>(4)?
                .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
            Ok(serde_json::json!({
                "transactionId": row.get::<_, String>(0)?,
                "deviceId": row.get::<_, String>(1)?,
                "status": row.get::<_, String>(2)?,
                "errorMessage": row.get::<_, Option<String>>(3)?,
                "notSentReason":receipt_data.as_ref()
                    .filter(|value| value["dispatchProof"] == "not_sent")
                    .and_then(|value|value.get("notSentReason")),
                "intendedMethod": receipt_data
                    .as_ref()
                    .and_then(|value| value.get("intendedMethod"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            }))
        },
    )
    .optional()
    .map_err(|error| format!("find definite failed fiscal transaction: {error}"))
}

fn outstanding_definite_failure_retry_response(
    transaction: serde_json::Value,
) -> serde_json::Value {
    if let Some(mut refusal) = transaction["notSentReason"]
        .as_str()
        .and_then(fiscal_refusal)
    {
        refusal["deduplicated"] = serde_json::json!(true);
        return refusal;
    }
    let error = transaction
        .get("errorMessage")
        .cloned()
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| serde_json::json!("The prior fiscal attempt was not approved"));
    serde_json::json!({
        "success": false,
        "approved": false,
        "deduplicated": true,
        "requiresReconciliation": false,
        "error": error,
        "transaction": transaction,
    })
}

fn validate_existing_outstanding_approval(
    existing: &serde_json::Value,
    intended_method: &str,
    prior_completed_payments: &[serde_json::Value],
) -> Result<(), String> {
    let approved_method = existing
        .get("intendedMethod")
        .and_then(|value| value.as_str());
    let method_matches = approved_method == Some(intended_method);
    let ledger_already_contains_approval = existing
        .get("transactionId")
        .and_then(|value| value.as_str())
        .is_some_and(|transaction_id| {
            prior_completed_payments.iter().any(|payment| {
                payment.get("status").and_then(|value| value.as_str()) == Some("completed")
                    && payment
                        .get("transactionRef")
                        .and_then(|value| value.as_str())
                        == Some(transaction_id)
            })
        });
    if method_matches && !ledger_already_contains_approval {
        Ok(())
    } else {
        Err(
            "A prior outstanding fiscal approval does not match this collection. Reconcile it before retrying."
                .to_string(),
        )
    }
}

fn outstanding_approval_retry_response(
    existing: &serde_json::Value,
    intended_method: &str,
    prior_completed_payments: &[serde_json::Value],
) -> serde_json::Value {
    match validate_existing_outstanding_approval(
        existing,
        intended_method,
        prior_completed_payments,
    ) {
        Ok(()) => serde_json::json!({
            "success": true,
            "approved": true,
            "deduplicated": true,
            "orphanedLocally": existing
                .get("orphanedLocally")
                .cloned()
                .unwrap_or(serde_json::json!(false)),
            "transaction": existing,
        }),
        Err(error) => serde_json::json!({
            "success": false,
            "approved": false,
            "requiresReconciliation": true,
            "error": error,
            "transaction": existing,
        }),
    }
}

pub(crate) fn fiscal_refusal(reason: &str) -> Option<Value> {
    use ecr::fiscal::{MANUAL_ISSUE, RECORDED_CARD, VAT_MISSING, VAT_UNREADABLE};
    let (key, rate) = reason
        .split_once(':')
        .map_or((reason, None), |(k, r)| (k, Some(r)));
    let error = match (key, rate) {
        (ecr::fiscal::CARD_TIP,None) => "The register did not charge the card. Charge the total including the tip once on the terminal and issue the receipt without the tip.".to_string(),
        (RECORDED_CARD, None) => "The card payment is already recorded. Issue the receipt on the cash register.".to_string(),
        (VAT_UNREADABLE, None) => "The VAT table could not be read. Check the cash register settings.".to_string(),
        (MANUAL_ISSUE, None) => "The receipt was not sent. Issue it on the cash register.".to_string(),
        (VAT_MISSING, Some(rate)) if rate.parse::<f64>().is_ok_and(|n|
            (0.0..=100.0).contains(&n) && n.to_string() == rate) =>
            format!("The cash register has no {rate}% VAT rate. Add it to the VAT table in the cash register settings."),
        _ => return None,
    };
    Some(
        serde_json::json!({"success":false,"approved":false,"requiresReconciliation":false,
        "error":error,"errorKey":key,"rate":rate}),
    )
}

pub(crate) fn proven_unsent_reason(reason: Option<&str>) -> bool {
    matches!(reason, Some("disconnected" | "invalid_print_mode"))
        || reason.and_then(fiscal_refusal).is_some()
}

fn unsent_checkout(reason: &str, method: &str) -> Value {
    let mut refusal = fiscal_refusal(reason)
        .unwrap_or_else(|| fiscal_refusal(ecr::fiscal::MANUAL_ISSUE).unwrap());
    // The cashier collects a tipped card manually when the register cannot.
    refusal["skipped"] = serde_json::json!(method == "cash" || reason == ecr::fiscal::CARD_TIP);
    refusal
}

// A split or table collection has no register dispatch. Never start one just for the tip.
pub(super) fn split_tip_instruction(
    conn: &rusqlite::Connection,
    mgr: &ecr::DeviceManager,
) -> Option<Value> {
    if mgr.connected_device_ids().is_empty() {
        return None;
    }
    let register = db::ecr_get_default_device(conn, Some("cash_register"))?;
    mgr.is_connected(register["id"].as_str()?)
        .then(|| unsent_checkout(ecr::fiscal::CARD_TIP, "card"))
}

// Older print-only attempts have no purpose field or initial checkout identity.
pub(crate) const UNSENT_PRINT_SQL: &str = "(status='not_sent' AND amount=0
    AND transaction_type='fiscal_receipt' AND fiscal_receipt_number IS NULL
    AND instr(order_id,':collect-outstanding:')=0
    AND CASE WHEN json_valid(receipt_data) THEN
        json_extract(receipt_data,'$.dispatchProof') IS 'not_sent'
        AND json_type(receipt_data,'$.initialFiscalAttempt') IS NULL
        AND json_type(receipt_data,'$.intendedMethod') IS NULL
        AND COALESCE(json_extract(receipt_data,'$.purpose'),'print')='print'
        ELSE 0 END)";

fn save_unsent_receipt(
    conn: &rusqlite::Connection,
    device_id: &str,
    order_id: &str,
    reason: &str,
    generation: &str,
) -> Result<(), String> {
    let purpose = if order_id.contains(":collect-outstanding:") {
        "collection"
    } else {
        "print"
    };
    let id =
        outstanding_fiscal_transaction_id(&format!("{purpose}:{order_id}:{generation}:{reason}"));
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE id=?1)",
            [&id],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let now = chrono::Utc::now().to_rfc3339();
    db::ecr_insert_transaction(
        conn,
        &serde_json::json!({
            "id":id,"deviceId":device_id,"orderId":order_id,
            "transactionType":"fiscal_receipt","status":"not_sent","amount":0,
            "errorMessage":reason,"startedAt":now,"completedAt":now,
            "receiptData":{"dispatchProof":"not_sent","notSentReason":reason,"purpose":purpose,"ledgerGeneration":generation}
        }),
    )
}

fn outstanding_fiscal_build_failure(error: String) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "approved": false,
        "requiresReconciliation": true,
        "error": error,
    })
}

fn find_unreconciled_outstanding_fiscal_attempt(
    conn: &rusqlite::Connection,
    order_id: &str,
    completed_payments: &[serde_json::Value],
    current_reference: Option<&str>,
) -> Result<Option<serde_json::Value>, String> {
    let reference_prefix = format!("{order_id}:collect-outstanding:");
    let completed_refs: std::collections::HashSet<&str> = completed_payments
        .iter()
        .filter(|payment| {
            payment.get("status").and_then(|value| value.as_str()) == Some("completed")
        })
        .filter_map(|payment| {
            payment
                .get("transactionRef")
                .and_then(|value| value.as_str())
        })
        .collect();
    let mut stmt = conn
        .prepare(
            "SELECT id, order_id, status, error_message, raw_response, receipt_data
             FROM ecr_transactions
             WHERE substr(order_id, 1, length(?1)) = ?1
               AND transaction_type = 'fiscal_receipt'
               AND status IN ('approved', 'pending', 'processing', 'timeout')
             ORDER BY created_at DESC",
        )
        .map_err(|error| format!("prepare outstanding fiscal reconciliation guard: {error}"))?;
    let candidates = stmt
        .query_map(rusqlite::params![reference_prefix], |row| {
            let raw_response = row
                .get::<_, Option<String>>(4)?
                .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
            let receipt_data = row
                .get::<_, Option<String>>(5)?
                .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
            Ok(serde_json::json!({
                "transactionId": row.get::<_, String>(0)?,
                "orderReference": row.get::<_, String>(1)?,
                "status": row.get::<_, String>(2)?,
                "errorMessage": row.get::<_, Option<String>>(3)?,
                "rawResponse": raw_response,
                "intendedMethod": receipt_data
                    .as_ref()
                    .and_then(|value| value.get("intendedMethod"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            }))
        })
        .map_err(|error| format!("query outstanding fiscal reconciliation guard: {error}"))?;
    let mut exact_retry_candidate: Option<serde_json::Value> = None;
    for candidate in candidates {
        let candidate = candidate
            .map_err(|error| format!("read outstanding fiscal reconciliation guard: {error}"))?;
        let transaction_id = candidate
            .get("transactionId")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        if completed_refs.contains(transaction_id) {
            continue;
        }
        let is_exact_retry = current_reference.is_some_and(|reference| {
            candidate
                .get("orderReference")
                .and_then(|value| value.as_str())
                == Some(reference)
        });
        if is_exact_retry {
            if let Some(existing) = exact_retry_candidate.as_ref() {
                let existing_id = existing
                    .get("transactionId")
                    .and_then(|value| value.as_str());
                let candidate_id = candidate
                    .get("transactionId")
                    .and_then(|value| value.as_str());
                if existing_id != candidate_id {
                    let mut conflict = candidate;
                    conflict["multipleUnreconciledAttempts"] = serde_json::json!(true);
                    return Ok(Some(conflict));
                }
            } else {
                exact_retry_candidate = Some(candidate);
            }
        } else {
            // Any other unreconciled generation/attempt wins over an exact
            // retry candidate. Otherwise a newer exact row could hide an
            // older approved receipt and allow a second hardware charge.
            return Ok(Some(candidate));
        }
    }

    let mut orphan_stmt = conn
        .prepare(
            "SELECT setting_key, setting_value
             FROM local_settings
             WHERE setting_category = 'ecr_orphaned_receipts'
               AND substr(setting_key, 1, length(?1)) = ?1
             ORDER BY updated_at DESC",
        )
        .map_err(|error| format!("prepare outstanding orphan reconciliation guard: {error}"))?;
    let orphans = orphan_stmt
        .query_map(rusqlite::params![reference_prefix], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("query outstanding orphan reconciliation guard: {error}"))?;
    for orphan in orphans {
        let (reference, raw) =
            orphan.map_err(|error| format!("read outstanding orphan guard: {error}"))?;
        let value = serde_json::from_str::<serde_json::Value>(&raw).unwrap_or_default();
        let transaction_id = value
            .get("id")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        if completed_refs.contains(transaction_id) {
            continue;
        }
        let candidate = serde_json::json!({
            "transactionId": transaction_id,
            "orderReference": reference,
            "status": value.get("status").cloned().unwrap_or_else(|| serde_json::json!("approved")),
            "intendedMethod": value
                .get("receiptData")
                .and_then(|data| data.get("intendedMethod"))
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            "orphanedLocally": true,
        });
        if current_reference == Some(reference.as_str()) {
            if let Some(existing) = exact_retry_candidate.as_ref() {
                let existing_id = existing
                    .get("transactionId")
                    .and_then(|value| value.as_str());
                let candidate_id = candidate
                    .get("transactionId")
                    .and_then(|value| value.as_str());
                if existing_id != candidate_id {
                    let mut conflict = candidate;
                    conflict["multipleUnreconciledAttempts"] = serde_json::json!(true);
                    return Ok(Some(conflict));
                }
            } else {
                exact_retry_candidate = Some(candidate);
            }
        } else {
            return Ok(Some(candidate));
        }
    }
    Ok(exact_retry_candidate)
}

fn outstanding_fiscal_transaction_id(order_reference: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"the-small/outstanding-fiscal-attempt/v1\0");
    digest.update(order_reference.as_bytes());
    let bytes: [u8; 32] = digest.finalize().into();
    format!(
        "fiscal-outstanding-{}",
        crate::payments::settlement_generation_token(&bytes)
    )
}

pub(crate) fn outstanding_fiscal_payload_fingerprint(
    order: &serde_json::Value,
) -> Result<[u8; 32], String> {
    let items = order
        .get("items")
        .and_then(serde_json::Value::as_array)
        .ok_or("Order has no fiscal items array")?;
    let total = order
        .get("total_amount")
        .or_else(|| order.get("totalAmount"))
        .or_else(|| order.get("total"))
        .and_then(serde_json::Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or("Order has no finite fiscal total")?;
    let mut canonical_items = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let name = ["name", "name_en", "product_name", "title"]
            .into_iter()
            .find_map(|key| item.get(key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("Fiscal item {index} has no name"))?;
        let quantity = ["quantity", "qty"]
            .into_iter()
            .find_map(|key| item.get(key).and_then(serde_json::Value::as_f64))
            .filter(|value| value.is_finite() && *value > 0.0)
            .ok_or_else(|| format!("Fiscal item {index} has no valid quantity"))?;
        let price = ["price", "unitPrice", "unit_price"]
            .into_iter()
            .find_map(|key| item.get(key).and_then(serde_json::Value::as_f64))
            .or_else(|| {
                ["totalPrice", "total_price"]
                    .into_iter()
                    .find_map(|key| item.get(key).and_then(serde_json::Value::as_f64))
                    .map(|value| value / quantity)
            })
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or_else(|| format!("Fiscal item {index} has no valid price"))?;
        if price == 0.0 {
            continue;
        }
        let tax_rate = item
            .get("taxRate")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite());
        let discount = ["discount", "discountAmount"]
            .into_iter()
            .find_map(|key| item.get(key).and_then(serde_json::Value::as_f64))
            .filter(|value| value.is_finite() && *value >= 0.0);
        canonical_items.push(serde_json::json!({
            "name": name,
            "quantity": quantity,
            "priceCents": crate::money::Cents::round_half_even(price).as_i64(),
            "taxRate": tax_rate,
            "discountCents": discount
                .map(|value| crate::money::Cents::round_half_even(value).as_i64()),
        }));
    }
    let encoded = serde_json::to_vec(&serde_json::json!({
        "items": canonical_items,
        "totalCents": crate::money::Cents::round_half_even(total).as_i64(),
    }))
    .map_err(|error| format!("encode outstanding fiscal order inputs: {error}"))?;
    let mut digest = Sha256::new();
    digest.update(b"the-small/outstanding-fiscal-order/v1\0");
    digest.update(encoded);
    Ok(digest.finalize().into())
}

pub(crate) fn fiscal_receipt_data_fingerprint(
    data: &ecr::protocol::FiscalReceiptData,
) -> Result<[u8; 32], String> {
    let encoded = serde_json::to_vec(data)
        .map_err(|error| format!("encode outstanding fiscal payload: {error}"))?;
    let mut digest = Sha256::new();
    digest.update(b"the-small/outstanding-fiscal-receipt/v1\0");
    digest.update(encoded);
    Ok(digest.finalize().into())
}

pub(crate) fn completed_payment_fingerprint(
    completed_payments: &[serde_json::Value],
) -> Result<[u8; 32], String> {
    let normalized: Vec<serde_json::Value> = completed_payments
        .iter()
        .filter(|payment| {
            payment.get("status").and_then(serde_json::Value::as_str) == Some("completed")
        })
        .map(|payment| {
            serde_json::json!({
                "id": payment.get("id"),
                "method": payment.get("method"),
                "amount": payment.get("amount"),
                "transactionRef": payment.get("transactionRef"),
                "paymentOrigin": payment.get("paymentOrigin"),
                "refundedAmount": payment.get("refundedAmount"),
                "remainingRefundable": payment.get("remainingRefundable"),
            })
        })
        .collect();
    let encoded = serde_json::to_vec(&normalized)
        .map_err(|error| format!("encode outstanding payment generation: {error}"))?;
    let mut digest = Sha256::new();
    digest.update(b"the-small/outstanding-payment-generation/v1\0");
    digest.update(encoded);
    Ok(digest.finalize().into())
}

pub(crate) fn load_authoritative_outstanding_fiscal_order(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<serde_json::Value, String> {
    // The discount and delivery fee are read as `sync::get_order_by_id`
    // reports them, so the register lines built here (07/10/2026: the
    // discount share and the 13% delivery line) equal the ones the checkout
    // built from that order.
    conn.query_row(
        "SELECT items,
                COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0),
                discount_amount, discount_percentage, delivery_fee, subtotal, tip_amount
         FROM orders WHERE id = ?1",
        rusqlite::params![order_id],
        |row| {
            let items_raw: String = row.get(0)?;
            let items = serde_json::from_str::<serde_json::Value>(&items_raw)
                .unwrap_or_else(|_| serde_json::json!([]));
            let total_cents: i64 = row.get(1)?;
            Ok(serde_json::json!({
                "items": items,
                "totalAmount": crate::money::Cents::new(total_cents).to_f64_dp2(),
                "discountAmount": row.get::<_, Option<f64>>(2)?,
                "discountPercentage": row.get::<_, Option<f64>>(3)?,
                "deliveryFee": row.get::<_, Option<f64>>(4)?,
                "subtotal": row.get::<_, Option<f64>>(5)?,
                "tipAmount": row.get::<_, Option<f64>>(6)?,
            }))
        },
    )
    .map_err(|error| format!("load authoritative outstanding fiscal order: {error}"))
}

fn verify_authoritative_outstanding_fiscal_payload(
    conn: &rusqlite::Connection,
    order_id: &str,
    expected_order_fingerprint: &[u8; 32],
    expected_fiscal: &ecr::protocol::FiscalReceiptData,
    expected_completed_payments: &[serde_json::Value],
    intended_payment: &serde_json::Value,
    tax_rates: &[ecr::protocol::TaxRateConfig],
    operator_id: Option<&str>,
) -> Result<(), String> {
    let current_order = load_authoritative_outstanding_fiscal_order(conn, order_id)?;
    if &outstanding_fiscal_payload_fingerprint(&current_order)? != expected_order_fingerprint {
        return Err(
            "Outstanding fiscal payload changed before reservation; refresh and retry".to_string(),
        );
    }
    let current_settlement = crate::payments::load_order_settlement_snapshot(conn, order_id)?;
    if completed_payment_fingerprint(&current_settlement.completed_payments)?
        != completed_payment_fingerprint(expected_completed_payments)?
    {
        return Err(
            "Outstanding payment ledger changed before fiscal reservation; refresh and retry"
                .to_string(),
        );
    }
    let current_fiscal = ecr::fiscal::build_fiscal_data_for_outstanding_checkout(
        &current_order,
        &current_settlement.completed_payments,
        intended_payment,
        tax_rates,
        operator_id,
        &ecr::fiscal::FiscalLineContext::load(conn),
    )
    .map_err(|error| format!("Outstanding fiscal payload changed: {error}"))?;
    if fiscal_receipt_data_fingerprint(&current_fiscal)?
        != fiscal_receipt_data_fingerprint(expected_fiscal)?
    {
        return Err(
            "Outstanding fiscal payload changed before reservation; refresh and retry".to_string(),
        );
    }
    Ok(())
}

fn reject_existing_unresolved_outstanding_attempt(
    conn: &rusqlite::Connection,
    attempt: &serde_json::Value,
) -> Result<(), String> {
    let attempt_id = attempt
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("Outstanding fiscal attempt has no durable identity")?;
    let order_reference = attempt
        .get("orderId")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("Outstanding fiscal attempt has no order reference")?;
    let (order_id, generation) = order_reference
        .split_once(":collect-outstanding:")
        .ok_or("Outstanding fiscal attempt has an invalid order reference")?;
    if order_id.is_empty() || generation.is_empty() {
        return Err("Outstanding fiscal attempt has an invalid order reference".to_string());
    }
    let reference_prefix = format!("{order_id}:collect-outstanding:");
    let existing_attempt_id = conn
        .query_row(
            "SELECT et.id
             FROM ecr_transactions et
             WHERE et.transaction_type = 'fiscal_receipt'
               AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
               AND substr(et.order_id, 1, length(?1)) = ?1
               AND NOT EXISTS (
                 SELECT 1 FROM order_payments represented
                 WHERE represented.order_id = ?2
                   AND represented.status = 'completed'
                   AND represented.transaction_ref = et.id
                   AND represented.idempotency_key = et.id
               )
             ORDER BY et.created_at ASC, et.id ASC
             LIMIT 1",
            rusqlite::params![reference_prefix, order_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("inspect unresolved outstanding fiscal attempt: {error}"))?;

    if existing_attempt_id.is_some() {
        let same_attempt = existing_attempt_id.as_deref() == Some(attempt_id);
        return Err(if same_attempt {
            "An unresolved outstanding fiscal attempt already exists for this request; reconciliation is required before retrying"
                .to_string()
        } else {
            "An unresolved outstanding fiscal attempt already exists for this order; reconciliation is required before another device request"
                .to_string()
        });
    }
    Ok(())
}

async fn dispatch_after_durable_outstanding_attempt<T, Verify, Dispatch, DispatchFuture>(
    db: &db::DbState,
    attempt: &serde_json::Value,
    verify: Verify,
    dispatch: Dispatch,
) -> Result<T, String>
where
    Verify: FnOnce(&rusqlite::Connection) -> Result<(), String>,
    Dispatch: FnOnce() -> DispatchFuture,
    DispatchFuture: std::future::Future<Output = T>,
{
    {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        db::with_full_sync(&conn, |conn| {
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(|error| format!("begin durable outstanding attempt: {error}"))?;
            let result = reject_existing_unresolved_outstanding_attempt(conn, attempt)
                .and_then(|()| {
                    let reference = attempt
                        .get("orderId")
                        .and_then(serde_json::Value::as_str)
                        .ok_or("Outstanding fiscal attempt has no order reference")?;
                    let order_id = reference
                        .split_once(":collect-outstanding:")
                        .map(|(order_id, _)| order_id)
                        .ok_or("Outstanding fiscal attempt has no order identity")?;
                    direct_sale_admission(conn, order_id, None)
                })
                .and_then(|()| verify(conn))
                .and_then(|()| db::ecr_insert_transaction(conn, attempt));
            match result {
                Ok(()) => conn
                    .execute_batch("COMMIT")
                    .map_err(|error| format!("commit durable outstanding attempt: {error}")),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
        .map_err(|error| format!("persist outstanding fiscal attempt: {error}"))?;
    }
    Ok(dispatch().await)
}

fn persist_outstanding_attempt_outcome(
    db: &db::DbState,
    transaction: &serde_json::Value,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    db::with_full_sync(&conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| format!("begin outstanding outcome: {error}"))?;
        match db::ecr_update_transaction_outcome(conn, transaction) {
            Ok(()) => conn
                .execute_batch("COMMIT")
                .map_err(|error| format!("commit outstanding outcome: {error}")),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
}

fn initial_fiscal_identity(
    conn: &rusqlite::Connection,
    order_reference: &str,
    order: &serde_json::Value,
    payment: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    if order_reference.trim().is_empty() {
        return Err("Initial fiscal checkout has no original request identity".into());
    }
    let scope = crate::table_session_cache::current_scope(conn)?;
    let mut digest = Sha256::new();
    digest.update(b"the-small/initial-fiscal-request/v1\0");
    // Persistence timestamps can be reconstructed between attempts. They do
    // not change the receipt; amounts, scope, items and all other input remain
    // part of the immutable request fingerprint.
    fn without_timestamps(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(fields) => serde_json::Value::Object(
                fields
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(
                            key.as_str(),
                            "createdAt" | "created_at" | "updatedAt" | "updated_at"
                        )
                    })
                    .map(|(key, value)| (key.clone(), without_timestamps(value)))
                    .collect(),
            ),
            serde_json::Value::Array(values) => {
                serde_json::Value::Array(values.iter().map(without_timestamps).collect())
            }
            _ => value.clone(),
        }
    }
    digest.update(
        serde_json::to_vec(&serde_json::json!({"order":without_timestamps(order),"payment":without_timestamps(payment)}))
            .map_err(|error| error.to_string())?,
    );
    let fingerprint: [u8; 32] = digest.finalize().into();
    Ok(serde_json::json!({
        "version":1,"organizationId":scope.organization,"branchId":scope.branch,
        "terminalId":scope.terminal,"ownerTerminalId":scope.owner,
        "orderReference":order_reference,
        "requestFingerprint":crate::payments::settlement_generation_token(&fingerprint),
    }))
}

fn verify_initial_fiscal_scope(
    conn: &rusqlite::Connection,
    identity: &serde_json::Value,
) -> Result<(), String> {
    let scope = crate::table_session_cache::current_scope(conn)?;
    if identity["organizationId"] != scope.organization
        || identity["branchId"] != scope.branch
        || identity["terminalId"] != scope.terminal
        || identity["ownerTerminalId"] != scope.owner
    {
        return Err(
            "The original fiscal terminal binding changed; reconciliation is required".into(),
        );
    }
    Ok(())
}

fn initial_fiscal_transaction_id(identity: &serde_json::Value) -> String {
    let mut digest = Sha256::new();
    digest.update(b"the-small/initial-fiscal-attempt/v1\0");
    for key in [
        "organizationId",
        "branchId",
        "terminalId",
        "ownerTerminalId",
        "orderReference",
    ] {
        digest.update(identity[key].as_str().unwrap_or_default().as_bytes());
        digest.update([0]);
    }
    let fingerprint: [u8; 32] = digest.finalize().into();
    format!(
        "fiscal-initial-{}",
        crate::payments::settlement_generation_token(&fingerprint)
    )
}

fn verify_initial_fiscal_identity(
    conn: &rusqlite::Connection,
    identity: &serde_json::Value,
) -> Result<(), String> {
    let mut statement = conn.prepare(
        "SELECT receipt_data FROM ecr_transactions WHERE order_id=?1 AND transaction_type='fiscal_receipt'",
    ).map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(
            [identity["orderReference"].as_str().unwrap_or_default()],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(|error| error.to_string())?;
    for row in rows {
        if let Some(saved) = row
            .map_err(|error| error.to_string())?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|receipt| receipt.get("initialFiscalAttempt").cloned())
        {
            if saved != *identity {
                return Err("The original fiscal checkout scope or payload changed; reconciliation is required".into());
            }
        }
    }
    Ok(())
}

fn reserve_initial_fiscal_attempt(
    db: &db::DbState,
    attempt: &serde_json::Value,
    identity: &serde_json::Value,
) -> Result<(), String> {
    {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        db::with_full_sync(&conn, |conn| {
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(|error| error.to_string())?;
            let result = (|| {
                let scope = crate::table_session_cache::current_scope(conn)?;
                if identity["organizationId"] != scope.organization
                    || identity["branchId"] != scope.branch
                    || identity["terminalId"] != scope.terminal
                    || identity["ownerTerminalId"] != scope.owner
                    || attempt["id"] != initial_fiscal_transaction_id(identity)
                    || attempt["orderId"] != identity["orderReference"]
                    || attempt["receiptData"]["initialFiscalAttempt"] != *identity
                    || !(attempt["status"] == "processing"
                        || (attempt["status"] == "not_sent"
                            && attempt["receiptData"]["dispatchProof"] == "not_sent"
                            && proven_unsent_reason(
                                attempt["receiptData"]["notSentReason"].as_str(),
                            )))
                    || attempt["transactionType"] != "fiscal_receipt"
                {
                    return Err("Initial fiscal reservation identity changed".into());
                }
                verify_initial_fiscal_identity(conn, identity)?;
                let exists: bool = conn.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id=?1 AND transaction_type='fiscal_receipt' AND NOT {UNSENT_PRINT_SQL})"),
                    [identity["orderReference"].as_str().unwrap_or_default()],|row|row.get(0))
                    .map_err(|error|error.to_string())?;
                if exists {
                    return Err("An original fiscal attempt already exists; reconcile it without another device request".into());
                }
                if let Some(order_id) = crate::resolve_order_id(
                    conn,
                    identity["orderReference"].as_str().unwrap_or_default(),
                ) {
                    direct_sale_admission(conn, &order_id, None)?;
                }
                db::ecr_insert_transaction(conn, attempt)
            })();
            match result {
                Ok(()) => {
                    let committed = conn
                        .execute_batch("COMMIT")
                        .map_err(|error| error.to_string());
                    if committed.is_err() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    committed
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })?;
    }
    Ok(())
}

async fn dispatch_after_durable_initial_attempt<T, Dispatch, DispatchFuture>(
    db: &db::DbState,
    attempt: &serde_json::Value,
    identity: &serde_json::Value,
    dispatch: Dispatch,
) -> Result<T, String>
where
    Dispatch: FnOnce() -> DispatchFuture,
    DispatchFuture: std::future::Future<Output = T>,
{
    if attempt["status"] != "processing" {
        return Err("Only a newly reserved processing attempt may reach the fiscal device".into());
    }
    reserve_initial_fiscal_attempt(db, attempt, identity)?;
    Ok(dispatch().await)
}

pub(crate) fn persist_initial_not_sent(
    db: &db::DbState,
    identity: &serde_json::Value,
    device_id: &str,
    intended_method: &str,
    reason: &str,
) -> Result<(), String> {
    let currency = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        crate::fiscal::payload_builder::resolve_store_currency_code(&conn)
            .unwrap_or_else(|| "UNKNOWN".to_string())
    };
    reserve_initial_fiscal_attempt(
        db,
        &serde_json::json!({
            "id":initial_fiscal_transaction_id(identity),"deviceId":device_id,
            "orderId":identity["orderReference"],"transactionType":"fiscal_receipt",
            "amount":0,"currency":currency,"status":"not_sent",
            "receiptData":{"initialFiscalAttempt":identity,"intendedMethod":intended_method,
                "dispatchProof":"not_sent","notSentReason":reason},
            "startedAt":chrono::Utc::now().to_rfc3339(),"completedAt":chrono::Utc::now().to_rfc3339(),
        }),
        identity,
    )
}

fn persist_initial_attempt_outcome(
    db: &db::DbState,
    outcome: &serde_json::Value,
    identity: &serde_json::Value,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    db::with_full_sync(&conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| error.to_string())?;
        let result = (|| {
            verify_initial_fiscal_scope(conn, identity)?;
            let (status, raw): (String, String) = conn.query_row(
                "SELECT status,receipt_data FROM ecr_transactions WHERE id=?1 AND order_id=?2 AND transaction_type='fiscal_receipt'",
                rusqlite::params![initial_fiscal_transaction_id(identity),identity["orderReference"].as_str()],
                |row|Ok((row.get(0)?,row.get(1)?))).map_err(|error|error.to_string())?;
            let receipt: serde_json::Value =
                serde_json::from_str(&raw).map_err(|error| error.to_string())?;
            if status != "processing"
                || receipt["initialFiscalAttempt"] != *identity
                || outcome["id"] != initial_fiscal_transaction_id(identity)
                || !matches!(
                    outcome["status"].as_str(),
                    Some("approved" | "timeout" | "declined" | "error" | "cancelled")
                )
            {
                return Err(
                    "Initial fiscal outcome does not belong to the original processing attempt"
                        .into(),
                );
            }
            conn.execute(
                "UPDATE ecr_transactions SET status=?2,authorization_code=?3,terminal_reference=?4,
                 fiscal_receipt_number=?5,card_type=?6,card_last_four=?7,entry_method=?8,error_message=?9,
                 raw_response=?10,completed_at=?11 WHERE id=?1 AND status='processing'",
                rusqlite::params![outcome["id"].as_str(),outcome["status"].as_str(),
                    outcome["authorizationCode"].as_str(),outcome["terminalReference"].as_str(),
                    outcome["fiscalReceiptNumber"].as_str(),outcome["cardType"].as_str(),outcome["cardLastFour"].as_str(),
                    outcome["entryMethod"].as_str(),outcome["errorMessage"].as_str(),
                    outcome.get("rawResponse").map(serde_json::Value::to_string),outcome["completedAt"].as_str()],
            ).map_err(|error|error.to_string())?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                let committed = conn
                    .execute_batch("COMMIT")
                    .map_err(|error| error.to_string());
                if committed.is_err() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                committed
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
}

/// Execute the fiscal cashier transaction before a payment is persisted.
///
/// A card payment is therefore only recorded after the cashier's protocol
/// returns `Approved` (which, for an integrated ECR driver, is after its paired
/// EFT POS approves and the fiscal receipt is committed). The stable
/// `order_reference` owns one durably reserved device attempt. An interrupted
/// attempt requires reconciliation; retrying it never sends another receipt.
pub(crate) async fn fiscal_checkout_for_order_payload(
    db: &db::DbState,
    mgr: &ecr::DeviceManager,
    order_reference: &str,
    order: &serde_json::Value,
    intended_payment: &serde_json::Value,
    prior_completed_payments: Option<&[serde_json::Value]>,
) -> Result<serde_json::Value, String> {
    let intended_method = intended_payment
        .get("method")
        .or_else(|| intended_payment.get("paymentMethod"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let register = intended_method != "card" || !device_admission::register_absent();
    let _binding_lease = if register {
        Some(crate::repairs::acquire_terminal_binding_lease()?)
    } else {
        None
    };
    if let Some(prior) = prior_completed_payments {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let order_id = order_reference
            .split_once(":collect-outstanding:")
            .map(|(order_id, _)| order_id)
            .unwrap_or(order_reference);
        if let Some(transaction) = find_unreconciled_outstanding_fiscal_attempt(
            &conn,
            order_id,
            prior,
            Some(order_reference),
        )? {
            let is_exact_retry = transaction
                .get("orderReference")
                .and_then(|value| value.as_str())
                == Some(order_reference);
            let has_multiple_unreconciled_attempts = transaction
                .get("multipleUnreconciledAttempts")
                .and_then(|value| value.as_bool())
                == Some(true);
            if !is_exact_retry || has_multiple_unreconciled_attempts {
                return Ok(serde_json::json!({
                    "success": false,
                    "approved": false,
                    "requiresReconciliation": true,
                    "error": "A previous outstanding fiscal collection is not reconciled. Reconcile it before starting another payment.",
                    "transaction": transaction,
                }));
            }
            if transaction
                .get("orphanedLocally")
                .and_then(|value| value.as_bool())
                == Some(true)
            {
                // The cashier already approved this exact attempt, but its
                // ECR audit-row insert failed. Reuse the durable orphan marker
                // as the approval result; contacting hardware again could
                // issue a second receipt/charge.
                return Ok(outstanding_approval_retry_response(
                    &transaction,
                    intended_method.as_str(),
                    prior,
                ));
            }
        }
    }
    let (
        device,
        existing_approval,
        existing_ambiguous,
        existing_definite_failure,
        initial_identity,
    ) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        // Previous charges still belong to this checkout even after disconnection.
        let device = if register {
            db::ecr_get_default_device(&conn, Some("cash_register"))
        } else {
            None
        };
        let existing = find_approved_fiscal_transaction(&conn, order_reference)?;
        let ambiguous = find_ambiguous_fiscal_transaction(&conn, order_reference)?;
        let definite_failure = find_definite_failed_fiscal_transaction(&conn, order_reference)?;
        let initial_identity = if prior_completed_payments.is_none() {
            let reserved: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id=?1
                 AND transaction_type='fiscal_receipt' AND json_valid(receipt_data)
                 AND json_type(receipt_data,'$.initialFiscalAttempt')='object')",
                    [order_reference],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if device.is_some() || reserved {
                let identity =
                    initial_fiscal_identity(&conn, order_reference, order, intended_payment)?;
                verify_initial_fiscal_identity(&conn, &identity)?;
                Some(identity)
            } else {
                None
            }
        } else {
            None
        };
        (
            device,
            existing,
            ambiguous,
            definite_failure,
            initial_identity,
        )
    };

    if let Some(existing) = existing_approval {
        if let Some(prior) = prior_completed_payments {
            return Ok(outstanding_approval_retry_response(
                &existing,
                intended_method.as_str(),
                prior,
            ));
        }
        return Ok(serde_json::json!({
            "success": true,
            "approved": true,
            "deduplicated": true,
            "transaction": existing,
        }));
    }

    if let Some(existing) = existing_ambiguous {
        return Ok(serde_json::json!({
            "success": false,
            "approved": false,
            "requiresReconciliation": true,
            "error": "A previous fiscal attempt has an unknown result. Check the cashier/CAP Driver log before retrying.",
            "transaction": existing,
        }));
    }

    if let Some(existing) = existing_definite_failure {
        if existing["status"] == "not_sent"
            && proven_unsent_reason(existing["notSentReason"].as_str())
        {
            let mut refusal = unsent_checkout(
                existing["notSentReason"].as_str().unwrap(),
                &intended_method,
            );
            refusal["deduplicated"] = serde_json::json!(true);
            return Ok(refusal);
        }
        return Ok(outstanding_definite_failure_retry_response(existing));
    }

    let Some(device) = device else {
        return Ok(serde_json::json!({
            "success": true,
            "approved": true,
            "skipped": true,
        }));
    };

    let device_id = device
        .get("id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .ok_or("Fiscal device has no id")?
        .to_string();
    let print_mode = device
        .get("printMode")
        .and_then(|value| value.as_str())
        .unwrap_or("register_prints");
    let preflight = if print_mode != "register_prints" {
        Some("invalid_print_mode")
    } else if !mgr.is_connected(&device_id) {
        Some("disconnected")
    } else {
        None
    };
    if let Some(reason) = preflight {
        if let Some(identity) = initial_identity.as_ref() {
            persist_initial_not_sent(db, identity, &device_id, &intended_method, reason)?;
        }
        return Ok(unsent_checkout(reason, &intended_method));
    }

    let (currency, line_context) = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let order_id = order_reference
            .split_once(":collect-outstanding:")
            .map(|(id, _)| id)
            .unwrap_or(order_reference);
        (
            resolve_new_ecr_currency(
                &conn,
                Some(order_id),
                intended_payment.get("currency").and_then(Value::as_str),
            )?,
            ecr::fiscal::FiscalLineContext::load(&conn),
        )
    };
    let operator_id = device.get("operatorId").and_then(|value| value.as_str());
    let tax_rates = ecr::fiscal::register_tax_rates(&device);
    let built =
        tax_rates
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|rates| match prior_completed_payments {
                Some(completed) => ecr::fiscal::build_fiscal_data_for_outstanding_checkout(
                    order,
                    completed,
                    intended_payment,
                    rates,
                    operator_id,
                    &line_context,
                ),
                None => ecr::fiscal::build_fiscal_data_for_checkout(
                    order,
                    intended_payment,
                    rates,
                    operator_id,
                    &line_context,
                ),
            });
    let fiscal_data = match built {
        Ok(data) => data,
        Err(reason) if fiscal_refusal(&reason).is_some() => {
            if let Some(identity) = initial_identity.as_ref() {
                persist_initial_not_sent(db, identity, &device_id, &intended_method, &reason)?;
            } else {
                let conn = db.conn.lock().map_err(|e| e.to_string())?;
                save_unsent_receipt(&conn, &device_id, order_reference, &reason, order_reference)?;
            }
            return Ok(unsent_checkout(&reason, &intended_method));
        }
        Err(error) if prior_completed_payments.is_some() => {
            return Ok(outstanding_fiscal_build_failure(error))
        }
        Err(error) => return Err(error),
    };
    let tax_rates = tax_rates?;
    let amount = fiscal_data
        .payments
        .iter()
        .map(|payment| payment.amount)
        .sum();
    let outstanding_collection = prior_completed_payments.is_some();
    let tx_id = if outstanding_collection {
        outstanding_fiscal_transaction_id(order_reference)
    } else {
        initial_fiscal_transaction_id(
            initial_identity
                .as_ref()
                .ok_or("Initial fiscal scope is unavailable")?,
        )
    };
    let started = chrono::Utc::now().to_rfc3339();
    let expected_fiscal_data = fiscal_data.clone();
    let request = ecr::protocol::TransactionRequest {
        transaction_id: tx_id.clone(),
        transaction_type: ecr::protocol::TransactionType::FiscalReceipt,
        amount,
        currency: currency.clone(),
        order_id: Some(order_reference.to_string()),
        tip_amount: None,
        original_transaction_id: None,
        fiscal_data: Some(fiscal_data),
    };

    let device_result = if let Some(expected_completed_payments) = prior_completed_payments {
        let order_id = order_reference
            .split_once(":collect-outstanding:")
            .map(|(order_id, _)| order_id)
            .unwrap_or(order_reference);
        let fiscal_fingerprint = fiscal_receipt_data_fingerprint(&expected_fiscal_data)?;
        let order_fingerprint = outstanding_fiscal_payload_fingerprint(order)?;
        let processing_attempt = serde_json::json!({
            "id": tx_id.clone(),
            "deviceId": device_id.clone(),
            "orderId": order_reference,
            "transactionType": "fiscal_receipt",
            "amount": amount,
            "currency": currency,
            "status": "processing",
            "receiptData": {
                "intendedMethod": intended_method.clone(),
                "fiscalPayloadFingerprint": crate::payments::settlement_generation_token(
                    &fiscal_fingerprint,
                ),
            },
            "startedAt": started.clone(),
        });
        dispatch_after_durable_outstanding_attempt(
            db,
            &processing_attempt,
            |conn| {
                verify_authoritative_outstanding_fiscal_payload(
                    conn,
                    order_id,
                    &order_fingerprint,
                    &expected_fiscal_data,
                    expected_completed_payments,
                    intended_payment,
                    &tax_rates,
                    operator_id,
                )
            },
            || mgr.process_transaction_offloaded(&device_id, request),
        )
        .await
    } else {
        let identity = initial_identity
            .as_ref()
            .ok_or("Initial fiscal scope is unavailable")?;
        let collected_cents = (intended_method == "cash")
            .then(|| {
                ["amount", "amountPaid", "amount_paid", "total"]
                    .iter()
                    .find_map(|key| intended_payment[*key].as_f64())
                    .map(|amount| (amount * 100.0).round() as i64)
            })
            .flatten();
        let attempt = serde_json::json!({
            "id":tx_id,"deviceId":device_id,"orderId":order_reference,
            "transactionType":"fiscal_receipt","amount":amount,"currency":currency,
            "status":"processing","startedAt":started,
            "receiptData":{"intendedMethod":intended_method,"initialFiscalAttempt":identity,
                "collectedCents":collected_cents},
        });
        dispatch_after_durable_initial_attempt(db, &attempt, identity, || {
            mgr.process_transaction_offloaded(&device_id, request)
        })
        .await
    };

    let response = match device_result {
        Err(error) => {
            let changed = error.to_ascii_lowercase().contains("changed");
            tracing::warn!(
                target: "ecr.outstanding_reservation",
                order_reference = %order_reference,
                error = %error,
                "Fiscal checkout was not dispatched"
            );
            return Ok(serde_json::json!({
                "success": false,
                "approved": false,
                "errorCode": if changed { "FISCAL_PAYLOAD_CHANGED" } else { "FISCAL_ATTEMPT_NOT_DURABLE" },
                "requiresReconciliation": !changed,
                "error": if changed {
                    "The order changed before fiscal collection was reserved. Refresh the payment details before retrying.".to_string()
                } else {
                    "The fiscal collection could not be durably reserved, so no device request was sent. Reconcile any existing attempt before retrying.".to_string()
                },
            }));
        }
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let error_text = error.to_string();
            let timeout_outcome = serde_json::json!({
                "id": tx_id.clone(),
                "status": "timeout",
                "receiptData": { "intendedMethod": intended_method.clone() },
                "errorMessage": error_text.clone(),
                "rawResponse": { "requiresReconciliation": true },
                "completedAt": chrono::Utc::now().to_rfc3339(),
            });
            let persistence_error = if let Some(identity) = initial_identity.as_ref() {
                persist_initial_attempt_outcome(db, &timeout_outcome, identity).err()
            } else {
                persist_outstanding_attempt_outcome(db, &timeout_outcome).err()
            };
            if let Some(persistence_error) = persistence_error.as_deref() {
                tracing::error!(
                    target: "ecr.outstanding_reconciliation",
                    order_reference = %order_reference,
                    transaction_id = %timeout_outcome["id"],
                    error = %persistence_error,
                    "Failed to persist the ambiguous fiscal outcome; durable processing row remains blocking"
                );
            }
            return Ok(serde_json::json!({
                "success": false,
                "approved": false,
                "requiresReconciliation": true,
                "error": "The fiscal device result is unknown. Check the cashier/CAP Driver log before retrying.",
                "transaction": {
                    "transactionId": timeout_outcome["id"],
                    "status": "timeout",
                },
            }));
        }
    };

    if let Some(identity) = initial_identity.as_ref() {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        verify_initial_fiscal_scope(&conn, identity)?;
    }
    if response.transaction_id != tx_id {
        let mismatch_outcome = serde_json::json!({
            "id": tx_id.clone(),
            "status": "timeout",
            "receiptData": { "intendedMethod": intended_method.clone() },
            "errorMessage": "Fiscal device returned a different transaction identity",
            "rawResponse": {
                "requiresReconciliation": true,
                "deviceTransactionId": response.transaction_id,
            },
            "completedAt": chrono::Utc::now().to_rfc3339(),
        });
        if let Some(identity) = initial_identity.as_ref() {
            let _ = persist_initial_attempt_outcome(db, &mismatch_outcome, identity);
        } else {
            let _ = persist_outstanding_attempt_outcome(db, &mismatch_outcome);
        }
        return Ok(serde_json::json!({
            "success": false,
            "approved": false,
            "requiresReconciliation": true,
            "error": "The fiscal device returned an unexpected transaction identity. Reconcile it before retrying.",
            "transaction": {
                "transactionId": mismatch_outcome["id"],
                "status": "timeout",
            },
        }));
    }

    let approved = response.status == ecr::protocol::TransactionStatus::Approved;
    let status = format!("{:?}", response.status).to_lowercase();
    let persisted_transaction_id = tx_id.clone();
    let transaction = serde_json::json!({
        "id": persisted_transaction_id,
        "deviceId": device_id,
        "orderId": order_reference,
        "transactionType": "fiscal_receipt",
        "amount": amount,
        "currency": currency,
        "status": status,
        "authorizationCode": response.authorization_code,
        "terminalReference": response.terminal_reference,
        "fiscalReceiptNumber": response.fiscal_receipt_number,
        "cardType": response.card_type,
        "cardLastFour": response.card_last_four,
        "entryMethod": response.entry_method,
        "receiptData": {
            "intendedMethod": intended_method.clone(),
        },
        "errorMessage": response.error_message,
        "rawResponse": response.raw_response,
        "startedAt": response.started_at,
        "completedAt": response.completed_at,
    });
    let persist_error = if outstanding_collection {
        persist_outstanding_attempt_outcome(db, &transaction).err()
    } else {
        persist_initial_attempt_outcome(
            db,
            &transaction,
            initial_identity
                .as_ref()
                .ok_or("Initial fiscal scope is unavailable")?,
        )
        .err()
    };

    if !approved {
        if let Some(error) = persist_error.as_deref() {
            tracing::warn!(
                target: "ecr",
                order_reference = %order_reference,
                device_id = %device_id,
                transaction_id = %transaction["id"],
                error = %error,
                "Failed to persist declined fiscal transaction"
            );
        }
        return Ok(serde_json::json!({
            "success": false,
            "approved": false,
            "requiresReconciliation": persist_error.is_some()
                || transaction.get("status").and_then(serde_json::Value::as_str) == Some("timeout"),
            "error": transaction.get("errorMessage").cloned().unwrap_or_else(|| serde_json::json!("Payment was not approved")),
            "transaction": transaction,
        }));
    }

    if let Some(error) = persist_error.as_deref() {
        // The device has already committed the receipt. Treat the checkout as
        // approved so the order/payment can be recorded, but flag the missing
        // audit row. The payment's fiscal-* transaction reference is also
        // persisted and is used by ecr_fiscal_print as a duplicate guard.
        tracing::error!(
            target: "ecr.orphaned_receipt",
            order_reference = %order_reference,
            device_id = %device_id,
            transaction_id = %transaction["id"],
            fiscal_receipt_number = %transaction["fiscalReceiptNumber"],
            error = %error,
            "Fiscal receipt committed at device but local outcome persistence failed; original reservation remains blocking"
        );
    }

    Ok(serde_json::json!({
        "success": true,
        "approved": true,
        "orphanedLocally": persist_error.is_some(),
        "requiresReconciliation": persist_error.is_some(),
        "transaction": {
            "transactionId": transaction["id"],
            "deviceId": transaction["deviceId"],
            "authorizationCode": transaction["authorizationCode"],
            "terminalReference": transaction["terminalReference"],
            "fiscalReceiptNumber": transaction["fiscalReceiptNumber"],
            "cardType": transaction["cardType"],
            "cardLastFour": transaction["cardLastFour"],
            "entryMethod": transaction["entryMethod"],
        }
    }))
}

#[tauri::command]
pub async fn ecr_fiscal_print(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    mgr: tauri::State<'_, ecr::DeviceManager>,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Fiscal,
    );
    let order_id = parse_required_order_id(arg0)?;

    // A till without an admitted cash register (no myDATA plugin in device
    // mode, or a disabled register) checks nothing about the order's receipt.
    let device = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        db::ecr_get_default_device(&conn, Some("cash_register"))
    };
    let Some(device) = device.filter(device_enabled) else {
        return Ok(serde_json::json!({ "success": true, "skipped": true }));
    };

    let folio_lines = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::fiscal::payload_builder::folio_fiscal_lines(&conn, &order_id)?
    };
    if folio_lines.as_ref().is_some_and(Vec::is_empty) {
        return Ok(
            serde_json::json!({"success":true,"skipped":true,"reason":"FOLIO_SETTLEMENT_NO_REVENUE"}),
        );
    }

    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let sandbox_order = conn
            .query_row(
                "SELECT integration_environment = 'sandbox' OR COALESCE(is_test, 0) = 1
                 FROM orders WHERE id = ?1",
                rusqlite::params![order_id],
                |row| row.get::<_, bool>(0),
            )
            .optional()
            .map_err(|e| format!("inspect sandbox order before fiscal print: {e}"))?
            .unwrap_or(false);
        if sandbox_order {
            return Ok(serde_json::json!({
                "success": true,
                "skipped": true,
                "reason": "sandbox_order"
            }));
        }
    }

    // Phase 1 — load what the receipt needs under the DB lock.
    //
    // The inner block holds `db.conn` only for the duration of these fast
    // queries and drops it before the (potentially multi-second) device I/O
    // in Phase 3. Previously the lock was held across the entire function,
    // which froze every other SQLite write in the POS for the duration of
    // each fiscal print.
    let (client_request_id, line_context) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;

        let client_request_id: Option<String> = conn
            .query_row(
                "SELECT client_request_id FROM orders WHERE id = ?1",
                rusqlite::params![order_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("load order client request id: {e}"))?
            .flatten();

        (
            client_request_id,
            ecr::fiscal::FiscalLineContext::load(&conn),
        )
        // MutexGuard drops here; DB lock released.
    };

    // Orders and payments are normalized relational rows; neither table has a
    // `data` JSON column. Use the canonical readers after dropping the device
    // query lock. The old `SELECT data ...` path made every fiscal print report
    // "Order not found" on the production schema.
    let order = crate::sync::get_order_by_id(&db, &order_id)?;
    let payments_value = crate::payments::get_order_payments(&db, &order_id)?;
    let payments = payments_value.as_array().cloned().unwrap_or_default();

    // Phase 2 — derive config + build fiscal data (no DB access).
    let device_id = device
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or("Device has no id")?
        .to_string();

    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let payment_has_fiscal_checkout_reference = payments.iter().any(|payment| {
            payment
                .get("transactionRef")
                .or_else(|| payment.get("transaction_ref"))
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.starts_with("fiscal-"))
                && payment.get("status").and_then(|value| value.as_str()) == Some("completed")
        });
        if payment_has_fiscal_checkout_reference {
            return Ok(serde_json::json!({
                "success": true,
                "skipped": true,
                "alreadyIssued": true
            }));
        }
        if let Some(earlier) =
            earlier_register_receipt(&conn, &order_id, client_request_id.as_deref())?
        {
            return Ok(earlier);
        }
        // A settled gift card order gets its one receipt from its own durable
        // operation: never printed twice, an unresolved one blocks every other
        // receipt, and its gift tender is never printed here.
        let local_order_id =
            crate::resolve_order_id(&conn, &order_id).unwrap_or_else(|| order_id.to_string());
        if let Some(skipped) =
            super::gift_card_fiscal::settled_gift_print_guard(&conn, &local_order_id)?
        {
            return Ok(skipped);
        }
        if super::gift_card_fiscal::order_has_completed_gift_payment(&conn, &local_order_id)? {
            return Err(
                "GIFT_CARD_FISCAL_FINALIZE_REQUIRED: this order was settled by gift card; issue its receipt with gift_card_fiscal_finalize"
                    .to_string(),
            );
        }
    }

    let operator_id = device
        .get("operatorId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let print_mode = device
        .get("printMode")
        .and_then(|v| v.as_str())
        .unwrap_or("register_prints");

    let built = ecr::fiscal::register_tax_rates(&device).and_then(|tax_rates| {
        if let Some(lines) = folio_lines {
            let total = order
                .get("totalAmount")
                .and_then(serde_json::Value::as_f64)
                .ok_or("Order total required")?;
            ecr::fiscal::build_folio_fiscal_data(
                &lines,
                &payments,
                crate::money::Cents::round_half_even(total).as_i64(),
                &tax_rates,
                operator_id.as_deref(),
            )
        } else {
            ecr::fiscal::build_fiscal_data(
                &order,
                &payments,
                &tax_rates,
                operator_id.as_deref(),
                &line_context,
            )
        }
    });

    let fiscal_data = match built.and_then(|data| {
        if data.payments.iter().any(|p| {
            matches!(
                p.method.trim().to_ascii_lowercase().as_str(),
                "card" | "credit" | "debit"
            ) && p.amount > 0
        }) {
            Err(ecr::fiscal::RECORDED_CARD.into())
        } else if matches!(
            device["protocol"].as_str(),
            Some("cap_driver" | "rbs_cap_driver" | "mat_cap_driver")
        ) && data.payments.iter().any(|p| {
            ecr::protocols::cap_driver::normalize_payment_method(&p.method) == "unsupported"
        }) {
            Err(ecr::fiscal::MANUAL_ISSUE.into())
        } else {
            Ok(data)
        }
    }) {
        Ok(data) => data,
        Err(reason) => {
            let Some(refusal) = fiscal_refusal(&reason) else {
                return Err(reason);
            };
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            if let Some(earlier) =
                earlier_register_receipt(&conn, &order_id, client_request_id.as_deref())?
            {
                return Ok(earlier);
            }
            let balance = crate::payments::load_order_payment_balance_snapshot(&conn, &order_id)?;
            let generation =
                crate::payments::settlement_generation_token(&balance.ledger_generation);
            save_unsent_receipt(&conn, &device_id, &order_id, &reason, &generation)?;
            return Ok(refusal);
        }
    };

    if !mgr.is_connected(&device_id) {
        return Ok(serde_json::json!({
            "success": false,
            "error": "Cash register not connected"
        }));
    }

    let (currency, store_time_zone) = {
        let conn = db.conn.lock().map_err(|error| error.to_string())?;
        let currency =
            crate::fiscal::payload_builder::resolve_order_payment_currency(&conn, &order_id)?
                .ok_or("PAYMENT_CURRENCY_UNAVAILABLE")?;
        (currency, crate::store_time::resolve_store_time_zone(&conn))
    };

    // Phase 3 — dispatch to the fiscal device. NO DB lock held; this call
    // can block for seconds on slow serial/TCP printers.
    match print_mode {
        "pos_sends_receipt" => {
            // Enable CP737 (Greek) encoding when the device is configured for it.
            // Previously this was hardcoded to `false`, which sent UTF-8 multi-byte
            // Greek characters raw to the printer and produced mojibake on Greek-
            // market deployments. escpos::encode_cp737 passes ASCII through unchanged,
            // so opting in is safe for Greek content and lossless for ASCII.
            let greek_mode = device
                .get("greekMode")
                .and_then(|v| v.as_bool())
                .or_else(|| {
                    device
                        .get("greekMode")
                        .and_then(|v| v.as_i64())
                        .map(|i| i != 0)
                })
                .unwrap_or(false);
            let escpos_bytes = ecr::fiscal::format_fiscal_receipt_escpos(
                &fiscal_data,
                crate::escpos::PaperWidth::Mm80,
                greek_mode,
                store_time_zone,
            );
            mgr.send_raw_offloaded(&device_id, escpos_bytes).await?;
        }
        _ => {
            // register_prints mode: send structured fiscal receipt via protocol.
            let tx_id = format!("fiscal-{}", uuid::Uuid::new_v4());
            let amount: i64 = fiscal_data.payments.iter().map(|p| p.amount).sum();
            let attempt = serde_json::json!({
                "id": tx_id,
                "deviceId": device_id,
                "orderId": order_id,
                "transactionType": "fiscal_receipt",
                "amount": amount,
                "currency": currency,
                "status": "processing",
                "startedAt": chrono::Utc::now().to_rfc3339(),
            });
            let request = ecr::protocol::TransactionRequest {
                transaction_id: tx_id,
                transaction_type: ecr::protocol::TransactionType::FiscalReceipt,
                amount,
                currency,
                order_id: Some(order_id.clone()),
                tip_amount: None,
                original_transaction_id: None,
                fiscal_data: Some(fiscal_data),
            };
            return print_register_receipt_once(
                &db,
                &order_id,
                client_request_id.as_deref(),
                &attempt,
                || mgr.process_transaction_offloaded(&device_id, request),
            )
            .await;
        }
    }

    Ok(serde_json::json!({ "success": true }))
}

/// What an earlier register receipt of this order says about printing now:
/// `None` prints. An approved receipt is never printed again. One whose result
/// is unknown may already be on paper, so somebody checks the register first.
/// A refusal the register itself gave (`declined`, `cancelled`) printed
/// nothing and does not hold a new attempt.
fn earlier_register_receipt(
    conn: &rusqlite::Connection,
    order_id: &str,
    client_request_id: Option<&str>,
) -> Result<Option<serde_json::Value>, String> {
    let references = || std::iter::once(order_id).chain(client_request_id);
    for reference in references() {
        if find_approved_fiscal_transaction(conn, reference)?.is_some() {
            return Ok(Some(serde_json::json!({
                "success": true,
                "skipped": true,
                "alreadyIssued": true
            })));
        }
    }
    for reference in references() {
        let unknown: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ecr_transactions
                 WHERE order_id = ?1 AND transaction_type = 'fiscal_receipt'
                   AND status IN ('pending', 'processing', 'timeout', 'error'))",
                [reference],
                |row| row.get(0),
            )
            .map_err(|error| format!("read earlier register receipt: {error}"))?;
        if unknown {
            return Ok(Some(register_receipt_needs_review(
                "An earlier receipt of this order has an unknown result. Check the cash register before printing it again.",
            )));
        }
    }
    Ok(None)
}

fn register_receipt_needs_review(error: &str) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "errorCode": "FISCAL_RECONCILIATION_REQUIRED",
        "requiresReconciliation": true,
        "error": error,
    })
}

/// Print one register receipt per order. The attempt is on disk before the
/// register is asked, so an unclear answer, a crash or a second call never
/// sends the same receipt twice. The database is not locked during `dispatch`.
async fn print_register_receipt_once<Dispatch, DispatchFuture>(
    db: &db::DbState,
    order_id: &str,
    client_request_id: Option<&str>,
    attempt: &serde_json::Value,
    dispatch: Dispatch,
) -> Result<serde_json::Value, String>
where
    Dispatch: FnOnce() -> DispatchFuture,
    DispatchFuture:
        std::future::Future<Output = Result<ecr::protocol::TransactionResponse, String>>,
{
    use ecr::protocol::TransactionStatus;

    let earlier = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        db::with_full_sync(&conn, |conn| {
            let tx = db::immediate_transaction(conn)
                .map_err(|e| format!("begin register receipt attempt: {e}"))?;
            let earlier = earlier_register_receipt(&tx, order_id, client_request_id)?;
            if earlier.is_none() {
                db::ecr_insert_transaction(&tx, attempt)?;
            }
            tx.commit()
                .map_err(|e| format!("commit register receipt attempt: {e}"))?;
            Ok(earlier)
        })?
    };
    if let Some(earlier) = earlier {
        return Ok(earlier);
    }

    let tx_id = attempt["id"].as_str().unwrap_or_default();
    let (status, response, error) = match dispatch().await {
        Ok(response) => {
            let status = match response.status {
                // An answer about another receipt says nothing about this one.
                _ if response.transaction_id != tx_id => "timeout",
                TransactionStatus::Approved => "approved",
                TransactionStatus::Declined => "declined",
                TransactionStatus::Cancelled => "cancelled",
                TransactionStatus::Error => "error",
                TransactionStatus::Pending
                | TransactionStatus::Processing
                | TransactionStatus::Timeout => "timeout",
            };
            let error = response.error_message.clone();
            (status, Some(response), error)
        }
        Err(error) => ("timeout", None, Some(error)),
    };
    let approved = status == "approved";
    let receipt_number = response
        .as_ref()
        .filter(|_| approved)
        .and_then(|response| response.fiscal_receipt_number.as_deref());
    let saved = {
        let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
        save_register_receipt_outcome(
            &mut conn,
            tx_id,
            status,
            response.as_ref(),
            error.as_deref(),
            order_id,
            receipt_number,
        )
    };

    if let Err(save_error) = &saved {
        // The reserved attempt stays `processing` and keeps holding the order.
        // When the register approved, its receipt is already in fiscal memory:
        // log loudly so an operator can reconcile it.
        tracing::error!(
            target: "ecr.orphaned_receipt",
            order_id = %order_id,
            transaction_id = %tx_id,
            register_status = %status,
            fiscal_receipt_number = %receipt_number.unwrap_or("<unknown>"),
            error = %save_error,
            "Register receipt result could not be saved \u{2014} manual reconciliation required"
        );
    }
    match status {
        "approved" if saved.is_err() => Ok(serde_json::json!({
            "success": true,
            "orphanedLocally": true,
            "fiscalReceiptNumber": receipt_number.unwrap_or("<unknown>"),
            "message": "Fiscal receipt issued by device but local DB write failed \u{2014} see ecr.orphaned_receipt logs for reconciliation"
        })),
        "approved" => Ok(serde_json::json!({ "success": true })),
        "declined" | "cancelled" => {
            tracing::warn!("Fiscal print refused for order {order_id}: {error:?}");
            Ok(serde_json::json!({
                "success": false,
                "error": error.unwrap_or_else(|| "The cash register refused the receipt".to_string()),
            }))
        }
        _ => {
            tracing::warn!("Fiscal print result unknown for order {order_id}: {error:?}");
            Ok(register_receipt_needs_review(&error.unwrap_or_else(|| {
                "The cash register did not confirm the receipt. Check it before printing again."
                    .to_string()
            })))
        }
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    fn sample_configured_lookup() -> ConfiguredEcrLookup {
        configured_ecr_lookup_from_devices(&[serde_json::json!({
            "name": "Main Counter",
            "connectionType": "serial_usb",
            "connectionDetails": {
                "port": "COM3"
            }
        })])
    }

    #[test]
    fn resolve_requested_discovery_types_normalizes_and_defaults() {
        assert_eq!(
            resolve_requested_discovery_types(vec!["USB".into(), "bt".into(), "lan".into()]),
            vec![
                "serial_usb".to_string(),
                "bluetooth".to_string(),
                "network".to_string()
            ]
        );

        assert_eq!(
            resolve_requested_discovery_types(vec!["unknown".into()]),
            DEFAULT_DISCOVERY_TYPES
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<String>>()
        );
    }

    #[test]
    fn configured_lookup_matches_serial_connection_details() {
        let lookup = configured_ecr_lookup_from_devices(&[serde_json::json!({
            "name": "Till Lane",
            "connectionType": "network",
            "connectionDetails": {
                "ip": "192.168.1.55",
                "port": 20007
            }
        })]);

        assert!(is_configured_terminal(
            &lookup,
            "Network Terminal (192.168.1.55:20007)",
            "192.168.1.55:20007"
        ));
    }

    #[test]
    fn serial_candidate_marks_configured_devices() {
        let candidate = build_serial_terminal_candidate(
            "COM3",
            Some("PAX"),
            Some("A920"),
            &sample_configured_lookup(),
        );

        assert_eq!(
            candidate
                .get("connectionType")
                .and_then(|value| value.as_str()),
            Some("serial_usb")
        );
        assert_eq!(
            candidate
                .pointer("/connectionDetails/port")
                .and_then(|value| value.as_str()),
            Some("COM3")
        );
        assert_eq!(
            candidate
                .get("isConfigured")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            candidate
                .get("isSupported")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn network_candidate_uses_terminal_ports() {
        let candidate = build_network_terminal_candidate(
            "192.168.1.55",
            20007,
            &ConfiguredEcrLookup::default(),
            "lan-port-scan",
        );

        assert_eq!(
            candidate
                .pointer("/connectionDetails/ip")
                .and_then(|value| value.as_str()),
            Some("192.168.1.55")
        );
        assert_eq!(
            candidate
                .pointer("/connectionDetails/port")
                .and_then(|value| value.as_u64()),
            Some(20007)
        );
        assert_eq!(
            candidate
                .get("isSupported")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn bluetooth_candidates_are_marked_discovery_only() {
        let candidates = build_bluetooth_terminals_from_rows(
            vec![serde_json::json!({
                "FriendlyName": "Ingenico Move",
                "InstanceId": "BTHENUM\\DEV_AABBCCDDEEFF\\8&1234",
                "Source": "windows-pnp"
            })],
            &ConfiguredEcrLookup::default(),
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0]
                .get("connectionType")
                .and_then(|value| value.as_str()),
            Some("bluetooth")
        );
        assert_eq!(
            candidates[0]
                .get("isSupported")
                .and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            candidates[0]
                .get("unsupportedReason")
                .and_then(|value| value.as_str()),
            Some(BLUETOOTH_UNSUPPORTED_REASON_KEY)
        );
    }

    #[test]
    fn dedupe_prefers_single_identity_per_connection_target() {
        let configured = ConfiguredEcrLookup::default();
        let deduped = dedupe_discovered_terminals(vec![
            build_network_terminal_candidate("192.168.1.80", 10009, &configured, "lan-port-scan"),
            build_network_terminal_candidate("192.168.1.80", 10009, &configured, "lan-port-scan"),
            build_bluetooth_terminal_candidate(
                "Ingenico",
                "AA:BB:CC:DD:EE:FF",
                None,
                None,
                &configured,
                "windows-pnp",
            ),
            build_bluetooth_terminal_candidate(
                "Ingenico Copy",
                "AABBCCDDEEFF",
                None,
                None,
                &configured,
                "windows-ble",
            ),
        ]);

        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn parse_powershell_rows_accepts_single_object() {
        let parsed = parse_powershell_device_rows(serde_json::json!({
            "FriendlyName": "Terminal One",
            "InstanceId": "BTHENUM\\DEV_AABBCCDDEEFF\\x"
        }));
        assert_eq!(parsed.len(), 1);
    }

    #[test]
    fn extract_mac_from_instance_id_formats_hex_pairs() {
        assert_eq!(
            extract_mac_from_instance_id("BTHENUM\\DEV_AABBCCDDEEFF\\8&1234"),
            Some("AA:BB:CC:DD:EE:FF".to_string())
        );
    }

    #[test]
    fn normalize_mac_address_collapses_common_formats() {
        assert_eq!(
            normalize_mac_address("AA:BB:CC:DD:EE:FF"),
            Some("aabbccddeeff".to_string())
        );
        assert_eq!(
            normalize_mac_address("AABBCCDDEEFF"),
            Some("aabbccddeeff".to_string())
        );
        assert_eq!(
            normalize_mac_address("aa-bb-cc-dd-ee-ff"),
            Some("aabbccddeeff".to_string())
        );
    }

    #[test]
    fn normalize_mac_address_rejects_non_mac_inputs() {
        assert_eq!(normalize_mac_address("192.168.1.80:10009"), None);
        assert_eq!(normalize_mac_address(""), None);
        assert_eq!(normalize_mac_address("not-a-mac"), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn lan_subnet_hosts_excludes_the_local_host() {
        let hosts = lan_subnet_hosts(std::net::Ipv4Addr::new(192, 168, 1, 42));
        assert_eq!(hosts.len(), 253);
        assert!(!hosts.contains(&std::net::Ipv4Addr::new(192, 168, 1, 42)));
        assert!(hosts.contains(&std::net::Ipv4Addr::new(192, 168, 1, 1)));
        assert!(hosts.contains(&std::net::Ipv4Addr::new(192, 168, 1, 254)));
    }
}

#[cfg(test)]
mod dto_tests {
    use super::*;

    struct TempOutstandingDb(std::path::PathBuf);

    impl Drop for TempOutstandingDb {
        fn drop(&mut self) {
            for path in [
                self.0.clone(),
                self.0.with_extension("db-wal"),
                self.0.with_extension("db-shm"),
            ] {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn file_backed_outstanding_attempt_test_dbs(
        order_id: &str,
    ) -> (TempOutstandingDb, db::DbState, db::DbState) {
        let path = std::env::temp_dir().join(format!(
            "pos-outstanding-attempt-race-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let first = rusqlite::Connection::open(&path).expect("open first attempt database");
        first
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA synchronous = NORMAL;",
            )
            .expect("configure first attempt database");
        crate::db::run_migrations_for_test(&first);
        first
            .execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents)
                 VALUES (?1, '[]', 42.00, 4200)",
                rusqlite::params![order_id],
            )
            .expect("seed outstanding race order");
        first
            .execute(
                "INSERT INTO ecr_devices (
                    id, name, device_type, brand, protocol, connection_type,
                    connection_details
                 ) VALUES (
                    'race-attempt-device', 'CAP Cashier', 'cash_register', 'RBS',
                    'cap_driver', 'network', '{}'
                 )",
                [],
            )
            .expect("seed outstanding race device");

        let second = rusqlite::Connection::open(&path).expect("open second attempt database");
        second
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA synchronous = NORMAL;",
            )
            .expect("configure second attempt database");

        let first_state = db::DbState {
            conn: std::sync::Mutex::new(first),
            db_path: path.clone(),
        };
        let second_state = db::DbState {
            conn: std::sync::Mutex::new(second),
            db_path: path.clone(),
        };
        (TempOutstandingDb(path), first_state, second_state)
    }

    fn outstanding_processing_attempt(id: &str, order_reference: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "deviceId": "race-attempt-device",
            "orderId": order_reference,
            "transactionType": "fiscal_receipt",
            "amount": 4200,
            "currency": "EUR",
            "status": "processing",
            "receiptData": { "intendedMethod": "card" },
            "startedAt": "2026-08-13T12:00:00Z",
        })
    }

    fn initial_fiscal_fixture() -> (
        TempOutstandingDb,
        db::DbState,
        db::DbState,
        serde_json::Value,
        serde_json::Value,
    ) {
        let (cleanup, first, second) = file_backed_outstanding_attempt_test_dbs("unrelated-order");
        let identity = {
            let conn = first.conn.lock().unwrap();
            for (key, value) in [
                ("organization_id", "org"),
                ("branch_id", "branch"),
                ("terminal_id", "11111111-1111-4111-8111-111111111111"),
            ] {
                db::set_setting(&conn, "terminal", key, value).unwrap();
            }
            // The register's MyData plugin is finished (founder rule 08/10/2026).
            crate::device_admission::admit_for_test(
                &conn,
                &[crate::device_admission::CASH_REGISTER],
            );
            conn.execute_batch(
                "PRAGMA synchronous=FULL;
                CREATE TRIGGER initial_require_full_insert BEFORE INSERT ON ecr_transactions
                WHEN (SELECT synchronous FROM pragma_synchronous)<2
                BEGIN SELECT RAISE(ABORT,'initial reservation requires FULL'); END;
                CREATE TRIGGER initial_require_full_update BEFORE UPDATE ON ecr_transactions
                WHEN (SELECT synchronous FROM pragma_synchronous)<2
                BEGIN SELECT RAISE(ABORT,'initial outcome requires FULL'); END;",
            )
            .unwrap();
            initial_fiscal_identity(
                &conn,
                "initial-original",
                &initial_fiscal_order(),
                &initial_fiscal_payment(),
            )
            .unwrap()
        };
        second
            .conn
            .lock()
            .unwrap()
            .execute_batch("PRAGMA synchronous=FULL")
            .unwrap();
        let attempt = serde_json::json!({
            "id":initial_fiscal_transaction_id(&identity),"deviceId":"race-attempt-device",
            "orderId":"initial-original","transactionType":"fiscal_receipt","amount":1000,
            "currency":"EUR","status":"processing","startedAt":"2026-10-03T12:00:00Z",
            "receiptData":{"intendedMethod":"cash","initialFiscalAttempt":identity},
        });
        (cleanup, first, second, identity, attempt)
    }

    fn initial_fiscal_order() -> serde_json::Value {
        serde_json::json!({"clientRequestId":"initial-original","items":[{"name":"Coffee","quantity":1,"price":10}],"totalAmount":10})
    }

    fn initial_fiscal_payment() -> serde_json::Value {
        serde_json::json!({"method":"cash","amount":10})
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn initial_fiscal_crash_reservation_commits_before_dispatch_and_restart_never_resends() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert!(crate::tests::fake_keyring::is_installed());
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let (cleanup, first, second, identity, attempt) = initial_fiscal_fixture();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        dispatch_after_durable_initial_attempt(&first,&attempt,&identity,||async {
            let conn = second.conn.lock().unwrap();
            let row: (String,String,i64) = conn.query_row(
                "SELECT status,id,amount FROM ecr_transactions WHERE order_id='initial-original'",[],
                |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
            assert_eq!(row,("processing".into(),initial_fiscal_transaction_id(&identity),1000));
            assert_eq!(conn.query_row("SELECT count(*) FROM orders WHERE client_request_id='initial-original'",[],|row|row.get::<_,i64>(0)).unwrap(),0);
            calls.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
            // Crash after publication: no response or order/payment write.
        }).await.unwrap();
        drop(first);
        drop(second);
        let conn = rusqlite::Connection::open(&cleanup.0).unwrap();
        conn.execute_batch("PRAGMA synchronous=FULL").unwrap();
        let restarted = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: cleanup.0.clone(),
        };
        assert!(dispatch_after_durable_initial_attempt(
            &restarted,
            &attempt,
            &identity,
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        )
        .await
        .is_err());
        let result = fiscal_checkout_for_order_payload(
            &restarted,
            &ecr::DeviceManager::new(),
            "initial-original",
            &initial_fiscal_order(),
            &initial_fiscal_payment(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result["requiresReconciliation"], true);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            restarted
                .conn
                .lock()
                .unwrap()
                .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn initial_fiscal_crash_failed_reservation_never_dispatches() {
        let (_cleanup, first, _second, identity, attempt) = initial_fiscal_fixture();
        first
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_initial BEFORE INSERT ON ecr_transactions
            BEGIN SELECT RAISE(ABORT,'simulated disk write refusal'); END;",
            )
            .unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(
            dispatch_after_durable_initial_attempt(&first, &attempt, &identity, || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .await
            .is_err()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            first
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM ecr_transactions", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn initial_fiscal_crash_second_connection_and_changed_scope_cannot_dispatch() {
        let (_cleanup, first, second, identity, attempt) = initial_fiscal_fixture();
        reserve_initial_fiscal_attempt(&first, &attempt, &identity).unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(
            dispatch_after_durable_initial_attempt(&second, &attempt, &identity, || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .await
            .is_err()
        );
        let mut changed = initial_fiscal_order();
        changed["items"][0]["name"] = serde_json::json!("Tea");
        let new_identity = initial_fiscal_identity(
            &second.conn.lock().unwrap(),
            "initial-original",
            &changed,
            &initial_fiscal_payment(),
        )
        .unwrap();
        assert_eq!(
            initial_fiscal_transaction_id(&identity),
            initial_fiscal_transaction_id(&new_identity)
        );
        assert!(
            verify_initial_fiscal_identity(&second.conn.lock().unwrap(), &new_identity).is_err()
        );
        db::set_setting(
            &second.conn.lock().unwrap(),
            "terminal",
            "branch_id",
            "other-branch",
        )
        .unwrap();
        assert!(
            dispatch_after_durable_initial_attempt(&second, &attempt, &identity, || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .await
            .is_err()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn initial_fiscal_crash_timeout_and_outcome_write_failure_keep_original_blocking() {
        let (_cleanup, first, second, identity, attempt) = initial_fiscal_fixture();
        reserve_initial_fiscal_attempt(&first, &attempt, &identity).unwrap();
        first
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_initial_outcome BEFORE UPDATE ON ecr_transactions
            BEGIN SELECT RAISE(ABORT,'simulated outcome write failure'); END;",
            )
            .unwrap();
        let outcome =
            serde_json::json!({"id":attempt["id"],"status":"timeout","completedAt":"now"});
        assert!(persist_initial_attempt_outcome(&first, &outcome, &identity).is_err());
        assert_eq!(
            find_ambiguous_fiscal_transaction(&second.conn.lock().unwrap(), "initial-original")
                .unwrap()
                .unwrap()["status"],
            "processing"
        );
        first
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_initial_outcome")
            .unwrap();
        persist_initial_attempt_outcome(&first, &outcome, &identity).unwrap();
        assert_eq!(
            find_ambiguous_fiscal_transaction(&second.conn.lock().unwrap(), "initial-original")
                .unwrap()
                .unwrap()["status"],
            "timeout"
        );
        assert!(reserve_initial_fiscal_attempt(&second, &attempt, &identity).is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn initial_fiscal_crash_approved_exact_request_reuses_result_without_hardware() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert!(crate::tests::fake_keyring::is_installed());
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let (cleanup, first, second, identity, attempt) = initial_fiscal_fixture();
        reserve_initial_fiscal_attempt(&first, &attempt, &identity).unwrap();
        persist_initial_attempt_outcome(
            &first,
            &serde_json::json!({"id":attempt["id"],"status":"approved",
            "fiscalReceiptNumber":"original-receipt","completedAt":"now"}),
            &identity,
        )
        .unwrap();
        drop(first);
        drop(second);
        let conn = rusqlite::Connection::open(&cleanup.0).unwrap();
        conn.execute_batch("PRAGMA synchronous=FULL").unwrap();
        let second = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: cleanup.0.clone(),
        };
        let mut reconstructed = initial_fiscal_order();
        reconstructed["created_at"] = serde_json::json!("reconstructed-time");
        reconstructed["updatedAt"] = serde_json::json!("later-time");
        let result = fiscal_checkout_for_order_payload(
            &second,
            &ecr::DeviceManager::new(),
            "initial-original",
            &reconstructed,
            &initial_fiscal_payment(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result["approved"], true);
        assert_eq!(result["deduplicated"], true);
        assert_eq!(result["transaction"]["transactionId"], attempt["id"]);
        assert_eq!(
            result["transaction"]["fiscalReceiptNumber"],
            "original-receipt"
        );
        let mut changed = initial_fiscal_order();
        changed["totalAmount"] = serde_json::json!(11);
        assert!(fiscal_checkout_for_order_payload(
            &second,
            &ecr::DeviceManager::new(),
            "initial-original",
            &changed,
            &initial_fiscal_payment(),
            None
        )
        .await
        .is_err());
        assert_eq!(
            second
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM ecr_transactions", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn initial_fiscal_retry_keeps_original_currency_after_country_changes() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert!(crate::tests::fake_keyring::is_installed());
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let (_cleanup, first, _second, _identity, mut attempt) = initial_fiscal_fixture();
        let original_payment = serde_json::json!({"orderId":"initial-original","method":"cash","amount":10,"currency":"CHF"});
        let identity = initial_fiscal_identity(
            &first.conn.lock().unwrap(),
            "initial-original",
            &initial_fiscal_order(),
            &original_payment,
        )
        .unwrap();
        attempt["currency"] = serde_json::json!("CHF");
        attempt["receiptData"]["initialFiscalAttempt"] = identity.clone();
        reserve_initial_fiscal_attempt(&first, &attempt, &identity).unwrap();
        persist_initial_attempt_outcome(
            &first,
            &serde_json::json!({"id":attempt["id"],"status":"approved","completedAt":"now"}),
            &identity,
        )
        .unwrap();
        for available in ["true", "false"] {
            let mut retry = original_payment.clone();
            retry.as_object_mut().unwrap().remove("currency");
            {
                let conn = first.conn.lock().unwrap();
                db::set_setting(&conn, "restaurant", "currency", "EUR").unwrap();
                db::set_setting(&conn, "restaurant", "store_currency_available", available)
                    .unwrap();
                crate::payments::prepare_local_payment_currency(&conn, &mut retry).unwrap();
            }
            assert_eq!(retry["currency"], "CHF");
            let result = fiscal_checkout_for_order_payload(
                &first,
                &ecr::DeviceManager::new(),
                "initial-original",
                &initial_fiscal_order(),
                &retry,
                None,
            )
            .await
            .unwrap();
            assert_eq!(result["deduplicated"], true);
            assert_eq!(result["transaction"]["currency"], "CHF");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn initial_fiscal_crash_disconnected_has_positive_not_sent_proof_and_no_resend() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert!(crate::tests::fake_keyring::is_installed());
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let (cleanup, first, second, _identity, _attempt) = initial_fiscal_fixture();
        let payment = serde_json::json!({"method":"card","amount":10});
        let identity = initial_fiscal_identity(
            &first.conn.lock().unwrap(),
            "initial-original",
            &initial_fiscal_order(),
            &payment,
        )
        .unwrap();
        let mut input = serde_json::json!({"organizationId":"org","branchId":"branch",
            "terminalId":"11111111-1111-4111-8111-111111111111","expectedGeneration":0,
            "draft":{"schemaVersion":1,"draftId":"initial-draft","checkoutRequestId":"initial-original",
                "phase":"checkout_pending","cartItems":[{"name":"Coffee","quantity":1,"price":10}],
                "context":{"editMode":false},"state":{},
                "submission":{"clientRequestId":"initial-original","paymentData":payment}}});
        crate::checkout_drafts::write(&first.conn.lock().unwrap(), &input, false).unwrap();
        input["expectedGeneration"] = serde_json::json!(1);
        input["clientRequestId"] = serde_json::json!("initial-original");
        input["draftId"] = serde_json::json!("initial-draft");
        first
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE ecr_devices SET is_default=1,print_mode='register_prints'",
                [],
            )
            .unwrap();
        let result = fiscal_checkout_for_order_payload(
            &first,
            &ecr::DeviceManager::new(),
            "initial-original",
            &initial_fiscal_order(),
            &payment,
            None,
        )
        .await
        .unwrap();
        assert_eq!(result["approved"], false);
        let conn = second.conn.lock().unwrap();
        let (status, raw): (String, String) = conn
            .query_row(
                "SELECT status,receipt_data FROM ecr_transactions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(status, "not_sent");
        assert_eq!(receipt["dispatchProof"], "not_sent");
        assert_eq!(receipt["notSentReason"], "disconnected");
        assert_eq!(receipt["initialFiscalAttempt"], identity);
        drop(conn);
        let retry = fiscal_checkout_for_order_payload(
            &second,
            &ecr::DeviceManager::new(),
            "initial-original",
            &initial_fiscal_order(),
            &payment,
            None,
        )
        .await
        .unwrap();
        assert_eq!(retry["deduplicated"], true);
        assert_eq!(retry["approved"], false);
        drop(first);
        drop(second);
        let conn = rusqlite::Connection::open(&cleanup.0).unwrap();
        conn.execute_batch("PRAGMA synchronous=FULL").unwrap();
        assert_eq!(
            crate::checkout_drafts::inspect(&conn, &input).unwrap()["outcome"],
            "not_sent"
        );
        let resumed = crate::checkout_drafts::resume_declined(&conn, &input).unwrap();
        assert_eq!(resumed["draft"]["phase"], "editing");
        assert_ne!(resumed["draft"]["checkoutRequestId"], "initial-original");
        assert_eq!(resumed["draft"]["cartItems"], input["draft"]["cartItems"]);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM ecr_transactions", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn initial_fiscal_crash_commit_failure_rolls_back_and_preserves_full_mode() {
        let (_cleanup, first, _second, identity, mut attempt) = initial_fiscal_fixture();
        first
            .conn
            .lock()
            .unwrap()
            .execute_batch("PRAGMA defer_foreign_keys=ON")
            .unwrap();
        attempt["deviceId"] = serde_json::json!("nonexistent-device");
        assert!(reserve_initial_fiscal_attempt(&first, &attempt, &identity).is_err());
        let conn = first.conn.lock().unwrap();
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM ecr_transactions", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(conn);
        attempt["deviceId"] = serde_json::json!("race-attempt-device");
        reserve_initial_fiscal_attempt(&first, &attempt, &identity).unwrap();
    }

    #[test]
    fn initial_fiscal_crash_outcome_cannot_cross_terminal_binding() {
        let (_cleanup, first, second, identity, attempt) = initial_fiscal_fixture();
        reserve_initial_fiscal_attempt(&first, &attempt, &identity).unwrap();
        db::set_setting(
            &second.conn.lock().unwrap(),
            "terminal",
            "branch_id",
            "other-branch",
        )
        .unwrap();
        assert!(persist_initial_attempt_outcome(
            &first,
            &serde_json::json!({"id":attempt["id"],
            "status":"approved","completedAt":"now"}),
            &identity
        )
        .is_err());
        assert_eq!(
            find_ambiguous_fiscal_transaction(&second.conn.lock().unwrap(), "initial-original")
                .unwrap()
                .unwrap()["status"],
            "processing"
        );
    }

    #[test]
    fn new_ecr_charge_uses_validated_country_and_rejects_stale_manual_unit() {
        let db = outstanding_attempt_test_db();
        let conn = db.conn.lock().unwrap();
        for (category, key, value) in [
            ("terminal", "branch_id", "branch-ch"),
            ("restaurant", "store_currency_branch_id", "branch-ch"),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "CHF"),
            ("organization", "currency", "EUR"),
        ] {
            crate::db::set_setting(&conn, category, key, value).unwrap();
        }
        assert_eq!(resolve_new_ecr_currency(&conn, None, None).unwrap(), "CHF");
        assert_eq!(
            resolve_new_ecr_currency(&conn, None, Some("EUR")).unwrap_err(),
            "PAYMENT_CURRENCY_MISMATCH"
        );
        crate::db::set_setting(&conn, "restaurant", "store_currency_available", "false").unwrap();
        assert_eq!(
            resolve_new_ecr_currency(&conn, None, None).unwrap_err(),
            "STORE_CURRENCY_UNAVAILABLE"
        );
    }

    #[test]
    fn new_ecr_charge_unknown_persisted_unit_is_never_invented_as_eur() {
        let db = outstanding_attempt_test_db();
        let conn = db.conn.lock().unwrap();
        db::ecr_insert_transaction(
            &conn,
            &serde_json::json!({
                "id":"unknown-currency", "deviceId":"durable-attempt-device",
                "transactionType":"sale", "amount":100, "status":"approved"
            }),
        )
        .unwrap();
        let currency: String = conn
            .query_row(
                "SELECT currency FROM ecr_transactions WHERE id='unknown-currency'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(currency, "UNKNOWN");
        assert!(original_ecr_currency(&conn, "unknown-currency").is_err());
    }

    fn outstanding_attempt_test_db() -> db::DbState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'durable-attempt-device', 'CAP Cashier', 'cash_register', 'RBS',
                'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed durable-attempt fiscal device");
        db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn direct_sale_attempt(
        id: &str,
        order_id: &str,
        status: &str,
        amount_cents: i64,
        marked: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "deviceId": "race-attempt-device",
            "orderId": order_id,
            "transactionType": "sale",
            "amount": amount_cents,
            "currency": "EUR",
            "status": status,
            "receiptData": if marked { serde_json::json!({"directSaleAdmissionVersion": 1}) } else { serde_json::Value::Null },
            "startedAt": "2026-09-30T12:00:00Z",
        })
    }

    #[tokio::test]
    async fn direct_sale_reservation_is_durable_before_dispatch_and_exact_original_only() {
        let (_cleanup, first, restarted) =
            file_backed_outstanding_attempt_test_dbs("direct-sale-order");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let original = direct_sale_attempt(
            "direct-sale-original",
            "direct-sale-order",
            "processing",
            2100,
            true,
        );
        dispatch_after_durable_direct_sale(
            &first,
            &original,
            Some("direct-sale-order"),
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect("original reserved before hardware");
        let competing = direct_sale_attempt(
            "direct-sale-second",
            "direct-sale-order",
            "processing",
            2100,
            true,
        );
        assert!(dispatch_after_durable_direct_sale(
            &restarted,
            &competing,
            Some("direct-sale-order"),
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        )
        .await
        .is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        persist_direct_sale_outcome(&first, "direct-sale-original", "approved", None, None)
            .expect("approved result persisted on the reserved row");
        let conn = restarted.conn.lock().unwrap();
        assert_eq!(
            direct_sale_projection(&conn, "direct-sale-order").unwrap()["id"],
            "direct-sale-original"
        );
        assert!(direct_sale_admission(&conn, "direct-sale-order", None).is_err());
        let original_payment = crate::payments::build_payment_record_input(&serde_json::json!({
            "orderId": "direct-sale-order", "method": "card", "amount": 21.0,
            "currency": "EUR", "transactionRef": "direct-sale-original",
            "paymentOrigin": "terminal", "terminalApproved": true,
            "terminalDeviceId": "race-attempt-device",
        }))
        .unwrap();
        assert!(direct_sale_admission(&conn, "direct-sale-order", Some(&original_payment)).is_ok());
        for (id, method, amount, amount_cents, currency, ref_id, origin, device) in [
            (
                "cash-sibling",
                "cash",
                21.0,
                2100,
                "EUR",
                "direct-sale-original",
                Some("manual"),
                Some("race-attempt-device"),
            ),
            (
                "null-origin",
                "card",
                21.0,
                2100,
                "EUR",
                "direct-sale-original",
                None,
                Some("race-attempt-device"),
            ),
            (
                "wrong-device",
                "card",
                21.0,
                2100,
                "EUR",
                "direct-sale-original",
                Some("terminal"),
                Some("other-device"),
            ),
            (
                "wrong-cents",
                "card",
                21.0,
                2099,
                "EUR",
                "direct-sale-original",
                Some("terminal"),
                Some("race-attempt-device"),
            ),
            (
                "wrong-currency",
                "card",
                21.0,
                2100,
                "USD",
                "direct-sale-original",
                Some("terminal"),
                Some("race-attempt-device"),
            ),
            (
                "wrong-ref",
                "card",
                21.0,
                2100,
                "EUR",
                "sibling-reference",
                Some("terminal"),
                Some("race-attempt-device"),
            ),
        ] {
            assert!(conn.execute(
                "INSERT INTO order_payments (id,order_id,method,amount,amount_cents,currency,status,transaction_ref,payment_origin,terminal_device_id,created_at,updated_at)
                 VALUES (?1,'direct-sale-order',?2,?3,?4,?5,'completed',?6,?7,?8,'now','now')",
                rusqlite::params![id,method,amount,amount_cents,currency,ref_id,origin,device],
            ).is_err(), "{id} must not represent or bypass the original");
        }
        conn.execute(
            "INSERT INTO orders (id,items,total_amount,total_amount_cents) VALUES ('foreign-order','[]',42,4200)",
            [],
        ).unwrap();
        assert!(conn.execute(
            "INSERT INTO order_payments (id,order_id,method,amount,amount_cents,currency,status,transaction_ref,payment_origin,terminal_device_id,created_at,updated_at)
             VALUES ('foreign-sibling','foreign-order','card',21.0,2100,'EUR','completed','direct-sale-original','terminal','race-attempt-device','now','now')",
            [],
        ).is_err(), "a foreign order cannot book the same ECR sale id");
        conn.execute(
            "INSERT INTO order_payments (id,order_id,method,amount,amount_cents,currency,status,transaction_ref,payment_origin,terminal_device_id,created_at,updated_at)
             VALUES ('exact-original','direct-sale-order','card',21.0,2100,'EUR','completed','direct-sale-original','terminal','race-attempt-device','now','now')",
            [],
        ).expect("only the exact original card payment may book");
        assert!(conn.execute(
            "INSERT INTO order_payments (id,order_id,method,amount,amount_cents,currency,status,transaction_ref,payment_origin,terminal_device_id,created_at,updated_at)
             VALUES ('duplicate-original','direct-sale-order','card',21.0,2100,'EUR','completed','direct-sale-original','terminal','race-attempt-device','now','now')",
            [],
        ).is_err());
        assert!(unresolved_direct_sales(&conn, "direct-sale-order")
            .unwrap()
            .is_empty());
        drop(conn);
        reserve_direct_sale(&restarted, &competing, Some("direct-sale-order"))
            .expect("a distinct remaining split portion may collect after exact booking");
    }

    #[tokio::test]
    async fn twint_retained_manual_receipt_refuses_fresh_card_sale_before_hardware_dispatch() {
        let (_cleanup, db, second) = file_backed_outstanding_attempt_test_dbs("manual-sale-order");
        {
            let conn = db.conn.lock().unwrap();
            let mut entry=crate::unsaved_payments::UnsavedChargedPayment::for_payment("manual-sale-order",&serde_json::json!({"orderId":"manual-sale-order","method":"twint","amount":12,"currency":"CHF","idempotencyKey":"retained-manual","metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"skip","qr_mode":"static_qr_manual"}}),None,"now").unwrap();
            entry.kind = "manual_twint_payment".into();
            crate::unsaved_payments::record(&conn, &entry).unwrap();
        }
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let attempt =
            direct_sale_attempt("new-sale", "manual-sale-order", "processing", 1200, true);
        let error = dispatch_after_durable_direct_sale(
            &second,
            &attempt,
            Some("manual-sale-order"),
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("TWINT_RECEIPT_PENDING"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            second
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM ecr_transactions", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn direct_sale_reservation_failure_sends_nothing_and_decline_releases() {
        let (_cleanup, first, _) = file_backed_outstanding_attempt_test_dbs("direct-sale-failure");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let declined = direct_sale_attempt(
            "direct-sale-declined",
            "direct-sale-failure",
            "processing",
            2100,
            true,
        );
        reserve_direct_sale(&first, &declined, Some("direct-sale-failure")).unwrap();
        persist_direct_sale_outcome(&first, "direct-sale-declined", "declined", None, None)
            .unwrap();
        let retry = direct_sale_attempt(
            "direct-sale-retry",
            "direct-sale-failure",
            "processing",
            2100,
            true,
        );
        dispatch_after_durable_direct_sale(&first, &retry, Some("direct-sale-failure"), || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .await
        .expect("definite decline allows fresh SALE");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let conn = first.conn.lock().unwrap();
        conn.execute_batch("DROP TABLE ecr_transactions").unwrap();
        drop(conn);
        assert!(dispatch_after_durable_direct_sale(
            &first,
            &direct_sale_attempt(
                "never-dispatched",
                "direct-sale-failure",
                "processing",
                2100,
                true
            ),
            Some("direct-sale-failure"),
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        )
        .await
        .is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn direct_sale_legacy_split_needs_exact_completed_card_reference_not_a_sibling() {
        let (_cleanup, state, _) = file_backed_outstanding_attempt_test_dbs("direct-sale-legacy");
        let conn = state.conn.lock().unwrap();
        // These rows predate v89. Its INSERT triggers never retroactively
        // rewrite a historical card row or require a new idempotency key.
        conn.execute_batch("DROP TRIGGER trg_direct_sale_payment_insert; DROP TRIGGER trg_direct_sale_payment_identity;").unwrap();
        db::ecr_insert_transaction(
            &conn,
            &direct_sale_attempt("legacy-sale", "direct-sale-legacy", "approved", 2100, false),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id,order_id,method,amount,amount_cents,currency,status,transaction_ref,payment_origin,created_at,updated_at)
             VALUES ('legacy-sibling','direct-sale-legacy','card',21.0,2100,'EUR','completed','different-sale','terminal','now','now')",
            [],
        ).unwrap();
        assert_eq!(
            unresolved_direct_sales(&conn, "direct-sale-legacy")
                .unwrap()
                .len(),
            1
        );
        assert!(direct_sale_admission(&conn, "direct-sale-legacy", None).is_err());
        conn.execute(
            "INSERT INTO order_payments (id,order_id,method,amount,amount_cents,currency,status,transaction_ref,payment_origin,created_at,updated_at)
             VALUES ('legacy-original','direct-sale-legacy','card',21.0,2100,'EUR','completed','legacy-sale','terminal','now','now')",
            [],
        ).unwrap();
        assert!(unresolved_direct_sales(&conn, "direct-sale-legacy").unwrap().is_empty(),
            "a historical split may lack terminal_device_id but its exact card/ref/cents/currency prove coverage");
    }

    #[tokio::test]
    async fn direct_sale_and_gift_debit_reservations_exclude_each_other_across_connections() {
        let (_cleanup, first, second) =
            file_backed_outstanding_attempt_test_dbs("direct-sale-gift-race");
        let insert_gift = |conn: &rusqlite::Connection, key: &str| {
            conn.execute(
            "INSERT INTO gift_card_redemption_attempts
             (idempotency_key,organization_id,branch_id,terminal_id,local_order_id,remote_order_id,
              amount_cents,currency,card_fingerprint,request_fingerprint,status,created_at,updated_at)
             VALUES (?1,'org','branch','terminal','direct-sale-gift-race','remote-order',1000,'EUR','fingerprint','request','pending','now','now')",
            [key],
        )
        };
        {
            let conn = second.conn.lock().unwrap();
            insert_gift(&conn, "gift-first").unwrap();
        }
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let sale = direct_sale_attempt(
            "sale-after-gift",
            "direct-sale-gift-race",
            "processing",
            1000,
            true,
        );
        assert!(dispatch_after_durable_direct_sale(
            &first,
            &sale,
            Some("direct-sale-gift-race"),
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        )
        .await
        .is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        {
            let conn = second.conn.lock().unwrap();
            // A proven never-sent rejection releases the original gift hold.
            conn.execute("UPDATE gift_card_redemption_attempts SET status='abandoned', definitive_rejection=1 WHERE idempotency_key='gift-first'", []).unwrap();
        }
        dispatch_after_durable_direct_sale(
            &first,
            &sale,
            Some("direct-sale-gift-race"),
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
        let conn = second.conn.lock().unwrap();
        assert!(insert_gift(&conn, "gift-after-sale").is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn second_connection_cannot_reserve_a_different_key_for_the_same_order() {
        let (_cleanup, first, second) =
            file_backed_outstanding_attempt_test_dbs("order-cross-process-race");
        let first_attempt = outstanding_processing_attempt(
            "race-attempt-first",
            "order-cross-process-race:collect-outstanding:first-key",
        );
        let second_attempt = outstanding_processing_attempt(
            "race-attempt-second",
            "order-cross-process-race:collect-outstanding:second-key",
        );
        let hardware_calls = std::sync::atomic::AtomicUsize::new(0);

        dispatch_after_durable_outstanding_attempt(
            &first,
            &first_attempt,
            |_| Ok(()),
            || async {
                hardware_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect("first process reserves and dispatches");

        let error = dispatch_after_durable_outstanding_attempt(
            &second,
            &second_attempt,
            |_| Ok(()),
            || async {
                hardware_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect_err("second key must lose the atomic per-order reservation");

        assert!(error.contains("unresolved outstanding fiscal attempt"));
        assert!(
            !error.contains("UNIQUE"),
            "must not expose raw SQLite errors"
        );
        assert_eq!(
            hardware_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the first process may contact hardware",
        );
    }

    #[tokio::test]
    async fn exact_processing_attempt_is_reconciled_without_redispatch_or_unique_error() {
        let (_cleanup, first, second) =
            file_backed_outstanding_attempt_test_dbs("order-exact-process-race");
        let attempt = outstanding_processing_attempt(
            "race-attempt-exact",
            "order-exact-process-race:collect-outstanding:stable-key",
        );
        let hardware_calls = std::sync::atomic::AtomicUsize::new(0);

        dispatch_after_durable_outstanding_attempt(
            &first,
            &attempt,
            |_| Ok(()),
            || async {
                hardware_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect("first process reserves and dispatches");

        let error = dispatch_after_durable_outstanding_attempt(
            &second,
            &attempt,
            |_| Ok(()),
            || async {
                hardware_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect_err("same processing attempt requires reconciliation");

        assert!(error.contains("unresolved outstanding fiscal attempt"));
        assert!(
            !error.contains("UNIQUE"),
            "must not expose raw SQLite errors"
        );
        assert_eq!(
            hardware_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an exact processing retry must never redispatch hardware",
        );
    }

    #[test]
    fn outstanding_attempt_identity_is_stable_and_reference_bound() {
        let first =
            outstanding_fiscal_transaction_id("order-1:collect-outstanding:stable-generation");
        let retry =
            outstanding_fiscal_transaction_id("order-1:collect-outstanding:stable-generation");
        let changed =
            outstanding_fiscal_transaction_id("order-1:collect-outstanding:changed-generation");

        assert_eq!(
            first, retry,
            "a retry must reuse the same hardware identity"
        );
        assert_ne!(
            first, changed,
            "a changed ledger generation needs a new identity"
        );
        assert!(first.starts_with("fiscal-outstanding-"));
        assert_eq!(first.len(), "fiscal-outstanding-".len() + 64);
    }

    #[test]
    fn definite_failure_is_deduplicated_for_the_same_attempt_but_not_a_fresh_one() {
        let state = outstanding_attempt_test_db();
        let conn = state.conn.lock().expect("lock definite failure database");
        conn.execute(
            "INSERT INTO ecr_transactions (
                id, device_id, order_id, transaction_type, amount, currency,
                status, receipt_data, error_message, started_at, completed_at
             ) VALUES (
                'declined-attempt-id', 'durable-attempt-device',
                'order-declined:collect-outstanding:same-key', 'fiscal_receipt',
                4200, 'EUR', 'declined', '{\"intendedMethod\":\"card\"}',
                'Declined', '2026-08-13T12:00:00Z', '2026-08-13T12:00:02Z'
             )",
            [],
        )
        .expect("seed definite declined attempt");

        let retry = find_definite_failed_fiscal_transaction(
            &conn,
            "order-declined:collect-outstanding:same-key",
        )
        .expect("query same-key failure")
        .expect("same-key failure must deduplicate");
        assert_eq!(retry["transactionId"], "declined-attempt-id");
        assert_eq!(retry["status"], "declined");
        assert!(find_definite_failed_fiscal_transaction(
            &conn,
            "order-declined:collect-outstanding:fresh-key",
        )
        .expect("query fresh-key reference")
        .is_none());
        assert!(
            reject_existing_unresolved_outstanding_attempt(
                &conn,
                &outstanding_processing_attempt(
                    "fresh-attempt-after-decline",
                    "order-declined:collect-outstanding:fresh-key",
                ),
            )
            .is_ok(),
            "a definite decline must release the per-order reservation"
        );

        let response = outstanding_definite_failure_retry_response(retry);
        assert_eq!(response["success"], false);
        assert_eq!(response["approved"], false);
        assert_eq!(response["deduplicated"], true);
        assert_eq!(response["requiresReconciliation"], false);
    }

    #[test]
    fn outstanding_fiscal_payload_fingerprint_detects_equal_total_item_edits() {
        let original = serde_json::json!({
            "items": [
                {"name": "Coffee", "quantity": 1, "price": 5.00, "taxRate": 24.0},
                {"name": "Cake", "quantity": 1, "price": 5.00, "taxRate": 13.0}
            ],
            "totalAmount": 10.00,
            "taxAmount": 1.72,
            "subtotal": 8.28,
            "discountAmount": 0.0,
            "tipAmount": 0.0,
            "orderType": "takeaway"
        });
        let equal_total_edit = serde_json::json!({
            "items": [
                {"name": "Tea", "quantity": 1, "price": 5.00, "taxRate": 24.0},
                {"name": "Cake", "quantity": 1, "price": 5.00, "taxRate": 13.0}
            ],
            "totalAmount": 10.00,
            "taxAmount": 1.72,
            "subtotal": 8.28,
            "discountAmount": 0.0,
            "tipAmount": 0.0,
            "orderType": "takeaway"
        });

        assert_ne!(
            outstanding_fiscal_payload_fingerprint(&original)
                .expect("fingerprint original fiscal payload"),
            outstanding_fiscal_payload_fingerprint(&equal_total_edit)
                .expect("fingerprint edited fiscal payload"),
            "equal-total item edits must invalidate a pending fiscal collection",
        );
    }

    #[tokio::test]
    async fn durable_attempt_is_visible_before_dispatch_and_insert_failure_skips_hardware() {
        let state = outstanding_attempt_test_db();
        state
            .conn
            .lock()
            .expect("lock durable attempt fixture")
            .execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents)
                 VALUES ('order-durable', '[]', 42.00, 4200)",
                [],
            )
            .expect("seed the order whose outstanding amount is collected");
        let attempt_id = outstanding_fiscal_transaction_id(
            "order-durable:collect-outstanding:stable-generation",
        );
        let attempt = serde_json::json!({
            "id": attempt_id.clone(),
            "deviceId": "durable-attempt-device",
            "orderId": "order-durable:collect-outstanding:stable-generation",
            "transactionType": "fiscal_receipt",
            "amount": 4200,
            "currency": "EUR",
            "status": "processing",
            "receiptData": { "intendedMethod": "card" },
            "startedAt": "2026-08-13T12:00:00Z",
        });

        let visible_status = dispatch_after_durable_outstanding_attempt(
            &state,
            &attempt,
            |_| Ok(()),
            || async {
                let conn = state
                    .conn
                    .lock()
                    .expect("lock attempt database during dispatch");
                conn.query_row(
                    "SELECT status FROM ecr_transactions WHERE id = ?1",
                    rusqlite::params![attempt_id],
                    |row| row.get::<_, String>(0),
                )
                .expect("attempt must be committed before hardware dispatch")
            },
        )
        .await
        .expect("persist then dispatch");
        assert_eq!(visible_status, "processing");

        let hardware_calls = std::sync::atomic::AtomicUsize::new(0);
        let error = dispatch_after_durable_outstanding_attempt(
            &state,
            &attempt,
            |_| Ok(()),
            || async {
                hardware_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect_err("duplicate durable identity must fail before hardware");
        assert!(error.contains("persist outstanding fiscal attempt"));
        assert_eq!(
            hardware_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "persistence failure must never reach hardware",
        );
    }

    #[tokio::test]
    async fn equal_total_edit_before_reservation_fails_before_hardware_dispatch() {
        let state = outstanding_attempt_test_db();
        let original = serde_json::json!({
            "items": [{"name": "Coffee", "quantity": 1, "price": 10.00}],
            "totalAmount": 10.00,
        });
        let edited_items = serde_json::json!([
            {"name": "Tea", "quantity": 1, "price": 10.00}
        ]);
        let intended = serde_json::json!({"method": "cash", "amount": 10.00});
        let tax_rates = vec![ecr::protocol::TaxRateConfig {
            code: "A".into(),
            rate: 24.0,
            label: "Standard".into(),
            department: Some(1),
        }];
        let expected_order_fingerprint = outstanding_fiscal_payload_fingerprint(&original)
            .expect("fingerprint original fiscal order");
        let expected_fiscal = ecr::fiscal::build_fiscal_data_for_outstanding_checkout(
            &original,
            &[],
            &intended,
            &tax_rates,
            None,
            &ecr::fiscal::FiscalLineContext::default(),
        )
        .expect("build expected fiscal payload");
        {
            let conn = state.conn.lock().expect("lock edit test database");
            conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents)
                 VALUES ('edited-before-reserve-order', ?1, 10.00, 1000)",
                rusqlite::params![original["items"].to_string()],
            )
            .expect("seed original order");
            conn.execute(
                "UPDATE orders SET items = ?1 WHERE id = 'edited-before-reserve-order'",
                rusqlite::params![edited_items.to_string()],
            )
            .expect("simulate equal-total edit before reservation");
        }
        let reference = "edited-before-reserve-order:collect-outstanding:generation";
        let attempt = serde_json::json!({
            "id": outstanding_fiscal_transaction_id(reference),
            "deviceId": "durable-attempt-device",
            "orderId": reference,
            "transactionType": "fiscal_receipt",
            "amount": 1000,
            "currency": "EUR",
            "status": "processing",
            "receiptData": { "intendedMethod": "cash" },
            "startedAt": "2026-08-13T12:00:00Z",
        });
        let hardware_calls = std::sync::atomic::AtomicUsize::new(0);
        let error = dispatch_after_durable_outstanding_attempt(
            &state,
            &attempt,
            |conn| {
                verify_authoritative_outstanding_fiscal_payload(
                    conn,
                    "edited-before-reserve-order",
                    &expected_order_fingerprint,
                    &expected_fiscal,
                    &[],
                    &intended,
                    &tax_rates,
                    None,
                )
            },
            || async {
                hardware_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect_err("stale fiscal payload must fail reservation");

        assert!(error
            .to_ascii_lowercase()
            .contains("fiscal payload changed"));
        assert_eq!(
            hardware_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "stale order data must not reach hardware",
        );
        let attempt_count: i64 = state
            .conn
            .lock()
            .expect("lock after rejected reservation")
            .query_row(
                "SELECT COUNT(*) FROM ecr_transactions WHERE order_id = ?1",
                rusqlite::params![reference],
                |row| row.get(0),
            )
            .expect("count rejected attempts");
        assert_eq!(
            attempt_count, 0,
            "failed validation must roll back reservation"
        );
    }

    #[test]
    fn parse_required_device_id_supports_string_and_object() {
        let from_string = parse_required_device_id(Some(serde_json::json!("device-1")))
            .expect("string device id should parse");
        let from_object = parse_required_device_id(Some(serde_json::json!({
            "deviceId": "device-2"
        })))
        .expect("object device id should parse");
        assert_eq!(from_string, "device-1");
        assert_eq!(from_object, "device-2");
    }

    #[test]
    fn parse_discover_args_supports_legacy_tuple_and_object() {
        let (types_from_legacy, timeout_from_legacy) = parse_discover_args(
            Some(serde_json::json!(["USB", "bluetooth"])),
            Some(serde_json::json!(15)),
        );
        assert_eq!(
            types_from_legacy,
            vec!["usb".to_string(), "bluetooth".to_string()]
        );
        assert_eq!(timeout_from_legacy, Some(15));

        let (types_from_object, timeout_from_object) = parse_discover_args(
            Some(serde_json::json!({
                "connectionTypes": ["network"],
                "connectionType": "serial_usb",
                "timeoutMs": 30
            })),
            None,
        );
        assert_eq!(
            types_from_object,
            vec!["network".to_string(), "serial_usb".to_string()]
        );
        assert_eq!(timeout_from_object, Some(30));
    }

    #[test]
    fn parse_update_device_payload_supports_legacy_and_object() {
        let legacy = parse_update_device_payload(
            Some(serde_json::json!("device-a")),
            Some(serde_json::json!({ "enabled": false })),
        )
        .expect("legacy tuple should parse");
        assert_eq!(legacy.device_id, "device-a");
        assert_eq!(
            legacy.updates.get("enabled").and_then(|v| v.as_bool()),
            Some(false)
        );

        let object = parse_update_device_payload(
            Some(serde_json::json!({
                "deviceId": "device-b",
                "updates": { "name": "Counter Terminal" }
            })),
            None,
        )
        .expect("object payload should parse");
        assert_eq!(object.device_id, "device-b");
        assert_eq!(
            object.updates.get("name").and_then(|v| v.as_str()),
            Some("Counter Terminal")
        );
    }

    #[test]
    fn paired_card_tip_is_an_unsent_manual_step_after_restart() {
        let response = unsent_checkout("orderDashboard.registerCardTip", "card");
        assert_eq!(response["skipped"], true);
        assert_eq!(response["approved"], false);
        assert_eq!(response["requiresReconciliation"], false);
        assert!(proven_unsent_reason(response["errorKey"].as_str()));
        assert_eq!(unsent_checkout("disconnected", "card")["skipped"], false);
    }

    #[test]
    fn parse_amount_and_options_payload_supports_object_shape() {
        let parsed = parse_amount_and_options_payload(
            Some(serde_json::json!({
                "amount": 12.5,
                "deviceId": "device-9",
                "orderId": "order-1"
            })),
            None,
        );
        assert_eq!(parsed.amount, 12.5);
        assert_eq!(
            parsed.options.get("deviceId").and_then(|v| v.as_str()),
            Some("device-9")
        );
    }

    #[test]
    fn parse_void_transaction_payload_supports_legacy_tuple_and_object() {
        let legacy = parse_void_transaction_payload(
            Some(serde_json::json!("tx-1")),
            Some(serde_json::json!("device-1")),
        )
        .expect("legacy void payload should parse");
        assert_eq!(legacy.transaction_id, "tx-1");
        assert_eq!(legacy.device_id.as_deref(), Some("device-1"));

        let object = parse_void_transaction_payload(
            Some(serde_json::json!({
                "transactionId": "tx-2",
                "deviceId": "device-2"
            })),
            None,
        )
        .expect("object void payload should parse");
        assert_eq!(object.transaction_id, "tx-2");
        assert_eq!(object.device_id.as_deref(), Some("device-2"));
    }

    #[test]
    fn parse_recent_transactions_limit_accepts_number_and_object() {
        let from_number = parse_recent_transactions_limit(Some(serde_json::json!(25)));
        let from_object = parse_recent_transactions_limit(Some(serde_json::json!({ "limit": 40 })));
        assert_eq!(from_number, 25);
        assert_eq!(from_object, 40);
    }

    #[test]
    fn parse_query_filters_payload_supports_device_string() {
        let parsed = parse_query_filters_payload(Some(serde_json::json!("device-11")));
        assert_eq!(
            parsed.get("deviceId").and_then(|v| v.as_str()),
            Some("device-11")
        );
    }

    #[test]
    fn ambiguous_fiscal_timeout_is_found_before_hardware_retry() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'device-1', 'CAP Cashier', 'cash_register', 'RBS',
                'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed fiscal device");
        conn.execute(
            "INSERT INTO ecr_transactions (
                id, device_id, order_id, transaction_type, amount, currency,
                status, terminal_reference, error_message, raw_response,
                started_at, completed_at
             ) VALUES (
                'tx-timeout-1', 'device-1', 'order-stable-1', 'fiscal_receipt',
                1, 'EUR', 'timeout', 'pos-tauri-tx-timeout-1.txt',
                'Completion unknown', '{\"requiresReconciliation\":true}',
                '2026-07-24T12:00:00Z', '2026-07-24T12:02:00Z'
             )",
            [],
        )
        .expect("seed ambiguous transaction");

        let found = find_ambiguous_fiscal_transaction(&conn, "order-stable-1")
            .expect("query ambiguous transaction")
            .expect("timeout must block retry");
        assert_eq!(found["transactionId"], "tx-timeout-1");
        assert_eq!(found["status"], "timeout");
        assert_eq!(found["rawResponse"]["requiresReconciliation"], true);
        assert!(find_ambiguous_fiscal_transaction(&conn, "another-order")
            .expect("query other order")
            .is_none());
    }

    #[test]
    fn outstanding_approval_retry_requires_the_same_method_and_an_unpersisted_reference() {
        let existing = serde_json::json!({
            "transactionId": "fiscal-approved-1",
            "intendedMethod": "card",
        });

        assert!(validate_existing_outstanding_approval(&existing, "card", &[]).is_ok());
        assert!(
            validate_existing_outstanding_approval(&existing, "cash", &[])
                .expect_err("changed tender must require reconciliation")
                .contains("Reconcile")
        );
        assert!(validate_existing_outstanding_approval(
            &existing,
            "card",
            &[serde_json::json!({
                "status": "completed",
                "transactionRef": "fiscal-approved-1",
            })],
        )
        .expect_err("already persisted approval must not be reused")
        .contains("Reconcile"));
        assert!(validate_existing_outstanding_approval(
            &serde_json::json!({
                "transactionId": "legacy-approved-without-method",
            }),
            "card",
            &[],
        )
        .expect_err("unbound legacy approval must fail closed")
        .contains("Reconcile"));
    }

    #[test]
    fn approved_fiscal_lookup_restores_the_bound_intended_method() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'device-bound', 'CAP Cashier', 'cash_register', 'RBS',
                'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed fiscal device");
        conn.execute(
            "INSERT INTO ecr_transactions (
                id, device_id, order_id, transaction_type, amount, currency,
                status, receipt_data, started_at, completed_at
             ) VALUES (
                'tx-bound-card', 'device-bound', 'collection-reference',
                'fiscal_receipt', 5000, 'EUR', 'approved',
                '{\"intendedMethod\":\"card\"}',
                '2026-08-13T12:00:00Z', '2026-08-13T12:00:01Z'
             )",
            [],
        )
        .expect("seed bound approval");

        let found = find_approved_fiscal_transaction(&conn, "collection-reference")
            .expect("query approved transaction")
            .expect("approved transaction");
        assert_eq!(found["transactionId"], "tx-bound-card");
        assert_eq!(found["intendedMethod"], "card");
    }

    #[test]
    fn cross_generation_outstanding_approval_blocks_new_hardware_until_reconciled() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'device-cross-generation', 'CAP Cashier', 'cash_register', 'RBS',
                'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed fiscal device");
        conn.execute(
            "INSERT INTO ecr_transactions (
                id, device_id, order_id, transaction_type, amount, currency,
                status, receipt_data, started_at, completed_at
             ) VALUES (
                'tx-old-generation', 'device-cross-generation',
                'order-cross:collect-outstanding:5000:0:5000:attempt-old',
                'fiscal_receipt', 5000, 'EUR', 'approved',
                '{\"intendedMethod\":\"card\"}',
                '2026-08-13T12:00:00Z', '2026-08-13T12:00:01Z'
             )",
            [],
        )
        .expect("seed unreconciled approval");

        let found = find_unreconciled_outstanding_fiscal_attempt(&conn, "order-cross", &[], None)
            .expect("scan outstanding attempts")
            .expect("old approval must block a new generation");
        assert_eq!(found["transactionId"], "tx-old-generation");
        assert_eq!(found["intendedMethod"], "card");

        let represented = find_unreconciled_outstanding_fiscal_attempt(
            &conn,
            "order-cross",
            &[serde_json::json!({
                "status": "completed",
                "transactionRef": "tx-old-generation",
            })],
            None,
        )
        .expect("scan reconciled attempts");
        assert!(represented.is_none());
    }

    #[test]
    fn cross_generation_orphan_marker_blocks_new_hardware_until_reconciled() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        crate::db::set_setting(
            &conn,
            "ecr_orphaned_receipts",
            "order-orphan:collect-outstanding:4200:0:4200:attempt-old",
            &serde_json::json!({
                "id": "tx-orphan-old",
                "status": "approved",
                "receiptData": { "intendedMethod": "card" },
            })
            .to_string(),
        )
        .expect("seed orphan approval marker");

        let found = find_unreconciled_outstanding_fiscal_attempt(&conn, "order-orphan", &[], None)
            .expect("scan orphaned outstanding attempts")
            .expect("orphan approval must block another charge");
        assert_eq!(found["transactionId"], "tx-orphan-old");
        assert_eq!(found["orphanedLocally"], true);
        assert_eq!(found["intendedMethod"], "card");
    }

    #[test]
    fn older_unreconciled_attempt_wins_over_the_exact_retry_candidate() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'device-multiple-attempts', 'CAP Cashier', 'cash_register', 'RBS',
                'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed fiscal device");
        for (id, reference, started_at) in [
            (
                "tx-old-unreconciled",
                "order-multiple:collect-outstanding:5000:0:5000:attempt-old",
                "2026-08-13T12:00:00Z",
            ),
            (
                "tx-exact-retry",
                "order-multiple:collect-outstanding:4500:500:4000:attempt-current",
                "2026-08-13T12:01:00Z",
            ),
        ] {
            conn.execute(
                "INSERT INTO ecr_transactions (
                    id, device_id, order_id, transaction_type, amount, currency,
                    status, receipt_data, started_at, completed_at
                 ) VALUES (?1, 'device-multiple-attempts', ?2, 'fiscal_receipt',
                    4000, 'EUR', 'approved', '{\"intendedMethod\":\"card\"}',
                    ?3, ?3)",
                rusqlite::params![id, reference, started_at],
            )
            .expect("seed outstanding approval");
        }

        let found = find_unreconciled_outstanding_fiscal_attempt(
            &conn,
            "order-multiple",
            &[],
            Some("order-multiple:collect-outstanding:4500:500:4000:attempt-current"),
        )
        .expect("scan all outstanding attempts")
        .expect("older approval must block the exact retry");

        assert_eq!(found["transactionId"], "tx-old-unreconciled");
    }

    #[test]
    fn outstanding_receipt_build_failure_is_a_reconciliation_result() {
        let result = outstanding_fiscal_build_failure(
            "The payment ledger has an invalid net amount".to_string(),
        );

        assert_eq!(result["success"], false);
        assert_eq!(result["approved"], false);
        assert_eq!(result["requiresReconciliation"], true);
        assert!(result["error"]
            .as_str()
            .expect("error message")
            .contains("invalid net amount"));
    }

    #[test]
    fn exact_orphaned_approval_retry_is_deduplicated_without_new_hardware() {
        let orphan = serde_json::json!({
            "transactionId": "tx-orphan-exact",
            "orderReference": "order-orphan:collect-outstanding:4200:0:4200:attempt-1",
            "status": "approved",
            "intendedMethod": "card",
            "orphanedLocally": true,
        });

        let response = outstanding_approval_retry_response(&orphan, "card", &[]);

        assert_eq!(response["success"], true);
        assert_eq!(response["approved"], true);
        assert_eq!(response["deduplicated"], true);
        assert_eq!(response["orphanedLocally"], true);
        assert_eq!(response["transaction"]["transactionId"], "tx-orphan-exact");
    }

    #[test]
    fn multiple_exact_approvals_fail_closed_instead_of_choosing_one() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'device-duplicate-exact', 'CAP Cashier', 'cash_register', 'RBS',
                'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed fiscal device");
        let reference = "order-duplicate:collect-outstanding:4200:0:4200:ledger:attempt";
        for (id, started_at) in [
            ("tx-exact-one", "2026-08-13T12:00:00Z"),
            ("tx-exact-two", "2026-08-13T12:01:00Z"),
        ] {
            conn.execute(
                "INSERT INTO ecr_transactions (
                    id, device_id, order_id, transaction_type, amount, currency,
                    status, receipt_data, started_at, completed_at
                 ) VALUES (?1, 'device-duplicate-exact', ?2, 'fiscal_receipt',
                    4200, 'EUR', 'approved', '{\"intendedMethod\":\"card\"}',
                    ?3, ?3)",
                rusqlite::params![id, reference, started_at],
            )
            .expect("seed exact approval");
        }

        let found = find_unreconciled_outstanding_fiscal_attempt(
            &conn,
            "order-duplicate",
            &[],
            Some(reference),
        )
        .expect("scan duplicate exact approvals")
        .expect("duplicates require reconciliation");

        assert_eq!(found["multipleUnreconciledAttempts"], true);
    }

    #[test]
    fn fiscal_receipt_persistence_enqueues_remote_order_backfill() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        crate::sync_queue::create_tables(&conn).expect("create parity queue tables");
        crate::db::set_setting(
            &conn,
            "terminal",
            "organization_id",
            "22222222-2222-2222-2222-222222222222",
        )
        .expect("seed organization");

        conn.execute(
            "INSERT INTO ecr_devices (
                 id, name, device_type, brand, protocol, connection_type, connection_details
             ) VALUES (
                 'device-1', 'Fiscal Device', 'cash_register', 'generic', 'generic', 'serial_usb', '{}'
             )",
            [],
        )
        .expect("seed ecr device");
        conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-fiscal-receipt', 'remote-order-fiscal-receipt',
                 '[]', 22.0, 2200, 'completed', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed synced order");

        db::ecr_insert_transaction(
            &conn,
            &register_receipt_attempt("tx-fiscal-1", "order-fiscal-receipt"),
        )
        .expect("reserve fiscal transaction");
        let response = register_answer("tx-fiscal-1", "approved");

        save_register_receipt_outcome(
            &mut conn,
            "tx-fiscal-1",
            "approved",
            Some(&response),
            None,
            "order-fiscal-receipt",
            Some("FISC-000123"),
        )
        .expect("persist fiscal transaction");

        let local_receipt: String = conn
            .query_row(
                "SELECT fiscal_receipt_number FROM ecr_transactions WHERE id = 'tx-fiscal-1'",
                [],
                |row| row.get(0),
            )
            .expect("local fiscal receipt number");
        assert_eq!(local_receipt, "FISC-000123");

        let queue_payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = 'order-fiscal-receipt'",
                [],
                |row| row.get(0),
            )
            .expect("queued order backfill");
        let queued = serde_json::from_str::<serde_json::Value>(&queue_payload)
            .expect("parse queued payload");
        assert_eq!(
            queued
                .get("fiscalReceiptNumber")
                .and_then(serde_json::Value::as_str),
            Some("FISC-000123")
        );
        assert_eq!(
            queued.get("status").and_then(serde_json::Value::as_str),
            Some("completed")
        );
    }

    #[test]
    fn initial_vat_refusals_are_durable_and_strict() {
        let _keys = crate::tests::fake_keyring::install_empty();
        for reason in [
            "orderDashboard.registerVatMissing:17",
            ecr::fiscal::VAT_UNREADABLE,
        ] {
            let (_cleanup, first, second, identity, _) = initial_fiscal_fixture();
            persist_initial_not_sent(&first, &identity, "race-attempt-device", "cash", reason)
                .unwrap();
            let saved = find_definite_failed_fiscal_transaction(
                &second.conn.lock().unwrap(),
                "initial-original",
            )
            .unwrap()
            .unwrap();
            assert_eq!(saved["notSentReason"], reason);
        }
        for reason in [
            "orderDashboard.registerVatMissing:NaN",
            "orderDashboard.registerVatMissing:",
            "orderDashboard.registerVatUnreadable:17",
        ] {
            assert!(fiscal_refusal(reason).is_none());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn proven_receipt_refusal_allows_cash_but_never_approves_paired_card() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        for method in ["card", "cash"] {
            let (_cleanup, first, second, _, _) = initial_fiscal_fixture();
            let payment = serde_json::json!({"method":method,"amount":10});
            let identity = initial_fiscal_identity(
                &first.conn.lock().unwrap(),
                "initial-original",
                &initial_fiscal_order(),
                &payment,
            )
            .unwrap();
            let proof = serde_json::json!({"initialFiscalAttempt":identity,"intendedMethod":method,
                "dispatchProof":"not_sent","notSentReason":"orderDashboard.registerVatMissing:17"});
            db::ecr_insert_transaction(&second.conn.lock().unwrap(), &serde_json::json!({
                "id":initial_fiscal_transaction_id(&identity),"orderId":"initial-original","deviceId":"race-attempt-device",
                "status":"not_sent","transactionType":"fiscal_receipt","amount":0,"receiptData":proof})).unwrap();
            let result = fiscal_checkout_for_order_payload(
                &first,
                &ecr::DeviceManager::new(),
                "initial-original",
                &initial_fiscal_order(),
                &payment,
                None,
            )
            .await
            .unwrap();
            assert_eq!(result["approved"], false);
            assert_eq!(result["rate"], "17");
            assert_eq!(result["skipped"] == true, method == "cash");
        }
    }

    #[test]
    fn unsent_print_is_idempotent_and_does_not_reserve_collection() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let state = outstanding_attempt_test_db();
        let conn = state.conn.lock().unwrap();
        for _ in 0..2 {
            save_unsent_receipt(
                &conn,
                "durable-attempt-device",
                "order-register",
                ecr::fiscal::RECORDED_CARD,
                "first",
            )
            .unwrap();
        }
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM ecr_transactions WHERE order_id='order-register'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert!(
            find_definite_failed_fiscal_transaction(&conn, "order-register")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unsent_receipt_is_a_definite_refusal_and_can_be_retried() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let state = outstanding_attempt_test_db();
        let conn = state.conn.lock().unwrap();
        let reason = ecr::fiscal::RECORDED_CARD;
        save_unsent_receipt(
            &conn,
            "durable-attempt-device",
            "order-register",
            reason,
            "first",
        )
        .unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT status FROM ecr_transactions WHERE order_id='order-register'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "not_sent"
        );
        assert!(earlier_register_receipt(&conn, "order-register", None)
            .unwrap()
            .is_none());
        assert!(
            find_definite_failed_fiscal_transaction(&conn, "order-register")
                .unwrap()
                .is_none()
        );
        let refusal = fiscal_refusal(reason).unwrap();
        assert_eq!(refusal["requiresReconciliation"], false);
        assert_eq!(refusal["errorKey"], reason);
        assert_eq!(
            fiscal_refusal("orderDashboard.registerVatMissing:17").unwrap()["rate"],
            "17"
        );
        assert!(
            ecr::fiscal::register_tax_rates(&serde_json::json!({"taxRates":"broken"})).is_err()
        );
    }

    fn register_receipt_attempt(id: &str, order_id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "deviceId": "device-1",
            "orderId": order_id,
            "transactionType": "fiscal_receipt",
            "amount": 2200,
            "currency": "EUR",
            "status": "processing",
            "startedAt": "2026-05-21T19:00:00Z",
        })
    }

    fn register_answer(id: &str, status: &str) -> ecr::protocol::TransactionResponse {
        let status: ecr::protocol::TransactionStatus =
            serde_json::from_value(serde_json::json!(status)).expect("register status");
        ecr::protocol::TransactionResponse {
            transaction_id: id.to_string(),
            status,
            authorization_code: None,
            terminal_reference: None,
            fiscal_receipt_number: Some("FISC-000123".to_string()),
            fiscal_z_number: None,
            card_type: None,
            card_last_four: None,
            entry_method: None,
            customer_receipt_lines: None,
            merchant_receipt_lines: None,
            error_message: None,
            error_code: None,
            raw_response: None,
            started_at: "2026-05-21T19:00:00Z".to_string(),
            completed_at: "2026-05-21T19:00:01Z".to_string(),
        }
    }

    /// Ask for the receipt of `order`, answering as the register would, and
    /// count how often the register was asked.
    async fn print_register_receipt(
        db: &db::DbState,
        sends: &std::sync::atomic::AtomicUsize,
        id: &str,
        request: Option<&str>,
        answer: Result<ecr::protocol::TransactionResponse, String>,
    ) -> serde_json::Value {
        let mut attempt = register_receipt_attempt(id, "order-register");
        attempt["deviceId"] = serde_json::json!("durable-attempt-device");
        print_register_receipt_once(db, "order-register", request, &attempt, || {
            // The attempt is already on record, and nothing holds the database.
            let status: String = db
                .conn
                .try_lock()
                .expect("the database is free while the register prints")
                .query_row(
                    "SELECT status FROM ecr_transactions WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .expect("reserved attempt");
            assert_eq!(status, "processing");
            sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { answer }
        })
        .await
        .expect("register receipt")
    }

    #[tokio::test]
    async fn a_register_receipt_with_an_unclear_answer_is_never_sent_again() {
        for (case, answer) in [
            ("lost answer", Err("Timeout waiting for reply".to_string())),
            ("timeout", Ok(register_answer("first", "timeout"))),
            ("error", Ok(register_answer("first", "error"))),
            ("processing", Ok(register_answer("first", "processing"))),
            ("another receipt", Ok(register_answer("other", "approved"))),
        ] {
            let db = outstanding_attempt_test_db();
            let sends = std::sync::atomic::AtomicUsize::new(0);
            let first = print_register_receipt(&db, &sends, "first", None, answer).await;
            assert_eq!(first["success"], false, "{case}");
            assert_eq!(first["requiresReconciliation"], true, "{case}");

            let approved = Ok(register_answer("second", "approved"));
            let second = print_register_receipt(&db, &sends, "second", None, approved).await;
            assert_eq!(second["success"], false, "{case}");
            assert_eq!(second["requiresReconciliation"], true, "{case}");
            assert_eq!(sends.into_inner(), 1, "{case}");
        }
    }

    #[tokio::test]
    async fn a_register_receipt_left_by_a_crash_or_by_the_checkout_is_not_sent_again() {
        let db = outstanding_attempt_test_db();
        let sends = std::sync::atomic::AtomicUsize::new(0);
        let mut left = register_receipt_attempt("crashed", "checkout-request");
        left["deviceId"] = serde_json::json!("durable-attempt-device");
        db::ecr_insert_transaction(&db.conn.lock().unwrap(), &left).unwrap();

        let answer = Ok(register_answer("next", "approved"));
        let next =
            print_register_receipt(&db, &sends, "next", Some("checkout-request"), answer).await;
        assert_eq!(next["requiresReconciliation"], true);
        assert_eq!(sends.into_inner(), 0);
    }

    #[tokio::test]
    async fn an_approved_register_receipt_prints_once_and_a_refused_one_may_be_tried_again() {
        let db = outstanding_attempt_test_db();
        crate::sync_queue::create_tables(&db.conn.lock().unwrap()).expect("queue tables");
        let sends = std::sync::atomic::AtomicUsize::new(0);
        let refused = Ok(register_answer("refused", "declined"));
        let first = print_register_receipt(&db, &sends, "refused", None, refused).await;
        assert_eq!(first["success"], false);
        assert!(first["requiresReconciliation"].is_null());

        let approved = Ok(register_answer("approved", "approved"));
        let second = print_register_receipt(&db, &sends, "approved", None, approved).await;
        assert_eq!(second["success"], true);

        let again = Ok(register_answer("again", "approved"));
        let third = print_register_receipt(&db, &sends, "again", None, again).await;
        assert_eq!(third["alreadyIssued"], true);
        assert_eq!(sends.into_inner(), 2);
    }

    // Coordinator decision (A), 01/11/2026: a split from the menu has no order until its first portion is paid, so
    // that portion's card SALE is bound to its checkout. The dispatch closure is the paused terminal: it only counts
    // the sends, and it checks that no writer is held while it runs.
    const SPLIT_CHECKOUT: &str = "checkout-split-first";

    #[test]
    fn table_card_reserves_gross_but_only_principal_consumes_the_check() {
        let (_cleanup, first, restarted) = file_backed_outstanding_attempt_test_dbs("table-order");
        first.conn.lock().unwrap().execute("UPDATE orders SET total_amount=23.65,total_amount_cents=2365,table_session_id='table-session'", []).unwrap();
        let mut sale = direct_sale_attempt("table-sale", "table-order", "processing", 2465, true);
        assert!(reserve_direct_sale(&first, &sale, Some("table-order")).is_err());
        sale["receiptData"]["tableSessionId"] = serde_json::json!("table-session");
        sale["receiptData"]["tipAllocation"] = serde_json::json!({"tipAmount":1});
        let allocation = serde_json::json!({"seatNumber":1,
            "items":[{"orderItemId":"meal","quantity":1,"amountCents":2365}]});
        sale["receiptData"]["tableAllocation"] = allocation.clone();
        reserve_direct_sale(&first, &sale, Some("table-order")).unwrap();
        persist_direct_sale_outcome(&first, "table-sale", "approved", None, None).unwrap();
        let view = direct_sale_projection(&restarted.conn.lock().unwrap(), "table-order").unwrap();
        assert_eq!(view["amountCents"], 2465);
        assert_eq!(view["tipAllocation"]["tipAmount"], 1);
        assert_eq!(view["tableSessionId"], "table-session");
        assert_eq!(view["tableAllocation"], allocation);
        let conn = restarted.conn.lock().unwrap();
        let mut payment = serde_json::json!({
            "orderId":"table-order","method":"card","amount":24.65,"currency":"EUR",
            "transactionRef":"table-sale","paymentOrigin":"terminal","terminalDeviceId":"race-attempt-device",
            "tableSessionId":"table-session","seatNumber":1,"tipAmount":1,
            "items":[{"order_item_id":"meal","quantity":1,"itemAmount":23.65}]
        });
        let admits = |payload: &Value| {
            let input = crate::payments::build_payment_record_input(payload).unwrap();
            direct_sale_admission(&conn, "table-order", Some(&input)).is_ok()
        };
        assert!(admits(&payment));
        for (path, changed) in [
            ("/seatNumber", serde_json::json!(2)),
            ("/items/0/order_item_id", serde_json::json!("other")),
            ("/items/0/quantity", serde_json::json!(2)),
            ("/items/0/itemAmount", serde_json::json!(12)),
            ("/tipAmount", serde_json::json!(0)),
        ] {
            let mut other = payment.clone();
            *other.pointer_mut(path).unwrap() = changed;
            assert!(!admits(&other), "{path}");
        }
        conn.execute_batch("UPDATE ecr_transactions SET receipt_data=json_remove(receipt_data,'$.tableAllocation')").unwrap();
        assert!(!admits(&payment));
        payment["items"] = serde_json::json!([]);
        assert!(!admits(&payment));
        assert_eq!(
            direct_sale_projection(&conn, "table-order").unwrap()["requiresReconciliation"],
            true
        );
        drop(conn);
        assert!(reserve_direct_sale(&restarted, &sale, Some("table-order")).is_err());
    }

    #[test]
    fn table_sale_retry_does_not_book_a_different_seat() {
        let (_cleanup, first, restarted) = file_backed_outstanding_attempt_test_dbs("retry-order");
        first
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE orders SET table_session_id='session'", [])
            .unwrap();
        let mut sale = direct_sale_attempt("table-retry", "retry-order", "processing", 1000, true);
        sale["receiptData"]["tableSessionId"] = serde_json::json!("session");
        sale["receiptData"]["tipAllocation"] = serde_json::json!({"tipAmount":0});
        sale["receiptData"]["tableAllocation"] = serde_json::json!({"seatNumber":1,"items":[]});
        reserve_direct_sale(&first, &sale, Some("retry-order")).unwrap();
        persist_direct_sale_outcome(&first, "table-retry", "approved", None, None).unwrap();
        let mut payload = serde_json::json!({
            "orderId":"retry-order","method":"card","amount":10,"currency":"EUR",
            "transactionRef":"table-retry","paymentOrigin":"terminal","terminalApproved":true,
            "terminalDeviceId":"race-attempt-device","tableSessionId":"session","seatNumber":2
        });
        let retry = |payment: &Value| {
            let entry = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
                "retry-order",
                payment,
                None,
                "2026-09-30T12:00:00Z",
            )
            .unwrap();
            crate::unsaved_payments::write_recorded_payment(&restarted, &entry)
        };
        let wrong = retry(&payload).unwrap_err();
        assert!(wrong.contains("earlier direct card SALE"), "{wrong}");
        payload["seatNumber"] = serde_json::json!(1);
        retry(&payload).unwrap();
        let conn = restarted.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn split_sale_keeps_the_original_tip_after_restart() {
        let (_cleanup, first, restarted) =
            file_backed_outstanding_attempt_test_dbs("unrelated-order");
        let mut attempt = checkout_sale_attempt("split-tip", "processing", 400);
        let allocation = serde_json::json!({"tipAmount":1,"tipRecipientRole":"staff","tipRecipientStaffId":"Jo"});
        attempt["receiptData"]["tipAllocation"] = allocation.clone();
        reserve_checkout_direct_sale(&first, &attempt, SPLIT_CHECKOUT).unwrap();
        persist_direct_sale_outcome(&first, "split-tip", "approved", None, None).unwrap();
        let view = checkout_direct_sale_projection(&restarted.conn.lock().unwrap(), SPLIT_CHECKOUT)
            .unwrap();
        assert_eq!(view["amountCents"], 400);
        assert_eq!(view["tipAllocation"], allocation);
    }

    fn checkout_sale_attempt(id: &str, status: &str, amount_cents: i64) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "deviceId": "race-attempt-device",
            "orderId": SPLIT_CHECKOUT,
            "transactionType": "sale",
            "amount": amount_cents,
            "currency": "EUR",
            "status": status,
            "receiptData": { "directSaleAdmissionVersion": 1, "checkoutRequestId": SPLIT_CHECKOUT },
            "startedAt": "2026-11-01T12:00:00Z",
        })
    }

    #[tokio::test]
    async fn a_checkout_sale_is_durable_before_the_terminal_and_never_charged_twice_across_restart()
    {
        let (_cleanup, first, restarted) =
            file_backed_outstanding_attempt_test_dbs("unrelated-order");
        let sends = std::sync::atomic::AtomicUsize::new(0);
        dispatch_after_durable_checkout_sale(
            &first,
            &checkout_sale_attempt("checkout-sale-1", "processing", 1300),
            SPLIT_CHECKOUT,
            || async {
                sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Point 6: the reservation is committed before the device I/O; no writer is held meanwhile.
                let other = restarted.conn.lock().unwrap();
                other
                    .execute_batch("BEGIN IMMEDIATE; COMMIT;")
                    .expect("another writer runs while the terminal works");
                let visible: i64 = other
                    .query_row(
                        "SELECT COUNT(*) FROM ecr_transactions WHERE id = 'checkout-sale-1' AND order_id = ?1",
                        [SPLIT_CHECKOUT],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(visible, 1, "the reservation is durable before the card is charged");
            },
        )
        .await
        .expect("the first SALE of the checkout reaches the terminal");

        // Point 1: in flight, approved and not recorded, or unknown, a second SALE of the checkout is refused before
        // the terminal, from another connection too (a restart).
        for outcome in [None, Some("approved"), Some("error")] {
            if let Some(outcome) = outcome {
                let conn = first.conn.lock().unwrap();
                conn.execute(
                    "UPDATE ecr_transactions SET status = ?1 WHERE id = 'checkout-sale-1'",
                    [outcome],
                )
                .unwrap();
            }
            let refused = dispatch_after_durable_checkout_sale(
                &restarted,
                &checkout_sale_attempt("checkout-sale-2", "processing", 1300),
                SPLIT_CHECKOUT,
                || async {
                    sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                },
            )
            .await
            .expect_err("a second SALE of the checkout never reaches the terminal");
            assert!(
                refused.contains("CHECKOUT_DIRECT_SALE_UNRESOLVED"),
                "{outcome:?}: {refused}"
            );
        }
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1);
        let conn = restarted.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM ecr_transactions WHERE order_id = ?1",
                [SPLIT_CHECKOUT],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn a_checkout_reads_back_its_approved_sale_to_record_and_its_unknown_sale_to_reconcile() {
        let (_cleanup, first, restarted) =
            file_backed_outstanding_attempt_test_dbs("unrelated-order");
        assert!(
            checkout_direct_sale_projection(&first.conn.lock().unwrap(), SPLIT_CHECKOUT)
                .unwrap()
                .is_null()
        );
        reserve_checkout_direct_sale(
            &first,
            &checkout_sale_attempt("checkout-sale-1", "processing", 1300),
            SPLIT_CHECKOUT,
        )
        .unwrap();
        persist_direct_sale_outcome(&first, "checkout-sale-1", "approved", None, None).unwrap();
        // Point 2: after a restart the approved original is read back to be recorded, never charged again.
        let approved =
            checkout_direct_sale_projection(&restarted.conn.lock().unwrap(), SPLIT_CHECKOUT)
                .unwrap();
        assert_eq!(approved["recoverable"], true, "{approved}");
        assert_eq!(approved["id"], "checkout-sale-1");
        assert_eq!(approved["amountCents"], 1300);
        assert_eq!(approved["deviceId"], "race-attempt-device");
        // Point 4: an outcome not known holds the checkout for reconciliation.
        restarted
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE ecr_transactions SET status = 'error' WHERE id = 'checkout-sale-1'",
                [],
            )
            .unwrap();
        let unknown =
            checkout_direct_sale_projection(&restarted.conn.lock().unwrap(), SPLIT_CHECKOUT)
                .unwrap();
        assert_eq!(unknown["recoverable"], false, "{unknown}");
        assert_eq!(unknown["requiresReconciliation"], true);
        assert_eq!(unknown["amountCents"], 1300);
    }

    #[tokio::test]
    async fn a_declined_checkout_sale_leaves_nothing_and_a_new_sale_may_follow() {
        let (_cleanup, first, _restarted) =
            file_backed_outstanding_attempt_test_dbs("unrelated-order");
        reserve_checkout_direct_sale(
            &first,
            &checkout_sale_attempt("checkout-declined", "processing", 1300),
            SPLIT_CHECKOUT,
        )
        .unwrap();
        persist_direct_sale_outcome(&first, "checkout-declined", "declined", None, None).unwrap();
        // Point 5: nothing to record or reconcile; the checkout is free again.
        assert!(
            checkout_direct_sale_projection(&first.conn.lock().unwrap(), SPLIT_CHECKOUT)
                .unwrap()
                .is_null()
        );
        let sends = std::sync::atomic::AtomicUsize::new(0);
        dispatch_after_durable_checkout_sale(
            &first,
            &checkout_sale_attempt("checkout-retry", "processing", 1300),
            SPLIT_CHECKOUT,
            || async {
                sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect("a declined card may be tried again");
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_checkout_whose_order_exists_or_whose_charge_is_held_takes_no_checkout_sale() {
        let (_cleanup, first, _restarted) =
            file_backed_outstanding_attempt_test_dbs("unrelated-order");
        {
            let conn = first.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, client_request_id, items, total_amount, total_amount_cents)
                 VALUES ('order-of-checkout', ?1, '[]', 26.0, 2600)",
                [SPLIT_CHECKOUT],
            )
            .unwrap();
        }
        let refused = reserve_checkout_direct_sale(
            &first,
            &checkout_sale_attempt("checkout-after-order", "processing", 1300),
            SPLIT_CHECKOUT,
        )
        .expect_err("a saved order takes its cards on the order");
        assert!(refused.contains("CHECKOUT_ORDER_EXISTS"), "{refused}");
        {
            let conn = first.conn.lock().unwrap();
            conn.execute("DELETE FROM orders WHERE id = 'order-of-checkout'", [])
                .unwrap();
            let entry = crate::unsaved_payments::UnsavedChargedPayment::for_new_order_checkout(
                SPLIT_CHECKOUT,
                &serde_json::json!({ "clientRequestId": SPLIT_CHECKOUT, "initialPayment": { "method": "card", "amount": 13.0,
                    "currency": "EUR", "transactionRef": "held-card", "terminalApproved": true } }),
                "now",
            )
            .expect("a charged first card held as not saved")
            .0;
            crate::unsaved_payments::record(&conn, &entry).unwrap();
        }
        let held = reserve_checkout_direct_sale(
            &first,
            &checkout_sale_attempt("checkout-while-held", "processing", 1300),
            SPLIT_CHECKOUT,
        )
        .expect_err("a held charge is saved again, never charged twice");
        assert!(held.contains("PAYMENT_NOT_SAVED_PENDING"), "{held}");
        assert_eq!(
            first
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM ecr_transactions WHERE order_id = ?1",
                    [SPLIT_CHECKOUT],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}

/// Support's non-secret device record. Uses the persisted protocol keys consumed
/// by the normal device owner, without constructing a transport or protocol.
pub(crate) fn support_device_record(input: &Value, id: &str) -> Result<Value, String> {
    let settings = &input["settings"];
    let kind = match input["device_kind"].as_str() {
        Some("card_terminal") => device_admission::CARD_TERMINAL,
        Some("cash_register") => device_admission::CASH_REGISTER,
        _ => return Err("POLICY_REFUSED".into()),
    };
    let protocol = match settings["protocol"].as_str() {
        Some("cap") if kind == device_admission::CASH_REGISTER => "cap_driver",
        Some("generic_fiscal") if kind == device_admission::CASH_REGISTER => "generic",
        Some("zvt") if kind == device_admission::CARD_TERMINAL => "zvt",
        Some("pax") if kind == device_admission::CARD_TERMINAL => "pax",
        Some("generic") if kind == device_admission::CARD_TERMINAL => "generic",
        _ => return Err("POLICY_REFUSED".into()),
    };
    let name = settings["name"]
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .ok_or("POLICY_REFUSED")?;
    Ok(serde_json::json!({"id":id,"name":name,"deviceType":kind,
        "protocol":protocol,"connectionType":"network",
        "connectionDetails":{"ip":input["discovered_device_ref"]["ip"],"port":settings["port"]}}))
}

/// Caller supplies a private support connection; no lifecycle/device I/O.
pub(crate) fn support_read_device(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<Value>, String> {
    // Do not collapse SQLite failure into an absent device.
    let exists = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ecr_devices WHERE id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|_| "INTERNAL_ERROR")?;
    if !exists {
        return Ok(None);
    }
    db::ecr_get_device(conn, id)
        .map(Some)
        .ok_or_else(|| "INTERNAL_ERROR".into())
}
pub(crate) fn support_save_device(
    conn: &rusqlite::Connection,
    record: &Value,
    existing: bool,
) -> Result<(), String> {
    let id = record["id"].as_str().ok_or("PAYLOAD_MISMATCH")?;
    if existing {
        let previous = support_read_device(conn, id)?.ok_or("PAYLOAD_MISMATCH")?;
        if previous["deviceType"] != record["deviceType"] {
            return Err("POLICY_REFUSED".into());
        }
        let mut record = record.clone();
        let mut details = previous["connectionDetails"].clone();
        if let (Some(current), Some(patch)) = (
            details.as_object_mut(),
            record["connectionDetails"].as_object(),
        ) {
            current.remove("host");
            current.extend(patch.clone());
        }
        record["connectionDetails"] = details;
        db::ecr_update_device(conn, id, &record)
    } else {
        db::ecr_insert_device(conn, record)
    }
}
pub(crate) fn support_remove_device(conn: &rusqlite::Connection, id: &str) -> Result<(), String> {
    if !db::ecr_delete_device(conn, id)? {
        return Err("PAYLOAD_MISMATCH".into());
    }
    Ok(())
}
