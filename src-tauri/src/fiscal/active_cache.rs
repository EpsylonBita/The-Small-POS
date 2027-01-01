//! Local cache of the "is fiscalization active for this branch?" state.
//!
//! Implements Task 21a of `.claude/specs/fiscalization-core/tasks.md`.
//! Satisfies Req 4.10, Req 4.11.
//!
//! Fed by [`super::status`] from `GET /api/pos/fiscal/status`. A confirmed
//! "Inactive" answer (the server told us no fiscal plugin is active for this
//! branch) keeps queued fiscal rows from holding the Z — neither the close-day guard
//! ([`super::close_day_guard`]) nor the closeout drain's failure accounting
//! (`sync_queue::fiscal_row_is_closeout_exempt`).
//!
//! It is NOT used to skip queuing a receipt (review of the 29/09/2026 fixes,
//! decided for both POS apps): a store with a fiscal plugin lost every receipt
//! after one `active:false` answer while the dispatcher skipped the enqueue on
//! it. Receipts are always queued; the server answers `skipped` for a branch
//! without a plugin and the row drains.
//!
//! The closeout verdict survives TTL expiry and restart. A never-confirmed
//! branch, or a last confirmed active branch, keeps queued rows fail-closed.

use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a successful health-poll result is considered fresh.
pub const FRESHNESS_TTL: Duration = Duration::from_secs(5 * 60);

/// Whether this branch's queued fiscal rows hold the Z.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheVerdict {
    /// Last poll confirmed at least one plugin is active for this branch.
    /// Queued rows hold the Z until the server accepts them.
    Active,
    /// Last poll (still fresh) confirmed NO plugin is active for this branch.
    /// Queued rows stay queued (they drain as `skipped`) but do not hold the Z.
    Inactive,
    /// No recent poll, or last poll TTL expired: fail closed, queued rows
    /// hold the Z.
    Unknown,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    active: bool,
    /// The plugin the server named with the answer (`fiscalization_gr`, ...),
    /// when it named one.
    plugin_id: Option<String>,
    /// The answer's `reason` (`active`, `adapter_not_registered`, ...), when
    /// the server gave one.
    reason: Option<String>,
    fetched_at: Instant,
    confirmed_at_ms: i64,
    /// The server gave this answer in this run, since the last sign-in. An
    /// answer restored from disk is `false`.
    answered_now: bool,
}

/// The server's reasons that say the store has no fiscal plugin here. A bought
/// plugin whose setup is not finished (`branch_config_not_connected`) or that
/// issues elsewhere (`no_active_plugin`) is not one of them: it may become
/// active at any moment.
const WITHOUT_PLUGIN_REASONS: [&str; 3] = [
    "branch_config_missing",
    "organization_plugin_missing",
    "organization_plugin_disabled",
];

impl CacheEntry {
    fn is_fresh(&self) -> bool {
        self.fetched_at.elapsed() < FRESHNESS_TTL
    }
}

#[derive(Default)]
struct CacheState {
    by_branch: HashMap<String, CacheEntry>,
    db_path: Option<PathBuf>,
}

static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();

fn state() -> MutexGuard<'static, CacheState> {
    CACHE
        .get_or_init(|| Mutex::new(CacheState::default()))
        .lock()
        .expect("FiscalActiveCache mutex poisoned")
}

/// Durable last successful status, independent of the display freshness TTL.
pub const SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS fiscal_branch_status (
    branch_id TEXT PRIMARY KEY NOT NULL,
    active INTEGER NOT NULL CHECK(active IN (0, 1)),
    plugin_id TEXT,
    reason TEXT,
    confirmed_at_ms INTEGER NOT NULL
);";

/// Called after migration, before any closeout/drain can inspect the cache.
/// Restored answers are deliberately stale for display/printed-VAT purposes.
pub fn initialize(conn: &Connection, db_path: &Path) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT branch_id, active, plugin_id, reason, confirmed_at_ms FROM fiscal_branch_status")
        .map_err(|e| format!("read confirmed fiscal statuses: {e}"))?;
    let entries = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                CacheEntry {
                    active: row.get(1)?,
                    plugin_id: row.get(2)?,
                    reason: row.get(3)?,
                    confirmed_at_ms: row.get(4)?,
                    fetched_at: Instant::now() - FRESHNESS_TTL,
                    answered_now: false,
                },
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut s = state();
    s.by_branch.clear();
    for entry in entries {
        let (branch, entry) = entry.map_err(|e| e.to_string())?;
        s.by_branch.insert(branch, entry);
    }
    s.db_path = Some(db_path.to_path_buf());
    Ok(())
}

