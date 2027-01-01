//! Rehearsal and durable readback shared by the named business owners.
use super::{
    canonical_set, confirmed_hash, contracts::Command, critical_op::SupportPermit, empty_effect,
    guards, identity, input, money_legs_fit, orders::Order, outcome, owner::Rehearsal,
    require_fiscal_inactive, result_for_error, support_actor, unknown, MutationProof, BUSY, EFFECT,
    NOT_PROVEN,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub(super) const NAMED_ONLY: &str = "APP_COMMAND_DENIED: named_operation_only";

pub(crate) struct BusinessApproval<'a> {
    conn: &'a Connection,
    operation: &'static str,
    actor: String,
}

impl BusinessApproval<'_> {
    pub(crate) fn actor(&self, conn: &Connection, operation: &str) -> Result<&str, String> {
        if !std::ptr::eq(conn, self.conn) || conn.is_autocommit() || operation != self.operation {
            return Err(EFFECT.into());
        }
        Ok(&self.actor)
    }
}

pub(super) trait BusinessOwner: Sized {
    const NAME: &'static str;
    const TABLES: &'static [&'static str];
    const ENTITY_TYPE: &'static str = "order";
    const UPDATES_ONLY: &'static [&'static str] = &[];
    type Plan;

    fn collections_shift(_plan: &Self::Plan) -> Option<&str> {
        None
    }

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Self::Plan, Value, Option<String>), String>;
    fn apply(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        plan: &Self::Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String>;
    fn apply_with_preview(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        plan: &Self::Plan,
        approval: &BusinessApproval<'_>,
        _preview: &Value,
    ) -> Result<(Value, Value), String> {
        Self::apply(conn, scope, c, plan, approval)
    }
    fn did_not_apply(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        intent: &Value,
    ) -> bool {
        Self::prepare(conn, scope, c).is_ok_and(|(target, _, evidence, _)| {
            intent["preimage_sha256"] == confirmed_hash::hash(&evidence)
                && intent["target"] == target
        })
    }
    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        target: &str,
        evidence: &Value,
    ) -> Result<bool, String>;
    /// The part of the owner's result the digest binds. The audit keeps all of it.
    fn bound(evidence: &Value) -> Value {
        evidence.clone()
    }
    fn sync_verification(_conn: &Connection, _c: &Command) -> Result<Option<&'static str>, String> {
        Ok(None)
    }
    fn notify(_app: &tauri::AppHandle, _target: &str, _evidence: &Value) {}
    fn notify_from_audit(
        app: &tauri::AppHandle,
        _conn: &Connection,
        target: &str,
        evidence: &Value,
    ) {
        Self::notify(app, target, evidence);
    }
}

pub(super) fn is_named(c: &Command) -> bool {
    matches!(
        input(c)["operation"].as_str(),
        Some(
            "payment.record"
                | "order.set_driver"
                | "order.set_status"
                | "expense.record"
                | "menu.set_available"
                | "shift.close"
                | "shift.open"
                | "order.create"
        )
    )
}

pub(super) fn step_key(c: &Command) -> String {
    let step = input(c);
    confirmed_hash::hash(&json!([
        step["task_id"],
        step["plan_revision"],
        step["step_index"]
    ]))
}

