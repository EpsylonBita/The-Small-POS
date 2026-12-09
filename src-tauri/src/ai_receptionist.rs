use crate::{db, support::guards::Scope, sync::SyncState};
use serde_json::{json, Value};

pub(crate) const INBOX_PATH: &str = "/api/pos/ai-receptionist/inbox";
pub(crate) const SNAPSHOT_PREFIX: &str = "ai_receptionist_inbox:";
const UNAVAILABLE: &str = "AI_RECEPTIONIST_UNAVAILABLE";
/// How long a saved copy may be shown or kept. The server lists an open
/// message for seven days, so an older copy holds nothing still in use.
const SAVED_COPY_MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// A copy stamped a little ahead of this till's clock is still its own.
const SAVED_COPY_CLOCK_SLACK_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Copy)]
pub(crate) struct Signal {
    active: bool,
    inbox_revision: u64,
}

pub(crate) fn signal(response: &Value, scope: &Scope) -> Option<Signal> {
    let terminal = &response["terminal"];
    if response["success"] != true
        || terminal["organization_id"].as_str()? != scope.organization_id
        || terminal["branch_id"].as_str()? != scope.branch_id
        || terminal["terminal_id"].as_str()? != scope.terminal_id
    {
        return None;
    }
    let value = &response["ai_receptionist"];
    Some(Signal {
        active: value["active"].as_bool()?,
        inbox_revision: value["inbox_revision"]
            .as_u64()
            .filter(|revision| *revision <= 9_007_199_254_740_991)?,
    })
}

pub(crate) struct Observation {
    scope: Scope,
    auth_revision: u64,
    token: uuid::Uuid,
    signal: Signal,
}

impl Observation {
    pub(crate) fn publish(
        previous: &mut Option<Self>,
        scope: Scope,
        auth_revision: u64,
        signal: Signal,
    ) {
        let token = previous
            .as_ref()
            .filter(|value| {
                value.scope == scope
                    && value.auth_revision == auth_revision
                    && value.signal.active == signal.active
            })
            .map_or_else(uuid::Uuid::new_v4, |value| value.token);
        *previous = Some(Self {
            scope,
            auth_revision,
            token,
            signal,
        });
    }
}

/// Records one accepted signal for this pairing. When it says the plugin is
/// off, the saved copy is deleted too: the entry is hidden, and a later
/// activation fetches again.
pub(crate) fn observe(
    conn: &rusqlite::Connection,
    previous: &mut Option<Observation>,
    scope: Scope,
    auth_revision: u64,
    signal: Signal,
) {
    let already_off = previous
        .as_ref()
        .is_some_and(|value| value.scope == scope && !value.signal.active);
    if !signal.active && !already_off {
        let _ = forget_saved_copies(conn, None);
    }
    Observation::publish(previous, scope, auth_revision, signal);
}

/// Deletes every saved inbox copy on this till except the one under `keep`.
///
/// Callers' names, numbers and words must not outlive their use on a device:
/// the copy of an earlier pairing, of a plugin that was turned off and of
/// more than seven days ago all go. Nothing of a row is logged.
fn forget_saved_copies(conn: &rusqlite::Connection, keep: Option<&str>) -> Result<usize, String> {
    // A key range, so the (category, key) index answers it: every key that
    // starts with the prefix sorts before the prefix with its last character
    // (':') replaced by the next one (';').
    let mut end = SNAPSHOT_PREFIX.to_string();
    end.pop();
    end.push(';');
    conn.execute(
        "DELETE FROM local_settings
          WHERE setting_category = 'local'
            AND setting_key >= ?1 AND setting_key < ?2
            AND setting_key <> ?3",
        rusqlite::params![SNAPSHOT_PREFIX, end, keep.unwrap_or("")],
    )
    .map_err(|_| UNAVAILABLE.to_string())
}

/// The saved copy under `key`, if it is still in use. A copy fetched more
/// than seven days ago, or one that does not say when it was fetched, is
/// neither returned nor kept.
fn load_saved_copy(conn: &rusqlite::Connection, key: &str, now_ms: i64) -> Value {
    let Some(raw) = db::get_setting(conn, "local", key) else {
        return Value::Null;
    };
    let copy = serde_json::from_str::<Value>(&raw).ok();
    let in_use = copy
        .as_ref()
        .and_then(|value| value["fetchedAt"].as_i64())
        .is_some_and(|at| {
            at <= now_ms + SAVED_COPY_CLOCK_SLACK_MS && now_ms - at <= SAVED_COPY_MAX_AGE_MS
        });
    if in_use {
        copy.unwrap_or(Value::Null)
    } else {
        let _ = db::delete_setting(conn, "local", key);
        Value::Null
    }
}

