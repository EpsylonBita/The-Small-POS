//! Windows owners for the first app-command slice.
use super::{
    clock, confirmed, confirmed_hash, contracts, critical_op, delivery, guards, identity,
    session::Runtime, snapshot,
};
use crate::edit_settlement_recovery as edits;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager};

// Shipped on. The capability still reaches the server only for a session that
// pins consent 1.2, which a store can accept only after the founder publishes
// that text in the super-admin console (see `advertise_for_session`).
const APP_COMMANDS_ADVERTISED: bool = true;
pub(super) const CAPABILITY: &str = "support.app-commands.v1";
#[path = "app_command_money.rs"]
mod money;
#[path = "app_command_orders.rs"]
mod orders;
pub(crate) use money::SupportPaymentApproval;

pub(crate) use orders::{
    admit_dispatch as admit_print_dispatch, DispatchGuard as PrintDispatchGuard,
};

const DENIED: &str = "APP_COMMAND_DENIED";
const NOT_PROVEN: &str = "APP_COMMAND_NOT_APPLIED_UNPROVEN";
const NOT_APPROVED: &str = "APP_COMMAND_TASK_NOT_APPROVED";
const EFFECT: &str = "APP_COMMAND_EFFECT_MISMATCH";
const UNSUPPORTED: &str = "APP_COMMAND_UNSUPPORTED_ON_PLATFORM";
const BUSY: &str = "APP_COMMAND_STAFF_BUSY";
const INTENT: &str = "confirmed_app_command_intent";
const REFRESH: &str = "support-checkout-refresh";

#[cfg(test)]
thread_local! {
    /// Test-only override of the shipped flag, for the calling thread only.
    static ADVERTISE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}
pub(super) fn advertised() -> bool {
    #[cfg(test)]
    if let Some(forced) = ADVERTISE.get() {
        return forced;
    }
    APP_COMMANDS_ADVERTISED
}

/// Whether the session ack names `support.app-commands.v1`: the till ships the
/// capability, the session already advertises founder-confirmed commands, and
/// the session is pinned to the app-command consent (1.2).
pub(super) fn advertise_for_session(
    store: &Connection,
    session_id: &str,
    capabilities: &[String],
) -> Result<bool, String> {
    if !advertised()
        || !capabilities
            .iter()
            .any(|cap| cap == super::confirmed::CAPABILITY)
    {
        return Ok(false);
    }
    store
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM support_confirmed_sessions WHERE session_id=? AND consent_version=?)",
            params![session_id, consent_version()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| "INTERNAL_ERROR".into())
}

fn manifest() -> &'static Value {
    &contracts::shared().other["app_commands"]
}
fn schema(name: &str) -> &'static Value {
    &contracts::shared().other["schemas"][name]
}
pub(super) fn consent_version() -> &'static str {
    manifest()["consent_version"]
        .as_str()
        .expect("embedded app consent")
}
pub(super) fn action_id() -> &'static str {
    manifest()["action_id"]
        .as_str()
        .expect("embedded app action")
}
pub(super) fn handles(c: &contracts::Command) -> bool {
    c.kind == confirmed::KIND
        && c.payload["step"] == "action"
        && c.payload["action"]["action_id"] == manifest()["action_id"]
}
fn input(c: &contracts::Command) -> &Value {
    &c.payload["action"]["inputs"]
}
fn denial_reason(c: &contracts::Command) -> Option<&'static str> {
    if input(c)["operation"] == "order.cancel"
        && input(c)["money_legs"]
            .as_array()
            .is_some_and(|legs| !legs.is_empty())
    {
        return Some("paid_order");
    }
    let name = input(c)["args"]["command"].as_str()?;
    let inventory = &manifest()["inventory"]["windows"];
    if inventory["platform"] != "windows" {
        return None;
    }
    inventory["commands"]
        .as_array()?
        .iter()
        .find(|row| row["command"] == name && row["effect_class"] == "denied")?["denied_reason"]
        .as_str()
}
pub(super) fn validate(c: &contracts::Command, _now: Option<i64>) -> Result<(), &'static str> {
    let step = input(c);
    if c.payload["action"]["version"] != 1
        || !delivery::valid_schema(schema("AppCommandInputSchema"), step, 0)
    {
        return Err("INVALID_INPUT");
    }
    let operation = step["operation"].as_str().ok_or("INVALID_INPUT")?;
    let descriptor = &manifest()["registry"][operation];
    if !descriptor["platforms"]
        .as_array()
        .is_some_and(|a| a.iter().any(|p| p == "windows"))
    {
        return Err(UNSUPPORTED);
    }
    let args = &step["args"];
    if !delivery::valid_schema(&descriptor["args"], args, 0) {
        return Err("INVALID_INPUT");
    }
    if operation == "desktop.invoke" {
        if denial_reason(c).is_some() {
            return Err("APP_COMMAND_DENIED");
        }
        let inventory = &manifest()["inventory"]["windows"];
        if inventory["platform"] != "windows"
            || !inventory["commands"]
                .as_array()
                .is_some_and(|a| a.iter().any(|e| e["command"] == args["command"]))
        {
            return Err("APP_COMMAND_UNCLASSIFIED");
        }
        return Err(UNSUPPORTED);
    }
    if !matches!(
        operation,
        "held_edit.inspect"
            | "held_edit.close"
            | "checkout.inspect"
            | "checkout.refresh"
            | "order.cancel"
            | "receipt.reprint"
            | "order.refund"
            | "payment.change_method"
    ) {
        return Err(UNSUPPORTED);
    }
    let expected_class = match operation {
        "held_edit.close" => "privileged_recovery",
        "checkout.refresh" => "ui",
        "order.cancel" | "order.refund" | "payment.change_method" => "money",
        "receipt.reprint" => "write",
        _ => "read",
    };
    if descriptor["effect_class"] != expected_class
        || (step["mode"] == "preview" && descriptor["preview"] != true)
        || step.get("fiscal").is_some()
    {
        return Err(EFFECT);
    }
    match (operation, step["mode"].as_str(), step.get("money_legs")) {
        ("order.cancel", Some("run"), Some(Value::Array(legs))) => {
            if !legs.is_empty() {
                return Err(DENIED);
            }
        }
        ("order.refund" | "payment.change_method", Some("run"), Some(Value::Array(legs)))
            if legs.len() == 1 => {}
        ("order.cancel" | "order.refund" | "payment.change_method", Some("run"), _)
        | (_, _, Some(_)) => return Err(EFFECT),
        _ => {}
    }
    if operation == "held_edit.close" {
        if args["decision"] != "close_without_money" {
            return Err(UNSUPPORTED);
        }
        if args["order_id"].is_null() && args["event_id"].is_null() {
            return Err("INVALID_INPUT");
        }
    }
    let needs_approval = matches!(
        operation,
        "held_edit.close" | "order.cancel" | "order.refund" | "payment.change_method"
    );
    if descriptor["needs_support_approval"] != needs_approval {
        return Err(UNSUPPORTED);
    }
    // Founder-conversation commands carry no approver artifact: the server
    // admits a run only for the founder-approved plan step, after a fresh
    // preview when the operation requires one.
    if c.approval.is_some() {
        return Err("INVALID_INPUT");
    }
    Ok(())
}

