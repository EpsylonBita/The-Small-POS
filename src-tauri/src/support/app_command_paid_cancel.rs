//! Support admission and readback for the ordinary paid cancellation owner.
use super::{
    confirmed_hash, contracts::Command, critical_op::SupportPermit, delivery, guards, identity,
    input, money::gift_evidence, orders::Order, outcome, owner::Rehearsal, require_fiscal_inactive,
    result_for_error, schema, support_actor, unknown, MutationProof, BUSY, EFFECT, NOT_PROVEN,
    UNSUPPORTED,
};
use crate::{
    checkout_drafts, device_admission,
    gift_financial_opening::OpeningScope,
    manual_order_cancellation::{self as cancel, ReturnEvidence},
    money::Cents,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const PAYMENT_PLUGIN: &str = "APP_COMMAND_DENIED: payment_plugin";
const TABLES: &[&str] = &[
    "cash_drawer_sessions",
    "driver_earnings",
    "orders",
    "order_payments",
    "parity_sync_queue",
    "payment_adjustments",
    "recovery_action_log",
    "staff_order_cash_returns",
    "sync_queue",
];

pub(super) fn handles(c: &Command) -> bool {
    input(c)["operation"] == "order.cancel" && input(c)["args"]["tender"].is_string()
}

pub(super) fn opening_scope(scope: &guards::Scope) -> OpeningScope {
    OpeningScope {
        organization_id: scope.organization_id.clone(),
        branch_id: scope.branch_id.clone(),
        terminal_id: scope.terminal_id.clone(),
    }
}

fn request_id(c: &Command) -> String {
    let step = input(c);
    format!(
        "support:{}:{}:{}",
        step["task_id"].as_str().unwrap_or_default(),
        step["plan_revision"],
        step["step_index"],
    )
}

fn channel(c: &Command) -> Result<&'static str, String> {
    match input(c)["args"]["tender"].as_str() {
        Some("cash") => Ok("cash_drawer"),
        Some("card") => Ok("bank"),
        _ => Err(EFFECT.into()),
    }
}

pub(super) fn owner_error(error: String) -> String {
    match error.as_str() {
        "ORIGINAL_PROVIDER_RETURN_REQUIRED"
        | "PLATFORM_SETTLEMENT_NOT_REVERSIBLE"
        | "PLATFORM_ORDER_RETURN_REQUIRED" => PAYMENT_PLUGIN.into(),
        "CANCELLATION_PAYMENT_CHANGED" | "CANCELLATION_REQUEST_CONFLICT" => EFFECT.into(),
        // The money is there, but the till cannot prove it yet: try again once it has synced.
        "ORIGINAL_RECEIPT_CHECK_UNAVAILABLE"
        | "PAYMENT_CONNECTION_STATUS_UNAVAILABLE"
        | "PAYMENT_SYNC_REQUIRED" => NOT_PROVEN.into(),
        _ if error.starts_with("APP_COMMAND_") || error == "QUERY_TIMEOUT" => error,
        _ => UNSUPPORTED.into(),
    }
}

pub(super) fn resolve(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
) -> Result<Order, String> {
    Order::resolve(
        conn,
        scope,
        input(c)["args"]["order_id"].as_str().ok_or(NOT_PROVEN)?,
    )
}

pub(super) fn guard_order(
    conn: &Connection,
    scope: &guards::Scope,
    order: &Order,
) -> Result<(), String> {
    order.require_internal()?;
    require_fiscal_inactive(&scope.branch_id)?;
    order.require_no_conflict(conn, scope)?;
    order.require_open_day_and_no_table(conn, scope)?;
    order.require_no_fiscal_evidence(conn, scope)?;
    order.require_no_held_edit(conn, scope)?;
    if order.checkout_busy(conn, scope)?
        || matches!(
            checkout_drafts::support_slot(conn, scope).map_err(|_| BUSY)?["state"].as_str(),
            Some("active" | "unknown")
        )
    {
        return Err(BUSY.into());
    }
    crate::edit_settlement_recovery::require_original_financial_attempt(conn, &order.id, None)
        .map_err(|_| NOT_PROVEN)?;
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE supabase_id=?1 AND id<>?1)
          OR EXISTS(SELECT 1 FROM order_payments WHERE order_id=?2 AND order_id<>?1)",
            params![order.id, order.remote],
            |r| r.get::<_, bool>(0),
        )
        .map_err(guards::error)?
    {
        return Err(NOT_PROVEN.into());
    }
    if !order.claims_paid(conn)? {
        return Err(EFFECT.into());
    }
    if gift_evidence(conn, scope, order)? {
        return Err(UNSUPPORTED.into());
    }
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ecr_transactions WHERE order_id IN (?1,?2,?3)
         AND COALESCE(NULLIF(LOWER(TRIM(transaction_type)),''),'sale')='sale')",
            params![order.id, order.remote, order.request],
            |r| r.get::<_, bool>(0),
        )
        .map_err(guards::error)?
    {
        return Err(PAYMENT_PLUGIN.into());
    }
    if crate::sync_queue::enqueue_needs_queue_maintenance(conn).map_err(guards::error)? {
        return Err(EFFECT.into());
    }
    Ok(())
}

