use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use uuid::Uuid;

use crate::commands::orders::{driver_return_reset_allowed, reset_order_to_active_in_transaction};
use crate::db::{self, DbState};
use crate::shifts::{open_driver_handins, DriverHandin};
use crate::support::critical_op;

const RETURNS: &str = "/api/pos/delivery-dispatch/returns";
const HANDIN: &str = "/api/pos/delivery-dispatch/handin";
const RECEIPTS: &str = "driver_return_receipt";
pub(crate) const ORDER_METADATA: &str = "driver_return_order_metadata";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const HANDIN_DEBOUNCE: Duration = Duration::from_secs(3);
const ASSIGNMENT_EVENT: &str = "driver_assignments_read";

#[derive(Clone, Debug, Deserialize, Serialize)]
struct DriverAssignment {
    order_id: Uuid,
    earning_id: Uuid,
    driver_staff_id: Uuid,
    staff_shift_id: Uuid,
    assigned_at: DateTime<Utc>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    accepted_at: Option<DateTime<Utc>>,
    has_live_device: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct AssignmentRead {
    server_time: DateTime<Utc>,
    assignments: Vec<DriverAssignment>,
    /// What each driver last said on the phone. The renderer reads it: an older
    /// server sends none, and nothing in it may cost the till its assignments.
    #[serde(default)]
    drivers: Value,
    #[serde(skip_deserializing)]
    received_at_ms: i64,
}

fn read_assignments(response: &Value, received_at_ms: i64) -> Option<AssignmentRead> {
    if response["success"] != true {
        return None;
    }
    let mut read = AssignmentRead::deserialize(response).ok()?;
    read.received_at_ms = received_at_ms;
    Some(read)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    organization: String,
    branch: String,
    terminal: String,
    origin: String,
}

impl Scope {
    fn read(db: &DbState) -> Self {
        let (organization, branch, terminal, origin) =
            crate::commands::modules::current_module_identity(db);
        Self {
            organization,
            branch,
            terminal,
            origin,
        }
    }

