//! Server-first support cancellations using the canonical table cancellation owner.
use super::{
    business, clock, confirmed, confirmed_hash, contracts::Command, critical_op, guards, identity,
    input, orders::Order, outcome, paid_cancel, snapshot, support_actor, BUSY, EFFECT, NOT_PROVEN,
};
use crate::{
    api::AdminFetchError,
    db::DbState,
    manual_order_cancellation::{self as cancellation, ProviderAdmission, ReturnEvidence},
    table_attempt_recovery as recovery,
    table_manual_cancellation::{self as owner, CancellationAuthority},
    table_session_cache as cache,
    terminal_helpers::TerminalScopeSnapshot,
};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashSet},
    future::Future,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::Manager;

const APPROVER: &str = "APP_COMMAND_DENIED: approver_session";
const CASH_RETURNS: &str = "/api/pos/staff-cash-returns/sync";
const ACTION: &str = "whole_order_cancel";
const LATE_MS: i64 = 6 * 60_000;
const SETTLE_MS: i64 = 7 * 60_000;

trait Transport: Sync {
    fn request(
        &self,
        path: &str,
        method: &'static str,
        body: Option<Value>,
    ) -> impl Future<Output = Result<Value, AdminFetchError>> + Send;
}

struct NativeTransport<'a>(&'a DbState);
impl Transport for NativeTransport<'_> {
    async fn request(
        &self,
        path: &str,
        method: &'static str,
        body: Option<Value>,
    ) -> Result<Value, AdminFetchError> {
        crate::admin_fetch_detailed(Some(self.0), path, method, body).await
    }
}

fn read_connection(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(guards::error)?;
    conn.busy_timeout(Duration::ZERO).map_err(guards::error)?;
    Ok(conn)
}

fn data(response: &Value) -> &Value {
    response.get("data").unwrap_or(response)
}

fn rows<'a>(value: &'a Value, field: &str) -> Result<&'a [Value], String> {
    value[field]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| NOT_PROVEN.into())
}

fn id(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or_else(|| NOT_PROVEN.into())
}

pub(in crate::support) fn select(
    app: &tauri::AppHandle,
    c: &Command,
    scope: &guards::Scope,
) -> Result<bool, String> {
    if input(c)["operation"] != "order.cancel" {
        return Ok(false);
    }
    handles(&read_connection(&app.state::<DbState>().db_path)?, scope, c)
}

pub(super) fn handles(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
) -> Result<bool, String> {
    if input(c)["operation"] != "order.cancel" {
        return Ok(false);
    }
    paid_cancel::resolve(conn, scope, c)?.is_table(conn, scope)
}

fn order_guard(conn: &Connection, scope: &guards::Scope, c: &Command) -> Result<Order, String> {
    if identity::local(conn)? != *scope {
        return Err(NOT_PROVEN.into());
    }
    let order = paid_cancel::resolve(conn, scope, c)?;
    let remote = id(&input(c)["args"]["order_id"])?;
    if order.remote.as_deref() != Some(remote) {
        return Err(NOT_PROVEN.into());
    }
    order.require_internal()?;
    order.require_open_day(conn, scope)?;
    order.require_no_conflict(conn, scope)?;
    order.require_no_fiscal_evidence(conn, scope)?;
    order.require_no_held_edit(conn, scope)?;
    super::require_fiscal_inactive(&scope.branch_id)?;
    business::checkout(conn, scope)?;
    if order.checkout_busy(conn, scope)?
        || crate::sync::lan_order_has_pending_edit(conn, &order.id).map_err(|_| NOT_PROVEN)?
    {
        return Err(BUSY.into());
    }
    crate::edit_settlement_recovery::require_original_financial_attempt(conn, &order.id, None)
        .map_err(|_| NOT_PROVEN)?;
    if super::money::gift_evidence(conn, scope, &order)? {
        return Err(super::UNSUPPORTED.into());
    }
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM order_payments WHERE order_id=?1 AND order_id<>?2)
         OR EXISTS(SELECT 1 FROM payment_adjustments WHERE order_id=?1 AND order_id<>?2)
         OR EXISTS(SELECT 1 FROM orders WHERE supabase_id=?2 AND id<>?2)",
            params![remote, order.id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(guards::error)?
    {
        return Err(NOT_PROVEN.into());
    }
    Ok(order)
}

fn pending(
    conn: &Connection,
    scope: &guards::Scope,
    order: &Order,
    sessions: &BTreeSet<String>,
) -> Result<(), String> {
    let cached = cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    let sessions = json!(sessions).to_string();
    if super::table(conn, "table_cancel_attempts_v1")?
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM table_cancel_attempts_v1
         WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3
           AND session_id IN (SELECT value FROM json_each(?4)))",
                params![
                    scope.organization_id,
                    scope.branch_id,
                    cached.terminal,
                    sessions
                ],
                |row| row.get::<_, bool>(0),
            )
            .map_err(guards::error)?
    {
        return Err(NOT_PROVEN.into());
    }
    if owner::pending(conn, &scope.branch_id)
        .map_err(|_| NOT_PROVEN)?
        .iter()
        .any(|id| id == &order.id || order.remote.as_deref() == Some(id.as_str()))
    {
        return Err(NOT_PROVEN.into());
    }
    for (table, sql) in [
        ("table_attempt_recovery_v1", "SELECT EXISTS(SELECT 1 FROM table_attempt_recovery_v1
            WHERE organization_id=?1 AND branch_id=?2 AND status NOT IN ('applied','retired','discarded')
              AND (local_order_id IN (?3,?4) OR session_id IN (SELECT value FROM json_each(?5))))"),
        ("parity_sync_queue", "SELECT EXISTS(SELECT 1 FROM parity_sync_queue q WHERE organization_id=?1
             AND ?2<>'' AND status IN ('pending','processing','failed','conflict')
             AND (record_id IN (?3,?4) OR record_id IN (SELECT value FROM json_each(?5))
                OR (table_name LIKE 'restaurant_table_%' AND json_valid(data) AND EXISTS(
                    SELECT 1 FROM json_tree(q.data) j
                    WHERE (j.key IN ('order_id','orderId') AND j.value IN (?3,?4))
                       OR (j.key IN ('table_session_id','session_id','source_session_id','target_session_id',
                                    'tableSessionId','sessionId') AND j.value IN (SELECT value FROM json_each(?5)))))))"),
    ] {
        if super::table(conn, table)? && conn.query_row(sql,
            params![scope.organization_id,scope.branch_id,order.id,order.remote,sessions],
            |row| row.get::<_, bool>(0),
        ).map_err(guards::error)? {
            return Err(NOT_PROVEN.into());
        }
    }
    if super::table(conn, "order_item_edit_attempts_v1")? {
        let recorded = super::table(conn, "table_attempt_recovery_v1")?;
        let resolved = if recorded {
            "AND NOT EXISTS(SELECT 1 FROM table_attempt_recovery_v1 r
              WHERE r.organization_id=e.organization_id AND r.branch_id=e.branch_id
                AND r.terminal_id=e.terminal_id AND r.client_event_id=e.client_event_id
                AND r.status IN ('applied','retired','discarded'))"
        } else {
            ""
        };
        if conn
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM order_item_edit_attempts_v1 e
            WHERE e.organization_id=?1 AND e.branch_id=?2 AND e.order_id IN (?3,?4) {resolved})"
                ),
                params![
                    scope.organization_id,
                    scope.branch_id,
                    order.id,
                    order.remote
                ],
                |row| row.get::<_, bool>(0),
            )
            .map_err(guards::error)?
        {
            return Err(NOT_PROVEN.into());
        }
    }
    Ok(())
}