fn outcome(c: &contracts::Command, status: &str, effect: Value, now: i64) -> Value {
    json!({"status":status,"operation":input(c)["operation"],"effect":effect,"observed_at":clock::iso(now)})
}
fn empty_effect() -> Value {
    json!({"money_legs":[],"writes":[]})
}

pub(super) fn result_for_error(c: &contracts::Command, code: &str, now: i64) -> Option<Value> {
    if !handles(c)
        || !delivery::valid_schema(
            schema("AppCommandOperationSchema"),
            &input(c)["operation"],
            0,
        )
    {
        return None;
    }
    let explicit_denial = code.strip_prefix("APP_COMMAND_DENIED: ");
    let code = match code {
        "PREEMPTED_BY_CRITICAL_OPERATION"
        | "deferred_critical_operation"
        | "NOTICE_DATABASE_BUSY" => BUSY,
        "PAYLOAD_DRIFT" => EFFECT,
        "APP_COMMAND_DENIED: live_plugin"
        | "APP_COMMAND_DENIED: z"
        | "APP_COMMAND_DENIED: fiscal_document"
        | "APP_COMMAND_DENIED: paid_order"
        | "APP_COMMAND_DENIED: approver_session"
        | "APP_COMMAND_DENIED: payment_plugin" => DENIED,
        code => code,
    };
    if !delivery::valid_schema(schema("AppCommandErrorCodeSchema"), &json!(code), 0) {
        return None;
    }
    let mut value = outcome(c, "refused", empty_effect(), now);
    value["refusal_code"] = json!(code);
    if code == DENIED {
        value["denied_reason"] = json!(explicit_denial.or_else(|| denial_reason(c))?);
    }
    Some(value)
}

#[derive(Debug, PartialEq, Eq)]
struct Attempt {
    order: String,
    event: String,
    state: String,
    action: String,
    refusal: Option<String>,
    cents: Option<u64>,
    currency: Option<String>,
    rowid: i64,
    expected_version: Option<i64>,
    expected_local_version: Option<i64>,
    created_at: String,
    proven: bool,
}

impl Attempt {
    fn observation(&self, scope: &guards::Scope, now: i64) -> Value {
        let mut result = json!({"scope":{"organization_id":scope.organization_id,"branch_id":scope.branch_id,
            "terminal_id":scope.terminal_id},"order_id":self.order,"event_id":self.event,
            "state":self.state,"action_kind":self.action,"observed_at":clock::iso(now),
            "application":if self.proven {"not_applied"}else{"unknown"}});
        if let Some(refusal) = self.refusal.as_ref() {
            result["refusal_code"] = json!(refusal);
        }
        if let Some((amount, currency)) = self.cents.zip(self.currency.as_ref()) {
            result["money"] = json!({"amount_minor":amount,"currency":currency});
        }
        result
    }

    fn proof(&self) -> Value {
        json!([
            self.order,
            self.event,
            self.state,
            self.action,
            self.refusal,
            self.cents,
            self.currency,
            self.rowid,
            self.expected_version,
            self.expected_local_version,
            self.created_at,
            self.proven
        ])
    }
}

fn table(conn: &Connection, name: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
    .map_err(guards::error)
}

