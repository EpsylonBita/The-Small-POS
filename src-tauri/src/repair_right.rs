//! A person's right to work on this till's repairs, asked for when it is used.
//!
//! Founder, 08/12/2026: Repairs work like every other module and like Android.
//! The till asks the server for the right of the person on shift when that
//! person works on repairs, or when queued repairs wait to be sent; never at a
//! check-in, on a saved setting or on a timer. The module read still asks once,
//! as part of its own answer.
//!
//! A right lasts as long as the person's session (founder, 08/12/2026, «Ναι, να
//! φύγει»: no end after two hours). The server's word for it is fresh for up to
//! two hours; after that the till asks again behind a person who works, and
//! only the server's own refusal of that person ends the right early. Queued
//! repairs are sent only on a fresh word.
//!
//! An ask never decides whether the store has Repairs: it only completes the
//! access the last module answer gave, and leaves a closed one closed.

use crate::db::DbState;
use crate::repair_transport::{RepairActorBootstrap, RepairHookError, RepairHookErrorKind};
use chrono::{DateTime, Utc};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, MutexGuard};
use zeroize::Zeroizing;

/// Quiet calls leave a server that did not answer alone for this long.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Opening Repairs asks again, also after a refusal: the owner may just have
/// given the permission. This only absorbs a screen that loads several times.
const OPENED_RETRY_AFTER: Duration = Duration::from_secs(10);
/// A word with less left than this, or an old one, is renewed in the background
/// while somebody works: queued repairs then find it fresh, and a permission
/// that was taken away is learned.
const RENEW_BELOW_MINUTES: i64 = 60;
const RENEW_EVERY: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RepairRight {
    Held {
        renew: bool,
    },
    /// Nobody is on shift with a session the server knows.
    SignedOut,
    ModuleRequired,
    /// The last module answer left Repairs closed; only another one opens it.
    Closed,
    Denied,
    Unavailable,
}