pub(super) fn derived_id(operation: &str, scope: &guards::Scope, c: &Command) -> String {
    let step = input(c);
    let name = json!([
        format!("the-small:{operation}"),
        scope.organization_id,
        scope.branch_id,
        scope.terminal_id,
        step["task_id"],
        step["plan_revision"],
        step["step_index"]
    ]);
    // UUIDv5 uses SHA-1 by definition. The ring backend is already shipped.
    let mut hash = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(uuid::Uuid::NAMESPACE_URL.as_bytes());
    hash.update(name.to_string().as_bytes());
    let digest = hash.finish();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn audit_id(c: &Command) -> String {
    format!("support-business:{}", step_key(c))
}

pub(super) fn scope_value(scope: &guards::Scope) -> Value {
    json!({"organization_id": scope.organization_id, "branch_id": scope.branch_id,
        "terminal_id": scope.terminal_id})
}

pub(super) fn args(c: &Command) -> &Value {
    &input(c)["args"]
}

pub(super) fn checkout(conn: &Connection, scope: &guards::Scope) -> Result<(), String> {
    if !matches!(
        crate::checkout_drafts::support_slot(conn, scope).map_err(|_| BUSY)?["state"].as_str(),
        Some("empty" | "parked")
    ) {
        return Err(BUSY.into());
    }
    Ok(())
}

pub(super) fn resolve_order(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
) -> Result<Order, String> {
    Order::resolve(conn, scope, args(c)["order_id"].as_str().ok_or(EFFECT)?)
}

pub(super) fn guarded_order(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
) -> Result<Order, String> {
    let order = resolve_order(conn, scope, c)?;
    order.require_internal()?;
    order.require_open_day_and_no_table(conn, scope)?;
    order.require_no_conflict(conn, scope)?;
    order.require_no_held_edit(conn, scope)?;
    if order.checkout_busy(conn, scope)? {
        return Err(BUSY.into());
    }
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE supabase_id=?1 AND id<>?1)
             OR EXISTS(SELECT 1 FROM order_payments WHERE order_id=?2 AND order_id<>?1)
             OR EXISTS(SELECT 1 FROM payment_adjustments WHERE order_id=?2 AND order_id<>?1)",
            params![order.id, order.remote],
            |r| r.get::<_, bool>(0),
        )
        .map_err(guards::error)?
    {
        return Err(NOT_PROVEN.into());
    }
    Ok(order)
}

pub(super) fn evidence_rows(
    conn: &Connection,
    sql: &str,
    bindings: impl rusqlite::Params,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn.prepare(sql).map_err(guards::error)?;
    let rows = stmt
        .query_map(bindings, |r| r.get::<_, String>(0))
        .map_err(guards::error)?;
    rows.map(|row| {
        serde_json::from_str(&row.map_err(guards::error)?).map_err(|_| NOT_PROVEN.into())
    })
    .collect()
}

/// What the founder's yes depends on. The sync stamps (`updated_at`, sync state) and
/// the drawer's running totals change by themselves between preview and run, so
/// they stay out: the till's own sync must not refuse an approved command.
pub(super) fn order_evidence(conn: &Connection, id: &str) -> Result<Value, String> {
    let header = evidence_rows(conn,
        "SELECT json_array(id,supabase_id,branch_id,terminal_id,status,payment_status,
           total_amount,total_amount_cents,currency,staff_shift_id,staff_id,
           driver_id,driver_name,order_type,ghost_metadata,created_at,cancellation_reason,updated_by)
         FROM orders WHERE id=?1", [id])?;
    let ledger = evidence_rows(
        conn,
        "SELECT json_array(id,method,amount,amount_cents,currency,status,staff_shift_id,staff_id,
           payment_origin,idempotency_key,transaction_ref,metadata,tip_amount_cents)
         FROM order_payments WHERE order_id=?1 ORDER BY id",
        [id],
    )?;
    let returns = evidence_rows(
        conn,
        "SELECT json_array(id,payment_id,adjustment_type,amount,amount_cents,refund_method,
           idempotency_key,staff_id) FROM payment_adjustments WHERE order_id=?1 ORDER BY id",
        [id],
    )?;
    Ok(json!([header, ledger, returns]))
}

pub(super) fn drawer_evidence(conn: &Connection, shift: &str) -> Result<Vec<Value>, String> {
    evidence_rows(
        conn,
        "SELECT json_array(s.id,s.staff_id,s.branch_id,s.terminal_id,s.currency,s.status,
              s.check_in_time,s.check_out_time,d.id,d.cashier_id,d.currency,d.opened_at,d.closed_at)
         FROM staff_shifts s LEFT JOIN cash_drawer_sessions d ON d.staff_shift_id=s.id
         WHERE s.id=?1",
        [shift],
    )
}

pub(super) fn owner_refusal(error: String) -> String {
    if error.starts_with("APP_COMMAND_") || error == "QUERY_TIMEOUT" {
        error
    } else {
        NOT_PROVEN.into()
    }
}

