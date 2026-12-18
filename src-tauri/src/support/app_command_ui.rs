use super::{
    checkout_value, confirmed, confirmed_hash, contracts, critical_op, guards, identity, input,
    outcome, read_intent, record_intent, snapshot, Runtime, BUSY, EFFECT,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tauri::Manager;

const NOTICE_TIME: Duration = Duration::from_millis(1500);
const CHECK_INTERVAL: Duration = Duration::from_millis(10);
static VISIBLE_PAGE: AtomicU64 = AtomicU64::new(0);
static RETIRED_PAGE: Mutex<u64> = Mutex::new(0);

pub(in crate::support) fn with_current_banner_page(payload: Option<&Value>, task: impl FnOnce()) {
    let retired = RETIRED_PAGE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *retired == 0 || payload.and_then(|p| p["page_started_at"].as_u64()) != Some(*retired) {
        task();
    }
}

pub(in crate::support) fn observe_banner_page(visible: bool, payload: Option<&Value>) {
    with_current_banner_page(payload, || observe_page(&VISIBLE_PAGE, visible, payload));
}

fn observe_page(page: &AtomicU64, visible: bool, payload: Option<&Value>) {
    if let Some(started_at) = payload
        .filter(|p| visible && p["visible"] == true)
        .and_then(|p| p["page_started_at"].as_u64())
        .filter(|at| *at > 0)
    {
        page.store(started_at, Ordering::Release);
    }
}

fn page_changed(before: u64, observed: u64) -> bool {
    before > 0 && observed > 0 && before != observed
}

pub(super) fn process_run() -> &'static str {
    static PROCESS_RUN: OnceLock<String> = OnceLock::new();
    PROCESS_RUN.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

fn effect(c: &contracts::Command) -> Value {
    let action = if input(c)["operation"] == "app.restart" {
        "restart"
    } else {
        "reload"
    };
    json!({"money_legs":[],"writes":[],"ui":{"action":action}})
}

pub(super) fn preview_result(c: &contracts::Command, slot: &Value, now: i64) -> Value {
    let mut result = outcome(c, "previewed", effect(c), now);
    result["verification"] = json!({"checkout":checkout_value(slot)});
    result
}

pub(super) fn result(c: &contracts::Command, done: bool, now: i64) -> Value {
    outcome(c, if done { "done" } else { "unknown" }, effect(c), now)
}

fn process_changed(intent: &Value) -> bool {
    intent["process_run"]
        .as_str()
        .is_some_and(|run| uuid::Uuid::parse_str(run).is_ok() && run != process_run())
}

pub(super) fn recover(c: &contracts::Command, intent: &Value, now: i64) -> Value {
    let done = input(c)["operation"] == "app.restart" && process_changed(intent);
    let mut data = result(c, done, now);
    data["snapshot_ref"] = intent["snapshot_id"].clone();
    data
}

pub(in crate::support) fn pending_restart(
    store: &Connection,
) -> Result<Option<contracts::Command>, String> {
    let raw: Option<String> = store
        .query_row(
            "SELECT c.envelope_json FROM support_session_state s
            JOIN support_accepted_commands c ON c.command_id=s.resume_token AND c.session_id=s.session_id
            WHERE s.status='active' AND c.state='executing'
              AND c.started_at IS NOT NULL AND c.finished_at IS NULL
              AND c.kind=?1 AND json_extract(c.envelope_json,'$.payload.mode')='founder_conversation'
              AND json_extract(c.envelope_json,'$.payload.founder_confirmed')=1
              AND json_extract(c.envelope_json,'$.payload.action.action_id')=?2
              AND json_extract(c.envelope_json,'$.payload.action.inputs.operation')='app.restart'
              AND json_extract(c.envelope_json,'$.payload.action.inputs.mode')='run'
            LIMIT 1",
            params![confirmed::KIND, super::action_id()],
            |r| r.get(0),
        )
        .optional()
        .map_err(guards::error)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let c: contracts::Command = serde_json::from_str(&raw).map_err(|_| "INTERNAL_ERROR")?;
    let proven = read_intent(store, &c).is_some_and(|(intent, _)| {
        intent["operation"] == "app.restart"
            && intent["payload_sha256"] == c.payload_sha256
            && process_changed(&intent)
    });
    Ok(proven.then_some(c))
}

pub(super) fn mark_restart(store: &Connection, c: &contracts::Command) -> Result<(), String> {
    if store
        .execute(
            "UPDATE support_session_state SET resume_token=?1
            WHERE session_id=?2 AND status='active' AND resume_token IS NULL
              AND EXISTS(SELECT 1 FROM support_accepted_commands c
                JOIN support_confirmed_events e USING(session_id,command_id)
                WHERE c.command_id=?1 AND c.session_id=?2 AND c.payload_sha256=?3
                  AND c.state='executing' AND c.finished_at IS NULL AND e.event=?4)",
            params![c.command_id, c.session_id, c.payload_sha256, super::INTENT],
        )
        .map_err(guards::error)?
        != 1
    {
        return Err("SESSION_ENDED".into());
    }
    Ok(())
}

pub(super) fn with_restart_mark(
    store: &Connection,
    c: &contracts::Command,
    attempt: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    mark_restart(store, c)?;
    // Tauri's successful restart exits this process. Every returning path
    // clears its own token, even if staff ended the session during the notice.
    let attempt = attempt();
    clear_restart_mark(store, c)?;
    attempt
}

pub(in crate::support) fn clear_restart_mark(
    store: &Connection,
    c: &contracts::Command,
) -> Result<(), String> {
    store.execute(
        "UPDATE support_session_state SET resume_token=NULL WHERE session_id=?1 AND resume_token=?2",
        params![c.session_id, c.command_id],
    ).map_err(guards::error)?;
    Ok(())
}

pub(super) fn hold_notice(
    check: &dyn Fn() -> Result<(), String>,
    duration: Duration,
) -> Result<(), String> {
    let until = Instant::now() + duration;
    loop {
        check()?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(CHECK_INTERVAL));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    app: &tauri::AppHandle,
    rt: &Runtime,
    store: &Connection,
    live: &Path,
    c: &contracts::Command,
    scope: &guards::Scope,
    reader: critical_op::SupportPermit,
    watch: confirmed::AuthorityWatch,
    now: i64,
    deadline: Instant,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<Value, String> {
    let check_read = || {
        check()?;
        if reader.is_cancelled() {
            return Err(BUSY.into());
        }
        Ok(())
    };
    let binding = crate::repairs::acquire_terminal_binding_lease().map_err(|_| EFFECT)?;
    let conn = super::super::replica::read_connection(
        live,
        &reader,
        Instant::now() + Duration::from_secs(2),
    )?;
    if identity::local(&conn)? != *scope {
        return Err(EFFECT.into());
    }
    drop(conn);
    let snap = snapshot::take(store, live, &c.session_id, None, "pre_command", &reader)
        .map_err(|error| check_read().err().unwrap_or(error))?;
    let restart = input(c)["operation"] == "app.restart";
    let mut evidence = json!({"effect":effect(c)});
    if restart {
        evidence["process_run"] = json!(process_run());
    }
    evidence["proof_sha256"] = json!(confirmed_hash::hash(&evidence));
    check_read()?;
    record_intent(store, c, &snap, scope, now, &evidence)?;
    let notice = || {
        super::super::confirmed_payment_receipt::wait_for_notice(c, &check_read)?;
        hold_notice(&check_read, NOTICE_TIME)?;
        confirmed::current(app, rt, c)?;
        check_read()
    };
    if restart {
        with_restart_mark(store, c, || {
            notice()?;
            // The native owner is called on this worker as it is for staff.
            // A panic still returns through the resume-token cleanup.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::commands::runtime::restart_app(app, "support");
            }));
            Err("OUTCOME_UNKNOWN".into())
        })?;
        return Err("OUTCOME_UNKNOWN".into());
    }
    notice()?;
    let handoff = critical_op::global().register_process_cancel(|| {})?;
    let cancelled = reader.cancelled.clone();
    let runtime = super::super::session::installed_runtime()?;
    drop(reader);
    let before = reload_main(runtime, binding, handoff, cancelled, deadline)?;
    drop(watch);
    // Once reload starts, banner loss is expected. This proof holds no
    // support permit, makes no business reads and performs no further effect.
    let done = before.filter(|page| *page != 0).is_some_and(wait_for_page);
    let mut data = result(c, done, chrono::Utc::now().timestamp_millis());
    data["snapshot_ref"] = json!(snap.id);
    Ok(data)
}

