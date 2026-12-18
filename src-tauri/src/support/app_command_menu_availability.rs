//! Switch a flag in the installed catalogue through the staff write owner.
use super::{
    business::{args, evidence_rows, scope_value, step_key, BusinessApproval, BusinessOwner},
    contracts::Command,
    guards, EFFECT,
};
use crate::{
    commands::menu::{apply_menu_availability, emit_menu_availability, MenuAvailabilityTarget},
    menu, sync_queue,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) struct MenuAvailability;

pub(super) struct Plan {
    target: MenuAvailabilityTarget,
    id: String,
    available: bool,
    menu_identity: Value,
    waiting: Vec<Value>,
}

fn target(kind: &Value) -> Result<MenuAvailabilityTarget, String> {
    match kind.as_str() {
        Some("category") => Ok(MenuAvailabilityTarget::CATEGORY),
        Some("item") => Ok(MenuAvailabilityTarget::ITEM),
        Some("ingredient") => Ok(MenuAvailabilityTarget::INGREDIENT),
        _ => Err(EFFECT.into()),
    }
}

fn queue_id(c: &Command) -> String {
    format!("support-menu:{}", step_key(c))
}

fn menu_row(conn: &Connection, target: MenuAvailabilityTarget, id: &str) -> Option<Value> {
    let mut rows = menu::read_cache_rows(conn, target.section)
        .into_iter()
        .filter(|row| {
            row.get("id")
                .or_else(|| row.get("product_id"))
                .and_then(Value::as_str)
                .is_some_and(|value| value.trim() == id)
        });
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

fn menu_state(
    conn: &Connection,
    scope: &Value,
    target: MenuAvailabilityTarget,
    id: &str,
) -> Result<(Value, bool), String> {
    let identity = menu::availability_menu_identity(conn, scope).ok_or(EFFECT)?;
    let row = menu_row(conn, target, id).ok_or(EFFECT)?;
    for (key, owner) in [
        ("organization_id", "organization_id"),
        ("organizationId", "organization_id"),
        ("branch_id", "branch_id"),
        ("branchId", "branch_id"),
    ] {
        if row
            .get(key)
            .is_some_and(|v| !v.is_null() && *v != scope[owner])
        {
            return Err(EFFECT.into());
        }
    }
    Ok((identity, row[target.flag].as_bool().ok_or(EFFECT)?))
}

fn queue_exists(conn: &Connection, c: &Command) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1)",
        [queue_id(c)],
        |row| row.get(0),
    )
    .map_err(guards::error)
}

fn waiting_rows(
    conn: &Connection,
    scope: &guards::Scope,
    scope_data: &Value,
    target: MenuAvailabilityTarget,
    id: &str,
) -> Result<Vec<Value>, String> {
    let not_set_aside = sync_queue::set_aside_exclusion_sql("q");
    let rows = evidence_rows(
        conn,
        &format!(
            "SELECT json_array(id,data,priority,module_type,conflict_strategy,version,status)
             FROM parity_sync_queue q
             WHERE table_name=?1 AND record_id=?2 AND organization_id=?3
               AND operation='UPDATE' AND status IN ('pending','failed','conflict','processing')
               AND {not_set_aside}
             ORDER BY id"
        ),
        params![target.queue_table, id, scope.organization_id],
    )?;
    let mut waiting = Vec::new();
    for mut row in rows {
        let mut payload: Value =
            serde_json::from_str(row[1].as_str().ok_or(EFFECT)?).map_err(|_| EFFECT)?;
        let fields = payload.as_object_mut().ok_or(EFFECT)?;
        if fields
            .get("_menu_scope")
            .is_some_and(|value| value != scope_data)
            || fields
                .get("branch_id")
                .is_some_and(|value| *value != scope_data["branch_id"])
        {
            continue;
        }
        // A processing row may already be on the wire. Let that request finish
        // before offering a support switch that can safely be sent after it.
        let status = row.as_array_mut().ok_or(EFFECT)?.pop().ok_or(EFFECT)?;
        if status == "processing" {
            return Err(EFFECT.into());
        }
        // Queue membership and payload matter. Rescheduling the same update
        // (including pending <-> failed) keeps the approval valid.
        for stamp in [
            "updated_at",
            "updatedAt",
            "sync_state",
            "sync_status",
            "last_synced_at",
            "attempts",
            "retry_count",
            "last_attempt",
            "next_retry_at",
            "retry_delay_ms",
        ] {
            fields.remove(stamp);
        }
        row[1] = payload;
        waiting.push(row);
    }
    Ok(waiting)
}

