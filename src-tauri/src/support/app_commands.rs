//! Windows owners for support app commands.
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
pub(super) const CAPABILITY_V2: &str = "support.app-commands.v2";
#[path = "app_command_correction.rs"]
pub(crate) mod correction;
#[path = "app_command_owner.rs"]
mod owner;
#[path = "app_command_paid_cancel.rs"]
mod paid_cancel;
#[path = "app_command_table_cancel.rs"]
pub(crate) mod table_cancel;
pub(crate) use paid_cancel::PaidCancelApproval;
#[path = "app_command_business.rs"]
mod business;
pub(crate) use business::BusinessApproval;
#[path = "app_command_menu_availability.rs"]
mod menu_availability;
#[path = "app_command_record_expense.rs"]
mod record_expense;
#[path = "app_command_record_payment.rs"]
mod record_payment;
#[path = "app_command_set_driver.rs"]
mod set_driver;
#[path = "app_command_set_status.rs"]
mod set_status;
#[path = "app_command_shift_close.rs"]
pub(super) mod shift_close;
#[path = "app_command_shift_open.rs"]
mod shift_open;

use business::{BusinessOwner, BusinessProof};
use menu_availability::MenuAvailability;
use record_expense::RecordExpense;
use record_payment::RecordPayment;
use set_driver::SetDriver;
use set_status::SetStatus;
use shift_close::ShiftClose;
use shift_open::ShiftOpen;
#[path = "app_command_create_order.rs"]
mod create_order;
use create_order::CreateOrder;

/// Finishes the server-first steps whose answer was lost: at start and when
/// the connection returns.
pub(crate) async fn settle_open() {
    let app = crate::main_thread::shared();
    correction::settle_open(app).await;
    table_cancel::settle_open(app).await;
}

pub(super) type Preflight = (
    guards::Scope,
    critical_op::ProcessCancelGuard,
    Option<crate::manual_order_cancellation::ReturnEvidence>,
);

#[path = "app_command_park.rs"]
mod park;
#[path = "app_command_ui.rs"]
mod ui;
pub(super) use ui::{
    clear_restart_mark, observe_banner_page, pending_restart, with_current_banner_page,
};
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

/// Whether the session ack names both app-command capabilities: the till ships the
/// capability, the session already advertises founder-confirmed commands, and
/// the session is pinned to the app-command consent (1.2).
pub(super) fn advertise_for_session(
    store: &Connection,
    session_id: &str,
    capabilities: &mut Vec<String>,
) -> Result<(), String> {
    if !advertised()
        || !capabilities
            .iter()
            .any(|cap| cap == super::confirmed::CAPABILITY)
    {
        return Ok(());
    }
    let consent_pinned = store
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM support_confirmed_sessions WHERE session_id=? AND consent_version=?)",
            params![session_id, consent_version()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| "INTERNAL_ERROR")?;
    if consent_pinned {
        capabilities.extend([CAPABILITY.to_owned(), CAPABILITY_V2.to_owned()]);
    }
    Ok(())
}

fn manifest() -> &'static Value {
    &contracts::shared().other["app_commands"]
}
pub(super) fn schema(name: &str) -> &'static Value {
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
pub(super) fn committed_money_run(c: &contracts::Command, data: &Value) -> bool {
    let step = input(c);
    handles(c)
        && step["mode"] == "run"
        && data["status"] == "done"
        && step["operation"]
            .as_str()
            .is_some_and(|op| manifest()["registry"][op]["effect_class"] == "money")
}

