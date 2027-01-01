//! Transaction rehearsal and write counting for typed support owners.
use super::{clock, contracts, critical_op::SupportPermit, guards, BUSY, EFFECT};
use crate::support::dry_run;
use rusqlite::{
    hooks::{AuthAction, AuthContext, Authorization},
    Connection,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(super) type WriteRules<'a> = (&'static [&'static str], &'static str, Option<&'a str>);

struct Rules {
    collections_only: bool,
    tables: &'static [&'static str],
    updates_only: &'static [&'static str],
    denied: bool,
}

/// Register before BEGIN, while rusqlite can borrow the connection exclusively.
/// Keep the observer tied to that connection throughout the transaction.
pub(super) struct WriteObserver<'a> {
    conn: &'a Connection,
    rules: Arc<Mutex<Option<Rules>>>,
}

impl<'a> WriteObserver<'a> {
    pub(super) fn install(conn: &'a mut Connection) -> Result<Self, String> {
        let rules = Arc::new(Mutex::new(None::<Rules>));
        let active = rules.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            let table = match ctx.action {
                AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. }
                | AuthAction::Delete { table_name } => table_name,
                _ => return Authorization::Allow,
            };
            let Ok(mut state) = active.lock() else {
                return Authorization::Deny;
            };
            let Some(rules) = state.as_mut() else {
                return Authorization::Allow;
            };
            // Only the owner's direct upsert can refresh the named shift's totals.
            let collections_write = rules.collections_only
                && table == "local_settings"
                && ctx.accessor.is_none()
                && matches!(
                    ctx.action,
                    AuthAction::Insert { .. }
                        | AuthAction::Update {
                            column_name: "setting_value" | "updated_at",
                            ..
                        }
                );
            if (ctx.database_name == Some("main")
                && (rules.tables.contains(&table) || collections_write)
                && (matches!(ctx.action, AuthAction::Update { .. })
                    || !rules.updates_only.contains(&table)))
                || (ctx.database_name == Some("temp")
                    && table == "support_owner_writes"
                    && matches!(ctx.action, AuthAction::Update { .. })
                    && ctx
                        .accessor
                        .is_some_and(|name| name.starts_with("support_owner_")))
            {
                Authorization::Allow
            } else {
                rules.denied = true;
                Authorization::Deny
            }
        }))
        .map_err(guards::error)?;
        Ok(Self { conn, rules })
    }

    pub(super) fn connection(&self) -> &'a Connection {
        self.conn
    }
}

struct ActiveRules<'a>(&'a WriteObserver<'a>);

impl Drop for ActiveRules<'_> {
    fn drop(&mut self) {
        self.0.conn.flush_prepared_statement_cache();
        if let Ok(mut active) = self.0.rules.lock() {
            *active = None;
        }
    }
}

pub(super) struct Rehearsal<'a>(WriteObserver<'a>);

impl Rehearsal<'_> {
    pub(super) fn connection(&self) -> &Connection {
        self.0.connection()
    }

    pub(super) fn observer(&self) -> &WriteObserver<'_> {
        &self.0
    }

    pub(super) fn owns(&self, conn: &Connection) -> bool {
        std::ptr::eq(self.connection(), conn) && !conn.is_autocommit()
    }
}

pub(super) fn rehearse<T>(
    live: &Path,
    reader: &SupportPermit,
    deadline: Instant,
    work: impl FnOnce(&Rehearsal<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let copy_until = deadline.min(
        clock::monotonic_now()
            + Duration::from_millis(contracts::cap("appCommands", "ownerCopyMs")),
    );
    let copy = dry_run::scratch_until(live, reader, copy_until)
        .map_err(|error| stage_error(reader, copy_until, error))?;
    let until = deadline.min(
        clock::monotonic_now()
            + Duration::from_millis(contracts::cap("appCommands", "ownerRehearsalMs")),
    );
    let mut conn = Connection::open(&copy.0).map_err(guards::error)?;
    let scratch = Rehearsal(WriteObserver::install(&mut conn)?);
    let conn = scratch.connection();
    reader.guard_connection(conn, until)?;
    let executed = (|| {
        conn.execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE")
            .map_err(guards::error)?;
        work(&scratch)
    })();
    crate::sqlite_progress::clear(conn);
    if !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK").map_err(guards::error)?;
    }
    let value = executed.map_err(|error| stage_error(reader, until, error))?;
    if reader.is_cancelled() || clock::monotonic_now() >= until {
        return Err(stage_error(reader, until, EFFECT.into()));
    }
    Ok(value)
}