fn read_audit(conn: &Connection, c: &Command) -> Result<Option<Value>, String> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT CASE WHEN action_id=?2 AND success=1 AND actor_staff_id IS NULL
                 AND actor_staff_name IS NULL THEN payload_json END
         FROM recovery_action_log WHERE id=?1",
            params![
                audit_id(c),
                format!("support.{}", input(c)["operation"].as_str().ok_or(EFFECT)?)
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(guards::error)?;
    raw.map(|raw| serde_json::from_str(&raw.ok_or(EFFECT)?).map_err(|_| EFFECT.into()))
        .transpose()
}

pub(super) fn has_audit(conn: &Connection, c: &Command) -> Result<bool, String> {
    Ok(read_audit(conn, c)?.is_some())
}

fn custody(legs: &Value) -> &'static str {
    if legs.as_array().is_some_and(Vec::is_empty) {
        "unchanged"
    } else {
        "moved"
    }
}

pub(super) struct BusinessProof<O: BusinessOwner> {
    target: String,
    request: Option<String>,
    plan: O::Plan,
    before: String,
    digest: String,
    effect: Value,
    verification: Value,
    unit_readiness: Option<crate::unit_shift_readiness::UnitReadinessOutcome>,
}

impl<O: BusinessOwner> BusinessProof<O> {
    fn apply_owner(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(), String> {
        let approval = BusinessApproval {
            conn,
            operation: O::NAME,
            actor: support_actor(c),
        };
        approval.actor(conn, O::NAME)?;
        let (legs, evidence) =
            O::apply_with_preview(conn, scope, c, &self.plan, &approval, &self.verification)?;
        if canonical_set(&legs, "leg_id").is_none()
            || !legs.as_array().is_some_and(|rows| {
                money_legs_fit(O::NAME, args(c), rows)
                    && rows.iter().all(|leg| {
                        super::delivery::valid_schema(
                            super::schema("AppCommandMoneyLegSchema"),
                            leg,
                            0,
                        )
                    })
            })
        {
            return Err(EFFECT.into());
        }
        let digest = confirmed_hash::hash(&json!([self.before, legs, O::bound(&evidence)]));
        let payload = json!({
            "actor":approval.actor,"scope":scope_value(scope),"args":args(c),"target":self.target,
            "legs":legs,"evidence":evidence,"before":self.before,"digest":digest,
            "reason":c.payload["reason"],
        });
        let order_id = (O::ENTITY_TYPE == "order").then_some(self.target.as_str());
        if let Some(order_id) = order_id {
            let updated = conn.execute(
                "UPDATE orders SET updated_by=?1 WHERE id=?2 AND organization_id=?3 AND branch_id=?4",
                params![approval.actor, order_id, scope.organization_id, scope.branch_id],
            ).map_err(guards::error)?;
            let actor: Option<String> = conn
                .query_row(
                    "SELECT updated_by FROM orders WHERE id=?1",
                    [order_id],
                    |r| r.get(0),
                )
                .map_err(guards::error)?;
            if updated != 1 || actor.as_deref() != Some(approval.actor.as_str()) {
                return Err(EFFECT.into());
            }
        }
        conn.execute(
            "INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,
                 order_id,success,payload_json) VALUES (?1,?2,'SUPPORT_APP_COMMAND',?3,?4,?5,1,?6)",
            params![
                audit_id(c),
                format!("support.{}", O::NAME),
                O::ENTITY_TYPE,
                self.target,
                order_id,
                payload.to_string()
            ],
        )
        .map_err(guards::error)?;
        Ok(())
    }
}

impl<O: BusinessOwner> MutationProof for BusinessProof<O> {
    fn read(conn: &Connection, scope: &guards::Scope, c: &Command) -> Result<Self, String> {
        if read_audit(conn, c)?.is_some() {
            return Err(EFFECT.into());
        }
        if O::NAME == "order.create" {
            super::create_order::require_supported_terminal(conn)?;
        }
        if !matches!(
            O::NAME,
            "order.set_status" | "menu.set_available" | "shift.close" | "shift.open"
        ) {
            require_fiscal_inactive(&scope.branch_id)?;
        }
        checkout(conn, scope)?;
        if crate::sync_queue::enqueue_needs_queue_maintenance(conn).map_err(guards::error)? {
            return Err(NOT_PROVEN.into());
        }
        let (target, plan, evidence, request) = O::prepare(conn, scope, c)?;
        Ok(Self {
            target,
            request,
            plan,
            before: confirmed_hash::hash(&evidence),
            digest: String::new(),
            effect: empty_effect(),
            verification: Value::Null,
            unit_readiness: None,
        })
    }