/// Closeout uses the last confirmed answer without a TTL. Receipts still
/// enqueue unconditionally; freshness-sensitive fiscal checks keep `verdict`.
pub fn closeout_verdict(branch_id: &str) -> CacheVerdict {
    #[cfg(test)]
    if let Some(pinned) = pinned_for_test(branch_id) {
        return pinned;
    }
    last_confirmed_verdict(&state(), branch_id)
}

/// The same last confirmed answer when the reader cannot wait for a refresh.
pub(crate) fn try_closeout_verdict(branch_id: &str) -> CacheVerdict {
    #[cfg(test)]
    if let Some(pinned) = pinned_for_test(branch_id) {
        return pinned;
    }
    CACHE
        .get()
        .and_then(|cache| cache.try_lock().ok())
        .map(|cache| last_confirmed_verdict(&cache, branch_id))
        .unwrap_or(CacheVerdict::Unknown)
}

fn last_confirmed_verdict(cache: &CacheState, branch_id: &str) -> CacheVerdict {
    match cache.by_branch.get(branch_id) {
        Some(entry) if entry.active => CacheVerdict::Active,
        Some(_) => CacheVerdict::Inactive,
        None => CacheVerdict::Unknown,
    }
}

/// Look up the current verdict for a branch.
///
/// Returns `Unknown` if there is no cached value, OR the cached value
/// has aged past [`FRESHNESS_TTL`]. Stale entries are NOT evicted on read
/// — they may still be observed by tests; eviction happens lazily on the
/// next [`update`] for the same branch.
pub fn verdict(branch_id: &str) -> CacheVerdict {
    #[cfg(test)]
    if let Some(pinned) = pinned_fresh_for_test(branch_id) {
        return pinned;
    }
    fresh_verdict(&state(), branch_id)
}

/// Used when support already holds the SQLite writer. A background refresh
/// can be persisting its answer, so do not wait on the fiscal cache lock.
pub(crate) fn try_fresh_verdict(branch_id: &str) -> CacheVerdict {
    #[cfg(test)]
    if let Some(pinned) = pinned_fresh_for_test(branch_id) {
        return pinned;
    }
    CACHE
        .get()
        .and_then(|cache| cache.try_lock().ok())
        .map(|cache| fresh_verdict(&cache, branch_id))
        .unwrap_or(CacheVerdict::Unknown)
}

fn fresh_verdict(cache: &CacheState, branch_id: &str) -> CacheVerdict {
    match cache.by_branch.get(branch_id) {
        Some(entry) if entry.is_fresh() => {
            if entry.active {
                CacheVerdict::Active
            } else {
                CacheVerdict::Inactive
            }
        }
        _ => CacheVerdict::Unknown,
    }
}

/// Record the result of a successful `GET /api/pos/fiscal/status` answer
/// (fed by [`super::status`]).
///
/// `active=true` means a submission from this branch is dispatched (or fails
/// loudly because two plugins are active); `active=false` means the server
/// would skip it (no active plugin, missing branch config, ...).
pub fn update(branch_id: impl Into<String>, active: bool) {
    update_with_plugin(branch_id, active, None);
}

/// [`update`], keeping the plugin the server named with the answer (the
/// fiscal currency check reads it).
pub fn update_with_plugin(branch_id: impl Into<String>, active: bool, plugin_id: Option<String>) {
    update_with_status(branch_id, active, plugin_id, None);
}