/// Read a closed projection. Journals may contain names, notes and full
/// tender data. SQLite extracts only the fields needed to explain a hold.
fn attempts(
    conn: &Connection,
    scope: &guards::Scope,
    order: Option<&str>,
    event: Option<&str>,
    limit: u64,
) -> Result<Vec<Attempt>, String> {
    if !table(conn, "edit_settlement_attempts_v1")? {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare(
        "SELECT e.order_id,e.client_event_id,e.state,
                CASE WHEN json_valid(e.request_json) THEN json_extract(e.request_json,'$.action.type') END,
                CASE WHEN json_valid(e.response_json) THEN json_extract(e.response_json,'$.error') END,
                CASE WHEN json_valid(e.request_json) THEN
                    (SELECT json_group_array(CASE WHEN leg.type='object'
                         AND json_type(leg.value,'$.amount') IN ('real','integer')
                         THEN json_extract(leg.value,'$.amount') END)
                     FROM json_each(e.request_json, CASE json_extract(e.request_json,'$.action.type')
                       WHEN 'refund' THEN '$.action.refunds' ELSE '$.action.payments' END) leg)
                END, o.currency,e.rowid,e.created_at,
                json_valid(e.request_json) AND (e.response_json IS NULL OR json_valid(e.response_json)),
                CASE WHEN json_valid(e.request_json) THEN
                  CAST(COALESCE(json_extract(e.request_json,'$.expected_version'),
                                json_extract(e.request_json,'$.expectedVersion')) AS INTEGER) END,
                CASE WHEN json_valid(e.request_json) THEN
                  CAST(COALESCE(json_extract(e.request_json,'$.expected_local_version'),
                                json_extract(e.request_json,'$.expectedLocalVersion')) AS INTEGER) END
         FROM edit_settlement_attempts_v1 e LEFT JOIN orders o ON o.id=e.order_id
          AND o.organization_id=e.organization_id AND o.branch_id=e.branch_id
         WHERE e.organization_id=?1 AND e.branch_id=?2 AND e.terminal_id=?3
          AND (?4 IS NULL OR e.order_id=?4 OR o.supabase_id=?4 OR o.order_number=?4 OR o.display_order_number=?4)
          AND (?5 IS NULL OR e.client_event_id=?5)
          AND e.state IN ('prepared','refused')
          AND (?5 IS NOT NULL OR CASE WHEN json_valid(e.request_json)
             THEN json_extract(e.request_json,'$.action.type') IN ('collect','refund') ELSE 1 END)
         ORDER BY e.created_at,e.client_event_id LIMIT ?6"
    ).map_err(guards::error)?;
    let rows = query
        .query_map(
            params![
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id,
                order,
                event,
                limit
            ],
            |r| {
                let code = r.get::<_, Option<String>>(4)?;
                let action = match r.get::<_, Option<String>>(3)?.as_deref() {
                    Some("collect") => "collect",
                    Some("refund") => "refund",
                    Some("none") => "none",
                    Some("mark_partial") => "mark_partial",
                    _ => "unknown",
                };
                let currency = r.get::<_, Option<String>>(6)?.filter(|s| {
                    delivery::valid_schema(schema("AppCommandCurrencySchema"), &json!(s), 0)
                });
                let amounts = r.get::<_, Option<String>>(5)?;
                let cents = amounts.as_deref().and_then(|amounts| {
                    let amounts: Vec<f64> = serde_json::from_str(amounts).ok()?;
                    if amounts.is_empty() {
                        return None;
                    }
                    amounts.into_iter().try_fold(0_u64, |total, amount| {
                        if !(0.0..=90_071_992_547_409.91).contains(&amount) {
                            return None;
                        }
                        let cents = crate::money::Cents::round_half_even(amount).as_i64() as u64;
                        total
                            .checked_add(cents)
                            .filter(|n| *n <= 9_007_199_254_740_991)
                    })
                });
                Ok((
                    Attempt {
                        order: r.get(0)?,
                        event: r.get(1)?,
                        state: r.get(2)?,
                        action: action.into(),
                        refusal: code.map(|code| edits::refusal_code(&code).to_string()),
                        cents,
                        currency,
                        rowid: r.get(7)?,
                        expected_version: r.get(10)?,
                        expected_local_version: r.get(11)?,
                        created_at: r.get(8)?,
                        proven: false,
                    },
                    r.get::<_, bool>(9)?,
                ))
            },
        )
        .map_err(guards::error)?;
    let mut output = Vec::new();
    for row in rows {
        let (mut row, valid) = row.map_err(guards::error)?;
        if [&row.order, &row.event]
            .iter()
            .any(|id| id.len() > 128 || !delivery::recovery_reference(id))
        {
            return Err(NOT_PROVEN.into());
        }
        row.proven = valid
            && row.action != "unknown"
            && (!matches!(row.action.as_str(), "collect" | "refund") || row.cents.is_some())
            && edits::has_no_application_records(conn, &row.event)?;
        output.push(row);
    }
    Ok(output)
}

#[derive(PartialEq, Eq)]
struct Proof {
    selected: Vec<Attempt>,
    held: Vec<Attempt>,
}
impl Proof {
    fn read(
        conn: &Connection,
        scope: &guards::Scope,
        args: &Value,
        rows_cap: u64,
    ) -> Result<Self, String> {
        let cap = contracts::cap("confirmed", "maxRows");
        let selected = attempts(
            conn,
            scope,
            args["order_id"].as_str(),
            args["event_id"].as_str(),
            cap + 1,
        )?;
        let first = selected.first().ok_or(NOT_PROVEN)?;
        if (selected.len() as u64) * 2 > rows_cap.min(cap)
            || selected
                .iter()
                .any(|row| !row.proven || row.order != first.order)
        {
            return Err(NOT_PROVEN.into());
        }
        // Even an event-specific approval is invalidated by a newly held
        // attempt for the same order. The founder saw a different blocker set.
        let held = attempts(conn, scope, Some(&first.order), None, cap + 1)?;
        if held.len() as u64 > cap {
            return Err(NOT_PROVEN.into());
        }
        Ok(Self { selected, held })
    }

    fn digest(&self) -> String {
        confirmed_hash::hash(&json!([
            self.selected.iter().map(Attempt::proof).collect::<Vec<_>>(),
            self.held.iter().map(Attempt::proof).collect::<Vec<_>>()
        ]))
    }

    fn effect(&self) -> Value {
        json!({"money_legs":[],"writes":[
            {"table":"edit_settlement_attempts_v1","count":self.selected.len()},
            {"table":"edit_settlement_reconciliations_v1","count":self.selected.len()}]})
    }
}

trait MutationProof: Sized {
    fn read(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
    ) -> Result<Self, String>;
    fn digest(&self) -> String;
    fn effect(&self) -> Value;
    fn targets(&self, c: &contracts::Command) -> Value;
    fn verification(&self, scope: &guards::Scope, now: i64) -> Value;
    fn mutate(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        at: i64,
        writer: &critical_op::SupportPermit,
    ) -> Result<(), String>;
}

impl MutationProof for Proof {
    fn read(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
    ) -> Result<Self, String> {
        Self::read(conn, scope, &input(c)["args"], rows_cap(c))
    }

    fn digest(&self) -> String {
        self.digest()
    }
    fn effect(&self) -> Value {
        self.effect()
    }

    fn targets(&self, _: &contracts::Command) -> Value {
        json!({"order_id":self.selected[0].order,
            "event_ids":self.selected.iter().map(|attempt| &attempt.event).collect::<Vec<_>>()})
    }

    fn verification(&self, scope: &guards::Scope, now: i64) -> Value {
        json!({"application":"not_applied","audit_ref":self.digest(),
            "held_edits":self.selected.iter().map(|row| row.observation(scope, now)).collect::<Vec<_>>()})
    }

    fn mutate(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        _: i64,
        writer: &critical_op::SupportPermit,
    ) -> Result<(), String> {
        edits::begin_reconciliations(conn)?;
        let approval = json!({"approvedBy":support_actor(c),"via":"support_founder_confirmed"});
        for row in &self.selected {
            if writer.is_cancelled() {
                return Err(BUSY.into());
            }
            edits::reconcile_support_attempt(
                conn,
                scope,
                &row.order,
                &row.event,
                &row.state,
                &approval,
                c.payload["reason"].as_str().ok_or("INVALID_INPUT")?,
            )?;
        }
        Ok(())
    }
}

pub(super) fn shows_mutation_notice(c: &contracts::Command) -> bool {
    handles(c)
        && input(c)["mode"] == "run"
        && matches!(
            input(c)["operation"].as_str(),
            Some(
                "held_edit.close"
                    | "order.cancel"
                    | "receipt.reprint"
                    | "order.refund"
                    | "payment.change_method"
            )
        )
}

fn rows_cap(c: &contracts::Command) -> u64 {
    c.payload["rows_cap"]
        .as_u64()
        .unwrap_or(0)
        .min(contracts::cap("confirmed", "maxRows"))
}

fn support_actor(c: &contracts::Command) -> String {
    format!("support:{}:{}", c.session_id, c.command_id)
}

fn proof_error(c: &contracts::Command) -> &'static str {
    if input(c)["operation"] == "held_edit.close" {
        NOT_PROVEN
    } else {
        EFFECT
    }
}

