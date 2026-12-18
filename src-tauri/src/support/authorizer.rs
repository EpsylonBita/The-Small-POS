//! Engine policy for payloads. Native bookkeeping has a scoped, non-SQL bypass.
use super::{contracts, guards, replica};
use rusqlite::{
    hooks::{AuthAction, AuthContext, Authorization},
    Connection,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[derive(Default, Clone)]
pub struct Facts {
    pub writes: BTreeMap<String, BTreeSet<String>>,
    pub reads: BTreeMap<String, BTreeSet<String>>,
    pub functions: BTreeSet<String>,
    pub pii: BTreeSet<String>,
}
impl Facts {
    pub fn writes_json(&self) -> Value {
        json!(self
            .writes
            .iter()
            .map(|(t, c)| json!({"table":t,"columns":c}))
            .collect::<Vec<_>>())
    }
    pub fn reads_json(&self) -> Value {
        json!(self
            .reads
            .iter()
            .map(|(t, c)| json!({"table":t,"columns":c}))
            .collect::<Vec<_>>())
    }
}
pub struct Policy {
    internal: AtomicBool,
    printer_defaults: AtomicBool,
    confirmed: bool,
    pub facts: Mutex<Facts>,
    triggers: BTreeSet<String>,
    tables: BTreeSet<String>,
    accessors: BTreeSet<String>,
}
pub fn allowed_function(name: &str) -> bool {
    contracts::shared().functions["allowlist"]
        .as_object()
        .is_some_and(|g| {
            g.values().any(|v| {
                v.as_array()
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name)))
            })
        })
}
pub fn install(
    conn: &mut Connection,
    triggers: BTreeSet<String>,
    tables: BTreeSet<String>,
    accessors: BTreeSet<String>,
) -> Result<Arc<Policy>, String> {
    install_mode(conn, triggers, tables, accessors, false)
}
pub fn install_confirmed(
    conn: &mut Connection,
    tables: BTreeSet<String>,
    accessors: BTreeSet<String>,
) -> Result<Arc<Policy>, String> {
    install_mode(conn, BTreeSet::new(), tables, accessors, true)
}
fn install_mode(
    conn: &mut Connection,
    triggers: BTreeSet<String>,
    tables: BTreeSet<String>,
    accessors: BTreeSet<String>,
    confirmed: bool,
) -> Result<Arc<Policy>, String> {
    let policy = Arc::new(Policy {
        internal: AtomicBool::new(false),
        printer_defaults: AtomicBool::new(false),
        confirmed,
        facts: Mutex::new(Facts::default()),
        triggers,
        tables,
        accessors,
    });
    let own = policy.clone();
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        if own.internal.load(Ordering::Acquire) {
            return Authorization::Allow;
        }
        // Only TEMP triggers just installed by native code may read eligibility
        // evidence. Payloads cannot create/drop/alter triggers or change mode.
        if let Some(trigger) = ctx.accessor {
            if own.triggers.contains(trigger) {
                return Authorization::Allow;
            }
            if own.accessors.contains(trigger) {
                return Authorization::Deny;
            }
            // SQLite also uses this field for CTEs. Continue through the real
            // read/function/write checks for their derived expressions.
        }
        if ctx.database_name.is_some_and(|d| d != "main") {
            return Authorization::Deny;
        }
        let Ok(mut facts) = own.facts.lock() else {
            return Authorization::Deny;
        };
        match ctx.action {
            AuthAction::Select | AuthAction::Recursive => {
                if own.confirmed {
                    Authorization::Deny
                } else {
                    Authorization::Allow
                }
            }
            AuthAction::Read {
                table_name,
                column_name,
            } => {
                if table_name.starts_with("sqlite_") {
                    return Authorization::Deny;
                }
                // CTE/derived cursor names are not business tables. Their
                // underlying reads are separately authorized by SQLite.
                let real = own.tables.contains(table_name);
                let secret_table = replica::desktop_map()["tables"]
                    .get(table_name)
                    .is_none_or(|t| t["classification"] == "secret");
                if real
                    && (secret_table
                        || replica::classification(table_name, column_name) == "secret"
                            && !column_name.is_empty())
                {
                    return Authorization::Deny;
                }
                facts
                    .reads
                    .entry(table_name.into())
                    .or_default()
                    .insert(column_name.into());
                if real
                    && matches!(
                        replica::classification(table_name, column_name),
                        "pii" | "free_text"
                    )
                {
                    facts.pii.insert(format!("{table_name}.{column_name}"));
                }
                Authorization::Allow
            }
            AuthAction::Update {
                table_name,
                column_name,
            } if write_policy(table_name, own.confirmed)["update"]
                .as_array()
                .is_some_and(|a| a.iter().any(|c| c.as_str() == Some(column_name))) =>
            {
                facts
                    .writes
                    .entry(table_name.into())
                    .or_default()
                    .insert(column_name.into());
                Authorization::Allow
            }
            AuthAction::Delete { table_name }
                if guards::policy(table_name)["delete"] == "operational_key" =>
            {
                facts.writes.entry(table_name.into()).or_default();
                Authorization::Allow
            }
            // INSERT stays fail-closed: Windows settings generate a protected
            // random primary key that the legacy insert proof cannot replay.
            // SQLite 3.55 also reports the local_settings column defaults
            // during UPDATE/DELETE preparation. These functions belong to
            // the schema, not the function-free, bound printer statement.
            AuthAction::Function { function_name }
                if own.printer_defaults.load(Ordering::Acquire)
                    && ctx.accessor.is_none()
                    && facts.writes.len() == 1
                    && facts.writes.contains_key("local_settings")
                    && matches!(function_name, "lower" | "hex" | "randomblob" | "datetime") =>
            {
                Authorization::Allow
            }
            AuthAction::Function { function_name } if allowed_function(function_name) => {
                facts.functions.insert(function_name.into());
                Authorization::Allow
            }
            _ => Authorization::Deny,
        }
    }))
    .map_err(guards::error)?;
    Ok(policy)
}
struct Reset<'a>(&'a AtomicBool, bool);
impl Drop for Reset<'_> {
    fn drop(&mut self) {
        self.0.store(self.1, Ordering::Release);
    }
}
/// Only these anonymous-parameter statements contain no user SQL expressions.
/// Inspection compiles without executing. The actual write must also bind a
/// reviewed printer key. Never add randomblob to the payload allowlist.
fn printer_defaults<'a>(
    policy: &'a Policy,
    sql: &str,
    bindings: Option<&[rusqlite::types::Value]>,
) -> Result<Reset<'a>, String> {
    use rusqlite::types::Value::Text;
    const UPDATE: &str =
        "UPDATE local_settings SET setting_value=? WHERE setting_category=? AND setting_key=?";
    const DELETE: &str = "DELETE FROM local_settings WHERE setting_category=? AND setting_key=?";
    let sql = sql.trim();
    let sql = sql.strip_suffix(';').unwrap_or(sql).trim_end();
    let update = sql.eq_ignore_ascii_case(UPDATE);
    let enabled = update || sql.eq_ignore_ascii_case(DELETE);
    if enabled
        && !match bindings {
            None => true,
            Some([_, Text(category), Text(key)]) if update => replica::safe_key(category, key),
            Some([Text(category), Text(key)]) if !update => replica::safe_key(category, key),
            _ => false,
        }
    {
        return Err("POLICY_REFUSED".into());
    }
    Ok(Reset(
        &policy.printer_defaults,
        policy.printer_defaults.swap(enabled, Ordering::AcqRel),
    ))
}
pub struct NativeScope<'a> {
    _reset: Reset<'a>,
}
/// Only native code can enter this scope. The default connection state denies
/// DDL and untrusted writes, including callers bypassing the payload helper.
pub fn native_scope(policy: &Policy) -> NativeScope<'_> {
    NativeScope {
        _reset: Reset(
            &policy.internal,
            policy.internal.swap(true, Ordering::AcqRel),
        ),
    }
}
pub fn internal<T>(policy: &Policy, f: impl FnOnce() -> T) -> T {
    let before = policy.internal.swap(true, Ordering::AcqRel);
    let _reset = Reset(&policy.internal, before);
    f()
}
pub fn single_statement(conn: &Connection, sql: &str) -> Result<(), String> {
    if sql.len() > 8000 {
        return Err("POLICY_REFUSED".into());
    }
    let sql = std::ffi::CString::new(sql).map_err(|_| "POLICY_REFUSED")?;
    let mut stmt = std::ptr::null_mut();
    let mut tail = std::ptr::null();
    // SQLite, not the lexical screen, decides the consumed statement boundary.
    let code = unsafe {
        rusqlite::ffi::sqlite3_prepare_v2(conn.handle(), sql.as_ptr(), -1, &mut stmt, &mut tail)
    };
    let ok = code == rusqlite::ffi::SQLITE_OK
        && !stmt.is_null()
        && (tail.is_null()
            || unsafe { std::ffi::CStr::from_ptr(tail) }
                .to_bytes()
                .iter()
                .all(u8::is_ascii_whitespace));
    if !stmt.is_null() {
        unsafe { rusqlite::ffi::sqlite3_finalize(stmt) };
    }
    if ok {
        Ok(())
    } else {
        Err(if code == rusqlite::ffi::SQLITE_INTERRUPT {
            "QUERY_TIMEOUT"
        } else {
            "POLICY_REFUSED"
        }
        .into())
    }
}
pub fn payload(conn: &Connection, policy: &Policy, sql: &str) -> Result<usize, String> {
    *policy.facts.lock().map_err(|_| "INTERNAL_ERROR")? = Facts::default();
    let before = policy.internal.swap(false, Ordering::AcqRel);
    let _reset = Reset(&policy.internal, before);
    single_statement(conn, sql)?;
    conn.execute(sql, []).map_err(guards::error)
}
pub fn inspect(conn: &Connection, policy: &Policy, sql: &str) -> Result<Facts, String> {
    *policy.facts.lock().map_err(|_| "INTERNAL_ERROR")? = Facts::default();
    let before = policy.internal.swap(false, Ordering::AcqRel);
    let _reset = Reset(&policy.internal, before);
    let _defaults = printer_defaults(policy, sql, None)?;
    single_statement(conn, sql)?;
    let facts = policy.facts.lock().map_err(|_| "INTERNAL_ERROR")?.clone();
    if facts.writes.is_empty() {
        return Err("POLICY_REFUSED".into());
    }
    Ok(facts)
}

