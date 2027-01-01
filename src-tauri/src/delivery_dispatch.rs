use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;

use crate::commands::orders::{
    assign_driver_locally_with_platform_cash, driver_return_reset_allowed,
    finish_driver_assignment, reset_order_to_active_in_transaction, DriverAssignmentCash,
};
use crate::db::{self, DbState};
use crate::dispatch_ready::{self, LocalOrder, Mode};
use crate::order_ownership::{resolve_audit_actor, resolve_driver_shift_id};
use crate::shifts::{open_driver_handins, DriverHandin};
use crate::support::critical_op;

const RETURNS: &str = "/api/pos/delivery-dispatch/returns";
const HANDIN: &str = "/api/pos/delivery-dispatch/handin";
const RECEIPTS: &str = "driver_return_receipt";
const PICKUPS: &str = "/api/pos/delivery-dispatch/pickups";
const PICKUP_RECEIPTS: &str = "driver_pickup_receipt";
const WRITER_FAILURE_LIMIT: Duration = Duration::from_secs(120);
const PLAN_EVENT: &str = "driver_dispatch_read";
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
pub(crate) struct Scope {
    pub(crate) organization: String,
    pub(crate) branch: String,
    pub(crate) terminal: String,
    pub(crate) origin: String,
}

impl Scope {
    pub(crate) fn read(db: &DbState) -> Self {
        let (organization, branch, terminal, origin) =
            crate::commands::modules::current_module_identity(db);
        Self {
            organization,
            branch,
            terminal,
            origin,
        }
    }

    pub(crate) fn key(&self) -> String {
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

fn read_receipt(conn: &Connection, category: &str, key: &str) -> Result<Option<Receipt>, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT setting_value FROM local_settings WHERE setting_category=?1 AND setting_key=?2",
            params![category, key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string()))
        .transpose()
}

fn write_receipt(
    conn: &Connection,
    category: &str,
    key: &str,
    receipt: &Receipt,
) -> Result<(), String> {
    db::set_setting(
        conn,
        category,
        key,
        &serde_json::to_string(receipt).map_err(|e| e.to_string())?,
    )
}

/// The support writer sets a zero busy timeout on its connection. Restore the
/// business connection's setting before releasing its mutex to a sale.
pub(crate) struct DispatchBusyTimeout<'a> {
    conn: &'a Connection,
    original: Duration,
}

impl<'a> DispatchBusyTimeout<'a> {
    pub(crate) fn nowait(conn: &'a Connection) -> Result<Self, String> {
        let milliseconds = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u64>(0))
            .map_err(|error| error.to_string())?;
        conn.busy_timeout(Duration::ZERO)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            conn,
            original: Duration::from_millis(milliseconds),
        })
    }
}

impl Drop for DispatchBusyTimeout<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.conn.busy_timeout(self.original) {
            tracing::warn!(%error, "Could not restore the business database busy timeout");
        }
    }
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
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let tx = permit.begin_write_nowait(conn)?;
    let key = receipt_key(scope, request.return_id);
    if let Some(receipt) = read_receipt(&tx, RECEIPTS, &key)? {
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
    reset_order_to_active_in_transaction(&tx, &order, &kind, &target, Some(&scope.terminal), now)?;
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
        RECEIPTS,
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
        && has_dispatch_module(db, scope)
}

// A stored pickup, return or hand-in can still be sent. Never resume discovery.
fn settlement_ready(db: &DbState, scope: &Scope) -> bool {
    !critical_op::global().active()
        && crate::commands::settings::try_terminal_connection_stable(db)
        && dispatch_module(db, scope, true) == Some(true)
}

fn dispatch_module(db: &DbState, scope: &Scope, settling: bool) -> Option<bool> {
    if scope.organization.is_empty()
        || scope.branch.is_empty()
        || scope.terminal.is_empty()
        || Scope::read(db) != *scope
    {
        return None;
    }
    let cache = crate::read_module_cache(db).ok()?;
    let modules = cache["apiModules"].as_array()?;
    let enabled = modules
        .iter()
        .any(|module| module["module_id"] == "delivery_dispatch");
    if let Some(ids) = cache["finish_only"].as_array() {
        if ids
            .iter()
            .any(|id| id == "delivery_dispatch" || (enabled && id == "delivery"))
        {
            return Some(settling);
        }
    }
    Some(enabled)
}

pub(crate) fn has_dispatch_module(db: &DbState, scope: &Scope) -> bool {
    dispatch_module(db, scope, false) == Some(true)
}

fn is_dispatch_denial(error: &crate::api::AdminFetchError) -> bool {
    error.status() == Some(403)
        && matches!(
            error.code(),
            Some("DISPATCH_NOT_RESPONSIBLE_TERMINAL" | "MODULE_REQUIRED")
        )
}

#[derive(Deserialize)]
struct OpenPickup {
    pickup_id: Uuid,
    order_id: Uuid,
    driver_staff_id: Uuid,
    staff_shift_id: Uuid,
    // The API already sorts by receipt time, which can differ from phone time.
    #[serde(rename = "picked_up_at")]
    _picked_up_at: DateTime<Utc>,
}

