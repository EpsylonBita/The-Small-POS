//! Server-first order corrections under a confirmed support identity.
use super::{
    business, clock, confirmed, confirmed_hash, contracts::Command, critical_op, edits, guards,
    identity, input, orders, outcome, paid_cancel, snapshot, support_actor, BUSY, EFFECT,
    NOT_PROVEN,
};
use crate::{
    api::AdminFetchError, commands::orders as editor, db::DbState, manual_order_cancellation,
    money::Cents, payments, refunds, table_session_cache,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::Future,
    path::Path,
    time::{Duration, Instant},
};
use tauri::Manager;

const CAPABILITY: &str = "/api/pos/orders/edit-capabilities";
const PAYMENT_PLUGIN: &str = "APP_COMMAND_DENIED: payment_plugin";
const APPROVER: &str = "APP_COMMAND_DENIED: approver_session";
const LATE_MS: i64 = 6 * 60_000;

pub(super) fn event_id(c: &Command) -> String {
    let step = input(c);
    let hash = confirmed_hash::hash(&json!([
        "order.correct",
        step["task_id"],
        step["plan_revision"],
        step["step_index"]
    ]));
    format!(
        "{}-{}-8{}-a{}-{}",
        &hash[..8],
        &hash[8..12],
        &hash[13..16],
        &hash[17..20],
        &hash[20..32]
    )
}

trait Transport {
    fn request(
        &self,
        path: &str,
        method: &str,
        body: Option<Value>,
    ) -> impl Future<Output = Result<Value, AdminFetchError>> + Send;
}

struct NativeTransport<'a>(&'a DbState);
impl Transport for NativeTransport<'_> {
    async fn request(
        &self,
        path: &str,
        method: &str,
        body: Option<Value>,
    ) -> Result<Value, AdminFetchError> {
        crate::admin_fetch_detailed(Some(self.0), path, method, body).await
    }
}

fn read_connection(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(guards::error)?;
    conn.busy_timeout(Duration::from_millis(100))
        .map_err(guards::error)?;
    conn.execute_batch("BEGIN").map_err(guards::error)?;
    Ok(conn)
}

fn scoped(scope: &guards::Scope, row: &Value) -> bool {
    row["organization_id"] == scope.organization_id && row["branch_id"] == scope.branch_id
}

fn scope_json(scope: &guards::Scope) -> Value {
    json!({"organization_id":scope.organization_id,"branch_id":scope.branch_id,
        "terminal_id":scope.terminal_id})
}

fn cents(value: &Value) -> Option<i64> {
    value
        .as_f64()
        .filter(|n| n.is_finite())
        .map(|n| Cents::round_half_even(n).as_i64())
}

fn amount(row: &Value, minor: &str, major: &str) -> Option<i64> {
    row[minor].as_i64().or_else(|| cents(&row[major]))
}

fn uuid(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
}

fn routing(order: &Value) -> Result<(), String> {
    let metadata = order["ghost_metadata"]
        .as_str()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| order["ghost_metadata"].clone());
    if ["platform", "plugin", "order_platform", "order_plugin"]
        .iter()
        .any(|key| !orders::internal_platform(order[*key].as_str().map(str::to_owned)))
        || present(&order["external_plugin_order_id"])
        || present(&metadata["external_plugin_order_id"])
        || metadata
            .get("ecommerce")
            .is_some_and(|value| !value.is_null())
        || [
            &order["source"],
            &order["ghost_source"],
            &metadata["source"],
        ]
        .iter()
        .any(|source| {
            matches!(
                source.as_str(),
                Some("webapp-customer" | "customer-web" | "customer-mobile")
            )
        })
        || order["order_context"] == "repair_settlement"
        || order["payment_method"] == "room_charge"
        || order["folio_charged"] == true
        || order["folio_charged"] == 1
    {
        return Err(orders::LIVE_PLUGIN.into());
    }
    if ["table_id", "table_session_id", "table_number"]
        .iter()
        .any(|key| present(&order[*key]))
        || matches!(
            order["order_type"].as_str(),
            Some("dine-in" | "dine_in" | "table")
        )
        || order["has_table_service_history"] == true
    {
        return Err(APPROVER.into());
    }
    if matches!(
        order["status"].as_str(),
        Some("cancelled" | "canceled" | "refunded")
    ) || order["payment_status"] == "refunded"
    {
        return Err(orders::PAID.into());
    }
    if !matches!(
        order["status"].as_str(),
        Some(
            "pending"
                | "confirmed"
                | "preparing"
                | "ready"
                | "out_for_delivery"
                | "delivered"
                | "completed"
        )
    ) {
        return Err(NOT_PROVEN.into());
    }
    Ok(())
}

fn present(value: &Value) -> bool {
    !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty())
}

fn no_queue(conn: &Connection, order: &str, remote: &str) -> Result<(), String> {
    for (table, kind, record, payload) in [
        ("parity_sync_queue", "table_name", "record_id", "data"),
        ("sync_queue", "entity_type", "entity_id", "payload"),
    ] {
        let queued: bool = conn.query_row(&format!(
            "SELECT EXISTS(SELECT 1 FROM {table} WHERE status NOT IN ('completed','synced','applied','superseded')
            AND {kind} IN ('order','orders','order_item','order_items','payment','payments','order_payments','payment_adjustment','payment_adjustments','payment_transactions')
            AND ({record} IN (?1,?2)
              OR {record} IN (SELECT id FROM order_payments WHERE order_id IN (?1,?2))
              OR {record} IN (SELECT id FROM payment_adjustments WHERE order_id IN (?1,?2))
              OR CASE WHEN json_valid({payload}) THEN
                COALESCE(json_extract({payload},'$.order_id'),json_extract({payload},'$.orderId'),
                         json_extract({payload},'$.parentEditOrderId')) IN (?1,?2) END))"),
            params![order,remote], |row| row.get(0),
        ).map_err(guards::error)?;
        if queued {
            return Err(NOT_PROVEN.into());
        }
    }
    Ok(())
}

struct Local {
    order: orders::Order,
    base: Value,
    payments: Vec<Value>,
    adjustments: Vec<Value>,
    fingerprint: String,
}

fn local(conn: &Connection, scope: &guards::Scope, c: &Command) -> Result<Local, String> {
    if identity::local(conn)? != *scope {
        return Err(NOT_PROVEN.into());
    }
    let order = business::guarded_order(conn, scope, c)?;
    business::checkout(conn, scope)?;
    super::require_fiscal_inactive(&scope.branch_id)?;
    order.require_no_fiscal_evidence(conn, scope)?;
    edits::require_original_financial_attempt(conn, &order.id, None).map_err(|_| NOT_PROVEN)?;
    if super::money::gift_evidence(conn, scope, &order)? {
        return Err(PAYMENT_PLUGIN.into());
    }
    let remote = order
        .remote
        .as_deref()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or(NOT_PROVEN)?;
    no_queue(conn, &order.id, remote)?;
    if super::table(conn, "table_attempt_recovery_v1")? && conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM table_attempt_recovery_v1 WHERE organization_id=?1 AND branch_id=?2
         AND local_order_id IN (?3,?4) AND status NOT IN ('applied','retired','discarded'))",
        params![scope.organization_id,scope.branch_id,order.id,remote], |row| row.get::<_,bool>(0),
    ).map_err(guards::error)? {
        return Err(NOT_PROVEN.into());
    }
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id IN (?1,?2,?3)
        AND lower(COALESCE(NULLIF(transaction_type,''),'sale'))='sale')",
            params![order.id, remote, order.request],
            |row| row.get::<_, bool>(0),
        )
        .map_err(guards::error)?
    {
        return Err(PAYMENT_PLUGIN.into());
    }
    let original = edits::capture_preflight(conn, &order.id).map_err(|_| NOT_PROVEN)?;
    if original["remoteVersion"].as_i64().is_none_or(|v| v < 1) {
        return Err(NOT_PROVEN.into());
    }
    let route = business::evidence_rows(conn,
        "SELECT json_object('ghost_source',ghost_source,'ghost_metadata',ghost_metadata,
         'status',status,'payment_status',payment_status,'order_type',order_type,'order_context',order_context,
         'folio_charged',folio_charged) FROM orders WHERE id=?1", [&order.id])?;
    routing(route.first().ok_or(NOT_PROVEN)?)?;
    let payment_rows = business::evidence_rows(conn,
        "SELECT json_object('id',id,'remote',remote_payment_id,'method',method,
          'amount_cents',COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)), 'status',status,
          'currency',currency,'tip_cents',COALESCE(tip_amount_cents,CAST(ROUND(tip_amount*100) AS INTEGER),0),
          'reference',transaction_ref,'shift',staff_shift_id,'holder',staff_id,'origin',payment_origin,
          'device',terminal_device_id,'key',idempotency_key,'metadata',metadata,'created_at',created_at,
          'applied',sync_state='applied' AND sync_status='synced')
         FROM order_payments WHERE order_id=?1 ORDER BY id", [&order.id])?;
    let adjustment_rows = business::evidence_rows(conn,
        "SELECT json_object('id',id,'payment_id',payment_id,'kind',adjustment_type,
          'amount_cents',COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)),'method',refund_method,'handler',cash_handler,
          'key',idempotency_key,'shift',staff_shift_id,'actor',staff_id,'context',adjustment_context,
          'applied',sync_state='applied')
         FROM payment_adjustments WHERE order_id=?1 ORDER BY id", [&order.id])?;
    if payment_rows
        .iter()
        .any(|row| row["applied"] != 1 && !no_money(row))
        || adjustment_rows.iter().any(|row| row["applied"] != 1)
    {
        return Err(NOT_PROVEN.into());
    }
    let base = json!({"id":remote,"version":original["remoteVersion"],
        "status":original["status"],"payment_status":original["payment_status"],"order_type":original["order_type"],
        "currency":original["currency"],"total":cents(&original["total_amount"]),
        "discount":cents(&original["discount_amount"]).unwrap_or(0),
        "delivery":cents(&original["delivery_fee"]).unwrap_or(0),
        "tip":cents(&original["tip_amount"]).unwrap_or(0),"paid":original["paidCents"]});
    let payments: Vec<_> = payment_rows.iter().map(stable).collect();
    let adjustments: Vec<_> = adjustment_rows.iter().map(stable).collect();
    let fingerprint = confirmed_hash::hash(&json!([base, payments, adjustments]));
    Ok(Local {
        order,
        base,
        payments,
        adjustments,
        fingerprint,
    })
}

