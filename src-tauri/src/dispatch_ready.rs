use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter};
use uuid::Uuid;

use crate::database_lock::run_blocking_command;
use crate::db::{self, DbState};
use crate::delivery_dispatch::{has_dispatch_module, DispatchBusyTimeout, Scope};
use crate::platforms::{normalize_platform_slug, INTERNAL_ORDER_PLATFORMS};
use crate::support::critical_op;

const SETTINGS: &str = "dispatch_ready_settings";
const MARKS: &str = "dispatch_ready_mark";
const CLOSED_MARK_RETENTION: chrono::TimeDelta = chrono::TimeDelta::hours(12);
const MARK_PRESS_TIMEOUT: Duration = Duration::from_secs(2);
const MARK_PRESS_RETRY: Duration = Duration::from_millis(25);
pub(crate) const READY_EVENT: &str = "dispatch_ready_changed";
pub(crate) const READY_ROUTE: &str = "/api/pos/delivery-dispatch/ready";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Manual,
    Suggest,
    Auto,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    Button,
    Kitchen,
}

#[derive(Default, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Settings {
    pub(crate) mode: Mode,
}

// A denial takes effect even if checkout holds the database at that instant.
static DENIED_MODES: Mutex<Vec<Scope>> = Mutex::new(Vec::new());

pub(crate) fn deny_mode(scope: &Scope) {
    if let Ok(mut denied) = DENIED_MODES.lock() {
        if !denied.contains(scope) {
            denied.push(scope.clone());
        }
    }
}

fn mode_saved(scope: &Scope) {
    if let Ok(mut denied) = DENIED_MODES.lock() {
        denied.retain(|candidate| candidate != scope);
    }
}

pub(crate) fn settings(conn: &Connection, scope: &Scope) -> Settings {
    read_settings(conn, scope).unwrap_or_default()
}