fn canonical_set(value: &Value, key: &str) -> Option<Value> {
    let mut rows = value.as_array()?.clone();
    if rows.iter().any(|row| row[key].as_str().is_none()) {
        return None;
    }
    rows.sort_unstable_by(|a, b| a[key].as_str().cmp(&b[key].as_str()));
    if rows.windows(2).any(|pair| pair[0][key] == pair[1][key]) {
        return None;
    }
    Some(Value::Array(rows))
}

fn effect_hash(effect: &Value) -> Result<String, String> {
    let mut canonical = effect.clone();
    canonical["money_legs"] = canonical_set(&effect["money_legs"], "leg_id").ok_or(EFFECT)?;
    canonical["writes"] = canonical_set(&effect["writes"], "table").ok_or(EFFECT)?;
    Ok(confirmed_hash::hash(&canonical))
}

fn preview_matches(
    store: &Connection,
    c: &contracts::Command,
    proof: &impl MutationProof,
) -> Result<(), String> {
    let step = input(c);
    let held_close = step["operation"] == "held_edit.close";
    let mut candidates = store
        .prepare(
            "SELECT json_extract(result_json,'$.data.verification'),
                json_extract(result_json,'$.data.effect'),
                json_extract(envelope_json,'$.payload.action.inputs.args')
         FROM support_accepted_commands WHERE session_id=?1 AND kind=?2 AND sequence<?3
           AND finished_at IS NOT NULL AND outcome='succeeded'
           AND json_extract(result_json,'$.data.status')='previewed'
           AND json_extract(envelope_json,'$.payload.action.inputs.mode')='preview'
           AND json_extract(envelope_json,'$.payload.action.inputs.operation')=?7
           AND json_extract(envelope_json,'$.payload.action.inputs.task_id')=?4
           AND json_extract(envelope_json,'$.payload.action.inputs.plan_revision')=?5
           AND json_extract(envelope_json,'$.payload.action.inputs.step_index')=?6
         ORDER BY sequence DESC",
        )
        .map_err(guards::error)?;
    let mut rows = candidates
        .query(params![
            c.session_id,
            c.kind,
            c.sequence,
            step["task_id"].as_str(),
            step["plan_revision"].as_u64(),
            step["step_index"].as_u64(),
            step["operation"].as_str(),
        ])
        .map_err(guards::error)?;
    let mut preview = None;
    while let Some(row) = rows.next().map_err(guards::error)? {
        let args: String = row.get(2).map_err(guards::error)?;
        if serde_json::from_str::<Value>(&args).map_err(|_| EFFECT)? == step["args"] {
            let evidence: Option<String> = row.get(0).map_err(guards::error)?;
            let effect: String = row.get(1).map_err(guards::error)?;
            preview = Some((evidence.unwrap_or_default(), effect));
            break;
        }
    }
    let current = proof.effect();
    let empty_legs = json!([]);
    if canonical_set(step.get("money_legs").unwrap_or(&empty_legs), "leg_id").ok_or(EFFECT)?
        != canonical_set(&current["money_legs"], "leg_id").ok_or(EFFECT)?
        || step["fiscal"] != current["fiscal"]
    {
        return Err(EFFECT.into());
    }
    let Some((evidence, effect)) = preview else {
        return if step["operation"] == "receipt.reprint" {
            Ok(())
        } else {
            Err(NOT_APPROVED.into())
        };
    };
    let evidence: Value = serde_json::from_str(&evidence).map_err(|_| proof_error(c))?;
    if evidence["audit_ref"] != proof.digest()
        || (held_close && evidence["application"] != "not_applied")
    {
        return Err(proof_error(c).into());
    }
    let effect: Value = serde_json::from_str(&effect).map_err(|_| EFFECT)?;
    if effect_hash(&effect)? != effect_hash(&current)?
        || (step["operation"] == "order.cancel" && evidence["payment_state"] != "unpaid")
    {
        return Err(EFFECT.into());
    }
    Ok(())
}

fn intent(
    store: &Connection,
    c: &contracts::Command,
    proof: &impl MutationProof,
    snap: &snapshot::Snapshot,
    scope: &guards::Scope,
    now: i64,
) -> Result<(), String> {
    let step = input(c);
    let approval_id = support_actor(c);
    let mut details = json!({"explanation":c.payload["explanation"],"snapshot_id":snap.id,
        "approval_id":approval_id,"actor":"support","operation":step["operation"],
        "payload_sha256":c.payload_sha256,
        "task_id":step["task_id"],"plan_revision":step["plan_revision"],"step_index":step["step_index"],
        "proof_sha256":proof.digest(),"effect":proof.effect(),
        "scope":{"organization_id":scope.organization_id,"branch_id":scope.branch_id,"terminal_id":scope.terminal_id}});
    details
        .as_object_mut()
        .expect("intent object")
        .extend(proof.targets(c).as_object().expect("target object").clone());
    let tx = super::db::transaction(store).map_err(guards::error)?;
    let inserted = tx.execute(
        "INSERT INTO support_confirmed_events(session_id,command_id,event,details_json,created_at)
         SELECT ?1,?2,?3,?4,?5 WHERE NOT EXISTS(SELECT 1 FROM support_confirmed_events
          WHERE event=?3 AND (command_id=?2 OR json_extract(details_json,'$.approval_id')=?6
             OR (session_id=?1 AND json_extract(details_json,'$.task_id')=json_extract(?4,'$.task_id')
               AND json_extract(details_json,'$.plan_revision')=json_extract(?4,'$.plan_revision')
               AND json_extract(details_json,'$.step_index')=json_extract(?4,'$.step_index'))))",
        params![c.session_id,c.command_id,INTENT,details.to_string(),clock::iso(now),approval_id],
    ).map_err(guards::error)?;
    if inserted != 1 {
        return Err(NOT_APPROVED.into());
    }
    tx.commit().map_err(guards::error)
}