fn stable(row: &Value) -> Value {
    let mut row = row.clone();
    if let Some(fields) = row.as_object_mut() {
        for stamp in [
            "updated_at",
            "last_synced_at",
            "synced_at",
            "sync_state",
            "sync_status",
            "sync_retry_count",
            "sync_last_error",
            "sync_next_retry_at",
            "last_sync",
            "retry_count",
            "next_retry_at",
            "applied",
        ] {
            fields.remove(stamp);
        }
    }
    row
}

fn no_money(row: &Value) -> bool {
    matches!(row["status"].as_str(), Some("failed" | "voided"))
}

fn rows<'a>(snapshot: &'a Value, key: &str) -> Result<&'a [Value], String> {
    snapshot[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| NOT_PROVEN.into())
}

fn remote_fingerprint(snapshot: &Value) -> Result<String, String> {
    let stable_rows = |key| -> Result<Vec<Value>, String> {
        let mut entries: Vec<_> = rows(snapshot, key)?.iter().map(stable).collect();
        entries.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        Ok(entries)
    };
    Ok(confirmed_hash::hash(&json!([
        stable(&snapshot["order"]),
        stable_rows("payments")?,
        stable_rows("adjustments")?,
        snapshot["retained_paid_cents"]
    ])))
}

fn scoped_order<'a>(
    snapshot: &'a Value,
    scope: &guards::Scope,
    remote: &str,
) -> Result<&'a Value, String> {
    let order = &snapshot["order"];
    if !scoped(scope, order)
        || order["id"] != remote
        || order["version"].as_i64().is_none()
        || order["items"].as_array().is_none()
    {
        return Err(NOT_PROVEN.into());
    }
    for key in ["payments", "adjustments"] {
        let mut ids = std::collections::HashSet::new();
        if rows(snapshot, key)?.iter().any(|row| {
            !scoped(scope, row)
                || row["order_id"] != remote
                || uuid(&row["id"]).is_none_or(|id| !ids.insert(id))
        }) {
            return Err(NOT_PROVEN.into());
        }
    }
    Ok(order)
}

fn matching_ledger(
    local: &Local,
    snapshot: &Value,
    scope: &guards::Scope,
) -> Result<&'static str, String> {
    let base = &local.base;
    let order = scoped_order(snapshot, scope, base["id"].as_str().ok_or(NOT_PROVEN)?)?;
    routing(order)?;
    if [
        "fiscal_document_id",
        "fiscal_receipt_number",
        "fiscal_status",
    ]
    .iter()
    .any(|key| present(&order[*key]))
    {
        return Err(orders::FISCAL.into());
    }
    if present(&order["z_report_id"]) {
        return Err("APP_COMMAND_DENIED: z".into());
    }
    if order["version"] != base["version"]
        || order["status"] != base["status"]
        || cents(&order["total_amount"]) != base["total"].as_i64()
        || cents(&order["discount_amount"]).unwrap_or(0) != base["discount"]
        || cents(&order["delivery_fee"]).unwrap_or(0) != base["delivery"]
        || cents(&order["tip_amount"]).unwrap_or(0) != base["tip"]
        || (!base["currency"].is_null()
            && !order["currency"].is_null()
            && order["currency"] != base["currency"])
    {
        return Err(NOT_PROVEN.into());
    }
    let ps = rows(snapshot, "payments")?;
    let adjustments = rows(snapshot, "adjustments")?;
    if local.payments.len() != ps.len() || local.adjustments.len() != adjustments.len() {
        return Err(NOT_PROVEN.into());
    }
    for p in ps {
        let mut matches = local.payments.iter().filter(|row| row["remote"] == p["id"]);
        let lp = matches.next().ok_or(NOT_PROVEN)?;
        if matches.next().is_some()
            || lp["method"] != p["payment_method"]
            || lp["currency"] != p["currency"]
            || lp["status"] != p["status"]
            || lp["reference"] != p["external_transaction_id"]
            || lp["amount_cents"].as_i64() != amount(p, "amount_cents", "amount")
            || lp["tip_cents"].as_i64()
                != Some(amount(p, "tip_amount_cents", "tip_amount").unwrap_or(0))
        {
            return Err(NOT_PROVEN.into());
        }
        if !no_money(p) {
            let gross = lp["amount_cents"]
                .as_i64()
                .filter(|v| *v > 0)
                .ok_or(NOT_PROVEN)?;
            if !lp["tip_cents"]
                .as_i64()
                .is_some_and(|v| (0..=gross).contains(&v))
            {
                return Err(NOT_PROVEN.into());
            }
            if !crate::table_manual_cancellation::canonical_manual_receipt(p) {
                return Err(PAYMENT_PLUGIN.into());
            }
        }
    }
    for a in adjustments {
        let lp = local
            .payments
            .iter()
            .find(|row| row["remote"] == a["payment_id"])
            .ok_or(NOT_PROVEN)?;
        if !matches!(a["adjustment_type"].as_str(), Some("refund" | "void"))
            || !local.adjustments.iter().any(|row| {
                row["id"] == a["id"]
                    && row["payment_id"] == lp["id"]
                    && row["kind"] == a["adjustment_type"]
                    && row["method"] == a["refund_method"]
                    && row["handler"] == a["cash_handler"]
                    && row["amount_cents"]
                        .as_i64()
                        .is_some_and(|v| v > 0 && Some(v) == amount(a, "amount_cents", "amount"))
            })
        {
            return Err(NOT_PROVEN.into());
        }
    }
    let retained = snapshot["retained_paid_cents"].as_i64().ok_or(NOT_PROVEN)?;
    if base["paid"] != retained {
        return Err(NOT_PROVEN.into());
    }
    let states = [
        base["payment_status"].as_str(),
        order["payment_status"].as_str(),
    ];
    if retained == 0
        && adjustments.is_empty()
        && ps.iter().all(no_money)
        && states
            .iter()
            .all(|s| matches!(s, Some("unpaid" | "pending")))
    {
        return Ok("unpaid");
    }
    if retained > 0
        && base["total"] == retained
        && ps.iter().any(|p| p["status"] == "completed")
        && ps
            .iter()
            .filter(|p| !no_money(p))
            .all(|p| matches!(p["status"].as_str(), Some("completed" | "refunded")))
        && states
            .iter()
            .all(|s| matches!(s, Some("paid" | "completed")))
    {
        return Ok("paid");
    }
    Err(orders::PAID.into())
}