#[cfg(test)]
pub(crate) fn test_retained_mark(sync: &SyncState) -> Option<(String, bool, u64)> {
    let retained = sync.ai_receptionist.lock().unwrap();
    let value = retained.as_ref()?;
    Some((
        value.token.to_string(),
        value.signal.active,
        value.signal.inbox_revision,
    ))
}

fn with_current<T>(
    db: &db::DbState,
    sync: &SyncState,
    run: impl FnOnce(&rusqlite::Connection, &Scope, Option<&Observation>) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let conn = db.conn.lock().map_err(|_| UNAVAILABLE)?;
    let Ok(scope) = crate::support::identity::local(&conn) else {
        // The pairing ended: no copy of it stays on the till.
        let _ = forget_saved_copies(&conn, None);
        *sync.ai_receptionist.lock().map_err(|_| UNAVAILABLE)? = None;
        return Ok(None);
    };
    let auth_revision = sync.receptionist_auth_revision()?;
    let mut retained = sync.ai_receptionist.lock().map_err(|_| UNAVAILABLE)?;
    if retained
        .as_ref()
        .is_some_and(|value| value.scope != scope || Some(value.auth_revision) != auth_revision)
    {
        *retained = None;
    }
    run(&conn, &scope, retained.as_ref()).map(Some)
}

pub(crate) fn active_scope(
    db: &db::DbState,
    sync: &SyncState,
    token: Option<&str>,
) -> Result<Scope, String> {
    if crate::commands::settings::terminal_connection_rebind_pending_fail_closed_public(db) {
        return Err(UNAVAILABLE.into());
    }
    let token = token.and_then(|value| uuid::Uuid::parse_str(value).ok());
    with_current(db, sync, |_, scope, retained| {
        if retained.is_some_and(|value| value.signal.active && Some(value.token) == token) {
            Ok(scope.clone())
        } else {
            Err(UNAVAILABLE.into())
        }
    })?
    .ok_or_else(|| UNAVAILABLE.into())
}