    fn key(&self) -> String {
        json!([self.organization, self.branch, self.terminal, self.origin]).to_string()
    }
}

#[derive(Deserialize)]
struct OpenReturn {
    return_id: Uuid,
    order_id: Uuid,
    driver_staff_id: Uuid,
    // An older response omits these. The local assignment cannot supply either
    // as proof of which earning the driver actually returned.
    staff_shift_id: Option<Uuid>,
    earning_id: Option<Uuid>,
    driver_name: String,
    reason: ReturnReason,
    returned_at: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReturnReason {
    WrongAssignment,
    CannotDeliver,
    CustomerUnreachable,
    Other,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Settlement {
    outcome: String,
    reason_code: Option<String>,
    restored_status: Option<String>,
}

impl Settlement {
    fn applied(status: String) -> Self {
        Self {
            outcome: "applied".into(),
            reason_code: None,
            restored_status: Some(status),
        }
    }

    fn refused(code: &'static str) -> Self {
        Self {
            outcome: "refused".into(),
            reason_code: Some(code.into()),
            restored_status: None,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    settlement: Settlement,
    acknowledged: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OrderReturnMetadata<'a> {
    return_id: Uuid,
    order_number: String,
    driver: &'a str,
    reason: ReturnReason,
    returned_at: &'a str,
}

struct ReturnAssignment<'a> {
    return_id: Uuid,
    order_server_id: &'a str,
    driver_staff_id: &'a str,
    staff_shift_id: &'a str,
    earning_server_id: &'a str,
    driver_name: &'a str,
    reason: ReturnReason,
    returned_at: &'a str,
}

fn receipt_key(scope: &Scope, return_id: Uuid) -> String {
    format!("{}:{return_id}", scope.key())
}

fn read_receipt(conn: &Connection, key: &str) -> Result<Option<Receipt>, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT setting_value FROM local_settings WHERE setting_category=?1 AND setting_key=?2",
            params![RECEIPTS, key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string()))
        .transpose()
}

fn write_receipt(conn: &Connection, key: &str, receipt: &Receipt) -> Result<(), String> {
    db::set_setting(
        conn,
        RECEIPTS,
        key,
        &serde_json::to_string(receipt).map_err(|e| e.to_string())?,
    )
}

fn restored_status(details: Option<&str>, plugin: &str, metadata: Option<&str>) -> String {
    let details: Option<Value> = details.and_then(|raw| serde_json::from_str(raw).ok());
    let before = details
        .as_ref()
        .and_then(|v| v["pre_assignment_status"].as_str())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let metadata: Option<Value> = metadata.and_then(|raw| serde_json::from_str(raw).ok());
    let platform = if plugin.trim().is_empty() {
        metadata
            .as_ref()
            .and_then(|value| value.pointer("/food_delivery/platform"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    } else {
        plugin
    };
    if matches!(
        platform.trim().to_ascii_lowercase().as_str(),
        "box" | "box_gr" | "boxgr" | "efood" | "wolt"
    ) {
        if before.as_deref() == Some("pending") {
            "pending"
        } else {
            "confirmed"
        }
        .into()
    } else {
        // Back at the store with no driver, an order that was out for delivery is ready to go
        // again; the server does not reopen a delivered order as out_for_delivery.
        match before.as_deref() {
            Some("out_for_delivery") => "ready".into(),
            Some(value) => value.into(),
            None => "pending".into(),
        }
    }
}

/// Apply one exact assignment return. The caller owns the business DB lock.
/// A refusal makes no write, including to the receipt store.
fn apply_driver_return(
    conn: &Connection,
    scope: &Scope,
    request: &ReturnAssignment<'_>,
    now: &str,
) -> Result<(Settlement, Option<Value>), String> {
    let permit = critical_op::global().try_begin_support(true, None)?;
    let tx = permit.begin_write_nowait(conn)?;
    let key = receipt_key(scope, request.return_id);
    if let Some(receipt) = read_receipt(&tx, &key)? {
        return Ok((receipt.settlement, None));
    }
    let order = tx.query_row(
        "SELECT id, COALESCE(status,'pending'), COALESCE(order_type,'delivery'), COALESCE(plugin,''), ghost_metadata,
                COALESCE(NULLIF(TRIM(display_order_number),''),order_number,id),
                COALESCE(driver_name,'')
         FROM orders WHERE supabase_id=?1 AND organization_id=?2 AND branch_id=?3
           AND server_deleted_at IS NULL",
        params![request.order_server_id, scope.organization, scope.branch],
        |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?, row.get::<_, String>(6)?,
        )),
    ).optional().map_err(|e| e.to_string())?;
    let Some((order, status, kind, plugin, metadata, number, local_driver_name)) = order else {
        return Ok((Settlement::refused("ORDER_NOT_FOUND"), None));
    };
    let status = status.trim().to_ascii_lowercase();
    if matches!(status.as_str(), "cancelled" | "canceled") {
        return Ok((Settlement::refused("ORDER_CANCELLED"), None));
    }
    let earning = tx
        .query_row(
            "SELECT id, supabase_id, driver_id, staff_shift_id, order_details,
                COALESCE(settled,0) OR COALESCE(is_transferred,0)
         FROM driver_earnings WHERE order_id=?1",
            [&order],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((earning, server_id, driver, shift, details, settled)) = earning else {
        return Ok((Settlement::refused("ALREADY_REASSIGNED"), None));
    };
    if driver != request.driver_staff_id
        || shift.as_deref() != Some(request.staff_shift_id)
        || server_id.as_deref() != Some(request.earning_server_id)
    {
        return Ok((Settlement::refused("ALREADY_REASSIGNED"), None));
    }
    if settled
        || !matches!(
            status.as_str(),
            "pending"
                | "confirmed"
                | "preparing"
                | "ready"
                | "out_for_delivery"
                | "delivered"
                | "completed"
        )
    {
        return Ok((Settlement::refused("TILL_REFUSED"), None));
    }
    let target = restored_status(details.as_deref(), &plugin, metadata.as_deref());
    // A correction on an already-closed legacy assignment can have read a
    // closed status. Avoid taking its money while announcing an active order.
    if crate::order_ownership::is_final_order_status(&target)
        || driver_return_reset_allowed(&tx, &order, &target).is_err()
    {
        if permit.is_cancelled() {
            return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
        }
        return Ok((Settlement::refused("TILL_REFUSED"), None));
    }
    let earning_in_flight: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue
           WHERE table_name='driver_earnings' AND record_id=?1 AND status='processing')",
            [&earning],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if earning_in_flight {
        return Err("DRIVER_EARNING_SYNC_IN_PROGRESS".into());
    }
    reset_order_to_active_in_transaction(
        &tx,
        &order,
        &kind,
        &target,
        Some(&scope.terminal),
        now,
        true,
    )?;
    let display_name = if !request.driver_name.trim().is_empty() {
        request.driver_name
    } else if !local_driver_name.trim().is_empty() {
        &local_driver_name
    } else {
        request.driver_staff_id
    };
    let notice = serde_json::to_value(OrderReturnMetadata {
        return_id: request.return_id,
        order_number: number,
        driver: display_name,
        reason: request.reason,
        returned_at: request.returned_at,
    })
    .map_err(|e| e.to_string())?;
    db::set_setting(&tx, ORDER_METADATA, &order, &notice.to_string())?;
    let settlement = Settlement::applied(target);
    write_receipt(
        &tx,
        &key,
        &Receipt {
            settlement: settlement.clone(),
            acknowledged: false,
        },
    )?;
    if permit.is_cancelled() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((settlement, Some(notice)))
}

/// Whether the background tick may talk to the server and write locally.
///
/// It needs no staff sign-in, like Android's `DriverDispatchPoller`. Dispatch
/// trial, 06/12/2026 (findings 6 and 16): with a sign-in condition the tick
/// stopped silently once the sign-in expired or staff signed out, so returns,
/// acceptance lines, the 2-minute notice and the hand-in froze while the till
/// kept selling. Nothing here uses a staff identity: the returns GET is
/// terminal-authenticated, a settle sends `acting_staff_id: null`, the
/// hand-in names no staff, and an applied return keeps its notice in
/// `local_settings` until staff dismiss it.
fn ready(db: &DbState, scope: &Scope) -> bool {
    !critical_op::global().active()
        && crate::commands::settings::try_terminal_connection_stable(db)
        && !scope.organization.is_empty()
        && !scope.branch.is_empty()
        && !scope.terminal.is_empty()
        && Scope::read(db) == *scope
        && crate::read_module_cache(db).is_ok_and(|cache| {
            cache["apiModules"].as_array().is_some_and(|modules| {
                modules
                    .iter()
                    .any(|module| module["module_id"] == "delivery_dispatch")
            })
        })
}

fn is_dispatch_denial(error: &crate::api::AdminFetchError) -> bool {
    error.status() == Some(403)
        && matches!(
            error.code(),
            Some("DISPATCH_NOT_RESPONSIBLE_TERMINAL" | "MODULE_REQUIRED")
        )
}

#[derive(Default)]
pub(crate) struct DispatchTick {
    scope: Option<Scope>,
    returns_blocked_until: Option<Instant>,
    reported_missing_assignment_identity: bool,
    refused: HashMap<Uuid, Settlement>,
    acknowledged: HashMap<String, DriverHandin>,
}

impl DispatchTick {
    pub(crate) async fn run(&mut self, app: &AppHandle, db: &DbState) {
        let scope = Scope::read(db);
        if self.scope.as_ref() != Some(&scope) {
            let _ = app.emit(ASSIGNMENT_EVENT, Option::<AssignmentRead>::None);
            *self = Self {
                scope: Some(scope.clone()),
                ..Self::default()
            };
        }
        if !ready(db, &scope) {
            return;
        }
        if let Ok(conn) = db.conn.try_lock() {
            let _ = prune_closed_return_metadata(&conn, &scope);
        }
        self.poll_returns(app, db, &scope).await;
        self.publish_handins(db, &scope).await;
    }