fn reload_main(
    rt: Arc<Runtime>,
    binding: crate::repairs::TerminalBindingLease,
    handoff: critical_op::ProcessCancelGuard,
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
) -> Result<Option<u64>, String> {
    let (send, receive) = mpsc::sync_channel(1);
    let dispatch_until = deadline.min(Instant::now() + Duration::from_secs(2));
    crate::main_thread::run(move |app| {
        let invoke = || {
            if handoff.is_cancelled() || critical_op::global().active() {
                return Err(BUSY);
            }
            if Instant::now() >= deadline {
                return Err("COMMAND_EXPIRED");
            }
            if Instant::now() >= dispatch_until {
                return Ok(None);
            }
            if cancelled.load(Ordering::Acquire)
                || !rt.banner_ready.load(Ordering::Acquire)
                || !app.get_window("main").is_some_and(|window| {
                    window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true)
                })
            {
                return Err("TILL_PAUSED");
            }
            let before = VISIBLE_PAGE.load(Ordering::Acquire);
            let Some(webview) = app.get_webview("main") else {
                return Ok(None);
            };
            if handoff.is_cancelled() || critical_op::global().active() {
                return Err(BUSY);
            }
            let requested = crate::commands::system_ui::reload_webview(&webview).is_ok();
            if requested {
                // A delayed visibility report from the departing page cannot re-arm dispatch.
                let mut retired = RETIRED_PAGE
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                *retired = before;
                rt.banner_ready.store(false, Ordering::Release);
            }
            Ok(requested.then_some(before))
        };
        let result = invoke();
        drop(binding);
        drop(handoff);
        let _ = send.send(result);
    })
    .map_err(|_| "OUTCOME_UNKNOWN")?;
    receive
        .recv_timeout(dispatch_until.saturating_duration_since(Instant::now()))
        .unwrap_or(Ok(None))
        .map_err(str::to_owned)
}

fn wait_for_page(before: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        if page_changed(before, VISIBLE_PAGE.load(Ordering::Acquire)) {
            return true;
        }
        std::thread::sleep(CHECK_INTERVAL);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_requires_a_visible_banner_from_a_different_page() {
        let page = AtomicU64::new(0);
        let current = || page.load(Ordering::Acquire);
        observe_page(
            &page,
            true,
            Some(&json!({"visible":true,"page_started_at":100})),
        );
        let before = current();
        assert_eq!(before, 100);
        assert!(!page_changed(before, current()));
        observe_page(
            &page,
            true,
            Some(&json!({"visible":false,"page_started_at":101})),
        );
        observe_page(
            &page,
            false,
            Some(&json!({"visible":true,"page_started_at":101})),
        );
        observe_page(&page, true, Some(&json!({"page_started_at":101})));
        assert!(!page_changed(before, current()));
        observe_page(
            &page,
            true,
            Some(&json!({"visible":true,"page_started_at":101})),
        );
        assert!(page_changed(before, current()));
        assert!(!page_changed(0, current()));
    }
}