fn snapshot_key(scope: &Scope) -> String {
    format!(
        "{SNAPSHOT_PREFIX}{}",
        json!([scope.organization_id, scope.branch_id, scope.terminal_id])
    )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotRequest {
    token: String,
    snapshot: Option<Value>,
}

#[tauri::command]
pub(crate) async fn ai_receptionist_state(arg0: Option<SnapshotRequest>) -> Result<Value, String> {
    crate::database_lock::run_blocking_command("ai_receptionist_state", move || {
        // Borrowed through the main-thread bridge: a worker never owns an app handle.
        let db = crate::main_thread::state::<db::DbState>();
        let sync = crate::main_thread::state::<std::sync::Arc<SyncState>>();
        if crate::commands::settings::terminal_connection_rebind_pending_fail_closed_public(&db) {
            return Ok(Value::Null);
        }
        Ok(with_current(&db, &sync, |conn, scope, retained| {
            // A copy belongs to one pairing: whatever was saved for another
            // organization, branch or terminal goes before anything is read.
            let _ = forget_saved_copies(conn, Some(&snapshot_key(scope)));
            if let Some(request) = arg0 {
                let token = uuid::Uuid::parse_str(&request.token).ok();
                if !retained.is_some_and(|value| value.signal.active && Some(value.token) == token)
                {
                    return Ok(Value::Null);
                }
                let key = snapshot_key(scope);
                if let Some(snapshot) = request.snapshot {
                    db::set_setting(conn, "local", &key, &snapshot.to_string())
                        .map_err(|_| UNAVAILABLE)?;
                    return Ok(Value::Bool(true));
                }
                return Ok(load_saved_copy(
                    conn,
                    &key,
                    chrono::Utc::now().timestamp_millis(),
                ));
            }
            let time_zone = retained
                .and_then(|_| crate::store_time::resolve_store_time_zone(conn))
                .map(|zone| zone.name());
            let language = retained.and_then(|_| {
                [
                    ("restaurant", "language"),
                    ("organization", "language"),
                    ("organization", "locale"),
                    ("terminal", "language"),
                ]
                .into_iter()
                .find_map(|(category, key)| {
                    db::get_setting(conn, category, key).filter(|value| !value.trim().is_empty())
                })
            });
            Ok(json!({
                "organizationId": scope.organization_id,
                "branchId": scope.branch_id,
                "terminalId": scope.terminal_id,
                "timeZone": time_zone,
                "language": language,
                "mark": retained.map(|value| json!({
                    "active": value.signal.active,
                    "inboxRevision": value.signal.inbox_revision,
                    "token": value.token
                }))
            }))
        })?
        .unwrap_or(Value::Null))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(branch: &str) -> Scope {
        Scope {
            organization_id: "org-a".into(),
            branch_id: branch.into(),
            terminal_id: "till-a".into(),
        }
    }

    fn copy(fetched_at: i64) -> String {
        json!({"day": "2026-11-24", "fetchedAt": fetched_at, "messages": []}).to_string()
    }

    /// The saved copies and one neighbour of the same category.
    fn kept_keys(conn: &rusqlite::Connection) -> Vec<String> {
        let mut statement = conn
            .prepare(
                "SELECT setting_key FROM local_settings
                  WHERE setting_category = 'local'
                    AND (setting_key LIKE 'ai_receptionist_inbox:%'
                         OR setting_key LIKE 'printer_last_known_brand:%')
                  ORDER BY setting_key",
            )
            .unwrap();
        let keys = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        keys
    }

    #[test]
    fn a_changed_or_ended_pairing_leaves_no_copy_of_the_earlier_one() {
        let db = crate::tests::harness::TestDb::open();
        let conn = db.state.conn.lock().unwrap();
        let here = snapshot_key(&scope("branch-a"));
        let elsewhere = snapshot_key(&scope("branch-b"));
        let neighbour = "printer_last_known_brand:192.0.2.1".to_string();
        db::set_setting(&conn, "local", &here, &copy(1)).unwrap();
        db::set_setting(&conn, "local", &elsewhere, &copy(1)).unwrap();
        db::set_setting(&conn, "local", &neighbour, "star").unwrap();

        // The till is now paired with branch-b: the copy of branch-a goes,
        // and nothing else of the category is touched.
        assert_eq!(forget_saved_copies(&conn, Some(&elsewhere)), Ok(1));
        assert_eq!(kept_keys(&conn), vec![elsewhere.clone(), neighbour.clone()]);

        // The pairing ended: no copy is left.
        assert_eq!(forget_saved_copies(&conn, None), Ok(1));
        assert_eq!(kept_keys(&conn), vec![neighbour]);
    }

    #[test]
    fn an_inactive_signal_deletes_the_saved_copy() {
        let db = crate::tests::harness::TestDb::open();
        let conn = db.state.conn.lock().unwrap();
        let key = snapshot_key(&scope("branch-a"));
        db::set_setting(&conn, "local", &key, &copy(1)).unwrap();
        let mut retained = None;

        // An active signal keeps the copy.
        let on = Signal {
            active: true,
            inbox_revision: 3,
        };
        observe(&conn, &mut retained, scope("branch-a"), 7, on);
        assert_eq!(kept_keys(&conn), vec![key.clone()]);

        // The plugin is turned off: the entry hides and the callers' details go.
        let off = Signal {
            active: false,
            inbox_revision: 3,
        };
        observe(&conn, &mut retained, scope("branch-a"), 7, off);
        assert!(kept_keys(&conn).is_empty());
        assert!(retained.as_ref().is_some_and(|value| !value.signal.active));
    }

    #[test]
    fn a_copy_older_than_seven_days_is_neither_returned_nor_kept() {
        let db = crate::tests::harness::TestDb::open();
        let conn = db.state.conn.lock().unwrap();
        let key = snapshot_key(&scope("branch-a"));
        let now = 1_800_000_000_000_i64;

        // Fetched an hour ago: still in use.
        db::set_setting(&conn, "local", &key, &copy(now - 3_600_000)).unwrap();
        assert_eq!(
            load_saved_copy(&conn, &key, now)["fetchedAt"],
            json!(now - 3_600_000)
        );
        assert_eq!(kept_keys(&conn), vec![key.clone()]);

        // Seven days and a minute: not returned, and deleted.
        let old = now - SAVED_COPY_MAX_AGE_MS - 60_000;
        db::set_setting(&conn, "local", &key, &copy(old)).unwrap();
        assert_eq!(load_saved_copy(&conn, &key, now), Value::Null);
        assert!(kept_keys(&conn).is_empty());

        // A copy that does not say when it was fetched is treated the same.
        db::set_setting(&conn, "local", &key, r#"{"day":null,"messages":[]}"#).unwrap();
        assert_eq!(load_saved_copy(&conn, &key, now), Value::Null);
        assert!(kept_keys(&conn).is_empty());
    }
}