fn changed_lines(order: &Value, changes: &Value) -> Result<Vec<Value>, String> {
    let mut quantities = BTreeMap::new();
    for change in changes.as_array().ok_or(EFFECT)? {
        if quantities
            .insert(
                uuid(&change["line_ref"]).ok_or(EFFECT)?,
                change["quantity"].as_i64().ok_or(EFFECT)?,
            )
            .is_some()
        {
            return Err(EFFECT.into());
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut changed = false;
    let mut lines = Vec::new();
    for original in order["items"].as_array().ok_or(NOT_PROVEN)? {
        let id = uuid(&original["id"]).ok_or(EFFECT)?;
        if !seen.insert(id) {
            return Err(EFFECT.into());
        }
        let mut line = original.clone();
        if let Some(quantity) = quantities.remove(id) {
            changed |= line["quantity"].as_f64() != Some(quantity as f64);
            if quantity == 0 {
                continue;
            }
            line["quantity"] = json!(quantity);
        }
        if line.get("menu_item_id").is_none() {
            line["menu_item_id"] = Value::Null;
        }
        lines.push(line);
    }
    if !quantities.is_empty() || !changed || lines.is_empty() {
        return Err(EFFECT.into());
    }
    Ok(lines)
}

#[derive(Debug, PartialEq)]
struct Cashier {
    shift: String,
    staff: String,
    drawer: Option<String>,
}

fn cashier(
    conn: &Connection,
    scope: &guards::Scope,
    currency: &str,
    tender: Option<&str>,
    refund_cents: i64,
    order: &str,
) -> Result<Option<Cashier>, String> {
    let Some(tender) = tender else {
        return Ok(None);
    };
    if crate::shifts::require_operating_currency(conn, &scope.branch_id).map_err(|_| NOT_PROVEN)?
        != currency
    {
        return Err(NOT_PROVEN.into());
    }
    let (shift, staff) = editor::edit_drawer_owner(conn).map_err(|_| APPROVER)?;
    let current: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id=?1 AND staff_id=?2 AND branch_id=?3
            AND terminal_id=?4 AND status='active' AND check_out_time IS NULL
            AND role_type IN ('cashier','manager') AND currency=?5)",
            params![shift, staff, scope.branch_id, scope.terminal_id, currency],
            |row| row.get(0),
        )
        .map_err(guards::error)?;
    if !current || uuid::Uuid::parse_str(&shift).is_err() || uuid::Uuid::parse_str(&staff).is_err()
    {
        return Err(APPROVER.into());
    }
    if tender == "cash"
        && refund_cents > 0
        && refunds::courier_still_holds_order_cash(conn, order, refund_cents)
            .map_err(|_| NOT_PROVEN)?
    {
        return Err(APPROVER.into());
    }
    let drawer = if tender == "cash" {
        let drawer: String = conn
            .query_row(
                "SELECT id FROM cash_drawer_sessions WHERE staff_shift_id=?1 AND cashier_id=?2
               AND branch_id=?3 AND terminal_id=?4 AND closed_at IS NULL",
                params![shift, staff, scope.branch_id, scope.terminal_id],
                |row| row.get(0),
            )
            .map_err(|_| APPROVER)?;
        paid_cancel::require_drawer(conn, scope, &drawer, &shift, currency)
            .map_err(|_| APPROVER)?;
        Some(drawer)
    } else {
        None
    };
    Ok(Some(Cashier {
        shift,
        staff,
        drawer,
    }))
}

struct Proof {
    local: Local,
    cashier: Option<Cashier>,
    state: &'static str,
    currency: String,
    digest: String,
    effect: Value,
    body: Value,
    tender: Option<String>,
}

const QUOTE_FIELDS: &[&str] = &[
    "subtotal",
    "pricing_mode",
    "total_amount",
    "tax_amount",
    "tax_rate",
    "discount_amount",
    "discount_percentage",
    "manual_discount_mode",
    "manual_discount_value",
    "coupon_discount_amount",
    "coupon_id",
    "coupon_code",
    "delivery_fee",
    "service_fee",
    "tip_amount",
];

fn copy_fields(output: &mut Value, from: &Value, fields: &[&str]) {
    for &key in fields {
        if let Some(value) = from.get(key) {
            output[key] = value.clone();
        }
    }
}

async fn fetch_snapshot(
    transport: &impl Transport,
    remote: &str,
    event: Option<&str>,
) -> Result<Value, String> {
    let mut path = format!("{CAPABILITY}?order_id={remote}");
    if let Some(event) = event {
        path.push_str("&edit_event_id=");
        path.push_str(event);
    }
    let response = transport
        .request(&path, "GET", None)
        .await
        .map_err(|_| NOT_PROVEN)?;
    if response["success"] != true || response["data"]["settlement_version"] != 1 {
        return Err(NOT_PROVEN.into());
    }
    Ok(response["data"].clone())
}