struct ServerEvidence {
    snapshot: Value,
    admission: ProviderAdmission,
    session: String,
    sessions: BTreeSet<String>,
    tables: BTreeSet<String>,
}

async fn fetch(
    db: &DbState,
    scope: &guards::Scope,
    c: &Command,
    transport: &impl Transport,
    check: &impl Fn() -> Result<(), String>,
) -> Result<ServerEvidence, String> {
    let (order, stored) = {
        let conn = read_connection(&db.db_path)?;
        let order = order_guard(&conn, scope, c)?;
        let stored = owner::resolve_session(&conn, &order.id, None).map_err(|_| NOT_PROVEN)?;
        (order, stored)
    };
    let remote = order.remote.as_deref().ok_or(NOT_PROVEN)?;
    let capability = transport
        .request(CASH_RETURNS, "GET", None)
        .await
        .map_err(|_| APPROVER)?;
    check()?;
    if data(&capability)["support_table_cancel_version"] != 1 {
        return Err(APPROVER.into());
    }
    let snapshot = transport
        .request(&format!("{CASH_RETURNS}?order_id={remote}"), "GET", None)
        .await
        .map_err(|_| NOT_PROVEN)?;
    check()?;
    let body = data(&snapshot);
    let session = owner::snapshot_session(&snapshot, stored.as_deref()).map_err(|_| NOT_PROVEN)?;
    let mut sessions = BTreeSet::new();
    let mut tables = BTreeSet::new();
    for sibling in rows(body, "table_sessions")? {
        let check_id = id(&sibling["id"])?;
        if sibling["active_order_id"] != remote || !sessions.insert(check_id.to_owned()) {
            return Err(NOT_PROVEN.into());
        }
        let details = transport
            .request(&session_path(check_id), "GET", None)
            .await
            .map_err(|_| NOT_PROVEN)?;
        check()?;
        let detail = &details["session"];
        if detail["id"] != check_id
            || detail["active_order_id"] != remote
            || detail["organization_id"] != scope.organization_id
            || detail["branch_id"] != scope.branch_id
            || detail["status"] != sibling["status"]
            || detail["snapshot_revision"] != sibling["snapshot_revision"]
            || detail["order"]["version"] != body["order"]["version"]
        {
            return Err(NOT_PROVEN.into());
        }
        if matches!(detail["status"].as_str(), Some("open" | "partially_paid"))
            && !sibling["primary_table_id"].is_null()
        {
            tables.insert(id(&sibling["primary_table_id"])?.to_owned());
        }
        for link in rows(detail, "tables")? {
            if link["released_at"].is_null() {
                tables.insert(id(&link["table_id"])?.to_owned());
            }
        }
    }
    let needs_admission = {
        let conn = read_connection(&db.db_path)?;
        crate::payments::load_store_taken_net_paid_cents(&conn, &order.id)
            .map_err(|_| NOT_PROVEN)?
            > 0
    };
    let admission = if needs_admission {
        let response = transport
            .request("/api/pos/payments/manual-admission", "GET", None)
            .await
            .map_err(|_| NOT_PROVEN)?;
        check()?;
        cancellation::admission_from_response(&paid_cancel::opening_scope(scope), &response)
    } else {
        ProviderAdmission::NotChecked
    };
    Ok(ServerEvidence {
        snapshot,
        admission,
        session,
        sessions,
        tables,
    })
}

fn ledger(body: &Value, field: &str, keys: &[&str]) -> Result<Vec<Value>, String> {
    let mut rows = rows(body, field)?
        .iter()
        .map(|row| Value::Array(keys.iter().map(|key| row[*key].clone()).collect()))
        .collect::<Vec<_>>();
    rows.sort_by_cached_key(Value::to_string);
    Ok(rows)
}

struct Proof {
    order: String,
    remote: String,
    plan: Value,
    returned_elsewhere: Vec<(String, i64)>,
    version: i64,
    payments: BTreeSet<String>,
    state: &'static str,
    effect: Value,
    digest: String,
}