pub(super) fn stage_error(permit: &SupportPermit, deadline: Instant, error: String) -> String {
    if permit.is_cancelled() {
        BUSY.into()
    } else if clock::monotonic_now() >= deadline {
        "QUERY_TIMEOUT".into()
    } else {
        error
    }
}

/// An allowlist prevents unrelated writes, including writes that an implicit
/// REPLACE delete could otherwise mask in SQLite's total_changes counter.
#[cfg(test)]
pub(super) fn observe_writes<T>(
    observer: &WriteObserver<'_>,
    tables: &'static [&'static str],
    work: impl FnOnce() -> Result<T, String>,
) -> Result<(T, Value), String> {
    observe_writes_with_rules(observer, tables, (&[], EFFECT, None), work)
}

pub(super) fn observe_writes_with_rules<T>(
    observer: &WriteObserver<'_>,
    tables: &'static [&'static str],
    (updates_only, denial, collections_shift): WriteRules<'_>,
    work: impl FnOnce() -> Result<T, String>,
) -> Result<(T, Value), String> {
    let conn = observer.connection();
    if conn.is_autocommit() || observer.rules.lock().map_err(|_| EFFECT)?.is_some() {
        return Err(EFFECT.into());
    }
    conn.execute_batch(
        "PRAGMA recursive_triggers=ON;
         CREATE TEMP TABLE support_owner_writes(
             table_name TEXT, kind TEXT, n INTEGER, PRIMARY KEY(table_name, kind));",
    )
    .map_err(guards::error)?;
    if let Some(shift) = collections_shift {
        conn.execute_batch("CREATE TEMP TABLE support_collection_shift(id TEXT NOT NULL);")
            .map_err(guards::error)?;
        conn.execute(
            "INSERT INTO temp.support_collection_shift VALUES(?1)",
            [shift],
        )
        .map_err(guards::error)?;
        for kind in ["INSERT", "UPDATE"] {
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER support_collection_{kind} AFTER {kind} ON main.local_settings
                 WHEN NEW.setting_category IS NOT 'shift_net_collections_v1'
                   OR NEW.setting_key IS NOT (SELECT id FROM support_collection_shift)
                 BEGIN SELECT RAISE(ABORT,'Invalid shift collection target'); END;"
            ))
            .map_err(guards::error)?;
        }
    }
    for name in tables
        .iter()
        .copied()
        .chain(collections_shift.map(|_| "local_settings"))
    {
        for kind in ["INSERT", "UPDATE", "DELETE"] {
            conn.execute(
                "INSERT INTO temp.support_owner_writes VALUES (?1, ?2, 0)",
                [name, kind],
            )
            .map_err(guards::error)?;
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER support_owner_{name}_{kind} AFTER {kind}
                 ON main.{name} BEGIN UPDATE support_owner_writes SET n=n+1
                 WHERE table_name='{name}' AND kind='{kind}'; END;",
            ))
            .map_err(guards::error)?;
        }
    }
    // Authorization happens at prepare time. Recompile any SQL cached before
    // entering this scope, and discard statements compiled under its rules.
    conn.flush_prepared_statement_cache();
    *observer.rules.lock().map_err(|_| EFFECT)? = Some(Rules {
        tables,
        updates_only,
        collections_only: collections_shift.is_some(),
        denied: false,
    });
    let active = ActiveRules(observer);
    let before = conn.total_changes();
    let result = work();
    let delta = conn.total_changes().saturating_sub(before);
    let denied = observer
        .rules
        .lock()
        .map_err(|_| EFFECT)?
        .as_ref()
        .ok_or(EFFECT)?
        .denied;
    drop(active);
    if denied {
        return Err(denial.into());
    }
    let value = result?;
    let mut stmt = conn
        .prepare("SELECT table_name, kind, n FROM temp.support_owner_writes WHERE n > 0")
        .map_err(guards::error)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u64>(2)?,
            ))
        })
        .map_err(guards::error)?;
    let mut counts = BTreeMap::new();
    let mut observed = 0;
    let mut deletes = 0;
    for row in rows {
        let (table, kind, count) = row.map_err(guards::error)?;
        *counts.entry(table).or_insert(0_u64) += count;
        observed += count;
        if kind == "DELETE" {
            deletes += count;
        }
    }
    if collections_shift.is_some() && counts.get("local_settings") != Some(&1) {
        return Err(EFFECT.into());
    }
    // SQLite counts each TEMP increment, but omits implicit REPLACE deletes.
    if delta < 2 * observed - deletes || delta > 2 * observed {
        return Err(EFFECT.into());
    }
    Ok((
        value,
        json!(counts
            .into_iter()
            .map(|(table, count)| json!({"table":table,"count":count}))
            .collect::<Vec<_>>()),
    ))
}