    async fn poll_returns(&mut self, app: &AppHandle, db: &DbState, scope: &Scope) {
        if self
            .returns_blocked_until
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        // ready() used the non-waiting form of the fetcher's rebind check.
        let response = match crate::admin_fetch_detailed_with_timeout(
            None,
            RETURNS,
            "GET",
            None,
            REQUEST_TIMEOUT,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                let _ = app.emit(ASSIGNMENT_EVENT, Option::<AssignmentRead>::None);
                if is_dispatch_denial(&error) {
                    self.returns_blocked_until = Some(Instant::now() + Duration::from_secs(600));
                }
                return;
            }
        };
        let received_at_ms = Utc::now().timestamp_millis();
        if !ready(db, scope) {
            let _ = app.emit(ASSIGNMENT_EVENT, Option::<AssignmentRead>::None);
            return;
        }
        let _ = app.emit(
            ASSIGNMENT_EVENT,
            read_assignments(&response, received_at_ms),
        );
        let Ok(returns) = serde_json::from_value::<Vec<OpenReturn>>(response["returns"].clone())
        else {
            return;
        };
        let mut pending = {
            let Ok(conn) = db.conn.try_lock() else { return };
            match pending_applied_returns(&conn, scope) {
                Ok(pending) => pending,
                Err(_) => return,
            }
        };
        pending.extend(self.refused.clone());
        for item in returns {
            if pending.contains_key(&item.return_id) {
                continue;
            }
            let (Some(staff_shift_id), Some(earning_id)) = (item.staff_shift_id, item.earning_id)
            else {
                if !self.reported_missing_assignment_identity {
                    tracing::warn!("Dispatch returns response lacks earning_id or staff_shift_id; exact assignment return deferred");
                    self.reported_missing_assignment_identity = true;
                }
                continue;
            };
            if !ready(db, scope) {
                return;
            }
            let applied = {
                let Ok(conn) = db.conn.try_lock() else { return };
                apply_driver_return(
                    &conn,
                    scope,
                    &ReturnAssignment {
                        return_id: item.return_id,
                        order_server_id: &item.order_id.to_string(),
                        driver_staff_id: &item.driver_staff_id.to_string(),
                        staff_shift_id: &staff_shift_id.to_string(),
                        earning_server_id: &earning_id.to_string(),
                        driver_name: &item.driver_name,
                        reason: item.reason,
                        returned_at: &item.returned_at,
                    },
                    &Utc::now().to_rfc3339(),
                )
            };
            match applied {
                Ok((settlement, notice)) => {
                    if let Some(notice) = notice {
                        let _ = app.emit("driver_return_applied", notice);
                    }
                    if settlement.outcome == "refused" {
                        self.refused.insert(item.return_id, settlement.clone());
                    }
                    pending.insert(item.return_id, settlement);
                }
                Err(error) => {
                    tracing::debug!(%error, "Dispatch return deferred");
                    if critical_op::global().active() {
                        return;
                    }
                }
            }
        }
        for (id, settlement) in pending {
            if !ready(db, scope) {
                break;
            }
            let mut body = json!(settlement);
            body["acting_staff_id"] = Value::Null;
            let path = format!("{RETURNS}/{id}/settle");
            match crate::admin_fetch_detailed_with_timeout(
                None,
                &path,
                "POST",
                Some(body),
                REQUEST_TIMEOUT,
            )
            .await
            {
                Ok(response) if response["success"] == true => {
                    self.refused.remove(&id);
                    if settlement.outcome == "applied" && ready(db, scope) {
                        if let Ok(conn) = db.conn.try_lock() {
                            let _ = acknowledge_receipt(&conn, scope, id);
                        }
                    }
                }
                Err(error) if is_dispatch_denial(&error) => {
                    let _ = app.emit(ASSIGNMENT_EVENT, Option::<AssignmentRead>::None);
                    self.returns_blocked_until = Some(Instant::now() + Duration::from_secs(600));
                    break;
                }
                Err(error) if error.is_transport_failure() => break,
                _ => {}
            }
        }
    }