fn input(c: &contracts::Command) -> &Value {
    &c.payload["action"]["inputs"]
}
fn denial_reason(c: &contracts::Command) -> Option<&'static str> {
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
            | "checkout.park"
            | "app.restart"
            | "ui.reload"
            | "order.correct"
            | "order.cancel"
            | "receipt.reprint"
            | "order.refund"
            | "payment.change_method"
            | "payment.record"
            | "order.set_driver"
            | "order.set_status"
            | "menu.set_available"
            | "shift.close"
            | "shift.open"
            | "order.create"
            | "expense.record"
    ) {
        return Err(UNSUPPORTED);
    }
    let expected_class = match operation {
        "held_edit.close" | "checkout.park" => "privileged_recovery",
        "checkout.refresh" | "app.restart" | "ui.reload" => "ui",
        "order.correct"
        | "order.cancel"
        | "order.refund"
        | "payment.change_method"
        | "payment.record"
        | "order.set_driver"
        | "shift.close"
        | "shift.open"
        | "expense.record" => "money",
        "receipt.reprint" | "order.set_status" | "menu.set_available" | "order.create" => "write",
        _ => "read",
    };
    if descriptor["effect_class"] != expected_class
        || (step["mode"] == "preview" && descriptor["preview"] != true)
        || step.get("fiscal").is_some()
    {
        return Err(EFFECT);
    }
    match (operation, step["mode"].as_str(), step.get("money_legs")) {
        (
            "order.correct"
            | "order.cancel"
            | "order.refund"
            | "payment.change_method"
            | "payment.record"
            | "order.set_driver"
            | "shift.close"
            | "shift.open"
            | "expense.record",
            Some("run"),
            Some(Value::Array(legs)),
        ) if money_legs_fit(operation, args, legs)
            && canonical_set(&step["money_legs"], "leg_id").is_some()
            && (!matches!(operation, "order.cancel" | "order.correct")
                || legs.is_empty() != args["tender"].is_string()) => {}
        (
            "order.correct"
            | "order.cancel"
            | "order.refund"
            | "payment.change_method"
            | "payment.record"
            | "order.set_driver"
            | "shift.close"
            | "shift.open"
            | "expense.record",
            Some("run"),
            _,
        )
        | (_, _, Some(_)) => return Err(EFFECT),
        _ => {}
    }
    if (operation == "order.create" && !create_order::valid_args(args))
        || (operation == "shift.open" && !shift_open::valid_args(args))
    {
        return Err("INVALID_INPUT");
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
        "held_edit.close"
            | "checkout.park"
            | "order.correct"
            | "order.cancel"
            | "order.refund"
            | "payment.change_method"
            | "payment.record"
            | "order.set_driver"
            | "shift.close"
            | "shift.open"
            | "order.create"
            | "expense.record"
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

fn money_legs_fit(operation: &str, args: &Value, legs: &[Value]) -> bool {
    let named = |leg: &Value, direction: &str| {
        leg["direction"] == direction
            && leg["amount_minor"].as_i64().is_some_and(|n| n > 0)
            && leg["payment_ref"]
                .as_str()
                .is_some_and(|id| leg["leg_id"] == format!("{direction}:{id}"))
    };
    let refund = |leg: &Value| {
        named(leg, "refund")
            && leg.get("tender_to").is_none()
            && leg.get("tender_from") == args.get("tender")
    };
    let collects = |leg: &Value| {
        leg["direction"] == "collect"
            && leg["amount_minor"].as_i64().is_some_and(|n| n > 0)
            && leg.get("payment_ref").is_none()
            && leg.get("tender_from").is_none()
            && leg.get("tender_to") == args.get("tender")
            && args["order_id"]
                .as_str()
                .is_some_and(|id| leg["leg_id"] == format!("collect:{id}"))
    };
    match operation {
        "order.cancel" => legs.iter().all(|leg| {
            refund(leg)
                || named(leg, "move")
                    && leg["tender_from"] == "staff_cash"
                    && leg["tender_to"] == "cash"
        }),
        "order.refund" => {
            matches!(legs, [leg] if refund(leg) && leg["payment_ref"] == args["payment_ref"]
            && leg["amount_minor"] == args["amount_minor"])
        }
        "payment.change_method" => {
            matches!(legs, [leg] if named(leg,"move") && leg["payment_ref"] == args["payment_ref"]
            && leg["tender_to"] == args["tender_to"] && leg["tender_from"] != leg["tender_to"])
        }
        "order.correct" => matches!(legs, [leg] if collects(leg)) || legs.iter().all(refund),
        "payment.record" => {
            matches!(legs, [leg] if collects(leg) && leg["amount_minor"] == args["amount_minor"])
        }
        "order.set_driver" => legs.iter().all(|leg| {
            named(leg, "move")
                && leg["tender_to"] == "staff_cash"
                && matches!(leg["tender_from"].as_str(), Some("cash" | "staff_cash"))
        }),
        "expense.record" => {
            matches!(legs, [leg] if leg["direction"] == "payout" && leg["leg_id"] == "payout:drawer"
            && leg.get("payment_ref").is_none() && leg["tender_from"] == "cash" && leg.get("tender_to").is_none()
            && leg["amount_minor"] == args["amount_minor"])
        }
        "shift.close" => shift_close::money_legs_fit(args, legs),
        "shift.open" => shift_open::money_legs_fit(args, legs),
        _ => legs.is_empty(),
    }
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
        | "APP_COMMAND_DENIED: refund_drawer_required"
        | "APP_COMMAND_DENIED: approver_session"
        | "APP_COMMAND_DENIED: payment_plugin"
        | business::NAMED_ONLY => DENIED,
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
             THEN json_extract(e.request_json,'$.action.type') IN ('collect','refund')
                  OR json_type(e.request_json,'$.support')='object' ELSE 1 END)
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
    fn read_for_execution(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        _db: &crate::db::DbState,
    ) -> Result<Self, String> {
        Self::read(conn, scope, c)
    }
    fn read_owner(
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
        _evidence: Option<&crate::manual_order_cancellation::ReturnEvidence>,
    ) -> Result<Self, String> {
        Self::read(conn, scope, c)
    }
    fn reread(
        &self,
        conn: &Connection,
        scope: &guards::Scope,
        c: &contracts::Command,
    ) -> Result<Self, String> {
        Self::read(conn, scope, c)
    }
    fn set_unit_readiness(
        &mut self,
        _: &Connection,
        _: &guards::Scope,
        _: &contracts::Command,
        _: Option<&crate::unit_shift_readiness::UnitReadinessOutcome>,
    ) -> Result<(), String> {
        Ok(())
    }
    fn owner_tables(&self) -> Option<&'static [&'static str]> {
        None
    }
    fn set_owner_writes(&mut self, _: Value) {}
    fn owner_write_rules(&self) -> owner::WriteRules<'_> {
        (&[], EFFECT, None)
    }
    fn adopt_owner_preview(&mut self, effect: &Value, _: &Value) -> Result<(), String> {
        self.set_owner_writes(effect["writes"].clone());
        Ok(())
    }
    fn capture_owner_result(
        &mut self,
        _: &Connection,
        _: &contracts::Command,
    ) -> Result<(), String> {
        Ok(())
    }
    fn rehearse(
        &self,
        _: &owner::Rehearsal<'_>,
        _: &guards::Scope,
        _: &contracts::Command,
    ) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    fn checkout_request(&self) -> Option<&str> {
        None
    }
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
        && (business::is_named(c)
            || matches!(
                input(c)["operation"].as_str(),
                Some(
                    "held_edit.close"
                        | "checkout.park"
                        | "app.restart"
                        | "ui.reload"
                        | "order.cancel"
                        | "order.correct"
                        | "receipt.reprint"
                        | "order.refund"
                        | "payment.change_method"
                )
            ))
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

