//! Derive driver cash legs from the custody the staff owner actually moved.
use super::{
    business::{
        args, drawer_evidence, evidence_rows, guarded_order, order_evidence, owner_refusal,
        resolve_order, BusinessApproval, BusinessOwner,
    },
    contracts::Command,
    guards,
    orders::LIVE_PLUGIN,
    EFFECT, NOT_PROVEN,
};
use crate::{
    commands::orders::{self, DriverChangePlan},
    fiscal::payload_builder::normalize_currency_code,
    payments,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) struct SetDriver;

pub(super) struct Driver {
    plan: DriverChangePlan,
    cash: Vec<Value>,
    receipts: Vec<Value>,
}

fn cash(conn: &Connection, scope: &guards::Scope, order: &str) -> Result<Vec<Value>, String> {
    evidence_rows(
        conn,
        &format!(
            "SELECT json_array(p.id,COALESCE(p.amount_cents,CAST(ROUND(p.amount*100) AS INTEGER)),
              p.currency,p.staff_shift_id,p.staff_id,s.role_type,s.staff_id)
         FROM order_payments p LEFT JOIN staff_shifts s ON s.id=p.staff_shift_id AND s.branch_id=?2
         WHERE p.order_id=?1 AND p.status='completed' AND p.method='cash' AND NOT {}
         ORDER BY p.id",
            payments::placeholder_payment_sql("p")
        ),
        params![order, scope.branch_id],
    )
}

fn immutable_receipts(conn: &Connection, id: &str) -> Result<Vec<Value>, String> {
    evidence_rows(
        conn,
        "SELECT json_array(id,method,status,amount,amount_cents,currency,idempotency_key,
             cash_received,change_given,payment_origin,tip_amount_cents,transaction_ref)
         FROM order_payments WHERE order_id=?1 ORDER BY id",
        [id],
    )
}

fn state(conn: &Connection, id: &str) -> Result<Value, String> {
    let rows = evidence_rows(
        conn,
        "SELECT json_array(o.status,o.driver_id,o.driver_name,o.staff_shift_id,
                e.driver_id,e.staff_shift_id,e.cash_collected_cents,e.card_amount_cents)
         FROM orders o JOIN driver_earnings e ON e.order_id=o.id
         WHERE o.id=?1 ORDER BY e.id LIMIT 2",
        [id],
    )?;
    match rows.as_slice() {
        [row] => Ok(row.clone()),
        _ => Err(NOT_PROVEN.into()),
    }
}