fn prove(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
    server: &ServerEvidence,
) -> Result<Proof, String> {
    let order = order_guard(conn, scope, c)?;
    let remote = order.remote.as_deref().ok_or(NOT_PROVEN)?;
    pending(conn, scope, &order, &server.sessions)?;
    let body = data(&server.snapshot);
    let canonical = &body["order"];
    let metadata = canonical["ghost_metadata"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_else(|| canonical["ghost_metadata"].clone());
    if ["platform", "plugin", "order_platform", "order_plugin"]
        .iter()
        .any(|field| {
            !super::orders::internal_platform(canonical[*field].as_str().map(str::to_owned))
        })
        || !super::orders::internal_platform(metadata["platform"].as_str().map(str::to_owned))
        || !super::orders::internal_platform(
            metadata["food_delivery"]["platform"]
                .as_str()
                .map(str::to_owned),
        )
        || [
            &canonical["external_plugin_order_id"],
            &metadata["external_plugin_order_id"],
        ]
        .iter()
        .any(|reference| reference.as_str().is_some_and(|id| !id.trim().is_empty()))
        || metadata
            .get("ecommerce")
            .is_some_and(|value| !value.is_null())
    {
        return Err("APP_COMMAND_DENIED: live_plugin".into());
    }
    let version = body["order"]["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or(NOT_PROVEN)?;
    let evidence = ReturnEvidence {
        scope: Some(paid_cancel::opening_scope(scope)),
        admission: server.admission,
        receipts: cancellation::canonical_receipts_from_snapshot(conn, &order.id, &server.snapshot)
            .map_err(|_| NOT_PROVEN)?,
    };
    let plan = cancellation::prepare_validated(conn, &order.id, &evidence)
        .map_err(paid_cancel::owner_error)?;
    let returned_elsewhere =
        owner::inspect_snapshot(conn, &plan, &server.session, &server.snapshot)
            .map_err(paid_cancel::owner_error)?;
    crate::commands::orders::validate_table_cancel_target(conn, &order.id, &server.session, true)
        .map_err(|_| NOT_PROVEN)?;
    let tender = input(c)["args"]["tender"].as_str();
    let payments = business::evidence_rows(conn,
        "SELECT json_object('id',id,'remote',remote_payment_id,'method',method,
          'amount',COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)), 'status',status,
          'currency',currency,'tip',COALESCE(tip_amount_cents,CAST(ROUND(tip_amount*100) AS INTEGER),0),
          'reference',transaction_ref,'shift',staff_shift_id,'holder',staff_id,'origin',payment_origin,
          'device',terminal_device_id,'key',idempotency_key,'session',table_session_id)
         FROM order_payments WHERE order_id=?1 ORDER BY id", [&order.id])?;
    let adjustments = business::evidence_rows(conn,
        "SELECT json_object('id',id,'payment',payment_id,'kind',adjustment_type,
          'amount',COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)),
          'method',refund_method,'handler',cash_handler,'key',idempotency_key,'shift',staff_shift_id,
          'actor',staff_id,'context',adjustment_context)
         FROM payment_adjustments WHERE order_id=?1 ORDER BY id", [&order.id])?;
    let handbacks = business::evidence_rows(conn,
        "SELECT json_object('id',id,'payment',payment_id,'staff',source_staff_id,'shift',source_staff_shift_id,
          'role',source_role,'receiver',receiving_cashier_shift_id,'drawer',receiving_drawer_id,
          'amount',amount_cents,'currency',currency,'event',cancellation_event_id,'key',idempotency_key)
         FROM staff_order_cash_returns WHERE organization_id=?1 AND branch_id=?2 AND order_id=?3 ORDER BY id",
        params![scope.organization_id,scope.branch_id,order.id])?;
    let mut legs = Vec::new();
    let refunds = rows(&plan, "payments")?;
    let returns = rows(&plan, "cashReturns")?;
    let remote_payments = rows(body, "payments")?;
    let state = if refunds.is_empty() && returns.is_empty() {
        if tender.is_some() {
            return Err(EFFECT.into());
        }
        let mut received = remote_payments
            .iter()
            .filter(|p| matches!(p["status"].as_str(), Some("completed" | "refunded")))
            .peekable();
        if received.peek().is_some() {
            for payment in received {
                if !owner::canonical_receipt_returned(payment, &body["adjustments"])
                    .map_err(|_| NOT_PROVEN)?
                {
                    return Err(NOT_PROVEN.into());
                }
            }
            "returned"
        } else if order.claims_paid(conn)?
            || !adjustments.is_empty()
            || !handbacks.is_empty()
            || !matches!(
                body["order"]["payment_status"].as_str(),
                Some("unpaid" | "pending")
            )
        {
            return Err(NOT_PROVEN.into());
        } else {
            "unpaid"
        }
    } else {
        if tender.is_none() {
            return Err(EFFECT.into());
        }
        "paid"
    };
    for refund in refunds {
        let payment = payments
            .iter()
            .find(|payment| payment["id"] == refund["paymentId"])
            .ok_or(NOT_PROVEN)?;
        let reference = id(&payment["remote"])?;
        // A split original returns through the one tender approved for the
        // cancellation, as it does in the staff owner.
        legs.push(
            json!({"leg_id":format!("refund:{reference}"),"direction":"refund",
            "payment_ref":reference,"amount_minor":refund["amountCents"],
            "currency":plan["currency"],"tender_from":tender.ok_or(EFFECT)?}),
        );
    }
    for handback in returns {
        let reference = id(&handback["canonicalPaymentId"])?;
        legs.push(
            json!({"leg_id":format!("move:{reference}"),"direction":"move","payment_ref":reference,
            "amount_minor":handback["amount_cents"],"currency":handback["currency"],
            "tender_from":"staff_cash","tender_to":"cash"}),
        );
    }
    if !legs
        .iter()
        .all(|leg| super::delivery::valid_schema(super::schema("AppCommandMoneyLegSchema"), leg, 0))
        || !super::money_legs_fit("order.cancel", &input(c)["args"], &legs)
    {
        return Err(EFFECT.into());
    }
    paid_cancel::require_card_mark(scope, &json!(legs))?;
    if tender == Some("card")
        && !refunds.is_empty()
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id IN (?1,?2,?3)
            AND LOWER(COALESCE(NULLIF(TRIM(transaction_type),''),'sale'))='sale')",
                params![order.id, remote, order.request],
                |row| row.get::<_, bool>(0),
            )
            .map_err(guards::error)?
    {
        return Err("APP_COMMAND_DENIED: payment_plugin".into());
    }
    let receiver = if legs.is_empty() {
        None
    } else {
        let currency = plan["currency"].as_str().ok_or(NOT_PROVEN)?;
        let (shift, drawer) = owner::receiver(conn, currency).map_err(paid_cancel::owner_error)?;
        paid_cancel::require_drawer(conn, scope, &drawer, &shift, currency)?;
        if crate::sync_queue::enqueue_needs_queue_maintenance(conn).map_err(guards::error)? {
            return Err(EFFECT.into());
        }
        Some((shift, drawer))
    };
    let (parity, legacy) = if let Some((shift, _)) = &receiver {
        let parity = crate::sync_queue::support_count_queue_replacements(
            conn,
            "staff_shifts",
            shift,
            &scope.organization_id,
        )
        .map_err(guards::error)?
        .ok_or(NOT_PROVEN)?;
        let legacy: usize = conn
            .query_row(
                "SELECT count(*) FROM sync_queue WHERE entity_type='shift'
            AND entity_id=?1 AND status NOT IN ('synced','applied')",
                [shift],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        (parity as usize + 1, legacy)
    } else {
        (0, 0)
    };
    let cached = cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    let history = usize::from(
        !cache::has_order_history(
            conn,
            remote,
            Some(remote),
            Some(&scope.organization_id),
            Some(&scope.branch_id),
            Some(&cached.owner),
        )
        .map_err(|_| NOT_PROVEN)?,
    );
    let cash_drawer = !returns.is_empty() || (!refunds.is_empty() && tender == Some("cash"));
    let mirrored_payments = payments
        .iter()
        .filter_map(|payment| {
            let remote = id(&payment["remote"]).ok()?;
            remote_payments
                .iter()
                .any(|p| p["id"] == remote)
                .then(|| remote.to_owned())
        })
        .collect::<BTreeSet<_>>();
    let mut writes = vec![
        json!({"table":"orders","count":1}),
        json!({"table":"table_session_snapshots_v1","count":server.sessions.len()}),
        json!({"table":"recovery_action_log","count":1}),
    ];
    for (table, count) in [
        ("branch_ops_cache", usize::from(!server.tables.is_empty())),
        ("table_order_history_v1", history),
        ("order_payments", mirrored_payments.len()),
        ("payment_adjustments", refunds.len()),
        ("staff_order_cash_returns", returns.len()),
        ("cash_drawer_sessions", usize::from(cash_drawer)),
        ("parity_sync_queue", parity),
        ("sync_queue", legacy),
    ] {
        if count != 0 {
            writes.push(json!({"table":table,"count":count}));
        }
    }
    let effect = json!({"writes":writes,"money_legs":legs});
    if super::expected_writes(&effect)?.1 > super::rows_cap(c) {
        return Err(EFFECT.into());
    }
    let remote_ledger = [
        ledger(
            body,
            "payments",
            &[
                "id",
                "order_id",
                "status",
                "payment_method",
                "amount_cents",
                "amount",
                "currency",
                "staff_id",
                "staff_shift_id",
                "table_session_id",
                "external_transaction_id",
            ],
        )?,
        ledger(
            body,
            "adjustments",
            &[
                "id",
                "payment_id",
                "adjustment_type",
                "amount_cents",
                "amount",
                "refund_method",
                "staff_id",
                "staff_shift_id",
                "cash_handler",
                "adjustment_context",
                "idempotency_key",
            ],
        )?,
        ledger(
            body,
            "staff_cash_returns",
            &[
                "id",
                "payment_id",
                "source_staff_id",
                "source_staff_shift_id",
                "source_role",
                "receiving_cashier_shift_id",
                "receiving_drawer_id",
                "amount_cents",
                "currency",
                "cancellation_event_id",
                "adjustment_id",
                "actor_staff_id",
                "actor_authority",
                "idempotency_key",
            ],
        )?,
    ];
    let checks = ledger(
        body,
        "table_sessions",
        &["id", "status", "primary_table_id", "snapshot_revision"],
    )?;
    let digest = confirmed_hash::hash(&json!([
        business::scope_value(scope),
        order.id,
        remote,
        server.session,
        version,
        server.sessions,
        server.tables,
        checks,
        order.status,
        order.total,
        body["order"]["payment_status"],
        payments,
        adjustments,
        handbacks,
        remote_ledger,
        returns,
        receiver,
        tender,
        state,
        effect
    ]));
    Ok(Proof {
        order: order.id,
        remote: remote.to_owned(),
        plan,
        returned_elsewhere,
        version,
        payments: mirrored_payments,
        state,
        effect,
        digest,
    })
}