pub(super) fn require_drawer(
    conn: &Connection,
    scope: &guards::Scope,
    drawer: &str,
    shift: &str,
    currency: &str,
) -> Result<(), String> {
    let drawers: (u64, u64) = conn.query_row(
                "SELECT count(*), COALESCE(SUM(d.id=?3 AND d.staff_shift_id=?4
                     AND d.currency=?5 AND s.currency=?5),0)
                 FROM cash_drawer_sessions d JOIN staff_shifts s ON s.id=d.staff_shift_id
                 WHERE d.branch_id=?1 AND d.terminal_id=?2 AND d.closed_at IS NULL
                   AND s.branch_id=?1 AND s.terminal_id=?2 AND s.status='active' AND s.check_out_time IS NULL",
                params![scope.branch_id, scope.terminal_id, drawer, shift, currency],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).map_err(guards::error)?;
    if drawers != (1, 1) {
        return Err(UNSUPPORTED.into());
    }
    Ok(())
}

pub(super) fn require_card_mark(scope: &guards::Scope, legs: &Value) -> Result<(), String> {
    if legs
        .as_array()
        .ok_or(EFFECT)?
        .iter()
        .any(|leg| leg["tender_from"] == "card" || leg["tender_to"] == "card")
        && device_admission::manual_card_mark(&opening_scope(scope)) != Some(true)
    {
        return Err(PAYMENT_PLUGIN.into());
    }
    Ok(())
}

fn leg(
    direction: &str,
    payment: &Value,
    amount: &Value,
    currency: &Value,
    tender: &Value,
) -> Value {
    let id = payment.as_str().unwrap_or_default();
    json!({"leg_id":format!("{direction}:{id}"),"direction":direction,"payment_ref":payment,
        "amount_minor":amount,"currency":currency,"tender_from":tender})
}

fn legs(c: &Command, plan: &Value) -> Result<Value, String> {
    let mut result = Vec::new();
    for payment in plan["payments"].as_array().ok_or(EFFECT)? {
        let cents = payment["amountCents"].as_i64().ok_or(EFFECT)?;
        if Cents::round_half_even(Cents::new(cents).to_f64_dp2()).as_i64() != cents {
            return Err(UNSUPPORTED.into());
        }
        result.push(leg(
            "refund",
            &payment["paymentId"],
            &payment["amountCents"],
            &plan["currency"],
            &input(c)["args"]["tender"],
        ));
    }
    for handback in plan["cashReturns"].as_array().ok_or(EFFECT)? {
        let mut movement = leg(
            "move",
            &handback["paymentId"],
            &handback["amount_cents"],
            &handback["currency"],
            &json!("staff_cash"),
        );
        movement["tender_to"] = json!("cash");
        result.push(movement);
    }
    if result.is_empty()
        || !result
            .iter()
            .all(|leg| delivery::valid_schema(schema("AppCommandMoneyLegSchema"), leg, 0))
        || !super::money_legs_fit("order.cancel", &input(c)["args"], &result)
    {
        return Err(EFFECT.into());
    }
    Ok(Value::Array(result))
}

/// Only this module constructs the authority. Preview authority is tied to
/// the disposable transaction and can never be used for a live run.
pub(crate) struct PaidCancelApproval<'a> {
    conn: &'a Connection,
    scope: &'a guards::Scope,
    command: &'a Command,
    order: &'a str,
    rehearsal: Option<&'a Rehearsal<'a>>,
}