impl BusinessOwner for SetDriver {
    const NAME: &'static str = "order.set_driver";
    const TABLES: &'static [&'static str] = &[
        "cash_drawer_sessions",
        "driver_earnings",
        "local_settings",
        "orders",
        "order_payments",
        "parity_sync_queue",
        "recovery_action_log",
    ];
    const UPDATES_ONLY: &'static [&'static str] = &["orders", "order_payments"];
    type Plan = Driver;

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Driver, Value, Option<String>), String> {
        let order = guarded_order(conn, scope, c)?;
        order.require_no_fiscal_evidence(conn, scope)?;
        if orders::order_is_platform_fleet(conn, &order.id)
            || conn
                .query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM order_payments p WHERE p.order_id=?1 AND {})",
                        payments::platform_settlement_row_sql("p")
                    ),
                    [&order.id],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(guards::error)?
        {
            return Err(LIVE_PLUGIN.into());
        }
        let plan = orders::plan_driver_change(
            conn,
            &order.id,
            args(c)["driver_id"].as_str().ok_or(EFFECT)?,
        )
        .map_err(owner_refusal)?;
        let shift = evidence_rows(
            conn,
            "SELECT json_array(id,staff_id,staff_name,currency,check_in_time)
             FROM staff_shifts WHERE id=?1 AND branch_id=?2 AND staff_id=?3
              AND status='active' AND role_type='driver' AND check_out_time IS NULL",
            params![plan.new_shift_id, scope.branch_id, plan.new_driver_id],
        )?;
        if plan.order_id != order.id || shift.is_empty() {
            return Err(NOT_PROVEN.into());
        }
        let earnings = evidence_rows(
            conn,
            "SELECT json_array(id,driver_id,staff_shift_id,settled,is_transferred,currency,
               delivery_fee_cents,tip_amount_cents,total_earning_cents,cash_collected_cents,
               card_amount_cents)
             FROM driver_earnings WHERE order_id=?1 ORDER BY id LIMIT 2",
            [&order.id],
        )?;
        if earnings.len() > 1 {
            return Err(NOT_PROVEN.into());
        }
        let before = order_evidence(conn, &order.id)?;
        let cash = cash(conn, scope, &order.id)?;
        // An adjusted first assignment is ambiguous if the cash owner has already paid
        // out a refund or handed over cash. Changes of existing drivers check this in
        // the owner as part of planning.
        if !cash.is_empty()
            && (!before[2].as_array().is_some_and(Vec::is_empty)
                || crate::staff_cash_returns::sum(conn, Some(&order.id), None)
                    .map_err(owner_refusal)?
                    > 0)
        {
            return Err(NOT_PROVEN.into());
        }
        let mut drawers = Vec::new();
        let mut shifts = std::collections::BTreeSet::new();
        shifts.extend(cash.iter().filter_map(|row| row[3].as_str()));
        let header_shift: Option<String> = conn
            .query_row(
                "SELECT staff_shift_id FROM orders WHERE id=?1",
                [&order.id],
                |r| r.get(0),
            )
            .map_err(guards::error)?;
        shifts.extend(header_shift.as_deref());
        shifts.insert(plan.new_shift_id.as_str());
        for shift_id in shifts {
            drawers.extend(drawer_evidence(conn, shift_id)?);
        }
        let receipts = immutable_receipts(conn, &order.id)?;
        let evidence = json!([
            before,
            drawers,
            cash,
            shift,
            earnings,
            plan.previous_driver_id,
            plan.previous_shift_id,
            plan.new_driver_name
        ]);
        Ok((
            order.id,
            Driver {
                plan,
                cash,
                receipts,
            },
            evidence,
            order.request,
        ))
    }

    fn apply(
        conn: &Connection,
        scope: &guards::Scope,
        _: &Command,
        plan: &Driver,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        let updated = orders::support_change_driver(
            conn,
            &plan.plan,
            approval,
            &chrono::Utc::now().to_rfc3339(),
        )
        .map_err(owner_refusal)?;
        let after = cash(conn, scope, &plan.plan.order_id)?;
        if immutable_receipts(conn, &plan.plan.order_id)? != plan.receipts {
            return Err(EFFECT.into());
        }
        let mut legs = Vec::new();
        if plan.cash.len() != after.len() {
            return Err(EFFECT.into());
        }
        for (before, after) in plan.cash.iter().zip(&after) {
            if before[0] != after[0] || before[1] != after[1] || before[2] != after[2] {
                return Err(EFFECT.into());
            }
            if before[3] == after[3] && before[4] == after[4] {
                continue;
            }
            if after[3] != plan.plan.new_shift_id
                || after[4] != plan.plan.new_driver_id
                || before[4] != before[6]
            {
                return Err(NOT_PROVEN.into());
            }
            let amount = before[1].as_i64().filter(|n| *n > 0).ok_or(NOT_PROVEN)?;
            let reference = before[0].as_str().ok_or(EFFECT)?;
            let currency = before[2]
                .as_str()
                .and_then(normalize_currency_code)
                .ok_or(NOT_PROVEN)?;
            let from = match before[5].as_str() {
                Some("cashier" | "manager") => "cash",
                Some("driver") if before[4].as_str() == plan.plan.previous_driver_id.as_deref() => {
                    "staff_cash"
                }
                _ => return Err(NOT_PROVEN.into()),
            };
            legs.push(
                json!({"leg_id":format!("move:{reference}"),"direction":"move",
                "payment_ref":reference,"amount_minor":amount,"currency":currency,
                "tender_from":from,"tender_to":"staff_cash"}),
            );
        }
        let header = state(conn, &plan.plan.order_id)?;
        if header[1] != plan.plan.new_driver_id
            || header[3] != plan.plan.new_shift_id
            || header[1] != header[4]
            || header[3] != header[5]
            || updated.order_id != plan.plan.order_id
        {
            return Err(EFFECT.into());
        }
        Ok((
            json!(legs),
            json!({"header":header,"cash":after,"previous_driver":plan.plan.previous_driver_id}),
        ))
    }

    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        target: &str,
        evidence: &Value,
    ) -> Result<bool, String> {
        Ok(resolve_order(conn, scope, c)?.id == target
            && evidence["header"][1] == args(c)["driver_id"]
            && state(conn, target)? == evidence["header"]
            && json!(cash(conn, scope, target)?) == evidence["cash"])
    }

    fn notify(_: &tauri::AppHandle, target: &str, evidence: &Value) {
        let header = &evidence["header"];
        let _ = crate::main_thread::emit(
            "order_status_updated",
            json!({"orderId":target,"status":header[0]}),
        );
        let _ = crate::main_thread::emit(
            "order_realtime_update",
            json!({"orderId":target,"status":header[0],
            "driverId":header[1],"driverName":header[2],"previousDriverId":evidence["previous_driver"],
            "driverChanged":true}),
        );
    }
}
