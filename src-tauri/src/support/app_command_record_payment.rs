//! Record a missing payment through the staff payment-blocker owner.
use super::{
    business::{
        args, drawer_evidence, guarded_order, order_evidence, owner_refusal, resolve_order,
        BusinessApproval, BusinessOwner,
    },
    contracts::Command,
    guards, money, paid_cancel, EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use crate::{fiscal::payload_builder::normalize_currency_code, payments};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const PAYMENT_PLUGIN: &str = "APP_COMMAND_DENIED: payment_plugin";

pub(super) struct RecordPayment;

pub(super) fn server_order(
    conn: &Connection,
    scope: &guards::Scope,
    c: &Command,
) -> Result<Option<String>, String> {
    let order = guarded_order(conn, scope, c)?;
    let synced: bool = conn
        .query_row(
            "SELECT COALESCE(sync_status,'')='synced' FROM orders WHERE id=?1",
            [&order.id],
            |r| r.get(0),
        )
        .map_err(guards::error)?;
    let remote = order
        .remote
        .filter(|id| !id.trim().is_empty())
        .or_else(|| synced.then_some(order.id));
    if remote
        .as_ref()
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_err())
    {
        return Err(NOT_PROVEN.into());
    }
    Ok(remote)
}

pub(super) fn require_empty_ledger(rows: Result<(Vec<Value>, bool), String>) -> Result<(), String> {
    match rows {
        Ok((rows, false)) if rows.is_empty() => Ok(()),
        _ => Err(NOT_PROVEN.into()),
    }
}

fn key(c: &Command, order: &str) -> String {
    format!("z-record:{order}:{}", args(c)["amount_minor"])
}

fn stored(conn: &Connection, c: &Command, order: &str) -> Result<Option<Value>, String> {
    conn.query_row(
        "SELECT order_id,method,COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)),
                currency,staff_shift_id,staff_id,created_at,payment_origin
         FROM order_payments WHERE idempotency_key=?1",
        [key(c, order)],
        |r| {
            Ok(json!([
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?
            ]))
        },
    )
    .optional()
    .map_err(guards::error)
}

impl BusinessOwner for RecordPayment {
    const NAME: &'static str = "payment.record";
    const TABLES: &'static [&'static str] = &[
        "cash_drawer_sessions",
        "orders",
        "order_payments",
        "parity_sync_queue",
        "recovery_action_log",
        "staff_shifts",
        "sync_queue",
    ];
    type Plan = (String, Option<String>, bool);

    fn collections_shift(plan: &Self::Plan) -> Option<&str> {
        plan.1.as_deref().filter(|_| plan.2)
    }

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Self::Plan, Value, Option<String>), String> {
        let order = guarded_order(conn, scope, c)?;
        order.require_no_fiscal_evidence(conn, scope)?;
        paid_cancel::require_card_mark(scope, &json!([{"tender_to":args(c)["tender"]}]))?;
        if money::gift_evidence(conn, scope, &order)? {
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
        if stored(conn, c, &order.id)?.is_some() {
            return Err(EFFECT.into());
        }
        let (shift, recount) = match payments::support_blocker_repair_shift(conn, &order.id) {
            Ok((id, recount)) => (Some(id), recount),
            Err(_) => (None, false),
        };
        let drawer = shift
            .as_deref()
            .map(|id| drawer_evidence(conn, id))
            .transpose()?;
        let evidence = json!([order_evidence(conn, &order.id)?, drawer]);
        Ok((
            order.id.clone(),
            (order.id, shift, recount),
            evidence,
            order.request,
        ))
    }

    fn apply(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        plan: &Self::Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        let (order, shift, _) = plan;
        let tender = args(c)["tender"].as_str().ok_or(EFFECT)?;
        let cents = args(c)["amount_minor"].as_i64().ok_or(EFFECT)?;
        let result = payments::support_record_blocker_payment(conn, order, tender, cents, approval)
            .map_err(|error| match error.as_str() {
                "EDIT_COLLECTION_AMOUNT_MISMATCH" => EFFECT.into(),
                _ => owner_refusal(error),
            })?;
        if result["success"] != true {
            return Err(NOT_PROVEN.into());
        }
        if result["charged"] != false || result["alreadyRecorded"] == true {
            return Err(EFFECT.into());
        }
        // The staff replay response echoes the selected tender. Use the saved row.
        let saved = stored(conn, c, order)?.ok_or(EFFECT)?;
        let currency = saved[3]
            .as_str()
            .and_then(normalize_currency_code)
            .ok_or(NOT_PROVEN)?;
        let shift_is_scoped = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM staff_shifts
              WHERE id=?1 AND staff_id=?2 AND branch_id=?3 AND role_type IN ('cashier','manager'))",
                params![saved[4].as_str(), saved[5].as_str(), scope.branch_id],
                |r| r.get::<_, bool>(0),
            )
            .map_err(guards::error)?;
        if saved[4].as_str() != shift.as_deref()
            || !shift_is_scoped
            || saved[0].as_str() != Some(order.as_str())
            || saved[1] != tender
            || saved[2] != cents
        {
            return Err(EFFECT.into());
        }
        let reference = args(c)["order_id"].as_str().ok_or(EFFECT)?;
        Ok((
            json!([{"leg_id":format!("collect:{reference}"),"direction":"collect",
            "amount_minor":cents,"currency":currency,"tender_to":tender}]),
            saved,
        ))
    }

    /// The owner dates the payment of a finished order by its `updated_at`, which the sync
    /// rewrites. The shift that takes the money is bound, its second is not.
    fn bound(evidence: &Value) -> Value {
        let mut bound = evidence.clone();
        bound[6] = Value::Null;
        bound
    }

    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        target: &str,
        evidence: &Value,
    ) -> Result<bool, String> {
        if resolve_order(conn, scope, c)?.id != target {
            return Ok(false);
        }
        let Some(saved) = stored(conn, c, target)? else {
            return Ok(false);
        };
        Ok(saved[0] == target
            && saved[1] == args(c)["tender"]
            && saved[2] == args(c)["amount_minor"]
            && saved[3] == evidence[3]
            && saved[6] == evidence[6]
            && saved[7] == "manual")
    }

    fn notify(_: &tauri::AppHandle, target: &str, _: &Value) {
        super::business::order_events(&json!({"orderId":target}));
    }
}