impl PaidCancelApproval<'_> {
    pub(crate) fn actor(&self) -> String {
        support_actor(self.command)
    }

    pub(crate) fn require_target(
        &self,
        conn: &Connection,
        payload: &Value,
    ) -> Result<OpeningScope, String> {
        if !std::ptr::eq(self.conn, conn)
            || conn.is_autocommit()
            || identity::local(conn)? != *self.scope
            || !handles(self.command)
            || !match input(self.command)["mode"].as_str() {
                Some("preview") => self.rehearsal.is_some_and(|sandbox| sandbox.owns(conn)),
                Some("run") => self.rehearsal.is_none(),
                _ => false,
            }
            || payload["orderId"] != self.order
            || payload["returnChannel"] != channel(self.command)?
            || payload["requestId"] != request_id(self.command)
            || payload["reason"] != self.command.payload["reason"]
        {
            return Err(EFFECT.into());
        }
        Ok(opening_scope(self.scope))
    }
}

pub(super) struct PaidCancelProof {
    order: Order,
    generation: Value,
    digest: String,
    effect: Value,
    evidence: ReturnEvidence,
}

impl PaidCancelProof {
    fn apply_owner<'a>(
        &'a self,
        conn: &'a Connection,
        scope: &'a guards::Scope,
        c: &'a Command,
        rehearsal: Option<&'a Rehearsal<'a>>,
    ) -> Result<(), String> {
        let approval = PaidCancelApproval {
            conn,
            scope,
            command: c,
            order: &self.order.id,
            rehearsal,
        };
        let result = cancel::commit_for_support(
            conn,
            &json!({"orderId":self.order.id,
            "requestId":request_id(c),"reason":c.payload["reason"],"returnChannel":channel(c)?,
            "generation":self.generation}),
            &self.evidence,
            &approval,
        )
        .map_err(owner_error)?;
        if result["duplicate"] == true {
            return Err("OUTCOME_UNKNOWN".into());
        }
        Ok(())
    }
}

impl MutationProof for PaidCancelProof {
    /// This owner always needs the evidence that `preflight_fiscal` read first.
    fn read(conn: &Connection, scope: &guards::Scope, c: &Command) -> Result<Self, String> {
        Self::read_owner(conn, scope, c, None)
    }

    fn read_owner(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        evidence: Option<&ReturnEvidence>,
    ) -> Result<Self, String> {
        let order = resolve(conn, scope, c)?;
        guard_order(conn, scope, &order)?;
        let evidence = evidence.ok_or(NOT_PROVEN)?;
        let mut statement = conn
            .prepare(
                "SELECT id,remote_payment_id,method,payment_origin
             FROM order_payments WHERE order_id=?1 ORDER BY id",
            )
            .map_err(guards::error)?;
        let receipts = statement
            .query_map([&order.id], |r| {
                Ok(json!([
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?
                ]))
            })
            .map_err(guards::error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(guards::error)?;
        for receipt in &receipts {
            if crate::payments::payment_is_platform_settlement(
                conn,
                receipt[0].as_str().ok_or(EFFECT)?,
            )
            .map_err(owner_error)?
            {
                return Err(PAYMENT_PLUGIN.into());
            }
        }
        let opening = opening_scope(scope);
        let plan = cancel::prepare_for_support(conn, &order.id, evidence, &opening)
            .map_err(owner_error)?;
        let receiver = cancel::cancellation_receiver(conn, &opening, channel(c)?, &plan)
            .map_err(owner_error)?;
        let on_terminal: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id=?1 AND staff_id=?2 AND branch_id=?3 AND terminal_id=?4)",
            params![receiver.shift_id, receiver.cashier_id, scope.branch_id, scope.terminal_id],
            |r| r.get(0),
        ).map_err(guards::error)?;
        if !on_terminal {
            return Err(UNSUPPORTED.into());
        }
        if let Some(drawer) = &receiver.drawer {
            require_drawer(conn, scope, drawer, &receiver.shift_id, &receiver.currency)?;
        }
        let legs = legs(c, &plan)?;
        require_card_mark(scope, &legs)?;
        let drawer =
            receiver
                .drawer
                .as_ref()
                .map(|id| {
                    conn.query_row(
            "SELECT json_array(id,staff_shift_id,cashier_id,branch_id,terminal_id,currency,
                        closed_at)
             FROM cash_drawer_sessions WHERE id=?1", [id], |r| r.get::<_, String>(0),
        )
                })
                .transpose()
                .map_err(guards::error)?;
        let attribution = crate::order_ownership::load_order_attribution_snapshot(conn, &order.id)
            .map_err(owner_error)?;
        let mut earnings = conn
            .prepare(
                "SELECT json_array(id,driver_id,staff_shift_id,settled,is_transferred,
            currency,cash_collected_cents,cash_to_return_cents,card_amount_cents)
            FROM driver_earnings WHERE order_id=?1 ORDER BY id",
            )
            .map_err(guards::error)?;
        let earnings = earnings
            .query_map([&order.id], |r| r.get::<_, String>(0))
            .map_err(guards::error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(guards::error)?;
        // No sync stamps or running drawer totals: the till keeps syncing and selling
        // between the preview and the run.
        let digest = confirmed_hash::hash(&json!([
            order.id,
            order.remote,
            order.status,
            order.total,
            order.created_at,
            plan,
            receipts,
            receiver.shift_id,
            receiver.cashier_id,
            receiver.currency,
            drawer,
            legs,
            earnings,
            attribution.shift_id,
            attribution.staff_id,
            attribution.driver_id,
            attribution.recorded_cash_collected,
            attribution.recorded_card_amount
        ]));
        Ok(Self {
            order,
            generation: plan["generation"].clone(),
            digest,
            effect: json!({"money_legs":legs,"writes":[]}),
            evidence: evidence.clone(),
        })
    }

    fn reread(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<Self, String> {
        Self::read_owner(conn, scope, c, Some(&self.evidence))
    }

    fn checkout_request(&self) -> Option<&str> {
        self.order.request.as_deref()
    }
    fn digest(&self) -> String {
        self.digest.clone()
    }
    fn effect(&self) -> Value {
        self.effect.clone()
    }
    fn owner_tables(&self) -> Option<&'static [&'static str]> {
        Some(TABLES)
    }
    fn set_owner_writes(&mut self, writes: Value) {
        self.effect["writes"] = writes;
    }
    fn targets(&self, _: &Command) -> Value {
        json!({"order_id":self.order.id})
    }
    fn verification(&self, _: &guards::Scope, _: i64) -> Value {
        json!({"payment_state":"paid","audit_ref":self.digest})
    }

    fn rehearse(
        &self,
        scratch: &Rehearsal<'_>,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(), String> {
        self.apply_owner(scratch.connection(), scope, c, Some(scratch))
    }

    fn mutate(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        _: i64,
        _: &SupportPermit,
    ) -> Result<(), String> {
        self.apply_owner(conn, scope, c, None)
    }
}

