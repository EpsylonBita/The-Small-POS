//! Close one local shift using the staff checkout transaction.
use super::{
    business::{self, args, BusinessApproval, BusinessOwner},
    confirmed,
    contracts::Command,
    critical_op::{self, ProcessCancelGuard},
    guards::{self, Scope},
    identity, input, validate, BUSY, EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use crate::{
    db::DbState,
    money::Cents,
    shifts,
    unit_shift_readiness::{self, UnitReadinessOutcome},
};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use tauri::Manager;

pub(super) struct ShiftClose;

pub(super) struct Plan {
    id: String,
    role: String,
    counted_minor: i64,
}

pub(in crate::support) type Readiness = (UnitReadinessOutcome, ProcessCancelGuard);

fn shift_state(conn: &Connection, scope: &Scope, id: &str) -> Result<Option<Value>, String> {
    business::evidence_rows(
        conn,
        "SELECT json_object('id',id,'staff_id',staff_id,'role',role_type,'status',status,
             'currency',currency,'check_in',check_in_time,'checked_out',json(iif(check_out_time IS NULL,'false','true')))
         FROM staff_shifts WHERE id=?1 AND branch_id=?2 AND terminal_id=?3",
        params![id, scope.branch_id, scope.terminal_id],
    )
    .map(|mut rows| rows.pop())
}

fn cashier(role: &str) -> bool {
    matches!(role, "cashier" | "manager")
}

fn active(shift: &Value) -> bool {
    shift["status"] == "active" && shift["checked_out"] == false
}