    fn reread(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<Self, String> {
        let mut current = Self::read(conn, scope, c)?;
        if current.before != self.before || current.target != self.target {
            return Err(EFFECT.into());
        }
        current.digest.clone_from(&self.digest);
        current.effect.clone_from(&self.effect);
        current.verification.clone_from(&self.verification);
        current.set_unit_readiness(conn, scope, c, self.unit_readiness.as_ref())?;
        Ok(current)
    }

    fn set_unit_readiness(
        &mut self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        readiness: Option<&crate::unit_shift_readiness::UnitReadinessOutcome>,
    ) -> Result<(), String> {
        if O::NAME == "shift.close" {
            super::shift_close::check_readiness(conn, scope, c, readiness)?;
            self.unit_readiness = readiness.cloned();
        }
        Ok(())
    }

    fn owner_tables(&self) -> Option<&'static [&'static str]> {
        Some(O::TABLES)
    }
    fn owner_write_rules(&self) -> super::owner::WriteRules<'_> {
        (
            O::UPDATES_ONLY,
            NAMED_ONLY,
            O::collections_shift(&self.plan),
        )
    }
    fn set_owner_writes(&mut self, writes: Value) {
        self.effect["writes"] = writes;
    }

    fn adopt_owner_preview(&mut self, effect: &Value, verification: &Value) -> Result<(), String> {
        self.digest = verification["audit_ref"].as_str().ok_or(EFFECT)?.to_owned();
        self.effect.clone_from(effect);
        self.verification.clone_from(verification);
        Ok(())
    }
    fn capture_owner_result(&mut self, conn: &Connection, c: &Command) -> Result<(), String> {
        let audit = read_audit(conn, c)?.ok_or(EFFECT)?;
        self.digest = audit["digest"].as_str().ok_or(EFFECT)?.to_owned();
        self.effect["money_legs"] = audit["legs"].clone();
        if matches!(O::NAME, "shift.close" | "shift.open") {
            self.verification["shift"] = audit["evidence"]["shift"].clone();
        }
        if O::NAME == "order.create" {
            self.verification["order"] = audit["evidence"]["order"].clone();
        }
        Ok(())
    }

    fn rehearse(
        &self,
        scratch: &Rehearsal<'_>,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(), String> {
        self.apply_owner(scratch.connection(), scope, c)
    }
    fn mutate(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        _: i64,
        _: &SupportPermit,
    ) -> Result<(), String> {
        self.apply_owner(conn, scope, c)
    }

    fn checkout_request(&self) -> Option<&str> {
        self.request.as_deref()
    }
    fn digest(&self) -> String {
        self.digest.clone()
    }
    fn effect(&self) -> Value {
        self.effect.clone()
    }
    fn targets(&self, _: &Command) -> Value {
        json!({"target":self.target,"preimage_sha256":self.before})
    }
    fn verification(&self, _: &guards::Scope, _: i64) -> Value {
        let mut proof = json!({"audit_ref":self.digest});
        if matches!(O::NAME, "order.set_driver" | "shift.close" | "shift.open") {
            proof["cash_custody"] = json!(custody(&self.effect["money_legs"]));
        }
        if matches!(O::NAME, "shift.close" | "shift.open") {
            proof["shift"] = self.verification["shift"].clone();
        }
        if O::NAME == "order.create" {
            proof["order"] = self.verification["order"].clone();
            proof["payment_state"] = json!("unpaid");
            proof["sync"] = json!("pending");
        }
        proof
    }
}

