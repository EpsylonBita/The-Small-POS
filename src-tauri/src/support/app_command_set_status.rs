//! Apply an ordinary staff transition, allowing only its named writes.
use super::{
    business::{
        args, evidence_rows, guarded_order, order_events, order_evidence, owner_refusal,
        resolve_order, BusinessApproval, BusinessOwner,
    },
    contracts::Command,
    guards, EFFECT, NOT_PROVEN,
};
use crate::commands::orders::{apply_order_status_in_connection, LocalStatusChange};
use rusqlite::Connection;
use serde_json::{json, Value};

pub(super) struct SetStatus;

fn state(conn: &Connection, id: &str) -> Result<Value, String> {
    evidence_rows(
        conn,
        "SELECT json_array(status,staff_id,staff_shift_id,cancellation_reason)
         FROM orders WHERE id=?1",
        [id],
    )?
    .pop()
    .ok_or(NOT_PROVEN.into())
}

impl BusinessOwner for SetStatus {
    const NAME: &'static str = "order.set_status";
    const TABLES: &'static [&'static str] = &["orders", "parity_sync_queue", "recovery_action_log"];
    const UPDATES_ONLY: &'static [&'static str] = &["orders"];
    type Plan = (String, Value);

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Self::Plan, Value, Option<String>), String> {
        let order = guarded_order(conn, scope, c)?;
        let evidence = order_evidence(conn, &order.id)?;
        let old = state(conn, &order.id)?;
        Ok((order.id.clone(), (order.id, old), evidence, order.request))
    }

    fn apply(
        conn: &Connection,
        _: &guards::Scope,
        c: &Command,
        plan: &Self::Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        approval.actor(conn, Self::NAME)?;
        let (id, old) = plan;
        let status = args(c)["status"].as_str().ok_or(EFFECT)?;
        let result = apply_order_status_in_connection(
            conn,
            id,
            status,
            None,
            None,
            &chrono::Utc::now().to_rfc3339(),
        )
        .map_err(owner_refusal)?;
        match result {
            LocalStatusChange::Blocked(_) => return Err(NOT_PROVEN.into()),
            LocalStatusChange::Applied { order_id, .. } if order_id == *id => {}
            _ => return Err(EFFECT.into()),
        }
        let new = state(conn, id)?;
        if new[0] != status || old[1] != new[1] || old[2] != new[2] {
            return Err(EFFECT.into());
        }
        Ok((json!([]), new))
    }

    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        target: &str,
        evidence: &Value,
    ) -> Result<bool, String> {
        Ok(resolve_order(conn, scope, c)?.id == target
            && evidence[0] == args(c)["status"]
            && &state(conn, target)? == evidence)
    }

    fn notify(_: &tauri::AppHandle, target: &str, evidence: &Value) {
        let mut event = json!({"orderId":target,"status":evidence[0],"estimatedTime":null});
        if evidence[0] == "pending" {
            event["cancellationReason"] = Value::Null;
        }
        order_events(&event);
    }
}