fn read_settings(conn: &Connection, scope: &Scope) -> Result<Settings, String> {
    if DENIED_MODES
        .lock()
        .is_ok_and(|denied| denied.contains(scope))
    {
        return Ok(Settings::default());
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT setting_value FROM local_settings WHERE setting_category=?1 AND setting_key=?2",
            params![SETTINGS, scope.key()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

pub(crate) fn save_settings(
    conn: &Connection,
    scope: &Scope,
    next: Option<&Settings>,
) -> Result<bool, String> {
    let before = db::get_setting(conn, SETTINGS, &scope.key());
    let after = next
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| e.to_string())?;
    if before == after {
        mode_saved(scope);
        return Ok(false);
    }
    let permit = critical_op::global().try_begin_support(true, None)?;
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let tx = permit.begin_write_nowait(conn)?;
    match after {
        Some(raw) => db::set_setting(&tx, SETTINGS, &scope.key(), &raw)?,
        None => {
            db::delete_setting(&tx, SETTINGS, &scope.key())?;
        }
    }
    if permit.is_cancelled() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    mode_saved(scope);
    Ok(true)
}

pub(crate) struct LocalOrder {
    pub(crate) id: String,
    pub(crate) server_id: Option<Uuid>,
    pub(crate) status: String,
    pub(crate) cancelled: bool,
    pub(crate) delivery: bool,
    pub(crate) driver_id: Option<String>,
    pub(crate) shift_id: Option<String>,
    pub(crate) earning_id: Option<String>,
    pub(crate) earning_driver: Option<String>,
    pub(crate) earning_shift: Option<String>,
    pub(crate) number: String,
    plugin: String,
    external_order_id: String,
    metadata: Option<String>,
}

impl LocalOrder {
    pub(crate) fn read(
        conn: &Connection,
        scope: &Scope,
        id: &str,
        server_id: bool,
    ) -> Result<Option<Self>, String> {
        let column = if server_id { "o.supabase_id" } else { "o.id" };
        conn.query_row(
            &format!(
                "SELECT o.id, o.supabase_id, lower(trim(coalesce(o.status,'pending'))),
                        o.cancelled_at IS NOT NULL, coalesce(o.order_type,'')='delivery',
                        nullif(trim(o.driver_id),''), o.staff_shift_id, e.id, e.driver_id, e.staff_shift_id,
                        coalesce(nullif(trim(o.display_order_number),''),o.order_number,o.id),
                        coalesce(o.plugin,''), coalesce(o.external_plugin_order_id,''), o.ghost_metadata
                 FROM orders o LEFT JOIN driver_earnings e ON e.order_id=o.id
                 WHERE {column}=?1 AND o.organization_id=?2 AND o.branch_id=?3
                   AND o.server_deleted_at IS NULL"
            ),
            params![id, scope.organization, scope.branch],
            |row| {
                let server_id = row.get::<_, Option<String>>(1)?;
                let status = row.get::<_, String>(2)?;
                Ok(Self {
                    id: row.get(0)?,
                    server_id: server_id.and_then(|id| Uuid::parse_str(&id).ok()),
                    cancelled: row.get::<_, bool>(3)? || matches!(status.as_str(), "cancelled" | "canceled"),
                    status,
                    delivery: row.get(4)?,
                    driver_id: row.get(5)?,
                    shift_id: row.get(6)?,
                    earning_id: row.get(7)?,
                    earning_driver: row.get(8)?,
                    earning_shift: row.get(9)?,
                    number: row.get(10)?,
                    plugin: row.get(11)?,
                    external_order_id: row.get(12)?,
                    metadata: row.get(13)?,
                })
            },
        ).optional().map_err(|e| e.to_string())
    }

    pub(crate) fn active_delivery(&self) -> bool {
        self.delivery
            && !self.cancelled
            && matches!(
                self.status.as_str(),
                "pending" | "confirmed" | "preparing" | "ready"
            )
    }

    fn can_mark_ready(&self) -> bool {
        self.active_delivery() && self.driver_id.is_none() && self.earning_id.is_none()
    }

    fn closed(&self) -> bool {
        self.cancelled || crate::order_ownership::is_final_order_status(&self.status)
    }

    fn should_clear_mark(&self) -> bool {
        self.closed() || self.driver_id.is_some() || self.earning_id.is_some()
    }

    pub(crate) fn permits_store_driver(&self) -> bool {
        let declared_platform = normalize_platform_slug(&self.plugin);
        let internal = self.plugin.trim().is_empty()
            || declared_platform
                .as_deref()
                .is_some_and(|slug| INTERNAL_ORDER_PLATFORMS.contains(&slug));
        // Unlike the accounting helper, this checks the order declaration
        // even for legacy rows whose plugin column was omitted on import.
        let mut metadata = Value::Null;
        if let Some(raw) = self.metadata.as_deref() {
            metadata = Value::String(raw.to_owned());
            // The shared order readers accept legacy JSON-encoded objects.
            for _ in 0..3 {
                let Value::String(raw) = &metadata else { break };
                match serde_json::from_str::<Value>(raw) {
                    Ok(decoded) => metadata = decoded,
                    Err(_) => return false,
                }
            }
        }
        if !metadata.is_null() && !metadata.is_object() {
            return false;
        }
        let food = metadata
            .get("food_delivery")
            .filter(|value| !value.is_null());
        if food.is_none() && internal && self.external_order_id.trim().is_empty() {
            return true;
        }
        let Some(food) = self
            .metadata
            .clone()
            .and_then(crate::payments::food_delivery_from_metadata)
        else {
            return false;
        };
        if food.get("delivery_provider").and_then(Value::as_str) != Some("vendor_delivery") {
            return false;
        }
        let metadata_platform = food
            .get("platform")
            .and_then(Value::as_str)
            .and_then(normalize_platform_slug);
        let platform = if internal {
            metadata_platform.as_deref()
        } else {
            declared_platform.as_deref()
        };
        let Some(platform) =
            platform.filter(|slug| crate::platforms::is_external_delivery_platform(slug))
        else {
            return false;
        };
        if metadata_platform
            .as_deref()
            .is_some_and(|slug| slug != platform)
        {
            return false;
        }
        platform != "box"
            || (matches!(food.get("box_daas"), None | Some(Value::Bool(false)))
                && food
                    .get("box_daas_declared")
                    .is_none_or(|value| value.as_str() == Some("absent")))
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Mark {
    mark_id: Uuid,
    ready: bool,
    source: Source,
    marked_at: DateTime<Utc>,
    synced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retention_since: Option<DateTime<Utc>>,
}

impl Mark {
    fn new(ready: bool, source: Source, marked_at: DateTime<Utc>) -> Self {
        Self {
            mark_id: Uuid::new_v4(),
            ready,
            source,
            marked_at,
            synced: false,
            retention_since: None,
        }
    }
}

#[derive(Clone, Serialize)]
struct ReadyMark {
    order_id: String,
    ready_at: DateTime<Utc>,
    source: Source,
}

#[derive(Clone, Serialize)]
pub(crate) struct ReadyState {
    mode: Mode,
    marks: Vec<ReadyMark>,
    skipped: Vec<String>,
}

fn mark_key(scope: &Scope, order_id: &str) -> String {
    format!("{}:{order_id}", scope.key())
}

fn read_marks(conn: &Connection, scope: &Scope) -> Result<Vec<(String, Mark)>, String> {
    let prefix = mark_key(scope, "");
    let mut stmt = conn
        .prepare(
            "SELECT substr(setting_key,length(?2)+1), setting_value FROM local_settings
         WHERE setting_category=?1 AND substr(setting_key,1,length(?2))=?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![MARKS, prefix], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    rows.map(|row| {
        let (id, raw) = row.map_err(|e| e.to_string())?;
        let mark = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        Ok((id, mark))
    })
    .collect()
}

fn save_mark(conn: &Connection, scope: &Scope, order: &str, mark: &Mark) -> Result<(), String> {
    db::set_setting(
        conn,
        MARKS,
        &mark_key(scope, order),
        &serde_json::to_string(mark).map_err(|e| e.to_string())?,
    )
}

pub(crate) fn state(conn: &Connection, scope: &Scope, mode: Mode) -> Result<ReadyState, String> {
    let mut marks: Vec<_> = read_marks(conn, scope)?
        .into_iter()
        .filter(|(_, mark)| mark.ready)
        .map(|(order_id, mark)| ReadyMark {
            order_id,
            ready_at: mark.marked_at,
            source: mark.source,
        })
        .collect();
    marks.sort_unstable_by(|a, b| {
        a.ready_at
            .cmp(&b.ready_at)
            .then(a.order_id.cmp(&b.order_id))
    });
    Ok(ReadyState {
        mode,
        marks,
        skipped: Vec::new(),
    })
}

fn record_marks(
    conn: &Connection,
    scope: &Scope,
    order_ids: &[String],
    ready: bool,
    source: Source,
    now: DateTime<Utc>,
    module_enabled: bool,
) -> Result<ReadyState, String> {
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let config = read_settings(conn, scope)?;
    if !module_enabled || config.mode == Mode::Manual {
        let mut snapshot = state(conn, scope, Mode::Manual)?;
        snapshot.skipped = order_ids.to_vec();
        return Ok(snapshot);
    }
    let permit = critical_op::global().try_begin_support(true, None)?;
    let tx = permit.begin_write_nowait(conn)?;
    let mut skipped = Vec::new();
    for order_id in order_ids {
        let allowed = LocalOrder::read(&tx, scope, order_id, false)?
            .is_some_and(|order| order.can_mark_ready() && order.permits_store_driver());
        if allowed {
            save_mark(&tx, scope, order_id, &Mark::new(ready, source, now))?;
        } else {
            skipped.push(order_id.clone());
        }
    }
    let mut snapshot = state(&tx, scope, config.mode)?;
    snapshot.skipped = skipped;
    if permit.is_cancelled() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(snapshot)
}

#[derive(Clone, Serialize)]
pub(crate) struct OutgoingMark {
    mark_id: Uuid,
    order_id: Uuid,
    ready: bool,
    source: Source,
    marked_at: DateTime<Utc>,
    #[serde(skip)]
    local_id: String,
}

enum MarkChange {
    Clear(String, Mark),
    Delete(String),
}

#[derive(Default)]
struct MarkBatch {
    changes: Vec<MarkChange>,
    outgoing: Vec<OutgoingMark>,
    ready_changed: bool,
}

fn plan_marks(
    conn: &Connection,
    scope: &Scope,
    mode: Mode,
    now: DateTime<Utc>,
) -> Result<MarkBatch, String> {
    let mut batch = MarkBatch::default();
    for (id, mut mark) in read_marks(conn, scope)? {
        let order = LocalOrder::read(conn, scope, &id, false)?;
        let closed = order.as_ref().is_none_or(LocalOrder::closed);
        let server_id = order.as_ref().and_then(|order| order.server_id);
        let retention_since = mark.retention_since.unwrap_or(mark.marked_at);
        if closed
            && (now.signed_duration_since(retention_since) >= CLOSED_MARK_RETENTION
                || (mark.synced && (!mark.ready || server_id.is_none())))
        {
            batch.ready_changed |= mark.ready;
            batch.changes.push(MarkChange::Delete(id));
            continue;
        }
        if mark.ready && (closed || order.as_ref().is_some_and(LocalOrder::should_clear_mark)) {
            // A clear needs a new event time without extending retention.
            mark = Mark::new(false, mark.source, now);
            mark.retention_since = Some(retention_since);
            batch
                .changes
                .push(MarkChange::Clear(id.clone(), mark.clone()));
            batch.ready_changed = true;
        }
        if let Some(order_id) = server_id.filter(|_| {
            mode != Mode::Manual
                && !mark.synced
                && (!mark.ready
                    || order.is_some_and(|order| {
                        order.can_mark_ready() && order.permits_store_driver()
                    }))
        }) {
            batch.outgoing.push(OutgoingMark {
                mark_id: mark.mark_id,
                order_id,
                ready: mark.ready,
                source: mark.source,
                marked_at: mark.marked_at,
                local_id: id,
            });
        }
    }
    Ok(batch)
}

pub(crate) fn prepare_marks(
    conn: &Connection,
    scope: &Scope,
    now: DateTime<Utc>,
) -> Result<(Vec<OutgoingMark>, Option<ReadyState>), String> {
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let permit = critical_op::global().try_begin_support(false, None)?;
    let deadline = Instant::now() + Duration::from_millis(250);
    permit.guard_connection(conn, deadline)?;
    let initial =
        read_settings(conn, scope).and_then(|settings| plan_marks(conn, scope, settings.mode, now));
    crate::sqlite_progress::clear(conn);
    if permit.is_cancelled() || Instant::now() >= deadline {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    drop(permit);
    let mut batch = initial?;
    let mut snapshot = None;
    if !batch.changes.is_empty() {
        let permit = critical_op::global().try_begin_support(true, None)?;
        let tx = permit.begin_write_nowait(conn)?;
        // Recheck under SQLite's writer reservation before changing a mark.
        let mode = read_settings(&tx, scope)?.mode;
        batch = plan_marks(&tx, scope, mode, now)?;
        for change in batch.changes {
            match change {
                MarkChange::Clear(id, mark) => save_mark(&tx, scope, &id, &mark)?,
                MarkChange::Delete(id) => {
                    db::delete_setting(&tx, MARKS, &mark_key(scope, &id))?;
                }
            }
        }
        snapshot = batch
            .ready_changed
            .then(|| state(&tx, scope, mode))
            .transpose()?;
        if permit.is_cancelled() {
            return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    batch
        .outgoing
        .sort_unstable_by_key(|mark| (mark.marked_at, mark.mark_id));
    batch.outgoing.truncate(50);
    Ok((batch.outgoing, snapshot))
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum MarkStatus {
    #[serde(rename = "saved")]
    Saved,
    OrderNotFound,
    MarkConflict,
}

#[derive(Deserialize)]
pub(crate) struct MarkResult {
    mark_id: Uuid,
    status: MarkStatus,
}

pub(crate) fn apply_mark_results(
    conn: &Connection,
    scope: &Scope,
    sent: &[OutgoingMark],
    results: Vec<MarkResult>,
) -> Result<(), String> {
    let ids: HashMap<_, _> = sent
        .iter()
        .map(|mark| (mark.mark_id, mark.local_id.as_str()))
        .collect();
    let results: Vec<_> = results
        .into_iter()
        .filter(|result| {
            !matches!(result.status, MarkStatus::OrderNotFound) && ids.contains_key(&result.mark_id)
        })
        .collect();
    if results.is_empty() {
        return Ok(());
    }
    let permit = critical_op::global().try_begin_support(true, None)?;
    let _busy_timeout = DispatchBusyTimeout::nowait(conn)?;
    let tx = permit.begin_write_nowait(conn)?;
    for result in results {
        let Some(id) = ids.get(&result.mark_id) else {
            continue;
        };
        let Some(raw) = db::get_setting(&tx, MARKS, &mark_key(scope, id)) else {
            continue;
        };
        let mut mark: Mark = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        if mark.mark_id != result.mark_id {
            continue; // The button was pressed again during the request.
        }
        match result.status {
            MarkStatus::Saved => mark.synced = true,
            MarkStatus::MarkConflict => mark.mark_id = Uuid::new_v4(),
            MarkStatus::OrderNotFound => continue,
        }
        save_mark(&tx, scope, id, &mark)?;
    }
    if permit.is_cancelled() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    tx.commit().map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn dispatch_ready_state() -> Result<ReadyState, String> {
    run_blocking_command("dispatch_ready_state", || {
        let db = crate::main_thread::state::<DbState>();
        let scope = Scope::read(&db);
        let enabled = has_dispatch_module(&db, &scope);
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let mode = if enabled {
            settings(&conn, &scope).mode
        } else {
            Mode::Manual
        };
        state(&conn, &scope, mode)
    })
    .await
}

fn mark_press_busy(error: &str) -> bool {
    matches!(
        error,
        "NOTICE_DATABASE_BUSY"
            | "CONCURRENT_OPERATION"
            | "deferred_critical_operation"
            | "PREEMPTED_BY_CRITICAL_OPERATION"
    ) || {
        let error = error.to_ascii_lowercase();
        error.contains("database is locked")
            || error.contains("database table is locked")
            || error.contains("database schema is locked")
            || error.contains("database is busy")
            || error.contains("interrupted")
    }
}

fn retry_mark_press<T>(
    deadline: Instant,
    mut attempt: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    loop {
        match attempt() {
            Err(error) if mark_press_busy(&error) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    std::thread::sleep(MARK_PRESS_RETRY.min(remaining));
                }
                if Instant::now() >= deadline {
                    return Err("NOTICE_DATABASE_BUSY".into());
                }
            }
            result => return result,
        }
    }
}

#[tauri::command]
pub(crate) async fn dispatch_mark_ready(
    order_ids: Vec<String>,
    ready: bool,
    source: Source,
) -> Result<ReadyState, String> {
    run_blocking_command("dispatch_mark_ready", move || {
        let db = crate::main_thread::state::<DbState>();
        let scope = Scope::read(&db);
        let mut seen = HashSet::new();
        let order_ids = order_ids
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect::<Vec<_>>();
        let snapshot = retry_mark_press(Instant::now() + MARK_PRESS_TIMEOUT, || {
            if Scope::read(&db) != scope {
                return Err("TERMINAL_CONNECTION_CHANGING".into());
            }
            if !crate::commands::settings::try_terminal_connection_stable(&db) {
                return Err("NOTICE_DATABASE_BUSY".into());
            }
            let enabled = has_dispatch_module(&db, &scope);
            let conn = db.conn.try_lock().map_err(|_| "NOTICE_DATABASE_BUSY")?;
            record_marks(
                &conn,
                &scope,
                &order_ids,
                ready,
                source,
                Utc::now(),
                enabled,
            )
        })?;
        let event = snapshot.clone();
        let _ = crate::main_thread::run(move |app: &AppHandle| {
            let _ = app.emit(READY_EVENT, event);
        });
        Ok(snapshot)
    })
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::orders::driver_restore_tests as fixture;
    use serde_json::json;

    fn setup() -> (Connection, Scope, DateTime<Utc>) {
        let conn = fixture::test_conn();
        fixture::paid_delivery_order(&conn);
        let scope = Scope {
            organization: fixture::ORG.into(),
            branch: fixture::BRANCH.into(),
            terminal: fixture::TERMINAL.into(),
            origin: "dispatch-test".into(),
        };
        let now = "2026-10-07T19:00:00Z".parse().unwrap();
        (conn, scope, now)
    }

    fn set_mode(conn: &Connection, scope: &Scope, mode: Mode) {
        save_settings(conn, scope, Some(&Settings { mode })).unwrap();
    }

    fn record(conn: &Connection, scope: &Scope, id: &str, now: DateTime<Utc>) -> ReadyState {
        record_marks(conn, scope, &[id.into()], true, Source::Kitchen, now, true).unwrap()
    }

    fn result(id: Uuid, status: &str) -> MarkResult {
        serde_json::from_value(json!({"mark_id":id,"status":status})).unwrap()
    }

    #[test]
    fn marks_are_scoped_and_recorded_only_in_suggest_and_auto() {
        let _gate = critical_op::install_test_gate();
        let (conn, scope, now) = setup();
        let before = conn.total_changes();
        assert_eq!(
            record(&conn, &scope, fixture::ORDER, now).skipped,
            [fixture::ORDER]
        );
        assert_eq!(before, conn.total_changes());
        set_mode(&conn, &scope, Mode::Suggest);
        let snapshot = record(&conn, &scope, fixture::ORDER, now);
        assert_eq!(snapshot.marks[0].source, Source::Kitchen);
        assert_eq!(snapshot.marks[0].order_id, fixture::ORDER);
        let first_id = read_marks(&conn, &scope).unwrap()[0].1.mark_id;
        set_mode(&conn, &scope, Mode::Auto);
        assert_eq!(record(&conn, &scope, fixture::ORDER, now).mode, Mode::Auto);
        assert_ne!(read_marks(&conn, &scope).unwrap()[0].1.mark_id, first_id);
        let other = Scope {
            terminal: "other".into(),
            ..scope.clone()
        };
        assert!(read_marks(&conn, &other).unwrap().is_empty());
        assert_eq!(settings(&conn, &other).mode, Mode::Manual);
        save_settings(&conn, &scope, None).unwrap();
        assert_eq!(settings(&conn, &scope).mode, Mode::Manual);
        assert_eq!(read_marks(&conn, &scope).unwrap().len(), 1);
    }

    #[test]
    fn denial_forgets_the_mode_even_during_a_busy_write() {
        let _gate = critical_op::install_test_gate();
        let (conn, mut scope, now) = setup();
        scope.terminal = "denied-till".into();
        set_mode(&conn, &scope, Mode::Suggest);
        let busy = critical_op::global()
            .try_begin_support(false, None)
            .unwrap();
        deny_mode(&scope);
        assert!(save_settings(&conn, &scope, None).is_err());
        assert_eq!(
            record(&conn, &scope, fixture::ORDER, now).mode,
            Mode::Manual
        );
        drop(busy);
        assert!(save_settings(&conn, &scope, None).unwrap());
        assert_eq!(settings(&conn, &scope).mode, Mode::Manual);
        set_mode(&conn, &scope, Mode::Auto);
        assert_eq!(record(&conn, &scope, fixture::ORDER, now).mode, Mode::Auto);
    }

    #[test]
    fn marks_skip_platform_riders_and_accept_an_order_that_declares_store_delivery() {
        let _gate = critical_op::install_test_gate();
        let (conn, scope, now) = setup();
        set_mode(&conn, &scope, Mode::Auto);
        for (slug, food, allowed) in [
            (
                "efood",
                json!({"delivery_provider":"platform_delivery"}),
                false,
            ),
            ("wolt", json!({}), false),
            (
                "box",
                json!({"delivery_provider":"vendor_delivery","box_daas":true}),
                false,
            ),
            (
                "efood",
                json!({"delivery_provider":"vendor_delivery"}),
                true,
            ),
            (
                "box",
                json!({"delivery_provider":"vendor_delivery","box_daas":false}),
                true,
            ),
        ] {
            conn.execute(
                "UPDATE orders SET plugin=?1,ghost_metadata=?2",
                params![slug, json!({"food_delivery":food}).to_string()],
            )
            .unwrap();
            let snapshot = record(&conn, &scope, fixture::ORDER, now);
            assert_eq!(snapshot.skipped.is_empty(), allowed, "{slug}");
            assert_eq!(snapshot.marks.len(), if allowed { 1 } else { 0 }, "{slug}");
        }
    }

    #[test]
    fn mark_press_retries_busy_and_returns_other_errors_immediately() {
        let mut attempts = 0;
        let result = retry_mark_press(Instant::now() + MARK_PRESS_TIMEOUT, || {
            attempts += 1;
            match attempts {
                1 => Err("NOTICE_DATABASE_BUSY".into()),
                2 => Err("deferred_critical_operation".into()),
                _ => Ok("marked"),
            }
        });
        assert_eq!(result.unwrap(), "marked");
        assert_eq!(attempts, 3);
        assert_eq!(
            retry_mark_press(Instant::now(), || Err::<(), _>(
                "CONCURRENT_OPERATION".into()
            ))
            .unwrap_err(),
            "NOTICE_DATABASE_BUSY",
        );
        assert_eq!(
            retry_mark_press(Instant::now() + MARK_PRESS_TIMEOUT, || Err::<(), _>(
                "INVALID_DATA".into()
            ))
            .unwrap_err(),
            "INVALID_DATA",
        );
    }

    #[test]
    fn prepare_marks_reads_without_a_write_permit_when_nothing_changes() {
        let _gate = critical_op::install_test_gate();
        let (conn, scope, now) = setup();
        set_mode(&conn, &scope, Mode::Auto);
        record(&conn, &scope, fixture::ORDER, now);
        let _reader = critical_op::global()
            .try_begin_support(false, None)
            .unwrap();
        let before = conn.total_changes();
        let (outgoing, snapshot) = prepare_marks(&conn, &scope, now).unwrap();
        assert_eq!(outgoing.len(), 1);
        assert!(snapshot.is_none());
        apply_mark_results(
            &conn,
            &scope,
            &outgoing,
            vec![result(outgoing[0].mark_id, "ORDER_NOT_FOUND")],
        )
        .unwrap();
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn expired_closed_marks_are_pruned_even_without_acknowledgement() {
        let _gate = critical_op::install_test_gate();
        for (mutation, mode) in [
            (
                "UPDATE orders SET status='cancelled',supabase_id=NULL",
                Mode::Auto,
            ),
            (
                "UPDATE orders SET server_deleted_at='2026-10-07T20:00:00Z'",
                Mode::Auto,
            ),
            ("UPDATE orders SET status='cancelled'", Mode::Manual),
        ] {
            let (conn, scope, now) = setup();
            set_mode(&conn, &scope, Mode::Suggest);
            record(&conn, &scope, fixture::ORDER, now);
            set_mode(&conn, &scope, mode);
            conn.execute_batch(mutation).unwrap();
            let (outgoing, snapshot) =
                prepare_marks(&conn, &scope, now + chrono::TimeDelta::hours(1)).unwrap();
            assert!(outgoing.is_empty());
            assert!(snapshot.unwrap().marks.is_empty());
            assert_eq!(read_marks(&conn, &scope).unwrap().len(), 1);
            prepare_marks(&conn, &scope, now + CLOSED_MARK_RETENTION).unwrap();
            assert!(read_marks(&conn, &scope).unwrap().is_empty());
        }
    }

    #[test]
    fn unsent_marks_follow_time_and_order_not_found_does_not_acknowledge_them() {
        let _gate = critical_op::install_test_gate();
        let (conn, scope, now) = setup();
        set_mode(&conn, &scope, Mode::Suggest);
        let second_remote = Uuid::new_v4();
        conn.execute(
            "INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,items,order_type,status,currency,created_at,updated_at)
             SELECT 'second',?1,organization_id,branch_id,terminal_id,items,'delivery','ready',currency,created_at,updated_at
             FROM orders WHERE id=?2",
            params![second_remote.to_string(), fixture::ORDER],
        ).unwrap();
        record(&conn, &scope, fixture::ORDER, now);
        record(&conn, &scope, "second", now - chrono::TimeDelta::seconds(1));
        let (sent, _) = prepare_marks(&conn, &scope, now).unwrap();
        assert_eq!(
            sent.iter()
                .map(|mark| mark.local_id.as_str())
                .collect::<Vec<_>>(),
            ["second", fixture::ORDER]
        );
        let [first, second] = sent.as_slice() else {
            panic!("expected two marks")
        };
        apply_mark_results(
            &conn,
            &scope,
            &sent,
            vec![
                result(first.mark_id, "ORDER_NOT_FOUND"),
                result(second.mark_id, "MARK_CONFLICT"),
            ],
        )
        .unwrap();
        let (resend, _) = prepare_marks(&conn, &scope, now).unwrap();
        assert_eq!(resend[0].mark_id, first.mark_id);
        assert_ne!(resend[1].mark_id, second.mark_id);
        let next_id = resend[0].mark_id;
        record(&conn, &scope, "second", now);
        apply_mark_results(&conn, &scope, &resend, vec![result(next_id, "saved")]).unwrap();
        assert_eq!(prepare_marks(&conn, &scope, now).unwrap().0.len(), 2);
    }

    #[test]
    fn assigned_or_cancelled_orders_send_a_new_clear_and_closed_marks_are_pruned_after_ack() {
        let _gate = critical_op::install_test_gate();
        for (mutation, closed) in [
            ("UPDATE orders SET driver_id='driver-1'", false),
            ("UPDATE orders SET status='cancelled'", true),
        ] {
            let (conn, scope, now) = setup();
            set_mode(&conn, &scope, Mode::Auto);
            record(&conn, &scope, fixture::ORDER, now);
            let (ready, _) = prepare_marks(&conn, &scope, now).unwrap();
            apply_mark_results(
                &conn,
                &scope,
                &ready,
                vec![result(ready[0].mark_id, "saved")],
            )
            .unwrap();
            conn.execute_batch(mutation).unwrap();
            let (clear, snapshot) = prepare_marks(&conn, &scope, now).unwrap();
            assert!(snapshot.unwrap().marks.is_empty());
            assert_eq!(clear.len(), 1);
            assert!(!clear[0].ready);
            assert_ne!(clear[0].mark_id, ready[0].mark_id);
            apply_mark_results(
                &conn,
                &scope,
                &clear,
                vec![result(clear[0].mark_id, "saved")],
            )
            .unwrap();
            assert!(prepare_marks(&conn, &scope, now).unwrap().0.is_empty());
            assert_eq!(
                read_marks(&conn, &scope).unwrap().len(),
                if closed { 0 } else { 1 }
            );
        }
    }
}