fn matching_preview(
    store: &Connection,
    c: &contracts::Command,
) -> Result<Option<(String, String)>, String> {
    let step = input(c);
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
    Ok(preview)
}

fn preview_matches(
    store: &Connection,
    c: &contracts::Command,
    proof: &impl MutationProof,
) -> Result<(), String> {
    let step = input(c);
    let held_close = step["operation"] == "held_edit.close";
    let preview = matching_preview(store, c)?;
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
        || (matches!(
            step["operation"].as_str(),
            Some("order.set_driver" | "shift.close" | "shift.open")
        ) && evidence["cash_custody"]
            != if current["money_legs"].as_array().is_some_and(Vec::is_empty) {
                "unchanged"
            } else {
                "moved"
            })
    {
        return Err(proof_error(c).into());
    }
    let effect: Value = serde_json::from_str(&effect).map_err(|_| EFFECT)?;
    if effect_hash(&effect)? != effect_hash(&current)?
        || (step["operation"] == "order.cancel"
            && evidence["payment_state"]
                != if paid_cancel::handles(c) {
                    "paid"
                } else if proof.targets(c)["payment_state"] == "returned" {
                    "returned"
                } else {
                    "unpaid"
                })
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
    let mut evidence = proof.targets(c);
    evidence["proof_sha256"] = json!(proof.digest());
    evidence["effect"] = proof.effect();
    record_intent(store, c, snap, scope, now, &evidence)
}