fn durable<T>(
    db: &DbState,
    deadline: Instant,
    work: impl FnOnce(&Connection, &TerminalScopeSnapshot) -> Result<T, String>,
) -> Result<T, String> {
    let _binding = crate::repairs::acquire_terminal_binding_lease().map_err(|_| BUSY)?;
    let permit = critical_op::global()
        .try_begin_support(true, None)
        .map_err(|_| BUSY)?;
    let conn = db.conn.try_lock().map_err(|_| BUSY)?;
    let captured = TerminalScopeSnapshot::capture(&conn).map_err(|_| NOT_PROVEN)?;
    crate::db::with_full_sync(&conn, |conn| {
        let tx = permit.begin_owner_write(conn, deadline)?;
        captured.revalidate(&tx).map_err(|_| NOT_PROVEN)?;
        let output = work(&tx, &captured)?;
        if permit.is_cancelled() {
            return Err(BUSY.into());
        }
        tx.commit().map_err(guards::error)?;
        Ok(output)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Applied,
    Refused,
    Unknown,
}

struct Entry {
    scope: guards::Scope,
    event: String,
    order: String,
    session: String,
    actor: String,
    reason: String,
    evidence: Value,
    request: Value,
    dispatches: i64,
    sent_at: Option<String>,
    applied: bool,
    closed: bool,
}

fn entries(
    conn: &Connection,
    scope: &guards::Scope,
    event: Option<&str>,
) -> Result<Vec<Entry>, String> {
    if !super::table(conn, "table_manual_cancel_intents_v1")? {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare("SELECT event_id,order_id,session_id,actor,reason,generation,request_json,
        dispatch_count,last_dispatch_at,applied,outcome='released' FROM table_manual_cancel_intents_v1
        WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND actor LIKE 'support:%'
          AND ((?4 IS NULL AND applied=0 AND outcome IS NULL) OR event_id=?4)").map_err(guards::error)?;
    let rows = query
        .query_map(
            params![
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id,
                event
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get::<_, Option<bool>>(10)?,
                ))
            },
        )
        .map_err(guards::error)?;
    rows.map(|row| {
        let (
            event,
            order,
            session,
            actor,
            reason,
            evidence,
            request,
            dispatches,
            sent_at,
            applied,
            closed,
        ) = row.map_err(guards::error)?;
        Ok(Entry {
            scope: scope.clone(),
            event,
            order,
            session,
            actor,
            reason,
            evidence: serde_json::from_str(&evidence).map_err(|_| NOT_PROVEN)?,
            request: serde_json::from_str(&request).map_err(|_| NOT_PROVEN)?,
            dispatches,
            sent_at,
            applied,
            closed: closed.unwrap_or(false),
        })
    })
    .collect()
}

fn read_entry(db: &DbState, scope: &guards::Scope, event: &str) -> Result<Option<Entry>, String> {
    let conn = read_connection(&db.db_path)?;
    if identity::local(&conn)? != *scope {
        return Err(NOT_PROVEN.into());
    }
    Ok(entries(&conn, scope, Some(event))?.pop())
}

fn audit(conn: &Connection, entry: &Entry, applied: bool) -> Result<(), String> {
    let evidence = json!({"actor":"support","approval_id":entry.actor,"event_id":entry.event,
        "resolution":if applied {"support_applied"} else {"support_not_applied"},
        "proof_sha256":entry.evidence["digest"]});
    conn.execute(
        "INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,
        success,payload_json,created_at) VALUES(?1,'support.order.cancel','support.order.cancel',
        'orders',?2,?2,?3,?4,?5)",
        params![
            entry.event,
            entry.order,
            applied,
            evidence.to_string(),
            chrono::Utc::now().to_rfc3339()
        ],
    )
    .map_err(guards::error)?;
    Ok(())
}

fn clear_saved(conn: &Connection, entry: &Entry) -> Result<(), String> {
    let scoped = cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    conn.execute(
        "DELETE FROM table_cancel_attempts_v1 WHERE organization_id=?1 AND branch_id=?2
        AND terminal_id=?3 AND session_id=?4 AND client_event_id=?5 AND approved_staff_id=?6",
        params![
            scoped.organization,
            scoped.branch,
            scoped.terminal,
            entry.session,
            entry.event,
            entry.actor
        ],
    )
    .map_err(guards::error)?;
    Ok(())
}

fn close(conn: &Connection, entry: &Entry, proof: &str) -> Result<(), String> {
    if identity::local(conn)? != entry.scope {
        return Err(NOT_PROVEN.into());
    }
    let now = chrono::Utc::now().to_rfc3339();
    let changed = conn
        .execute(
            "UPDATE table_manual_cancel_intents_v1 SET outcome='released',
        resolved_by=?1,resolved_at=?2,refusal_code=?3 WHERE organization_id=?4 AND branch_id=?5
        AND terminal_id=?6 AND event_id=?7 AND actor=?1 AND applied=0 AND outcome IS NULL
        AND dispatch_count=?8 AND last_dispatch_at IS ?9",
            params![
                entry.actor,
                now,
                proof,
                entry.scope.organization_id,
                entry.scope.branch_id,
                entry.scope.terminal_id,
                entry.event,
                entry.dispatches,
                entry.sent_at
            ],
        )
        .map_err(guards::error)?;
    if changed != 1 {
        return Err(NOT_PROVEN.into());
    }
    let scoped = cache::current_scope(conn).map_err(|_| NOT_PROVEN)?;
    conn.execute(
        "UPDATE table_attempt_recovery_v1 SET status='retired',last_error_code=NULL,
        lease_until=NULL,next_retry_at=NULL,updated_at=?1 WHERE organization_id=?2 AND branch_id=?3
        AND terminal_id=?4 AND client_event_id=?5 AND kind='whole_order_cancel'",
        params![
            now,
            scoped.organization,
            scoped.branch,
            scoped.terminal,
            entry.event
        ],
    )
    .map_err(guards::error)?;
    clear_saved(conn, entry)?;
    audit(conn, entry, false)
}

fn ids(value: &Value) -> Option<BTreeSet<String>> {
    value
        .as_array()?
        .iter()
        .map(|value| id(value).ok().map(str::to_owned))
        .collect()
}

fn receipt_ids(rows: &[Value]) -> Option<BTreeSet<String>> {
    rows.iter()
        .map(|row| id(&row["id"]).ok().map(str::to_owned))
        .collect()
}

fn mirror(
    conn: &Connection,
    captured: &TerminalScopeSnapshot,
    entry: &Entry,
    reply: &Value,
) -> Result<(), String> {
    if identity::local(conn)? != entry.scope {
        return Err(NOT_PROVEN.into());
    }
    let event = &reply["event"];
    let snapshot = &reply["cafe_lan_snapshot"];
    let parents = rows(snapshot, "orders")?;
    let sessions = rows(snapshot, "sessions")?;
    let tables = rows(snapshot, "tables")?;
    let approved_sessions = ids(&entry.evidence["sessions"]).ok_or(NOT_PROVEN)?;
    let approved_tables = ids(&entry.evidence["tables"]).ok_or(NOT_PROVEN)?;
    if reply["success"] != true
        || reply["committed"] != true
        || event["client_event_id"] != entry.event
        || event["support_command_id"] != entry.event
        || event["session_id"] != entry.session
        || event["action"] != ACTION
        || event["order_id"] != entry.evidence["remote"]
        || !event["approved_staff_id"].is_null()
        || event["source_terminal_id"]
            .as_str()
            .is_some_and(|terminal| terminal != entry.scope.terminal_id)
        || parents.len() != 1
        || parents[0]["id"] != event["order_id"]
        || parents[0]["status"] != "cancelled"
        || parents[0]["version"].as_i64() <= entry.evidence["version"].as_i64()
        || ids(&reply["workflow"]["affected_session_ids"]).as_ref() != Some(&approved_sessions)
        || ids(&reply["workflow"]["affected_table_ids"]).as_ref() != Some(&approved_tables)
        || sessions.len() != approved_sessions.len()
        || tables.len() != approved_tables.len()
        || receipt_ids(sessions).as_ref() != Some(&approved_sessions)
        || receipt_ids(tables).as_ref() != Some(&approved_tables)
        || sessions
            .iter()
            .any(|s| s["active_order_id"] != event["order_id"] || s["status"] != "cancelled")
        || !snapshot["payments"].is_array()
        || (entry.request.get("manual_refund").is_some()
            || entry.request.get("staff_cash_returns").is_some())
            != reply.pointer("/workflow/manual_cancellation").is_some()
    {
        return Err(NOT_PROVEN.into());
    }
    // The receipt includes historical rows from other tills. The staff owner
    // recognizes returned-elsewhere rows in its manual response. Suppress
    // those same rows from the receipt's second, full-ledger projection.
    let mut reply = reply.clone();
    let allowed = ids(&entry.evidence["payments"]).ok_or(NOT_PROVEN)?;
    let unexpected = |r: &Value| {
        r["status"] == "completed"
            && !r["id"].as_str().is_some_and(|id| allowed.contains(id))
            && !entry.evidence["returned_elsewhere"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row[0] == r["id"]))
    };
    if rows(&reply["cafe_lan_snapshot"], "payments")?
        .iter()
        .any(unexpected)
        || reply
            .pointer("/workflow/manual_cancellation/payments")
            .and_then(Value::as_array)
            .is_some_and(|payments| payments.iter().any(unexpected))
    {
        return Err(NOT_PROVEN.into());
    }
    let receipts = reply["cafe_lan_snapshot"]["payments"]
        .as_array_mut()
        .ok_or(NOT_PROVEN)?;
    receipts.retain(|r| r["id"].as_str().is_some_and(|id| allowed.contains(id)));
    owner::apply_and_release(
        conn,
        &session_path(&entry.session),
        &reply,
        captured,
        &entry.order,
        &entry.event,
        &entry.reason,
    )
    .map_err(|_| NOT_PROVEN)?;
    let mirrored: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1 AND supabase_id=?2
          AND organization_id=?3 AND branch_id=?4 AND status='cancelled'
          AND cancellation_reason=?5 AND remote_version=?6)",
            params![
                entry.order,
                event["order_id"].as_str(),
                entry.scope.organization_id,
                entry.scope.branch_id,
                entry.reason,
                parents[0]["version"].as_i64()
            ],
            |row| row.get(0),
        )
        .map_err(guards::error)?;
    if !mirrored {
        return Err(NOT_PROVEN.into());
    }
    let changed = conn.execute("UPDATE table_manual_cancel_intents_v1 SET applied=1
        WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND event_id=?4 AND outcome IS NULL",
        params![entry.scope.organization_id,entry.scope.branch_id,entry.scope.terminal_id,entry.event],
    ).map_err(guards::error)?;
    if changed != 1 {
        return Err(NOT_PROVEN.into());
    }
    clear_saved(conn, entry)?;
    audit(conn, entry, true)
}