impl RepairRight {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Held { .. } => "held",
            Self::SignedOut => "signed_out",
            Self::ModuleRequired => "module_required",
            Self::Closed => "closed",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Answer {
    Granted,
    Refused,
    Unreached,
}

pub(crate) struct LastAsk {
    session_id: String,
    at: Instant,
    #[cfg(test)]
    simulated_age: Duration,
    answer: Answer,
}

impl LastAsk {
    fn elapsed(&self) -> Duration {
        let elapsed = self.at.elapsed();
        #[cfg(test)]
        let elapsed = elapsed.saturating_add(self.simulated_age);
        elapsed
    }
}

/// Held across one ask: several screens, the queue and a module read that need
/// the right at the same moment share a single request.
pub(crate) type OneAsk = MutexGuard<'static, Option<LastAsk>>;

pub(crate) async fn one_ask() -> OneAsk {
    static ASK: OnceLock<Mutex<Option<LastAsk>>> = OnceLock::new();
    ASK.get_or_init(|| Mutex::new(None)).lock().await
}

pub(crate) struct Person {
    generation: u64,
    session: Zeroizing<String>,
    session_id: String,
}

/// `Ok(None)`: nobody is signed in or on shift for Repairs.
pub(crate) fn person(db: &DbState) -> Result<Option<Person>, String> {
    let (generation, session, from_shift) = crate::storage::repair_session_snapshot_with_source()?;
    let Some(session) = session else {
        return Ok(None);
    };
    let session_id = crate::commands::modules::persisted_staff_session_id(&session)?;
    if from_shift && !published_actor_has_pin_check_in(db, &session)? {
        return Ok(None);
    }
    Ok(Some(Person {
        generation,
        session,
        session_id,
    }))
}

fn published_actor_has_pin_check_in(db: &DbState, session: &str) -> Result<bool, String> {
    use rusqlite::OptionalExtension;
    let claim: serde_json::Value =
        serde_json::from_str(session).map_err(|_| "REPAIR_STAFF_SESSION_REQUIRED")?;
    let staff_id = claim["staffId"]
        .as_str()
        .ok_or("REPAIR_STAFF_SESSION_REQUIRED")?;
    let terminal_id = claim["terminalId"]
        .as_str()
        .ok_or("REPAIR_STAFF_SESSION_REQUIRED")?;
    let shift = db
        .conn
        .lock()
        .map_err(|_| "REPAIR_NATIVE_STATE_UNAVAILABLE")?
        .query_row(
            "SELECT instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') != 0, check_in_time
             FROM staff_shifts WHERE staff_id=?1 AND terminal_id=?2 AND status='active'
             ORDER BY 1 DESC LIMIT 1",
            [staff_id, terminal_id],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|_| "REPAIR_NATIVE_STATE_UNAVAILABLE")?;
    let Some((marked, opened_at)) = shift else {
        return Ok(true);
    };
    let now = Utc::now();
    Ok(crate::auth::shift_can_lend_authority(
        staff_id,
        terminal_id,
        marked,
        &opened_at,
        now,
        || {
            crate::hosted_staff_sessions::usable(staff_id, now)
                .filter(|hosted| claim["sessionId"].as_str() == Some(hosted.session_id.as_str()))
        },
    ))
}

/// `None`: no saved right. A time in the past: held, on an old word.
pub(crate) fn fresh_until(db: &DbState, person: &Person) -> Option<DateTime<Utc>> {
    let connection = db.conn.lock().ok()?;
    crate::repairs::repair_right_fresh_until(&connection, &person.session_id)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Purpose {
    Work,
    /// Sending queued repairs, which needs the server's fresh word.
    Send,
}

fn held(db: &DbState, person: &Person, purpose: Purpose) -> Option<RepairRight> {
    let left = fresh_until(db, person)? - Utc::now();
    if purpose == Purpose::Send && left <= chrono::Duration::zero() {
        return None;
    }
    Some(RepairRight::Held {
        renew: left < chrono::Duration::minutes(RENEW_BELOW_MINUTES),
    })
}

/// The one request for a person's right. Remembers a refusal, so that a person
/// without the permission is not asked about again and again.
pub(crate) async fn request(
    db: &DbState,
    last: &mut OneAsk,
    person: &Person,
    scope: &crate::repair_transport::NativeRepairScope,
) -> Result<RepairActorBootstrap, RepairHookError> {
    let result = send(db, person, scope).await;
    // The answer to a session that was replaced meanwhile says nothing about
    // the one that replaced it, which may carry the same id.
    let same_session = crate::storage::repair_session_snapshot()
        .is_ok_and(|(generation, _)| generation == person.generation);
    **last = same_session.then(|| LastAsk {
        session_id: person.session_id.clone(),
        at: Instant::now(),
        #[cfg(test)]
        simulated_age: Duration::ZERO,
        answer: match &result {
            Ok(_) => Answer::Granted,
            Err(error) if refused(error) => Answer::Refused,
            Err(_) => Answer::Unreached,
        },
    });
    if result.is_ok() {
        if let Ok(connection) = db.conn.lock() {
            if let Err(error) =
                crate::sync_queue::release_rows_waiting_for_repair_right(&connection)
            {
                tracing::warn!(error = %error, "Queued repairs keep their own retry time");
            }
        }
    }
    result
}

fn refused(error: &RepairHookError) -> bool {
    matches!(
        error.code(),
        "REPAIR_PERMISSION_DENIED" | "REPAIR_EXPIRED_SESSION" | "REPAIR_OFFLINE_BOOTSTRAP_REFUSED"
    ) && matches!(
        error.kind(),
        RepairHookErrorKind::Permanent | RepairHookErrorKind::SignInRequired
    )
}

async fn send(
    db: &DbState,
    person: &Person,
    scope: &crate::repair_transport::NativeRepairScope,
) -> Result<RepairActorBootstrap, RepairHookError> {
    let (base_url, api_key) = crate::resolve_admin_endpoint(Some(db))
        .await
        .map_err(|_| RepairHookError::unavailable("REPAIR_NATIVE_ENDPOINT_UNAVAILABLE"))?;
    let keep_numbering_lease = {
        let connection = db
            .conn
            .lock()
            .map_err(|_| RepairHookError::unavailable("REPAIR_NATIVE_STATE_UNAVAILABLE"))?;
        crate::repairs::keep_offline_numbering_lease(&connection)
            .map_err(|_| RepairHookError::unavailable("REPAIR_NATIVE_STATE_UNAVAILABLE"))?
    };
    crate::repair_transport::send_repair_actor_bootstrap_request(
        &base_url,
        &api_key,
        Some(&person.session),
        scope,
        &person.session_id,
        keep_numbering_lease,
        person.generation,
    )
    .await
}

/// The saved right, or one ask for it. `opened`: somebody opened Repairs.
pub(crate) async fn ensure(db: &DbState, opened: bool) -> RepairRight {
    obtain(db, opened, Purpose::Work).await
}

async fn obtain(db: &DbState, opened: bool, purpose: Purpose) -> RepairRight {
    let Ok(Some(current)) = person(db) else {
        return RepairRight::SignedOut;
    };
    if let Some(right) = held(db, &current, purpose) {
        return right;
    }
    let mut last = one_ask().await;
    // The ask this one waited for may have brought it, and the person on shift
    // may have changed.
    let Ok(Some(current)) = person(db) else {
        return RepairRight::SignedOut;
    };
    if let Some(right) = held(db, &current, purpose) {
        return right;
    }
    ask(db, &mut last, &current, opened).await
}

/// Ask again behind a person who works. Nothing waits for it, and a failure
/// leaves the saved right as it is; only a refusal of that person ends it.
pub(crate) async fn renew(db: &DbState) {
    let mut last = one_ask().await;
    let Ok(Some(current)) = person(db) else {
        return;
    };
    let asked_lately = last.as_ref().is_some_and(|last| {
        last.session_id == current.session_id
            && last.elapsed()
                < match last.answer {
                    Answer::Unreached => RETRY_AFTER,
                    Answer::Granted | Answer::Refused => RENEW_EVERY,
                }
    });
    if asked_lately || held(db, &current, Purpose::Work) != Some(RepairRight::Held { renew: true })
    {
        return;
    }
    // Somebody works: also after a refusal that left the right in place.
    ask(db, &mut last, &current, true).await;
}

/// Queued repairs wait for the right of whoever is on shift.
pub(crate) async fn ensure_for_queue(db: &DbState) {
    let waiting = db.conn.lock().is_ok_and(|connection| {
        crate::sync_queue::has_pending_canonical_repair_rows(&connection).unwrap_or(false)
    });
    if waiting {
        obtain(db, false, Purpose::Send).await;
    }
}

async fn ask(db: &DbState, last: &mut OneAsk, person: &Person, opened: bool) -> RepairRight {
    let pending = match crate::repairs::capture_repair_right(db) {
        Ok(pending) => pending,
        Err(code) if code == "REPAIR_MODULE_REQUIRED" => return RepairRight::ModuleRequired,
        Err(_) => return RepairRight::Closed,
    };
    if let Some(previous) = last
        .as_ref()
        .filter(|previous| previous.session_id == person.session_id)
    {
        let since = previous.elapsed();
        match previous.answer {
            Answer::Refused if !opened || since < OPENED_RETRY_AFTER => {
                return RepairRight::Denied;
            }
            Answer::Unreached
                if since
                    < if opened {
                        OPENED_RETRY_AFTER
                    } else {
                        RETRY_AFTER
                    } =>
            {
                return RepairRight::Unavailable;
            }
            _ => {}
        }
    }
    if crate::order_notice_recovery::known_offline() {
        return RepairRight::Unavailable;
    }
    match request(db, last, person, &pending.native_scope()).await {
        Ok(bootstrap) => {
            if let Err(error) =
                crate::repairs::finish_repair_right_on_use(db, &pending, &bootstrap.numbering_lease)
            {
                // A module read or a rebind came in between and owns the state.
                tracing::warn!(error_code = %error, "Repair right arrived after the till's state changed");
            }
            held(db, person, Purpose::Work).unwrap_or(RepairRight::Closed)
        }
        Err(error) if refused(&error) => RepairRight::Denied,
        Err(_) => RepairRight::Unavailable,
    }
}

#[cfg(test)]
pub(crate) async fn forget_last_ask_for_test() {
    *one_ask().await = None;
}

/// Simulate elapsed time without subtracting from the runner's monotonic clock.
/// A fresh Windows VM may have less uptime than the three-hour denial test.
#[cfg(test)]
pub(crate) async fn age_last_ask_for_test(by: Duration) {
    if let Some(last) = one_ask().await.as_mut() {
        last.simulated_age = last.simulated_age.saturating_add(by);
    }
}