fn read_applied<O: BusinessOwner>(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
    exact_actor: bool,
) -> Result<Option<Value>, String> {
    let Some(audit) = read_audit(conn, c)? else {
        return Ok(None);
    };
    let actor = audit["actor"].as_str().ok_or(EFFECT)?;
    if (if exact_actor {
        actor != support_actor(c)
    } else {
        !actor.starts_with(&format!("support:{}:", c.session_id))
    }) || audit["scope"] != scope_value(scope)
        || &audit["args"] != args(c)
        || (O::NAME != "order.create" && audit["reason"] != c.payload["reason"])
        || (matches!(O::NAME, "order.create" | "shift.open")
            && audit["digest"]
                != confirmed_hash::hash(&json!([
                    audit["before"],
                    audit["legs"],
                    O::bound(&audit["evidence"]),
                ])))
        || canonical_set(&audit["legs"], "leg_id")
            != canonical_set(input(c).get("money_legs").unwrap_or(&json!([])), "leg_id")
        || !O::applied(
            conn,
            scope,
            c,
            audit["target"].as_str().ok_or(EFFECT)?,
            &audit["evidence"],
        )?
    {
        return Err(EFFECT.into());
    }
    Ok(Some(audit))
}

fn done<O: BusinessOwner>(
    conn: &Connection,
    c: &Command,
    audit: &Value,
    writes: &Value,
    at: i64,
) -> Result<Value, String> {
    let mut data = outcome(
        c,
        "done",
        json!({"money_legs":audit["legs"],"writes":writes}),
        at,
    );
    data["verification"] = json!({"application":"applied","audit_ref":audit["digest"]});
    if matches!(O::NAME, "order.set_driver" | "shift.close" | "shift.open") {
        data["verification"]["cash_custody"] = json!(custody(&audit["legs"]));
    }
    if matches!(O::NAME, "shift.close" | "shift.open") {
        data["verification"]["shift"] = audit["evidence"]["shift"].clone();
    }
    if O::NAME == "order.create" {
        let order = &audit["evidence"]["order"];
        if !super::create_order::order_matches(args(c), order) {
            return Err(EFFECT.into());
        }
        data["verification"]["order"] = order.clone();
        data["verification"]["payment_state"] = json!("unpaid");
        data["verification"]["sync"] = json!("pending");
    }
    if let Some(sync) = O::sync_verification(conn, c)? {
        data["verification"]["sync"] = json!(sync);
    }
    Ok(data)
}

pub(super) fn replay<O: BusinessOwner>(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
    at: i64,
) -> Result<Option<Value>, String> {
    read_applied::<O>(conn, scope, c, false)?
        .map(|audit| done::<O>(conn, c, &audit, &json!([]), at))
        .transpose()
}

pub(super) fn observe<O: BusinessOwner>(
    conn: &Connection,
    c: &Command,
    intent: &Value,
    at: i64,
) -> Option<Value> {
    let scope: guards::Scope = serde_json::from_value(intent["scope"].clone()).ok()?;
    if identity::local(conn).ok()? != scope || intent["approval_id"] != support_actor(c) {
        return None;
    }
    let mut data = match read_applied::<O>(conn, &scope, c, true) {
        Ok(Some(audit))
            if audit["target"] == intent["target"]
                && audit["before"] == intent["preimage_sha256"]
                && audit["digest"] == intent["proof_sha256"] =>
        {
            done::<O>(conn, c, &audit, &intent["effect"]["writes"], at)
                .unwrap_or_else(|_| unknown(c, at))
        }
        Ok(None) if O::did_not_apply(conn, &scope, c, intent) => {
            result_for_error(c, NOT_PROVEN, at)?
        }
        _ => unknown(c, at),
    };
    data["snapshot_ref"] = intent["snapshot_id"].clone();
    Some(data)
}

pub(super) fn notify<O: BusinessOwner>(
    app: &tauri::AppHandle,
    live: &std::path::Path,
    c: &Command,
) {
    if let Ok(conn) = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    {
        if let Ok(Some(audit)) = read_audit(&conn, c) {
            if let Some(target) = audit["target"].as_str() {
                O::notify_from_audit(app, &conn, target, &audit["evidence"]);
            }
        }
    }
    if O::ENTITY_TYPE == "shift" {
        return;
    }
    if O::ENTITY_TYPE != "menu" {
        crate::order_notice_recovery::notify_queue_changed();
    }
    crate::sync::wake_support_owner_sync();
}

pub(super) fn order_events(event: &Value) {
    let _ = crate::main_thread::emit("order_status_updated", event.clone());
    let _ = crate::main_thread::emit("order_realtime_update", event.clone());
}