fn session_path(session: &str) -> String {
    format!("/api/pos/table-sessions/{session}")
}

struct Active((PathBuf, String));
type Keys = Mutex<HashSet<(PathBuf, String)>>;

fn active_events() -> &'static Keys {
    static ACTIVE: OnceLock<Keys> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

impl Active {
    fn acquire(db: &DbState, event: &str) -> Option<Self> {
        let key = (db.db_path.clone(), event.to_owned());
        active_events()
            .lock()
            .ok()?
            .insert(key.clone())
            .then(|| Self(key))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut active) = active_events().lock() {
            active.remove(&self.0);
        }
    }
}

fn sent_time(entry: &Entry) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(entry.sent_at.as_deref()?)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// The operation receipt's workflow projection omits the manual financial
/// rows. Rejoin them by their frozen IDs from the staff cancellation ledger.
async fn attach_money(
    entry: &Entry,
    reply: &mut Value,
    transport: &impl Transport,
) -> Result<(), String> {
    let refunds = entry.request["manual_refund"]["refunds"].as_array();
    let standalone = entry.request["staff_cash_returns"].as_array();
    if (refunds.is_none() && standalone.is_none())
        || reply.pointer("/workflow/manual_cancellation").is_some()
    {
        return Ok(());
    }
    let remote = id(&entry.evidence["remote"])?;
    let ledger = transport
        .request(&format!("{CASH_RETURNS}?order_id={remote}"), "GET", None)
        .await
        .map_err(|_| NOT_PROVEN)?;
    let body = data(&ledger);
    let original = &reply["cafe_lan_snapshot"]["orders"][0];
    if body["order"]["id"] != remote
        || body["order"]["status"] != "cancelled"
        || body["order"]["version"] != original["version"]
        || body["order"]["organization_id"] != entry.scope.organization_id
        || body["order"]["branch_id"] != entry.scope.branch_id
    {
        return Err(NOT_PROVEN.into());
    }
    let adjustments = rows(body, "adjustments")?;
    let cash_returns = rows(body, "staff_cash_returns")?;
    let refunds = refunds.into_iter().flatten();
    let handbacks = refunds
        .clone()
        .filter_map(|refund| refund.get("staff_cash_return"))
        .chain(standalone.into_iter().flatten());
    let expected_adjustments = refunds
        .map(|refund| {
            adjustments
                .iter()
                .find(|row| row["id"] == refund["adjustment_id"])
                .ok_or(NOT_PROVEN)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let expected_returns = handbacks
        .map(|handback| {
            cash_returns
                .iter()
                .find(|row| row["id"] == handback["id"])
                .ok_or(NOT_PROVEN)
        })
        .collect::<Result<Vec<_>, _>>()?;
    reply["workflow"]["manual_cancellation"] = json!({
        "payments":rows(body,"payments")?,"payment_adjustments":expected_adjustments,
        "staff_cash_returns":expected_returns,
    });
    Ok(())
}

async fn settle(
    db: &DbState,
    entry: &Entry,
    transport: &impl Transport,
    now: i64,
) -> Result<Resolution, String> {
    let deadline = || Instant::now() + Duration::from_secs(2);
    if entry.applied {
        return Ok(Resolution::Applied);
    }
    if entry.closed {
        return Ok(Resolution::Refused);
    }
    if entry.dispatches == 0 {
        durable(db, deadline(), |conn, _| close(conn, entry, "never_sent"))?;
        return Ok(Resolution::Refused);
    }
    let Some(sent) = sent_time(entry).filter(|_| entry.dispatches == 1) else {
        return Ok(Resolution::Unknown);
    };
    if entry.request["support_command_id"] != entry.event
        || entry.request["client_event_id"] != entry.event
        || uuid::Uuid::parse_str(&entry.event).is_err()
        || uuid::Uuid::parse_str(&entry.session).is_err()
    {
        return Err(NOT_PROVEN.into());
    }
    let path = format!(
        "{}/operations/{}?expected_action={ACTION}&support_command_id={}",
        session_path(&entry.session),
        entry.event,
        entry.event
    );
    let mut reply = transport
        .request(&path, "GET", None)
        .await
        .map_err(|_| NOT_PROVEN)?;
    if reply["committed"] == true
        && reply["event"]["support_command_id"] == entry.event
        && reply["event"]["client_event_id"] == entry.event
        && reply["event"]["order_id"] == entry.evidence["remote"]
    {
        attach_money(entry, &mut reply, transport).await?;
        durable(db, deadline(), |conn, captured| {
            mirror(conn, captured, entry, &reply)
        })?;
        Ok(Resolution::Applied)
    } else if reply["success"] == true
        && reply["committed"] == false
        && reply["client_event_id"]
            .as_str()
            .is_none_or(|event| event == entry.event)
        && reply["session_id"]
            .as_str()
            .is_none_or(|session| session == entry.session)
        && now.saturating_sub(sent) >= LATE_MS
    {
        durable(db, deadline(), |conn, _| {
            close(conn, entry, "expired_uncommitted")
        })?;
        Ok(Resolution::Refused)
    } else {
        Ok(Resolution::Unknown)
    }
}

fn abandon(db: &DbState, entry: &Entry) -> Result<(), String> {
    let conn = Connection::open_with_flags(&db.db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(guards::error)?;
    conn.busy_timeout(Duration::ZERO).map_err(guards::error)?;
    crate::db::with_full_sync(&conn, |conn| {
        let tx = crate::db::immediate_transaction(conn).map_err(guards::error)?;
        close(&tx, entry, "never_sent")?;
        tx.commit().map_err(guards::error)
    })
}

async fn submit(
    db: &DbState,
    scope: &guards::Scope,
    c: &Command,
    server: &ServerEvidence,
    approved: &Value,
    deadline: Instant,
    check: &impl Fn() -> Result<(), String>,
    transport: &impl Transport,
) -> Result<Resolution, String> {
    let event = c.command_id.as_str();
    uuid::Uuid::parse_str(event).map_err(|_| NOT_PROVEN)?;
    let _active = Active::acquire(db, event).ok_or(BUSY)?;
    let actor = support_actor(c);
    let reason = format!(
        "{actor}: {}",
        c.payload["reason"].as_str().ok_or(EFFECT)?.trim()
    );
    if reason.encode_utf16().count() > 500 {
        return Err(EFFECT.into());
    }
    let authority = CancellationAuthority::Support {
        actor: &actor,
        command: event,
    };
    let channel = if input(c)["args"]["tender"] == "card" {
        "bank"
    } else {
        "cash_drawer"
    };
    let entry = durable(db, deadline, |conn, captured| {
        check()?;
        let proof = prove(conn, scope, c, server)?;
        if proof.digest != approved["proof_sha256"]
            || proof.state != approved["payment_state"]
            || proof.order != approved["order_id"]
            || super::canonical_set(&input(c)["money_legs"], "leg_id")
                != super::canonical_set(&proof.effect["money_legs"], "leg_id")
            || super::effect_hash(&proof.effect)? != super::effect_hash(&approved["effect"])?
        {
            return Err(EFFECT.into());
        }
        owner::save_preflight(
            conn,
            &proof.order,
            &server.session,
            &proof.returned_elsewhere,
        )?;
        let scoped = cache::scope_from_snapshot(captured)?;
        cache::schema(conn)?;
        let mut plan = proof.plan;
        plan["generation"] = json!(json!({"digest":proof.digest,"version":proof.version,
            "remote":proof.remote,"sessions":server.sessions,"tables":server.tables,
            "payments":proof.payments,"returned_elsewhere":proof.returned_elsewhere})
        .to_string());
        owner::freeze_plan(
            conn,
            &proof.order,
            &server.session,
            event,
            &reason,
            &authority,
            channel,
            &plan,
        )?;
        if cache::cancellation_attempt_scoped(
            conn,
            &scoped,
            &server.session,
            &reason,
            &actor,
            Some(event),
        )? != event
        {
            return Err(EFFECT.into());
        }
        recovery::remember_cancel_scoped(
            conn,
            &scoped,
            captured.value("terminal_id").as_deref(),
            &proof.order,
            &server.session,
            event,
            &reason,
            &actor,
        )?;
        if owner::mark_dispatch(conn, event)? != Some(Some(1)) {
            return Err(EFFECT.into());
        }
        check()?;
        entries(conn, scope, Some(event))?
            .pop()
            .ok_or_else(|| NOT_PROVEN.into())
    })?;
    if let Err(code) = check() {
        return if abandon(db, &entry).is_ok() {
            Err(code)
        } else {
            Ok(Resolution::Unknown)
        };
    }
    let reply = transport
        .request(
            &session_path(&entry.session),
            "PATCH",
            Some(entry.request.clone()),
        )
        .await;
    if reply
        .as_ref()
        .err()
        .is_some_and(crate::commands::orders::is_definitive_server_refusal)
        && durable(db, Instant::now() + Duration::from_secs(2), |conn, _| {
            close(conn, &entry, "server_refused")
        })
        .is_ok()
    {
        return Ok(Resolution::Refused);
    }
    Ok(
        settle(db, &entry, transport, chrono::Utc::now().timestamp_millis())
            .await
            .unwrap_or(Resolution::Unknown),
    )
}

fn result(c: &Command, intent: &Value, resolution: Resolution, now: i64) -> Value {
    let mut result = match resolution {
        Resolution::Applied => {
            let mut result = outcome(c, "done", intent["effect"].clone(), now);
            result["verification"] = json!({"application":"applied","payment_state":intent["payment_state"],
                "audit_ref":c.command_id,"sync":"acknowledged"});
            result
        }
        Resolution::Refused => {
            let mut result = outcome(c, "refused", super::empty_effect(), now);
            result["refusal_code"] = json!(EFFECT);
            result["verification"] =
                json!({"application":"not_applied","payment_state":intent["payment_state"]});
            result
        }
        Resolution::Unknown => outcome(c, "unknown", intent["effect"].clone(), now),
    };
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    result
}

pub(super) fn recover(live: &Path, c: &Command, intent: &Value, now: i64) -> Option<Value> {
    if intent["table_cancel"] != true {
        return None;
    }
    let scope: guards::Scope = serde_json::from_value(intent["scope"].clone()).ok()?;
    let conn = read_connection(live).ok()?;
    if identity::local(&conn).ok()? != scope {
        return None;
    }
    let resolution = if let Some(entry) = entries(&conn, &scope, Some(&c.command_id)).ok()?.pop() {
        if entry.actor != support_actor(c)
            || entry.order != intent["order_id"]
            || entry.evidence["digest"] != intent["proof_sha256"]
        {
            return None;
        }
        if entry.closed {
            Resolution::Refused
        } else if entry.applied && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM recovery_action_log a JOIN orders o ON o.id=a.order_id
             WHERE a.id=?1 AND a.action_id='support.order.cancel' AND a.actor_staff_id IS NULL AND a.success=1
               AND o.id=?2 AND o.organization_id=?3 AND o.branch_id=?4 AND o.status='cancelled'
               AND json_extract(a.payload_json,'$.approval_id')=?5)",
            params![entry.event,entry.order,scope.organization_id,scope.branch_id,entry.actor],
            |r| r.get::<_,bool>(0)).ok()?
        {
            Resolution::Applied
        } else {
            Resolution::Unknown
        }
    } else {
        Resolution::Refused
    };
    Some(result(c, intent, resolution, now))
}

pub(in crate::support) async fn run(
    app: &tauri::AppHandle,
    rt: &super::super::session::Runtime,
    store_path: &Path,
    c: &Command,
    fiscal: super::Preflight,
) -> Result<Value, String> {
    let (scope, handoff, _) = fiscal;
    if !super::scope_fits(&scope) {
        return Err(EFFECT.into());
    }
    confirmed::current(app, rt, c)?;
    let (now, expires) = {
        let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
        let session = core.session.as_ref().ok_or("SESSION_ENDED")?;
        let now = core.now();
        super::validate(c, Some(now))?;
        let grace = if input(c)["mode"] == "run" {
            210_000
        } else {
            0
        };
        (
            now,
            clock::parse(&c.expires_at)?
                .saturating_add(grace)
                .min(clock::parse(&session.admission.max_expires_at)?),
        )
    };
    let gate = critical_op::global();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut admitted = c.clone();
    if input(c)["mode"] == "run" {
        admitted.expires_at = clock::iso(clock::parse(&c.expires_at)?.saturating_add(210_000));
    }
    let _watch = confirmed::watch_authority(app, &admitted, cancel.clone())?;
    // The run starts within its TTL. The lifecycle permits another four
    // minutes for the admitted command, with a margin for transport.
    let deadline =
        Instant::now() + Duration::from_millis(expires.saturating_sub(now).max(0) as u64);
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
        let evidence = fetch(&db, &scope, c, &transport, &check).await?;
        let proof = prove(&read_connection(&db.db_path)?, &scope, c, &evidence)?;
        check()?;
        let mut result = outcome(c, "previewed", proof.effect, now);
        result["verification"] = json!({"audit_ref":proof.digest,"payment_state":proof.state});
        return Ok(result);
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
            Some("paid" | "unpaid" | "returned")
        ) || super::expected_writes(&effect)?.1 > super::rows_cap(c)
            || super::canonical_set(&input(c)["money_legs"], "leg_id")
                != super::canonical_set(&effect["money_legs"], "leg_id")
        {
            return Err(EFFECT.into());
        }
        let order = order_guard(&read_connection(&db.db_path)?, &scope, c)?;
        let reader = gate.try_begin_support(false, None).map_err(|_| BUSY)?;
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
        let intent = json!({"table_cancel":true,"order_id":order.id,"event_id":c.command_id,
            "proof_sha256":proof,"effect":effect,"payment_state":verification["payment_state"],
            "snapshot_id":snapshot.id});
        super::record_intent(&store, c, &snapshot, &scope, now, &intent)?;
        intent
    };
    let evidence = fetch(&db, &scope, c, &transport, &check).await?;
    check()?;
    let resolution = submit(
        &db, &scope, c, &evidence, &intent, deadline, &check, &transport,
    )
    .await?;
    if let Ok(Some(entry)) = read_entry(&db, &scope, &c.command_id) {
        if resolution == Resolution::Unknown {
            schedule(app, entry);
        } else {
            notify(&entry, resolution);
        }
    }
    Ok(result(
        c,
        &intent,
        resolution,
        chrono::Utc::now().timestamp_millis(),
    ))
}