pub fn write_policy(table: &str, confirmed: bool) -> &'static Value {
    let p = &contracts::shared().other["confirmed_commands"]["effective_tables"]["windows"]
        ["pos.db"][table];
    if confirmed && !p.is_null() {
        p
    } else {
        guards::policy(table)
    }
}
/// Anonymous SQLite bindings only. Omitted legacy params still use payload().
pub fn payload_bound(
    conn: &Connection,
    policy: &Policy,
    sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<usize, String> {
    *policy.facts.lock().map_err(|_| "INTERNAL_ERROR")? = Facts::default();
    let before = policy.internal.swap(false, Ordering::AcqRel);
    let _reset = Reset(&policy.internal, before);
    let _defaults = printer_defaults(policy, sql, Some(params))?;
    single_statement(conn, sql)?;
    let mut s = conn.prepare(sql).map_err(guards::error)?;
    if s.parameter_count() != params.len()
        || (1..=s.parameter_count()).any(|i| s.parameter_name(i).is_some())
    {
        return Err("INVALID_INPUT".into());
    }
    s.execute(rusqlite::params_from_iter(params))
        .map_err(guards::error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::types::Value::Text;

    #[test]
    fn implicit_printer_defaults_are_not_payload_functions_or_reusable_authority() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE local_settings(
                id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
                setting_category TEXT, setting_key TEXT, setting_value TEXT,
                updated_at TEXT DEFAULT (datetime('now')));
             INSERT INTO local_settings(setting_category,setting_key,setting_value)
             VALUES ('local','printer_last_known_brand:host','old'), ('local','api_key','private');",
        ).unwrap();
        let policy = install_confirmed(
            &mut conn,
            BTreeSet::from(["local_settings".into()]),
            BTreeSet::new(),
        )
        .unwrap();
        let sql =
            "UPDATE local_settings SET setting_value=? WHERE setting_category=? AND setting_key=?";
        let mut params = [
            Text("new".into()),
            Text("local".into()),
            Text("printer_last_known_brand:host".into()),
        ];
        assert!(inspect(&conn, &policy, sql).unwrap().functions.is_empty());
        assert_eq!(payload_bound(&conn, &policy, sql, &params).unwrap(), 1);
        assert!(!allowed_function("randomblob"));
        params[2] = Text("api_key".into());
        assert!(payload_bound(&conn, &policy, sql, &params).is_err());
        assert!(!policy.printer_defaults.load(Ordering::Acquire));
        assert!(inspect(&conn, &policy,
            "UPDATE local_settings SET setting_value=hex(randomblob(16)) WHERE setting_category=? AND setting_key=?"
        ).is_err());
        assert!(conn.prepare("SELECT randomblob(16)").is_err());
        let private: String = internal(&policy, || {
            conn.query_row(
                "SELECT setting_value FROM local_settings WHERE setting_key='api_key'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
        assert_eq!(private, "private");
    }
}