/// [`update_with_plugin`], keeping the answer's `reason` too (the printed-VAT
/// rule counts only a plugin whose reason is `active`).
pub fn update_with_status(
    branch_id: impl Into<String>,
    active: bool,
    plugin_id: Option<String>,
    reason: Option<String>,
) {
    let trimmed = |value: Option<String>| {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let branch_id = branch_id.into();
    let plugin_id = trimmed(plugin_id);
    let reason = trimmed(reason);
    let confirmed_at_ms = chrono::Utc::now().timestamp_millis();
    let mut s = state();
    if let Some(path) = &s.db_path {
        let saved = (|| -> rusqlite::Result<()> {
            let conn = Connection::open(path)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            conn.execute("INSERT INTO fiscal_branch_status(branch_id, active, plugin_id, reason, confirmed_at_ms)
                VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(branch_id) DO UPDATE SET
                active=excluded.active, plugin_id=excluded.plugin_id, reason=excluded.reason, confirmed_at_ms=excluded.confirmed_at_ms",
                rusqlite::params![branch_id, active, plugin_id, reason, confirmed_at_ms])?;
            Ok(())
        })();
        if let Err(error) = saved {
            tracing::error!(%error, "Failed to persist confirmed fiscal status");
        }
    }
    s.by_branch.insert(
        branch_id,
        CacheEntry {
            active,
            plugin_id,
            reason,
            fetched_at: Instant::now(),
            confirmed_at_ms,
            answered_now: true,
        },
    );
}

/// Compare the last branch answer with the saved integrations list, including after restart.
pub(crate) fn gift_status(branch: &str, listed_at: i64) -> Option<bool> {
    let cache = state();
    let entry = cache.by_branch.get(branch)?;
    if entry.confirmed_at_ms < listed_at {
        return None;
    }
    if entry.active
        || entry
            .reason
            .as_deref()
            .is_some_and(|reason| WITHOUT_PLUGIN_REASONS.contains(&reason))
    {
        return Some(entry.active);
    }
    None
}

/// The server has said, in this run, that this store has no fiscal plugin: the
/// till asks nothing more about receipts until its next start or sign-in
/// (founder, 23/12/2026). It only stops the question. Receipts still queue, and
/// a support action that needs a fresh answer still asks for its own.
pub fn known_without_plugin(branch_id: &str) -> bool {
    state().by_branch.get(branch_id).is_some_and(|entry| {
        !entry.active
            && entry.answered_now
            && entry
                .reason
                .as_deref()
                .is_some_and(|reason| WITHOUT_PLUGIN_REASONS.contains(&reason))
    })
}

/// A sign-in: the next pass asks again whether the store has a fiscal plugin.
pub fn ask_again() {
    for entry in state().by_branch.values_mut() {
        entry.answered_now = false;
    }
}

/// The plugin of a branch whose FRESH verdict is active, when the server
/// named one (two active plugins answer without one).
pub fn fresh_active_plugin_id(branch_id: &str) -> Option<String> {
    let s = state();
    s.by_branch
        .get(branch_id)
        .filter(|entry| entry.is_fresh() && entry.active)
        .and_then(|entry| entry.plugin_id.clone())
}

/// The plugin of a branch whose FRESH answer says a fiscal plugin is
/// connected and dispatching: `active` true, a named plugin and the reason
/// `active`. An active answer for another reason (`adapter_not_registered`,
/// `certification_missing`, ...), a stale or unknown verdict give `None`.
pub fn fresh_connected_plugin(branch_id: &str) -> Option<String> {
    let s = state();
    s.by_branch
        .get(branch_id)
        .filter(|entry| {
            entry.is_fresh()
                && entry.active
                && entry.reason.as_deref()
                    == Some(crate::fiscal::receipt_vat::FISCAL_STATUS_ACTIVE_REASON)
        })
        .and_then(|entry| entry.plugin_id.clone())
}

/// Branches whose last confirmed verdict is `Inactive`, for the SQL predicates that
/// exempt their fiscal rows from the Z closeout drain. Only ids made of
/// `[A-Za-z0-9_-]` (UUIDs, test ids) are returned, so a caller may embed them
/// as SQL string literals.
pub fn inactive_branch_ids() -> Vec<String> {
    let mut ids: Vec<String> = state()
        .by_branch
        .iter()
        .filter(|(_, entry)| !entry.active)
        .map(|(branch_id, _)| branch_id.clone())
        .collect();
    #[cfg(test)]
    TEST_VERDICTS.with(|pins| {
        for (branch_id, verdict) in pins.borrow().iter() {
            ids.retain(|id| id != branch_id);
            if *verdict == CacheVerdict::Inactive {
                ids.push(branch_id.clone());
            }
        }
    });
    ids.retain(|branch_id| {
        !branch_id.is_empty()
            && branch_id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    });
    ids.sort();
    ids
}

#[cfg(test)]
thread_local! {
    static TEST_VERDICTS: std::cell::RefCell<std::collections::HashMap<String, CacheVerdict>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Test-only: the answer every closeout read (`closeout_verdict`,
/// `try_closeout_verdict`, `inactive_branch_ids`) gives on this test's thread.
/// The cache is one per process, and every test that opens a database
/// re-initialises it, so a parallel test could clear the answer between a
/// test's `update` and its read. That is how the offline week test's day 4 Z
/// was refused with `fiscal_status_unknown` on the Windows runner (26/11/2026).
#[cfg(test)]
pub(crate) fn pin_for_test(branch_id: &str, verdict: CacheVerdict) {
    TEST_VERDICTS.with(|pins| {
        pins.borrow_mut().insert(branch_id.to_owned(), verdict);
    });
}

#[cfg(test)]
fn pinned_for_test(branch_id: &str) -> Option<CacheVerdict> {
    TEST_VERDICTS.with(|pins| pins.borrow().get(branch_id).copied())
}

#[cfg(test)]
thread_local! {
    static TEST_FRESH: std::cell::RefCell<std::collections::HashMap<String, CacheEntry>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

#[cfg(test)]
pub(crate) fn pin_fresh_for_test(branch_id: &str, answer: Option<(bool, Duration)>) {
    TEST_FRESH.with(|pins| {
        pins.borrow_mut().insert(
            branch_id.to_owned(),
            match answer {
                Some((active, age)) => CacheEntry {
                    active,
                    confirmed_at_ms: 0,
                    fetched_at: Instant::now() - age,
                    plugin_id: None,
                    reason: None,
                    answered_now: true,
                },
                None => CacheEntry {
                    active: false,
                    confirmed_at_ms: 0,
                    fetched_at: Instant::now() - FRESHNESS_TTL,
                    plugin_id: None,
                    reason: None,
                    answered_now: false,
                },
            },
        );
    });
}

#[cfg(test)]
fn pinned_fresh_for_test(branch_id: &str) -> Option<CacheVerdict> {
    TEST_FRESH.with(|pins| {
        pins.borrow().get(branch_id).map(|entry| {
            if !entry.is_fresh() {
                CacheVerdict::Unknown
            } else if entry.active {
                CacheVerdict::Active
            } else {
                CacheVerdict::Inactive
            }
        })
    })
}

/// Test-only: clear all cached entries between tests. NEVER call in production.
#[cfg(test)]
pub fn reset_for_tests() {
    let mut s = state();
    s.by_branch.clear();
    s.db_path = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn unknown_when_not_recorded() {
        reset_for_tests();
        assert_eq!(verdict("branch-x"), CacheVerdict::Unknown);
    }

    #[test]
    #[serial_test::serial]
    fn active_after_update_true() {
        reset_for_tests();
        update("branch-a", true);
        assert_eq!(verdict("branch-a"), CacheVerdict::Active);
    }

    #[test]
    #[serial_test::serial]
    fn inactive_after_update_false() {
        reset_for_tests();
        update("branch-b", false);
        assert_eq!(verdict("branch-b"), CacheVerdict::Inactive);
    }

    #[test]
    #[serial_test::serial]
    fn inactive_branch_ids_lists_only_confirmed_inactive_sql_safe_ids() {
        reset_for_tests();
        update("d28cef2e-bbf2-496a-b922-45b497525715", false);
        update("branch_active", true);
        update("x'); DROP TABLE orders; --", false);
        assert_eq!(
            inactive_branch_ids(),
            vec!["d28cef2e-bbf2-496a-b922-45b497525715".to_string()]
        );
    }

    #[test]
    #[serial_test::serial]
    fn isolated_per_branch() {
        reset_for_tests();
        update("branch-a", true);
        update("branch-b", false);
        assert_eq!(verdict("branch-a"), CacheVerdict::Active);
        assert_eq!(verdict("branch-b"), CacheVerdict::Inactive);
        assert_eq!(verdict("branch-c"), CacheVerdict::Unknown);
    }

    /// Another test's `db::init` clears the process-wide cache between this
    /// test's answer and its Z: every closeout read keeps this thread's pin,
    /// and the pin stays on this thread.
    #[test]
    #[serial_test::serial]
    fn a_pinned_answer_survives_another_tests_reset_on_every_closeout_read() {
        reset_for_tests();
        update("pinned-inactive", false);
        update("pinned-active", false);
        pin_for_test("pinned-inactive", CacheVerdict::Inactive);
        pin_for_test("pinned-active", CacheVerdict::Active);
        reset_for_tests();

        assert_eq!(closeout_verdict("pinned-inactive"), CacheVerdict::Inactive);
        assert_eq!(
            try_closeout_verdict("pinned-inactive"),
            CacheVerdict::Inactive
        );
        assert_eq!(closeout_verdict("pinned-active"), CacheVerdict::Active);
        assert_eq!(inactive_branch_ids(), vec!["pinned-inactive".to_string()]);

        // A pin overrides the shared answer for its branch on this thread only.
        update("pinned-active", false);
        assert_eq!(inactive_branch_ids(), vec!["pinned-inactive".to_string()]);
        let elsewhere = std::thread::spawn(|| {
            (
                closeout_verdict("pinned-inactive"),
                closeout_verdict("pinned-active"),
                inactive_branch_ids(),
            )
        })
        .join()
        .expect("read on another thread");
        assert_eq!(
            elsewhere,
            (
                CacheVerdict::Unknown,
                CacheVerdict::Inactive,
                vec!["pinned-active".to_string()]
            )
        );
        reset_for_tests();
    }
}