fn record_intent(
    store: &Connection,
    c: &contracts::Command,
    snap: &snapshot::Snapshot,
    scope: &guards::Scope,
    now: i64,
    evidence: &Value,
) -> Result<(), String> {
    let step = input(c);
    let approval_id = support_actor(c);
    let mut details = json!({"explanation":c.payload["explanation"],"snapshot_id":snap.id,
        "approval_id":approval_id,"actor":"support","operation":step["operation"],
        "payload_sha256":c.payload_sha256,
        "task_id":step["task_id"],"plan_revision":step["plan_revision"],"step_index":step["step_index"],
        "scope":{"organization_id":scope.organization_id,"branch_id":scope.branch_id,"terminal_id":scope.terminal_id}});
    details.as_object_mut().expect("intent object").extend(
        evidence
            .as_object()
            .expect("intent evidence object")
            .clone(),
    );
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

pub(super) fn has_table_cancel_intent(store: &Connection, c: &contracts::Command) -> bool {
    read_intent(store, c).is_some_and(|(intent, _)| intent["table_cancel"] == true)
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
        "checkout.park" => park::observe(conn, c, details, at),
        "order.cancel" if paid_cancel::handles(c) => paid_cancel::observe(conn, c, details, at),
        "order.cancel" | "receipt.reprint" => orders::observe(conn, c, details, at),
        "order.refund" | "payment.change_method" => money::observe(conn, c, details, at),
        "payment.record" => business::observe::<RecordPayment>(conn, c, details, at),
        "order.set_driver" => business::observe::<SetDriver>(conn, c, details, at),
        "order.set_status" => business::observe::<SetStatus>(conn, c, details, at),
        "menu.set_available" => business::observe::<MenuAvailability>(conn, c, details, at),
        "expense.record" => business::observe::<RecordExpense>(conn, c, details, at),
        "shift.close" => business::observe::<ShiftClose>(conn, c, details, at),
        "shift.open" => business::observe::<ShiftOpen>(conn, c, details, at),
        "order.create" => business::observe::<CreateOrder>(conn, c, details, at),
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
    if input(c)["operation"] == "order.correct" {
        return correction::recover(live, c, &intent, at);
    }
    if intent["table_cancel"] == true {
        return table_cancel::recover(live, c, &intent, at);
    }
    if matches!(
        input(c)["operation"].as_str(),
        Some("app.restart" | "ui.reload")
    ) {
        return Some(ui::recover(
            c,
            &intent,
            chrono::Utc::now().timestamp_millis(),
        ));
    }
    if business::is_named(c) {
        let reader = critical_op::global().try_begin_support(false, None).ok()?;
        return business_readback(live, c, &intent, at, &reader);
    }
    if input(c)["operation"] == "checkout.park" {
        let observed = critical_op::global()
            .try_begin_support(false, None)
            .ok()
            .and_then(|reader| park_readback(live, c, &intent, at, &reader));
        return Some(observed.unwrap_or_else(|| park::unknown(c, &intent, at)));
    }
    let conn =
        Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.execute_batch("BEGIN").ok()?;
    verified(&conn, c, &intent, at)
}

fn business_readback(
    live: &Path,
    c: &contracts::Command,
    intent: &Value,
    at: i64,
    permit: &critical_op::SupportPermit,
) -> Option<Value> {
    let deadline = clock::monotonic_now()
        + Duration::from_millis(contracts::cap("appCommands", "ownerWriteMs"));
    let conn = super::replica::read_connection(live, permit, deadline).ok()?;
    conn.execute_batch("BEGIN").ok()?;
    verified(&conn, c, intent, at)
        .filter(|_| !permit.is_cancelled() && clock::monotonic_now() < deadline)
}

fn park_readback(
    live: &Path,
    c: &contracts::Command,
    intent: &Value,
    at: i64,
    permit: &critical_op::SupportPermit,
) -> Option<Value> {
    let conn =
        super::replica::read_connection(live, permit, Instant::now() + Duration::from_millis(100))
            .ok()?;
    conn.execute_batch("BEGIN").ok()?;
    park::observe(&conn, c, intent, at).filter(|_| !permit.is_cancelled())
}

pub(super) fn named_order_operation(c: &contracts::Command) -> bool {
    handles(c)
        && (business::is_named(c)
            || matches!(
                input(c)["operation"].as_str(),
                Some(
                    "order.cancel"
                        | "receipt.reprint"
                        | "order.correct"
                        | "order.refund"
                        | "payment.change_method"
                )
            ))
}

pub(super) fn is_owner_replay(c: &contracts::Command, result: &Value) -> bool {
    handles(c)
        && matches!(
            input(c)["operation"].as_str(),
            Some(
                "receipt.reprint" | "order.correct" | "shift.close" | "shift.open" | "order.create"
            )
        )
        && input(c)["mode"] == "run"
        && matches!(
            result["data"]["status"].as_str(),
            Some("pending" | "unknown")
        )
}

pub(super) fn unknown(c: &contracts::Command, now: i64) -> Value {
    if matches!(
        input(c)["operation"].as_str(),
        Some("app.restart" | "ui.reload")
    ) {
        return ui::result(c, false, now);
    }
    outcome(c, "unknown", empty_effect(), now)
}

#[cfg(test)]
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
    apply_until(
        store,
        live,
        c,
        scope,
        proof,
        writer,
        snap,
        Instant::now() + Duration::from_secs(15),
        check,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_until<P: MutationProof>(
    store: &Connection,
    live: &Path,
    c: &contracts::Command,
    scope: &guards::Scope,
    proof: P,
    writer: &critical_op::SupportPermit,
    snap: &snapshot::Snapshot,
    deadline: Instant,
    check: &dyn Fn() -> Result<(), String>,
    admin_origin: Option<&str>,
) -> Result<Value, String> {
    let _binding = crate::repairs::acquire_terminal_binding_lease().map_err(|_| EFFECT)?;
    let mut conn = crate::order_notice_recovery::observer_connection(live, true)?;
    if matches!(
        input(c)["operation"].as_str(),
        Some("shift.close" | "shift.open")
    ) {
        // Keep tentative reconciliation pages out of the live WAL on refusal.
        conn.execute_batch("PRAGMA cache_spill=OFF")
            .map_err(guards::error)?;
    }
    let writes = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let changes = writes.clone();
    let mut observer = None;
    let conn = if proof.owner_tables().is_none() {
        conn.update_hook(Some(
            move |_: rusqlite::hooks::Action, db: &str, table: &str, _: i64| {
                *changes
                    .lock()
                    .expect("support write count")
                    .entry((db.to_owned(), table.to_owned()))
                    .or_insert(0_u64) += 1;
            },
        ))
        .map_err(guards::error)?;
        &conn
    } else {
        observer
            .insert(owner::WriteObserver::install(&mut conn)?)
            .connection()
    };
    let (intent, at) = read_intent(store, c).ok_or("INTERNAL_ERROR")?;
    let owner_deadline = proof.owner_tables().map(|_| {
        deadline.min(
            clock::monotonic_now()
                + Duration::from_millis(contracts::cap("appCommands", "ownerWriteMs")),
        )
    });
    if input(c)["operation"] == "shift.open" {
        shift_open::check_modules(live, scope, c, admin_origin)?;
    }
    let write_result = crate::db::with_full_sync(conn, |conn| {
        check()?;
        let tx = if let Some(until) = owner_deadline {
            writer.begin_owner_write(conn, until)?
        } else {
            writer.begin_write_nowait(conn)?
        };
        if identity::local(&tx)? != *scope || intent["snapshot_id"] != snap.id {
            return Err(EFFECT.into());
        }
        if input(c)["operation"] == "order.refund" {
            require_fiscal_inactive(&scope.branch_id)?;
            if money::refund_replay(&tx, scope, c, at)?.is_some() {
                return Err("OUTCOME_UNKNOWN".into());
            }
        }
        let mut current = proof.reread(&tx, scope, c)?;
        let owner_tables = current.owner_tables();
        if owner_tables != proof.owner_tables()
            || current.owner_write_rules() != proof.owner_write_rules()
        {
            return Err(EFFECT.into());
        }
        if owner_tables.is_some() {
            current.set_owner_writes(proof.effect()["writes"].clone());
        }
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
        let (expected, count) = expected_writes(&effect)?;
        if count > rows_cap(c) {
            return Err(EFFECT.into());
        }
        if let Some(tables) = owner_tables {
            let (_, observed) = owner::observe_writes_with_rules(
                observer.as_ref().ok_or(EFFECT)?,
                tables,
                current.owner_write_rules(),
                || current.mutate(&tx, scope, c, at, writer),
            )?;
            current.capture_owner_result(&tx, c)?;
            let actual = json!({"money_legs":current.effect()["money_legs"],"writes":observed});
            if effect_hash(&actual)? != effect_hash(&intent["effect"])?
                || intent["proof_sha256"] != current.digest()
            {
                return Err(EFFECT.into());
            }
        } else {
            let before = tx.total_changes();
            current.mutate(&tx, scope, c, at, writer)?;
            let actual = writes.lock().map_err(|_| "INTERNAL_ERROR")?;
            if actual
                .keys()
                .any(|(_, table)| table == "cash_drawer_sessions")
                && input(c)["operation"] == "order.cancel"
            {
                return Err("APP_COMMAND_DENIED: paid_order".into());
            }
            if *actual != expected || tx.total_changes().saturating_sub(before) != count {
                return Err(EFFECT.into());
            }
        }
        if !verified(&tx, c, &intent, at)
            .is_some_and(|result| matches!(result["status"].as_str(), Some("done" | "pending")))
        {
            return Err(EFFECT.into());
        }
        check()?;
        if writer.is_cancelled() {
            return Err(BUSY.into());
        }
        if fiscal_operation(c) {
            require_fiscal_inactive(&scope.branch_id)?;
        }
        if owner_tables.is_some() {
            paid_cancel::require_card_mark(scope, &effect["money_legs"])?;
        }
        if owner_deadline.is_some_and(|until| clock::monotonic_now() >= until) {
            return Err("QUERY_TIMEOUT".into());
        }
        tx.commit().map_err(|_| "OUTCOME_UNKNOWN".into())
    });
    let write_result = write_result.map_err(|error| {
        if error == "OUTCOME_UNKNOWN" {
            return error;
        }
        match owner_deadline {
            Some(until) => owner::stage_error(writer, until, error),
            None => error,
        }
    });
    if writer.is_cancelled() {
        match &write_result {
            Err(code) if code != "OUTCOME_UNKNOWN" => return Err(BUSY.into()),
            Err(_)
                if !business::is_named(c)
                    && recover(store, live, c)
                        .is_some_and(|result| result["status"] == "refused") =>
            {
                return Err(BUSY.into());
            }
            _ => {}
        }
    }
    write_result?;
    if input(c)["operation"] == "checkout.park" {
        let observed = check()
            .ok()
            .and_then(|()| park_readback(live, c, &intent, at, writer))
            .filter(|_| check().is_ok());
        return Ok(observed.unwrap_or_else(|| park::unknown(c, &intent, at)));
    }
    if matches!(
        input(c)["operation"].as_str(),
        Some("shift.close" | "shift.open")
    ) {
        // The shift write is already committed. A staff operation starting now
        // cannot invalidate its durable result or suppress checkout effects.
        return Ok(verified(conn, c, &intent, at).unwrap_or_else(|| {
            let mut result = unknown(c, at);
            result["snapshot_ref"] = intent["snapshot_id"].clone();
            result
        }));
    }
    if business::is_named(c) {
        return Ok(
            business_readback(live, c, &intent, at, writer).unwrap_or_else(|| {
                let mut result = unknown(c, at);
                result["snapshot_ref"] = intent["snapshot_id"].clone();
                result
            }),
        );
    }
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
            Some(
                "order.cancel"
                    | "order.correct"
                    | "order.refund"
                    | "payment.change_method"
                    | "payment.record"
                    | "order.set_driver"
                    | "order.create"
                    | "expense.record"
            )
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
) -> Result<Option<Preflight>, String> {
    if !fiscal_operation(c) {
        return Ok(None);
    }
    let preview = input(c)["mode"] == "preview";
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
    if table_cancel::select(app, c, &scope)? {
        require_fiscal_inactive(&scope.branch_id)?;
        return Ok(Some((scope, handoff, None)));
    }
    if !preview && business::is_named(c) {
        let live = &app.state::<crate::db::DbState>().db_path;
        let conn = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        if identity::local(&conn)? != scope {
            return Err(EFFECT.into());
        }
        if business::has_audit(&conn, c)? {
            return Ok(Some((scope, handoff, None)));
        }
    }
    if input(c)["operation"] == "payment.record" {
        let db = app.state::<crate::db::DbState>();
        let binding = || {
            let conn = Connection::open_with_flags(
                &db.db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(guards::error)?;
            if identity::local(&conn)? != scope {
                return Err(EFFECT.into());
            }
            record_payment::server_order(&conn, &scope, c)
        };
        // A committed replay above needs no read. Never hold a writer across the request.
        if let Some(remote) = binding()? {
            let (base, key) = crate::resolve_admin_endpoint(Some(&db))
                .await
                .map_err(|_| NOT_PROVEN)?;
            record_payment::require_empty_ledger(
                crate::sync::fetch_order_payment_ledger_with_scope(
                    &base,
                    &key,
                    &remote,
                    Duration::from_secs(5),
                )
                .await,
            )?;
            if handoff.is_cancelled() || gate.active() {
                return Err(BUSY.into());
            }
            if binding()?.as_ref() != Some(&remote) {
                return Err(EFFECT.into());
            }
        }
    }
    if input(c)["operation"] == "order.create" {
        let live = &app.state::<crate::db::DbState>().db_path;
        let conn = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        create_order::require_supported_terminal(&conn)?;
    }
    if input(c)["operation"] == "order.refund" && preview {
        let live = &app.state::<crate::db::DbState>().db_path;
        let conn = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        if paid_cancel::resolve(&conn, &scope, c)?.is_table(&conn, &scope)? {
            require_fiscal_inactive(&scope.branch_id)?;
            return Ok(Some((scope, handoff, None)));
        }
    }
    let paid_order = if paid_cancel::handles(c) {
        let live = &app.state::<crate::db::DbState>().db_path;
        let conn = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        if identity::local(&conn)? != scope {
            return Err(EFFECT.into());
        }
        if paid_cancel::already_recorded(&conn, &scope, c)? {
            return Ok(Some((scope, handoff, None)));
        }
        Some(paid_cancel::resolve(&conn, &scope, c)?)
    } else {
        None
    };
    if paid_order.is_some() && preview {
        // A preview only reads: it needs the fresh inactive answer the till already holds.
        require_fiscal_inactive(&scope.branch_id)?;
    } else {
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
    }
    let evidence = if let Some(order) = paid_order {
        let db = app.state::<crate::db::DbState>();
        {
            let conn = Connection::open_with_flags(
                &db.db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(guards::error)?;
            if identity::local(&conn)? != scope {
                return Err(EFFECT.into());
            }
            let current = paid_cancel::resolve(&conn, &scope, c)?;
            if current.id != order.id {
                return Err(EFFECT.into());
            }
            paid_cancel::guard_order(&conn, &scope, &current)?;
            if !preview {
                paid_cancel::require_card_mark(&scope, &input(c)["money_legs"])?;
            }
        }
        // The staff owner's own reads. A receipt taken on another till has no
        // provenance here, so the preview needs the server's row as the run does.
        let evidence = crate::manual_order_cancellation::read_support_return_evidence(
            &db,
            &order.id,
            &paid_cancel::opening_scope(&scope),
        )
        .await
        .map_err(paid_cancel::owner_error)?;
        if handoff.is_cancelled() || gate.active() {
            return Err(BUSY.into());
        }
        Some(evidence)
    } else {
        None
    };
    Ok(Some((scope, handoff, evidence)))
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
    fiscal: Option<Preflight>,
    shift_readiness: Option<shift_close::Readiness>,
) -> Result<Value, String> {
    let result = execute(app, rt, store, c, fiscal, shift_readiness);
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
    fiscal: Option<Preflight>,
    shift_readiness: Option<shift_close::Readiness>,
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
                .is_some_and(|(_, guard, _)| guard.is_cancelled())
            || shift_readiness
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
        || business::is_named(c)
        || matches!(
            input(c)["operation"].as_str(),
            Some(
                "checkout.park"
                    | "order.cancel"
                    | "receipt.reprint"
                    | "order.refund"
                    | "payment.change_method"
            )
        )
    {
        // Keep the scope, header, ledgers and closure evidence in one read snapshot.
        conn.execute_batch("BEGIN").map_err(guards::error)?;
    }
    let scope = identity::observed_session(&conn, &live, &c.session_id)?;
    if fiscal_operation(c)
        && fiscal
            .as_ref()
            .is_none_or(|(checked, _, _)| checked != &scope)
    {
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
        Some("order.cancel") if paid_cancel::handles(c) => {
            if preview {
                require_fiscal_inactive(&scope.branch_id)?;
            } else if let Some(replay) = paid_cancel::replay(&conn, &scope, c, now)? {
                check_read()?;
                return Ok(replay);
            }
            execute_mutation::<paid_cancel::PaidCancelProof>(
                app,
                rt,
                store,
                &live,
                c,
                &scope,
                conn,
                reader,
                read_watch,
                now,
                deadline,
                &check,
                fiscal
                    .as_ref()
                    .and_then(|(_, _, evidence)| evidence.as_ref()),
                None,
            )
        }
        Some("held_edit.close" | "order.cancel" | "receipt.reprint") => {
            if step["operation"] == "held_edit.close" {
                execute_mutation::<Proof>(
                    app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline,
                    &check, None, None,
                )
            } else {
                execute_mutation::<orders::OrderProof>(
                    app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline,
                    &check, None, None,
                )
            }
        }
        Some("order.refund" | "payment.change_method") => execute_mutation::<money::MoneyProof>(
            app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline, &check,
            None, None,
        ),
        Some(
            "payment.record" | "order.set_driver" | "order.set_status" | "expense.record"
            | "menu.set_available" | "shift.close" | "shift.open" | "order.create",
        ) => {
            macro_rules! execute_owner {
                ($owner:ty) => {
                    execute_business::<$owner>(
                        store,
                        c,
                        &scope,
                        conn,
                        reader,
                        now,
                        &check,
                        |conn, reader| {
                            let result = execute_mutation::<BusinessProof<$owner>>(
                                app,
                                rt,
                                store,
                                &live,
                                c,
                                &scope,
                                conn,
                                reader,
                                read_watch,
                                now,
                                deadline,
                                &check,
                                None,
                                shift_readiness.as_ref().map(|(answer, _)| answer),
                            )?;
                            if result["status"] == "done" {
                                business::notify::<$owner>(app, &live, c);
                            }
                            Ok(result)
                        },
                    )
                };
            }
            match step["operation"].as_str() {
                Some("payment.record") => execute_owner!(RecordPayment),
                Some("order.set_driver") => execute_owner!(SetDriver),
                Some("order.set_status") => execute_owner!(SetStatus),
                Some("menu.set_available") => execute_owner!(MenuAvailability),
                Some("shift.close") => execute_owner!(ShiftClose),
                Some("shift.open") => execute_owner!(ShiftOpen),
                Some("order.create") => execute_owner!(CreateOrder),
                _ => execute_owner!(RecordExpense),
            }
        }
        Some("checkout.park") => execute_mutation::<park::ParkProof>(
            app, rt, store, &live, c, &scope, conn, reader, read_watch, now, deadline, &check,
            None, None,
        ),
        Some("app.restart" | "ui.reload") => {
            let slot = crate::checkout_drafts::support_slot(&conn, &scope)?;
            check_read()?;
            if preview {
                return Ok(ui::preview_result(c, &slot, now));
            }
            drop(conn);
            ui::run(
                app, rt, store, &live, c, &scope, reader, read_watch, now, deadline, &check,
            )
        }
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
fn execute_business<O: BusinessOwner>(
    store: &Connection,
    c: &contracts::Command,
    scope: &guards::Scope,
    conn: Connection,
    reader: critical_op::SupportPermit,
    now: i64,
    check: &dyn Fn() -> Result<(), String>,
    execute: impl FnOnce(Connection, critical_op::SupportPermit) -> Result<Value, String>,
) -> Result<Value, String> {
    if input(c)["mode"] == "run" {
        if let Some(replay) = business::replay::<O>(&conn, scope, c, now)? {
            check()?;
            if reader.is_cancelled() {
                return Err(BUSY.into());
            }
            if matches!(O::NAME, "order.create" | "shift.open") {
                let (saved, _) = matching_preview(store, c)?.ok_or(NOT_APPROVED)?;
                let evidence: Value = serde_json::from_str(&saved).map_err(|_| EFFECT)?;
                if replay["verification"]["audit_ref"] != evidence["audit_ref"] {
                    return Err(EFFECT.into());
                }
            }
            return Ok(replay);
        }
    }
    execute(conn, reader)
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
    owner_evidence: Option<&crate::manual_order_cancellation::ReturnEvidence>,
    readiness: Option<&crate::unit_shift_readiness::UnitReadinessOutcome>,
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
    let admin_origin = if input(c)["operation"] == "shift.open" {
        let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
        let origin = core
            .session
            .as_ref()
            .filter(|session| session.info.session_id == c.session_id)
            .and_then(|session| session.admin_origin.clone());
        drop(core);
        shift_open::check_modules(live, scope, c, origin.as_deref())?;
        origin
    } else {
        None
    };
    let db = app.state::<crate::db::DbState>();
    let mut initial = if owner_evidence.is_some() {
        P::read_owner(&conn, scope, c, owner_evidence)
    } else {
        P::read_for_execution(&conn, scope, c, &db)
    }
    .map_err(|error| check_read().err().unwrap_or(error))?;
    initial.set_unit_readiness(&conn, scope, c, readiness)?;
    let checkout_request = initial.checkout_request().map(str::to_owned);
    check_read()?;
    if input(c)["mode"] == "preview" {
        let proof = if initial.owner_tables().is_some() {
            drop(conn);
            owner::rehearse(live, &reader, deadline, |scratch| {
                if identity::local(scratch.connection())? != *scope {
                    return Err(EFFECT.into());
                }
                let mut proof = P::read_owner(scratch.connection(), scope, c, owner_evidence)?;
                proof.set_unit_readiness(scratch.connection(), scope, c, readiness)?;
                let tables = proof.owner_tables().ok_or(EFFECT)?;
                check_read()?;
                let (_, writes) = owner::observe_writes_with_rules(
                    scratch.observer(),
                    tables,
                    proof.owner_write_rules(),
                    || proof.rehearse(scratch, scope, c),
                )?;
                proof.capture_owner_result(scratch.connection(), c)?;
                proof.set_owner_writes(writes);
                check_read()?;
                if expected_writes(&proof.effect())?.1 > rows_cap(c) {
                    return Err(EFFECT.into());
                }
                Ok(proof)
            })?
        } else {
            initial
        };
        let mut data = outcome(c, "previewed", proof.effect(), now);
        data["verification"] = proof.verification(scope, now);
        if input(c)["operation"] == "order.create"
            && !create_order::order_matches(business::args(c), &data["verification"]["order"])
        {
            return Err(EFFECT.into());
        }
        return Ok(data);
    }
    let mut proof = initial;
    if proof.owner_tables().is_some() {
        let (verification, saved) = matching_preview(store, c)?.ok_or(NOT_APPROVED)?;
        let effect: Value = serde_json::from_str(&saved).map_err(|_| EFFECT)?;
        let verification: Value = serde_json::from_str(&verification).map_err(|_| EFFECT)?;
        proof.adopt_owner_preview(&effect, &verification)?;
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
        if writer.is_cancelled()
            || !rt.banner_ready.load(std::sync::atomic::Ordering::Acquire)
            || checkout_request
                .as_deref()
                .is_some_and(|request| crate::commands::orders::checkout_in_progress(&db, request))
        {
            return Err(BUSY.into());
        }
        Ok(())
    };
    let targets = proof.targets(c);
    let result = apply_until(
        store,
        live,
        c,
        scope,
        proof,
        &writer,
        &snap,
        deadline,
        &check_write,
        admin_origin.as_deref(),
    )?;
    if (paid_cancel::handles(c) || targets["payment_state"] == "returned")
        && result["status"] == "done"
    {
        crate::manual_order_cancellation::emit_cancelled(
            &targets["order_id"],
            &c.payload["reason"],
        );
        crate::order_notice_recovery::notify_queue_changed();
        crate::sync::wake_support_owner_sync();
    }
    if input(c)["operation"] == "receipt.reprint" && result["status"] == "pending" {
        orders::schedule_dispatch(app, c, scope, deadline, &check_write);
    }
    if input(c)["operation"] == "checkout.park" && result["status"] == "done" {
        let _ = acknowledge(scope, &result["verification"]["checkout"], &check_write);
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