async fn prepare(
    db: &DbState,
    scope: &guards::Scope,
    c: &Command,
    transport: &impl Transport,
    check: impl Fn() -> Result<(), String>,
) -> Result<Proof, String> {
    check()?;
    let initial = local(&read_connection(&db.db_path)?, scope, c)?;
    if initial
        .order
        .request
        .as_deref()
        .is_some_and(|id| editor::checkout_in_progress(db, id))
    {
        return Err(BUSY.into());
    }
    let remote = initial.base["id"].as_str().ok_or(NOT_PROVEN)?;
    let snapshot = fetch_snapshot(transport, remote, None).await?;
    check()?;
    let state = matching_ledger(&initial, &snapshot, scope)?;
    let args = &input(c)["args"];
    let tender = args["tender"].as_str();
    if (state == "unpaid" && tender.is_some()) || (state == "paid" && tender.is_none()) {
        return Err(if state == "unpaid" {
            EFFECT
        } else {
            orders::PAID
        }
        .into());
    }
    let event = event_id(c);
    let order = &snapshot["order"];
    let lines = changed_lines(order, &args["lines"])?;
    let mut proposal = json!({"order_id":remote,"items":lines,"order_type":order["order_type"]});
    copy_fields(
        &mut proposal,
        order,
        &[
            "delivery_fee",
            "service_fee",
            "tip_amount",
            "manual_discount_mode",
            "manual_discount_value",
            "coupon_discount_amount",
            "coupon_id",
            "coupon_code",
        ],
    );
    let remote_digest = remote_fingerprint(&snapshot)?;
    let answer = transport
        .request(CAPABILITY, "POST", Some(proposal))
        .await
        .map_err(|_| NOT_PROVEN)?;
    check()?;
    if answer["success"] != true {
        return Err(NOT_PROVEN.into());
    }
    let quoted = editor::decode_edit_capability(answer).map_err(|_| NOT_PROVEN)?;
    if remote_fingerprint(&quoted)? != remote_digest {
        return Err(NOT_PROVEN.into());
    }
    let quote = &quoted["quote"];
    let total = initial.base["total"].as_i64().ok_or(NOT_PROVEN)?;
    let next = cents(&quote["total_amount"])
        .filter(|n| *n >= 0)
        .ok_or(NOT_PROVEN)?;
    if state == "paid" && next == total {
        return Err(EFFECT.into());
    }
    let currency = order["currency"]
        .as_str()
        .or(initial.base["currency"].as_str())
        .or_else(|| {
            initial
                .payments
                .iter()
                .find(|p| p["status"] == "completed")
                .and_then(|p| p["currency"].as_str())
        })
        .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()))
        .ok_or(NOT_PROVEN)?
        .to_owned();
    if initial
        .payments
        .iter()
        .any(|p| !no_money(p) && p["currency"] != currency)
    {
        return Err(NOT_PROVEN.into());
    }
    if tender.is_some() {
        paid_cancel::require_card_mark(scope, &json!([{"tender_to":tender}]))?;
        let opening = paid_cancel::opening_scope(scope);
        let admission = transport
            .request("/api/pos/payments/manual-admission", "GET", None)
            .await
            .map_err(|_| PAYMENT_PLUGIN)?;
        check()?;
        if manual_order_cancellation::admission_from_response(&opening, &admission)
            != manual_order_cancellation::ProviderAdmission::NotConnected
        {
            return Err(PAYMENT_PLUGIN.into());
        }
    }

    let conn = read_connection(&db.db_path)?;
    let current = local(&conn, scope, c)?;
    if current.fingerprint != initial.fingerprint {
        return Err(NOT_PROVEN.into());
    }
    let policy = edits::edit_method_policy(&conn, &quoted);
    if (lines.len() as u64) > policy["maxLines"].as_u64().ok_or(NOT_PROVEN)? {
        return Err(EFFECT.into());
    }
    if let Some(method) = tender {
        if policy[method] != true {
            return Err(PAYMENT_PLUGIN.into());
        }
        // The staff guard also checks local provider evidence. A canonical
        // reconstruction may use a different origin label than the server.
        for row in &initial.payments {
            if no_money(row) {
                continue;
            }
            let metadata: Value = serde_json::from_str(row["metadata"].as_str().unwrap_or("null"))
                .map_err(|_| PAYMENT_PLUGIN)?;
            let origin = row["origin"].as_str().unwrap_or_default();
            if !manual_order_cancellation::original_is_manual_with_metadata(
                row["method"].as_str().unwrap_or_default(),
                origin,
                row["device"].as_str().unwrap_or_default(),
                row["reference"].as_str().unwrap_or_default(),
                row["metadata"].as_str(),
            ) && !(origin == "sync_reconstructed"
                && !present(&row["device"])
                && crate::table_manual_cancellation::canonical_manual_receipt(
                    &json!({"payment_method":row["method"],"metadata":metadata,
                        "external_transaction_id":row["reference"]}),
                ))
            {
                return Err(PAYMENT_PLUGIN.into());
            }
            if payments::payment_is_placeholder(&conn, row["id"].as_str().ok_or(NOT_PROVEN)?)
                .map_err(|_| NOT_PROVEN)?
            {
                return Err(orders::PAID.into());
            }
        }
    }
    let cashier = cashier(
        &conn,
        scope,
        &currency,
        tender,
        total - next,
        &initial.order.id,
    )?;
    let mut body = json!({"id":remote,"status":order["status"],"expected_version":order["version"],
        "client_event_id":event,"items":lines,"order_type":order["order_type"],
        "notes":order["notes"],"special_instructions":order["special_instructions"]});
    copy_fields(&mut body, quote, QUOTE_FIELDS);
    let mut legs = Vec::new();
    let mut writes = vec![json!({"table":"orders","count":1})];
    if let (Some(tender), Some(cashier)) = (tender, cashier.as_ref()) {
        let reason = c.payload["reason"].as_str().ok_or(EFFECT)?.trim();
        let mut settlement = json!({"version":1,"kind":"pos_edit_settlement","client_event_id":event,
            "original_total_cents":total,"original_paid_cents":total,"next_total_cents":next,
            "currency":currency,"payments":[],"refunds":[]});
        if next > total {
            settlement["action"] = json!("collect");
            settlement["payments"] = json!([{
                "payment_id":uuid::Uuid::new_v4(),"idempotency_key":format!("edit:{event}:payment:0"),
                "amount_cents":next-total,"payment_method":tender,"currency":currency,
                "metadata":{"payment_origin":"manual","staff_shift_id":cashier.shift,"staff_id":cashier.staff,
                    "actor_staff_id":null,"collected_by":"cashier_drawer","reason":reason}
            }]);
            legs.push(json!({"leg_id":format!("collect:{}",args["order_id"].as_str().ok_or(EFFECT)?),
                "direction":"collect","amount_minor":next-total,"currency":currency,"tender_to":tender}));
            writes.push(json!({"table":"order_payments","count":1}));
        } else {
            settlement["action"] = json!("refund");
            let mut completed = editor::list_completed_payments_for_edit(&conn, &initial.order.id)
                .map_err(|_| NOT_PROVEN)?;
            // Keep the owner's tender preference and creation order, with a
            // stable tie break when a sync stamp changes among split payments.
            completed.sort_by(|a, b| {
                (a["createdAt"].as_str(), a["id"].as_str())
                    .cmp(&(b["createdAt"].as_str(), b["id"].as_str()))
            });
            for payment in &mut completed {
                let voided: i64 = initial
                    .adjustments
                    .iter()
                    .filter(|row| row["payment_id"] == payment["id"] && row["kind"] == "void")
                    .filter_map(|row| row["amount_cents"].as_i64())
                    .sum();
                if voided > 0 {
                    let available = cents(&payment["remainingRefundable"]).ok_or(NOT_PROVEN)?;
                    payment["remainingRefundable"] =
                        json!(Cents::new((available - voided).max(0)).to_f64_dp2());
                }
            }
            let portions = editor::edit_refund_portions(&completed, tender, total - next)
                .map_err(|_| NOT_PROVEN)?;
            if portions.len() > 20 {
                return Err(EFFECT.into());
            }
            let mut returns = Vec::new();
            for (index, (payment, amount)) in portions.into_iter().enumerate() {
                let id = payment["id"].as_str().ok_or(NOT_PROVEN)?;
                let original = initial
                    .payments
                    .iter()
                    .find(|p| p["id"] == id)
                    .ok_or(NOT_PROVEN)?;
                returns.push(json!({"adjustment_id":uuid::Uuid::new_v4(),"idempotency_key":format!("edit:{event}:refund:{index}"),
                    "payment_id":original["remote"],"amount_cents":amount,"currency":currency,
                    "reason":reason,"refund_method":tender,"cash_handler":(tender=="cash").then_some("cashier_drawer"),
                    "staff_id":null,"actor_staff_id":null,"staff_shift_id":cashier.shift}));
                legs.push(
                    json!({"leg_id":format!("refund:{id}"),"direction":"refund","payment_ref":id,
                    "amount_minor":amount,"currency":currency,"tender_from":tender}),
                );
            }
            settlement["refunds"] = json!(returns);
            writes.push(json!({"table":"payment_adjustments","count":legs.len()}));
        }
        body["settlement_context"] = settlement;
    }
    paid_cancel::require_card_mark(scope, &json!(legs))?;
    let effect = json!({"money_legs":legs,"writes":writes});
    if super::expected_writes(&effect)?.1 > super::rows_cap(c) {
        return Err(EFFECT.into());
    }
    let mut exact_edit = body.clone();
    exact_edit
        .as_object_mut()
        .ok_or(EFFECT)?
        .remove("settlement_context");
    let cashier_evidence = cashier
        .as_ref()
        .map(|c| json!([c.shift, c.staff, c.drawer]));
    let digest = confirmed_hash::hash(&json!([
        scope_json(scope),
        initial.order.id,
        initial.fingerprint,
        remote_digest,
        exact_edit,
        stable(quote),
        currency,
        cashier_evidence,
        tender,
        effect
    ]));
    Ok(Proof {
        local: initial,
        cashier,
        state,
        currency,
        digest,
        effect,
        body,
        tender: tender.map(str::to_owned),
    })
}

#[derive(Clone)]
struct Journal {
    scope: guards::Scope,
    order: String,
    event: String,
    request: Value,
    state: String,
    receipt: Value,
}

fn journal(
    conn: &Connection,
    scope: &guards::Scope,
    order: &str,
    event: &str,
) -> Result<Option<Journal>, String> {
    let current = table_session_cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    if (
        current.organization.as_str(),
        current.branch.as_str(),
        current.terminal.as_str(),
    ) != (
        &scope.organization_id[..],
        &scope.branch_id[..],
        &scope.terminal_id[..],
    ) {
        return Err(NOT_PROVEN.into());
    }
    let Some(saved) =
        edits::inspect_existing(conn, &current, event, order).map_err(|_| NOT_PROVEN)?
    else {
        return Ok(None);
    };
    if saved["request"]["support"]["scope"] != scope_json(scope)
        || saved["request"]["client_event_id"] != event
    {
        return Ok(None);
    }
    Ok(Some(Journal {
        scope: scope.clone(),
        order: order.to_owned(),
        event: event.to_owned(),
        request: saved["request"].clone(),
        state: saved["state"].as_str().ok_or(NOT_PROVEN)?.to_owned(),
        receipt: saved["response"].clone(),
    }))
}

fn begin(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
    proof: &Proof,
) -> Result<(), String> {
    let current = local(conn, scope, c)?;
    if current.fingerprint != proof.local.fingerprint
        || current.order.id != proof.local.order.id
        || cashier(
            conn,
            scope,
            &proof.currency,
            proof.tender.as_deref(),
            proof.body["settlement_context"]["original_total_cents"]
                .as_i64()
                .unwrap_or_default()
                - proof.body["settlement_context"]["next_total_cents"]
                    .as_i64()
                    .unwrap_or_default(),
            &current.order.id,
        )? != proof.cashier
    {
        return Err(EFFECT.into());
    }
    paid_cancel::require_card_mark(scope, &proof.effect["money_legs"])?;
    if input(c)["mode"] != "run" || c.approval.is_some() || c.payload["founder_confirmed"] != true {
        return Err(super::NOT_APPROVED.into());
    }
    if !super::table(conn, "edit_settlement_attempts_v1")? {
        edits::schema(conn)?;
    }
    let native_scope = table_session_cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    if native_scope.organization != scope.organization_id
        || native_scope.branch != scope.branch_id
        || native_scope.terminal != scope.terminal_id
    {
        return Err(NOT_PROVEN.into());
    }
    let event = event_id(c);
    let request = json!({"client_event_id":event,"expected_version":proof.body["expected_version"],
        "action":{"type":proof.body["settlement_context"]["action"].as_str().unwrap_or("none")},
        "body":proof.body,
        "support":{"scope":scope_json(scope),"actor":support_actor(c),"command_id":c.command_id,
            "digest":proof.digest,"payment_state":proof.state,"reason":c.payload["reason"],
            "drawer":proof.cashier.as_ref().and_then(|c| c.drawer.as_deref())}});
    if edits::journal_prepared(
        conn,
        &native_scope,
        &event,
        &current.order.id,
        &request,
        &chrono::Utc::now().to_rfc3339(),
    )
    .map_err(|_| NOT_PROVEN)?
        != 1
    {
        return Err(EFFECT.into());
    }
    Ok(())
}

