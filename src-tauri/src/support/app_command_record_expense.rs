//! Book a drawer payout through the staff expense owner.
use super::{
    business::{args, evidence_rows, owner_refusal, step_key, BusinessApproval, BusinessOwner},
    contracts::Command,
    guards, EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use crate::{
    money::Cents,
    shifts::{self, ExpenseRecord},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) struct RecordExpense;

pub(super) struct Drawer {
    id: String,
    shift: String,
    holder: String,
    currency: String,
    total: i64,
}

fn expense_id(c: &Command) -> String {
    let hash = step_key(c);
    format!(
        "{}-{}-4{}-8{}-{}",
        &hash[..8],
        &hash[8..12],
        &hash[13..16],
        &hash[17..20],
        &hash[20..32]
    )
}

fn saved(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
    drawer: &str,
) -> Result<Option<Value>, String> {
    Ok(evidence_rows(conn,
        "SELECT json_array(e.id,e.staff_shift_id,e.staff_id,e.amount_cents,e.currency,e.expense_type,e.description)
         FROM shift_expenses e JOIN cash_drawer_sessions d
           ON d.staff_shift_id=e.staff_shift_id AND d.cashier_id=e.staff_id
         WHERE e.id=?1 AND d.id=?2 AND d.branch_id=?3 AND e.branch_id=?3 AND d.terminal_id=?4
           AND e.approved_by IS NULL AND e.receipt_number IS NULL",
        params![expense_id(c), drawer, scope.branch_id, scope.terminal_id],
    )?.pop())
}

impl BusinessOwner for RecordExpense {
    const NAME: &'static str = "expense.record";
    const ENTITY_TYPE: &'static str = "drawer";
    const TABLES: &'static [&'static str] = &[
        "cash_drawer_sessions",
        "parity_sync_queue",
        "recovery_action_log",
        "shift_expenses",
    ];
    const UPDATES_ONLY: &'static [&'static str] = &["cash_drawer_sessions"];
    type Plan = Drawer;

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Drawer, Value, Option<String>), String> {
        let now = chrono::Utc::now().to_rfc3339();
        if super::super::confirmed_payment_receipt::order_day_closed(
            conn,
            &scope.branch_id,
            &now,
            &now,
        )? {
            return Err("APP_COMMAND_DENIED: z".into());
        }
        let rows = evidence_rows(conn,
            "SELECT json_array(d.id,d.staff_shift_id,d.cashier_id,d.currency,
                 COALESCE(d.total_expenses_cents,CAST(ROUND(d.total_expenses*100) AS INTEGER),0),
                 d.opened_at,s.staff_id,s.status,s.role_type,s.check_out_time,s.currency,s.branch_id,s.terminal_id)
             FROM cash_drawer_sessions d JOIN staff_shifts s ON s.id=d.staff_shift_id
             WHERE d.branch_id=?1 AND d.terminal_id=?2 AND d.closed_at IS NULL LIMIT 2",
            params![scope.branch_id, scope.terminal_id])?;
        let [row] = rows.as_slice() else {
            return Err(UNSUPPORTED.into());
        };
        let text = |column: usize| -> Result<String, String> {
            row[column]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or(NOT_PROVEN.into())
        };
        let shift = text(1)?;
        let currency =
            shifts::require_shift_operating_currency(conn, &shift).map_err(owner_refusal)?;
        if row[2] != row[6]
            || row[7] != "active"
            || !matches!(row[8].as_str(), Some("cashier" | "manager"))
            || !row[9].is_null()
            || row[3] != currency
            || row[11] != scope.branch_id
            || row[12] != scope.terminal_id
        {
            return Err(UNSUPPORTED.into());
        }
        let drawer = Drawer {
            id: text(0)?,
            shift,
            holder: text(2)?,
            currency,
            total: row[4].as_i64().ok_or(EFFECT)?,
        };
        if conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM shift_expenses WHERE id=?1)",
                [expense_id(c)],
                |r| r.get::<_, bool>(0),
            )
            .map_err(guards::error)?
        {
            return Err(EFFECT.into());
        }
        // The till keeps selling between preview and run, so the running total is not evidence.
        let mut evidence = row.clone();
        evidence[4] = Value::Null;
        Ok((drawer.id.clone(), drawer, evidence, None))
    }

    fn apply(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        drawer: &Drawer,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        approval.actor(conn, Self::NAME)?;
        let amount = args(c)["amount_minor"].as_i64().ok_or(EFFECT)?;
        let kind = args(c)["kind"].as_str().ok_or(EFFECT)?;
        let description = args(c)["description"].as_str().ok_or(EFFECT)?;
        let now = chrono::Utc::now().to_rfc3339();
        let id = expense_id(c);
        shifts::record_expense_in_connection(
            conn,
            ExpenseRecord {
                expense_id: &id,
                shift_id: &drawer.shift,
                staff_id: &drawer.holder,
                branch_id: &scope.branch_id,
                currency: &drawer.currency,
                expense_type: kind,
                amount: Cents::new(amount).to_f64_dp2(),
                description,
                receipt_number: None,
            },
            &now,
        )
        .map_err(owner_refusal)?;
        let total: i64 = conn
            .query_row(
                "SELECT total_expenses_cents FROM cash_drawer_sessions WHERE id=?1",
                [&drawer.id],
                |r| r.get(0),
            )
            .map_err(guards::error)?;
        if drawer.total.checked_add(amount) != Some(total) {
            return Err(EFFECT.into());
        }
        let evidence = saved(conn, scope, c, &drawer.id)?.ok_or(EFFECT)?;
        if evidence[3] != amount || evidence[4] != drawer.currency {
            return Err(EFFECT.into());
        }
        Ok((
            json!([{"leg_id":"payout:drawer","direction":"payout","amount_minor":amount,
            "currency":drawer.currency,"tender_from":"cash"}]),
            evidence,
        ))
    }

    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        target: &str,
        evidence: &Value,
    ) -> Result<bool, String> {
        Ok(saved(conn, scope, c, target)?.as_ref() == Some(evidence)
            && evidence[3] == args(c)["amount_minor"]
            && evidence[5] == args(c)["kind"]
            && evidence[6] == args(c)["description"])
    }
}
