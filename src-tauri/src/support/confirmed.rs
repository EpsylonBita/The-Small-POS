//! Explicit conversational authority. This module never consumes a passkey or
//! requests an on-site approval. The existing passkey executor is independent.
use super::{
    clock,
    contracts::{self, Command},
    critical_op, delivery, guards,
    session::Runtime,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{sync::atomic::Ordering, time::Instant};
use tauri::Manager;

pub const KIND: &str = "till_confirmed_command";
pub const CAPABILITY: &str = "support.founder-confirmed-commands.v1";
pub const CONSENT_VERSION: &str = "1.1";

/// Observe UI/session authority away from the business writer reservation.
/// The owner transaction checks only the sticky permit bit and its deadline.
pub(super) struct AuthorityWatch(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for AuthorityWatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
pub(super) fn watch_authority(
    _app: &tauri::AppHandle,
    c: &Command,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<AuthorityWatch, String> {
    // A command only arrives through the running transport, so the runtime is
    // already installed and `session::runtime` (which installs it) is not needed.
    // Lib tests reach this code; the window lookup they must not link is in
    // `dispatch::window_visible`, which has a test stub (0xc0000139).
    let rt = super::session::installed_runtime()?;
    let c = c.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = stop.clone();
    std::thread::spawn(move || {
        while !done.load(Ordering::Acquire) {
            if current_authority(&rt, &c).is_err() {
                cancel.store(true, Ordering::Release);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    Ok(AuthorityWatch(stop))
}
#[cfg(test)]
thread_local! {
    static BEFORE_POST_SAVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub fn before_post_save_for_test(f: impl FnOnce() + 'static) {
    BEFORE_POST_SAVE.with(|hook| *hook.borrow_mut() = Some(Box::new(f)));
}
pub fn save_post(store: &Connection, snapshot: &str, post: &Value) -> Result<(), String> {
    #[cfg(test)]
    BEFORE_POST_SAVE.with(|hook| {
        if let Some(f) = hook.borrow_mut().take() {
            f();
        }
    });
    if store
        .execute(
            "UPDATE support_snapshots SET post_change_watermark_json=? WHERE id=?",
            params![post.to_string(), snapshot],
        )
        .map_err(|_| "OUTCOME_UNKNOWN")?
        != 1
    {
        return Err("OUTCOME_UNKNOWN".into());
    }
    Ok(())
}

#[cfg(test)]
pub fn availability_ok(v: &Value, age: Option<u64>) -> bool {
    v["available"] == true
        && v["min_protocol_version"].as_u64().is_some_and(|n| n <= 1)
        && v["tiers_enabled"]
            .as_array()
            .is_some_and(|a| a.iter().any(|n| n == 3))
        && !v["disabled_tools"]
            .as_array()
            .is_none_or(|a| a.iter().any(|n| n == KIND))
        && v["confirmed_commands"] == true
        && v["consent"]["state"] == "valid"
        && (v["consent"]["text_version"] == CONSENT_VERSION
            || v["consent"]["text_version"] == super::app_commands::consent_version())
        && age.is_some_and(|ms| ms < contracts::cap("transport", "heartbeatMs"))
}

#[cfg(test)]
pub fn validate(c: &Command, admitted: bool) -> Result<(), &'static str> {
    validate_for_session(c, admitted, super::app_commands::advertised(), None)
}

pub(super) fn validate_for_session(
    c: &Command,
    admitted: bool,
    app_commands_advertised: bool,
    now: Option<i64>,
) -> Result<(), &'static str> {
    if !admitted {
        return Err("TIER_NOT_ALLOWED");
    }
    let app_command = super::app_commands::handles(c);
    if app_command && !app_commands_advertised {
        return Err("FEATURE_DISABLED");
    }
    if c.approval.is_some()
        || c.payload["mode"] != "founder_conversation"
        || c.payload["idempotency_key"] != c.idempotency_key
        || (c.payload["step"] != "sql_dry_run" && c.payload["founder_confirmed"] != true)
    {
        return Err("INVALID_INPUT");
    }
    for (key, max) in [("explanation", 300), ("reason", 200)] {
        let text = c.payload[key].as_str().ok_or("INVALID_INPUT")?;
        if text != text.trim()
            || !(10..=max).contains(&text.chars().count())
            || crate::diagnostics::scrub_and_bound_text(text, max) != text
        {
            return Err("POLICY_REFUSED");
        }
    }
    if app_command {
        super::app_commands::validate(c, now)?;
    }
    super::confirmed_payment_receipt::validate(c)?;
    if c.payload.get("proposal").is_some() {
        super::confirmed_sql::params_of(&c.payload["proposal"]).map_err(|_| "POLICY_REFUSED")?;
        let sql = c.payload["proposal"]["sql"]
            .as_str()
            .ok_or("INVALID_INPUT")?;
        if crate::diagnostics::scrub_and_bound_text(sql, 8000) != sql
            || super::redaction::scrub_pan(sql) != sql
        {
            return Err("POLICY_REFUSED");
        }
    }
    Ok(())
}

/// A typed action accepts consent 1.1 or the later 1.2 text, which keeps
/// every 1.1 promise (as the server's `acceptsConfirmedActionConsent`). An app
/// command needs 1.2; its capability is checked at admission.
pub(super) fn consent_pinned(store: &Connection, c: &Command) -> Result<bool, String> {
    let app_command = super::app_commands::handles(c);
    store
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM support_confirmed_sessions WHERE session_id=?1
            AND mode='founder_conversation' AND (consent_version=?2 OR (?3 AND consent_version=?4)))",
            params![
                c.session_id,
                if app_command {
                    super::app_commands::consent_version()
                } else {
                    CONSENT_VERSION
                },
                !app_command,
                super::app_commands::consent_version()
            ],
            |r| r.get(0),
        )
        .map_err(guards::error)
}

pub fn current(_app: &tauri::AppHandle, rt: &Runtime, c: &Command) -> Result<(), String> {
    current_authority(rt, c)
}

/// The same check for an owner that keeps no app handle: a `tauri::AppHandle`
/// held in a static makes the Windows lib test binary fail to load (0xc0000139).
pub(crate) fn current_authority(rt: &Runtime, c: &Command) -> Result<(), String> {
    if !rt.banner_ready.load(Ordering::Acquire) || !super::dispatch::window_visible() {
        return Err("TILL_PAUSED".into());
    }
    let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
    let s = core.session.as_ref().ok_or("SESSION_ENDED")?;
    if !core.confirmed_authority_fresh(Instant::now()) {
        return Err("FEATURE_DISABLED".into());
    }
    delivery::recheck(c, &s.admission, &core.clock, Instant::now()).map_err(str::to_string)?;
    if !consent_pinned(&core.executor.db.conn, c)? {
        return Err("TIER_NOT_ALLOWED".into());
    }
    let context = core.approval_context()?;
    if core
        .verifier
        .is_unattended(&core.executor.db.conn, &context)?
    {
        return Err("TIER_NOT_ALLOWED".into());
    }
    Ok(())
}

/// Append in the caller's support transaction, before any business work.
pub fn event(store: &Connection, c: &Command, name: &str, now: i64) -> Result<(), String> {
    if c.kind != KIND {
        return Ok(());
    }
    let safe = |key: &str| {
        crate::diagnostics::scrub_and_bound_text(
            c.payload[key]
                .as_str()
                .unwrap_or("Command refused before admission"),
            if key == "reason" { 200 } else { 300 },
        )
    };
    let mut details = json!({"event":name,"command_id":c.command_id,"session_id":c.session_id,"explanation":safe("explanation"),"reason":safe("reason"),"payload_sha256":c.payload_sha256,"at":clock::iso(now)});
    let action = &c.payload["action"];
    if super::app_commands::shows_mutation_notice(c) {
        details["app_command_mutation"] = json!(true);
    }
    if super::confirmed_payment_receipt::handles(c) {
        let input = &action["inputs"];
        if ["order_id", "server_payment_id"].iter().all(|key| {
            input[*key]
                .as_str()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        }) {
            details["label"] = json!({"key":"restorePaymentReceiptMirror","values":{
                "order_id":input["order_id"], "server_payment_id":input["server_payment_id"]
            }});
        }
    } else if action["action_id"] == "remedy.run.v1" {
        if let Some(recipe) = action["inputs"]["recipe"]["id"]
            .as_str()
            .and_then(crate::order_notice_recovery::CorrectionRecipe::from_id)
        {
            let key = if recipe == crate::order_notice_recovery::CorrectionRecipe::Resend {
                "resendCustomerCorrection"
            } else {
                "keepServerCustomerDetails"
            };
            if let Some(id) = action["inputs"]["order_id"]
                .as_str()
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            {
                details["label"] = json!({"key":key,"values":{"order_id":id}});
            }
        }
    } else if let Some(key) = match action["action_id"].as_str() {
        Some("queue.retry_row.v2") => Some("retryParkedRow"),
        Some("queue.set_aside.v2") => Some("setAsideParkedGroup"),
        Some("queue.return_to_queue.v2") => Some("returnParkedGroup"),
        _ => None,
    } {
        if let Some(id) = action["inputs"]["queue_id"].as_str().filter(|id| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        }) {
            details["label"] = json!({"key":key,"values":{"queue_id":id}});
        }
    }
    store.execute("INSERT INTO support_confirmed_events(session_id,command_id,event,details_json,created_at) VALUES(?1,?2,?3,?4,?5)",params![c.session_id,c.command_id,name,details.to_string(),clock::iso(now)]).map_err(guards::error)?;
    Ok(())
}

pub fn rate(store: &Connection, c: &Command, now: i64) -> Result<(), &'static str> {
    if c.kind != KIND {
        return Ok(());
    }
    // A support plan's app commands have their own limits, apart from every
    // other confirmed command's.
    let app = super::app_commands::handles(c);
    let preview = app && c.payload["action"]["inputs"]["mode"] == "preview";
    let (limit, interval) = match (app, preview) {
        (false, _) => (
            contracts::cap("confirmed", "perSession"),
            contracts::cap("confirmed", "intervalMs"),
        ),
        (true, true) => (contracts::cap("appCommands", "previewsPerSession"), 0),
        (true, false) => (
            contracts::cap("appCommands", "perSession"),
            contracts::cap("appCommands", "runIntervalMs"),
        ),
    };
    let (count, last): (u64, Option<String>) = store
        .query_row(
            "SELECT count(*),max(accepted_at) FROM support_accepted_commands
             WHERE session_id=?1 AND kind=?2
               AND coalesce(json_extract(envelope_json,'$.payload.action.action_id')=?3,0)=?4
               AND (?4=0 OR coalesce(json_extract(envelope_json,'$.payload.action.inputs.mode')='preview',0)=?5)",
            params![
                c.session_id,
                KIND,
                super::app_commands::action_id(),
                app,
                preview
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| "INTERNAL_ERROR")?;
    if count >= limit
        || last
            .and_then(|s| clock::parse(&s).ok())
            .is_some_and(|at| now - at < interval as i64)
    {
        return Err("RATE_LIMITED");
    }
    Ok(())
}

pub fn history(store: &Connection, scope: &guards::Scope) -> Result<Value, String> {
    let scope_json=json!({"organization_id":scope.organization_id,"branch_id":scope.branch_id,"terminal_id":scope.terminal_id}).to_string();
    let mut q=store.prepare("SELECT e.details_json,e.event,c.result_json FROM support_confirmed_events e LEFT JOIN support_accepted_commands c ON c.command_id=e.command_id JOIN support_evidence_sessions s ON s.session_id=e.session_id WHERE s.scope_json=?1 AND e.id=(SELECT max(latest.id) FROM support_confirmed_events latest WHERE latest.command_id=e.command_id AND latest.event<>'confirmed_app_command_intent') ORDER BY e.id DESC LIMIT 20").map_err(guards::error)?;
    let rows = q
        .query_map([scope_json], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(guards::error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(guards::error)?;
    rows.into_iter()
        .map(|(s, event, result)| {
            let mut v: Value = serde_json::from_str(&s).map_err(|_| "INTERNAL_ERROR")?;
            v["state"] = json!(event.trim_start_matches("confirmed_command_"));
            if let Some(result) = result {
                let r: Value = serde_json::from_str(&result).map_err(|_| "INTERNAL_ERROR")?;
                let data = &r["data"];
                v["outcome"] = if matches!(
                    data["operation"].as_str(),
                    Some(
                        "order.cancel"
                            | "receipt.reprint"
                            | "order.correct"
                            | "order.refund"
                            | "payment.change_method"
                            | "shift.close"
                            | "shift.open"
                            | "order.create"
                    )
                ) {
                    match data["status"].as_str() {
                        Some("done") => json!("resolved"),
                        Some("pending") => json!("pending"),
                        Some("unknown") => json!("unknown"),
                        Some("refused") => json!("failed"),
                        _ => Value::Null,
                    }
                } else {
                    data["outcome"].clone()
                };
            }
            Ok(v)
        })
        .collect::<Result<Vec<_>, String>>()
        .map(Value::Array)
}

pub fn run(
    app: &tauri::AppHandle,
    rt: &Runtime,
    store: &Connection,
    c: &Command,
    fiscal: Option<super::app_commands::Preflight>,
    shift_readiness: Option<super::app_commands::shift_close::Readiness>,
) -> Result<Value, String> {
    if super::app_commands::handles(c) {
        return super::app_commands::run(app, rt, store, c, fiscal, shift_readiness);
    }
    current(app, rt, c)?;
    if critical_op::global().active() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    let live = app.state::<crate::db::DbState>().db_path.clone();
    if super::confirmed_payment_receipt::handles(c) {
        let state = app.state::<crate::db::DbState>();
        let read = Connection::open_with_flags(&live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        let scope = super::identity::observed_session(&read, &live, &c.session_id)?;
        let (now, expires) = {
            let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
            let session = core.session.as_ref().ok_or("SESSION_ENDED")?;
            (
                core.now(),
                clock::parse(&c.expires_at)?.min(clock::parse(&session.admission.max_expires_at)?),
            )
        };
        drop(read);
        let deadline = Instant::now()
            + std::time::Duration::from_millis(expires.saturating_sub(now).max(0) as u64);
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _watch = watch_authority(app, c, cancelled.clone())?;
        return super::confirmed_payment_receipt::run(
            store,
            &live,
            c,
            &scope,
            &state,
            || {
                if !rt.banner_ready.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire) {
                    return Err("SESSION_ENDED".into());
                }
                if Instant::now() >= deadline {
                    return Err("COMMAND_EXPIRED".into());
                }
                Ok(())
            },
            now,
        );
    }
    if c.payload["action"]["action_id"] == "recovery.undo_snapshot.v1" {
        return super::confirmed_restore::run(app, rt, store, &live, c);
    }
    let gate = critical_op::global();
    let handoff = gate
        .register_process_cancel(|| {})
        .map_err(str::to_string)?;
    let permit = gate
        .try_begin_support(false, None)
        .map_err(str::to_string)?;
    let db = super::replica::read_connection(
        &live,
        &permit,
        Instant::now() + std::time::Duration::from_secs(2),
    )?;
    let scope = {
        let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
        let scope = super::identity::for_session(&db, &core, &c.session_id)?;
        if super::confirmed_recovery::handles(c)
            && super::identity::observed_session(&db, &live, &c.session_id)? != scope
        {
            return Err("PAYLOAD_DRIFT".into());
        }
        scope
    };
    drop(db);
    let now = { rt.core.lock().map_err(|_| "INTERNAL_ERROR")?.now() };
    if c.payload["step"] == "sql_dry_run" {
        return super::confirmed_sql::dry(store, &live, c, &scope, now, &permit);
    }
    let read_watch = watch_authority(app, c, permit.cancelled.clone())?;
    let prepared = if super::confirmed_state_actions::handles(c) {
        current(app, rt, c)?;
        Some(
            super::confirmed_state_actions::prepare(app, c, &live, &scope, &permit)
                .map_err(super::confirmed_state_actions::failure)?,
        )
    } else {
        None
    };
    let server_void = matches!(
        prepared.as_ref(),
        Some(super::confirmed_state_actions::Prepared::Shift { .. })
    );
    let result: Result<Value, String> = (|| {
        let snap =
            super::snapshot::take(store, &live, &c.session_id, None, "pre_command", &permit)?;
        if permit.is_cancelled() || handoff.is_cancelled() {
            return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
        }
        let correction = if c.payload["action"]["action_id"] == "remedy.run.v1" {
            let inputs = &c.payload["action"]["inputs"];
            let db = crate::db::DbState {
                conn: std::sync::Mutex::new(crate::order_notice_recovery::observer_connection(
                    &live, false,
                )?),
                db_path: live.clone(),
            };
            Some(
                super::confirmed_recovery::prepare_correction(
                    &db,
                    &scope,
                    inputs["target_key"].as_str().ok_or("INVALID_INPUT")?,
                    inputs["order_id"].as_str().ok_or("INVALID_INPUT")?,
                    &permit,
                    || {
                        current(app, rt, c)?;
                        if permit.is_cancelled() || handoff.is_cancelled() {
                            return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
                        }
                        Ok(())
                    },
                )
                .map_err(super::confirmed_recovery::refusal)?,
            )
        } else {
            None
        };
        drop(read_watch);
        drop(permit);
        let writer = gate.try_begin_support(true, None).map_err(str::to_string)?;
        current(app, rt, c)?;
        let (now, end) = {
            let core = rt.core.lock().map_err(|_| "INTERNAL_ERROR")?;
            let session = core.session.as_ref().ok_or("SESSION_ENDED")?;
            (
                core.now(),
                clock::parse(&session.admission.max_expires_at)
                    .map_err(str::to_string)?
                    .min(clock::parse(&c.expires_at).map_err(str::to_string)?),
            )
        };
        let authority_start = Instant::now();
        let remaining = end
            .checked_sub(now)
            .filter(|n| *n > 0)
            .ok_or("COMMAND_EXPIRED")? as u64;
        let _watch = watch_authority(app, c, writer.cancelled.clone())?;
        let recheck = || {
            if handoff.is_cancelled()
                || writer.is_cancelled()
                || !rt.banner_ready.load(Ordering::Acquire)
            {
                return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
            }
            if authority_start.elapsed() >= std::time::Duration::from_millis(remaining) {
                return Err("COMMAND_EXPIRED".into());
            }
            Ok(())
        };
        recheck()?;
        match c.payload["step"].as_str() {
            Some("sql_execute") => {
                super::confirmed_sql::execute(store, &live, c, &scope, now, &writer, &snap, recheck)
            }
            Some("action") => {
                let result = if super::confirmed_recovery::handles(c) {
                    super::confirmed_recovery::run(
                        store, &live, c, &scope, now, &writer, &snap, correction, recheck,
                    )
                    .map_err(super::confirmed_recovery::refusal)
                } else if let Some(prepared) = prepared {
                    super::confirmed_state_actions::run(
                        store, &live, c, &scope, now, &writer, &snap, prepared, recheck,
                    )
                    .map_err(super::confirmed_state_actions::failure)
                } else {
                    super::confirmed_actions::run(
                        store, &live, c, &scope, now, &writer, &snap, recheck,
                    )
                }?;
                if result["evidence"]["kind"] == "shift_void" {
                    let _ = crate::main_thread::emit(
                        "shift_updated",
                        json!({"action":"void","shiftId":result["evidence"]["shift_id"]}),
                    );
                } else if result["evidence"]["kind"] == "order_adopt" {
                    let _ = crate::main_thread::emit(
                        "order_realtime_update",
                        json!({"orderId":result["evidence"]["order_id"]}),
                    );
                    let _ = crate::main_thread::emit(
                        "order_status_updated",
                        json!({
                            "orderId": result["evidence"]["order_id"],
                            "status": result["evidence"]["after_status"],
                        }),
                    );
                }
                Ok(result)
            }
            _ => Err("INVALID_INPUT".into()),
        }
    })();
    // The server has already deleted this check-in. A snapshot, End, critical
    // preemption or local-phase failure must never claim that nothing happened.
    if server_void {
        result.map_err(|_| "OUTCOME_UNKNOWN".into())
    } else {
        result
    }
}