fn notify(entry: &Entry, resolution: Resolution) {
    if resolution == Resolution::Applied {
        cancellation::emit_cancelled(&json!(entry.order), &json!(entry.reason));
    }
    let _ = crate::main_thread::emit(
        "table_attempt_recovery",
        json!({"kind":"whole_order_cancel","orderId":entry.order}),
    );
}

async fn settle_entry(app: &tauri::AppHandle, scope: &guards::Scope, event: &str) -> Resolution {
    let db = app.state::<DbState>();
    let Some(_active) = Active::acquire(&db, event) else {
        return Resolution::Unknown;
    };
    let Ok(Some(entry)) = read_entry(&db, scope, event) else {
        return Resolution::Unknown;
    };
    if entry.applied || entry.closed {
        return Resolution::Unknown;
    }
    let result = settle(
        &db,
        &entry,
        &NativeTransport(&db),
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap_or(Resolution::Unknown);
    if result != Resolution::Unknown {
        notify(&entry, result);
        if let Ok(runtime) = super::super::session::installed_runtime() {
            super::super::transport::flush_results(app, &runtime).await;
        }
    }
    result
}

fn schedule(app: &tauri::AppHandle, entry: Entry) {
    static TIMERS: OnceLock<Keys> = OnceLock::new();
    let now = chrono::Utc::now().timestamp_millis();
    let at = sent_time(&entry)
        .map(|sent| sent.saturating_add(SETTLE_MS))
        .unwrap_or(now + 1000);
    let timers = TIMERS.get_or_init(Default::default);
    let key = (app.state::<DbState>().db_path.clone(), entry.event.clone());
    if at <= now
        || !timers
            .lock()
            .is_ok_and(|mut timers| timers.insert(key.clone()))
    {
        return;
    }
    let app = crate::main_thread::shared();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis((at - now) as u64)).await;
        let _ = settle_entry(app, &entry.scope, &entry.event).await;
        if let Ok(mut timers) = timers.lock() {
            timers.remove(&key);
        }
    });
}

pub(crate) async fn settle_open(app: &tauri::AppHandle) {
    let db = app.state::<DbState>();
    let entries = (|| {
        let conn = read_connection(&db.db_path)?;
        entries(&conn, &identity::local(&conn)?, None)
    })()
    .unwrap_or_default();
    for entry in entries {
        if settle_entry(app, &entry.scope, &entry.event).await == Resolution::Unknown {
            schedule(app, entry);
        }
    }
}

#[cfg(test)]
#[path = "app_command_table_cancel_tests.rs"]
mod tests;