impl BusinessOwner for MenuAvailability {
    const NAME: &'static str = "menu.set_available";
    const ENTITY_TYPE: &'static str = "menu";
    const TABLES: &'static [&'static str] =
        &["menu_cache", "parity_sync_queue", "recovery_action_log"];
    const UPDATES_ONLY: &'static [&'static str] = &["menu_cache"];
    type Plan = Plan;

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Plan, Value, Option<String>), String> {
        let args = args(c);
        let target = target(&args["target"])?;
        let id = args["target_id"].as_str().ok_or(EFFECT)?;
        let available = args["available"].as_bool().ok_or(EFFECT)?;
        let scope_data = scope_value(scope);
        let (menu_identity, current) = menu_state(conn, &scope_data, target, id)?;
        if current == available || queue_exists(conn, c)? {
            return Err(EFFECT.into());
        }
        let waiting = waiting_rows(conn, scope, &scope_data, target, id)?;
        let evidence = json!({
            "scope": scope_data, "menu": menu_identity, "target": args["target"],
            "id": id, "current": current, "available": available, "waiting": waiting,
        });
        let plan = Plan {
            target,
            id: id.to_owned(),
            available,
            menu_identity,
            waiting,
        };
        Ok((id.to_owned(), plan, evidence, None))
    }

    fn apply(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        plan: &Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        approval.actor(conn, Self::NAME)?;
        for row in &plan.waiting {
            let deleted = conn
                .execute(
                    "DELETE FROM parity_sync_queue WHERE id=?1",
                    [row[0].as_str().ok_or(EFFECT)?],
                )
                .map_err(guards::error)?;
            if deleted != 1 {
                return Err(EFFECT.into());
            }
        }
        let scope_data = scope_value(scope);
        let queue_id = queue_id(c);
        apply_menu_availability(
            conn,
            &scope_data,
            plan.target,
            &plan.id,
            plan.available,
            Some(&queue_id),
        )
        .map_err(|_| EFFECT)?;
        Ok((
            json!([]),
            json!({
                "menu": plan.menu_identity, "scope": scope_data,
                "target": args(c)["target"], "queue_id": queue_id,
            }),
        ))
    }

    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        id: &str,
        evidence: &Value,
    ) -> Result<bool, String> {
        let args = args(c);
        let target = target(&args["target"])?;
        let scope_data = scope_value(scope);
        let (identity, current) = menu_state(conn, &scope_data, target, id)?;
        let available = args["available"].as_bool().ok_or(EFFECT)?;
        let queue_id = queue_id(c);
        if args["target_id"] != id
            || current != available
            || evidence
                != &json!({
                    "menu": identity, "scope": scope_data,
                    "target": args["target"], "queue_id": queue_id,
                })
        {
            return Ok(false);
        }
        let rows = evidence_rows(
            conn,
            "SELECT json_array(table_name,record_id,operation,data,organization_id,
                               priority,module_type,conflict_strategy,version,repair_aggregate_id)
             FROM parity_sync_queue WHERE id=?1",
            [&queue_id],
        )?;
        let mut payload = target.payload(id, available);
        payload["branch_id"] = json!(scope.branch_id);
        payload["_menu_scope"] = scope_data;
        let expected = json!([
            target.queue_table,
            id,
            "UPDATE",
            payload.to_string(),
            scope.organization_id,
            0,
            "catalog",
            "manual",
            1,
            null
        ]);
        Ok(rows.first().is_none_or(|row| *row == expected))
    }

    fn sync_verification(conn: &Connection, c: &Command) -> Result<Option<&'static str>, String> {
        Ok(Some(if queue_exists(conn, c)? {
            "pending"
        } else {
            "acknowledged"
        }))
    }

    fn notify_from_audit(_: &tauri::AppHandle, conn: &Connection, id: &str, evidence: &Value) {
        if menu::availability_menu_identity(conn, &evidence["scope"]).as_ref()
            != Some(&evidence["menu"])
        {
            return;
        }
        if let (Ok(target), Some(queue_id)) =
            (target(&evidence["target"]), evidence["queue_id"].as_str())
        {
            if let Some(updated) = menu_row(conn, target, id) {
                emit_menu_availability(target, id, &updated, queue_id);
            }
        }
    }
}