fn verified_close(
    conn: &Connection,
    c: &contracts::Command,
    details: &Value,
    now: i64,
) -> Option<Value> {
    let approval = format!("support:{}:{}", c.session_id, c.command_id);
    let scope = &details["scope"];
    let events = details["event_ids"].as_array()?;
    if events.is_empty() {
        return None;
    }
    for event in events {
        let confirmed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM edit_settlement_reconciliations_v1 r
                JOIN edit_settlement_attempts_v1 e USING(organization_id,branch_id,terminal_id,client_event_id,order_id)
                WHERE r.organization_id=?1 AND r.branch_id=?2 AND r.terminal_id=?3 AND r.order_id=?4
                AND r.client_event_id=?5 AND e.state='reconciled'
                AND json_extract(r.audit_json,'$.approval.approvedBy')=?6
                AND json_extract(r.audit_json,'$.approval.via')='support_founder_confirmed'
                AND json_extract(r.audit_json,'$.charged')=0
                AND json_extract(r.audit_json,'$.decision')='closed_without_money'
                AND json_extract(e.response_json,'$.reconciliation')=json(r.audit_json))",
            params![scope["organization_id"].as_str()?,scope["branch_id"].as_str()?,scope["terminal_id"].as_str()?,
                details["order_id"].as_str()?,event.as_str()?,approval], |row| row.get(0),
        ).ok()?;
        if !confirmed {
            return None;
        }
    }
    let mut result = outcome(c, "done", details["effect"].clone(), now);
    result["snapshot_ref"] = details["snapshot_id"].clone();
    result["verification"] =
        json!({"application":"not_applied","audit_ref":c.command_id,"sync":"not_applicable"});
    Some(result)
}