fn update_receipt(
    conn: &Connection,
    entry: &Journal,
    state: &str,
    response: &Value,
) -> Result<(), String> {
    let current = journal(conn, &entry.scope, &entry.order, &entry.event)?.ok_or(NOT_PROVEN)?;
    if current.state != "prepared"
        || current.request != entry.request
        || current.receipt != entry.receipt
    {
        return Err(NOT_PROVEN.into());
    }
    let scope = table_session_cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    edits::finish(conn, &scope, &entry.event, state, response).map_err(|_| NOT_PROVEN.into())
}

fn intended_receipts<'a>(entry: &'a Journal, name: &str) -> &'a [Value] {
    entry.request["body"]["settlement_context"][name]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn close_unapplied(conn: &Connection, entry: &Journal) -> Result<(), String> {
    for expected in intended_receipts(entry, "payments") {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM order_payments WHERE id=?1 OR remote_payment_id=?1)",
                [uuid(&expected["payment_id"]).ok_or(NOT_PROVEN)?],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        if exists {
            return Err(NOT_PROVEN.into());
        }
    }
    for expected in intended_receipts(entry, "refunds") {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM payment_adjustments WHERE id=?1)",
                [uuid(&expected["adjustment_id"]).ok_or(NOT_PROVEN)?],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        if exists {
            return Err(NOT_PROVEN.into());
        }
    }
    if !edits::has_no_application_records(conn, &entry.event).map_err(|_| NOT_PROVEN)? {
        return Err(NOT_PROVEN.into());
    }
    update_receipt(
        conn,
        entry,
        "reconciled",
        &json!({"success":false,
        "resolution":"support_not_applied","sent_at":entry.receipt["sent_at"],
        "resolved_at":chrono::Utc::now().to_rfc3339()}),
    )
}