enum Evidence {
    Absent,
    Applied,
    Unknown,
}

fn readback(
    conn: &Connection,
    scope: &guards::Scope,
    order: &Order,
    c: &Command,
    exact_actor: bool,
) -> Result<Evidence, String> {
    let key = request_id(c);
    let audit_id = format!("manual-cancel:{key}");
    let prefix = format!("{audit_id}:");
    let staffless: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT CASE WHEN actor_staff_id IS NULL AND actor_staff_name IS NULL AND
                    order_id=?2 AND action_id=?3 AND success=1 THEN payload_json END,
                COALESCE(shift_id,'') FROM recovery_action_log WHERE id=?1",
            params![audit_id, order.id, cancel::ACTION],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(guards::error)?;
    let mut refunds = conn
        .prepare(
            "SELECT payment_id,amount_cents,idempotency_key,
          order_id=?2 AND refund_method=?3 AND adjustment_type='refund' AND staff_id IS NULL
         FROM payment_adjustments WHERE substr(idempotency_key,1,length(?1))=?1",
        )
        .map_err(guards::error)?;
    let refunds = refunds
        .query_map(
            params![prefix, order.id, input(c)["args"]["tender"].as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<bool>>(3)?,
                ))
            },
        )
        .map_err(guards::error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(guards::error)?;
    let mut returns = conn.prepare(
        "SELECT payment_id,amount_cents,currency,actor_staff_id,receiving_cashier_shift_id,
                order_id=?2 AND organization_id=?3 AND branch_id=?4 AND terminal_id=?5 AND reason=?6,
                source_staff_id,source_staff_shift_id,source_role,receiving_drawer_id,idempotency_key
         FROM staff_order_cash_returns WHERE cancellation_event_id=?1 OR substr(idempotency_key,1,length(?7))=?7"
    ).map_err(guards::error)?;
    let returns = returns
        .query_map(
            params![
                key,
                order.id,
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id,
                c.payload["reason"].as_str().map(str::trim),
                format!("{prefix}cash-return:")
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, bool>(5)?,
                    json!([
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?
                    ]),
                    r.get::<_, String>(9)?,
                    r.get::<_, String>(10)?,
                ))
            },
        )
        .map_err(guards::error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(guards::error)?;
    let Some((raw, cashier_shift)) = staffless else {
        return Ok(if refunds.is_empty() && returns.is_empty() {
            Evidence::Absent
        } else {
            Evidence::Unknown
        });
    };
    let Some(audit) = raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) else {
        return Ok(Evidence::Unknown);
    };
    let expected_actor = support_actor(c);
    let actor = audit["actor"].as_str().unwrap_or_default();
    if (if exact_actor {
        actor != expected_actor
    } else {
        !actor.starts_with(&format!("support:{}:", c.session_id))
    }) || audit["organizationId"] != scope.organization_id
        || audit["branchId"] != scope.branch_id
        || audit["terminalId"] != scope.terminal_id
        || audit["orderId"] != order.id
        || audit["actorStaffId"] != Value::Null
        || audit["authorizingStaffId"] != Value::Null
        || audit["returnChannel"] != channel(c)?
        || audit["reason"].as_str() != c.payload["reason"].as_str().map(str::trim)
        || audit["staffShiftId"] != cashier_shift
        || cashier_shift.is_empty()
    {
        return Ok(Evidence::Unknown);
    }
    let mut actual = Vec::new();
    for (payment, cents, key, matches) in refunds {
        if matches != Some(true) || key != format!("{prefix}{payment}") {
            return Ok(Evidence::Unknown);
        }
        actual.push(leg(
            "refund",
            &json!(payment),
            &json!(cents),
            &audit["plan"]["currency"],
            &input(c)["args"]["tender"],
        ));
    }
    for (payment, cents, currency, saved_actor, shift, matches, source, drawer, key) in returns {
        let source_is_proven = audit["plan"]["cashReturns"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["paymentId"] == payment
                    && source
                        == json!([
                            row["source_staff_id"],
                            row["source_staff_shift_id"],
                            row["source_role"]
                        ])
            })
        });
        if !matches
            || saved_actor != actor
            || shift != cashier_shift
            || !source_is_proven
            || audit["receivingDrawerId"] != drawer
            || key != format!("{prefix}cash-return:{payment}")
        {
            return Ok(Evidence::Unknown);
        }
        let mut movement = leg(
            "move",
            &json!(payment),
            &json!(cents),
            &json!(currency),
            &json!("staff_cash"),
        );
        movement["tender_to"] = json!("cash");
        actual.push(movement);
    }
    let actual = super::canonical_set(&Value::Array(actual), "leg_id");
    if actual.is_none()
        || actual != super::canonical_set(&input(c)["money_legs"], "leg_id")
        || actual != super::canonical_set(&legs(c, &audit["plan"])?, "leg_id")
    {
        return Ok(Evidence::Unknown);
    }
    Ok(Evidence::Applied)
}