pub(in crate::support) async fn preflight(
    app: &tauri::AppHandle,
    rt: &super::super::session::Runtime,
    c: &Command,
) -> Result<Option<Readiness>, String> {
    if !super::handles(c) || input(c)["operation"] != "shift.close" {
        return Ok(None);
    }
    validate(c, None)?;
    let gate = critical_op::global();
    let cancellation = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = cancellation.clone();
    let handoff = gate.register_process_cancel(move || signal.notify_one())?;
    confirmed::current(app, rt, c)?;
    let db = app.state::<DbState>();
    {
        let live = &db.db_path;
        let conn = Connection::open_with_flags(live, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        let scope = identity::observed_session(&conn, live, &c.session_id)?;
        if input(c)["mode"] == "run" && business::has_audit(&conn, c)? {
            return Ok(None);
        }
        // Only an eligible cashier/manager close asks the server. Release the
        // read connection before awaiting the answer.
        let (_, plan, _, _) = ShiftClose::prepare(&conn, &scope, c)?;
        if !cashier(&plan.role) {
            return Ok(None);
        }
    }
    let answer = tokio::select! {
        _ = cancellation.notified() => return Err(BUSY.into()),
        answer = unit_shift_readiness::fetch_unit_readiness(&db, None) => answer,
    };
    if handoff.is_cancelled() || gate.active() {
        return Err(BUSY.into());
    }
    Ok(Some((answer, handoff)))
}

pub(super) fn check_readiness(
    conn: &Connection,
    scope: &Scope,
    c: &Command,
    answer: Option<&UnitReadinessOutcome>,
) -> Result<(), String> {
    let id = args(c)["shift_id"].as_str().ok_or(EFFECT)?;
    let shift = shift_state(conn, scope, id)?.ok_or(EFFECT)?;
    if !shift["role"].as_str().is_some_and(cashier) {
        return Ok(());
    }
    match answer {
        Some(UnitReadinessOutcome::Skipped(_)) => Ok(()),
        Some(UnitReadinessOutcome::Ready(readiness)) if readiness.open_shifts.is_empty() => {
            let pending = readiness.pending_returns.as_ref().ok_or(NOT_PROVEN)?;
            if pending.iter().any(|entry| entry.receivable) {
                let released = crate::satellite_handover::released_sources(conn)
                    .map_err(business::owner_refusal)?;
                if pending
                    .iter()
                    .any(|entry| entry.receivable && !released.contains(&entry.shift_id))
                {
                    return Err(NOT_PROVEN.into());
                }
            }
            Ok(())
        }
        _ => Err(NOT_PROVEN.into()),
    }
}

pub(super) fn money_legs_fit(args: &Value, legs: &[Value]) -> bool {
    match legs {
        [] => true,
        [leg] => {
            let Some(id) = args["shift_id"].as_str() else {
                return false;
            };
            let Some(direction) = leg["direction"].as_str() else {
                return false;
            };
            leg.get("payment_ref").is_none()
                && leg["leg_id"] == format!("{direction}:{id}")
                && leg["amount_minor"].as_i64().is_some_and(|n| n > 0)
                && match direction {
                    "move" => {
                        leg["tender_from"] == "staff_cash"
                            && leg["tender_to"] == "cash"
                            && leg["amount_minor"] == args["counted_minor"]
                    }
                    "payout" => {
                        leg["tender_from"] == "cash"
                            && leg.get("tender_to").is_none()
                            && args["counted_minor"].as_i64() == Some(0)
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}

impl BusinessOwner for ShiftClose {
    const NAME: &'static str = "shift.close";
    const ENTITY_TYPE: &'static str = "shift";
    const TABLES: &'static [&'static str] = &[
        "staff_shifts",
        "cash_drawer_sessions",
        "driver_earnings",
        "local_settings",
        "parity_sync_queue",
        "recovery_action_log",
    ];
    const UPDATES_ONLY: &'static [&'static str] =
        &["staff_shifts", "cash_drawer_sessions", "driver_earnings"];
    type Plan = Plan;

    fn prepare(
        conn: &Connection,
        scope: &Scope,
        c: &Command,
    ) -> Result<(String, Plan, Value, Option<String>), String> {
        let id = args(c)["shift_id"].as_str().ok_or(EFFECT)?;
        let counted_minor = args(c)["counted_minor"]
            .as_i64()
            .filter(|n| (0..=9_007_199_254_740_991).contains(n))
            .ok_or(EFFECT)?;
        let shift = shift_state(conn, scope, id)?.filter(active).ok_or(EFFECT)?;
        let role = shift["role"].as_str().ok_or(EFFECT)?.to_owned();
        if !matches!(role.as_str(), "driver" | "cashier" | "manager" | "kitchen")
            || crate::offline_check_in::waiter_terminal(conn)
            || shifts::gift_opening_key_for_shift(conn, id)
                .map_err(business::owner_refusal)?
                .is_some()
        {
            return Err(UNSUPPORTED.into());
        }

        super::super::confirmed_sql::no_submitted_close(conn, id).map_err(|error| {
            if error == "PROTECTED_RECORD" {
                "APP_COMMAND_DENIED: z".into()
            } else {
                business::owner_refusal(error)
            }
        })?;

        let drawer = business::evidence_rows(conn,
            "SELECT json_array(id,closed_at IS NULL) FROM cash_drawer_sessions WHERE staff_shift_id=?1",
            [id],
        )?;
        if role == "kitchen" && (counted_minor != 0 || !drawer.is_empty()) {
            return Err(EFFECT.into());
        }

        // On older tills it is possible to have two active shifts for the
        // same person. The server abandons the earlier one on a later close.
        let earlier_active: bool = conn
            .query_row(
                "SELECT EXISTS(
                SELECT 1 FROM staff_shifts closing JOIN staff_shifts earlier
                ON earlier.staff_id=closing.staff_id AND earlier.id<>closing.id
                AND earlier.status='active' AND earlier.check_out_time IS NULL
                AND earlier.terminal_id=closing.terminal_id
                AND (julianday(earlier.check_in_time)<julianday(closing.check_in_time)
                   OR (julianday(earlier.check_in_time)=julianday(closing.check_in_time)
                       AND earlier.rowid<closing.rowid))
                WHERE closing.id=?1 AND closing.staff_id<>'')",
                [id],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        if earlier_active {
            return Err(NOT_PROVEN.into());
        }
        Ok((
            id.to_owned(),
            Plan {
                id: id.to_owned(),
                role,
                counted_minor,
            },
            json!([shift, drawer, counted_minor]),
            None,
        ))
    }

    fn apply(
        conn: &Connection,
        scope: &Scope,
        c: &Command,
        plan: &Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        Self::apply_with_preview(conn, scope, c, plan, approval, &Value::Null)
    }

    fn apply_with_preview(
        conn: &Connection,
        scope: &Scope,
        c: &Command,
        plan: &Plan,
        approval: &BusinessApproval<'_>,
        preview: &Value,
    ) -> Result<(Value, Value), String> {
        approval.actor(conn, Self::NAME)?;
        let major = |minor| Cents::new(minor).to_f64_dp2();
        let mut payload = json!({"shiftId":plan.id,"closingCash":major(plan.counted_minor)});
        if plan.role == "driver" {
            // Like the staff button with no separate driver payment entered.
            payload["paymentAmount"] = json!(0);
            if input(c)["mode"] == "run" {
                payload["expectedDriverKeptTips"] = json!(major(
                    preview["shift"]["kept_tips_minor"].as_i64().ok_or(EFFECT)?
                ));
                let payout = input(c)["money_legs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|leg| leg["direction"] == "payout")
                    .and_then(|leg| leg["amount_minor"].as_i64())
                    .unwrap_or(0);
                payload["expectedDriverPayout"] = json!(major(payout));
            }
        }
        let (closed, event) =
            shifts::close_shift_in_support_transaction(conn, &payload).map_err(|error| {
                if error == "DRIVER_CHECKOUT_CHANGED" {
                    EFFECT.into()
                } else if error.split(':').next().is_some_and(|code| {
                    code.contains("APPROV")
                        && (code.contains("REQUIRED") || code.contains("MISSING"))
                }) {
                    "APP_COMMAND_DENIED: approver_session".into()
                } else {
                    business::owner_refusal(error)
                }
            })?;
        if closed.counted_minor != plan.counted_minor {
            return Err(EFFECT.into());
        }
        for id in &closed.passed_on {
            let same_branch: bool = conn
                .query_row(
                    "SELECT branch_id IS ?1 FROM staff_shifts WHERE id=?2",
                    params![scope.branch_id, id],
                    |row| row.get(0),
                )
                .map_err(guards::error)?;
            if !same_branch {
                return Err(EFFECT.into());
            }
        }

        let drawer = closed
            .receiving_drawer
            .as_ref()
            .map(|(shift, id)| (shift, id, true));
        if let Some((_, id, _)) = drawer {
            let local_open_drawer: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM cash_drawer_sessions
                    WHERE id=?1 AND branch_id=?2 AND closed_at IS NULL)",
                    params![id, scope.branch_id],
                    |row| row.get(0),
                )
                .map_err(guards::error)?;
            if !local_open_drawer {
                return Err(EFFECT.into());
            }
        }

        let mut verification = json!({
            "role":plan.role, "expected_minor":closed.expected_minor,
            "counted_minor":closed.counted_minor, "variance_minor":closed.variance_minor,
        });
        if let Some(tips) = closed.kept_tips_minor {
            verification["kept_tips_minor"] = json!(tips);
        }
        if cashier(&plan.role) {
            verification["passed_on"] = json!(closed.passed_on.len());
        }
        if !super::delivery::valid_schema(
            super::schema("AppCommandVerificationSchema"),
            &json!({"shift":verification}),
            0,
        ) {
            return Err(EFFECT.into());
        }

        let mut legs = Vec::new();
        if plan.role == "driver" && (closed.payout_minor > 0 || closed.counted_minor > 0) {
            if drawer.is_none() {
                return Err(EFFECT.into());
            }
            let currency = closed.currency.as_deref().ok_or(NOT_PROVEN)?;
            legs.push(if closed.payout_minor > 0 {
                json!({"leg_id":format!("payout:{}",plan.id), "direction":"payout",
                    "amount_minor":closed.payout_minor, "currency":currency, "tender_from":"cash"})
            } else {
                json!({"leg_id":format!("move:{}",plan.id), "direction":"move",
                    "amount_minor":closed.counted_minor, "currency":currency,
                    "tender_from":"staff_cash", "tender_to":"cash"})
            });
        }
        Ok((
            json!(legs),
            json!({
                "shift":verification, "drawer":drawer, "passed_on":closed.passed_on,
                "payout":closed.payout_minor, "collections":closed.collections,
                "sales":closed.sales, "deliveries":closed.deliveries, "kept_tips":closed.kept_tips,
                "event": event,
            }),
        ))
    }

    fn bound(evidence: &Value) -> Value {
        let mut stable = evidence.clone();
        if let Some(fields) = stable.as_object_mut() {
            fields.remove("event");
        }
        stable
    }

    fn applied(
        conn: &Connection,
        scope: &Scope,
        c: &Command,
        target: &str,
        _: &Value,
    ) -> Result<bool, String> {
        Ok(args(c)["shift_id"] == target
            && shift_state(conn, scope, target)?
                .is_some_and(|shift| shift["status"] == "closed" && shift["checked_out"] == true))
    }

    fn did_not_apply(conn: &Connection, scope: &Scope, c: &Command, intent: &Value) -> bool {
        args(c)["shift_id"].as_str().is_some_and(|id| {
            intent["target"] == id
                && shift_state(conn, scope, id)
                    .is_ok_and(|shift| shift.is_some_and(|shift| active(&shift)))
        })
    }

    fn sync_verification(_: &Connection, _: &Command) -> Result<Option<&'static str>, String> {
        Ok(Some("pending"))
    }

    fn notify(app: &tauri::AppHandle, target: &str, evidence: &Value) {
        if let Some(db) = app.try_state::<DbState>() {
            crate::commands::shifts::finish_shift_close(
                &db,
                Some(target.to_owned()),
                &mut evidence["event"].clone(),
            );
        }
    }
}