fn carries_event(value: &Value, event: &str) -> bool {
    match value {
        Value::Object(fields) => fields.values().any(|value| carries_event(value, event)),
        Value::Array(rows) => rows.iter().any(|row| carries_event(row, event)),
        Value::String(s) => {
            s == event
                || s.strip_prefix("edit:")
                    .and_then(|key| key.split_once(':'))
                    .is_some_and(|(id, _)| id == event)
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolution {
    Applied,
    Refused,
    Unknown,
}

fn server_resolution(entry: &Journal, data: &Value, now: i64) -> Resolution {
    if data
        .pointer("/edit_event/client_event_id")
        .and_then(Value::as_str)
        == Some(entry.event.as_str())
    {
        return Resolution::Applied;
    }
    let has_intended_receipt = [
        ("payments", "payments", "payment_id"),
        ("refunds", "adjustments", "adjustment_id"),
    ]
    .iter()
    .any(|&(name, key, id)| {
        data[key].as_array().is_some_and(|remote| {
            intended_receipts(entry, name)
                .iter()
                .any(|expected| remote.iter().any(|row| row["id"] == expected[id]))
        })
    });
    if data.get("edit_event").is_some_and(Value::is_null)
        && !has_intended_receipt
        && (entry.receipt["definitive_refusal"] == true
            || entry.receipt["sent_at"]
                .as_i64()
                .is_some_and(|sent| now.saturating_sub(sent) >= LATE_MS))
        && !carries_event(&data["payments"], &entry.event)
        && !carries_event(&data["adjustments"], &entry.event)
    {
        return Resolution::Refused;
    }
    Resolution::Unknown
}

fn mirror_collection(
    conn: &Connection,
    entry: &Journal,
    expected: &Value,
    receipt: &Value,
    at: &str,
) -> Result<(), String> {
    let id = uuid(&expected["payment_id"]).ok_or(NOT_PROVEN)?;
    let method = expected["payment_method"].as_str().ok_or(NOT_PROVEN)?;
    let cents = expected["amount_cents"].as_i64().ok_or(NOT_PROVEN)?;
    let major = Cents::new(cents).to_f64_dp2();
    let key = expected["idempotency_key"].as_str().ok_or(NOT_PROVEN)?;
    let shift = expected["metadata"]["staff_shift_id"]
        .as_str()
        .ok_or(NOT_PROVEN)?;
    let holder = expected["metadata"]["staff_id"]
        .as_str()
        .ok_or(NOT_PROVEN)?;
    let drawer = entry.request["support"]["drawer"].as_str();
    if receipt["id"] != id
        || receipt["idempotency_key"] != key
        || receipt["payment_method"] != method
        || !matches!(receipt["status"].as_str(), Some("completed" | "refunded"))
        || amount(receipt, "amount_cents", "amount") != Some(cents)
        || receipt["currency"] != expected["currency"]
        || receipt["metadata"]["staff_shift_id"] != shift
        || receipt["metadata"]["staff_id"] != holder
        || receipt["metadata"]["collected_by"] != "cashier_drawer"
        || !receipt["metadata"]["actor_staff_id"].is_null()
    {
        return Err(NOT_PROVEN.into());
    }
    let existing: Option<(String, bool)> = conn
        .query_row(
            "SELECT id,order_id=?2 AND remote_payment_id=?1 AND method=?3
          AND amount_cents=?4 AND currency=?5 AND sync_state='applied'
         FROM order_payments WHERE id=?1 OR remote_payment_id=?1 OR idempotency_key=?6",
            params![
                id,
                entry.order,
                method,
                cents,
                receipt["currency"].as_str(),
                key
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(guards::error)?;
    let mut metadata = expected["metadata"].clone();
    metadata["local_payment_id"] = json!(id);
    metadata["support_actor"] = entry.request["support"]["actor"].clone();
    if let Some((local_id, matched)) = existing {
        if !matched {
            return Err(NOT_PROVEN.into());
        }
        if conn
            .execute(
                "UPDATE order_payments SET staff_id=?1,staff_shift_id=?2,metadata=?3
            WHERE id=?4 AND order_id=?5 AND remote_payment_id=?6",
                params![
                    holder,
                    shift,
                    metadata.to_string(),
                    local_id,
                    entry.order,
                    id
                ],
            )
            .map_err(guards::error)?
            != 1
        {
            return Err(NOT_PROVEN.into());
        }
    } else {
        let input = payments::build_applied_canonical_payment_record_input(&json!({
            "orderId":entry.order,"method":method,"amount":major,"currency":expected["currency"],
            "paymentOrigin":"manual","idempotencyKey":key,"collectedBy":"cashier_drawer"}))?;
        let mut options = payments::PaymentInsertOptions::applied_canonical(
            id.to_owned(),
            payments::AppliedCanonicalPaymentProvenance {
                staff_id: Some(holder.into()),
                staff_shift_id: Some(shift.into()),
                metadata: Some(metadata),
            },
        );
        options.payment_id = Some(id.into());
        options.created_at = Some(receipt["created_at"].as_str().ok_or(NOT_PROVEN)?.into());
        options.updated_at = Some(at.into());
        payments::insert_applied_receipt_row(conn, &input, &options)?;
    }
    payments::record_drawer_collection(conn, shift, drawer, method, major, cents, at)
}

fn mirror_refund(
    conn: &Connection,
    entry: &Journal,
    expected: &Value,
    receipt: &Value,
    at: &str,
) -> Result<(), String> {
    let id = uuid(&expected["adjustment_id"]).ok_or(NOT_PROVEN)?;
    let cents = expected["amount_cents"].as_i64().ok_or(NOT_PROVEN)?;
    let major = Cents::new(cents).to_f64_dp2();
    let shift = expected["staff_shift_id"].as_str().ok_or(NOT_PROVEN)?;
    let key = expected["idempotency_key"].as_str().ok_or(NOT_PROVEN)?;
    let drawer = entry.request["support"]["drawer"].as_str();
    if receipt["id"] != id
        || receipt["idempotency_key"] != key
        || receipt["adjustment_type"] != "refund"
        || receipt["payment_id"] != expected["payment_id"]
        || receipt["refund_method"] != expected["refund_method"]
        || receipt["cash_handler"] != expected["cash_handler"]
        || receipt["staff_shift_id"] != shift
        || !receipt["staff_id"].is_null()
        || !receipt["actor_staff_id"].is_null()
        || amount(receipt, "amount_cents", "amount") != Some(cents)
        || receipt["reason"] != expected["reason"]
    {
        return Err(NOT_PROVEN.into());
    }
    let local: String = conn
        .query_row(
            "SELECT id FROM order_payments WHERE order_id=?1 AND remote_payment_id=?2",
            params![
                entry.order,
                uuid(&expected["payment_id"]).ok_or(NOT_PROVEN)?
            ],
            |row| row.get(0),
        )
        .map_err(guards::error)?;
    let imported: Option<bool> = conn.query_row(
        "SELECT imported_remote=1 AND payment_id=?2 AND order_id=?3 AND adjustment_type='refund'
            AND amount_cents=?4 AND (idempotency_key IS NULL OR idempotency_key=?5)
         FROM payment_adjustments WHERE id=?1",
        params![id,local,entry.order,cents,key],|row| row.get(0)).optional().map_err(guards::error)?;
    if let Some(imported) = imported {
        if !imported {
            return Err(NOT_PROVEN.into());
        }
        conn.execute("UPDATE payment_adjustments SET reason=?1,staff_id=NULL,staff_shift_id=?2,
            refund_method=?3,cash_handler=?4,idempotency_key=?5,imported_remote=0,adjustment_context='edit_settlement'
            WHERE id=?6 AND order_id=?7",
            params![receipt["reason"].as_str(),shift,receipt["refund_method"].as_str(),
                receipt["cash_handler"].as_str(),key,id,entry.order]).map_err(guards::error)?;
        if receipt["refund_method"] == "cash" {
            refunds::record_drawer_refund(conn, shift, drawer, major, cents, at)?;
        }
    } else {
        let applied = refunds::mirror_support_edit_refund(
            conn,
            &json!({"paymentId":local,"amount":major,
            "reason":expected["reason"],"refundMethod":expected["refund_method"],"cashHandler":expected["cash_handler"],
            "staffShiftId":shift,"idempotencyKey":key,"adjustmentContext":"edit_settlement"}),
            id,
            receipt["created_at"].as_str().ok_or(NOT_PROVEN)?,
            drawer,
        )?;
        if applied["adjustmentId"] != id || applied["duplicate"] == true {
            return Err(NOT_PROVEN.into());
        }
    }
    Ok(())
}

fn line_quantities(rows: &Value) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for line in rows
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or(NOT_PROVEN)?
    {
        let id = uuid(&line["id"]).ok_or(NOT_PROVEN)?;
        let quantity = line["quantity"]
            .as_f64()
            .filter(|n| *n > 0.0)
            .ok_or(NOT_PROVEN)?;
        if map.insert(id.to_owned(), quantity.to_string()).is_some() {
            return Err(NOT_PROVEN.into());
        }
    }
    Ok(map)
}

fn mirror(conn: &Connection, entry: &Journal, snapshot: &Value) -> Result<(), String> {
    let body = &entry.request["body"];
    let remote = uuid(&body["id"]).ok_or(NOT_PROVEN)?;
    let order = scoped_order(snapshot, &entry.scope, remote)?;
    let expected_version = body["expected_version"].as_i64().ok_or(NOT_PROVEN)?;
    let version = order["version"]
        .as_i64()
        .filter(|v| *v > expected_version)
        .ok_or(NOT_PROVEN)?;
    let signatures = line_quantities(&order["items"])?;
    let canonical_items = edits::items(&order["items"]).map_err(|_| NOT_PROVEN)?;
    if version == expected_version.saturating_add(1)
        && (signatures != line_quantities(&body["items"])?
            || cents(&order["total_amount"]) != cents(&body["total_amount"]))
    {
        return Err(NOT_PROVEN.into());
    }
    no_queue(conn, &entry.order, remote)?;
    let local_order = orders::Order::resolve(conn, &entry.scope, &entry.order)?;
    if local_order.remote.as_deref() != Some(remote) {
        return Err(NOT_PROVEN.into());
    }
    let at = chrono::Utc::now().to_rfc3339();
    let settlement = &body["settlement_context"];
    let mut affected = std::collections::BTreeSet::new();
    for (name, id_field) in [("payments", "payment_id"), ("refunds", "adjustment_id")] {
        if let Some(entries) = settlement[name].as_array() {
            let server = rows(
                snapshot,
                if name == "payments" {
                    "payments"
                } else {
                    "adjustments"
                },
            )?;
            for expected in entries {
                let received = server
                    .iter()
                    .find(|r| r["id"] == expected[id_field])
                    .ok_or(NOT_PROVEN)?;
                if name == "payments" {
                    mirror_collection(conn, entry, expected, received, &at)?;
                    affected.insert(
                        expected["metadata"]["staff_shift_id"]
                            .as_str()
                            .ok_or(NOT_PROVEN)?,
                    );
                } else {
                    mirror_refund(conn, entry, expected, received, &at)?;
                    affected.insert(expected["staff_shift_id"].as_str().ok_or(NOT_PROVEN)?);
                }
            }
        }
    }
    let captured = crate::terminal_helpers::TerminalScopeSnapshot::from_mirrors(conn);
    edits::adopt_canonical_order_scoped(
        conn,
        &entry.order,
        order,
        edits::AdoptMode::Full,
        Some(&captured),
    )?;
    for shift in affected {
        crate::shifts::refresh_drawer_after_receipt(conn, shift, &at)?;
    }
    let retained = cents(&json!(payments::load_principal_paid_for_order(
        conn,
        &entry.order
    )?))
    .ok_or(NOT_PROVEN)?;
    let local_state: String = conn
        .query_row(
            "SELECT payment_status FROM orders WHERE id=?1",
            [&entry.order],
            |row| row.get(0),
        )
        .map_err(guards::error)?;
    let remote_state = order["payment_status"].as_str().ok_or(NOT_PROVEN)?;
    if snapshot["retained_paid_cents"].as_i64() != Some(retained)
        || (remote_state != local_state
            && !(matches!(remote_state, "pending" | "unpaid")
                && matches!(local_state.as_str(), "pending" | "unpaid"))
            && !(matches!(remote_state, "paid" | "completed")
                && matches!(local_state.as_str(), "paid" | "completed")))
    {
        return Err(NOT_PROVEN.into());
    }
    let updated = conn
        .execute(
            "UPDATE orders SET version=MAX(COALESCE(version,1),?5),sync_status='synced',last_synced_at=?1
        WHERE id=?2 AND organization_id=?3 AND branch_id=?4 AND remote_version=?5",
            params![at, entry.order, entry.scope.organization_id, entry.scope.branch_id, version],
        )
        .map_err(guards::error)?;
    if updated != 1 {
        return Err(NOT_PROVEN.into());
    }
    let (items,total): (String,f64) = conn.query_row(
        "SELECT items,total_amount FROM orders WHERE id=?1 AND organization_id=?2 AND branch_id=?3",
        params![entry.order,entry.scope.organization_id,entry.scope.branch_id],
        |row| Ok((row.get(0)?,row.get(1)?)),
    ).map_err(guards::error)?;
    let items: Value = serde_json::from_str(&items).map_err(|_| NOT_PROVEN)?;
    if edits::items(&items).map_err(|_| NOT_PROVEN)? != canonical_items
        || cents(&json!(total)) != cents(&order["total_amount"])
    {
        return Err(NOT_PROVEN.into());
    }
    let support = &entry.request["support"];
    let audit = json!({"actor":"support","approval_id":support["actor"],"scope":support["scope"],
        "event_id":entry.event,"proof_sha256":support["digest"],"payment_state":support["payment_state"]});
    conn.execute("INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,
        success,payload_json,created_at) VALUES(?1,'support.order.correct','support.order.correct','orders',?2,?2,1,?3,?4)",
        params![support["command_id"].as_str().ok_or(NOT_PROVEN)?,entry.order,audit.to_string(),at]).map_err(guards::error)?;
    update_receipt(
        conn,
        entry,
        "applied",
        &json!({"success":true,"resolution":"support_applied",
        "client_event_id":entry.event,"remote_version":version,"resolved_at":at}),
    )
}

fn durable(
    db: &DbState,
    deadline: Instant,
    work: impl FnOnce(&Connection) -> Result<(), String>,
) -> Result<(), String> {
    let _binding = crate::repairs::acquire_terminal_binding_lease().map_err(|_| BUSY)?;
    let writer = critical_op::global()
        .try_begin_support(true, None)
        .map_err(|_| BUSY)?;
    let conn = db.conn.try_lock().map_err(|_| BUSY)?;
    crate::db::with_full_sync(&conn, |conn| {
        let tx = writer.begin_owner_write(conn, deadline)?;
        work(&tx)?;
        if writer.is_cancelled() {
            return Err(BUSY.into());
        }
        tx.commit().map_err(guards::error)
    })
}

// Only journal bookkeeping runs here. A preempting checkout never waits
// for a support writer to release the business reservation.
fn file_never_sent(
    db: &DbState,
    scope: &guards::Scope,
    order: &str,
    event: &str,
) -> Result<(), String> {
    let conn = Connection::open_with_flags(&db.db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(guards::error)?;
    conn.busy_timeout(Duration::ZERO).map_err(guards::error)?;
    crate::db::with_full_sync(&conn, |conn| {
        let tx = crate::db::immediate_transaction(conn).map_err(guards::error)?;
        let entry = journal(&tx, scope, order, event)?.ok_or(NOT_PROVEN)?;
        close_unapplied(&tx, &entry)?;
        tx.commit().map_err(guards::error)
    })
}

fn observe(
    db: &DbState,
    scope: &guards::Scope,
    order: &str,
    event: &str,
) -> Result<Option<Journal>, String> {
    journal(&read_connection(&db.db_path)?, scope, order, event)
}

/// Only one path can dispatch or settle a given event in this process.
/// SQLite remains the durable fence across process lifetimes.
struct Active(String);

fn active_events() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static EVENTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    EVENTS.get_or_init(Default::default)
}

impl Active {
    fn acquire(db: &DbState, event: &str) -> Option<Self> {
        let key = format!("{}|{event}", db.db_path.display());
        active_events()
            .lock()
            .ok()?
            .insert(key.clone())
            .then(|| Self(key))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut events) = active_events().lock() {
            events.remove(&self.0);
        }
    }
}

async fn settle(
    db: &DbState,
    scope: &guards::Scope,
    order: &str,
    event: &str,
    transport: &impl Transport,
    now: i64,
) -> Result<Resolution, String> {
    let Some(entry) = observe(db, scope, order, event)? else {
        return Ok(Resolution::Unknown);
    };
    match entry.state.as_str() {
        "applied" if entry.receipt["resolution"] == "support_applied" => {
            return Ok(Resolution::Applied)
        }
        "reconciled" if entry.receipt["resolution"] == "support_not_applied" => {
            return Ok(Resolution::Refused)
        }
        "prepared" => {}
        _ => return Ok(Resolution::Unknown),
    }
    let deadline = || Instant::now() + Duration::from_secs(2);
    if entry.receipt["sent_at"].is_null() || entry.receipt["never_sent"] == true {
        durable(db, deadline(), |conn| close_unapplied(conn, &entry))?;
        return Ok(Resolution::Refused);
    }
    let remote = uuid(&entry.request["body"]["id"]).ok_or(NOT_PROVEN)?;
    let snapshot = fetch_snapshot(transport, remote, Some(event)).await?;
    scoped_order(&snapshot, scope, remote)?;
    let answer = server_resolution(&entry, &snapshot, now);
    match answer {
        Resolution::Applied => durable(db, deadline(), |conn| mirror(conn, &entry, &snapshot))?,
        Resolution::Refused => durable(db, deadline(), |conn| close_unapplied(conn, &entry))?,
        Resolution::Unknown => {}
    }
    Ok(answer)
}

async fn submit(
    db: &DbState,
    scope: &guards::Scope,
    c: &Command,
    proof: &Proof,
    deadline: Instant,
    check: impl Fn() -> Result<(), String>,
    transport: &impl Transport,
) -> Result<Resolution, String> {
    let event = event_id(c);
    let order = &proof.local.order.id;
    let _active = Active::acquire(db, &event).ok_or(BUSY)?;
    check()?;
    durable(db, deadline, |conn| {
        check()?;
        if proof
            .local
            .order
            .request
            .as_deref()
            .is_some_and(|request| editor::checkout_in_progress(db, request))
        {
            return Err(BUSY.into());
        }
        begin(conn, scope, c, proof)?;
        check()
    })?;
    let entry = observe(db, scope, order, &event)?.ok_or(NOT_PROVEN)?;
    if let Err(code) = check() {
        let _ = file_never_sent(db, scope, order, &event);
        return Err(code);
    }
    let sent_at = chrono::Utc::now().timestamp_millis();
    if let Err(code) = durable(db, deadline, |conn| {
        check()?;
        update_receipt(conn, &entry, "prepared", &json!({"sent_at":sent_at}))?;
        check()
    }) {
        let _ = file_never_sent(db, scope, order, &event);
        return Err(code);
    }
    if let Err(code) = check() {
        let _ = file_never_sent(db, scope, order, &event);
        return Err(code);
    }
    // No command authority check can cancel the original after dispatch.
    // Only the canonical event read can close it, including after restart.
    let response = transport
        .request("/api/pos/orders", "PATCH", Some(proof.body.clone()))
        .await;
    if response
        .as_ref()
        .err()
        .and_then(AdminFetchError::status)
        .is_some_and(|status| matches!(status, 400 | 401 | 403 | 404 | 409 | 422))
    {
        let _ = durable(db, Instant::now() + Duration::from_secs(2), |conn| {
            let entry = journal(conn, scope, order, &event)?.ok_or(NOT_PROVEN)?;
            update_receipt(
                conn,
                &entry,
                "prepared",
                &json!({"sent_at":sent_at,"definitive_refusal":true}),
            )
        });
    }
    Ok(settle(
        db,
        scope,
        order,
        &event,
        transport,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap_or(Resolution::Unknown))
}

fn notify(db: &DbState, order: &str, resolution: Resolution) {
    if resolution == Resolution::Applied {
        if let Ok(order) = crate::sync::get_order_by_id(db, order) {
            let _ = crate::main_thread::emit("order_realtime_update", order);
        }
    }
    let _ = crate::main_thread::emit(
        "table_attempt_recovery",
        json!({"kind":"support_order_correction","orderId":order}),
    );
}

fn result(c: &Command, intent: &Value, resolution: Resolution, at: i64) -> Value {
    let mut result = match resolution {
        Resolution::Applied => {
            let mut result = outcome(c, "done", intent["effect"].clone(), at);
            result["verification"] = json!({"application":"applied","payment_state":intent["payment_state"],
                "audit_ref":c.command_id,"sync":"acknowledged"});
            result
        }
        Resolution::Refused => {
            let mut result = outcome(c, "refused", super::empty_effect(), at);
            result["refusal_code"] = json!(EFFECT);
            result["verification"] =
                json!({"application":"not_applied","payment_state":intent["payment_state"]});
            result
        }
        Resolution::Unknown => outcome(c, "unknown", intent["effect"].clone(), at),
    };
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    result
}

pub(super) fn recover(live: &Path, c: &Command, intent: &Value, at: i64) -> Option<Value> {
    let scope: guards::Scope = serde_json::from_value(intent["scope"].clone()).ok()?;
    let event = event_id(c);
    if intent["event_id"] != event
        || !matches!(intent["payment_state"].as_str(), Some("paid" | "unpaid"))
    {
        return None;
    }
    let order = intent["order_id"].as_str()?;
    let conn = read_connection(live).ok()?;
    if identity::local(&conn).ok()? != scope {
        return None;
    }
    let resolution = if let Some(entry) = journal(&conn, &scope, order, &event).ok()? {
        let support = &entry.request["support"];
        if support["actor"] != support_actor(c)
            || support["command_id"] != c.command_id
            || support["digest"] != intent["proof_sha256"]
            || support["payment_state"] != intent["payment_state"]
        {
            return None;
        }
        match (entry.state.as_str(),entry.receipt["resolution"].as_str()) {
            ("applied",Some("support_applied")) if entry.receipt["client_event_id"] == event
                && conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_action_log a
                    JOIN orders o ON o.id=a.order_id WHERE a.id=?1 AND a.action_id='support.order.correct'
                     AND a.actor_staff_id IS NULL AND a.success=1 AND o.id=?2
                     AND o.organization_id=?3 AND o.branch_id=?4 AND o.remote_version>=?5
                     AND json_extract(a.payload_json,'$.event_id')=?6)",
                     params![c.command_id,order,scope.organization_id,scope.branch_id,
                         entry.receipt["remote_version"].as_i64()?,event],
                     |row| row.get::<_,bool>(0)).ok()? => Resolution::Applied,
            ("reconciled",Some("support_not_applied")) => Resolution::Refused,
            _ => Resolution::Unknown,
        }
    } else {
        Resolution::Unknown
    };
    Some(result(c, intent, resolution, at))
}

fn require_approved(proof: &Proof, intent: &Value) -> Result<(), String> {
    if proof.local.order.id != intent["order_id"]
        || proof.digest != intent["proof_sha256"]
        || proof.state != intent["payment_state"]
        || super::effect_hash(&proof.effect)? != super::effect_hash(&intent["effect"])?
    {
        return Err(EFFECT.into());
    }
    Ok(())
}

pub(in crate::support) async fn run(
    app: &tauri::AppHandle,
    rt: &super::super::session::Runtime,
    store_path: &Path,
    c: &Command,
    fiscal: Option<super::Preflight>,
) -> Result<Value, String> {
    let (scope, handoff, _) = fiscal.ok_or(orders::FISCAL)?;
    if !super::scope_fits(&scope) {
        return Err(EFFECT.into());
    }
    confirmed::current(app, rt, c)?;
    let (now, expires) = {
        let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
        let session = core.session.as_ref().ok_or("SESSION_ENDED")?;
        let now = core.now();
        super::validate(c, Some(now))?;
        (
            now,
            clock::parse(&c.expires_at)?.min(clock::parse(&session.admission.max_expires_at)?),
        )
    };
    let deadline =
        Instant::now() + Duration::from_millis(expires.saturating_sub(now).max(0) as u64);
    let gate = critical_op::global();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _watch = confirmed::watch_authority(app, c, cancel.clone())?;
    let check = || {
        if handoff.is_cancelled()
            || gate.active()
            || cancel.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(BUSY.into());
        }
        if Instant::now() >= deadline {
            return Err("COMMAND_EXPIRED".into());
        }
        Ok(())
    };
    check()?;
    let db = app.state::<DbState>();
    let transport = NativeTransport(&db);
    if input(c)["mode"] == "preview" {
        let proof = prepare(&db, &scope, c, &transport, check).await?;
        let mut preview = outcome(c, "previewed", proof.effect, now);
        preview["verification"] = json!({"audit_ref":proof.digest,"payment_state":proof.state});
        return Ok(preview);
    }
    let intent = {
        let store = Connection::open(store_path).map_err(guards::error)?;
        store
            .busy_timeout(Duration::from_millis(100))
            .map_err(guards::error)?;
        if let Some(replay) = super::recover(&store, &db.db_path, c) {
            return Ok(replay);
        }
        let (verification, effect) =
            super::matching_preview(&store, c)?.ok_or(super::NOT_APPROVED)?;
        let verification: Value = serde_json::from_str(&verification).map_err(|_| EFFECT)?;
        let effect: Value = serde_json::from_str(&effect).map_err(|_| EFFECT)?;
        let proof = verification["audit_ref"].as_str().ok_or(EFFECT)?;
        if !matches!(
            verification["payment_state"].as_str(),
            Some("paid" | "unpaid")
        ) || super::expected_writes(&effect)?.1 > super::rows_cap(c)
            || super::canonical_set(&input(c)["money_legs"], "leg_id")
                != super::canonical_set(&effect["money_legs"], "leg_id")
        {
            return Err(EFFECT.into());
        }
        let reader = gate.try_begin_support(false, None).map_err(|_| BUSY)?;
        let target = orders::Order::resolve(
            &read_connection(&db.db_path)?,
            &scope,
            input(c)["args"]["order_id"].as_str().ok_or(EFFECT)?,
        )?;
        let snapshot = snapshot::take(
            &store,
            &db.db_path,
            &c.session_id,
            None,
            "pre_command",
            &reader,
        )?;
        super::super::confirmed_payment_receipt::wait_for_notice(c, &check)?;
        check()?;
        let evidence = json!({"order_id":target.id,"event_id":event_id(c),"proof_sha256":proof,
            "effect":effect,"payment_state":verification["payment_state"],"snapshot_id":snapshot.id});
        super::record_intent(&store, c, &snapshot, &scope, now, &evidence)?;
        evidence
    };

    let proof = prepare(&db, &scope, c, &transport, check).await?;
    require_approved(&proof, &intent)?;
    confirmed::current(app, rt, c)?;
    let resolution = submit(&db, &scope, c, &proof, deadline, check, &transport).await;
    if !matches!(resolution, Ok(Resolution::Applied | Resolution::Refused)) {
        schedule_if_open(&db, &scope, &proof.local.order.id, &event_id(c));
    }
    let resolution = resolution?;
    notify(&db, &proof.local.order.id, resolution);
    Ok(result(
        c,
        &intent,
        resolution,
        chrono::Utc::now().timestamp_millis(),
    ))
}