pub(super) fn already_recorded(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
) -> Result<bool, String> {
    Ok(!matches!(
        readback(conn, scope, &resolve(conn, scope, c)?, c, false)?,
        Evidence::Absent
    ))
}

pub(super) fn replay(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
    at: i64,
) -> Result<Option<Value>, String> {
    let order = resolve(conn, scope, c)?;
    Ok(match readback(conn, scope, &order, c, false)? {
        Evidence::Absent => None,
        Evidence::Applied => Some(applied(c, input(c)["money_legs"].clone(), json!([]), at)),
        Evidence::Unknown => Some(unknown(c, at)),
    })
}

fn applied(c: &Command, legs: Value, writes: Value, at: i64) -> Value {
    let mut result = outcome(c, "done", json!({"money_legs":legs,"writes":writes}), at);
    result["verification"] = json!({"application":"applied","payment_state":"paid","audit_ref":format!("manual-cancel:{}",request_id(c))});
    result
}

pub(super) fn observe(conn: &Connection, c: &Command, intent: &Value, at: i64) -> Option<Value> {
    let scope: guards::Scope = serde_json::from_value(intent["scope"].clone()).ok()?;
    if identity::local(conn).ok()? != scope || intent["approval_id"] != support_actor(c) {
        return None;
    }
    let order = resolve(conn, &scope, c).ok()?;
    if intent["order_id"] != order.id {
        return None;
    }
    let mut result = match readback(conn, &scope, &order, c, true) {
        Ok(Evidence::Applied) => applied(
            c,
            intent["effect"]["money_legs"].clone(),
            intent["effect"]["writes"].clone(),
            at,
        ),
        Ok(Evidence::Absent) => result_for_error(c, NOT_PROVEN, at)?,
        _ => unknown(c, at),
    };
    result["snapshot_ref"] = intent["snapshot_id"].clone();
    Some(result)
}