#[test]
fn w6_collection_write_is_bound_to_one_shift_and_cannot_delete() {
    let mut db = Connection::open_in_memory().unwrap();
    let observer = WriteObserver::install(&mut db).unwrap();
    let conn = observer.connection();
    conn.execute_batch(
        "CREATE TABLE local_settings(setting_category TEXT,setting_key TEXT,setting_value TEXT,
            updated_at TEXT, UNIQUE(setting_category,setting_key));
         INSERT INTO local_settings VALUES('shift_net_collections_v1','cashier','old','now');",
    )
    .unwrap();
    for (category, shift) in [
        ("restaurant", "cashier"),
        ("shift_net_collections_v1", "other"),
    ] {
        conn.execute_batch("BEGIN").unwrap();
        let result =
            observe_writes_with_rules(&observer, &[], (&[], EFFECT, Some("cashier")), || {
                crate::db::set_setting(conn, category, shift, "bad")
            });
        assert!(result.is_err());
        conn.execute_batch("ROLLBACK").unwrap();
    }
    conn.execute_batch("BEGIN; UPDATE local_settings SET setting_key='other'")
        .unwrap();
    let result = observe_writes_with_rules(&observer, &[], (&[], EFFECT, Some("cashier")), || {
        conn.execute_batch("UPDATE local_settings SET setting_key='cashier'")
            .map_err(guards::error)
    });
    assert_eq!(result.unwrap_err(), EFFECT);
    conn.execute_batch("ROLLBACK; BEGIN").unwrap();
    let result = observe_writes_with_rules(&observer, &[], (&[], EFFECT, Some("cashier")), || {
        crate::db::delete_setting(conn, "shift_net_collections_v1", "cashier")
    });
    assert_eq!(result.unwrap_err(), EFFECT);
    conn.execute_batch("ROLLBACK; BEGIN").unwrap();
    let result = observe_writes_with_rules(&observer, &[], (&[], EFFECT, Some("cashier")), || {
        conn.execute_batch(
            "INSERT OR REPLACE INTO local_settings VALUES('shift_net_collections_v1','cashier','new','now')",
        ).map_err(guards::error)
    });
    assert_eq!(result.unwrap_err(), EFFECT);
    conn.execute_batch("ROLLBACK; BEGIN").unwrap();
    let (_, writes) =
        observe_writes_with_rules(&observer, &[], (&[], EFFECT, Some("cashier")), || {
            crate::db::set_setting(conn, "shift_net_collections_v1", "cashier", "new")
        })
        .unwrap();
    assert_eq!(writes, json!([{"table":"local_settings","count":1}]));
    assert_eq!(
        crate::db::get_setting(conn, "shift_net_collections_v1", "cashier").as_deref(),
        Some("new")
    );
    conn.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn owner_observer_rechecks_cached_writes_and_restores_after_refusal() {
    let mut db = Connection::open_in_memory().unwrap();
    let observer = WriteObserver::install(&mut db).unwrap();
    let conn = observer.connection();
    conn.execute_batch(
        "CREATE TABLE owned(id INTEGER PRIMARY KEY, amount INTEGER);
         INSERT INTO owned VALUES(1, 10); BEGIN",
    )
    .unwrap();
    let forbidden = "DELETE FROM owned WHERE id=1";
    drop(conn.prepare_cached(forbidden).unwrap());
    let result = observe_writes_with_rules(
        &observer,
        &["owned"],
        (&["owned"], "UPDATE_ONLY", None),
        || {
            assert!(conn.prepare_cached(forbidden).is_err());
            Ok(())
        },
    );
    // A command cannot swallow a refusal. After rollback, a new operation on
    // this connection gets its own rules and its own observed write count.
    assert_eq!(result.unwrap_err(), "UPDATE_ONLY");
    conn.execute_batch("ROLLBACK; BEGIN").unwrap();
    let (_, writes) = observe_writes(&observer, &["owned"], || {
        conn.execute(forbidden, []).map_err(guards::error)
    })
    .unwrap();
    assert_eq!(writes, json!([{"table":"owned","count":1}]));
    conn.execute_batch("ROLLBACK").unwrap();
    assert!(conn.is_autocommit());
    assert_eq!(
        conn.query_row("SELECT amount FROM owned", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        10
    );
}