fn read_intent(store: &Connection, c: &contracts::Command) -> Option<(Value, i64)> {
    let (raw, at): (String, String) = store
        .query_row(
            "SELECT e.details_json,e.created_at FROM support_confirmed_events e
          JOIN support_accepted_commands a USING(session_id,command_id)
          WHERE e.session_id=?1 AND e.command_id=?2 AND e.event=?3 AND a.payload_sha256=?4",
            params![c.session_id, c.command_id, INTENT, c.payload_sha256],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()?;
    Some((serde_json::from_str(&raw).ok()?, clock::parse(&at).ok()?))
}

fn verified(conn: &Connection, c: &contracts::Command, details: &Value, at: i64) -> Option<Value> {
    match input(c)["operation"].as_str()? {
        "held_edit.close" => verified_close(conn, c, details, at).or_else(|| {
            let scope: guards::Scope = serde_json::from_value(details["scope"].clone()).ok()?;
            if identity::local(conn).ok()? != scope {
                return None;
            }
            let current = Proof::read(conn, &scope, &input(c)["args"], rows_cap(c)).ok()?;
            if details["proof_sha256"] != current.digest() {
                return None;
            }
            let mut result = result_for_error(c, NOT_PROVEN, at)?;
            result["snapshot_ref"] = details["snapshot_id"].clone();
            Some(result)
        }),
        "order.cancel" | "receipt.reprint" => orders::observe(conn, c, details, at),
        "order.refund" | "payment.change_method" => money::observe(conn, c, details, at),
        _ => None,
    }
}

pub(super) fn recover(store: &Connection, live: &Path, c: &contracts::Command) -> Option<Value> {
    if !shows_mutation_notice(c) {
        return None;
    }
    let (intent, at) = read_intent(store, c)?;
    // Held-edit intents written by earlier releases have no operation or payload field.
    if input(c)["operation"] != "held_edit.close"
        && (intent["operation"] != input(c)["operation"]
            || intent["payload_sha256"] != c.payload_sha256)
    {
        return None;
    }
    let conn =
        Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.execute_batch("BEGIN").ok()?;
    verified(&conn, c, &intent, at)
}

pub(super) fn named_order_operation(c: &contracts::Command) -> bool {
    handles(c)
        && matches!(
            input(c)["operation"].as_str(),
            Some(
                "order.cancel"
                    | "receipt.reprint"
                    | "order.correct"
                    | "order.refund"
                    | "payment.change_method"
            )
        )
}

pub(super) fn is_receipt_replay(c: &contracts::Command, result: &Value) -> bool {
    handles(c)
        && input(c)["operation"] == "receipt.reprint"
        && input(c)["mode"] == "run"
        && matches!(
            result["data"]["status"].as_str(),
            Some("pending" | "unknown")
        )
}

pub(super) fn unknown(c: &contracts::Command, now: i64) -> Value {
    outcome(c, "unknown", empty_effect(), now)
}

fn apply<P: MutationProof>(
    store: &Connection,
    live: &Path,
    c: &contracts::Command,
    scope: &guards::Scope,
    proof: P,
    writer: &critical_op::SupportPermit,
    snap: &snapshot::Snapshot,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<Value, String> {
    let _binding = crate::repairs::acquire_terminal_binding_lease().map_err(|_| EFFECT)?;
    let conn = crate::order_notice_recovery::observer_connection(live, true)?;
    let writes = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let changes = writes.clone();
    conn.update_hook(Some(
        move |_: rusqlite::hooks::Action, db: &str, table: &str, _: i64| {
            *changes
                .lock()
                .expect("support write count")
                .entry((db.to_owned(), table.to_owned()))
                .or_insert(0_u64) += 1;
        },
    ));
    let (intent, at) = read_intent(store, c).ok_or("INTERNAL_ERROR")?;
    let write_result = crate::db::with_full_sync(&conn, |conn| {
        check()?;
        let tx = writer.begin_write_nowait(conn)?;
        if identity::local(&tx)? != *scope || intent["snapshot_id"] != snap.id {
            return Err(EFFECT.into());
        }
        if input(c)["operation"] == "order.refund" {
            require_fiscal_inactive(&scope.branch_id)?;
            if money::refund_replay(&tx, scope, c, at)?.is_some() {
                return Err("OUTCOME_UNKNOWN".into());
            }
        }
        let current = P::read(&tx, scope, c)?;
        if current.digest() != proof.digest() || intent["proof_sha256"] != current.digest() {
            return Err(proof_error(c).into());
        }
        let effect = current.effect();
        if effect_hash(&effect)? != effect_hash(&intent["effect"])? {
            return Err(EFFECT.into());
        }
        #[cfg(test)]
        run_before_effect();
        check()?;
        if writer.is_cancelled() {
            return Err(BUSY.into());
        }
        if fiscal_operation(c) {
            require_fiscal_inactive(&scope.branch_id)?;
        }
        let before = tx.total_changes();
        current.mutate(&tx, scope, c, at, writer)?;
        let (expected, count) = expected_writes(&effect)?;
        let actual = writes.lock().map_err(|_| "INTERNAL_ERROR")?;
        if actual
            .keys()
            .any(|(_, table)| table == "cash_drawer_sessions")
            && input(c)["operation"] == "order.cancel"
        {
            return Err("APP_COMMAND_DENIED: paid_order".into());
        }
        if *actual != expected
            || tx.total_changes().saturating_sub(before) != count
            || count > rows_cap(c)
            || !verified(&tx, c, &intent, at)
                .is_some_and(|result| matches!(result["status"].as_str(), Some("done" | "pending")))
        {
            return Err(EFFECT.into());
        }
        drop(actual);
        check()?;
        if writer.is_cancelled() {
            return Err(BUSY.into());
        }
        if fiscal_operation(c) {
            require_fiscal_inactive(&scope.branch_id)?;
        }
        tx.commit().map_err(|_| "OUTCOME_UNKNOWN".into())
    });
    if writer.is_cancelled() {
        match &write_result {
            Err(code) if code != "OUTCOME_UNKNOWN" => return Err(BUSY.into()),
            Err(_)
                if recover(store, live, c).is_some_and(|result| result["status"] == "refused") =>
            {
                return Err(BUSY.into());
            }
            _ => {}
        }
    }
    write_result?;
    recover(store, live, c).ok_or_else(|| "OUTCOME_UNKNOWN".into())
}

fn expected_writes(
    effect: &Value,
) -> Result<(std::collections::BTreeMap<(String, String), u64>, u64), String> {
    let mut tables = std::collections::BTreeMap::new();
    let mut count = 0;
    for row in effect["writes"].as_array().ok_or(EFFECT)? {
        let rows = row["count"].as_u64().ok_or(EFFECT)?;
        tables.insert(
            (
                "main".to_owned(),
                row["table"].as_str().ok_or(EFFECT)?.to_owned(),
            ),
            rows,
        );
        count += rows;
    }
    Ok((tables, count))
}

/// Who owns the slot, never cart contents. The durable slot also says whether
/// a paid-order edit is held and whether the checkout already sent its payment;
/// a renderer acknowledgement carries only the generation and state it shows.
fn checkout_value(slot: &Value) -> Value {
    let mut value = json!({"generation":slot["generation"],"state":slot["state"]});
    for key in ["held_edit", "checkout_pending"] {
        if let Some(flag) = slot[key].as_bool() {
            value[key] = json!(flag);
        }
    }
    value
}

struct RefreshRequest {
    expected: Value,
    read: bool,
    reply: std::sync::mpsc::SyncSender<Value>,
}

fn refresh_requests() -> &'static std::sync::Mutex<std::collections::HashMap<String, RefreshRequest>>
{
    static REQUESTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, RefreshRequest>>,
    > = std::sync::OnceLock::new();
    REQUESTS.get_or_init(Default::default)
}

pub(crate) fn renderer_read_admitted(id: &str, generation: &Value) -> bool {
    !critical_op::global().active()
        && refresh_requests().lock().is_ok_and(|requests| {
            requests
                .get(id)
                .is_some_and(|request| request.expected["generation"] == *generation)
        })
}

pub(crate) fn renderer_did_read(id: &str) -> Result<(), String> {
    let mut requests = refresh_requests()
        .lock()
        .map_err(|_| "CHECKOUT_DRAFT_CHANGED")?;
    let request = requests.get_mut(id).ok_or("CHECKOUT_DRAFT_CHANGED")?;
    if critical_op::global().active() {
        return Err("CHECKOUT_DRAFT_CHANGED".into());
    }
    request.read = true;
    Ok(())
}

pub(crate) fn renderer_ack(value: &Value) -> Result<Value, String> {
    let id = value["requestId"]
        .as_str()
        .ok_or("CHECKOUT_DRAFT_CHANGED")?;
    let requests = refresh_requests()
        .lock()
        .map_err(|_| "CHECKOUT_DRAFT_CHANGED")?;
    let request = requests.get(id).ok_or("CHECKOUT_DRAFT_CHANGED")?;
    if critical_op::global().active() || !request.read || &request.expected != value {
        return Err("CHECKOUT_DRAFT_CHANGED".into());
    }
    request
        .reply
        .try_send(value.clone())
        .map_err(|_| "CHECKOUT_DRAFT_CHANGED")?;
    Ok(json!({"success":true}))
}

fn acknowledge(
    scope: &guards::Scope,
    slot: &Value,
    check: &dyn Fn() -> Result<(), String>,
) -> Option<Value> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let expected =
        json!({"requestId":request_id,"generation":slot["generation"],"state":slot["state"]});
    refresh_requests().lock().ok()?.insert(
        request_id.clone(),
        RefreshRequest {
            expected,
            read: false,
            reply: send,
        },
    );
    let request = json!({"requestId":request_id,"generation":slot["generation"],"state":slot["state"],
        "expiresAt":chrono::Utc::now().timestamp_millis()+2000,
        "scope":{"organizationId":scope.organization_id,"branchId":scope.branch_id,"terminalId":scope.terminal_id}});
    let deadline = Instant::now() + Duration::from_secs(2);
    let result = if check().is_ok()
        && crate::main_thread::run(move |app| {
            if let Some(webview) = app.get_webview("main") {
                let _ = webview.emit_to(tauri::EventTarget::webview("main"), REFRESH, request);
            }
        })
        .is_ok()
    {
        loop {
            if check().is_err() || Instant::now() >= deadline {
                break None;
            }
            match receive.recv_timeout(Duration::from_millis(10)) {
                Ok(value) => break Some(value),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break None,
            }
        }
    } else {
        None
    };
    refresh_requests().lock().ok()?.remove(&request_id);
    result
}

fn refresh_result(c: &contracts::Command, slot: &Value, ack: Option<Value>, now: i64) -> Value {
    let effect = json!({"money_legs":[],"writes":[],"ui":{"action":"checkout_refresh","generation":slot["generation"]}});
    let mut data = outcome(
        c,
        if ack.is_some() { "done" } else { "unknown" },
        effect,
        now,
    );
    if let Some(ack) = ack {
        data["verification"] = json!({"checkout":checkout_value(&ack),"sync":"not_applicable"});
    }
    data
}

fn fiscal_operation(c: &contracts::Command) -> bool {
    handles(c)
        && matches!(
            input(c)["operation"].as_str(),
            Some("order.cancel" | "order.refund" | "payment.change_method")
        )
}

fn require_fiscal_inactive(branch: &str) -> Result<(), String> {
    if crate::fiscal::active_cache::try_fresh_verdict(branch)
        == crate::fiscal::active_cache::CacheVerdict::Inactive
    {
        Ok(())
    } else {
        Err(orders::FISCAL.into())
    }
}

async fn check_fiscal_refresh(
    branch: &str,
    refresh: impl std::future::Future<Output = bool>,
) -> Result<(), String> {
    use crate::fiscal::active_cache::{verdict, CacheVerdict::Inactive};
    if verdict(branch) == Inactive {
        return Ok(());
    }
    let confirmed_inactive = refresh.await;
    let observed = verdict(branch);
    if confirmed_inactive && observed == Inactive {
        Ok(())
    } else {
        Err(orders::FISCAL.into())
    }
}

pub(super) async fn preflight_fiscal(
    app: &tauri::AppHandle,
    rt: &Runtime,
    c: &contracts::Command,
) -> Result<Option<(guards::Scope, critical_op::ProcessCancelGuard)>, String> {
    if !fiscal_operation(c) {
        return Ok(None);
    }
    validate(c, None)?;
    let gate = critical_op::global();
    let handoff = gate.register_process_cancel(|| {})?;
    if gate.active() {
        return Err(BUSY.into());
    }
    confirmed::current(app, rt, c)?;
    let scope = {
        let live = &app.state::<crate::db::DbState>().db_path;
        let conn = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        identity::observed_session(&conn, live, &c.session_id)?
    };
    // This future is polled only when the scoped cache has no fresh inactive answer.
    let branch = scope.branch_id.as_str();
    let refresh = check_fiscal_refresh(
        branch,
        crate::fiscal::status::refresh_confirms_inactive_for_branch(branch),
    )
    .await;
    if handoff.is_cancelled() || gate.active() {
        return Err(BUSY.into());
    }
    refresh?;
    Ok(Some((scope, handoff)))
}

/// The store and branch ids are UUIDs; the terminal id is the till's own reference
/// (`terminal-…`, `GEMX-…`), never a UUID, as in the shared `AppCommandTerminalIdSchema`.
/// Acceptance F2, 10/12/2026: a UUID rule on the terminal id refused every app command
/// on every real till.
pub(super) fn scope_fits(scope: &guards::Scope) -> bool {
    let terminal = scope.terminal_id.as_bytes();
    uuid::Uuid::parse_str(&scope.organization_id).is_ok()
        && uuid::Uuid::parse_str(&scope.branch_id).is_ok()
        && (1..=128).contains(&terminal.len())
        && terminal[0].is_ascii_alphanumeric()
        && terminal
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

pub(super) fn run(
    app: &tauri::AppHandle,
    rt: &Runtime,
    store: &Connection,
    c: &contracts::Command,
    fiscal: Option<(guards::Scope, critical_op::ProcessCancelGuard)>,
) -> Result<Value, String> {
    let result = execute(app, rt, store, c, fiscal);
    let now = chrono::Utc::now().timestamp_millis();
    result.or_else(|error| {
        if error == "OUTCOME_UNKNOWN" {
            return Ok(
                recover(store, &app.state::<crate::db::DbState>().db_path, c)
                    .unwrap_or_else(|| unknown(c, now)),
            );
        }
        result_for_error(c, &error, now).ok_or(error)
    })
}

fn execute(
    app: &tauri::AppHandle,
    rt: &Runtime,
    store: &Connection,
    c: &contracts::Command,
    fiscal: Option<(guards::Scope, critical_op::ProcessCancelGuard)>,
) -> Result<Value, String> {
    let gate = critical_op::global();
    let handoff = gate
        .register_process_cancel(|| {})
        .map_err(str::to_string)?;
    confirmed::current(app, rt, c)?;
    let (now, expires) = {
        let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
        let session = core.session.as_ref().ok_or("SESSION_ENDED")?;
        let now = core.now();
        validate(c, Some(now))?;
        // Expiry: the command's own TTL and the session cap. The server
        // admits a run only within ten minutes of its preview.
        let expires =
            clock::parse(&c.expires_at)?.min(clock::parse(&session.admission.max_expires_at)?);
        (now, expires)
    };
    let deadline =
        Instant::now() + Duration::from_millis(expires.saturating_sub(now).max(0) as u64);
    let check = || -> Result<(), String> {
        if handoff.is_cancelled()
            || gate.active()
            || fiscal
                .as_ref()
                .is_some_and(|(_, guard)| guard.is_cancelled())
        {
            return Err(BUSY.into());
        }
        if Instant::now() >= deadline {
            return Err("COMMAND_EXPIRED".into());
        }
        Ok(())
    };
    let live = app.state::<crate::db::DbState>().db_path.clone();
    let reader = gate
        .try_begin_support(false, None)
        .map_err(str::to_string)?;
    let read_watch = confirmed::watch_authority(app, c, reader.cancelled.clone())?;
    let check_read = || {
        check()?;
        if reader.is_cancelled() {
            return Err(BUSY.into());
        }
        Ok(())
    };
    let conn =
        super::replica::read_connection(&live, &reader, Instant::now() + Duration::from_secs(2))?;
    if shows_mutation_notice(c)
        || matches!(
            input(c)["operation"].as_str(),
            Some("order.cancel" | "receipt.reprint" | "order.refund" | "payment.change_method")
        )
    {
        // Keep the scope, header, ledgers and closure evidence in one read snapshot.
        conn.execute_batch("BEGIN").map_err(guards::error)?;
    }
    let scope = identity::observed_session(&conn, &live, &c.session_id)?;
    if fiscal_operation(c) && fiscal.as_ref().is_none_or(|(checked, _)| checked != &scope) {
        return Err(orders::FISCAL.into());
    }
    if !scope_fits(&scope) {
        return Err(EFFECT.into());
    }
    let step = input(c);
    let args = &step["args"];
    let preview = step["mode"] == "preview";
    let status = if preview { "previewed" } else { "done" };
    check_read()?;
    match step["operation"].as_str() {
        Some("held_edit.inspect") => {
            let limit = args["limit"]
                .as_u64()
                .unwrap_or(contracts::cap("confirmed", "maxRows"));
            let held = attempts(
                &conn,
                &scope,
                args["order_id"].as_str(),
                args["event_id"].as_str(),
                limit,
            )?;
            check_read()?;
            let mut data = outcome(c, status, empty_effect(), now);
            data["verification"] = json!({"held_edits":held.iter().map(|row|row.observation(&scope,now)).collect::<Vec<_>>()});
            Ok(data)
        }
        Some("held_edit.close" | "order.cancel" | "receipt.reprint") => {
            if step["operation"] == "held_edit.close" {
                execute_mutation::<Proof>(
                    app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline,
                    &check,
                )
            } else {
                execute_mutation::<orders::OrderProof>(
                    app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline,
                    &check,
                )
            }
        }
        Some("order.refund" | "payment.change_method") => execute_mutation::<money::MoneyProof>(
            app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline, &check,
        ),
        Some("checkout.inspect" | "checkout.refresh") => {
            let slot = crate::checkout_drafts::support_slot(&conn, &scope)?;
            if args["generation"]
                .as_u64()
                .is_some_and(|g| slot["generation"] != g)
            {
                return Err(EFFECT.into());
            }
            check_read()?;
            if step["operation"] == "checkout.inspect" || preview {
                let mut data = outcome(c, status, empty_effect(), now);
                if step["operation"] == "checkout.refresh" {
                    data["effect"]["ui"] =
                        json!({"action":"checkout_refresh","generation":slot["generation"]});
                }
                data["verification"] = json!({"checkout":checkout_value(&slot)});
                return Ok(data);
            }
            drop(conn);
            let mut ack = acknowledge(&scope, &slot, &check_read);
            if ack.is_some() {
                let read = super::replica::read_connection(
                    &live,
                    &reader,
                    Instant::now() + Duration::from_millis(100),
                )
                .and_then(|conn| {
                    if identity::local(&conn)? != scope {
                        return Err(EFFECT.into());
                    }
                    crate::checkout_drafts::support_slot(&conn, &scope)
                });
                if !read.is_ok_and(|observed| observed == slot) || check_read().is_err() {
                    ack = None;
                }
            }
            Ok(refresh_result(c, &slot, ack, now))
        }
        _ => Err(UNSUPPORTED.into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_mutation<P: MutationProof>(
    app: &tauri::AppHandle,
    rt: &Runtime,
    store: &Connection,
    live: &Path,
    c: &contracts::Command,
    scope: &guards::Scope,
    conn: Connection,
    reader: critical_op::SupportPermit,
    read_watch: confirmed::AuthorityWatch,
    now: i64,
    deadline: Instant,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<Value, String> {
    let check_read = || {
        check()?;
        if reader.is_cancelled() {
            return Err(BUSY.into());
        }
        Ok(())
    };
    if input(c)["operation"] == "order.refund" {
        require_fiscal_inactive(&scope.branch_id)?;
        if let Some(replay) = money::refund_replay(&conn, scope, c, now)? {
            check_read()?;
            return Ok(replay);
        }
    }
    let proof = P::read(&conn, scope, c)?;
    check_read()?;
    if input(c)["mode"] == "preview" {
        let mut data = outcome(c, "previewed", proof.effect(), now);
        data["verification"] = proof.verification(scope, now);
        return Ok(data);
    }
    preview_matches(store, c, &proof)?;
    drop(conn);
    let snap = snapshot::take(store, live, &c.session_id, None, "pre_command", &reader)
        .map_err(|error| check_read().err().unwrap_or(error))?;
    check_read()?;
    super::confirmed_payment_receipt::wait_for_notice(c, &check_read)?;
    intent(store, c, &proof, &snap, scope, now)?;
    check_read()?;
    drop(read_watch);
    drop(reader);
    let writer = critical_op::global()
        .try_begin_support(true, None)
        .map_err(str::to_string)?;
    confirmed::current(app, rt, c)?;
    let _watch = confirmed::watch_authority(app, c, writer.cancelled.clone())?;
    let check_write = || {
        check()?;
        if writer.is_cancelled() || !rt.banner_ready.load(std::sync::atomic::Ordering::Acquire) {
            return Err(BUSY.into());
        }
        Ok(())
    };
    let result = apply(store, live, c, scope, proof, &writer, &snap, &check_write)?;
    if input(c)["operation"] == "receipt.reprint" && result["status"] == "pending" {
        orders::schedule_dispatch(app, c, scope, deadline, &check_write);
    }
    Ok(result)
}

#[cfg(test)]
thread_local! {
    static BEFORE_EFFECT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_before_effect() {
    BEFORE_EFFECT.with(|hook| {
        if let Some(callback) = hook.borrow_mut().take() {
            callback();
        }
    });
}

#[cfg(test)]
#[path = "app_command_tests.rs"]
mod tests;