    async fn publish_handins(&mut self, db: &DbState, scope: &Scope) {
        let Some((_, before)) = handin_snapshot(db, scope) else {
            return;
        };
        self.acknowledged
            .retain(|id, _| before.iter().any(|shift| shift.staff_shift_id == *id));
        if !before
            .iter()
            .any(|shift| publication_changed(&self.acknowledged, shift))
        {
            return;
        }
        tokio::time::sleep(HANDIN_DEBOUNCE).await;
        let Some((computed_at, after)) = handin_snapshot(db, scope) else {
            return;
        };
        for shift in after {
            if !publication_changed(&self.acknowledged, &shift) || !before.contains(&shift) {
                continue;
            }
            if !ready(db, scope) {
                break;
            }
            let mut body = json!(shift);
            body["computed_at"] = json!(computed_at);
            match crate::admin_fetch_detailed_with_timeout(
                None,
                HANDIN,
                "POST",
                Some(body),
                REQUEST_TIMEOUT,
            )
            .await
            {
                Ok(response) if response["success"] == true => {
                    self.acknowledged
                        .insert(shift.staff_shift_id.clone(), shift);
                }
                Err(error) if error.is_transport_failure() => break,
                _ => {}
            }
        }
    }
}

fn publication_changed(last: &HashMap<String, DriverHandin>, shift: &DriverHandin) -> bool {
    last.get(&shift.staff_shift_id) != Some(shift)
}

fn handin_snapshot(db: &DbState, scope: &Scope) -> Option<(String, Vec<DriverHandin>)> {
    if !ready(db, scope) {
        return None;
    }
    let conn = db.conn.try_lock().ok()?;
    let permit = critical_op::global().try_begin_support(false, None).ok()?;
    let deadline = Instant::now() + Duration::from_millis(250);
    permit.guard_connection(&conn, deadline);
    let now = Utc::now().to_rfc3339();
    let snapshot = open_driver_handins(&conn, &scope.branch, &scope.terminal, &now);
    conn.progress_handler(0, None::<fn() -> bool>);
    if permit.is_cancelled() || Instant::now() >= deadline {
        None
    } else {
        snapshot.ok().map(|snapshot| (now, snapshot))
    }
}

fn prune_closed_return_metadata(conn: &Connection, scope: &Scope) -> Result<(), String> {
    let predicate = "setting_category=?1 AND EXISTS (
        SELECT 1 FROM orders
        WHERE orders.id=local_settings.setting_key AND organization_id=?2 AND branch_id=?3
          AND (server_deleted_at IS NOT NULL OR lower(status) IN ('completed','delivered','cancelled','canceled','refunded'))
    )";
    let scoped = params![ORDER_METADATA, scope.organization, scope.branch];
    let present: bool = conn
        .query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM local_settings WHERE {predicate})"),
            scoped,
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if present {
        let permit = critical_op::global().try_begin_support(true, None)?;
        let tx = permit.begin_write_nowait(conn)?;
        tx.execute(
            &format!("DELETE FROM local_settings WHERE {predicate}"),
            scoped,
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn pending_applied_returns(
    conn: &Connection,
    scope: &Scope,
) -> Result<HashMap<Uuid, Settlement>, String> {
    let scope_prefix = format!("{}:", scope.key());
    let mut stmt = conn
        .prepare(
            "SELECT substr(setting_key, length(?2)+1), setting_value FROM local_settings
         WHERE setting_category=?1 AND substr(setting_key,1,length(?2))=?2
           AND json_extract(setting_value,'$.acknowledged')=0",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![RECEIPTS, scope_prefix], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut pending = HashMap::new();
    for row in rows {
        let (id, raw) = row.map_err(|e| e.to_string())?;
        let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
        let receipt: Receipt = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        pending.insert(id, receipt.settlement);
    }
    Ok(pending)
}

fn acknowledge_receipt(conn: &Connection, scope: &Scope, id: Uuid) -> Result<(), String> {
    let permit = critical_op::global().try_begin_support(true, None)?;
    let tx = permit.begin_write_nowait(conn)?;
    let key = receipt_key(scope, id);
    if let Some(mut receipt) = read_receipt(&tx, &key)? {
        receipt.acknowledged = true;
        write_receipt(&tx, &key, &receipt)?;
    }
    tx.commit().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::orders::{
        assign_driver_locally, change_order_driver_locally, driver_restore_tests as fixture,
        DriverChangeActor,
    };

    const NOW: &str = "2026-10-07T19:00:00Z";
    const EARNING: &str = "0c9b8a7d-6e5f-4a3b-8c2d-1e0f9a8b7c6d";

    fn assignments_answer() -> Value {
        json!({
            "success": true,
            "server_time": NOW,
            "returns": [],
            "assignments": [{
                "order_id": EARNING,
                "earning_id": EARNING,
                "driver_staff_id": EARNING,
                "staff_shift_id": EARNING,
                "assigned_at": "2026-10-07T20:58:00+02:00",
                "accepted_at": null,
                "has_live_device": true
            }],
        })
    }

    #[test]
    fn parses_assignment_snapshot_and_keeps_the_local_receive_time() {
        let mut response = assignments_answer();
        response["assignments"][0]["accepted_at"] = json!("2026-10-07T18:59:30Z");
        let read = read_assignments(&response, 1234).unwrap();
        let payload = serde_json::to_value(read).unwrap();
        assert_eq!(payload["server_time"], NOW);
        assert_eq!(payload["received_at_ms"], 1234);
        let row = &payload["assignments"][0];
        assert_eq!(row["order_id"], EARNING);
        assert_eq!(row["earning_id"], EARNING);
        assert_eq!(row["driver_staff_id"], EARNING);
        assert_eq!(row["staff_shift_id"], EARNING);
        assert_eq!(row["assigned_at"], "2026-10-07T18:58:00Z");
        assert_eq!(row["accepted_at"], "2026-10-07T18:59:30Z");
        assert_eq!(row["has_live_device"], true);
    }

    #[test]
    fn passes_the_driver_states_on_and_never_loses_the_assignments_over_them() {
        let mut response = assignments_answer();
        let payload = serde_json::to_value(read_assignments(&response, 0).unwrap()).unwrap();
        assert_eq!(payload["drivers"], Value::Null);
        for drivers in [
            json!([{ "staff_id": EARNING, "state": "off_duty" }]),
            json!([{ "staff_id": 1, "state": "unknown later" }]),
            Value::Null,
        ] {
            response["drivers"] = drivers.clone();
            let payload = serde_json::to_value(read_assignments(&response, 0).unwrap()).unwrap();
            assert_eq!(payload["drivers"], drivers);
            assert_eq!(payload["assignments"][0]["order_id"], EARNING);
        }
    }

    #[test]
    fn distinguishes_empty_and_unaccepted_snapshots_from_missing_or_invalid_reads() {
        let mut response = assignments_answer();
        assert!(read_assignments(&response, 0).unwrap().assignments[0]
            .accepted_at
            .is_none());
        response["assignments"][0]
            .as_object_mut()
            .unwrap()
            .remove("accepted_at");
        assert!(read_assignments(&response, 0).is_none());
        response["assignments"] = json!([]);
        assert!(read_assignments(&response, 0)
            .unwrap()
            .assignments
            .is_empty());
        response["success"] = json!(false);
        assert!(read_assignments(&response, 0).is_none());
        response["success"] = json!(true);
        response["server_time"] = json!("invalid");
        assert!(read_assignments(&response, 0).is_none());
        assert!(read_assignments(
            &json!({ "success": true, "server_time": NOW, "returns": [] }),
            0
        )
        .is_none());
    }

    fn scope() -> Scope {
        Scope {
            organization: fixture::ORG.into(),
            branch: fixture::BRANCH.into(),
            terminal: fixture::TERMINAL.into(),
            origin: "test".into(),
        }
    }

    fn request() -> ReturnAssignment<'static> {
        ReturnAssignment {
            return_id: Uuid::new_v4(),
            order_server_id: fixture::REMOTE_ORDER,
            driver_staff_id: "driver-1",
            staff_shift_id: "driver-shift",
            earning_server_id: EARNING,
            driver_name: "Nikos",
            reason: ReturnReason::WrongAssignment,
            returned_at: NOW,
        }
    }

    fn setup_order(status: &str, plugin: Option<&str>) -> Connection {
        let conn = fixture::test_conn();
        fixture::paid_delivery_order(&conn);
        conn.execute(
            "UPDATE orders SET status=?1, plugin=?2 WHERE id=?3",
            params![status, plugin, fixture::ORDER],
        )
        .unwrap();
        conn
    }

    fn assigned(status: &str, plugin: Option<&str>) -> Connection {
        let conn = setup_order(status, plugin);
        assign_driver_locally(&conn, fixture::ORDER, "driver-1", None, NOW).unwrap();
        conn.execute(
            "UPDATE driver_earnings SET supabase_id=?1 WHERE order_id=?2",
            params![EARNING, fixture::ORDER],
        )
        .unwrap();
        conn
    }

    fn before_status(conn: &Connection, order: &str) -> String {
        conn.query_row(
            "SELECT json_extract(order_details, '$.pre_assignment_status') FROM driver_earnings WHERE order_id=?1",
            [order], |row| row.get(0),
        ).unwrap()
    }

    #[test]
    fn ordinary_and_bulk_assignment_capture_each_orders_own_status() {
        let conn = setup_order("preparing", None);
        conn.execute(
            "INSERT INTO orders(id,organization_id,branch_id,terminal_id,items,order_type,status,currency,created_at,updated_at)
             SELECT 'bulk-second',organization_id,branch_id,terminal_id,items,'delivery','ready',currency,created_at,updated_at
             FROM orders WHERE id=?1",
            [fixture::ORDER],
        ).unwrap();
        // Bulk uses the same native entry point once per selected order.
        for (order, before) in [(fixture::ORDER, "preparing"), ("bulk-second", "ready")] {
            assign_driver_locally(&conn, order, "driver-1", None, NOW).unwrap();
            assert_eq!(before_status(&conn, order), before);
        }
    }

    #[test]
    fn change_driver_first_assignment_and_missing_earning_capture_status() {
        let mut conn = setup_order("preparing", None);
        let actor = DriverChangeActor::default();
        change_order_driver_locally(&mut conn, fixture::ORDER, "driver-1", &actor, NOW).unwrap();
        assert_eq!(before_status(&conn, fixture::ORDER), "preparing");
        conn.execute(
            "DELETE FROM driver_earnings WHERE order_id=?1",
            [fixture::ORDER],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET status='ready', driver_id='former-driver' WHERE id=?1",
            [fixture::ORDER],
        )
        .unwrap();
        change_order_driver_locally(&mut conn, fixture::ORDER, "driver-1", &actor, NOW).unwrap();
        assert_eq!(before_status(&conn, fixture::ORDER), "ready");
    }

    #[test]
    fn change_driver_preserves_original_status_and_refuses_old_assignment() {
        let _gate = critical_op::install_test_gate();
        let mut conn = assigned("preparing", None);
        conn.execute(
            "INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
             SELECT 'new-shift','driver-2',role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at
             FROM staff_shifts WHERE id='driver-shift'",
            [],
        ).unwrap();
        change_order_driver_locally(
            &mut conn,
            fixture::ORDER,
            "driver-2",
            &DriverChangeActor::default(),
            NOW,
        )
        .unwrap();
        assert_eq!(before_status(&conn, fixture::ORDER), "preparing");
        let before = conn.total_changes();
        let (outcome, _) = apply_driver_return(&conn, &scope(), &request(), NOW).unwrap();
        assert_eq!(outcome, Settlement::refused("ALREADY_REASSIGNED"));
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn return_restores_phone_legacy_box_and_efood_targets() {
        let _gate = critical_op::install_test_gate();
        for (before, plugin, legacy, current, restored) in [
            ("preparing", None, false, "delivered", "preparing"),
            ("ready", None, true, "completed", "pending"),
            ("ready", Some("box"), false, "delivered", "confirmed"),
            ("ready", Some("box"), true, "delivered", "confirmed"),
            ("pending", Some("efood"), false, "delivered", "pending"),
            ("confirmed", None, false, "preparing", "confirmed"),
            ("out_for_delivery", None, false, "delivered", "ready"),
        ] {
            let conn = assigned(before, plugin);
            conn.execute(
                "UPDATE orders SET status=?1 WHERE id=?2",
                params![current, fixture::ORDER],
            )
            .unwrap();
            if legacy {
                conn.execute("UPDATE driver_earnings SET order_details=NULL", [])
                    .unwrap();
            }
            let (outcome, notice) = apply_driver_return(&conn, &scope(), &request(), NOW).unwrap();
            assert_eq!(outcome, Settlement::applied(restored.into()));
            assert!(notice.is_some());
            let local: (String, Option<String>) = conn
                .query_row(
                    "SELECT status,driver_id FROM orders WHERE id=?1",
                    [fixture::ORDER],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(local, (restored.into(), None));
        }
    }

    #[test]
    fn return_uses_reset_custody_queues_and_replays_durable_receipt_once() {
        let _gate = critical_op::install_test_gate();
        let conn = assigned("preparing", None);
        let request = request();
        let (outcome, notice) = apply_driver_return(&conn, &scope(), &request, NOW).unwrap();
        assert_eq!(outcome, Settlement::applied("preparing".into()));
        assert_eq!(notice.as_ref().unwrap()["driver"], "Nikos");
        assert_eq!(
            db::get_setting(&conn, ORDER_METADATA, fixture::ORDER).unwrap(),
            notice.unwrap().to_string()
        );
        let totals: (i64, i64, i64) = conn.query_row(
            "SELECT (SELECT count(*) FROM driver_earnings),
                    (SELECT count(*) FROM parity_sync_queue WHERE table_name='driver_earnings' AND operation='DELETE'),
                    (SELECT total_card_sales_cents FROM cash_drawer_sessions WHERE id='cashier-drawer')",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(totals, (0, 1, 1075));
        let receipt: (String, Option<String>, Option<String>, String) = conn.query_row(
            "SELECT staff_shift_id,tip_recipient_staff_id,tip_recipient_staff_shift_id,sync_status
             FROM order_payments WHERE id=?1",
            [fixture::PAYMENT], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(
            receipt,
            ("cashier-shift".into(), None, None, "pending".into())
        );
        assert_eq!(
            pending_applied_returns(&conn, &scope())
                .unwrap()
                .get(&request.return_id),
            Some(&outcome)
        );
        acknowledge_receipt(&conn, &scope(), request.return_id).unwrap();
        assert!(pending_applied_returns(&conn, &scope()).unwrap().is_empty());
        let before = conn.total_changes();
        assert_eq!(
            apply_driver_return(&conn, &scope(), &request, NOW).unwrap(),
            (outcome, None)
        );
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn return_refusal_codes_leave_sqlite_unchanged() {
        let _gate = critical_op::install_test_gate();
        for (mutation, code) in [
            ("UPDATE orders SET supabase_id=NULL", "ORDER_NOT_FOUND"),
            ("UPDATE orders SET status='cancelled'", "ORDER_CANCELLED"),
            ("UPDATE orders SET status='refunded'", "TILL_REFUSED"),
            ("DELETE FROM driver_earnings", "ALREADY_REASSIGNED"),
            ("UPDATE driver_earnings SET driver_id='new-driver'", "ALREADY_REASSIGNED"),
            ("UPDATE driver_earnings SET staff_shift_id=NULL", "ALREADY_REASSIGNED"),
            ("UPDATE driver_earnings SET id='new-local-earning',supabase_id='new-earning'", "ALREADY_REASSIGNED"),
            ("UPDATE driver_earnings SET settled=1", "TILL_REFUSED"),
            ("UPDATE driver_earnings SET is_transferred=1", "TILL_REFUSED"),
            ("UPDATE orders SET plugin='box'; UPDATE driver_earnings SET order_details='{ \"pre_assignment_status\": \"pending\" }'", "TILL_REFUSED"),
        ] {
            let conn = assigned("preparing", None);
            conn.execute_batch(mutation).unwrap();
            let before = conn.total_changes();
            assert_eq!(
                apply_driver_return(&conn, &scope(), &request(), NOW).unwrap(),
                (Settlement::refused(code), None),
            );
            assert_eq!(conn.total_changes(), before, "{mutation}");
        }
    }

    #[test]
    fn handin_publication_compares_each_term_and_currency_with_the_last_ack() {
        let conn = assigned("preparing", None);
        let read = || {
            open_driver_handins(&conn, fixture::BRANCH, fixture::TERMINAL, NOW)
                .unwrap()
                .pop()
                .unwrap()
        };
        let first = read();
        let mut last = HashMap::new();
        assert!(publication_changed(&last, &first));
        last.insert(first.staff_shift_id.clone(), first.clone());
        assert!(!publication_changed(&last, &read()));

        conn.execute_batch(
            "UPDATE staff_shifts SET opening_cash_amount_cents=200 WHERE id='driver-shift';
             INSERT INTO shift_expenses(id,staff_shift_id,staff_id,branch_id,expense_type,amount,
                    amount_cents,description,currency,created_at,updated_at)
             SELECT 'expense',id,staff_id,branch_id,'other',2,200,'test','EUR',check_in_time,check_in_time
             FROM staff_shifts WHERE id='driver-shift';"
        ).unwrap();
        let offsetting = read();
        assert_eq!(
            json!(first)["total_cents"],
            json!(offsetting)["total_cents"]
        );
        assert!(publication_changed(&last, &offsetting));
        last.insert(offsetting.staff_shift_id.clone(), offsetting);
        // The till refuses to change a recorded currency (v96 guards). Lift the
        // guards in this scratch database only, to prove the comparison sees it.
        conn.execute_batch(
            "DROP TRIGGER staff_shifts_currency_immutable;
             DROP TRIGGER orders_currency_immutable;
             DROP TRIGGER driver_earnings_currency_immutable;
             DROP TRIGGER shift_expenses_currency_immutable;
             UPDATE staff_shifts SET currency='CHF' WHERE id='driver-shift';
             UPDATE orders SET currency='CHF';
             UPDATE order_payments SET currency='CHF';
             UPDATE driver_earnings SET currency='CHF';
             UPDATE shift_expenses SET currency='CHF';",
        )
        .unwrap();
        assert!(publication_changed(&last, &read()));
    }

    /// Dispatch trial, 06/12/2026 (findings 6 and 16): the tick stopped once
    /// nobody was signed in on the till. It now runs on the terminal's scope
    /// and module mark alone, as on Android; no auth state exists here at all.
    #[test]
    fn background_tick_runs_with_nobody_signed_in() {
        const ORG: &str = "10000000-0000-4000-8000-000000000001";
        const BRANCH: &str = "10000000-0000-4000-8000-000000000002";
        const TERMINAL: &str = "dispatch-till";
        const ADMIN_URL: &str = "https://dispatch-ready.invalid";
        // Other tests open checkouts on the process-wide gate in parallel.
        let _gate = crate::support::critical_op::install_test_gate();
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("organization_id", ORG),
            ("branch_id", BRANCH),
            ("terminal_id", TERMINAL),
            ("admin_dashboard_url", ADMIN_URL),
        ]);
        let test_db = crate::tests::harness::TestDb::open();
        let db = &test_db.state;
        let modules = |ids: &[&str]| {
            crate::core_helpers::write_module_cache(
                db,
                &json!({
                    "storeScopeVersion": 3,
                    "adminDashboardUrl": ADMIN_URL,
                    "organizationId": ORG,
                    "branchId": BRANCH,
                    "terminalId": TERMINAL,
                    "apiModules": ids.iter().map(|id| json!({ "module_id": id })).collect::<Vec<_>>(),
                }),
            )
            .unwrap();
        };
        let scope = Scope::read(db);

        modules(&["delivery", "delivery_dispatch"]);
        assert!(ready(db, &scope), "no sign-in is needed for the tick");

        modules(&["delivery"]);
        assert!(!ready(db, &scope), "the module mark still gates it");

        modules(&["delivery", "delivery_dispatch"]);
        let other_branch = Scope {
            branch: "10000000-0000-4000-8000-000000000009".into(),
            ..scope.clone()
        };
        assert!(
            !ready(db, &other_branch),
            "the till's own scope still gates it"
        );
    }
}