#[derive(Clone, Deserialize, Serialize)]
struct DispatchPlan {
    mode: Mode,
    ready: Vec<PlanReadyOrder>,
    offers: Vec<PlanOffer>,
    waiting: Vec<PlanWaitingOrder>,
    queue: Vec<PlanDriver>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PlanReadyOrder {
    order_id: Uuid,
    ready_at: DateTime<Utc>,
    late: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct PlanOffer {
    driver_staff_id: Uuid,
    reason: String,
    orders: Vec<PlanOfferedOrder>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PlanOfferedOrder {
    order_id: Uuid,
    accepted_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PlanWaitingOrder {
    order_id: Uuid,
    reason: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct PlanDriver {
    staff_id: Uuid,
    since: DateTime<Utc>,
    held: u32,
}

#[derive(Clone, Serialize)]
struct DispatchRead {
    received_at_ms: i64,
    server_time: DateTime<Utc>,
    #[serde(flatten)]
    plan: DispatchPlan,
}

fn read_plan(response: &Value) -> Option<DispatchPlan> {
    serde_json::from_value(response["dispatch"].clone()).ok()
}

fn finish_dispatch(cache: &Value) -> Option<&Value> {
    cache["finish_only"]
        .as_array()?
        .iter()
        .any(|id| id == "delivery_dispatch")
        .then(|| &cache["finish_dispatch"])
        .filter(|events| events.is_object())
}

fn read_pickups(response: &Value) -> Vec<OpenPickup> {
    let Some(events) = finish_dispatch(response) else {
        return serde_json::from_value(response["dispatch"]["pickups"].clone()).unwrap_or_default();
    };
    events["pickups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| OpenPickup::deserialize(item).ok())
        .collect()
}

fn finish_returns(cache: &Value) -> Vec<OpenReturn> {
    let Some(events) = finish_dispatch(cache) else {
        return Vec::new();
    };
    events["returns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let item = OpenReturn::deserialize(row).ok()?;
            DateTime::parse_from_rfc3339(&item.returned_at).ok()?;
            DateTime::parse_from_rfc3339(row["received_at"].as_str()?).ok()?;
            Some(item)
        })
        .collect()
}

fn filter_plan(conn: &Connection, scope: &Scope, plan: &mut DispatchPlan) {
    let mut eligible = HashMap::new();
    let mut allowed = |id: Uuid| {
        *eligible.entry(id).or_insert_with(|| {
            LocalOrder::read(conn, scope, &id.to_string(), true)
                .ok()
                .flatten()
                .is_some_and(|order| {
                    order.active_delivery()
                        && order.driver_id.is_none()
                        && order.earning_id.is_none()
                        && order.permits_store_driver()
                })
        })
    };
    plan.ready.retain(|order| allowed(order.order_id));
    plan.waiting.retain(|order| allowed(order.order_id));
    for offer in &mut plan.offers {
        offer.orders.retain(|order| allowed(order.order_id));
    }
    plan.offers.retain(|offer| !offer.orders.is_empty());
}

struct PickupAssignment<'a> {
    id: Uuid,
    order_server_id: &'a str,
    driver_id: &'a str,
    shift_id: &'a str,
}

type DriverAssignmentWrite = (String, Option<String>, String, Option<String>);

enum PickupAttempt {
    Applied(Option<DriverAssignmentWrite>),
    Refused(&'static str, PickupNotice),
    WriterFailed(String, PickupNotice),
}

struct PickupNotice {
    order_number: String,
    driver_name: String,
}

impl PickupNotice {
    fn read(conn: &Connection, scope: &Scope, pickup: &PickupAssignment<'_>, number: &str) -> Self {
        let driver_name = conn
            .query_row(
                "SELECT NULLIF(TRIM(staff_name),'') FROM staff_shifts
             WHERE id=?1 AND staff_id=?2 AND branch_id=?3 AND terminal_id=?4",
                params![
                    pickup.shift_id,
                    pickup.driver_id,
                    scope.branch,
                    scope.terminal
                ],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_else(|_| pickup.driver_id.to_owned());
        Self {
            order_number: number.to_owned(),
            driver_name,
        }
    }
}

fn pickup_applied() -> Settlement {
    Settlement {
        outcome: "applied".into(),
        reason_code: None,
        restored_status: None,
    }
}

fn pickup_writer_deferred(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.contains(crate::sync_queue::SYNC_QUEUE_FULL)
        || error.contains(crate::sync_queue::SYNC_QUEUE_CONFLICTS_FULL)
        || error.contains("EDIT_LOCAL_STORAGE_BUSY")
        || error.contains("EDIT_LOCAL_STORAGE_LOCKED")
        || lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("database schema is locked")
        || lower.contains("database is busy")
        || lower.contains("sqlite_busy")
        || lower.contains("sqlite_locked")
        || lower.contains("interrupted")
}

/// The writer and successful receipt have one commit. The receipt is checked
/// before looking at mutable order data, including on replay after restart.
fn apply_pickup(
    conn: &Connection,
    scope: &Scope,
    pickup: &PickupAssignment<'_>,
    now: &str,
    signed_in_staff: impl FnOnce(&Connection) -> Option<String>,
) -> Result<PickupAttempt, String> {
    let permit = critical_op::global().try_begin_support(true, None)?;
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let tx = permit.begin_write_nowait(conn)?;
    let key = receipt_key(scope, pickup.id);
    if read_receipt(&tx, PICKUP_RECEIPTS, &key)?.is_some() {
        return Ok(PickupAttempt::Applied(None));
    }
    let order = LocalOrder::read(&tx, scope, pickup.order_server_id, true)?;
    let notice = || {
        PickupNotice::read(
            &tx,
            scope,
            pickup,
            order
                .as_ref()
                .map_or(pickup.order_server_id, |order| &order.number),
        )
    };
    let refused = |code| Ok(PickupAttempt::Refused(code, notice()));
    let Some(order) = order.as_ref() else {
        return refused("ORDER_NOT_FOUND");
    };
    if order.cancelled {
        return refused("ORDER_CANCELLED");
    }

    let mut assignment = None;
    if order.earning_id.is_some() || order.driver_id.is_some() {
        // Some older imports have only one of the two records. If both exist,
        // both must point to this pickup's driver and shift.
        let same_earning = order.earning_id.is_none()
            || (order.earning_driver.as_deref() == Some(pickup.driver_id)
                && order.earning_shift.as_deref() == Some(pickup.shift_id));
        let same_order_driver = order.driver_id.is_none()
            || (order.driver_id.as_deref() == Some(pickup.driver_id)
                && order.shift_id.as_deref() == Some(pickup.shift_id));
        if !same_earning || !same_order_driver {
            return refused("ALREADY_ASSIGNED");
        }
    } else {
        if !order.permits_store_driver() {
            return refused("PLATFORM_FLEET");
        }
        if !order.active_delivery() {
            return refused("TILL_REFUSED");
        }
        let active_shift = resolve_driver_shift_id(&tx, pickup.driver_id, None)?;
        // The writer's historical shift lookup treats a failed read as no
        // shift. A second, fallible read also checks this assignment's scope.
        let shift_on_till: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM staff_shifts
             WHERE id=?1 AND staff_id=?2 AND branch_id=?3 AND terminal_id=?4
               AND role_type='driver' AND status='active')",
                params![
                    pickup.shift_id,
                    pickup.driver_id,
                    scope.branch,
                    scope.terminal
                ],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if permit.is_cancelled() {
            return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
        }
        if !shift_on_till || active_shift.as_deref() != Some(pickup.shift_id) {
            return refused("SHIFT_CLOSED");
        }
        let syncing_earning: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM parity_sync_queue
             WHERE table_name='driver_earnings' AND status='processing' AND organization_id=?3
               AND CASE WHEN json_valid(data) THEN
                   coalesce(json_extract(data,'$.order_id'),json_extract(data,'$.orderId'))
                     IN (?1,?2) ELSE 0 END)",
                params![order.id, pickup.order_server_id, scope.organization],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if syncing_earning {
            return Err("DRIVER_EARNING_SYNC_IN_PROGRESS".into());
        }
        let signed_in_staff = signed_in_staff(&tx);
        let actor = resolve_audit_actor(&tx, signed_in_staff.as_deref());
        match assign_driver_locally_with_platform_cash(
            &tx,
            &order.id,
            pickup.driver_id,
            None,
            now,
            DriverAssignmentCash::Direct {
                actor: actor.staff_id.as_deref(),
            },
        ) {
            Ok(written) if written.0 == order.id => assignment = Some(written),
            Ok(_) => {
                return Ok(PickupAttempt::WriterFailed(
                    "ORDER_ID_MISMATCH".into(),
                    notice(),
                ))
            }
            Err(error) if permit.is_cancelled() || pickup_writer_deferred(&error) => {
                return Err(error)
            }
            Err(error) => return Ok(PickupAttempt::WriterFailed(error, notice())),
        }
    }
    write_receipt(
        &tx,
        PICKUP_RECEIPTS,
        &key,
        &Receipt {
            settlement: pickup_applied(),
            acknowledged: false,
        },
    )?;
    if permit.is_cancelled() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(PickupAttempt::Applied(assignment))
}

fn writer_failure_refusal(
    failures: &mut HashMap<Uuid, Instant>,
    id: Uuid,
    now: Instant,
) -> Option<&'static str> {
    (now.duration_since(*failures.entry(id).or_insert(now)) >= WRITER_FAILURE_LIMIT)
        .then_some("TILL_REFUSED")
}

fn clear_reads(app: &AppHandle) {
    let _ = app.emit(ASSIGNMENT_EVENT, Option::<AssignmentRead>::None);
    let _ = app.emit(PLAN_EVENT, Option::<DispatchRead>::None);
}

#[derive(Default)]
pub(crate) struct DispatchTick {
    scope: Option<Scope>,
    returns_blocked_until: Option<Instant>,
    reported_missing_assignment_identity: bool,
    refused: HashMap<Uuid, Settlement>,
    acknowledged: HashMap<String, DriverHandin>,
    refused_pickups: HashMap<Uuid, (&'static str, PickupNotice)>,
    pickup_failures: HashMap<Uuid, Instant>,
    finished_events: HashSet<Uuid>,
    forget_ready_mode: bool,
}

impl DispatchTick {
    pub(crate) async fn run(&mut self, app: &AppHandle, db: &DbState) {
        let scope = Scope::read(db);
        if self.scope.as_ref() != Some(&scope) {
            clear_reads(app);
            *self = Self {
                scope: Some(scope.clone()),
                ..Self::default()
            };
        }
        if dispatch_module(db, &scope, false) == Some(false) {
            self.forget_ready_mode = true;
            dispatch_ready::deny_mode(&scope);
            clear_reads(app);
        }
        self.clear_denied_mode(app, db, &scope);
        if !ready(db, &scope) {
            if settlement_ready(db, &scope) && !self.returns_blocked() {
                self.settle_pending(app, db, &scope).await;
            }
            return;
        }
        if let Ok(conn) = db.conn.try_lock() {
            let _ = prune_closed_return_metadata(&conn, &scope);
        }
        if !self.forget_ready_mode && !self.returns_blocked() {
            self.publish_marks(app, db, &scope).await;
        }
        self.poll_returns(app, db, &scope).await;
        self.publish_handins(db, &scope).await;
    }

    fn returns_blocked(&self) -> bool {
        self.returns_blocked_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn clear_denied_mode(&mut self, app: &AppHandle, db: &DbState, scope: &Scope) {
        if !self.forget_ready_mode {
            return;
        }
        let event = {
            let Ok(conn) = db.conn.try_lock() else { return };
            let Ok(changed) = dispatch_ready::save_settings(&conn, scope, None) else {
                return;
            };
            self.forget_ready_mode = false;
            changed
                .then(|| dispatch_ready::state(&conn, scope, Mode::Manual).ok())
                .flatten()
        };
        if let Some(event) = event {
            let _ = app.emit(dispatch_ready::READY_EVENT, event);
        }
    }

    fn deny_reads(&mut self, app: &AppHandle, db: &DbState, scope: &Scope) {
        clear_reads(app);
        self.returns_blocked_until = Some(Instant::now() + Duration::from_secs(600));
        self.forget_ready_mode = true;
        dispatch_ready::deny_mode(scope);
        self.clear_denied_mode(app, db, scope);
    }

    async fn publish_marks(&mut self, app: &AppHandle, db: &DbState, scope: &Scope) {
        if !ready(db, scope) {
            return;
        }
        let sent_at = Utc::now();
        let prepared = {
            let Ok(conn) = db.conn.try_lock() else { return };
            dispatch_ready::prepare_marks(&conn, scope, sent_at)
        };
        let Ok((marks, changed)) = prepared else {
            return;
        };
        if let Some(changed) = changed {
            let _ = app.emit(dispatch_ready::READY_EVENT, changed);
        }
        if marks.is_empty() || !ready(db, scope) {
            return;
        }
        let result = crate::admin_fetch_detailed_with_timeout(
            None,
            dispatch_ready::READY_ROUTE,
            "POST",
            Some(json!({ "sent_at": sent_at, "marks": marks })),
            REQUEST_TIMEOUT,
        )
        .await;
        if Scope::read(db) != *scope {
            return;
        }
        match result {
            Ok(response) if response["success"] == true && ready(db, scope) => {
                if let Ok(results) = serde_json::from_value(response["results"].clone()) {
                    if let Ok(conn) = db.conn.try_lock() {
                        let _ = dispatch_ready::apply_mark_results(&conn, scope, &marks, results);
                    }
                }
            }
            Err(error) if is_dispatch_denial(&error) => self.deny_reads(app, db, scope),
            Err(error)
                if error.status() == Some(403) && error.code() == Some("DISPATCH_DISABLED") =>
            {
                self.forget_ready_mode = true;
                dispatch_ready::deny_mode(scope);
                self.clear_denied_mode(app, db, scope);
            }
            _ => {}
        }
    }

    fn emit_reads(
        &mut self,
        app: &AppHandle,
        db: &DbState,
        scope: &Scope,
        response: &Value,
        received_at_ms: i64,
    ) {
        let assignments = read_assignments(response, received_at_ms);
        let plan = read_plan(response);
        let (dispatch, changed) = if let Ok(conn) = db.conn.try_lock() {
            let mut config = dispatch_ready::settings(&conn, scope);
            if let Some(plan) = &plan {
                config.mode = plan.mode;
            } else if response["success"] == true && response.get("dispatch").is_none() {
                // The older endpoint has no dispatch mode. A null from the
                // newer endpoint represents a failed read and keeps the mode.
                config.mode = Mode::Manual;
            }
            let changed = if response["success"] == true {
                let config = (config != dispatch_ready::Settings::default()).then_some(&config);
                dispatch_ready::save_settings(&conn, scope, config)
                    .ok()
                    .inspect(|_| self.forget_ready_mode = false)
                    .filter(|changed| *changed)
                    .and_then(|_| {
                        let mode = config.map_or(Mode::Manual, |config| config.mode);
                        dispatch_ready::state(&conn, scope, mode).ok()
                    })
            } else {
                None
            };
            let dispatch = assignments
                .as_ref()
                .zip(plan)
                .and_then(|(assignments, mut plan)| {
                    let permit = critical_op::global().try_begin_support(false, None).ok()?;
                    let deadline = Instant::now() + Duration::from_millis(250);
                    permit.guard_connection(&conn, deadline).ok()?;
                    if plan.mode == Mode::Manual {
                        plan.ready.clear();
                        plan.offers.clear();
                        plan.waiting.clear();
                        plan.queue.clear();
                    } else {
                        filter_plan(&conn, scope, &mut plan);
                    }
                    crate::sqlite_progress::clear(&conn);
                    (!permit.is_cancelled() && Instant::now() < deadline).then_some(DispatchRead {
                        received_at_ms,
                        server_time: assignments.server_time,
                        plan,
                    })
                });
            (dispatch, changed)
        } else {
            (None, None)
        };
        let _ = app.emit(ASSIGNMENT_EVENT, assignments);
        let _ = app.emit(PLAN_EVENT, dispatch);
        if let Some(changed) = changed {
            let _ = app.emit(dispatch_ready::READY_EVENT, changed);
        }
    }

    async fn process_pickups(
        &mut self,
        app: &AppHandle,
        db: &DbState,
        scope: &Scope,
        pickups: Option<Vec<OpenPickup>>,
        finishing: bool,
    ) {
        let mut pending = {
            let Ok(conn) = db.conn.try_lock() else { return };
            let Ok(receipts) = pending_receipts(&conn, scope, PICKUP_RECEIPTS) else {
                return;
            };
            receipts
        };
        let can_apply = if finishing { settlement_ready } else { ready };
        if let Some(ref pickups) = pickups {
            let open: HashSet<_> = pickups.iter().map(|pickup| pickup.pickup_id).collect();
            self.pickup_failures.retain(|id, _| open.contains(id));
        }
        let mut deferred_orders = HashSet::new();
        for item in pickups.unwrap_or_default() {
            if (finishing && self.finished_events.contains(&item.pickup_id))
                || pending.contains_key(&item.pickup_id)
                || self.refused_pickups.contains_key(&item.pickup_id)
                || deferred_orders.contains(&item.order_id)
            {
                continue;
            }
            if !can_apply(db, scope) {
                return;
            }
            let order = item.order_id.to_string();
            let driver = item.driver_staff_id.to_string();
            let shift = item.staff_shift_id.to_string();
            let attempt = {
                let Ok(conn) = db.conn.try_lock() else { break };
                apply_pickup(
                    &conn,
                    scope,
                    &PickupAssignment {
                        id: item.pickup_id,
                        order_server_id: &order,
                        driver_id: &driver,
                        shift_id: &shift,
                    },
                    &Utc::now().to_rfc3339(),
                    |conn| {
                        app.try_state::<crate::auth::AuthState>().and_then(|auth| {
                            crate::auth::get_session_json_in_connection(&auth, conn)
                                ["databaseStaffId"]
                                .as_str()
                                .map(str::to_owned)
                        })
                    },
                )
            };
            match attempt {
                Ok(PickupAttempt::Applied(assignment)) => {
                    self.pickup_failures.remove(&item.pickup_id);
                    pending.insert(item.pickup_id, pickup_applied());
                    if let Some(assignment) = assignment {
                        // Use the existing print worker path after releasing
                        // the transaction; printing never holds up this tick.
                        let scope = scope.clone();
                        let _print = tauri::async_runtime::spawn_blocking(move || {
                            let app = crate::main_thread::shared();
                            let db = app.state::<DbState>();
                            if Scope::read(&db) == scope {
                                let local_id = assignment.0.clone();
                                finish_driver_assignment(
                                    &db,
                                    app,
                                    &local_id,
                                    &driver,
                                    None,
                                    assignment,
                                    |event, payload| {
                                        let _ = crate::main_thread::emit(event, payload);
                                    },
                                );
                            }
                        });
                    }
                }
                Ok(PickupAttempt::Refused(reason, notice)) => {
                    self.pickup_failures.remove(&item.pickup_id);
                    self.refused_pickups
                        .insert(item.pickup_id, (reason, notice));
                }
                Ok(PickupAttempt::WriterFailed(error, notice)) => {
                    tracing::debug!(%error, "Dispatch pickup assignment failed");
                    if let Some(reason) = writer_failure_refusal(
                        &mut self.pickup_failures,
                        item.pickup_id,
                        Instant::now(),
                    ) {
                        self.pickup_failures.remove(&item.pickup_id);
                        self.refused_pickups
                            .insert(item.pickup_id, (reason, notice));
                    } else {
                        deferred_orders.insert(item.order_id);
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "Dispatch pickup deferred");
                    self.pickup_failures.remove(&item.pickup_id);
                    deferred_orders.insert(item.order_id);
                }
            }
        }
        pending.extend(
            self.refused_pickups
                .iter()
                .map(|(&id, &(reason, _))| (id, Settlement::refused(reason))),
        );
        for (id, settlement) in pending {
            if !settlement_ready(db, scope) {
                break;
            }
            let path = format!("{PICKUPS}/{id}/settle");
            let mut body = json!({ "outcome": settlement.outcome });
            if let Some(code) = &settlement.reason_code {
                body["reason_code"] = json!(code);
            }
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
                    if finishing {
                        self.finished_events.insert(id);
                    }
                    if let Some((reason, notice)) = self.refused_pickups.remove(&id) {
                        // The in-flight entry delivers the notice once, even
                        // if the successful settle reply was lost and retried.
                        // Settled pickups are absent from a fresh returns read.
                        if reason != "ORDER_CANCELLED"
                            && response["outcome"] == "refused"
                            && Scope::read(db) == *scope
                        {
                            let _ = app.emit(
                                "driver_pickup_refused",
                                json!({
                                    "order_number": notice.order_number,
                                    "driver_name": notice.driver_name,
                                    "reason_code": reason,
                                }),
                            );
                        }
                    }
                    if settlement.outcome == "applied" && settlement_ready(db, scope) {
                        if let Ok(conn) = db.conn.try_lock() {
                            let _ = acknowledge_dispatch_receipt(&conn, scope, PICKUP_RECEIPTS, id);
                        }
                    }
                }
                Err(error) if is_dispatch_denial(&error) => {
                    if Scope::read(db) == *scope {
                        self.deny_reads(app, db, scope);
                    }
                    break;
                }
                Err(error) if error.is_transport_failure() => break,
                _ => {}
            }
        }
    }

    async fn settle_pending(&mut self, app: &AppHandle, db: &DbState, scope: &Scope) {
        let cache = crate::read_module_cache(db).unwrap_or_default();
        let returns = finish_returns(&cache);
        // A cached reply can outlive a successful settlement.
        let pickups = read_pickups(&cache);
        self.finished_events.retain(|id| {
            returns.iter().any(|r| r.return_id == *id) || pickups.iter().any(|p| p.pickup_id == *id)
        });
        self.process_pickups(app, db, scope, Some(pickups), true)
            .await;
        if !self.returns_blocked() {
            self.process_returns(app, db, scope, returns, true).await;
        }
        self.publish_handins(db, scope).await;
    }

    async fn poll_returns(&mut self, app: &AppHandle, db: &DbState, scope: &Scope) {
        if self.returns_blocked() || !ready(db, scope) {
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
                clear_reads(app);
                if is_dispatch_denial(&error) && Scope::read(db) == *scope {
                    self.deny_reads(app, db, scope);
                }
                return;
            }
        };
        let received_at_ms = Utc::now().timestamp_millis();
        if !ready(db, scope) {
            clear_reads(app);
            return;
        }
        self.emit_reads(app, db, scope, &response, received_at_ms);
        if response["success"] == true {
            let pickups = response["dispatch"]["pickups"]
                .is_array()
                .then(|| read_pickups(&response));
            self.process_pickups(app, db, scope, pickups, false).await;
        }
        if self.returns_blocked() {
            return;
        }
        let Ok(returns) = serde_json::from_value::<Vec<OpenReturn>>(response["returns"].clone())
        else {
            return;
        };
        self.process_returns(app, db, scope, returns, false).await;
    }

    async fn process_returns(
        &mut self,
        app: &AppHandle,
        db: &DbState,
        scope: &Scope,
        returns: Vec<OpenReturn>,
        finishing: bool,
    ) {
        let can_apply = if finishing { settlement_ready } else { ready };
        let mut pending = {
            let Ok(conn) = db.conn.try_lock() else { return };
            match pending_applied_returns(&conn, scope) {
                Ok(pending) => pending,
                Err(_) => return,
            }
        };
        pending.extend(self.refused.clone());
        for item in returns {
            if pending.contains_key(&item.return_id)
                || (finishing && self.finished_events.contains(&item.return_id))
            {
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
            if !can_apply(db, scope) {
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
        self.settle_returns(app, db, scope, pending, finishing)
            .await;
    }

    async fn settle_returns(
        &mut self,
        app: &AppHandle,
        db: &DbState,
        scope: &Scope,
        pending: HashMap<Uuid, Settlement>,
        finishing: bool,
    ) {
        for (id, settlement) in pending {
            if !settlement_ready(db, scope) {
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
                    if finishing {
                        self.finished_events.insert(id);
                    }
                    self.refused.remove(&id);
                    if settlement.outcome == "applied" && settlement_ready(db, scope) {
                        if let Ok(conn) = db.conn.try_lock() {
                            let _ = acknowledge_receipt(&conn, scope, id);
                        }
                    }
                }
                Err(error) if is_dispatch_denial(&error) => {
                    if Scope::read(db) == *scope {
                        self.deny_reads(app, db, scope);
                    }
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
            if !settlement_ready(db, scope) {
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
                Err(error)
                    if refused_handin(&error)
                        && dispatch_module(db, scope, false) == Some(false) =>
                {
                    // Reconsider only a changed settlement, not the same refusal every tick.
                    self.acknowledged
                        .insert(shift.staff_shift_id.clone(), shift);
                }
                Err(error) if error.is_transport_failure() => break,
                _ => {}
            }
        }
    }
}

fn refused_handin(error: &crate::api::AdminFetchError) -> bool {
    error.status() == Some(409)
        && error.app_error_field("error").and_then(Value::as_str) == Some("SHIFT_NOT_OPEN_HERE")
}

fn publication_changed(last: &HashMap<String, DriverHandin>, shift: &DriverHandin) -> bool {
    last.get(&shift.staff_shift_id) != Some(shift)
}

fn handins_for_publication(
    conn: &Connection,
    scope: &Scope,
    now: &str,
    finishing: bool,
) -> Result<Vec<DriverHandin>, String> {
    let mut handins = open_driver_handins(conn, &scope.branch, &scope.terminal, now)?;
    if finishing {
        // Card-only deliveries also need a hand-in.
        let mut eligible = conn
            .prepare(
                "SELECT EXISTS(SELECT 1 FROM driver_earnings de
             JOIN orders o ON o.id=de.order_id
             JOIN staff_shifts s ON s.id=de.staff_shift_id AND s.staff_id=de.driver_id
             WHERE de.staff_shift_id=?1 AND o.organization_id=?2 AND o.branch_id=?3
               AND o.order_type='delivery'
               AND o.status NOT IN ('cancelled','canceled') AND COALESCE(o.is_test,0)=0
               AND COALESCE(de.settled,0)=0 AND COALESCE(de.is_transferred,0)=0)",
            )
            .map_err(|error| error.to_string())?;
        handins.retain(|shift| {
            eligible
                .query_row(
                    params![shift.staff_shift_id, scope.organization, scope.branch],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
        });
    }
    Ok(handins)
}

fn handin_snapshot(db: &DbState, scope: &Scope) -> Option<(String, Vec<DriverHandin>)> {
    let finishing = !dispatch_module(db, scope, false)?;
    if !settlement_ready(db, scope) {
        return None;
    }
    let conn = db.conn.try_lock().ok()?;
    let permit = critical_op::global().try_begin_support(false, None).ok()?;
    let deadline = Instant::now() + Duration::from_millis(250);
    permit.guard_connection(&conn, deadline).ok()?;
    let now = Utc::now().to_rfc3339();
    let snapshot = handins_for_publication(&conn, scope, &now, finishing);
    crate::sqlite_progress::clear(&conn);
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
        let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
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
    pending_receipts(conn, scope, RECEIPTS)
}

fn pending_receipts(
    conn: &Connection,
    scope: &Scope,
    category: &str,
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
        .query_map(params![category, scope_prefix], |row| {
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
    acknowledge_dispatch_receipt(conn, scope, RECEIPTS, id)
}

fn acknowledge_dispatch_receipt(
    conn: &Connection,
    scope: &Scope,
    category: &str,
    id: Uuid,
) -> Result<(), String> {
    let permit = critical_op::global().try_begin_support(true, None)?;
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let tx = permit.begin_write_nowait(conn)?;
    let key = receipt_key(scope, id);
    if let Some(mut receipt) = read_receipt(&tx, category, &key)? {
        if !receipt.acknowledged {
            receipt.acknowledged = true;
            write_receipt(&tx, category, &key, &receipt)?;
        }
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

    fn pickup() -> PickupAssignment<'static> {
        PickupAssignment {
            id: Uuid::new_v4(),
            order_server_id: fixture::REMOTE_ORDER,
            driver_id: "driver-1",
            shift_id: "driver-shift",
        }
    }

    #[test]
    fn finish_dispatch_replays_one_pickup_and_one_return_of_25() {
        let _gate = critical_op::install_test_gate();
        let conn = setup_order("preparing", None);
        let driver = Uuid::new_v4();
        let shift = Uuid::new_v4();
        conn.execute(
            "UPDATE staff_shifts SET id=?1, staff_id=?2 WHERE role_type='driver'",
            params![shift.to_string(), driver.to_string()],
        )
        .unwrap();
        conn.execute_batch("UPDATE orders SET total_amount=25,total_amount_cents=2500,subtotal=24.25,subtotal_cents=2425;
            UPDATE order_payments SET amount=25,amount_cents=2500;
            UPDATE cash_drawer_sessions SET total_card_sales=25,total_card_sales_cents=2500;").unwrap();
        let cache = json!({"finish_only":["delivery_dispatch"],"finish_dispatch":{
            "pickups":[null,{"pickup_id":Uuid::new_v4(),"order_id":fixture::REMOTE_ORDER,
                "driver_staff_id":driver,"staff_shift_id":shift,"picked_up_at":NOW}],
            "returns":[{},{"return_id":Uuid::new_v4(),"order_id":fixture::REMOTE_ORDER,
                "driver_staff_id":driver,"staff_shift_id":shift,"earning_id":EARNING,
                "driver_name":"Nikos","reason":"wrong_assignment","returned_at":NOW,"received_at":NOW}]
        }});
        for first in [true, false] {
            let pickups = read_pickups(&cache);
            assert_eq!(pickups.len(), 1);
            let item = &pickups[0];
            let attempt = apply_pickup(
                &conn,
                &scope(),
                &PickupAssignment {
                    id: item.pickup_id,
                    order_server_id: &item.order_id.to_string(),
                    driver_id: &item.driver_staff_id.to_string(),
                    shift_id: &item.staff_shift_id.to_string(),
                },
                NOW,
                |_| None,
            )
            .unwrap();
            assert!(matches!(attempt, PickupAttempt::Applied(Some(_))) == first);
            if first {
                assert_eq!(
                    conn.execute("UPDATE driver_earnings SET supabase_id=?1", [EARNING])
                        .unwrap(),
                    1
                );
            }
            let mut returns = finish_returns(&cache);
            assert_eq!(returns.len(), 1);
            let item = returns.pop().unwrap();
            let (result, notice) = apply_driver_return(
                &conn,
                &scope(),
                &ReturnAssignment {
                    return_id: item.return_id,
                    order_server_id: &item.order_id.to_string(),
                    driver_staff_id: &item.driver_staff_id.to_string(),
                    staff_shift_id: &item.staff_shift_id.unwrap().to_string(),
                    earning_server_id: &item.earning_id.unwrap().to_string(),
                    driver_name: &item.driver_name,
                    reason: item.reason,
                    returned_at: &item.returned_at,
                },
                NOW,
            )
            .unwrap();
            assert_eq!(result.outcome, "applied");
            assert_eq!(notice.is_some(), first);
        }
        assert_eq!(
            conn.query_row(
                "SELECT total_card_sales_cents FROM cash_drawer_sessions",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2500
        );
    }

    #[test]
    fn pickup_commits_one_earning_and_one_receipt_and_replays_without_another_write() {
        let _gate = critical_op::install_test_gate();
        let conn = setup_order("preparing", None);
        conn.busy_timeout(Duration::from_millis(5000)).unwrap();
        let scope = scope();
        let pickup = pickup();
        assert!(matches!(
            apply_pickup(&conn, &scope, &pickup, NOW, |_| None).unwrap(),
            PickupAttempt::Applied(Some(_))
        ));
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM driver_earnings),
                    (SELECT count(*) FROM local_settings WHERE setting_category=?1)",
                [PICKUP_RECEIPTS],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 1));
        let timeout = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u64>(0))
            .unwrap();
        assert_eq!(timeout, 5000);
        assert_eq!(
            pending_receipts(&conn, &scope, PICKUP_RECEIPTS)
                .unwrap()
                .get(&pickup.id),
            Some(&pickup_applied())
        );
        let before = conn.total_changes();
        assert!(matches!(
            apply_pickup(&conn, &scope, &pickup, NOW, |_| None).unwrap(),
            PickupAttempt::Applied(None)
        ));
        assert_eq!(before, conn.total_changes());
        acknowledge_dispatch_receipt(&conn, &scope, PICKUP_RECEIPTS, pickup.id).unwrap();
        assert!(pending_receipts(&conn, &scope, PICKUP_RECEIPTS)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn pickup_recognizes_the_existing_driver_and_shift_before_checking_status() {
        let _gate = critical_op::install_test_gate();
        let conn = assigned("preparing", None);
        assert!(matches!(
            apply_pickup(&conn, &scope(), &pickup(), NOW, |_| None).unwrap(),
            PickupAttempt::Applied(None)
        ));
        let count: i64 = conn
            .query_row("SELECT count(*) FROM driver_earnings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let mut another = pickup();
        another.driver_id = "driver-2";
        let before = conn.total_changes();
        assert!(matches!(
            apply_pickup(&conn, &scope(), &another, NOW, |_| None).unwrap(),
            PickupAttempt::Refused("ALREADY_ASSIGNED", _)
        ));
        assert_eq!(before, conn.total_changes());
    }

    #[test]
    fn pickup_checks_order_scope_cancellation_and_the_active_driver_shift() {
        let _gate = critical_op::install_test_gate();
        for (mutation, reason) in [
            ("UPDATE orders SET supabase_id=NULL", "ORDER_NOT_FOUND"),
            (
                "UPDATE orders SET organization_id='elsewhere'",
                "ORDER_NOT_FOUND",
            ),
            ("UPDATE orders SET branch_id='elsewhere'", "ORDER_NOT_FOUND"),
            (
                "UPDATE orders SET status='cancelled',driver_id='someone'",
                "ORDER_CANCELLED",
            ),
            (
                "UPDATE staff_shifts SET status='closed' WHERE id='driver-shift'",
                "SHIFT_CLOSED",
            ),
            (
                "UPDATE staff_shifts SET id='different-shift' WHERE id='driver-shift'",
                "SHIFT_CLOSED",
            ),
            ("UPDATE orders SET status='completed'", "TILL_REFUSED"),
        ] {
            let conn = setup_order("confirmed", None);
            conn.execute_batch(mutation).unwrap();
            let before = conn.total_changes();
            match apply_pickup(&conn, &scope(), &pickup(), NOW, |_| None).unwrap() {
                PickupAttempt::Refused(actual, _) => assert_eq!(actual, reason),
                _ => panic!("expected {reason} for {mutation}"),
            }
            assert_eq!(before, conn.total_changes(), "{mutation}");
        }
    }

    #[test]
    fn pickup_requires_a_readable_store_delivery_declaration_on_platform_orders() {
        let _gate = critical_op::install_test_gate();
        for (plugin, metadata, allowed) in [
            (
                "efood",
                r#"{"food_delivery":{"delivery_provider":"platform_delivery"}}"#,
                false,
            ),
            ("efood", r#"{"food_delivery":"unreadable"}"#, false),
            (
                "efood",
                r#"{"food_delivery":{"delivery_provider":"VENDOR_DELIVERY"}}"#,
                false,
            ),
            ("efood", "unreadable", false),
            ("wolt", r#"{"food_delivery":{}}"#, false),
            (
                "box",
                r#"{"food_delivery":{"delivery_provider":"vendor_delivery","box_daas":true}}"#,
                false,
            ),
            (
                "box",
                r#"{"food_delivery":{"delivery_provider":"vendor_delivery","box_daas":false,"box_daas_declared":"unreadable"}}"#,
                false,
            ),
            (
                "efood",
                r#"{"food_delivery":{"delivery_provider":"vendor_delivery"}}"#,
                true,
            ),
            (
                "wolt",
                r#"{"food_delivery":{"delivery_provider":"vendor_delivery"}}"#,
                true,
            ),
            (
                "box",
                r#"{"food_delivery":{"delivery_provider":"vendor_delivery","box_daas":false,"box_daas_declared":"absent"}}"#,
                true,
            ),
            (
                "box",
                r#"{"food_delivery":{"delivery_provider":"vendor_delivery"}}"#,
                true,
            ),
        ] {
            let conn = setup_order("confirmed", Some(plugin));
            conn.execute("UPDATE orders SET ghost_metadata=?1", [metadata])
                .unwrap();
            let before = conn.total_changes();
            let attempt = apply_pickup(&conn, &scope(), &pickup(), NOW, |_| None).unwrap();
            if allowed {
                assert!(
                    matches!(attempt, PickupAttempt::Applied(Some(_))),
                    "{plugin} {metadata}"
                );
            } else {
                assert!(
                    matches!(attempt, PickupAttempt::Refused("PLATFORM_FLEET", _)),
                    "{plugin} {metadata}"
                );
                assert_eq!(before, conn.total_changes(), "{plugin} {metadata}");
            }
        }
    }

    #[test]
    fn pickup_succeeds_even_when_the_ordinary_writer_holds_completion() {
        let _gate = critical_op::install_test_gate();
        let conn = setup_order("preparing", None);
        let id = crate::sync_queue::enqueue(
            &conn,
            &crate::sync_queue::EnqueueInput {
                table_name: "orders".into(), record_id: fixture::ORDER.into(), operation: "UPDATE".into(),
                data: json!({"customer_name":"Corrected","client_event_id":"refused-event","expected_version":1}).to_string(),
                organization_id: fixture::ORG.into(), priority: None, module_type: None,
                conflict_strategy: None, version: None,
            },
        ).unwrap();
        conn.execute(
            "UPDATE parity_sync_queue SET status='conflict',error_message='UNKNOWN_CONFLICT_REVIEW' WHERE id=?1",
            [id],
        ).unwrap();
        let PickupAttempt::Applied(Some((_, _, status, refusal))) =
            apply_pickup(&conn, &scope(), &pickup(), NOW, |_| None).unwrap()
        else {
            panic!("held completion must still apply")
        };
        assert_eq!(status, "preparing");
        assert!(refusal.is_some());
        let count: i64 = conn
            .query_row("SELECT count(*) FROM driver_earnings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn pickup_defers_when_the_permit_is_busy() {
        let _gate = critical_op::install_test_gate();
        let conn = setup_order("preparing", None);
        let before = conn.total_changes();
        let _busy = critical_op::global()
            .try_begin_support(false, None)
            .unwrap();
        assert!(matches!(
            apply_pickup(&conn, &scope(), &pickup(), NOW, |_| None),
            Err(error) if error == "CONCURRENT_OPERATION"
        ));
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn repeated_writer_failure_reaches_the_till_refusal_deadline() {
        let _gate = critical_op::install_test_gate();
        let conn = setup_order("preparing", None);
        conn.execute_batch(
            "CREATE TRIGGER break_assign BEFORE INSERT ON driver_earnings
             BEGIN SELECT RAISE(ABORT,'assignment test failed'); END;",
        )
        .unwrap();
        let pickup = pickup();
        let now = Instant::now();
        let mut failures = HashMap::new();
        for seconds in [0, 119, 120] {
            assert!(matches!(
                apply_pickup(&conn, &scope(), &pickup, NOW, |_| { None }).unwrap(),
                PickupAttempt::WriterFailed(_, _)
            ));
            assert_eq!(
                writer_failure_refusal(
                    &mut failures,
                    pickup.id,
                    now + Duration::from_secs(seconds)
                ),
                (seconds == 120).then_some("TILL_REFUSED"),
            );
        }
        let driver: Option<String> = conn
            .query_row("SELECT driver_id FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(driver, None);
        assert!(pending_receipts(&conn, &scope(), PICKUP_RECEIPTS)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn returns_without_a_dispatch_plan_still_carry_assignments() {
        let mut response = assignments_answer();
        for dispatch in [None, Some(Value::Null)] {
            if let Some(dispatch) = dispatch {
                response["dispatch"] = dispatch;
            }
            assert!(read_plan(&response).is_none());
            assert!(read_pickups(&response).is_empty());
            assert_eq!(read_assignments(&response, 1).unwrap().assignments.len(), 1);
        }
        response["unknown_answer_field"] = json!({"value": true});
        response["dispatch"] = json!({
            "mode":"manual","ready":[],"offers":[],"waiting":[],"queue":[],
            "pickups":[{"pickup_id":EARNING,"order_id":fixture::REMOTE_ORDER,"driver_staff_id":EARNING,
                        "staff_shift_id":EARNING,"picked_up_at":NOW,"future_field":true}],
            "future_field":true
        });
        assert_eq!(read_plan(&response).unwrap().mode, Mode::Manual);
        assert_eq!(read_pickups(&response).len(), 1);
        assert_eq!(read_assignments(&response, 1).unwrap().assignments.len(), 1);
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
    fn finish_work_handin_refusal_uses_dispatch_error_envelope() {
        let response = crate::api::AdminFetchError::from_http_response_for_test;
        let body = r#"{"success":false,"error":"SHIFT_NOT_OPEN_HERE"}"#;
        assert!(refused_handin(&response(409, body)));
        assert!(!refused_handin(&response(503, body)));
        assert!(!refused_handin(&response(409, r#"{"error":"OTHER"}"#)));
    }

    #[test]
    fn finish_work_handins_require_delivery_evidence_even_when_cash_is_zero() {
        let conn = assigned("preparing", None);
        let read = |finishing| handins_for_publication(&conn, &scope(), NOW, finishing).unwrap();
        conn.execute(
            "UPDATE driver_earnings SET cash_collected=0, cash_collected_cents=0",
            [],
        )
        .unwrap();
        assert_eq!(read(true).len(), 1);
        conn.execute("DELETE FROM driver_earnings", []).unwrap();
        assert_eq!(read(false).len(), 1);
        assert!(read(true).is_empty());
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
        assert!(!settlement_ready(db, &scope));
        let mut cache = crate::read_module_cache(db).unwrap();
        cache["finish_only"] = json!(["delivery_dispatch"]);
        crate::core_helpers::write_module_cache(db, &cache).unwrap();
        assert!(!ready(db, &scope));
        assert!(settlement_ready(db, &scope));

        modules(&["delivery_dispatch"]);
        let mut cache = crate::read_module_cache(db).unwrap();
        cache["finish_only"] = json!(["delivery"]);
        crate::core_helpers::write_module_cache(db, &cache).unwrap();
        assert!(!ready(db, &scope));
        assert!(settlement_ready(db, &scope));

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