fn open_entries(db: &DbState, event: Option<&str>) -> Result<Vec<Journal>, String> {
    let conn = read_connection(&db.db_path)?;
    let scope = identity::local(&conn)?;
    if !super::table(&conn, "edit_settlement_attempts_v1")? {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare("SELECT e.order_id,e.client_event_id
        FROM edit_settlement_attempts_v1 e
        WHERE e.organization_id=?1 AND e.branch_id=?2 AND e.terminal_id=?3 AND e.state='prepared'
          AND (?4 IS NULL OR e.client_event_id=?4)
          AND CASE WHEN json_valid(request_json) THEN json_type(request_json,'$.support')='object' END")
        .map_err(guards::error)?;
    let rows = query
        .query_map(
            params![
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id,
                event
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(guards::error)?;
    let mut entries = Vec::new();
    for row in rows {
        let (order, event) = row.map_err(guards::error)?;
        if let Some(entry) = journal(&conn, &scope, &order, &event)? {
            entries.push(entry);
        }
    }
    Ok(entries)
}

async fn settle_entry(app: &tauri::AppHandle, entry: &Journal) -> Resolution {
    let db = app.state::<DbState>();
    let Some(_active) = Active::acquire(&db, &entry.event) else {
        return Resolution::Unknown;
    };
    let resolution = settle(
        &db,
        &entry.scope,
        &entry.order,
        &entry.event,
        &NativeTransport(&db),
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap_or(Resolution::Unknown);
    notify(&db, &entry.order, resolution);
    resolution
}

fn schedule_if_open(db: &DbState, scope: &guards::Scope, order: &str, event: &str) {
    if let Ok(Some(entry)) = observe(db, scope, order, event) {
        schedule(entry);
    }
}

fn schedule(entry: Journal) {
    static TIMERS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    if entry.state != "prepared" {
        return;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let at = entry.receipt["sent_at"]
        .as_i64()
        .map(|time| time.saturating_add(7 * 60_000))
        .unwrap_or(now + 1_000);
    let timers = TIMERS.get_or_init(Default::default);
    if at <= now
        || !timers
            .lock()
            .is_ok_and(|mut timers| timers.insert(entry.event.clone()))
    {
        return;
    }
    let app = crate::main_thread::shared();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis((at - now) as u64)).await;
        let _ = settle_entry(app, &entry).await;
        if let Ok(mut timers) = timers.lock() {
            timers.remove(&entry.event);
        }
    });
}

pub(crate) async fn settle_open(app: &tauri::AppHandle) {
    let db = app.state::<DbState>();
    for entry in open_entries(&db, None).unwrap_or_default() {
        if settle_entry(app, &entry).await == Resolution::Unknown {
            schedule(entry);
        }
    }
}

/// Recover a selected support edit from the same Health action that reads
/// original receipts. No renderer input can authorize a PATCH.
pub(crate) async fn check_held(app: &tauri::AppHandle, event: &str) -> Option<Value> {
    let db = app.state::<DbState>();
    let entries = open_entries(&db, Some(event)).ok()?;
    let entry = entries.first()?;
    let state = match settle_entry(app, entry).await {
        Resolution::Applied => "applied",
        Resolution::Refused => "retired",
        Resolution::Unknown => "pending",
    };
    Some(json!({"kind":"support_order_correction","state":state,
        "clientEventId":entry.event,"orderId":entry.order}))
}

pub(crate) fn held_status(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    limit: usize,
) -> Result<Vec<Value>, String> {
    if limit == 0 || !super::table(conn, "edit_settlement_attempts_v1")? {
        return Ok(Vec::new());
    }
    business::evidence_rows(conn, "SELECT json_object('kind','support_order_correction',
        'clientEventId',client_event_id,'orderId',order_id,'state','pending')
        FROM edit_settlement_attempts_v1 WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3
        AND state='prepared' AND CASE WHEN json_valid(request_json) THEN json_type(request_json,'$.support')='object' END
        ORDER BY created_at LIMIT ?4", params![scope.organization,scope.branch,scope.terminal,limit as u64])
}

#[cfg(test)]
#[path = "app_command_correction_tests.rs"]
mod tests;
