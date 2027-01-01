//! Offline sync queue backed by local SQLite.
//!
//! Provides a durable, priority-aware FIFO queue for offline POS operations.
//! Items are persisted to SQLite so they survive renderer crashes and app
//! restarts. Processing uses exponential backoff for transient failures.
//!
//! # Tables
//!
//! - `parity_sync_queue` -- queued operations awaiting sync to the admin API.
//! - `conflict_audit_log` -- audit trail for conflicts detected during sync.
//!
//! # Queue Semantics
//!
//! - FIFO within priority bands (higher priority processed first).
//! - Generic replayable queue limit: 20,000 `pending`/`processing` rows
//!   (`MAX_QUEUE_SIZE`, about four busy days offline); `conflict` rows are
//!   bounded separately by `MAX_CONFLICT_ROWS` because they drain via
//!   operator resolution, not replay. At either ceiling a generic write fails
//!   closed with the typed `SYNC_QUEUE_FULL` / `SYNC_QUEUE_CONFLICTS_FULL`
//!   refusal; nothing already queued is ever dropped to make room.
//!   Native sales and payments keep their durable rows beyond both limits.
//! - Capacity early warning at 80% of either ceiling (`capacity_warning`),
//!   emitted to the renderer as `sync:queue-capacity-warning`.
//! - Exponential backoff: initial 1s, doubles per attempt, capped at 60s.
//! - Max retries: 10 (item marked `failed` after exhaustion).
//! - Age warning threshold: 24 hours (logged, not blocking).

use chrono::{Duration as ChronoDuration, Utc};
use reqwest::Method;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::money::Cents;
use crate::repair_transport::{
    classify_repair_http_response, prepare_repair_attachment_request,
    prepare_repair_command_request, read_bounded_repair_response, send_repair_raw_attachment,
    ParityTerminalAuthCode, ParityTerminalAuthFailure, RepairAttachmentDisposition,
    RepairHookError, RepairHookErrorKind, RepairQueueHooks, RepairSyncDisposition,
    UnavailableRepairQueueHooks,
};
use crate::{can_transition_locally, normalize_status_for_storage};
use crate::{db, storage, sync};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum number of replayable rows (status `pending` or `processing`)
/// allowed in the queue before `enqueue` rejects new entries.
///
/// Sizing (offline-week audit 07/10/2026, founder go-ahead 13/10/2026):
/// this cap fail-closes domain writes (order/payment/refund/shift
/// transactions roll back when enqueue rejects), so it must absorb several
/// busy days fully offline. Rule: rows/order x orders/day x days.
///
/// - Rows per order, measured on the producers: a delivery order queues
///   its create, its payment, its fiscal receipt (queued for every order,
///   whatever the branch's fiscal verdict), the driver assignment update
///   and the driver earning = 5; a pickup 4 (create, payment, fiscal,
///   completion). Each extra status tap adds one update row; status rows
///   are never merged offline. Budget 6 per order (up to ~9 when every
///   status is tapped).
/// - A busy store: 800 orders/day x 6 rows = 4,800 rows/day; four days =
///   19,200, rounded to 20,000. The 80% warning (16,000) then fires on
///   day 4.
/// - field incident (300 orders/day, 70% delivery: 0.7 x 5 + 0.3 x 4 = 4.7 rows
///   per order, ~1,420 rows/day; ~1,720 with one extra tap per order):
///   the warning on day 9-11, the cap on day 11-14. With every status
///   tapped (~8.9 rows/order, ~2,670 rows/day) still 7 full days.
///
/// The former 5,000 (sized 2026-06-10 on 2-3 rows/order) stopped
/// checkout on day 3-4 at a live shop, and on the evening of day 2 with every
/// status tapped.
///
/// Cost at this size, measured 13/10/2026 by the ignored
/// `queue_capacity_cost_at_the_cap` (4,000 offline delivery orders with
/// their payments; 5,000 / 10,000 / 20,000 rows): the capacity COUNT rides
/// the `idx_parity_sync_queue_active` partial index (migrate_v50;
/// `capacity_count_rides_the_active_partial_index` pins the plan) at
/// 0.7 / 1.2 / 2.5 ms; an enqueue costs 36 / 70 / 107 ms, a claim
/// 64 / 118 / 234 ms and a queue pass's maintenance 0.5 / 0.7 / 2.0 s, all
/// linear in depth (full-table scans through SQLite's default 2 MB page
/// cache). Two costs were quadratic and are now key lookups: a record's own
/// queued rows (migration v98's `idx_parity_sq_table_record`; one payment
/// mirror reconcile took 15 s at 5,000 rows and ~200 s at 20,000) and the
/// repair-settlement money predicate (10 s per pass at 20,000 rows).
///
/// `conflict` rows do NOT count against this cap -- they never drain
/// offline and have their own operator-resolution path -- they are bounded
/// separately by `MAX_CONFLICT_ROWS`.
pub const MAX_QUEUE_SIZE: i64 = 20_000;

/// Reserve for fiscal requests without a retained local order.
/// Receipts tied to a saved sale can outlive this reserve.
pub const FISCAL_RECEIPT_RESERVE: i64 = 200;

/// Machine code that leads the refusal of a write at `MAX_QUEUE_SIZE`
/// (the renderer localizes it: `sync.capacity.full`).
pub const SYNC_QUEUE_FULL: &str = "SYNC_QUEUE_FULL";

/// Machine code that leads the refusal of a write at `MAX_CONFLICT_ROWS`
/// (the renderer localizes it: `sync.capacity.conflictsFull`).
pub const SYNC_QUEUE_CONFLICTS_FULL: &str = "SYNC_QUEUE_CONFLICTS_FULL";

/// Separate fail-closed ceiling for `conflict` rows.
///
/// Conflicts wait for operator resolution rather than replay, so counting
/// them against the replayable cap above squeezed checkout capacity with
/// rows that no amount of network recovery could drain. They still need a
/// backstop: at this ceiling `enqueue` rejects with the same fail-closed
/// semantics, because a four-digit unresolved-conflict backlog means a
/// systemic bug (e.g. a version-stamping loop) and continuing to accept
/// writes that will also conflict is unsafe. Normal operation produces a
/// handful of conflicts a day, so 1,000 is purely a runaway-pathology bound.
pub const MAX_CONFLICT_ROWS: i64 = 1000;

/// Percentage of either capacity ceiling at which `capacity_warning`
/// starts returning a payload so the operator UI can surface "sync backlog
/// growing" long before `enqueue` fail-closes checkout.
pub const CAPACITY_WARNING_PERCENT: i64 = 80;

/// Default initial retry delay in milliseconds.
const DEFAULT_INITIAL_RETRY_DELAY_MS: i64 = 1000;

/// Maximum retry delay in milliseconds for non-monetary items.
/// Monetary items use a larger cap so the retry train does not hammer a
/// failing endpoint multiple times per minute across many dead payments.
/// See `monetary_retry_cap_ms` for the monetary-class variant.
const MAX_RETRY_DELAY_MS: i64 = 60_000;

/// Maximum retry delay in milliseconds for monetary items. Five minutes.
const MAX_MONETARY_RETRY_DELAY_MS: i64 = 300_000;

/// Upper bound on added jitter in milliseconds. Every scheduled retry gets
/// `[0, JITTER_CAP_MS)` added to its exponentially-scaled base delay so a
/// fleet of terminals recovering from the same outage do not stampede in
/// perfect lockstep.
const JITTER_CAP_MS: i64 = 1000;

/// Entity/module types treated as monetary for the purpose of retry caps.
fn is_monetary_module(module_type: &str) -> bool {
    monetary_dead_letter_category(module_type).is_some()
}

fn bounded_module_category(module_type: &str) -> &'static str {
    match module_type.trim().to_ascii_lowercase().as_str() {
        "orders" => "orders",
        "customers" => "customers",
        "shifts" => "shifts",
        "financial" => "financial",
        "z_report" => "z_report",
        "loyalty" => "loyalty",
        "fiscal" => "fiscal",
        "payment" => "payment",
        "payment_adjustment" => "payment_adjustment",
        "staff_shift" => "staff_shift",
        "shift_expense" => "shift_expense",
        "staff_payment" => "staff_payment",
        "staff_cash_return" => "staff_cash_return",
        "driver_earning" | "driver_earnings" => "driver_earning",
        "operations" => "operations",
        "catalog" => "catalog",
        "settings" => "settings",
        "table_service" => "table_service",
        "repairs" => "repairs",
        _ => "other",
    }
}

fn monetary_dead_letter_category(module_type: &str) -> Option<MonetaryDeadLetterCategory> {
    match module_type {
        "payment" => Some(MonetaryDeadLetterCategory::Payment),
        "payment_adjustment" => Some(MonetaryDeadLetterCategory::PaymentAdjustment),
        "z_report" => Some(MonetaryDeadLetterCategory::ZReport),
        "staff_shift" => Some(MonetaryDeadLetterCategory::StaffShift),
        "shift_expense" => Some(MonetaryDeadLetterCategory::ShiftExpense),
        "staff_payment" => Some(MonetaryDeadLetterCategory::StaffPayment),
        "staff_cash_return" => Some(MonetaryDeadLetterCategory::StaffCashReturn),
        "driver_earning" | "driver_earnings" => Some(MonetaryDeadLetterCategory::DriverEarning),
        // Offline week Ω9 (22/10/2026): driver earnings, shift expenses and
        // staff payments are queued under the `financial` module. They are
        // money like a payment: the 5 min retry cap and the monetary
        // dead-letter notice, not the 60 s cap of a catalog toggle.
        "financial" => Some(MonetaryDeadLetterCategory::Financial),
        _ => None,
    }
}

/// The code a server error of a row is stored under (`HTTP_{status}_SERVER_ERROR`).
const HTTP_500_SERVER_ERROR: &str = "HTTP_500_SERVER_ERROR";

/// Marker between [`HTTP_500_SERVER_ERROR`] and the time of a monetary row's
/// first 500, in its stored `error_message`
/// (`HTTP_500_SERVER_ERROR:SINCE_20261022T081500Z`).
const MONETARY_500_SINCE_MARKER: &str = ":SINCE_";

/// `chrono` format of the first-500 time in [`MONETARY_500_SINCE_MARKER`]:
/// letters and digits only, so `bounded_queue_error_code` keeps it whole.
const MONETARY_500_SINCE_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// How long a monetary row keeps retrying a server's 500 after its first one
/// before it dead-letters (Ω9).
const MONETARY_500_RETRY_WINDOW_HOURS: i64 = 24;

/// What a 500 on a monetary row stores and whether it may still retry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Monetary500Window {
    /// The stored code, stamped with the time of the first 500.
    stored_code: String,
    /// Less than [`MONETARY_500_RETRY_WINDOW_HOURS`] since that first 500.
    within: bool,
}

/// The first-500 time a stored `error_message` carries, if any.
fn monetary_500_since(stored: &str) -> Option<chrono::DateTime<Utc>> {
    let stamp = stored
        .trim()
        .strip_prefix(HTTP_500_SERVER_ERROR)?
        .strip_prefix(MONETARY_500_SINCE_MARKER)?;
    chrono::NaiveDateTime::parse_from_str(stamp, MONETARY_500_SINCE_FORMAT)
        .ok()
        .map(|naive| naive.and_utc())
}

/// Offline week Ω9 (22/10/2026): a payment, refund, Z, cash return or
/// `financial` row the server answers `500` no longer dead-letters after
/// `MAX_RETRY_ATTEMPTS`. A week of replays can meet a server bug that lasts
/// hours; ten tries at the 5 min cap (under an hour) parked money for good.
/// It keeps retrying with backoff for 24 h from its first 500, then
/// dead-letters as before. The first 500 is kept in the stored code, so the
/// window survives restarts without a migration. This also covers order
/// creates, because their payments wait for the parent.
fn monetary_500_window(
    error_message: &str,
    eligible: bool,
    previous_error: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Option<Monetary500Window> {
    if error_message != HTTP_500_SERVER_ERROR || !eligible {
        return None;
    }
    let since = previous_error
        .and_then(monetary_500_since)
        .filter(|since| *since <= now)
        .unwrap_or(now);
    Some(Monetary500Window {
        stored_code: format!(
            "{HTTP_500_SERVER_ERROR}{MONETARY_500_SINCE_MARKER}{}",
            since.format(MONETARY_500_SINCE_FORMAT)
        ),
        within: now.signed_duration_since(since)
            < ChronoDuration::hours(MONETARY_500_RETRY_WINDOW_HOURS),
    })
}

// A transport failure can replace the last error between two server failures.
pub(crate) fn order_create_500_window(
    conn: &Connection,
    key: &str,
    previous: Option<&str>,
    is_500: bool,
) -> Result<Option<(String, bool)>, String> {
    let saved = crate::db::get_setting(conn, "order_create_500", key);
    let first = previous
        .and_then(monetary_500_since)
        .into_iter()
        .chain(saved.as_deref().and_then(monetary_500_since))
        .min();
    if first.is_none() && !is_500 {
        return Ok(None);
    }
    let now = Utc::now();
    let since = first.unwrap_or(now);
    let code = format!(
        "{HTTP_500_SERVER_ERROR}{MONETARY_500_SINCE_MARKER}{}",
        since.format(MONETARY_500_SINCE_FORMAT)
    );
    if saved.as_deref() != Some(&code) {
        crate::db::set_setting(conn, "order_create_500", key, &code)?;
    }
    Ok(Some((
        code,
        now.signed_duration_since(since) < ChronoDuration::hours(MONETARY_500_RETRY_WINDOW_HOURS),
    )))
}

/// Compute the next retry delay given the current `retry_delay_ms` base
/// and the item's module type. Doubles the base, adds jitter in
/// `[0, JITTER_CAP_MS)`, and clamps by the per-class cap.
fn compute_next_retry_delay_ms(retry_delay_ms: i64, module_type: &str) -> i64 {
    let cap = if is_monetary_module(module_type) {
        MAX_MONETARY_RETRY_DELAY_MS
    } else {
        MAX_RETRY_DELAY_MS
    };
    // Wave 10 medium: the previous `timestamp_subsec_nanos / 1_000_000 %
    // JITTER_CAP_MS` jitter bottoms out at the nearest millisecond — two
    // consecutive calls within the same millisecond produced identical
    // jitter values, defeating the anti-stampede purpose when many rows
    // retry together. Mixing the nanosecond value with Knuth's
    // multiplicative constant spreads even same-millisecond calls across
    // the `[0, JITTER_CAP_MS)` range. Rather than introduce a `rand`
    // crate dependency just for this helper, we re-use the deterministic
    // mix — the entropy is still per-call because the nanosecond source
    // rotates at every invocation.
    let nanos = Utc::now().timestamp_subsec_nanos() as u64;
    let mixed = nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let jitter = (mixed % (JITTER_CAP_MS as u64)) as i64;
    (retry_delay_ms.saturating_mul(2).saturating_add(jitter)).min(cap)
}

/// Maximum number of retry attempts before marking an item as permanently failed.
pub const MAX_RETRY_ATTEMPTS: i64 = 10;

fn is_safe_transient_retry(code: &str, module: &str) -> bool {
    module != "repairs"
        && (matches!(
            code,
            "NETWORK_ERROR"
                | "HTTP_408_CLIENT_ERROR"
                | "HTTP_429_CLIENT_ERROR"
                | "HTTP_502_SERVER_ERROR"
                | "HTTP_503_SERVER_ERROR"
                | "HTTP_504_SERVER_ERROR"
        ) || is_parity_item_retryable_code(code))
}

/// Stored code of a financial or shift item the server refused "for now"
/// inside a 2xx batch answer: a remote-handover lock, a serialization or
/// deadlock retry, a parent not on the server yet, or no per-item result at
/// all. It takes the transport path: rescheduled with backoff, never a dead
/// letter (`is_safe_transient_retry`). An optional `:<SERVER_CODE>` suffix
/// names the server's own machine code.
const PARITY_ITEM_RETRYABLE: &str = "PARITY_ITEM_RETRYABLE";

/// Leading code of the stored reason of a financial or shift item the server
/// refused inside a 2xx batch answer. The row stops as `failed` with the
/// server's sentence after it, so Sync health and the Z say why.
const PARITY_ITEM_REJECTED: &str = "PARITY_ITEM_REJECTED";

/// The server's machine code for a money write against a shift whose figures
/// a remote close froze (`20261006120100_remote_shift_movement_freeze.sql`,
/// SQLSTATE 23514). Retrying never helps: the row parks as a conflict.
pub(crate) const REMOTE_HANDOVER_SNAPSHOT_FROZEN: &str = "REMOTE_HANDOVER_SNAPSHOT_FROZEN";

/// The server's machine code for remote-handover lock contention (55P03).
const REMOTE_HANDOVER_RETRY_CODE: &str = "REMOTE_HANDOVER_RETRY";

fn is_parity_item_retryable_code(code: &str) -> bool {
    code == PARITY_ITEM_RETRYABLE
        || code
            .strip_prefix(PARITY_ITEM_RETRYABLE)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// How many retry-schedule audit entries a queue row keeps (its newest).
const RETRY_SCHEDULE_AUDIT_ROWS_PER_QUEUE_ROW: i64 = 32;

/// The per-row trim of `sync_retry_schedule_audit_v1`. Offline week Ω2
/// (22/10/2026): the table (and its `queue_id` index) is created by migration
/// v104 instead of a `CREATE TABLE IF NOT EXISTS` on every call, and both
/// halves of the trim ride `idx_sync_retry_schedule_audit_queue`. Before, each
/// transport failure scanned the whole table twice, and a week offline grew it
/// by 32 rows per queued row.
const RETRY_SCHEDULE_AUDIT_TRIM_SQL: &str = "DELETE FROM sync_retry_schedule_audit_v1
     WHERE queue_id = ?1
       AND id NOT IN (
            SELECT id FROM sync_retry_schedule_audit_v1
             WHERE queue_id = ?1
             ORDER BY id DESC
             LIMIT ?2
       )";

/// Orphan audit entries one queue pass removes at most (rows whose queue row
/// left through a path that did not clean its entries itself).
const RETRY_SCHEDULE_AUDIT_ORPHAN_PRUNE_LIMIT: i64 = 500;

fn audit_transient_schedule(conn: &Connection, id: &str, outcome: &str) -> Result<(), String> {
    let before:String=conn.query_row("SELECT json_object('status',status,'attempts',attempts,'last_attempt',last_attempt,'retry_delay_ms',retry_delay_ms,'next_retry_at',next_retry_at,'claim_generation',claim_generation) FROM parity_sync_queue WHERE id=?1",[id],|r|r.get(0)).map_err(|e|e.to_string())?;
    conn.execute("INSERT INTO sync_retry_schedule_audit_v1(queue_id,organization_id,before_json,outcome,created_at)
        SELECT id,organization_id,?2,?3,?4 FROM parity_sync_queue WHERE id=?1",params![id,before,outcome,Utc::now().to_rfc3339()]).map_err(|e|e.to_string())?;
    conn.execute(
        RETRY_SCHEDULE_AUDIT_TRIM_SQL,
        params![id, RETRY_SCHEDULE_AUDIT_ROWS_PER_QUEUE_ROW],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove a queue row's retry-schedule audit entries: it synced or left the
/// queue, so its scheduling history no longer protects anything (Ω2).
fn delete_retry_schedule_audit(conn: &Connection, queue_id: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_retry_schedule_audit_v1 WHERE queue_id = ?1",
        params![queue_id],
    )
    .map(|_| ())
    .map_err(|e| format!("sync_queue delete retry-schedule audit: {e}"))
}

/// Remove, bounded, the audit entries of queue rows that are gone (Ω2). A row
/// can leave through many paths (a local consumption, a replacement, a
/// clear); one bounded sweep per pass keeps the table from outliving them.
fn prune_orphan_retry_schedule_audit(conn: &Connection) -> Result<usize, String> {
    conn.execute(
        "DELETE FROM sync_retry_schedule_audit_v1
          WHERE id IN (
                SELECT audit.id
                  FROM sync_retry_schedule_audit_v1 AS audit
                 WHERE NOT EXISTS (
                       SELECT 1 FROM parity_sync_queue AS queue WHERE queue.id = audit.queue_id
                 )
                 LIMIT ?1
          )",
        params![RETRY_SCHEDULE_AUDIT_ORPHAN_PRUNE_LIMIT],
    )
    .map_err(|e| format!("sync_queue prune orphan retry-schedule audit: {e}"))
}

/// Audit the revival of a payment row a parent-order deferral escalated to a
/// conflict (`sync::reconcile_deferred_payments`): the scheduling metadata it
/// had, before it returns to the queue.
pub(crate) fn audit_parent_wait_revival(
    conn: &Connection,
    queue_id: &str,
    outcome: &str,
) -> Result<(), String> {
    audit_transient_schedule(conn, queue_id, outcome)
}

fn resume_exhausted_transport_items(conn: &Connection) -> Result<(), String> {
    let Some(organization) =
        runtime_credential(conn, "organization_id").filter(|s| !s.trim().is_empty())
    else {
        return Ok(());
    };
    retry_transaction(conn, |conn| {
        let owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
        // A row a manager set aside is never revived on its own (Ω4).
        let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
        let mut statement=conn.prepare(&format!("SELECT id,attempts,error_message,module_type,retry_delay_ms FROM parity_sync_queue WHERE status='failed' AND organization_id=?2 AND attempts>=?1 AND error_message IN ('NETWORK_ERROR','HTTP_408_CLIENT_ERROR','HTTP_429_CLIENT_ERROR','HTTP_502_SERVER_ERROR','HTTP_503_SERVER_ERROR','HTTP_504_SERVER_ERROR') AND {owner} AND {not_set_aside} LIMIT 100")).map_err(|e|e.to_string())?;
        let rows = statement
            .query_map(params![MAX_RETRY_ATTEMPTS, organization], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(statement);
        for (id, _attempts, code, module, delay) in rows {
            if !is_safe_transient_retry(&code, &module) {
                continue;
            }
            let next = Utc::now()
                + ChronoDuration::milliseconds(compute_next_retry_delay_ms(
                    delay.max(30_000),
                    &module,
                ));
            audit_transient_schedule(conn, &id, "transport_retry_resumed")?;
            conn.execute("UPDATE parity_sync_queue SET status='pending',next_retry_at=?1 WHERE id=?2 AND status='failed'",params![next.to_rfc3339(),id]).map_err(|e|e.to_string())?;
            reconcile_payment_queue_mirrors(conn, Some(&id))?;
        }
        Ok(())
    })
}

/// Wave 4: maximum number of times an item may be returned to `pending`
/// via `mark_deferred` (e.g. "waiting for parent order sync") before we
/// escalate to `conflict` status. Without a cap, a genuinely-stuck
/// parent (missing terminal_id, corrupted payload on the parent) lets
/// the child loop pending→processing→deferred→pending forever with no
/// operator-visible alarm. 50 cycles at the default 5s delay is ~4
/// minutes of retries before the item surfaces for review.
pub const MAX_DEFERRAL_CYCLES: i64 = 50;

/// Retry spacing for items parked by `mark_module_required` (THE-306 gating
/// sweep item 3). Module acquisition is an operator/billing action on a human
/// timescale, so probe every 30 minutes instead of hot-retrying — one cheap
/// MODULE_REQUIRED round-trip per item per half hour until the org buys the
/// module back (or the item is handled in the Recovery Center).
pub const MODULE_REQUIRED_RETRY_SECS: i64 = 30 * 60;

/// Age threshold in milliseconds for old-item warnings (24 hours).
const AGE_WARNING_THRESHOLD_MS: i64 = 24 * 60 * 60 * 1000;

/// Cap automatic failed-row recovery per cycle so backlog repair does not flood admin.
const MAX_AUTO_REQUEUE_ITEMS_PER_CYCLE: usize = 3;

/// Recovery lease for parity rows claimed as `processing`.
const PROCESSING_LEASE_SECS: i64 = 120;

/// Hard timeout for parity HTTP calls so abandoned requests do not pin rows.
const REQUEST_TIMEOUT_SECS: u64 = 30;

/// Default cooldown when the admin API responds with rate limiting.
const DEFAULT_RATE_LIMIT_RETRY_SECS: i64 = 60;

/// Header the admin API reads to count a till's own replays in their own
/// per-terminal bucket (`POS_REPLAY`, `admin-dashboard/src/lib/pos-rate-limit.ts`)
/// instead of the 20 per minute live order entry needs.
pub(crate) const POS_REPLAY_HEADER: &str = "x-pos-replay";

/// A queued row this old when it is sent is a replay. Every desktop write goes
/// through this queue, and a fresh one leaves on the next 15 s pass, so it stays
/// live; a row that waited out an outage, a backlog or a failed attempt is a
/// replay. Catch-up 13/10/2026: none carried the header, so four days of
/// field incident (about 5,600 rows) shared the live 20 per minute and took about 4 h
/// (`catch_up_harness_report`); now about 25 minutes.
const REPLAY_AGE_SECS: i64 = 60;

/// Whether this send of `item` is a replay (see [`REPLAY_AGE_SECS`]).
fn is_replay_send(item: &SyncQueueItem, now: chrono::DateTime<Utc>) -> bool {
    if item.attempts > 0
        || (item.table_name == "orders"
            && item.operation == "UPDATE"
            && serde_json::from_str::<Value>(&item.data)
                .ok()
                .as_ref()
                .and_then(order_change_status)
                .is_some())
    {
        return true;
    }
    parse_queue_timestamp(&item.created_at).is_some_and(|created_at| {
        now.signed_duration_since(created_at) >= ChronoDuration::seconds(REPLAY_AGE_SECS)
    })
}

/// A queue timestamp: RFC 3339 (`enqueue`) or SQLite's `datetime('now')` in UTC.
pub(crate) fn parse_queue_timestamp(value: &str) -> Option<chrono::DateTime<Utc>> {
    let trimmed = value.trim();
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(parsed.with_timezone(&Utc));
    }
    chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Until when a 429's `Retry-After` holds every queue pass to one admin
/// origin. The refused row used to wait alone while the next pass (15 s
/// background, 30 s renderer) sent the next row into the same closed window,
/// and the one after that, until the window reopened. Keyed by origin so
/// passes to different servers (tests) stay independent; in memory, because a
/// restart outlives any window.
fn rate_limit_pauses(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static PAUSES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    PAUSES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn rate_limit_pause_key(api_base_url: &str) -> String {
    api_base_url
        .trim()
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// Hold every pass to `api_base_url` for `retry_after_secs` (at least 1 s).
fn pause_queue_for_rate_limit(api_base_url: &str, retry_after_secs: i64) {
    let until = std::time::Instant::now()
        + Duration::from_secs(u64::try_from(retry_after_secs.max(1)).unwrap_or(1));
    if let Ok(mut pauses) = rate_limit_pauses().lock() {
        let entry = pauses
            .entry(rate_limit_pause_key(api_base_url))
            .or_insert(until);
        if *entry < until {
            *entry = until;
        }
    }
}

/// Test-only: hold (`Some`) or release (`None`) the pause of `api_base_url`,
/// so a harness running on a virtual clock decides when a window reopens.
#[cfg(test)]
pub(crate) fn set_rate_limit_pause_for_test(api_base_url: &str, until: Option<std::time::Instant>) {
    if let Ok(mut pauses) = rate_limit_pauses().lock() {
        let key = rate_limit_pause_key(api_base_url);
        match until {
            Some(until) => {
                pauses.insert(key, until);
            }
            None => {
                pauses.remove(&key);
            }
        }
    }
}

/// Time left before the queue may send to `api_base_url` again, if any.
pub(crate) fn rate_limit_pause_remaining(api_base_url: &str) -> Option<Duration> {
    let mut pauses = rate_limit_pauses().lock().ok()?;
    let key = rate_limit_pause_key(api_base_url);
    let until = *pauses.get(&key)?;
    let now = std::time::Instant::now();
    if until <= now {
        pauses.remove(&key);
        return None;
    }
    Some(until - now)
}

/// Versioned recipe id for the bounded customer-address default-switch
/// recovery probe. Persisted alongside each guarded row in `local_settings`
/// so a restart cannot reset the cooldown/cap (guard survives process exit).
const CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_ID: &str = "customer-address-default.retry";
const CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_VERSION: i64 = 1;
/// Minimum time between automatic recovery probes for the same known
/// default-address failure row.
const CUSTOMER_ADDRESS_DEFAULT_RECOVERY_COOLDOWN_SECS: i64 = 5 * 60;
/// Hard cap on automatic probes per row; manual retry stays available after.
const CUSTOMER_ADDRESS_DEFAULT_RECOVERY_MAX_PROBES: i64 = 3;
const CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY: &str = "recovery_probe";

// ---------------------------------------------------------------------------
// Data structures (mirror shared/pos/sync-queue-types.ts)
// ---------------------------------------------------------------------------

/// A single queued sync operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncQueueItem {
    pub id: String,
    pub table_name: String,
    pub record_id: String,
    pub operation: String,
    pub data: String,
    pub organization_id: String,
    pub created_at: String,
    pub attempts: i64,
    pub last_attempt: Option<String>,
    pub error_message: Option<String>,
    pub next_retry_at: Option<String>,
    pub retry_delay_ms: i64,
    pub priority: i64,
    pub module_type: String,
    pub conflict_strategy: String,
    pub version: i64,
    /// Wave 10 H8: per-claim generation counter. The caller MUST pass
    /// this value back to `mark_success` — a mismatch means the row was
    /// reclaimed (lease expired) and the success ack is silently dropped.
    pub claim_generation: i64,
    pub status: String,
}

/// Input for enqueueing a new item (fields auto-populated by the queue).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueInput {
    pub table_name: String,
    pub record_id: String,
    pub operation: String,
    pub data: String,
    pub organization_id: String,
    pub priority: Option<i64>,
    pub module_type: Option<String>,
    pub conflict_strategy: Option<String>,
    pub version: Option<i64>,
}

/// Result of a queue processing batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub success: bool,
    pub processed: i64,
    /// Exact changes acknowledged by the office and committed by the local owner.
    /// Keep this out of persisted aggregate telemetry.
    #[serde(default)]
    pub acknowledged_ids: Vec<String>,
    pub failed: i64,
    pub conflicts: i64,
    /// Rows newly quarantined during this processing batch.
    pub quarantined: i64,
    /// Rows that newly crossed into terminal failure during this batch.
    pub dead_lettered: i64,
    pub errors: Vec<SyncError>,
    /// Wave 4 H: items that exhausted `MAX_RETRY_ATTEMPTS` during this
    /// batch for entity types classified as monetary. The Tauri
    /// command layer emits a `sync:dead-letter:monetary` event for
    /// each, so the operator UI can surface a persistent alarm. Empty
    /// when no monetary items dead-lettered this cycle.
    #[serde(default)]
    pub monetary_dead_letters: Vec<MonetaryDeadLetter>,
    #[serde(default)]
    pub(crate) auth_outcome: Option<ParityAuthOutcome>,
    #[serde(default)]
    pub(crate) batch_block: Option<ParityClaimGateBlock>,
    /// Aggregate-only telemetry for the just-finished replay batch. This is
    /// safe to persist in diagnostics because it never includes queued payload
    /// JSON, response bodies, API keys, or customer data.
    pub telemetry: SyncTelemetrySnapshot,
    /// Share of `failed` / `conflicts` / `dead_lettered` above that came from
    /// closeout-exempt customer-directory rows. Native-only: the pre-Z
    /// closeout drain subtracts it, every other caller ignores it, and it is
    /// never serialized to the renderer.
    #[serde(skip)]
    pub(crate) closeout_exempt: CloseoutExemptCounts,
    /// Shifts the server refused because the person's open shift is held
    /// elsewhere, or check-ins made offline it refused on replay. The sync
    /// emits each as `recovery:shift-conflict` so the till tells the cashier.
    #[serde(default)]
    pub shift_conflicts: Vec<ShiftConflictNotice>,
    /// Offline week Ω2 (22/10/2026): the pass ended at its first transport
    /// failure (no answer, or a `502`/`503`/`504`). The rows after it were
    /// never claimed and keep their place, attempts and claim generation.
    #[serde(default)]
    pub stopped_on_transport_failure: bool,
}

/// One refused shift for the `recovery:shift-conflict` event. Machine codes
/// only: the renderer words the notice in the store's language.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShiftConflictNotice {
    pub shift_id: String,
    /// `OFFLINE_CHECK_IN_CONFLICT` or `SHIFT_CONFLICT`.
    pub code: String,
    /// The server's reason for an offline check-in it refused
    /// (`waiter_terminal`, `staff_not_found`, `active_shift_elsewhere`,
    /// `unresolved_shift`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The server refused a check-in made offline (`offline-check-in.ts`).
pub(crate) const OFFLINE_CHECK_IN_CONFLICT: &str = "OFFLINE_CHECK_IN_CONFLICT";
/// The server refused a shift because the person's open shift is elsewhere.
pub(crate) const SHIFT_CONFLICT: &str = "SHIFT_CONFLICT";

/// The server's sentence for a shift refused over the person's open shift.
pub(crate) fn is_shift_conflict_message(message: &str) -> bool {
    message.contains("unresolved active shift")
        || message.contains("already has another active shift")
}

/// SQL predicate for the parity rows that never block the day close: the
/// customer directory (`customers` / `customer_addresses`, module
/// `customers`). A Z report never reads them (orders carry the customer's
/// name and phone inline), Android already leaves them out of its Z gate,
/// and they stay visible and actionable in Sync health. Founder decision
/// 2026-09-29, after the 2026-09-28 field incident where one rejected
/// customer INSERT blocked the Z with PARITY_SYNC_PARTIAL.
const CLOSEOUT_EXEMPT_ROW_PREDICATE: &str = "(table_name IN ('customers', 'customer_addresses') \
     AND COALESCE(module_type, '') = 'customers')";

/// Row-level twin of [`CLOSEOUT_EXEMPT_ROW_PREDICATE`]. Every other table —
/// orders, payments, adjustments, z_reports, shifts, drawers, expenses, staff
/// payments, driver earnings, fiscal, loyalty and anything unknown — stays
/// fail-closed for the Z (fiscal rows of a fiscally inactive branch are the
/// one addition, see [`fiscal_row_is_closeout_exempt`]).
pub(crate) fn is_closeout_exempt_row(table_name: &str, module_type: &str) -> bool {
    matches!(table_name, "customers" | "customer_addresses") && module_type == "customers"
}

/// Fiscal rows of a branch the server reports as fiscally inactive
/// (`GET /api/pos/fiscal/status` → `active: false`) never block the Z: the
/// server only ever answers them `skipped`, and the fiscal close-day guard
/// already lets that branch close (29/09/2026, a live shop: a store with
/// no fiscal plugin could not close its day over two fiscal rows). They stay
/// queued and visible in Sync health; nothing deletes them client-side. An
/// unknown or active verdict keeps them fail-closed.
pub(crate) fn fiscal_row_is_closeout_exempt(module_type: &str, data: &str) -> bool {
    if module_type != "fiscal" {
        return false;
    }
    serde_json::from_str::<Value>(data)
        .ok()
        .and_then(|payload| {
            payload
                .get("branchId")
                .and_then(Value::as_str)
                .map(|branch_id| branch_id.trim().to_string())
        })
        .filter(|branch_id| !branch_id.is_empty())
        .is_some_and(|branch_id| {
            crate::fiscal::active_cache::closeout_verdict(&branch_id)
                == crate::fiscal::active_cache::CacheVerdict::Inactive
        })
}

/// [`CLOSEOUT_EXEMPT_ROW_PREDICATE`] plus the fiscal rows of branches whose
/// fresh fiscal verdict is inactive (the SQL twin of
/// [`fiscal_row_is_closeout_exempt`]). Branch ids come from
/// `active_cache::inactive_branch_ids`, which only returns `[A-Za-z0-9_-]`
/// ids, so embedding them as literals is safe.
fn closeout_exempt_row_predicate() -> String {
    let inactive_branches = crate::fiscal::active_cache::inactive_branch_ids();
    if inactive_branches.is_empty() {
        return CLOSEOUT_EXEMPT_ROW_PREDICATE.to_string();
    }
    let literals = inactive_branches
        .iter()
        .map(|branch_id| format!("'{branch_id}'"))
        .collect::<Vec<_>>()
        .join(", ");
    // COALESCE(..., 0): a fiscal row whose payload names no branch (or is not
    // JSON) must evaluate to FALSE, not NULL — `NOT NULL` would silently drop
    // it from the blocking count too.
    format!(
        "({CLOSEOUT_EXEMPT_ROW_PREDICATE} OR (COALESCE(module_type, '') = 'fiscal' \
         AND COALESCE((CASE WHEN json_valid(data) THEN json_extract(data, '$.branchId') END) \
         IN ({literals}), 0)))"
    )
}

/// Per-batch failure counts attributed to closeout-exempt rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CloseoutExemptCounts {
    pub(crate) failed: i64,
    pub(crate) conflicts: i64,
    pub(crate) dead_lettered: i64,
}

impl CloseoutExemptCounts {
    fn record_failure(&mut self, exempt_row: bool, transitioned_to_dead_letter: bool) {
        if exempt_row {
            self.failed += 1;
            if transitioned_to_dead_letter {
                self.dead_lettered += 1;
            }
        }
    }

    fn record_conflict(&mut self, exempt_row: bool) {
        if exempt_row {
            self.conflicts += 1;
        }
    }
}

/// A monetary sync item that crossed the max-retry threshold and was
/// flagged `failed`. The operator UI surfaces these so silent
/// dead-letters cannot happen.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MonetaryDeadLetterCategory {
    Payment,
    PaymentAdjustment,
    ZReport,
    StaffShift,
    ShiftExpense,
    StaffPayment,
    StaffCashReturn,
    DriverEarning,
    /// A `financial` row: a driver earning, shift expense or staff payment.
    Financial,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MonetaryDeadLetter {
    pub(crate) category: MonetaryDeadLetterCategory,
}

/// Authoritative outcome of one generation-fenced failure acknowledgement.
///
/// Callers must derive batch counters and operator events from this result,
/// never from the stale `attempts` snapshot carried by a dequeued item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkFailureOutcome {
    pub(crate) applied: bool,
    pub(crate) transitioned_to_dead_letter: bool,
    pub(crate) monetary_notice: Option<MonetaryDeadLetter>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ParityAuthOutcome {
    StaffSessionRequired,
    SoftTerminalAuth {
        code: ParityTerminalAuthCode,
        terminal_active: Option<bool>,
    },
    HardTerminalAuth {
        code: ParityTerminalAuthCode,
        terminal_active: Option<bool>,
    },
}

impl ParityAuthOutcome {
    fn terminal(failure: ParityTerminalAuthFailure) -> Self {
        if failure.code.is_hard() {
            Self::HardTerminalAuth {
                code: failure.code,
                terminal_active: failure.terminal_active,
            }
        } else {
            Self::SoftTerminalAuth {
                code: failure.code,
                terminal_active: failure.terminal_active,
            }
        }
    }

    fn precedence(self) -> u8 {
        match self {
            Self::StaffSessionRequired => 1,
            Self::SoftTerminalAuth { .. } => 2,
            Self::HardTerminalAuth { .. } => 3,
        }
    }
}

fn merge_auth_outcome(current: &mut Option<ParityAuthOutcome>, candidate: ParityAuthOutcome) {
    if current.as_ref().map_or(true, |existing| {
        candidate.precedence() > existing.precedence()
    }) {
        *current = Some(candidate);
    }
}

fn parse_parity_terminal_auth_failure(
    status: u16,
    response_body: &str,
) -> Option<ParityTerminalAuthFailure> {
    if !matches!(status, 401 | 403) || response_body.len() > 16 * 1024 {
        return None;
    }
    let payload = serde_json::from_str::<Value>(response_body).ok()?;
    let code = payload.get("code")?.as_str()?.trim().to_ascii_lowercase();
    let code = ParityTerminalAuthCode::from_wire(&code)?;
    let terminal_active = payload
        .get("terminalActive")
        .or_else(|| payload.get("terminal_active"))
        .and_then(Value::as_bool);
    Some(ParityTerminalAuthFailure {
        code,
        terminal_active,
    })
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ParityClaimGateBlock {
    RemoteAuthPaused,
    Cancelled,
    RebindPending,
    ResetPending,
}

/// Individual error from queue processing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncError {
    pub item_id: String,
    pub table_name: String,
    pub record_id: String,
    pub error: String,
    pub http_status: Option<u16>,
}

fn bounded_sync_error_code(error: &str, http_status: Option<u16>) -> String {
    if error == "Parity sync request is missing terminal_id context" {
        return error.to_string();
    }
    if error.contains("requiring review") {
        return "Conflict requiring review".to_string();
    }
    if error.len() <= 96
        && !error.is_empty()
        && error
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return error.to_string();
    }
    match http_status {
        Some(429) => "HTTP_429_RATE_LIMITED".to_string(),
        Some(status) if (400..500).contains(&status) => "PARITY_CLIENT_ERROR".to_string(),
        Some(status) if status >= 500 => "PARITY_SERVER_ERROR".to_string(),
        _ => "PARITY_PROCESSING_ERROR".to_string(),
    }
}

fn safe_sync_error(item: &SyncQueueItem, error_code: &str, http_status: Option<u16>) -> SyncError {
    let table_name = match item.table_name.as_str() {
        "repairs" => "repairs",
        "repair_attachments" => "repair_attachments",
        _ => "parity",
    };
    SyncError {
        item_id: String::new(),
        table_name: table_name.to_string(),
        record_id: String::new(),
        error: bounded_sync_error_code(error_code, http_status),
        http_status,
    }
}

/// Summary status of the queue.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueStatus {
    pub total: i64,
    pub pending: i64,
    #[serde(default)]
    pub in_progress: i64,
    pub failed: i64,
    pub conflicts: i64,
    #[serde(default)]
    pub quarantined: i64,
    #[serde(default)]
    pub dead_lettered: i64,
    pub oldest_item_age: Option<i64>,
}

/// Active-row usage split by how rows leave the queue: `replayable` rows
/// (`pending` + `processing`) drain through `process_queue`, while
/// `conflict` rows wait for operator resolution. Each side has its own
/// ceiling (`MAX_QUEUE_SIZE` / `MAX_CONFLICT_ROWS`).
#[derive(Debug, Clone, Copy)]
pub struct QueueCapacityUsage {
    pub replayable: i64,
    pub conflicts: i64,
}

/// Early-warning payload for a queue approaching a capacity ceiling.
///
/// Mirrors the `MonetaryDeadLetter` pattern: this module builds the
/// payload, and the Tauri layer (the sync loop in `sync.rs`) emits it to
/// the renderer as `sync:queue-capacity-warning` so staff see "sync
/// backlog growing" long before `enqueue` fail-closes domain writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueCapacityWarning {
    pub replayable: i64,
    pub max_replayable: i64,
    pub conflicts: i64,
    pub max_conflicts: i64,
    /// Replayable usage as an integer percentage of `MAX_QUEUE_SIZE`.
    pub replayable_percent: i64,
    /// Conflict usage as an integer percentage of `MAX_CONFLICT_ROWS`.
    pub conflict_percent: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncTelemetrySnapshot {
    pub started_at: String,
    pub finished_at: String,
    pub queue_depth_before: i64,
    pub queue_depth_after: i64,
    pub replay_attempts: i64,
    pub deferred: i64,
    pub processed: i64,
    pub failed: i64,
    pub conflicts: i64,
    pub terminal_auth_failures: i64,
    pub scope: SyncTelemetryScope,
    pub queue_status: QueueStatus,
    pub outcomes: Vec<SyncTelemetryOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncTelemetryScope {
    pub organization_id: Option<String>,
    pub terminal_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncTelemetryOutcome {
    pub module_type: String,
    pub status: String,
    pub error_class: String,
    pub count: i64,
}

#[derive(Debug)]
struct SyncTelemetryBuilder {
    started_at: String,
    queue_depth_before: i64,
    replay_attempts: i64,
    deferred: i64,
    terminal_auth_failures: i64,
    outcomes: BTreeMap<(String, String, String), i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueProcessVisibility {
    InternalAll,
    RendererNonRepair,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueProcessSelection<'a> {
    All,
    ExactRendererItem(&'a str),
}

const REPAIR_NATIVE_PRODUCER_REQUIRED: &str = "REPAIR_NATIVE_PRODUCER_REQUIRED";
const REPAIR_RESERVED_OWNER_QUARANTINED: &str = "REPAIR_RESERVED_OWNER_QUARANTINED";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepairQueueOwnership {
    Generic,
    TrustedCanonical,
    ReservedLookalike,
}

fn is_semantic_repair_module(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("repairs")
}

fn is_semantic_repair_table(value: &str) -> bool {
    let value = value.trim();
    value.eq_ignore_ascii_case("repairs") || value.eq_ignore_ascii_case("repair_attachments")
}

fn classify_repair_queue_ownership(
    module_type: Option<&str>,
    table_name: &str,
) -> RepairQueueOwnership {
    let semantic_reserved =
        module_type.is_some_and(is_semantic_repair_module) || is_semantic_repair_table(table_name);
    if !semantic_reserved {
        return RepairQueueOwnership::Generic;
    }
    if module_type == Some("repairs") && matches!(table_name, "repairs" | "repair_attachments") {
        RepairQueueOwnership::TrustedCanonical
    } else {
        RepairQueueOwnership::ReservedLookalike
    }
}

// SQLite's one-argument trim() only strips U+0020. This character set mirrors
// Rust `str::trim()`/`char::is_whitespace`, so renderer SQL and the native
// classifier cannot disagree on ASCII or Unicode edge whitespace.
const SQLITE_RUST_WHITESPACE_CODEPOINTS: &str =
    "9,10,11,12,13,32,133,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288";

fn semantic_sql_value(expression: &str) -> String {
    format!("lower(trim(COALESCE({expression}, ''), char({SQLITE_RUST_WHITESPACE_CODEPOINTS})))")
}

fn semantic_reserved_repair_owner_predicate(alias: &str) -> String {
    let module = semantic_sql_value(&format!("{alias}.module_type"));
    let table = semantic_sql_value(&format!("{alias}.table_name"));
    format!("({module} = 'repairs' OR {table} IN ('repairs', 'repair_attachments'))")
}

fn canonical_repair_owner_predicate(alias: &str) -> String {
    format!(
        "(COALESCE({alias}.module_type, '') = 'repairs' AND {alias}.table_name IN ('repairs', 'repair_attachments'))"
    )
}

fn reserved_repair_lookalike_predicate(alias: &str) -> String {
    let semantic = semantic_reserved_repair_owner_predicate(alias);
    let canonical = canonical_repair_owner_predicate(alias);
    format!("({semantic} AND NOT {canonical})")
}

fn renderer_generic_owner_predicate(alias: &str) -> String {
    format!("NOT ({})", semantic_reserved_repair_owner_predicate(alias))
}

fn table_mutation_legacy_refused_predicate(alias: &str) -> String {
    let prefixes=[400,403,409,422].map(|status|format!("COALESCE({alias}.error_message,'') LIKE 'HTTP {status}: TABLE_MUTATION_FIRST_DISPATCH_REFUSED %'")).join(" OR ");
    format!("({alias}.status='failed' AND {alias}.claim_generation=1 AND {alias}.attempts=1 AND ({prefixes}))")
}

fn legacy_refused_table_mutation(item: &SyncQueueItem) -> bool {
    item.status == "failed"
        && item.claim_generation == 1
        && item.attempts == 1
        && item.error_message.as_deref().is_some_and(|error| {
            [400, 403, 409, 422].iter().any(|status| {
                error.starts_with(&format!(
                    "HTTP {status}: TABLE_MUTATION_FIRST_DISPATCH_REFUSED "
                ))
            })
        })
}

/// Terminal refusals and unattempted batch suffixes are durable audit outcomes,
/// not generic retry candidates. The primary-key lookup survives error/budget
/// resets without changing an original request body or identity.
fn table_mutation_replayable_predicate(alias: &str) -> String {
    format!("(NOT ({alias}.module_type='table_service' AND {alias}.table_name IN ('restaurant_table_sessions','restaurant_table_session_item_transfers')) OR (NOT ({legacy}) AND NOT EXISTS (SELECT 1 FROM conflict_audit_log table_outcome WHERE table_outcome.id='table-mutation-terminal:' || {alias}.id AND table_outcome.resolution IN ('TABLE_MUTATION_FIRST_DISPATCH_REFUSED','TABLE_MUTATION_BATCH_SUFFIX_QUARANTINED'))))",legacy=table_mutation_legacy_refused_predicate(alias))
}

/// Only a batch's earliest remaining original can be claimed. A predecessor
/// waits even when it is processing, delayed, failed or conflicted. Its removal
/// follows canonical ACK + mirrors, so queue priority/UUIDs cannot reorder a batch.
fn table_mutation_dispatch_predicate(alias: &str) -> String {
    let payload = format!("(CASE WHEN json_valid({alias}.data) THEN {alias}.data END)");
    let prior = "(CASE WHEN json_valid(table_prior.data) THEN table_prior.data END)";
    let same_scope=[("branch_id","branchId"),("terminal_id","terminalId")].iter().map(|(snake,camel)|format!("COALESCE(json_extract({prior},'$.{snake}'),json_extract({prior},'$.{camel}'),'')=COALESCE(json_extract({payload},'$.{snake}'),json_extract({payload},'$.{camel}'),'')")).collect::<Vec<_>>().join(" AND ");
    format!("({replayable} AND (NOT ({alias}.module_type='table_service' AND {alias}.table_name='restaurant_table_session_item_transfers' AND json_type({payload},'$.client_batch_id') IS NOT NULL) OR (json_type({payload},'$.client_batch_id')='text' AND length(trim(json_extract({payload},'$.client_batch_id')))>0 AND json_type({payload},'$.client_batch_index')='integer' AND json_extract({payload},'$.client_batch_index')>=0 AND NOT EXISTS (SELECT 1 FROM parity_sync_queue table_prior WHERE table_prior.organization_id={alias}.organization_id AND table_prior.record_id={alias}.record_id AND table_prior.module_type='table_service' AND table_prior.table_name='restaurant_table_session_item_transfers' AND {same_scope} AND table_prior.id<>{alias}.id AND json_extract({prior},'$.client_batch_id')=json_extract({payload},'$.client_batch_id') AND json_extract({prior},'$.client_batch_index')<json_extract({payload},'$.client_batch_index')))))", replayable=table_mutation_replayable_predicate(alias))
}

fn table_mutation_dispatch_ready(conn: &Connection, id: &str) -> Result<bool, String> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND {})",
            table_mutation_dispatch_predicate("parity_sync_queue")
        ),
        [id],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn table_mutation_terminal(conn: &Connection, id: &str) -> Result<bool, String> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM conflict_audit_log WHERE id='table-mutation-terminal:' || ?1 AND resolution IN ('TABLE_MUTATION_FIRST_DISPATCH_REFUSED','TABLE_MUTATION_BATCH_SUFFIX_QUARANTINED'))",[id],|row|row.get(0)).map_err(|error|error.to_string())
}

fn refuse_terminal_table_retry(conn: &Connection, id: &str) -> Result<(), String> {
    if table_mutation_terminal(conn, id)? {
        return Err("TABLE_MUTATION_BLOCKED: This refused batch original cannot be replayed. Refresh the checks and review the untransferred selection.".into());
    }
    Ok(())
}

/// Renderer IPC scope: generic rows minus the native-only original financial
/// openings, which only the native loop may claim, retry or clear. Native
/// claiming and stale-lease recovery keep using the generic predicate.
fn renderer_visible_owner_predicate(alias: &str) -> String {
    format!(
        "({} AND COALESCE({alias}.table_name, '') <> '{}' AND NOT {})",
        renderer_generic_owner_predicate(alias),
        crate::gift_financial_opening::OPENING_QUEUE_TABLE,
        gift_close_bound_predicate(alias)
    )
}

/// Rows the native gift-card financial close dispatcher owns: the row an
/// original closing names by queue id, and every row the generic path would
/// send as a `shift_close` (see `shift_event_type`) for a shift opened by a
/// gift financial opening, so a missing or mismatched original can never
/// reach the generic close. INSERT and transfer shift rows stay generic.
fn gift_close_bound_predicate(alias: &str) -> String {
    let table = semantic_sql_value(&format!("{alias}.table_name"));
    let payload = format!("(CASE WHEN json_valid({alias}.data) THEN {alias}.data END)");
    let no_transfer_key = [
        "isTransferPending",
        "is_transfer_pending",
        "transferredToCashierShiftId",
        "transferred_to_cashier_shift_id",
    ]
    .iter()
    .map(|key| format!("json_type({payload}, '$.{key}') IS NULL"))
    .collect::<Vec<_>>()
    .join(" AND ");
    format!(
        "(EXISTS (SELECT 1 FROM gift_financial_closings gift_close
                   WHERE gift_close.queue_item_id = {alias}.id)
          OR ({table} = 'staff_shifts'
              AND COALESCE({alias}.operation, '') <> 'INSERT'
              AND {no_transfer_key}
              AND EXISTS (SELECT 1 FROM gift_financial_openings gift_open
                           WHERE lower(gift_open.shift_id) IN (
                               lower(trim({alias}.record_id)),
                               lower(trim(json_extract({payload}, '$.shiftId'))),
                               lower(trim(json_extract({payload}, '$.shift_id')))))))"
    )
}

/// Whether a queue row belongs to a repair settlement's money (its order, a
/// payment of it, or an adjustment of such a payment).
///
/// Each branch is driven by the queue row's own `record_id` through a key
/// lookup (the orders primary key or `idx_orders_supabase_id`, the payment or
/// adjustment primary key), then checks the order's context. It is the same
/// predicate as "an order with `repair_settlement` context exists such that
/// (A or B or C)", distributed over the branches. That earlier form scanned
/// every local order for every queue row it was evaluated on; a pass's
/// maintenance runs it over the whole queue, so it was O(queued rows x local
/// orders): about 10 s at 20,000 rows and 4,000 orders, while holding the
/// database (measured 13/10/2026, `queue_capacity_cost_at_the_cap`).
///
/// The leading EXISTS does not depend on the queue row, so SQLite evaluates
/// it once per statement, through v107's `idx_orders_repair_settlement`. On
/// a till that holds no repair settlement, which is every till without the
/// repairs module, it is false and no row pays for the key lookups
/// (02/11/2026: Health counted 5,000 queued rows in 11–35 ms per count).
fn semantic_repair_financial_queue_owner_predicate(alias: &str) -> String {
    let order_context = semantic_sql_value("repair_owner.order_context");
    let any_settlement_context = semantic_sql_value("repair_settlement_guard.order_context");
    let table = semantic_sql_value(&format!("{alias}.table_name"));
    format!(
        "(
           EXISTS (
               SELECT 1
               FROM orders repair_settlement_guard
               WHERE {any_settlement_context} = 'repair_settlement'
           )
           AND (
             ({table} = 'orders'
              AND (
                   EXISTS (
                       SELECT 1
                       FROM orders repair_owner
                       WHERE repair_owner.id = {alias}.record_id
                         AND {order_context} = 'repair_settlement'
                   )
                   OR EXISTS (
                       SELECT 1
                       FROM orders repair_owner
                       WHERE repair_owner.supabase_id = {alias}.record_id
                         AND {order_context} = 'repair_settlement'
                   )
              ))
             OR ({table} IN ('payments', 'order_payments')
                 AND EXISTS (
                     SELECT 1
                     FROM order_payments repair_payment
                     JOIN orders repair_owner ON repair_owner.id = repair_payment.order_id
                     WHERE repair_payment.id = {alias}.record_id
                       AND {order_context} = 'repair_settlement'
                 ))
             OR ({table} = 'payment_adjustments'
                 AND EXISTS (
                     SELECT 1
                     FROM payment_adjustments repair_adjustment
                     LEFT JOIN order_payments repair_adjustment_payment
                       ON repair_adjustment_payment.id = repair_adjustment.payment_id
                     JOIN orders repair_owner
                       ON repair_owner.id = COALESCE(
                            NULLIF(repair_adjustment.order_id, ''),
                            repair_adjustment_payment.order_id
                          )
                     WHERE repair_adjustment.id = {alias}.record_id
                       AND {order_context} = 'repair_settlement'
                 ))
           )
         )"
    )
}

fn semantic_generic_nonfinancial_owner_predicate(alias: &str) -> String {
    let generic = renderer_generic_owner_predicate(alias);
    let financial = semantic_repair_financial_queue_owner_predicate(alias);
    format!(
        "({generic} AND NOT ({financial}) AND {})",
        table_mutation_replayable_predicate(alias)
    )
}

fn semantic_repair_audit_owner_predicate(alias: &str) -> String {
    let entity_type = semantic_sql_value(&format!("{alias}.entity_type"));
    format!("{entity_type} IN ('repairs', 'repair_attachments')")
}

fn semantic_repair_financial_audit_owner_predicate(alias: &str) -> String {
    let order_context = semantic_sql_value("repair_owner.order_context");
    let entity_type = semantic_sql_value(&format!("{alias}.entity_type"));
    format!(
        "EXISTS (
             SELECT 1
             FROM orders repair_owner
             WHERE {order_context} = 'repair_settlement'
               AND (
                    ({entity_type} IN ('order', 'orders')
                     AND (repair_owner.id = {alias}.entity_id
                          OR repair_owner.supabase_id = {alias}.entity_id))
                    OR ({entity_type} IN ('payment', 'payments', 'order_payments')
                        AND EXISTS (
                            SELECT 1
                            FROM order_payments repair_payment
                            WHERE repair_payment.id = {alias}.entity_id
                              AND repair_payment.order_id = repair_owner.id
                        ))
                    OR ({entity_type} IN ('payment_adjustment', 'payment_adjustments')
                        AND EXISTS (
                            SELECT 1
                            FROM payment_adjustments repair_adjustment
                            LEFT JOIN order_payments repair_adjustment_payment
                              ON repair_adjustment_payment.id = repair_adjustment.payment_id
                            WHERE repair_adjustment.id = {alias}.entity_id
                              AND COALESCE(
                                    NULLIF(repair_adjustment.order_id, ''),
                                    repair_adjustment_payment.order_id
                                  ) = repair_owner.id
                        ))
               )
         )"
    )
}

/// Deletes repair-owned queue/audit rows and, for an operational identity
/// purge, the linked local settlement ledger. The caller owns the surrounding
/// transaction so identity publication and every SQLite purge effect can be
/// committed or rolled back together.
pub(crate) fn purge_repair_owned_sync_state(
    connection: &Connection,
    include_financial: bool,
) -> Result<(), String> {
    // The Repairs purge is the first deletion in a binding transition.
    if include_financial
        && crate::commands::settings::read_terminal_connection_rebind_markers(connection)?
    {
        crate::core_helpers::ensure_no_unsent_money(connection)?;
    }
    let direct_queue = semantic_reserved_repair_owner_predicate("parity_sync_queue");
    let financial_queue = semantic_repair_financial_queue_owner_predicate("parity_sync_queue");
    let direct_audit = semantic_repair_audit_owner_predicate("conflict_audit_log");
    let financial_audit = semantic_repair_financial_audit_owner_predicate("conflict_audit_log");
    let order_context = semantic_sql_value("order_context");

    let queue_predicate = if include_financial {
        format!("({direct_queue}) OR ({financial_queue})")
    } else {
        direct_queue
    };
    connection
        .execute(
            &format!("DELETE FROM parity_sync_queue WHERE {queue_predicate}"),
            [],
        )
        .map_err(|_| "REPAIR_SCOPE_PURGE_FAILED".to_string())?;

    if include_financial {
        connection
            .execute(
                &format!(
                    "DELETE FROM conflict_audit_log
                      WHERE ({direct_audit}) OR ({financial_audit})"
                ),
                [],
            )
            .map_err(|_| "REPAIR_OPERATIONAL_PURGE_FAILED".to_string())?;
        connection
            .execute(
                &format!(
                    "DELETE FROM payment_adjustments
                      WHERE order_id IN (
                          SELECT id FROM orders WHERE {order_context} = 'repair_settlement'
                      )
                         OR payment_id IN (
                          SELECT payment.id
                            FROM order_payments payment
                            JOIN orders repair_order ON repair_order.id = payment.order_id
                           WHERE {} = 'repair_settlement'
                      )",
                    semantic_sql_value("repair_order.order_context")
                ),
                [],
            )
            .map_err(|_| "REPAIR_OPERATIONAL_PURGE_FAILED".to_string())?;
        connection
            .execute(
                &format!(
                    "DELETE FROM order_payments
                      WHERE order_id IN (
                          SELECT id FROM orders WHERE {order_context} = 'repair_settlement'
                      )"
                ),
                [],
            )
            .map_err(|_| "REPAIR_OPERATIONAL_PURGE_FAILED".to_string())?;
        connection
            .execute(
                &format!("DELETE FROM orders WHERE {order_context} = 'repair_settlement'"),
                [],
            )
            .map_err(|_| "REPAIR_OPERATIONAL_PURGE_FAILED".to_string())?;
    }
    Ok(())
}

/// Terminally parks non-canonical semantic repair owners without inspecting
/// their renderer-supplied payload. The single UPDATE is atomic and the final
/// guard makes repeated startup/runtime passes byte-for-byte idempotent.
pub(crate) fn quarantine_reserved_repair_lookalikes(conn: &Connection) -> Result<i64, String> {
    let predicate = repair_quarantine_candidate();
    let sql = format!(
        "UPDATE parity_sync_queue
            SET status = 'failed',
                error_message = '{REPAIR_RESERVED_OWNER_QUARANTINED}',
                next_retry_at = NULL,
                claim_generation = claim_generation
                    + CASE WHEN status = 'processing' THEN 1 ELSE 0 END
          WHERE {predicate}"
    );
    conn.execute(&sql, [])
        .map(|affected| affected as i64)
        .map_err(|error| format!("sync_queue reserved-owner quarantine: {error}"))
}

fn repair_quarantine_candidate() -> String {
    let poison = reserved_repair_lookalike_predicate("parity_sync_queue");
    format!(
        "status IN ('pending', 'processing', 'failed', 'conflict')
            AND {poison}
            AND NOT (
                status = 'failed'
                AND error_message = '{REPAIR_RESERVED_OWNER_QUARANTINED}'
                AND next_retry_at IS NULL
            )"
    )
}

/// Support must leave unrelated queue maintenance to the normal producer.
pub(crate) fn enqueue_needs_queue_maintenance(conn: &Connection) -> rusqlite::Result<bool> {
    let predicate = repair_quarantine_candidate();
    conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE {predicate})"),
        [],
        |row| row.get(0),
    )
}

fn renderer_non_repair_owned_predicate(alias: &str) -> String {
    format!(
        "NOT ({})",
        semantic_repair_financial_queue_owner_predicate(alias)
    )
}

fn renderer_non_repair_conflict_owner_predicate(alias: &str) -> String {
    let direct = semantic_repair_audit_owner_predicate(alias);
    let financial = semantic_repair_financial_audit_owner_predicate(alias);
    format!("NOT ({direct}) AND NOT ({financial})")
}

const REPAIR_AUDIT_PAYLOAD_REDACTED: &str = "REPAIR_AUDIT_PAYLOAD_REDACTED";
const MAX_REPAIR_AUDIT_REDACTIONS_PER_PASS: i64 = 500;

/// Payload-blind forward maintenance for legacy audit rows that can be
/// positively attributed to the native repair domain. Unclassifiable history
/// is retained unchanged; renderer filtering remains the fail-closed boundary.
pub(crate) fn redact_identifiable_legacy_repair_audit_payloads(
    conn: &Connection,
) -> Result<i64, String> {
    let direct = semantic_repair_audit_owner_predicate("candidate");
    let financial = semantic_repair_financial_audit_owner_predicate("candidate");
    let sql = format!(
        "UPDATE conflict_audit_log
            SET discarded_payload = ?1
          WHERE id IN (
                SELECT candidate.id
                  FROM conflict_audit_log candidate
                 WHERE candidate.discarded_payload <> ?1
                   AND ({direct} OR {financial})
                 ORDER BY candidate.timestamp ASC, candidate.id ASC
                 LIMIT ?2
          )
            AND discarded_payload <> ?1"
    );
    conn.execute(
        &sql,
        params![
            REPAIR_AUDIT_PAYLOAD_REDACTED,
            MAX_REPAIR_AUDIT_REDACTIONS_PER_PASS
        ],
    )
    .map(|affected| affected as i64)
    .map_err(|error| format!("sync_queue repair audit redaction: {error}"))
}

impl SyncTelemetryBuilder {
    fn new(started_at: String, queue_depth_before: i64) -> Self {
        Self {
            started_at,
            queue_depth_before,
            replay_attempts: 0,
            deferred: 0,
            terminal_auth_failures: 0,
            outcomes: BTreeMap::new(),
        }
    }

    fn record_attempt(&mut self) {
        self.replay_attempts += 1;
    }

    fn record_deferred(&mut self, item: &SyncQueueItem, reason: &str) {
        self.deferred += 1;
        self.record_outcome(item, "pending", classify_sync_error(Some(reason), None));
    }

    fn record_error(
        &mut self,
        item: &SyncQueueItem,
        status: &str,
        error: &str,
        http_status: Option<u16>,
    ) {
        let error_class = classify_sync_error(Some(error), http_status);
        if error_class == "terminal_auth" {
            self.terminal_auth_failures += 1;
        }
        self.record_outcome(item, status, error_class);
    }

    fn record_success(&mut self, item: &SyncQueueItem) {
        self.record_outcome(item, "processed", "none");
    }

    fn record_outcome(&mut self, item: &SyncQueueItem, status: &str, error_class: &str) {
        let key = (
            bounded_module_category(&item.module_type).to_string(),
            status.to_string(),
            error_class.to_string(),
        );
        *self.outcomes.entry(key).or_insert(0) += 1;
    }

    fn finish(
        self,
        conn: &Connection,
        processed: i64,
        failed: i64,
        conflicts: i64,
        visibility: QueueProcessVisibility,
    ) -> Result<SyncTelemetrySnapshot, String> {
        let queue_status = match visibility {
            QueueProcessVisibility::InternalAll => get_status(conn)?,
            QueueProcessVisibility::RendererNonRepair => renderer_get_status(conn)?,
        };
        let queue_depth_after = queue_status.total;
        Ok(SyncTelemetrySnapshot {
            started_at: self.started_at,
            finished_at: Utc::now().to_rfc3339(),
            queue_depth_before: self.queue_depth_before,
            queue_depth_after,
            replay_attempts: self.replay_attempts,
            deferred: self.deferred,
            processed,
            failed,
            conflicts,
            terminal_auth_failures: self.terminal_auth_failures,
            scope: sync_telemetry_scope(conn),
            queue_status,
            outcomes: self
                .outcomes
                .into_iter()
                .map(
                    |((module_type, status, error_class), count)| SyncTelemetryOutcome {
                        module_type,
                        status,
                        error_class,
                        count,
                    },
                )
                .collect(),
        })
    }
}

/// Query options for listing actionable parity queue items.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QueueListQuery {
    pub limit: Option<i64>,
    pub module_type: Option<String>,
}

/// Result of retrying parity queue items.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryItemsResult {
    pub retried: i64,
}

/// Conflict audit entry returned to the renderer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictAuditEntry {
    pub id: String,
    pub operation_type: String,
    pub entity_id: String,
    pub entity_type: String,
    pub local_version: i64,
    pub server_version: i64,
    pub timestamp: String,
    pub discarded_payload: String,
    pub resolution: String,
    pub is_monetary: bool,
    pub reviewed_by_operator: bool,
}

#[derive(Debug)]
enum RequestPreparation {
    Ready(RequestSpec),
    Consumed {
        reason: String,
    },
    Deferred {
        reason: String,
    },
    /// The row waits for a parent whose own write is still queued here: it
    /// is rescheduled without spending its budget ([`mark_waiting_for_parent`]).
    WaitingForParent {
        reason: String,
    },
    /// The row waits for its order's create, still queued on this till (an
    /// order update, a fiscal receipt). Like `WaitingForParent` it spends no
    /// budget; it looks again when the create does
    /// ([`mark_waiting_for_order_create`]) and is woken when the create lands
    /// ([`wake_rows_waiting_for_order_create`]).
    WaitingForOrderCreate {
        reason: String,
        local_order_id: String,
    },
    /// Offline week Ω1 (22/10/2026): a shift opening waits while an earlier
    /// row of the same person (an opening, close, transfer or expense of an
    /// earlier shift) is still pending here. No budget spent; it is woken when
    /// a shift row lands ([`wake_rows_waiting_for_shift_rows`]).
    WaitingForEarlierShift {
        reason: String,
    },
    /// Ω1: an order create, driver earning, shift expense, staff payment or
    /// staff cash return waits for its shift's opening, still queued here. No
    /// budget spent; it looks again with the opening and is woken when it
    /// lands.
    WaitingForShiftOpen {
        reason: String,
        shift_id: String,
    },
    /// Ω3: a Z waits for an earlier Z of this till to reach the server. No
    /// budget spent; woken when a Z lands.
    WaitingForEarlierZ {
        reason: String,
    },
    /// Ω3: a Z waits for the money, shift and drawer rows of its window
    /// (created at or before its cutoff) to reach the server or be set aside.
    /// No budget spent; woken when the last of them lands.
    WaitingForWindowMoney {
        reason: String,
    },
    Failed {
        reason: String,
    },
    ManualResolution {
        reason_code: String,
    },
    /// The row cannot be sent and retrying will not change that: it parks as
    /// a conflict with this reason, for a manager to see and resolve.
    Conflict {
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct RequestSpec {
    endpoint: String,
    method: Method,
    body: Option<String>,
    terminal_id: String,
}

const STALE_ORDER_UPDATE_PARENT_WAIT_REASON: &str =
    "Stale order update replay: local parent order missing";
const SUPERSEDED_ORDER_UPDATE_REASON: &str =
    "Order status update superseded by a locally synced newer status";
const SUPERSEDED_ORDER_STATUS_REBASE_REASON: &str = "superseded_status_rebase";

// ---------------------------------------------------------------------------
// Schema initialization
// ---------------------------------------------------------------------------

/// Create the `parity_sync_queue` and `conflict_audit_log` tables if they do
/// not already exist. Called during database migration.
pub fn create_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS parity_sync_queue (
            id              TEXT PRIMARY KEY,
            table_name      TEXT NOT NULL,
            record_id       TEXT NOT NULL,
            operation       TEXT NOT NULL CHECK (operation IN ('INSERT', 'UPDATE', 'DELETE')),
            data            TEXT NOT NULL,
            organization_id TEXT NOT NULL,
            created_at      TEXT NOT NULL DEFAULT (datetime('now')),
            attempts        INTEGER NOT NULL DEFAULT 0,
            last_attempt    TEXT,
            error_message   TEXT,
            next_retry_at   TEXT,
            retry_delay_ms  INTEGER NOT NULL DEFAULT 1000,
            priority        INTEGER NOT NULL DEFAULT 0,
            module_type     TEXT NOT NULL DEFAULT 'orders',
            conflict_strategy TEXT NOT NULL DEFAULT 'server-wins',
            version         INTEGER NOT NULL DEFAULT 1,
            -- Task 9C: native repair commands and attachments share one
            -- ordered aggregate stream. Generic parity rows remain NULL.
            repair_aggregate_id TEXT,
            -- Wave 10 H8: per-claim generation counter. Incremented on
            -- every claim (`dequeue`) and on every stale-reclaim
            -- (`recover_stale_processing_items`). `mark_success` only
            -- accepts a caller's success-mark when the generation matches
            -- the row's current generation — preventing a late ack from a
            -- worker whose lease expired from polluting a fresh in-flight
            -- claim. See `project_w10_h8_claim_generation_deferred.md`.
            claim_generation INTEGER NOT NULL DEFAULT 0,
            status          TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'processing', 'failed', 'conflict', 'superseded'))
        );

        CREATE INDEX IF NOT EXISTS idx_parity_sq_priority_created
            ON parity_sync_queue (priority DESC, created_at ASC);

        CREATE INDEX IF NOT EXISTS idx_parity_sq_next_retry
            ON parity_sync_queue (next_retry_at ASC)
            WHERE next_retry_at IS NOT NULL;

        CREATE INDEX IF NOT EXISTS idx_parity_sq_org
            ON parity_sync_queue (organization_id);

        CREATE INDEX IF NOT EXISTS idx_parity_sq_table_record
            ON parity_sync_queue (table_name, record_id, created_at);

        CREATE TABLE IF NOT EXISTS conflict_audit_log (
            id                    TEXT PRIMARY KEY,
            operation_type        TEXT NOT NULL,
            entity_id             TEXT NOT NULL,
            entity_type           TEXT NOT NULL,
            local_version         INTEGER NOT NULL,
            server_version        INTEGER NOT NULL,
            timestamp             TEXT NOT NULL DEFAULT (datetime('now')),
            discarded_payload     TEXT NOT NULL,
            resolution            TEXT NOT NULL,
            is_monetary           INTEGER NOT NULL DEFAULT 0,
            reviewed_by_operator  INTEGER NOT NULL DEFAULT 0
        );

        -- Migration v104 owns these; kept here too because every claim and
        -- retry reads them, and a queue database exists before its first
        -- full migration run (tests and bootstrap).
        CREATE TABLE IF NOT EXISTS parity_sync_set_aside (
            queue_id TEXT PRIMARY KEY,
            table_name TEXT NOT NULL,
            record_id TEXT NOT NULL,
            z_report_id TEXT,
            reason_code TEXT NOT NULL,
            server_message TEXT,
            set_aside_by_staff_id TEXT NOT NULL,
            set_aside_at TEXT NOT NULL,
            organization_id TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_parity_sync_set_aside_record
            ON parity_sync_set_aside(table_name, record_id);
        CREATE TABLE IF NOT EXISTS sync_retry_schedule_audit_v1(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            queue_id TEXT NOT NULL,
            organization_id TEXT NOT NULL,
            before_json TEXT NOT NULL,
            outcome TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sync_retry_schedule_audit_queue
            ON sync_retry_schedule_audit_v1(queue_id);
        ",
    )
    .map_err(|e| format!("sync_queue create_tables: {e}"))?;

    conn.execute_batch(crate::order_state::REFUSED_STATUS_INDEX_SQL)
        .map_err(|e| format!("refused order index: {e}"))?;
    info!("Parity sync queue tables initialized");
    Ok(())
}

// ---------------------------------------------------------------------------
// Queue operations
// ---------------------------------------------------------------------------

/// The parity queue indexed by table and record (migration v98, and the
/// newest schema in `create_tables`): a record's own queued rows (a payment's
/// latest row, an order's queued create or updates) are a key lookup instead
/// of a scan of the whole queue.
pub(crate) const PARITY_QUEUE_TABLE_RECORD_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_parity_sq_table_record
         ON parity_sync_queue (table_name, record_id, created_at);";

/// The queue rows [`quarantine_reserved_repair_lookalikes`] parks (migration
/// v107). Its WHERE clause is [`reserved_repair_lookalike_predicate`]'s, term
/// for term: SQLite uses a partial index only when the query repeats its
/// terms. The quarantine runs on every enqueue and used to scan the whole
/// queue, 11 ms at 5,000 rows (02/11/2026); it now reads this index, which
/// is empty on a healthy till.
pub(crate) const PARITY_QUEUE_REPAIR_LOOKALIKE_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_parity_sync_queue_repair_lookalike
         ON parity_sync_queue (status)
      WHERE ((lower(trim(COALESCE(module_type, ''), char(9,10,11,12,13,32,133,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288))) = 'repairs'
              OR lower(trim(COALESCE(table_name, ''), char(9,10,11,12,13,32,133,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288))) IN ('repairs', 'repair_attachments'))
             AND NOT (COALESCE(module_type, '') = 'repairs' AND table_name IN ('repairs', 'repair_attachments')));";

/// The local repair-settlement orders (migration v107), for the
/// once-per-statement guard of [`semantic_repair_financial_queue_owner_predicate`].
/// Its WHERE clause is that guard's term.
pub(crate) const ORDERS_REPAIR_SETTLEMENT_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_orders_repair_settlement
         ON orders (id)
      WHERE lower(trim(COALESCE(order_context, ''), char(9,10,11,12,13,32,133,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288))) = 'repair_settlement';";

/// The capacity COUNT; its WHERE clause is the `idx_parity_sync_queue_active`
/// predicate, character for character.
const CAPACITY_USAGE_SQL: &str = "SELECT status, COUNT(*)
             FROM parity_sync_queue
             WHERE status IN ('pending', 'processing', 'conflict')
             GROUP BY status";

/// Count active rows split into replayable (`pending`/`processing`) and
/// `conflict` buckets.
///
/// Single pass whose WHERE clause matches the `idx_parity_sync_queue_active`
/// partial-index predicate (migrate_v50) exactly, keeping this O(active
/// rows). SQLite's partial-index implication check is syntactic, so a
/// narrower `IN ('pending', 'processing')` filter would NOT use the index
/// and would fall back to a full-table scan
/// (`capacity_count_rides_the_active_partial_index` pins the plan).
pub fn capacity_usage(conn: &Connection) -> Result<QueueCapacityUsage, String> {
    let mut stmt = conn
        .prepare(CAPACITY_USAGE_SQL)
        .map_err(|e| format!("sync_queue capacity prepare: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|e| format!("sync_queue capacity query: {e}"))?;

    let mut usage = QueueCapacityUsage {
        replayable: 0,
        conflicts: 0,
    };
    for row in rows {
        let (status, count) = row.map_err(|e| format!("sync_queue capacity row: {e}"))?;
        if status == "conflict" {
            usage.conflicts += count;
        } else {
            usage.replayable += count;
        }
    }

    Ok(usage)
}

/// Read-only wake predicate for the existing native background scheduler.
/// Pending work observes per-row backoff; abandoned processing work becomes
/// actionable only after the same lease used by stale-claim recovery.
pub(crate) fn has_actionable_internal_work(conn: &Connection) -> Result<bool, String> {
    let lease_modifier = format!("-{} seconds", PROCESSING_LEASE_SECS);
    let generic = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let reserved = semantic_reserved_repair_owner_predicate("parity_sync_queue");
    let actionable_owner = format!("({generic} OR {reserved})");
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let sql = format!(
        "SELECT EXISTS(
             SELECT 1
             FROM parity_sync_queue
             WHERE {actionable_owner} AND {not_set_aside}
               AND (
                    status = 'pending'
                    AND (
                        next_retry_at IS NULL
                        OR julianday(next_retry_at) <= julianday('now')
                    )
                OR (
                    status = 'processing'
                    AND julianday(COALESCE(last_attempt, created_at))
                        <= julianday('now', ?1)
                )
              )
         )"
    );
    conn.query_row(&sql, params![lease_modifier], |row| row.get(0))
        .map_err(|error| format!("sync_queue inspect actionable parity work: {error}"))
}

/// Returns a warning payload when either capacity dimension sits at or
/// above `CAPACITY_WARNING_PERCENT` of its ceiling, `None` while
/// comfortably below.
///
/// Called from the sync loop on every tick -- including offline ticks,
/// which is exactly when the backlog grows -- so the renderer hears about
/// backlog pressure well before `enqueue` starts rejecting.
pub fn capacity_warning(conn: &Connection) -> Result<Option<QueueCapacityWarning>, String> {
    let usage = capacity_usage(conn)?;
    let replayable_threshold = MAX_QUEUE_SIZE * CAPACITY_WARNING_PERCENT / 100;
    let conflict_threshold = MAX_CONFLICT_ROWS * CAPACITY_WARNING_PERCENT / 100;

    if usage.replayable < replayable_threshold && usage.conflicts < conflict_threshold {
        return Ok(None);
    }

    Ok(Some(QueueCapacityWarning {
        replayable: usage.replayable,
        max_replayable: MAX_QUEUE_SIZE,
        conflicts: usage.conflicts,
        max_conflicts: MAX_CONFLICT_ROWS,
        replayable_percent: usage.replayable * 100 / MAX_QUEUE_SIZE,
        conflict_percent: usage.conflicts * 100 / MAX_CONFLICT_ROWS,
    }))
}

/// The typed refusal of a write that would queue `rows` more replayable
/// rows, or `None` when they fit. Shared by `enqueue` and
/// `ensure_enqueue_capacity`, so every refusal reads the same.
fn queue_full_refusal(usage: &QueueCapacityUsage, rows: i64) -> Option<String> {
    if usage.conflicts >= MAX_CONFLICT_ROWS {
        return Some(format!(
            "{SYNC_QUEUE_CONFLICTS_FULL}: Sync queue conflict backlog is full ({}/{MAX_CONFLICT_ROWS}). \
             Resolve conflicted items before enqueuing more.",
            usage.conflicts
        ));
    }
    if usage.replayable.saturating_add(rows) > MAX_QUEUE_SIZE {
        return Some(format!(
            "{SYNC_QUEUE_FULL}: Sync queue is full ({}/{MAX_QUEUE_SIZE}). \
             Reconnect this terminal so the queue drains; \
             nothing already queued is lost.",
            usage.replayable
        ));
    }
    None
}

/// Fail closed BEFORE a local change whose sync rows would not fit: `rows`
/// is how many rows the change is about to queue.
///
/// A command that changes local state and then queues its sync row(s)
/// calls this first, under the same connection lock as its enqueues, so a
/// full queue refuses the change with the typed `SYNC_QUEUE_FULL` /
/// `SYNC_QUEUE_CONFLICTS_FULL` answer instead of applying it locally and
/// dropping the row the server would have heard (offline-week audit
/// 07/10/2026, blocker #3 part 2).
pub fn ensure_enqueue_capacity(conn: &Connection, rows: i64) -> Result<(), String> {
    let usage = capacity_usage(conn)?;
    match queue_full_refusal(&usage, rows.max(1)) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// Whether this input is a fiscal receipt row (`fiscal::dispatcher`), the
/// follow-up of an order the till already saved: it may use
/// `FISCAL_RECEIPT_RESERVE`.
fn is_fiscal_receipt_input(input: &EnqueueInput) -> bool {
    input.module_type.as_deref() == Some("fiscal") && input.table_name == "fiscal_submission"
}

/// Enqueue a new sync item. Returns the generated UUID.
///
/// Rejects (fail-closed, typed `SYNC_QUEUE_FULL` / `SYNC_QUEUE_CONFLICTS_FULL`)
/// if replayable rows have reached `MAX_QUEUE_SIZE` or conflict rows have
/// reached `MAX_CONFLICT_ROWS`. A fiscal receipt of an order already saved
/// is refused only past `MAX_QUEUE_SIZE + FISCAL_RECEIPT_RESERVE`.
pub fn enqueue(conn: &Connection, input: &EnqueueInput) -> Result<String, String> {
    in_own_transaction(conn, |conn| enqueue_with_scope(conn, input, None, false))
}

fn enqueue_with_scope(
    conn: &Connection,
    input: &EnqueueInput,
    queue_id: Option<&str>,
    sale: bool,
) -> Result<String, String> {
    if classify_repair_queue_ownership(input.module_type.as_deref(), &input.table_name)
        != RepairQueueOwnership::Generic
    {
        return Err(REPAIR_NATIVE_PRODUCER_REQUIRED.to_string());
    }

    // A rejected reserved input returns above without touching SQLite. For a
    // genuinely generic producer, recover historical poison before capacity
    // accounting so it cannot permanently consume replayable headroom.
    quarantine_reserved_repair_lookalikes(conn)?;

    // Only native sale writers may exceed the generic backlog ceiling.
    if !sale {
        let usage = capacity_usage(conn)?;

        if is_fiscal_receipt_input(input) {
            // The receipt of an order already saved: never refused at the cap,
            // only past its bounded reserve (see `FISCAL_RECEIPT_RESERVE`).
            if usage.replayable >= MAX_QUEUE_SIZE + FISCAL_RECEIPT_RESERVE
                && !conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1)",
                        [&input.record_id],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(|e| e.to_string())?
            {
                return Err(format!(
                    "{SYNC_QUEUE_FULL}: Sync queue is full ({}/{MAX_QUEUE_SIZE}) and its \
                 fiscal receipt reserve is used up.",
                    usage.replayable
                ));
            }
        } else if let Some(refusal) = queue_full_refusal(&usage, 1) {
            return Err(refusal);
        }
    }
    // Validate operation
    let op = input.operation.to_uppercase();
    if op != "INSERT" && op != "UPDATE" && op != "DELETE" {
        return Err(format!(
            "Invalid sync operation '{}'. Expected INSERT, UPDATE, or DELETE.",
            input.operation
        ));
    }

    let id = queue_id.map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
    let now = Utc::now().to_rfc3339();
    let priority = input.priority.unwrap_or(0);
    let module_type = input.module_type.as_deref().unwrap_or("orders");
    let conflict_strategy = input.conflict_strategy.as_deref().unwrap_or("server-wins");
    let version = input.version.unwrap_or(1);

    conn.execute(
        "INSERT INTO parity_sync_queue
            (id, table_name, record_id, operation, data, organization_id,
             created_at, attempts, retry_delay_ms, priority, module_type,
             conflict_strategy, version, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11, ?12, 'pending')",
        params![
            id,
            input.table_name,
            input.record_id,
            op,
            input.data,
            input.organization_id,
            now,
            DEFAULT_INITIAL_RETRY_DELAY_MS,
            priority,
            module_type,
            conflict_strategy,
            version,
        ],
    )
    .map_err(|e| format!("sync_queue enqueue: {e}"))?;
    crate::group_scope::record_queue_scope(conn, &id, &input.table_name, &input.organization_id)?;

    info!(
        id = %id,
        table = %input.table_name,
        record = %input.record_id,
        op = %op,
        org = %input.organization_id,
        "Enqueued sync item"
    );

    Ok(id)
}

/// Retain and exclusively claim a foreground table mutation before any HTTP
/// dispatch. Its existing parity outbox is also its restart/unknown-result journal.
pub(crate) fn retain_table_mutation(
    conn: &Connection,
    method: &str,
    path: &str,
    body: Option<&Value>,
    organization: &str,
    branch: &str,
    terminal: &str,
) -> Result<Option<SyncQueueItem>, String> {
    let parts: Vec<_> = path.split('/').collect();
    let (table_name, operation, session_id) = match parts.as_slice() {
        ["", "api", "pos", "table-sessions", session] if method == "PATCH" => {
            ("restaurant_table_sessions", "UPDATE", *session)
        }
        ["", "api", "pos", "table-sessions", session, "items", "transfer"] if method == "POST" => (
            "restaurant_table_session_item_transfers",
            "INSERT",
            *session,
        ),
        _ => return Ok(None),
    };
    if method == "PATCH"
        && !matches!(
            body.and_then(|body| body.get("action"))
                .and_then(Value::as_str),
            Some("set_guest_count" | "assign_waiter" | "move_table" | "merge_table" | "close")
        )
    {
        // Approved cancellations/settlements have their own native journal.
        // Never capture their approval material in the generic parity outbox.
        return Ok(None);
    }
    if body.is_some_and(|body| {
        body.as_object().is_some_and(|object| {
            object.keys().any(|key| {
                let key = key.to_ascii_lowercase();
                key.contains("pin")
                    || key.contains("approval")
                    || key.contains("token")
                    || key.contains("secret")
            })
        })
    }) {
        return Err("TABLE_MUTATION_SENSITIVE_BODY_REFUSED".into());
    }
    Uuid::parse_str(session_id).map_err(|_| "TABLE_MUTATION_SESSION_REQUIRED".to_string())?;
    if organization.is_empty() || branch.is_empty() || terminal.is_empty() {
        return Err("TABLE_MUTATION_TERMINAL_CONTEXT_REQUIRED".to_string());
    }
    let mut payload = body.cloned().ok_or("TABLE_MUTATION_BODY_REQUIRED")?;
    let event = payload
        .get("client_event_id")
        .and_then(Value::as_str)
        .filter(|event| !event.trim().is_empty())
        .ok_or("TABLE_MUTATION_EVENT_REQUIRED")?
        .to_string();
    let object = payload
        .as_object_mut()
        .ok_or("TABLE_MUTATION_BODY_REQUIRED")?;
    object.insert("organization_id".into(), Value::String(organization.into()));
    object.insert("branch_id".into(), Value::String(branch.into()));
    object.insert("terminal_id".into(), Value::String(terminal.into()));
    object.insert("organizationId".into(), Value::String(organization.into()));
    object.insert("branchId".into(), Value::String(branch.into()));
    object.insert("terminalId".into(), Value::String(terminal.into()));
    if operation == "INSERT" {
        object.insert("source_session_id".into(), Value::String(session_id.into()));
    }
    retry_transaction(conn, |conn| {
        quarantine_existing_refused_table_batches(conn)?;
        let mut statement = conn.prepare("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE organization_id=?1 AND record_id=?2 AND module_type='table_service' AND table_name IN ('restaurant_table_sessions','restaurant_table_session_item_transfers')")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![organization, session_id], map_internal_queue_item)
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        drop(statement);
        let mut original = None;
        for row in rows {
            let saved: Value =
                serde_json::from_str(&row.data).map_err(|error| error.to_string())?;
            if saved.get("client_event_id").and_then(Value::as_str) == Some(event.as_str()) {
                if saved != payload || row.table_name != table_name || row.operation != operation {
                    return Err("TABLE_MUTATION_ORIGINAL_CONFLICT".into());
                }
                if row.status == "processing" {
                    return Err(
                        "TABLE_MUTATION_RETAINED: Table action is still syncing. Retry the saved original in Sync Health."
                            .into(),
                    );
                }
                original = Some(row);
            } else {
                // A definite transactional 4xx refusal is retained for Health,
                // but does not prevent a newly corrected action. Unknown outcomes
                // (including exhausted network retries) must retain their identity.
                let refused =
                    table_mutation_terminal(conn, &row.id)? || legacy_refused_table_mutation(&row);
                let later_in_batch = saved
                    .get("client_batch_id")
                    .and_then(Value::as_str)
                    .is_some_and(|batch| {
                        Some(batch) == payload.get("client_batch_id").and_then(Value::as_str)
                    })
                    && saved["client_batch_index"]
                        .as_u64()
                        .zip(payload["client_batch_index"].as_u64())
                        .is_some_and(|(saved, current)| saved > current)
                    && row.status == "pending";
                if !refused && !later_in_batch {
                    return Err(
                        "TABLE_MUTATION_BLOCKED: Table action is still syncing. Retry the saved original in Sync Health."
                            .into(),
                    );
                }
            }
        }
        let id = match original {
            Some(row) => {
                refuse_terminal_table_retry(conn, &row.id)?;
                if !table_mutation_dispatch_ready(conn, &row.id)? {
                    return Err("TABLE_MUTATION_RETAINED: An earlier saved batch item must be acknowledged before this original can be sent.".into());
                }
                row.id
            }
            None => {
                require_table_mutation_targets_resolved(
                    conn,
                    organization,
                    session_id,
                    payload.get("target_table_id").and_then(Value::as_str),
                )?;
                enqueue(
                    conn,
                    &EnqueueInput {
                        table_name: table_name.into(),
                        record_id: session_id.into(),
                        operation: operation.into(),
                        data: payload.to_string(),
                        organization_id: organization.into(),
                        priority: Some(0),
                        module_type: Some("table_service".into()),
                        conflict_strategy: Some("server-wins".into()),
                        version: Some(1),
                    },
                )?
            }
        };
        conn.execute("UPDATE parity_sync_queue SET status='processing',last_attempt=?1,claim_generation=claim_generation+1 WHERE id=?2", params![Utc::now().to_rfc3339(), id])
            .map_err(|error| error.to_string())?;
        conn.query_row("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE id=?1", [id], map_internal_queue_item)
            .map(Some).map_err(|error| error.to_string())
    })
}

/// Drop the original only after its canonical answer is durably applied while
/// this foreground claimant still owns it. Mirror failure keeps the original.
pub(crate) fn acknowledge_table_mutation(
    conn: &Connection,
    item: &SyncQueueItem,
    response: &Value,
) -> Result<(), String> {
    with_live_generic_claim(conn, item, |conn| {
        apply_success(conn, item, Some(response))?;
        mark_success(conn, &item.id, item.claim_generation)
    })?
    .ok_or_else(|| {
        "Table action acknowledgement is still syncing; recover the saved original.".to_string()
    })
}

/// New collection must wait for the original transfer/lifecycle result. Already
/// moved money is saved through its existing receipt recovery owner instead.
pub(crate) fn require_table_mutations_resolved(
    conn: &Connection,
    organization: &str,
    session: &str,
) -> Result<(), String> {
    require_table_mutation_targets_resolved(conn, organization, session, None)
}

fn scoped_session_tables(
    conn: &Connection,
    organization: &str,
    branch: &str,
    session: &str,
) -> Result<Vec<String>, String> {
    let mut tables = Vec::new();
    let cached:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='table_session_snapshots_v1')",[],|row|row.get(0)).map_err(|error|error.to_string())?;
    if cached {
        let scope = crate::table_session_cache::current_scope(conn)?;
        if scope.organization == organization && scope.branch == branch {
            let raw:Option<String>=conn.query_row("SELECT snapshot_json FROM table_session_snapshots_v1 WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND owner_terminal_id=?4 AND session_id=?5",params![organization,branch,scope.terminal,scope.owner,session],|row|row.get(0)).optional().map_err(|error|error.to_string())?;
            if let Some(raw) = raw {
                let snapshot: Value = serde_json::from_str(&raw).map_err(|_| {
                    "TABLE_MUTATION_BLOCKED: Saved target check scope is unreadable"
                })?;
                if snapshot["id"].as_str() != Some(session)
                    || snapshot["organization_id"].as_str() != Some(organization)
                    || snapshot["branch_id"].as_str() != Some(branch)
                {
                    return Err("TABLE_MUTATION_BLOCKED: Saved target check scope changed".into());
                }
                for link in snapshot["tables"].as_array().into_iter().flatten() {
                    if link.get("released_at").is_none_or(Value::is_null) {
                        if let Some(table) = link["table_id"].as_str() {
                            tables.push(table.to_string());
                        }
                    }
                }
            }
        }
    }
    let mut statement=conn.prepare("SELECT table_id FROM orders WHERE organization_id=?1 AND branch_id=?2 AND table_session_id=?3 AND table_id IS NOT NULL").map_err(|error|error.to_string())?;
    let local = statement
        .query_map(params![organization, branch, session], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    tables.extend(local);
    Ok(tables)
}

fn require_table_mutation_targets_resolved(
    conn: &Connection,
    organization: &str,
    session: &str,
    requested_target: Option<&str>,
) -> Result<(), String> {
    let mut statement=conn.prepare(&format!("SELECT record_id,data FROM parity_sync_queue WHERE organization_id=?1 AND module_type='table_service' AND table_name IN ('restaurant_table_sessions','restaurant_table_session_item_transfers') AND {}",table_mutation_replayable_predicate("parity_sync_queue"))).map_err(|error|error.to_string())?;
    let rows = statement
        .query_map([organization], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    if rows.is_empty() {
        return Ok(());
    }
    let branch = crate::db::get_setting(conn, "terminal", "branch_id")
        .or_else(|| crate::storage::get_credential("branch_id"))
        .unwrap_or_default();
    let mut wanted = scoped_session_tables(conn, organization, &branch, session)?;
    if let Some(target) = requested_target {
        wanted.push(target.to_string());
    }
    for (source, raw) in rows {
        let payload: Value = serde_json::from_str(&raw)
            .map_err(|_| "TABLE_MUTATION_BLOCKED: Saved original scope is unreadable")?;
        let saved_branch = payload
            .get("branch_id")
            .or_else(|| payload.get("branchId"))
            .and_then(Value::as_str);
        if saved_branch.is_some_and(|saved| !branch.is_empty() && saved != branch) {
            continue;
        }
        let target = payload["target_table_id"].as_str();
        if source == session
            || target.is_some_and(|target| {
                wanted.is_empty() || wanted.iter().any(|table| table == target)
            })
        {
            return Err("TABLE_MUTATION_BLOCKED: Table action is still syncing. Resolve the saved source/target original in Sync Health before another table mutation or payment.".into());
        }
    }
    Ok(())
}

pub(crate) fn fail_table_mutation(
    conn: &Connection,
    item: &SyncQueueItem,
    reason: &str,
    first_dispatch_refused: bool,
) -> Result<usize, String> {
    retry_transaction(conn, |conn| {
        let failure = mark_failure_in_transaction(conn, &item.id, reason, item.claim_generation)?;
        if !failure.applied {
            return Ok(0);
        }
        if item.claim_generation == 1 && item.attempts == 0 && first_dispatch_refused {
            conn.execute("UPDATE parity_sync_queue SET status='failed',next_retry_at=NULL WHERE id=?1 AND claim_generation=?2", params![item.id,item.claim_generation]).map_err(|error|error.to_string())?;
            return quarantine_table_batch_after_refusal(conn, item);
        }
        Ok(0)
    })
}

fn record_table_terminal_outcome(
    conn: &Connection,
    item: &SyncQueueItem,
    resolution: &str,
) -> Result<(), String> {
    conn.execute("INSERT OR IGNORE INTO conflict_audit_log(id,operation_type,entity_id,entity_type,local_version,server_version,timestamp,discarded_payload,resolution,is_monetary,reviewed_by_operator) VALUES(?1,?2,?3,'table_batch_original',?4,?4,?5,?6,?7,0,0)",params![format!("table-mutation-terminal:{}",item.id),item.operation,item.id,item.version,Utc::now().to_rfc3339(),item.data,resolution]).map_err(|error|error.to_string())?;
    Ok(())
}

/// Refused head and each provably unattempted suffix stay durable for review.
/// A suffix with any claim/attempt is ambiguous and is never discarded here.
fn quarantine_table_batch_after_refusal(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<usize, String> {
    record_table_terminal_outcome(conn, item, "TABLE_MUTATION_FIRST_DISPATCH_REFUSED")?;
    let payload: Value = serde_json::from_str(&item.data).map_err(|error| error.to_string())?;
    let (Some(batch), Some(index)) = (
        payload["client_batch_id"].as_str(),
        payload["client_batch_index"].as_u64(),
    ) else {
        return Ok(0);
    };
    let mut statement=conn.prepare("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE organization_id=?1 AND record_id=?2 AND module_type='table_service' AND table_name='restaurant_table_session_item_transfers' AND status='pending' AND attempts=0 AND last_attempt IS NULL AND claim_generation=0 AND json_extract(CASE WHEN json_valid(data) THEN data END,'$.client_batch_id')=?3 AND json_extract(CASE WHEN json_valid(data) THEN data END,'$.client_batch_index')>?4").map_err(|error|error.to_string())?;
    let rows = statement
        .query_map(
            params![item.organization_id, item.record_id, batch, index],
            map_internal_queue_item,
        )
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    let mut count = 0;
    for suffix in rows {
        let saved: Value = serde_json::from_str(&suffix.data).map_err(|error| error.to_string())?;
        if saved.get("branch_id").or_else(|| saved.get("branchId"))
            != payload.get("branch_id").or_else(|| payload.get("branchId"))
            || saved.get("terminal_id").or_else(|| saved.get("terminalId"))
                != payload
                    .get("terminal_id")
                    .or_else(|| payload.get("terminalId"))
        {
            continue;
        }
        record_table_terminal_outcome(conn, &suffix, "TABLE_MUTATION_BATCH_SUFFIX_QUARANTINED")?;
        count+=conn.execute("UPDATE parity_sync_queue SET status='conflict',next_retry_at=NULL,error_message='TABLE_MUTATION_BATCH_SUFFIX_QUARANTINED: Earlier batch item was refused; this original was never sent.',claim_generation=claim_generation+1 WHERE id=?1 AND organization_id=?2 AND status='pending' AND attempts=0 AND last_attempt IS NULL AND claim_generation=0",params![suffix.id,suffix.organization_id]).map_err(|error|error.to_string())?;
    }
    Ok(count)
}

/// Upgrade old first-refusal rows before a scheduler/manual retry can see their
/// suffixes. Bodies, ids, revisions, attempts and ambiguous originals are kept.
fn quarantine_existing_refused_table_batches(conn: &Connection) -> Result<usize, String> {
    let mut statement=conn.prepare(&format!("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE module_type='table_service' AND table_name IN ('restaurant_table_sessions','restaurant_table_session_item_transfers') AND {}",table_mutation_legacy_refused_predicate("parity_sync_queue"))).map_err(|error|error.to_string())?;
    let rows = statement
        .query_map([], map_internal_queue_item)
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    rows.iter().try_fold(0, |count, item| {
        quarantine_table_batch_after_refusal(conn, item).map(|added| count + added)
    })
}

pub(crate) fn table_mutation_is_unresolved(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<bool, String> {
    conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND organization_id=?2 AND data=?3 AND {})",table_mutation_replayable_predicate("parity_sync_queue")),params![item.id,item.organization_id,item.data],|row|row.get(0)).map_err(|error|error.to_string())
}

pub(crate) fn table_mutation_was_refused(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<bool, String> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM conflict_audit_log WHERE id='table-mutation-terminal:' || ?1 AND resolution='TABLE_MUTATION_FIRST_DISPATCH_REFUSED' AND discarded_payload=?2)",params![item.id,item.data],|row|row.get(0)).map_err(|error|error.to_string())
}

/// Native-only repair producer seam. The queue primary key is the command's
/// canonical operation id so retries cannot mint a second server operation.
/// Callers are expected to invoke this inside the same SQLite transaction as
/// the optimistic repair cache/alias mutation; any INSERT failure therefore
/// rolls the whole producer transaction back.
pub(crate) fn enqueue_repair_with_fixed_id(
    conn: &Connection,
    operation_id: &str,
    repair_aggregate_id: &str,
    input: &EnqueueInput,
) -> Result<String, String> {
    let canonical_id = Uuid::parse_str(operation_id)
        .map_err(|_| "REPAIR_OPERATION_ID_INVALID".to_string())?
        .to_string();
    if canonical_id != operation_id {
        return Err("REPAIR_OPERATION_ID_INVALID".to_string());
    }
    let canonical_org = Uuid::parse_str(input.organization_id.as_str())
        .map_err(|_| "REPAIR_QUEUE_ENVELOPE_INVALID".to_string())?
        .to_string();
    let canonical_record = Uuid::parse_str(input.record_id.as_str())
        .map_err(|_| "REPAIR_QUEUE_ENVELOPE_INVALID".to_string())?
        .to_string();
    let canonical_aggregate = Uuid::parse_str(repair_aggregate_id)
        .map_err(|_| "REPAIR_QUEUE_AGGREGATE_BINDING_INVALID".to_string())?
        .to_string();
    if canonical_aggregate != repair_aggregate_id
        || (input.table_name == "repairs" && input.record_id != repair_aggregate_id)
    {
        return Err("REPAIR_QUEUE_AGGREGATE_BINDING_INVALID".to_string());
    }
    if classify_repair_queue_ownership(input.module_type.as_deref(), &input.table_name)
        != RepairQueueOwnership::TrustedCanonical
        || input.conflict_strategy.as_deref() != Some("manual")
        || input.operation != "INSERT"
        || canonical_org != input.organization_id
        || canonical_record != input.record_id
    {
        return Err("REPAIR_QUEUE_ENVELOPE_INVALID".to_string());
    }
    if input.table_name == "repair_attachments" {
        let (candidate_count, binding_count) = conn
            .query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN repair_id = ?5 THEN 1 ELSE 0 END), 0)
                   FROM repair_attachment_staging
                  WHERE organization_id = ?1
                    AND attachment_id = ?2
                    AND operation_id = ?3
                    AND queue_id = ?3
                    AND expected_version = ?4",
                params![
                    input.organization_id,
                    input.record_id,
                    operation_id,
                    input.version.unwrap_or(0),
                    repair_aggregate_id,
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|_| "REPAIR_QUEUE_AGGREGATE_BINDING_INVALID".to_string())?;
        if candidate_count != 1 || binding_count != 1 {
            return Err("REPAIR_QUEUE_AGGREGATE_BINDING_INVALID".to_string());
        }
    }

    quarantine_reserved_repair_lookalikes(conn)?;

    let QueueCapacityUsage {
        replayable,
        conflicts,
    } = capacity_usage(conn)?;
    if conflicts >= MAX_CONFLICT_ROWS || replayable >= MAX_QUEUE_SIZE {
        return Err("REPAIR_QUEUE_CAPACITY_EXHAUSTED".to_string());
    }

    let version = input.version.unwrap_or(0);
    if !(0..=9_007_199_254_740_991).contains(&version) {
        return Err("REPAIR_QUEUE_VERSION_INVALID".to_string());
    }
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO parity_sync_queue
            (id, table_name, record_id, operation, data, organization_id,
             created_at, attempts, retry_delay_ms, priority, module_type,
             conflict_strategy, version, repair_aggregate_id, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, 'repairs',
                 'manual', ?10, ?11, 'pending')",
        params![
            operation_id,
            input.table_name,
            input.record_id,
            "INSERT",
            input.data,
            input.organization_id,
            now,
            DEFAULT_INITIAL_RETRY_DELAY_MS,
            input.priority.unwrap_or(0),
            version,
            repair_aggregate_id,
        ],
    )
    .map_err(|_| "REPAIR_QUEUE_INSERT_FAILED".to_string())?;

    Ok(operation_id.to_string())
}

fn string_field(payload: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = payload.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

fn infer_organization_id(conn: &Connection, payload: &Value) -> String {
    string_field(payload, &["organizationId", "organization_id"])
        .or_else(|| db::get_setting(conn, "terminal", "organization_id"))
        .or_else(|| storage::get_credential("organization_id"))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "pending-org".to_string())
}

fn resolve_runtime_context(conn: &Connection, payload: &Value) -> (String, String, String) {
    // Keyring-first after the inline payload: OS credential store is
    // authoritative; plaintext `local_settings` is backward-compat fallback.
    let terminal_id = string_field(payload, &["terminalId", "terminal_id"])
        .or_else(|| runtime_credential(conn, "terminal_id"))
        .unwrap_or_default();
    let branch_id = string_field(payload, &["branchId", "branch_id"])
        .or_else(|| runtime_credential(conn, "branch_id"))
        .unwrap_or_default();
    let organization_id = infer_organization_id(conn, payload);

    (terminal_id, branch_id, organization_id)
}

fn runtime_credential(conn: &Connection, key: &str) -> Option<String> {
    #[cfg(test)]
    if db::get_setting(conn, "terminal", "__ignore_keyring").as_deref() == Some("1") {
        return db::get_setting(conn, "terminal", key);
    }

    storage::get_credential(key).or_else(|| db::get_setting(conn, "terminal", key))
}

fn resolve_request_terminal_id(conn: &Connection, payload: &Value) -> Option<String> {
    let (terminal_id, _, _) = resolve_runtime_context(conn, payload);
    let trimmed = terminal_id.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn is_local_placeholder_id(record_id: &str) -> bool {
    let normalized = record_id.trim().to_ascii_lowercase();
    normalized == "local-new"
        || normalized.starts_with("local-")
        || normalized.starts_with("legacy:")
}

fn read_local_json_array_setting(conn: &Connection, key: &str) -> Vec<Value> {
    db::get_setting(conn, "local", key)
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|parsed| parsed.as_array().cloned())
        .unwrap_or_default()
}

fn write_local_json_array_setting(
    conn: &Connection,
    key: &str,
    values: &[Value],
) -> Result<(), String> {
    db::set_setting(
        conn,
        "local",
        key,
        &Value::Array(values.to_vec()).to_string(),
    )
}

fn customer_address_coordinates(value: &Value) -> Option<(f64, f64)> {
    let lat = nested_value(value, &["coordinates", "lat"])
        .and_then(number_from_value)
        .or_else(|| value.get("latitude").and_then(number_from_value));
    let lng = nested_value(value, &["coordinates", "lng"])
        .and_then(number_from_value)
        .or_else(|| value.get("longitude").and_then(number_from_value));

    match (lat, lng) {
        (Some(lat), Some(lng)) => Some((lat, lng)),
        _ => None,
    }
}

fn same_customer_address_coordinates(left: &Value, right: &Value) -> bool {
    match (
        customer_address_coordinates(left),
        customer_address_coordinates(right),
    ) {
        (Some((left_lat, left_lng)), Some((right_lat, right_lng))) => {
            (left_lat - right_lat).abs() < 0.000_001 && (left_lng - right_lng).abs() < 0.000_001
        }
        _ => false,
    }
}

fn customer_address_cache_matches_payload(candidate: &Value, payload: &Value) -> bool {
    if same_customer_address_coordinates(candidate, payload) {
        return true;
    }

    let candidate_street = string_field(candidate, &["street_address", "street", "address"])
        .map(|value| value.to_ascii_lowercase());
    let payload_street = string_field(payload, &["street_address", "street", "address"])
        .map(|value| value.to_ascii_lowercase());

    if let (Some(candidate_street), Some(payload_street)) = (candidate_street, payload_street) {
        if candidate_street == payload_street {
            return true;
        }
    }

    let candidate_formatted =
        string_field(candidate, &["formatted_address"]).map(|value| value.to_ascii_lowercase());
    let payload_formatted =
        string_field(payload, &["formatted_address"]).map(|value| value.to_ascii_lowercase());

    matches!(
        (candidate_formatted, payload_formatted),
        (Some(candidate_formatted), Some(payload_formatted)) if candidate_formatted == payload_formatted
    )
}

fn find_cached_customer_address(
    conn: &Connection,
    customer_id: &str,
    address_id: &str,
    payload: &Value,
) -> Option<Value> {
    let cache = read_local_json_array_setting(conn, "customer_cache_v1");

    cache
        .into_iter()
        .find(|customer| {
            string_field(customer, &["id", "customerId"])
                .is_some_and(|candidate| candidate == customer_id)
        })
        .and_then(|customer| customer.get("addresses").and_then(Value::as_array).cloned())
        .and_then(|addresses| {
            addresses
                .iter()
                .find(|address| {
                    string_field(address, &["id", "addressId"])
                        .is_some_and(|candidate| candidate == address_id)
                })
                .cloned()
                .or_else(|| {
                    if is_local_placeholder_id(address_id) {
                        addresses
                            .iter()
                            .find(|address| {
                                customer_address_cache_matches_payload(address, payload)
                            })
                            .cloned()
                    } else {
                        None
                    }
                })
        })
}

fn merge_customer_address_payload_from_cache(
    conn: &Connection,
    customer_id: &str,
    address_id: &str,
    payload: &Value,
) -> Value {
    let Some(cached_address) = find_cached_customer_address(conn, customer_id, address_id, payload)
    else {
        return payload.clone();
    };

    let mut merged = cached_address.as_object().cloned().unwrap_or_default();
    if let Some(payload_object) = payload.as_object() {
        let point_keys = ["coordinates", "latitude", "longitude"];
        if point_keys
            .iter()
            .any(|key| payload_object.contains_key(*key))
        {
            // Materializing a local address still needs its cached street, but
            // an explicit point/clear must not inherit another representation
            // of the old point or its provider proof. A one-axis edit may keep
            // the other cached axis, just as the canonical PATCH does.
            merged.remove("coordinates");
            if payload_object.contains_key("coordinates")
                || (payload_object.contains_key("latitude")
                    && payload_object.contains_key("longitude"))
            {
                merged.remove("latitude");
                merged.remove("longitude");
            }
            for key in [
                "place_id",
                "google_place_id",
                "formatted_address",
                "resolved_street_number",
                "address_fingerprint",
            ] {
                merged.remove(key);
            }
        }
        for (key, value) in payload_object {
            if !value.is_null() || point_keys.contains(&key.as_str()) {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    merged.insert(
        "customer_id".to_string(),
        Value::String(customer_id.to_string()),
    );

    Value::Object(merged)
}

fn load_recent_order_address_fallback(conn: &Connection, customer_id: &str) -> Option<Value> {
    conn.query_row(
        "SELECT
             delivery_address,
             delivery_city,
             delivery_postal_code,
             delivery_floor,
             delivery_notes,
             name_on_ringer
         FROM orders
         WHERE customer_id = ?1
           AND COALESCE(TRIM(delivery_address), '') != ''
         ORDER BY COALESCE(updated_at, created_at, '') DESC
         LIMIT 1",
        params![customer_id],
        |row| {
            let street_address: Option<String> = row.get(0)?;
            let city: Option<String> = row.get(1)?;
            let postal_code: Option<String> = row.get(2)?;
            let floor_number: Option<String> = row.get(3)?;
            let notes: Option<String> = row.get(4)?;
            let name_on_ringer: Option<String> = row.get(5)?;

            Ok(serde_json::json!({
                "street_address": street_address.clone(),
                "street": street_address,
                "city": city,
                "postal_code": postal_code,
                "floor_number": floor_number,
                "notes": notes,
                "delivery_notes": notes,
                "name_on_ringer": name_on_ringer,
            }))
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn merge_customer_address_payload_for_recreate(
    conn: &Connection,
    customer_id: &str,
    address_id: &str,
    payload: &Value,
) -> Value {
    let merged = merge_customer_address_payload_from_cache(conn, customer_id, address_id, payload);
    if has_customer_address_street(&merged) {
        return merged;
    }

    let Some(order_fallback) = load_recent_order_address_fallback(conn, customer_id) else {
        return merged;
    };

    let mut hydrated = order_fallback.as_object().cloned().unwrap_or_default();
    if let Some(merged_object) = merged.as_object() {
        for (key, value) in merged_object {
            if !value.is_null() {
                hydrated.insert(key.clone(), value.clone());
            }
        }
    }
    hydrated.insert(
        "customer_id".to_string(),
        Value::String(customer_id.to_string()),
    );

    Value::Object(hydrated)
}

fn has_customer_address_street(payload: &Value) -> bool {
    string_field(payload, &["street_address", "street", "address"]).is_some()
}

fn normalize_customer_address_for_cache(mut address: Value) -> Value {
    let now = Utc::now().to_rfc3339();
    let street = string_field(&address, &["street_address", "street", "address"]);
    let notes = address
        .get("notes")
        .cloned()
        .or_else(|| address.get("delivery_notes").cloned())
        .unwrap_or(Value::Null);
    let coordinates = customer_address_coordinates(&address);

    if let Some(obj) = address.as_object_mut() {
        if let Some(street) = street.clone() {
            obj.entry("street_address".to_string())
                .or_insert_with(|| Value::String(street.clone()));
            obj.entry("street".to_string())
                .or_insert_with(|| Value::String(street));
        }

        obj.insert("notes".to_string(), notes.clone());
        obj.insert("delivery_notes".to_string(), notes);

        if !obj.contains_key("createdAt") {
            let created_at = obj
                .get("created_at")
                .cloned()
                .unwrap_or_else(|| Value::String(now.clone()));
            obj.insert("createdAt".to_string(), created_at);
        }
        if !obj.contains_key("updatedAt") {
            let updated_at = obj
                .get("updated_at")
                .cloned()
                .unwrap_or_else(|| Value::String(now.clone()));
            obj.insert("updatedAt".to_string(), updated_at);
        }
        if !obj.contains_key("version") {
            obj.insert("version".to_string(), Value::from(1));
        }
        if let Some((lat, lng)) = coordinates {
            obj.entry("latitude".to_string())
                .or_insert(Value::from(lat));
            obj.entry("longitude".to_string())
                .or_insert(Value::from(lng));
            obj.entry("coordinates".to_string())
                .or_insert_with(|| serde_json::json!({ "lat": lat, "lng": lng }));
        }
    }

    address
}

fn find_cached_customer_address_index(
    addresses: &[Value],
    item_record_id: &str,
    remote_id: Option<&str>,
    payload: &Value,
) -> Option<usize> {
    if let Some(remote_id) = remote_id {
        if let Some(index) = addresses.iter().position(|address| {
            string_field(address, &["id", "addressId"])
                .is_some_and(|candidate| candidate == remote_id)
        }) {
            return Some(index);
        }
    }

    if let Some(index) = addresses.iter().position(|address| {
        string_field(address, &["id", "addressId"])
            .is_some_and(|candidate| candidate == item_record_id)
    }) {
        return Some(index);
    }

    if is_local_placeholder_id(item_record_id) {
        return addresses
            .iter()
            .position(|address| customer_address_cache_matches_payload(address, payload));
    }

    None
}

fn update_customer_address_cache_after_sync(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> Result<(), String> {
    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    let response_address = response.and_then(|value| {
        value
            .get("address")
            .cloned()
            .or_else(|| value.get("data").cloned())
    });
    let customer_id = response_address
        .as_ref()
        .and_then(|address| string_field(address, &["customer_id", "customerId"]))
        .or_else(|| extract_customer_id_from_sync_payload(item));

    let Some(customer_id) = customer_id else {
        return Ok(());
    };

    let mut customers = read_local_json_array_setting(conn, "customer_cache_v1");
    let Some(customer) = customers.iter_mut().find(|entry| {
        string_field(entry, &["id", "customerId"]).is_some_and(|candidate| candidate == customer_id)
    }) else {
        return Ok(());
    };

    let Some(customer_object) = customer.as_object_mut() else {
        return Ok(());
    };

    let addresses_value = customer_object
        .entry("addresses".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(addresses) = addresses_value.as_array_mut() else {
        return Ok(());
    };

    if item.operation == "DELETE" {
        addresses.retain(|address| {
            find_cached_customer_address_index(
                std::slice::from_ref(address),
                item.record_id.as_str(),
                None,
                &payload,
            )
            .is_none()
        });
    } else if let Some(response_address) = response_address {
        let normalized_address = normalize_customer_address_for_cache(response_address);
        let remote_id = string_field(&normalized_address, &["id", "addressId"]);
        if let Some(index) = find_cached_customer_address_index(
            addresses,
            item.record_id.as_str(),
            remote_id.as_deref(),
            &payload,
        ) {
            addresses[index] = normalized_address;
        } else {
            addresses.push(normalized_address);
        }
    }

    customer_object.insert(
        "updatedAt".to_string(),
        Value::String(Utc::now().to_rfc3339()),
    );

    write_local_json_array_setting(conn, "customer_cache_v1", &customers)
}

fn nested_value<'a>(payload: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = payload;
    for key in path {
        current = current.get(*key)?;
    }
    Some(current)
}

fn string_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn number_from_value(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|candidate| candidate as f64))
        .or_else(|| value.as_u64().map(|candidate| candidate as f64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|candidate| candidate.trim().parse::<f64>().ok())
        })
}

fn integer_from_value(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_u64()
                .and_then(|candidate| i64::try_from(candidate).ok())
        })
        .or_else(|| {
            value
                .as_str()
                .and_then(|candidate| candidate.trim().parse::<i64>().ok())
        })
        .or_else(|| number_from_value(value).map(|candidate| candidate.round() as i64))
}

fn bool_from_value(value: &Value) -> Option<bool> {
    value
        .as_bool()
        .or_else(|| {
            value.as_i64().and_then(|candidate| match candidate {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            })
        })
        .or_else(|| {
            value.as_str().and_then(|candidate| {
                let normalized = candidate.trim().to_ascii_lowercase();
                match normalized.as_str() {
                    "true" | "1" | "yes" | "on" => Some(true),
                    "false" | "0" | "no" | "off" => Some(false),
                    _ => None,
                }
            })
        })
}

fn jsonish_value(value: &Value) -> Value {
    if let Some(raw) = value.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            return parsed;
        }
    }
    value.clone()
}

fn string_field_from_sources(sources: &[&Value], keys: &[&str]) -> Option<String> {
    for source in sources {
        for key in keys {
            if let Some(value) = source.get(*key).and_then(string_from_value) {
                return Some(value);
            }
        }
    }
    None
}

fn nested_string_field_from_sources(sources: &[&Value], paths: &[&[&str]]) -> Option<String> {
    for source in sources {
        for path in paths {
            if let Some(value) = nested_value(source, path).and_then(string_from_value) {
                return Some(value);
            }
        }
    }
    None
}

fn number_field_from_sources(sources: &[&Value], keys: &[&str]) -> Option<f64> {
    for source in sources {
        for key in keys {
            if let Some(value) = source.get(*key).and_then(number_from_value) {
                return Some(value);
            }
        }
    }
    None
}

fn integer_field_from_sources(sources: &[&Value], keys: &[&str]) -> Option<i64> {
    for source in sources {
        for key in keys {
            if let Some(value) = source.get(*key).and_then(integer_from_value) {
                return Some(value);
            }
        }
    }
    None
}

fn bool_field_from_sources(sources: &[&Value], keys: &[&str]) -> Option<bool> {
    for source in sources {
        for key in keys {
            if let Some(value) = source.get(*key).and_then(bool_from_value) {
                return Some(value);
            }
        }
    }
    None
}

fn json_field_from_sources(sources: &[&Value], keys: &[&str]) -> Option<Value> {
    for source in sources {
        for key in keys {
            if let Some(value) = source.get(*key) {
                if !value.is_null() {
                    return Some(jsonish_value(value));
                }
            }
        }
    }
    None
}

fn parse_json_array(value: &Value) -> Vec<Value> {
    match jsonish_value(value) {
        Value::Array(values) => values,
        _ => Vec::new(),
    }
}

fn normalize_order_type_for_insert(raw_type: Option<&str>) -> String {
    match raw_type
        .map(|candidate| candidate.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "pickup".to_string())
        .as_str()
    {
        "dine-in" | "dine_in" | "dinein" => "dine-in".to_string(),
        "delivery" => "delivery".to_string(),
        "drive-through" | "drive_through" | "drivethrough" => "drive-through".to_string(),
        "takeaway" => "takeaway".to_string(),
        "take-away" | "take_away" | "takeout" | "pickup" => "pickup".to_string(),
        // «Υπηρεσίες» (founder 29/11/2026): a sale of services keeps its own type.
        "service" => "service".to_string(),
        _ => "pickup".to_string(),
    }
}

/// Does this terminal's own ledger back a claim of money for the order? `paid`
/// needs completed rows covering the total, `partially_paid` some money; a
/// zero total (a comp) needs none. Unreadable counts as unbacked.
fn local_ledger_backs_payment_claim(conn: &Connection, order_id: &str, claim: &str) -> bool {
    match claim {
        "paid" | "partially_paid" => {
            crate::payments::ledger_backs_claimed_status(conn, order_id, claim).unwrap_or(false)
        }
        _ => true,
    }
}

/// Does the money the SERVER already holds for the order back this claim?
/// `paid` needs the server-held completed rows (net of refunds) to cover the
/// total, `partially_paid` some of them; a zero total or a room charge needs
/// none ([`crate::payments::server_ledger_backs_claimed_status`]). Unreadable
/// counts as unbacked.
fn server_ledger_backs_payment_claim(conn: &Connection, order_id: &str, claim: &str) -> bool {
    match claim {
        "paid" | "partially_paid" => {
            crate::payments::server_ledger_backs_claimed_status(conn, order_id, claim)
                .unwrap_or(false)
        }
        _ => true,
    }
}

/// The payment label an order UPDATE carries to `PATCH /api/pos/orders`.
///
/// - The legacy `completed` label goes as `paid`, and the legacy `partial` as
///   `partially_paid`: the PATCH schema answers 400 to either, and the whole
///   edit would be refused with it. Both are money claims and pass the same
///   gate (Android parity: `paymentClaim.isMoneyClaimStatus`).
/// - A claim of money is sent only when the SERVER already holds the rows
///   that back it (founder's rule, 30/09/2026: the sequence is order →
///   payment → grid, and no order is registered as paid without its payment
///   record). This till's rows that are not sent yet do not count: the
///   payment waits for this update (parent first), and its own POST moves
///   the server's order. Leaving the field out keeps whatever the server
///   holds; sending `pending` instead would lower a paid order. Android
///   parity: `paymentClaim.paymentStatusForServerWrite`.
///
/// Also applied by the legacy `sync_queue` PATCH sender
/// (`sync::build_legacy_order_update_patch_body`), which forwarded the queued
/// claim unchecked.
pub(crate) fn settle_order_update_payment_claim(
    conn: &Connection,
    order_id: &str,
    body: &mut Map<String, Value>,
) {
    let Some(claim) = body
        .get("payment_status")
        .and_then(Value::as_str)
        .map(|status| status.trim().to_ascii_lowercase())
    else {
        return;
    };
    let claim = match claim.as_str() {
        "completed" => "paid".to_string(),
        "partial" => "partially_paid".to_string(),
        _ => claim,
    };
    if server_ledger_backs_payment_claim(conn, order_id, &claim) {
        body.insert("payment_status".to_string(), Value::String(claim));
    } else {
        body.remove("payment_status");
    }
}

fn normalize_payment_status_for_insert(raw_status: Option<&str>) -> String {
    match raw_status
        .map(|candidate| candidate.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "pending".to_string())
        .as_str()
    {
        "completed" | "paid" => "paid".to_string(),
        // Shared rule R3 (round 3): the legacy `partial` is sent as
        // `partially_paid`, and passes the same claim gate below.
        "partially_paid" | "partial" => "partially_paid".to_string(),
        "refunded" => "refunded".to_string(),
        "failed" => "failed".to_string(),
        _ => "pending".to_string(),
    }
}

fn normalize_payment_method_for_insert(raw_method: Option<&str>) -> String {
    match raw_method
        .map(|candidate| candidate.trim().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "" | "pending" => "cash".to_string(),
        "cash" => "cash".to_string(),
        "card" => "card".to_string(),
        "digital_wallet" | "digital-wallet" | "wallet" => "digital_wallet".to_string(),
        // Module audit 2026-09-16: an offline order tendered with a gift card replayed as
        // "other"; the update normalizer below already knew the method.
        "gift_card" | "gift-card" => "gift_card".to_string(),
        _ => "other".to_string(),
    }
}

fn normalize_payment_method_for_update(raw_method: Option<&str>) -> Option<String> {
    match raw_method
        .map(|candidate| candidate.trim().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "" | "pending" => None,
        "cash" => Some("cash".to_string()),
        "card" => Some("card".to_string()),
        "digital_wallet" | "digital-wallet" | "wallet" => Some("digital_wallet".to_string()),
        "gift_card" | "gift-card" => Some("gift_card".to_string()),
        "other" => Some("other".to_string()),
        _ => Some("other".to_string()),
    }
}

fn customization_key(value: &Value, index: usize) -> String {
    string_from_value(&value["customizationId"])
        .or_else(|| string_from_value(&value["optionId"]))
        .or_else(|| string_from_value(&value["name"]))
        .or_else(|| nested_value(value, &["ingredient", "id"]).and_then(string_from_value))
        .or_else(|| nested_value(value, &["ingredient", "name"]).and_then(string_from_value))
        .unwrap_or_else(|| format!("item-{index}"))
}

fn normalize_customizations_for_insert(value: Option<&Value>) -> Value {
    let Some(value) = value else {
        return Value::Null;
    };

    match jsonish_value(value) {
        Value::Null => Value::Null,
        Value::Object(object) => Value::Object(object),
        Value::Array(items) => {
            let mut normalized = Map::new();
            for (index, item) in items.into_iter().enumerate() {
                normalized.insert(customization_key(&item, index), item);
            }
            Value::Object(normalized)
        }
        _ => Value::Null,
    }
}

fn normalize_order_update_items_for_request(
    items: &Value,
    order_discount_amount: Option<f64>,
    order_subtotal: Option<f64>,
) -> Option<Value> {
    let normalized = normalize_order_insert_items(items);
    if normalized.is_empty() {
        return None;
    }

    let discount_amount = order_discount_amount.unwrap_or_default().max(0.0);
    if discount_amount <= 0.0 {
        return Some(Value::Array(normalized));
    }

    let mut pre_discount_subtotal = 0.0;
    let mut has_original_override = false;
    for item in &normalized {
        let quantity = number_field_from_sources(&[item], &["quantity"])
            .unwrap_or(1.0)
            .max(0.001);
        let unit_price = number_field_from_sources(&[item], &["unit_price", "unitPrice", "price"])
            .unwrap_or_default()
            .max(0.0);
        let original_unit_price =
            number_field_from_sources(&[item], &["original_unit_price", "originalUnitPrice"])
                .unwrap_or_default()
                .max(0.0);
        let uses_original = original_unit_price > 0.0 && original_unit_price > unit_price;
        if uses_original {
            has_original_override = true;
        }
        pre_discount_subtotal += if uses_original {
            original_unit_price
        } else {
            unit_price
        } * quantity;
    }

    if let Some(expected_subtotal) = order_subtotal.filter(|value| *value > 0.0) {
        let tolerance = (normalized.len() as f64 * 0.01).max(0.02);
        if (pre_discount_subtotal - expected_subtotal).abs() > tolerance {
            return Some(Value::Array(normalized));
        }
    } else if !has_original_override {
        return Some(Value::Array(normalized));
    }

    let mut adjusted = normalized;
    for item in &mut adjusted {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        let quantity = object
            .get("quantity")
            .and_then(number_from_value)
            .unwrap_or(1.0)
            .max(0.001);
        let unit_price = object
            .get("unit_price")
            .and_then(number_from_value)
            .unwrap_or_default()
            .max(0.0);
        let original_unit_price = object
            .get("original_unit_price")
            .and_then(number_from_value)
            .unwrap_or_default()
            .max(0.0);
        if original_unit_price > 0.0 && original_unit_price > unit_price {
            object.insert(
                "unit_price".to_string(),
                serde_json::json!(original_unit_price),
            );
            object.insert(
                "total_price".to_string(),
                serde_json::json!((original_unit_price * quantity * 100.0).round() / 100.0),
            );
        }
    }

    Some(Value::Array(adjusted))
}

fn normalize_order_insert_items(raw_items: &Value) -> Vec<Value> {
    let mut normalized = Vec::new();

    for item in parse_json_array(raw_items) {
        let menu_item_id = string_field(&item, &["menu_item_id", "menuItemId"])
            .filter(|candidate| Uuid::parse_str(candidate).is_ok());
        let name = string_field(&item, &["name", "menu_item_name", "menuItemName"]);
        let quantity = number_field_from_sources(&[&item], &["quantity"])
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(1.0);
        // order_items.quantity is NUMERIC(10,3). Keep weighed quantities, while
        // retaining the legacy integer JSON encoding for whole menu quantities.
        let quantity = ((quantity * 1000.0).round() / 1000.0).max(0.001);
        let quantity_json = if quantity.fract() == 0.0 {
            serde_json::json!(quantity as i64)
        } else {
            serde_json::json!(quantity)
        };
        let raw_total = number_field_from_sources(&[&item], &["total_price", "totalPrice"])
            .unwrap_or_default()
            .max(0.0);
        let unit_price = number_field_from_sources(&[&item], &["unit_price", "unitPrice", "price"])
            .or_else(|| {
                if raw_total > 0.0 {
                    Some(raw_total / quantity)
                } else {
                    None
                }
            })
            .unwrap_or_default()
            .max(0.0);
        let total_price = if raw_total > 0.0 {
            raw_total
        } else if quantity.fract() != 0.0 {
            (unit_price * quantity * 100.0).round() / 100.0
        } else {
            (unit_price * quantity).max(0.0)
        };

        let original_unit_price =
            number_field_from_sources(&[&item], &["original_unit_price", "originalUnitPrice"])
                .filter(|value| *value > 0.0);
        let explicit_price_override =
            bool_field_from_sources(&[&item], &["is_price_overridden", "isPriceOverridden"]);
        let derived_price_override = original_unit_price
            .map(|original| (original - unit_price).abs() > 0.005)
            .unwrap_or(false);

        let mut normalized_item = serde_json::json!({
            "menu_item_id": menu_item_id,
            "quantity": quantity_json,
            "unit_price": unit_price,
            "total_price": total_price,
            "name": name,
            "notes": string_field(&item, &["notes", "specialInstructions", "special_instructions"]),
            "customizations": normalize_customizations_for_insert(item.get("customizations")),
        });
        if let Some(object) = normalized_item.as_object_mut() {
            // Omit absent fields so legacy menu payloads stay byte-identical.
            // Preserve explicit nulls and false as well as snake/camel aliases.
            for (snake, camel) in [
                ("vat_class", "vatClass"),
                ("vat_category_code", "vatCategoryCode"),
                ("price_includes_vat", "priceIncludesVat"),
                ("tax_exemption_reason", "taxExemptionReason"),
                ("fiscal_document_profile", "fiscalDocumentProfile"),
                ("retail_product_id", "retailProductId"),
                ("retail_variant_id", "retailVariantId"),
                ("service_id", "serviceId"),
                ("appointment_id", "appointmentId"),
                ("staff_id", "staffId"),
                ("line_role", "lineRole"),
                ("is_manual", "isManual"),
                ("metadata", "metadata"),
            ] {
                if let Some(value) = item.get(snake).or_else(|| item.get(camel)) {
                    object.insert(snake.to_string(), value.clone());
                }
            }
            if let Some(original_unit_price) = original_unit_price {
                object.insert(
                    "original_unit_price".to_string(),
                    serde_json::json!(original_unit_price),
                );
            }
            if let Some(is_price_overridden) = explicit_price_override {
                object.insert(
                    "is_price_overridden".to_string(),
                    serde_json::json!(is_price_overridden),
                );
            } else if derived_price_override {
                object.insert("is_price_overridden".to_string(), serde_json::json!(true));
            }
        }

        normalized.push(normalized_item);
    }

    normalized
}

fn load_local_order_insert_fallback(
    conn: &Connection,
    order_id: &str,
) -> Result<Option<Value>, String> {
    // W6: `orders.payment_method` was dropped in v55; the sync-payload
    // `payment_method` field is derived below via
    // `payments::derive_payment_method` so the admin-dashboard row still
    // receives a value that matches on-the-wire semantics.
    let derived_method = crate::payments::derive_payment_method(conn, order_id)?;
    conn.query_row(
        "SELECT
            order_number,
            customer_name,
            customer_phone,
            customer_email,
            customer_id,
            items,
            total_amount,
            total_amount_cents,
            tax_amount,
            tax_amount_cents,
            subtotal,
            subtotal_cents,
            status,
            order_type, plugin,
            table_number,
            delivery_address,
            delivery_address_id,
            delivery_city,
            delivery_postal_code,
            delivery_floor,
            delivery_notes,
            delivery_latitude,
            delivery_longitude,
            delivery_address_fingerprint,
            delivery_zone_id,
            name_on_ringer,
            special_instructions,
            estimated_time,
            payment_status,
            driver_id,
            driver_name,
            discount_percentage,
            discount_amount,
            discount_amount_cents,
            tip_amount,
            tip_amount_cents,
            terminal_id,
            branch_id,
            tax_rate,
            delivery_fee,
            delivery_fee_cents,
            client_request_id,
            is_ghost,
            ghost_source,
            ghost_metadata,
            table_id,
            table_session_id,
            guest_count, currency, created_at
         FROM orders
         WHERE id = ?1
         LIMIT 1",
        params![order_id],
        |row| {
            let mut object = Map::new();

            let insert_string =
                |object: &mut Map<String, Value>, key: &str, value: Option<String>| {
                    if let Some(value) = value {
                        object.insert(key.to_string(), Value::String(value));
                    }
                };
            let insert_number = |object: &mut Map<String, Value>, key: &str, value: Option<f64>| {
                if let Some(value) = value {
                    object.insert(key.to_string(), serde_json::json!(value));
                }
            };
            let insert_integer =
                |object: &mut Map<String, Value>, key: &str, value: Option<i64>| {
                    if let Some(value) = value {
                        object.insert(key.to_string(), Value::from(value));
                    }
                };

            insert_string(&mut object, "created_at", row.get("created_at")?);
            insert_string(
                &mut object,
                "plugin",
                row.get::<_, Option<String>>("plugin")?,
            );
            insert_string(
                &mut object,
                "order_number",
                row.get::<_, Option<String>>("order_number")?,
            );
            insert_string(
                &mut object,
                "customer_name",
                row.get::<_, Option<String>>("customer_name")?,
            );
            insert_string(
                &mut object,
                "customer_phone",
                row.get::<_, Option<String>>("customer_phone")?,
            );
            insert_string(
                &mut object,
                "customer_email",
                row.get::<_, Option<String>>("customer_email")?,
            );
            insert_string(
                &mut object,
                "customer_id",
                row.get::<_, Option<String>>("customer_id")?,
            );
            insert_number(
                &mut object,
                "total_amount",
                row.get::<_, Option<f64>>("total_amount")?,
            );
            insert_integer(
                &mut object,
                "total_amount_cents",
                row.get::<_, Option<i64>>("total_amount_cents")?,
            );
            insert_number(
                &mut object,
                "tax_amount",
                row.get::<_, Option<f64>>("tax_amount")?,
            );
            insert_integer(
                &mut object,
                "tax_amount_cents",
                row.get::<_, Option<i64>>("tax_amount_cents")?,
            );
            insert_number(
                &mut object,
                "subtotal",
                row.get::<_, Option<f64>>("subtotal")?,
            );
            insert_integer(
                &mut object,
                "subtotal_cents",
                row.get::<_, Option<i64>>("subtotal_cents")?,
            );
            insert_string(
                &mut object,
                "status",
                row.get::<_, Option<String>>("status")?,
            );
            insert_string(
                &mut object,
                "order_type",
                row.get::<_, Option<String>>("order_type")?,
            );
            insert_string(
                &mut object,
                "table_number",
                row.get::<_, Option<String>>("table_number")?,
            );
            insert_string(
                &mut object,
                "table_id",
                row.get::<_, Option<String>>("table_id")?,
            );
            insert_string(
                &mut object,
                "table_session_id",
                row.get::<_, Option<String>>("table_session_id")?,
            );
            insert_integer(
                &mut object,
                "guest_count",
                row.get::<_, Option<i64>>("guest_count")?,
            );
            insert_string(
                &mut object,
                "delivery_address",
                row.get::<_, Option<String>>("delivery_address")?,
            );
            insert_string(
                &mut object,
                "delivery_address_id",
                row.get::<_, Option<String>>("delivery_address_id")?,
            );
            insert_string(
                &mut object,
                "delivery_city",
                row.get::<_, Option<String>>("delivery_city")?,
            );
            insert_string(
                &mut object,
                "delivery_postal_code",
                row.get::<_, Option<String>>("delivery_postal_code")?,
            );
            insert_string(
                &mut object,
                "delivery_floor",
                row.get::<_, Option<String>>("delivery_floor")?,
            );
            insert_string(
                &mut object,
                "delivery_notes",
                row.get::<_, Option<String>>("delivery_notes")?,
            );
            insert_number(
                &mut object,
                "delivery_latitude",
                row.get::<_, Option<f64>>("delivery_latitude")?,
            );
            insert_number(
                &mut object,
                "delivery_longitude",
                row.get::<_, Option<f64>>("delivery_longitude")?,
            );
            insert_string(
                &mut object,
                "delivery_address_fingerprint",
                row.get::<_, Option<String>>("delivery_address_fingerprint")?,
            );
            insert_string(
                &mut object,
                "delivery_zone_id",
                row.get::<_, Option<String>>("delivery_zone_id")?,
            );
            insert_string(
                &mut object,
                "name_on_ringer",
                row.get::<_, Option<String>>("name_on_ringer")?,
            );
            insert_string(
                &mut object,
                "special_instructions",
                row.get::<_, Option<String>>("special_instructions")?,
            );
            insert_integer(
                &mut object,
                "estimated_time",
                row.get::<_, Option<i64>>("estimated_time")?,
            );
            insert_string(
                &mut object,
                "payment_status",
                row.get::<_, Option<String>>("payment_status")?,
            );
            insert_string(&mut object, "payment_method", derived_method.clone());
            insert_string(
                &mut object,
                "driver_id",
                row.get::<_, Option<String>>("driver_id")?,
            );
            insert_string(
                &mut object,
                "driver_name",
                row.get::<_, Option<String>>("driver_name")?,
            );
            insert_number(
                &mut object,
                "discount_percentage",
                row.get::<_, Option<f64>>("discount_percentage")?,
            );
            insert_number(
                &mut object,
                "discount_amount",
                row.get::<_, Option<f64>>("discount_amount")?,
            );
            insert_integer(
                &mut object,
                "discount_amount_cents",
                row.get::<_, Option<i64>>("discount_amount_cents")?,
            );
            insert_number(
                &mut object,
                "tip_amount",
                row.get::<_, Option<f64>>("tip_amount")?,
            );
            insert_integer(
                &mut object,
                "tip_amount_cents",
                row.get::<_, Option<i64>>("tip_amount_cents")?,
            );
            insert_string(
                &mut object,
                "terminal_id",
                row.get::<_, Option<String>>("terminal_id")?,
            );
            insert_string(
                &mut object,
                "branch_id",
                row.get::<_, Option<String>>("branch_id")?,
            );
            insert_number(
                &mut object,
                "tax_rate",
                row.get::<_, Option<f64>>("tax_rate")?,
            );
            insert_number(
                &mut object,
                "delivery_fee",
                row.get::<_, Option<f64>>("delivery_fee")?,
            );
            insert_integer(
                &mut object,
                "delivery_fee_cents",
                row.get::<_, Option<i64>>("delivery_fee_cents")?,
            );
            insert_string(
                &mut object,
                "client_request_id",
                row.get::<_, Option<String>>("client_request_id")?,
            );
            insert_string(
                &mut object,
                "ghost_source",
                row.get::<_, Option<String>>("ghost_source")?,
            );

            insert_string(
                &mut object,
                "currency",
                row.get::<_, Option<String>>("currency")?,
            );

            if let Some(items_json) = row.get::<_, Option<String>>("items")? {
                if let Ok(items) = serde_json::from_str::<Value>(&items_json) {
                    object.insert("items".to_string(), items);
                }
            }

            if let Some(is_ghost) = row.get::<_, Option<i64>>("is_ghost")? {
                object.insert("is_ghost".to_string(), Value::Bool(is_ghost != 0));
            }

            if let Some(ghost_metadata) = row.get::<_, Option<String>>("ghost_metadata")? {
                if let Ok(parsed) = serde_json::from_str::<Value>(&ghost_metadata) {
                    object.insert("ghost_metadata".to_string(), parsed);
                }
            }

            Ok(Value::Object(object))
        },
    )
    .optional()
    .map_err(|e| format!("sync_queue load_local_order_insert_fallback: {e}"))
}

/// The register number this terminal printed and showed for the order
/// (`ORD-DDMMYYYY-NNNNN`). The server keeps it in `orders.display_order_number`
/// so the order can be found by the number on the receipt, while its
/// `order_number` stays the canonical server hash. It travels as
/// `local_order_number`, not `display_order_number`: servers without this field
/// accept only satellite codes there and answer anything else with a 400, which
/// fails the order's sync for good, whereas they drop an unknown field. A server
/// hash, a satellite code or any other value is never sent.
pub(crate) fn register_order_number_for_sync<'a>(
    candidates: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .map(|value| value.trim().to_ascii_uppercase())
        .find(|value| is_register_order_number(value))
}

fn is_register_order_number(value: &str) -> bool {
    let mut parts = value.split('-');
    let (Some(prefix), Some(date), Some(sequence), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    prefix == "ORD"
        && date.len() == 8
        && date.bytes().all(|byte| byte.is_ascii_digit())
        && (4..=6).contains(&sequence.len())
        && sequence.bytes().all(|byte| byte.is_ascii_digit())
}

/// The money of an order exactly as `POST /api/pos/orders` receives it from
/// this till: the normalized items, the discount fields, the delivery fee
/// and the total. [`build_order_insert_body`] sends these values and
/// [`order_insert_vat`] computes the order's VAT from the same ones, so the
/// till and the server see identical inputs.
struct OrderInsertMoney {
    order_type: Option<String>,
    platform: Option<String>,
    service_fee: f64,
    tip_amount: f64,
    items: Vec<Value>,
    subtotal: f64,
    tax_amount: f64,
    delivery_fee: f64,
    manual_discount_mode: Option<String>,
    manual_discount_value: Option<f64>,
    discount_percentage: f64,
    discount_amount: f64,
    coupon_discount_amount: f64,
    total_amount: f64,
}

impl OrderInsertMoney {
    fn from_sources(sources: &[&Value]) -> Result<Self, String> {
        let items_raw =
            json_field_from_sources(sources, &["items"]).unwrap_or_else(|| Value::Array(vec![]));
        let items = normalize_order_insert_items(&items_raw);
        if items.is_empty() {
            return Err("Order insert payload is missing items".to_string());
        }

        let items_subtotal = items
            .iter()
            .map(|item| {
                item.get("total_price")
                    .and_then(Value::as_f64)
                    .unwrap_or_default()
            })
            .sum::<f64>();
        let subtotal = number_field_from_sources(sources, &["subtotal"])
            .unwrap_or(items_subtotal)
            .max(0.0);
        let tax_amount = number_field_from_sources(sources, &["tax_amount", "taxAmount"])
            .unwrap_or_default()
            .max(0.0);
        let delivery_fee = number_field_from_sources(sources, &["delivery_fee", "deliveryFee"])
            .unwrap_or_default()
            .max(0.0);
        let manual_discount_mode =
            string_field_from_sources(sources, &["manual_discount_mode", "manualDiscountMode"])
                .filter(|mode| matches!(mode.as_str(), "percentage" | "fixed"));
        let manual_discount_value =
            number_field_from_sources(sources, &["manual_discount_value", "manualDiscountValue"])
                .map(|value| value.max(0.0));
        let discount_percentage =
            number_field_from_sources(sources, &["discount_percentage", "discountPercentage"])
                .or_else(|| {
                    if manual_discount_mode.as_deref() == Some("percentage") {
                        manual_discount_value
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
                .max(0.0);
        let discount_amount =
            number_field_from_sources(sources, &["discount_amount", "discountAmount"])
                .or_else(|| {
                    if manual_discount_mode.as_deref() == Some("fixed") {
                        manual_discount_value
                    } else if discount_percentage > 0.0 {
                        Some((subtotal * (discount_percentage / 100.0)).max(0.0))
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
                .max(0.0);
        let coupon_discount_amount =
            number_field_from_sources(sources, &["coupon_discount_amount", "couponDiscountAmount"])
                .unwrap_or_default()
                .max(0.0);

        let money = Self {
            order_type: string_field_from_sources(sources, &["order_type", "orderType"]),
            platform: string_field_from_sources(sources, &["platform", "plugin"]),
            service_fee: number_field_from_sources(sources, &["service_fee", "serviceFee"])
                .unwrap_or(0.0),
            tip_amount: number_field_from_sources(sources, &["tip_amount", "tipAmount"])
                .unwrap_or(0.0),
            items,
            subtotal,
            tax_amount,
            delivery_fee,
            manual_discount_mode,
            manual_discount_value,
            discount_percentage,
            discount_amount,
            coupon_discount_amount,
            total_amount: 0.0,
        };
        let total_amount =
            number_field_from_sources(sources, &["total_amount", "totalAmount", "total"])
                .unwrap_or_else(|| money.pre_tip_total())
                .max(0.0);
        Ok(Self {
            total_amount,
            ..money
        })
    }

    /// The order before its tip. Prices include VAT, so the stored VAT is
    /// already inside the subtotal and is never added to it: with the real
    /// VAT stored on every order, adding it dropped a tip carried only in the
    /// total and made the server's total disagree.
    fn pre_tip_total(&self) -> f64 {
        (self.subtotal
            + crate::fiscal::greece_vat::vat_added_on_top_of_subtotal(self.tax_amount)
            + self.delivery_fee
            + self.service_fee
            - self.discount_amount
            - self.coupon_discount_amount)
            .max(0.0)
    }

    /// The request-body fields the server's VAT reads, with the same values
    /// and cents siblings [`build_order_insert_body`] sends.
    fn vat_body(&self) -> Value {
        serde_json::json!({
            "order_type": self.order_type,
            "platform": self.platform,
            "service_fee": self.service_fee,
            "tip_amount": self.tip_amount,
            "items": self.items,
            "delivery_fee": self.delivery_fee,
            "delivery_fee_cents": Cents::round_half_even(self.delivery_fee).as_i64(),
            "discount_percentage": self.discount_percentage,
            "discount_amount": self.discount_amount,
            "discount_amount_cents": Cents::round_half_even(self.discount_amount).as_i64(),
            "manual_discount_mode": self.manual_discount_mode,
            "manual_discount_value": self.manual_discount_value,
            "coupon_discount_amount": self.coupon_discount_amount,
            "coupon_discount_amount_cents": Cents::round_half_even(self.coupon_discount_amount).as_i64(),
        })
    }
}

/// The VAT the server computes for an order JSON (an order row or a checkout
/// payload, snake_case or camelCase keys): its items, discounts and delivery
/// fee normalized exactly as [`build_order_insert_body`] sends them.
pub(crate) fn order_json_vat(
    order: &Value,
    settings: &crate::fiscal::greece_vat::GreeceVatSettings,
) -> Result<crate::fiscal::greece_vat::GreeceOrderVatResult, String> {
    let money = OrderInsertMoney::from_sources(&[order])?;
    Ok(crate::fiscal::greece_vat::calculate_order_vat_from_order_body(&money.vat_body(), settings))
}

/// The VAT the server computes for this order's create request: the same
/// normalized items, discounts and fees [`build_order_insert_body`] sends,
/// with the branch VAT settings the till holds. Reads only; a `payload` of
/// `Value::Null` uses the local order row alone (a local edit).
pub(crate) fn order_insert_vat(
    conn: &Connection,
    record_id: &str,
    payload: &Value,
) -> Result<crate::fiscal::greece_vat::GreeceOrderVatResult, String> {
    let local_order = load_local_order_insert_fallback(conn, record_id)?;
    let payload_root = payload.get("orderData").unwrap_or(payload);
    let mut sources = vec![payload_root, payload];
    if let Some(local_order) = local_order.as_ref() {
        sources.push(local_order);
    }
    let mut money = OrderInsertMoney::from_sources(&sources)?;
    // The create body recovers a missing tip only with exact completed-ledger proof.
    // Swiss turnover tips must use that same amount in the VAT calculation.
    if money.tip_amount <= 0.0 {
        let expected = Cents::round_half_even(money.total_amount).as_i64()
            - Cents::round_half_even(money.pre_tip_total()).as_i64();
        if expected > 0 {
            let ledger: i64 = conn.query_row("SELECT COALESCE(SUM(COALESCE(tip_amount_cents,CAST(ROUND(COALESCE(tip_amount,0)*100) AS INTEGER),0)),0) FROM order_payments WHERE order_id=?1 AND lower(COALESCE(status,''))='completed'", [record_id], |r| r.get(0)).map_err(|e| format!("read VAT tip proof: {e}"))?;
            if ledger == expected {
                money.tip_amount = ledger as f64 / 100.0;
            }
        }
    }
    let settings = crate::fiscal::greece_vat::branch_vat_settings(conn);
    Ok(
        crate::fiscal::greece_vat::calculate_order_vat_from_order_body(
            &money.vat_body(),
            &settings,
        ),
    )
}

pub(crate) fn build_order_insert_body(
    conn: &Connection,
    record_id: &str,
    payload: &Value,
) -> Result<Value, String> {
    let local_order = load_local_order_insert_fallback(conn, record_id)?;
    let payload_root = payload.get("orderData").unwrap_or(payload);
    let mut sources = vec![payload_root, payload];
    if let Some(local_order) = local_order.as_ref() {
        sources.push(local_order);
    }

    let (_, runtime_branch_id, _) = resolve_runtime_context(conn, payload);
    let money = OrderInsertMoney::from_sources(&sources)?;
    let expected_pre_tip_total = money.pre_tip_total();
    let OrderInsertMoney {
        items,
        subtotal,
        tax_amount,
        delivery_fee,
        manual_discount_mode,
        manual_discount_value,
        discount_percentage,
        discount_amount,
        coupon_discount_amount,
        total_amount,
        ..
    } = money;

    let branch_id = string_field_from_sources(&sources, &["branch_id", "branchId"])
        .or_else(|| {
            let trimmed = runtime_branch_id.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .filter(|candidate| Uuid::parse_str(candidate).is_ok())
        .ok_or_else(|| "Order insert payload is missing valid branch_id".to_string())?;

    let payment_method_raw =
        string_field_from_sources(&sources, &["payment_method", "paymentMethod"])
            .or_else(|| nested_string_field_from_sources(&sources, &[&["paymentData", "method"]]));
    let payment_method = normalize_payment_method_for_insert(payment_method_raw.as_deref());
    let payment_status = normalize_payment_status_for_insert(
        string_field_from_sources(&sources, &["payment_status", "paymentStatus"]).as_deref(),
    );
    // No order is registered as paid without a payment record (founder's
    // rule, 30/09/2026): a create names money only when this terminal's own
    // ledger holds it by the time the create is sent. The payment rows follow
    // on their own queue and move the server's status themselves.
    let payment_status = if local_ledger_backs_payment_claim(conn, record_id, &payment_status) {
        payment_status
    } else {
        "pending".to_string()
    };
    let order_type = normalize_order_type_for_insert(
        string_field_from_sources(&sources, &["order_type", "orderType"]).as_deref(),
    );
    // Some admin deployments still require `payment_method` on create even for
    // unpaid table checks. Keep `payment_status = pending` and omit
    // `initial_payment`; this compatibility value does not create a payment.
    let payment_method_json = Value::String(payment_method.clone());

    let customer_id = string_field_from_sources(&sources, &["customer_id", "customerId"])
        .or_else(|| nested_string_field_from_sources(&sources, &[&["customer", "id"]]))
        .filter(|candidate| Uuid::parse_str(candidate).is_ok());
    let customer_name = string_field_from_sources(&sources, &["customer_name", "customerName"])
        .or_else(|| {
            nested_string_field_from_sources(
                &sources,
                &[&["customer", "name"], &["customer", "full_name"]],
            )
        });
    let customer_phone = string_field_from_sources(&sources, &["customer_phone", "customerPhone"])
        .or_else(|| {
            nested_string_field_from_sources(
                &sources,
                &[&["customer", "phone_number"], &["customer", "phone"]],
            )
        });
    let customer_email = string_field_from_sources(&sources, &["customer_email", "customerEmail"])
        .or_else(|| nested_string_field_from_sources(&sources, &[&["customer", "email"]]));
    let delivery_address =
        string_field_from_sources(&sources, &["delivery_address", "deliveryAddress"]).or_else(
            || {
                nested_string_field_from_sources(
                    &sources,
                    &[
                        &["address", "street_address"],
                        &["address", "street"],
                        &["address", "address"],
                    ],
                )
            },
        );
    let delivery_address_id =
        string_field_from_sources(&sources, &["delivery_address_id", "deliveryAddressId"])
            .filter(|candidate| Uuid::parse_str(candidate).is_ok());
    let delivery_city = string_field_from_sources(&sources, &["delivery_city", "deliveryCity"])
        .or_else(|| nested_string_field_from_sources(&sources, &[&["address", "city"]]));
    let delivery_postal_code =
        string_field_from_sources(&sources, &["delivery_postal_code", "deliveryPostalCode"])
            .or_else(|| {
                nested_string_field_from_sources(
                    &sources,
                    &[
                        &["address", "postal_code"],
                        &["address", "postalCode"],
                        &["address", "zip"],
                    ],
                )
            });
    let delivery_floor = string_field_from_sources(&sources, &["delivery_floor", "deliveryFloor"])
        .or_else(|| {
            nested_string_field_from_sources(
                &sources,
                &[&["address", "floor_number"], &["address", "floor"]],
            )
        });
    let delivery_notes = string_field_from_sources(&sources, &["delivery_notes", "deliveryNotes"])
        .or_else(|| {
            nested_string_field_from_sources(
                &sources,
                &[&["address", "delivery_notes"], &["address", "notes"]],
            )
        });
    let name_on_ringer = string_field_from_sources(&sources, &["name_on_ringer", "nameOnRinger"])
        .or_else(|| {
            nested_string_field_from_sources(
                &sources,
                &[&["address", "name_on_ringer"], &["address", "nameOnRinger"]],
            )
        });
    let delivery_latitude = number_field_from_sources(
        &sources,
        &["delivery_latitude", "deliveryLatitude", "latitude"],
    )
    .filter(|value| value.is_finite() && (-90.0..=90.0).contains(value));
    let delivery_longitude = number_field_from_sources(
        &sources,
        &["delivery_longitude", "deliveryLongitude", "longitude"],
    )
    .filter(|value| value.is_finite() && (-180.0..=180.0).contains(value));
    let delivery_address_fingerprint = string_field_from_sources(
        &sources,
        &[
            "delivery_address_fingerprint",
            "deliveryAddressFingerprint",
            "address_fingerprint",
        ],
    );
    let delivery_zone_id =
        string_field_from_sources(&sources, &["delivery_zone_id", "deliveryZoneId"])
            .filter(|candidate| Uuid::parse_str(candidate).is_ok());
    let table_id = string_field_from_sources(&sources, &["table_id", "tableId"])
        .filter(|candidate| Uuid::parse_str(candidate).is_ok());
    let table_session_id =
        string_field_from_sources(&sources, &["table_session_id", "tableSessionId"])
            .filter(|candidate| Uuid::parse_str(candidate).is_ok());
    let guest_count = integer_field_from_sources(&sources, &["guest_count", "guestCount"])
        .map(|value| value.clamp(1, 99));
    let ghost_metadata = json_field_from_sources(&sources, &["ghost_metadata", "ghostMetadata"])
        .and_then(|value| match value {
            Value::Object(_) => Some(sync::order_metadata_for_sync(value)),
            _ => None,
        });
    let payment_status = if ghost_metadata
        .as_ref()
        .and_then(|metadata| metadata.pointer("/room_charge/currency"))
        .and_then(Value::as_str)
        .is_some()
    {
        "pending".to_string()
    } else {
        payment_status
    };
    let payment_method_json = if ghost_metadata
        .as_ref()
        .and_then(|metadata| metadata.pointer("/room_charge/currency"))
        .and_then(Value::as_str)
        .is_some()
    {
        Value::String("room_charge".to_string())
    } else {
        payment_method_json
    };
    let order_number = string_field_from_sources(&sources, &["order_number", "orderNumber"]);
    let local_order_number = register_order_number_for_sync([
        string_field_from_sources(&sources, &["display_order_number", "displayOrderNumber"])
            .as_deref(),
        order_number.as_deref(),
    ]);

    // W4d-iv additive emission: every monetary float key gets a `_cents`
    // sibling so admin-dashboard can read either shape during the bake
    // window. coupon_discount_amount and manual_discount_value are
    // included; manual_discount_mode is a string so no cents needed.
    let explicit_tip_amount =
        number_field_from_sources(&sources, &["tip_amount", "tipAmount"]).unwrap_or(0.0);
    let tip_amount = if explicit_tip_amount > 0.0 {
        explicit_tip_amount
    } else {
        let expected_tip_cents = Cents::round_half_even(total_amount).as_i64()
            - Cents::round_half_even(expected_pre_tip_total).as_i64();
        if expected_tip_cents > 0 {
            let completed_payment_tip_cents: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(
                         COALESCE(
                           tip_amount_cents,
                           CAST(ROUND(COALESCE(tip_amount, 0) * 100) AS INTEGER),
                           0
                         )
                       ), 0)
                     FROM order_payments
                     WHERE order_id = ?1
                       AND lower(COALESCE(status, '')) = 'completed'",
                    params![record_id],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    format!("sync_queue recover missing order tip from payment: {error}")
                })?;
            if completed_payment_tip_cents == expected_tip_cents {
                conn.execute(
                    "UPDATE orders
                     SET tip_amount = ?1,
                         tip_amount_cents = ?2
                     WHERE id = ?3
                       AND COALESCE(
                         tip_amount_cents,
                         CAST(ROUND(COALESCE(tip_amount, 0) * 100) AS INTEGER),
                         0
                       ) = 0",
                    params![
                        Cents::new(completed_payment_tip_cents).to_f64_dp2(),
                        completed_payment_tip_cents,
                        record_id
                    ],
                )
                .map_err(|error| {
                    format!("sync_queue persist recovered missing order tip: {error}")
                })?;
                Cents::new(completed_payment_tip_cents).to_f64_dp2()
            } else {
                0.0
            }
        } else {
            0.0
        }
    };
    let mut body = serde_json::json!({
        "client_order_id": string_field_from_sources(&sources, &["client_order_id", "clientOrderId"])
            .or_else(|| string_field_from_sources(&sources, &["client_request_id", "clientRequestId"]))
            .unwrap_or_else(|| record_id.to_string()),
        "branch_id": branch_id,
        "items": items,
        "order_type": order_type,
        "platform": string_field_from_sources(&sources, &["platform", "plugin"]),
        "service_fee": number_field_from_sources(&sources, &["service_fee", "serviceFee"]),
        "payment_status": payment_status,
        "payment_method": payment_method_json,
        "total_amount": total_amount,
        "total_amount_cents": Cents::round_half_even(total_amount).as_i64(),
        "subtotal": subtotal,
        "subtotal_cents": Cents::round_half_even(subtotal).as_i64(),
        "tax_amount": tax_amount,
        "tax_amount_cents": Cents::round_half_even(tax_amount).as_i64(),
        "tax_rate": number_field_from_sources(&sources, &["tax_rate", "taxRate"]),
        "delivery_fee": delivery_fee,
        "delivery_fee_cents": Cents::round_half_even(delivery_fee).as_i64(),
        "discount_percentage": discount_percentage,
        "discount_amount": discount_amount,
        "discount_amount_cents": Cents::round_half_even(discount_amount).as_i64(),
        "manual_discount_mode": manual_discount_mode,
        "manual_discount_value": manual_discount_value,
        "coupon_id": string_field_from_sources(&sources, &["coupon_id", "couponId"]),
        "coupon_code": string_field_from_sources(&sources, &["coupon_code", "couponCode"]),
        "coupon_discount_amount": coupon_discount_amount,
        "coupon_discount_amount_cents": Cents::round_half_even(coupon_discount_amount).as_i64(),
        "tip_amount": tip_amount,
        "tip_amount_cents": Cents::round_half_even(tip_amount).as_i64(),
        // The branch's VAT country (`tax.vat_country`), never a renderer
        // constant; a till without it yet keeps what the order carried.
        "country_code": crate::fiscal::greece_vat::branch_vat_country_code(conn)
            .map(str::to_string)
            .or_else(|| {
                string_field_from_sources(&sources, &["country_code", "countryCode"])
                    .map(|value| value.trim().to_ascii_uppercase())
            }),
        "pricing_mode": string_field_from_sources(&sources, &["pricing_mode", "pricingMode"]),
        "customer_id": customer_id,
        "customer_name": customer_name,
        "customer_phone": customer_phone,
        "customer_email": customer_email,
        "order_number": order_number,
        "local_order_number": local_order_number,
        "status": string_field_from_sources(&sources, &["status"])
            .unwrap_or_else(|| "pending".to_string()),
        "table_number": string_field_from_sources(&sources, &["table_number", "tableNumber"]),
        "table_id": table_id,
        "table_session_id": table_session_id,
        "guest_count": guest_count,
        "delivery_address": delivery_address,
        "delivery_address_id": delivery_address_id,
        "delivery_city": delivery_city,
        "delivery_postal_code": delivery_postal_code,
        "delivery_floor": delivery_floor,
        "delivery_notes": delivery_notes,
        "delivery_latitude": delivery_latitude,
        "delivery_longitude": delivery_longitude,
        "delivery_address_fingerprint": delivery_address_fingerprint,
        "delivery_zone_id": delivery_zone_id,
        "name_on_ringer": name_on_ringer,
        "fiscal_receipt_number": string_field_from_sources(
            &sources,
            &["fiscal_receipt_number", "fiscalReceiptNumber"],
        ),
        "notes": string_field_from_sources(&sources, &["notes", "orderNotes", "order_notes"])
            .or_else(|| string_field_from_sources(&sources, &["special_instructions", "specialInstructions"])),
        "is_ghost": bool_field_from_sources(&sources, &["is_ghost", "isGhost"]).unwrap_or(false),
        "ghost_source": string_field_from_sources(&sources, &["ghost_source", "ghostSource"]),
        "currency": local_order.as_ref().map(|order| order.get("currency").cloned().unwrap_or(Value::Null))
            .unwrap_or_else(|| string_field_from_sources(&sources, &["currency"])
                .or_else(|| ghost_metadata.as_ref().and_then(|meta| meta.pointer("/room_charge/currency")).and_then(Value::as_str).map(str::to_string))
                .map(Value::String).unwrap_or(Value::Null)),
        "room_id": string_field_from_sources(&sources, &["room_id", "roomId"])
            .or_else(|| ghost_metadata.as_ref().and_then(|meta| meta.pointer("/room_charge/room_id")).and_then(Value::as_str).map(str::to_string)),
        // Hotel simulation #41: the server posts a room charge only to the folio the cashier chose
        // (folio_charge_order answers FOLIO_ID_REQUIRED without it). Android already sends it.
        "folio_id": string_field_from_sources(&sources, &["folio_id", "folioId"])
            .or_else(|| ghost_metadata.as_ref().and_then(|meta| meta.pointer("/room_charge/folio_id")).and_then(Value::as_str).map(str::to_string))
            .filter(|candidate| Uuid::parse_str(candidate).is_ok()),
        "ghost_metadata": ghost_metadata,
    });

    if let Value::Object(object) = &mut body {
        if let Some(opened) = string_field_from_sources(&sources, &["created_at", "createdAt"])
            .as_deref()
            .and_then(parse_queue_timestamp)
        {
            object.insert(
                "created_at".into(),
                Value::String(opened.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            );
        }
        // The staff compatibility tender is for legacy callers. An audited
        // support create carries no tender, even if a later payment is queued.
        if string_field(payload_root, &["client_request_id", "clientRequestId"]).as_deref()
            == Some(record_id)
            && object.get("client_order_id").and_then(Value::as_str) == Some(record_id)
            && conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM recovery_action_log
                 WHERE action_id='support.order.create' AND entity_id=?1 AND order_id=?1
                   AND success=1 AND actor_staff_id IS NULL AND actor_staff_name IS NULL)",
                    [record_id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|error| format!("read support create audit: {error}"))?
        {
            object.remove("payment_method");
        }

        for optional_key in [
            "fiscal_receipt_number",
            "local_order_number",
            "currency",
            "folio_id",
            "platform",
            "service_fee",
        ] {
            if object.get(optional_key).is_some_and(Value::is_null) {
                object.remove(optional_key);
            }
        }
    }

    Ok(body)
}

fn is_order_customizations_schema_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("validation failed")
        && lower.contains("expected object, received array")
        && lower.contains("customizations")
}

fn is_retryable_legacy_order_insert_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    let customizations_shape_error = is_order_customizations_schema_error(error);
    let missing_tip_error = lower.contains("validation failed")
        && lower.contains("tip_amount")
        && lower.contains("expected number, received null");
    let null_payment_method_error = lower.contains("validation failed")
        && lower.contains("payment_method")
        && lower.contains("received null");
    let missing_payment_method_error = lower.contains("validation failed")
        && lower.contains("payment_method")
        && lower.contains("required");
    let invalid_payment_method_error = lower.contains("validation failed")
        && lower.contains("payment_method")
        && lower.contains("invalid input");
    let stale_schema_cache_error = lower.contains("schema cache")
        && lower.contains("orders")
        && lower.contains("could not find the '");
    let duplicate_canonical_number_error = lower
        .contains("duplicate key value violates unique constraint")
        && lower.contains("uq_orders_order_number");
    let recoverable_parent_customer_error = lower.contains("customer not found in organization")
        && lower.contains("failed to create order");
    let table_number_type_error = lower.contains("load_local_order_insert_fallback")
        && lower.contains("invalid column type")
        && lower.contains("table_number");

    customizations_shape_error
        || missing_tip_error
        || null_payment_method_error
        || missing_payment_method_error
        || invalid_payment_method_error
        || stale_schema_cache_error
        || duplicate_canonical_number_error
        || recoverable_parent_customer_error
        || table_number_type_error
}

fn is_rate_limit_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("http 429") || lower.contains("rate limit exceeded")
}

fn resolve_payment_total_conflict_parity_row_with_conn(
    conn: &Connection,
    queue_id: &str,
    payment_id: &str,
    error_message: &str,
    resolved_at: &str,
) -> Result<bool, String> {
    retry_transaction(conn, |conn| {
        resolve_payment_total_conflict_parity_row_in_transaction(
            conn,
            queue_id,
            payment_id,
            error_message,
            resolved_at,
        )
    })
}

fn resolve_payment_total_conflict_parity_row_in_transaction(
    conn: &Connection,
    queue_id: &str,
    payment_id: &str,
    error_message: &str,
    resolved_at: &str,
) -> Result<bool, String> {
    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let ownership_sql = format!(
        "SELECT EXISTS(
             SELECT 1 FROM parity_sync_queue
             WHERE id = ?1
               AND table_name = 'payments'
               AND operation = 'INSERT'
               AND status = 'failed'
               AND {generic_owner}
         )"
    );
    let generic_payment_row = conn
        .query_row(&ownership_sql, params![queue_id], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|e| format!("sync_queue verify generic payment conflict ownership: {e}"))?;
    if generic_payment_row != 1 {
        return Ok(false);
    }

    if !sync::is_payment_total_conflict_error(error_message) {
        return Ok(false);
    }

    if sync::resolve_payment_total_conflict_with_server_hint_with_conn(
        conn,
        payment_id,
        error_message,
        resolved_at,
    )?
    .is_some()
    {
        // Wave 10 H8: this conflict-resolution path is the
        // authoritative actor (not a worker ack), so read the row's
        // current generation and pass it to mark_success. The generation
        // check then trivially passes — we are claiming the row's
        // current state regardless of any concurrent recover_stale.
        let current_generation: i64 = conn
            .query_row(
                "SELECT claim_generation FROM parity_sync_queue WHERE id = ?1",
                params![queue_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        mark_success(conn, queue_id, current_generation)?;
        return Ok(true);
    }

    Ok(false)
}

/// Live-worker variant of payment-total recovery. Unlike the historical
/// failed-row prepass above, this path never reads/adopts a newer generation:
/// its caller holds `with_live_generic_claim`, and success is acknowledged
/// only with the generation captured by the original dequeue.
fn resolve_live_payment_total_conflict_with_conn(
    conn: &Connection,
    item: &SyncQueueItem,
    error_message: &str,
    resolved_at: &str,
) -> Result<bool, String> {
    if item.table_name != "payments" || !sync::is_payment_total_conflict_error(error_message) {
        return Ok(false);
    }

    if sync::resolve_payment_total_conflict_with_server_hint_with_conn(
        conn,
        item.record_id.as_str(),
        error_message,
        resolved_at,
    )?
    .is_some()
    {
        mark_success(conn, &item.id, item.claim_generation)?;
        return Ok(true);
    }

    Ok(false)
}

fn is_customer_address_not_found_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("http 404") && lower.contains("address not found")
}

fn is_customer_address_missing_street_error(error: &str) -> bool {
    error
        .to_ascii_lowercase()
        .contains("customer address recreate is missing street_address details")
}

/// True only for the exact, known default-address-switch failure signature:
/// the legacy unique index name, the stable permanent-conflict code, or the
/// stable transient advisory-lock retry code raised by
/// `customer_address_default_write_gate_v1` / `ensure_single_default_address`
/// (see `supabase/migrations/20260913123000_restore_customer_address_default_switch.sql`).
/// Deliberately narrow: a bare `23505`, a generic 500, auth/privacy failures
/// and unrelated version conflicts must never match here.
fn is_customer_address_default_write_conflict_error(error: &str) -> bool {
    error
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|token| {
            [
                "idx_customer_addresses_default_unique",
                "customer_address_default_conflict",
                "customer_address_default_retry",
            ]
            .iter()
            .any(|known| token.eq_ignore_ascii_case(known))
        })
}

fn is_eligible_customer_address_default_failure(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    is_customer_address_default_write_conflict_error(error)
        && ![
            "http 401",
            "http 403",
            "unauthorized",
            "forbidden",
            "privacy",
            "erasure",
            "redacted",
            "credential",
            "version conflict",
            "version mismatch",
            "expected_version",
            "authentication",
            "authorization",
            "permission",
            "access denied",
            "gdpr",
            "stale version",
            "optimistic",
            "deleted",
        ]
        .iter()
        .any(|ambiguous| lower.contains(ambiguous))
}

fn requeue_failed_items(
    conn: &Connection,
    queue_ids: &[String],
    log_message: &str,
) -> Result<RetryItemsResult, String> {
    let mut retried = 0_i64;
    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    // Automatic retries never revive a set-aside row (Ω4).
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let update_sql = format!(
        "UPDATE parity_sync_queue
         SET status = 'pending',
             attempts = 0,
             error_message = NULL,
             next_retry_at = NULL,
             last_attempt = NULL,
             retry_delay_ms = ?1
         WHERE id = ?2
           AND status = 'failed'
           AND {generic_owner}
           AND {not_set_aside}"
    );

    for queue_id in queue_ids {
        retried += conn
            .execute(
                &update_sql,
                params![DEFAULT_INITIAL_RETRY_DELAY_MS, queue_id],
            )
            .map_err(|e| format!("sync_queue requeue_failed_items update: {e}"))?
            as i64;
    }

    if retried > 0 {
        info!(retried = retried, "{log_message}");
    }

    Ok(RetryItemsResult { retried })
}

fn retry_failed_terminal_context_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let select_sql = format!(
        "SELECT id
             FROM parity_sync_queue
             WHERE status = 'failed'
               AND {generic_owner}
               AND error_message IS NOT NULL
               AND (
                   lower(error_message) LIKE '%missing terminal_id%'
                   OR lower(error_message) LIKE '%missing terminal id%'
                   OR lower(error_message) LIKE '%missing_terminal_id%'
                   OR lower(error_message) LIKE '%terminal_id context%'
               )
             ORDER BY created_at ASC
             LIMIT ?1"
    );
    let mut stmt = conn
        .prepare(&select_sql)
        .map_err(|e| format!("sync_queue retry_failed_terminal_context_items prepare: {e}"))?;

    let queue_ids: Vec<String> = stmt
        .query_map(params![limit as i64], |row| row.get(0))
        .map_err(|e| format!("sync_queue retry_failed_terminal_context_items query: {e}"))?
        .filter_map(|row| row.ok())
        .collect();

    requeue_failed_items(
        conn,
        &queue_ids,
        "Requeued historical parity items that failed due to missing terminal identity context",
    )
}

fn retry_failed_rate_limited_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let select_sql = format!(
        "SELECT id, error_message
             FROM parity_sync_queue
             WHERE status = 'failed'
               AND {generic_owner}
               AND error_message IS NOT NULL
             ORDER BY created_at ASC"
    );
    let mut stmt = conn
        .prepare(&select_sql)
        .map_err(|e| format!("sync_queue retry_failed_rate_limited_items prepare: {e}"))?;

    let queue_ids: Vec<String> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("sync_queue retry_failed_rate_limited_items query: {e}"))?
        .filter_map(|row| row.ok())
        .filter(|(_, error_message)| is_rate_limit_error(error_message))
        .take(limit)
        .map(|(queue_id, _)| queue_id)
        .collect();

    requeue_failed_items(
        conn,
        &queue_ids,
        "Requeued parity items that previously failed due to admin rate limiting",
    )
}

// Older menu creates recorded the full discount but only described the manual
// part. Repair the description only when the recorded total proves that shape.
fn queued_reward_discount(payload: &Value) -> Option<Value> {
    let order = payload.get("orderData").unwrap_or(payload);
    let mode = string_field(order, &["manual_discount_mode", "manualDiscountMode"]);
    let manual =
        number_field_from_sources(&[order], &["manual_discount_value", "manualDiscountValue"])?;
    let cents = |keys: &[&str]| {
        number_field_from_sources(&[order], keys).map(|v| Cents::round_half_even(v).as_i64())
    };
    let subtotal = cents(&["subtotal"])?;
    let discount = cents(&["discount_amount", "discountAmount"])?;
    let coupon = cents(&["coupon_discount_amount", "couponDiscountAmount"]).unwrap_or(0);
    let total = cents(&["total_amount", "totalAmount", "total"])?;
    let fees = cents(&["delivery_fee", "deliveryFee"]).unwrap_or(0)
        + cents(&["service_fee", "serviceFee"]).unwrap_or(0)
        + cents(&["tip_amount", "tipAmount"]).unwrap_or(0);
    // Older retail orders supplied a zero manual value with no mode. Without
    // a mode the server adds the coupon to the recorded discount a second time.
    if mode.is_none()
        && manual == 0.0
        && coupon > 0
        && discount == coupon
        && discount <= subtotal
        && total == subtotal - discount + fees
        && string_field(order, &["coupon_id", "couponId"]).is_some()
        && number_field_from_sources(&[order], &["discount_percentage", "discountPercentage"])
            .unwrap_or(0.0)
            == 0.0
    {
        let mut repaired = payload.clone();
        let row = if repaired.get("orderData").is_some() {
            &mut repaired["orderData"]
        } else {
            &mut repaired
        };
        row["manual_discount_mode"] = serde_json::json!("percentage");
        row["manual_discount_value"] = serde_json::json!(0);
        if row.get("manualDiscountMode").is_some() {
            row["manualDiscountMode"] = serde_json::json!("percentage");
        }
        return Some(repaired);
    }
    let mode = mode?;
    if !matches!(mode.as_str(), "percentage" | "fixed")
        || manual < 0.0
        || coupon < 0
        || discount > subtotal
        || total != subtotal - discount + fees
        || discount - coupon
            <= crate::money::discount_cents(&mode, manual, Cents::new(subtotal)).as_i64()
    {
        return None;
    }

    let mut repaired = payload.clone();
    let row = if repaired.get("orderData").is_some() {
        &mut repaired["orderData"]
    } else {
        &mut repaired
    };
    for (mode_key, value_key) in [
        ("manual_discount_mode", "manual_discount_value"),
        ("manualDiscountMode", "manualDiscountValue"),
    ] {
        if row.get(mode_key).is_some() {
            row[mode_key] = serde_json::json!("fixed");
            row[value_key] = serde_json::json!(Cents::new(discount - coupon).to_f64_dp2());
        }
    }
    for key in ["manual_discount_value_cents", "manualDiscountValueCents"] {
        if row.get(key).is_some() {
            row[key] = serde_json::json!(discount - coupon);
        }
    }
    Some(repaired)
}

fn retry_failed_legacy_order_insert_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let select_sql = format!(
        "SELECT id, record_id, operation, data, error_message
             FROM parity_sync_queue
             WHERE table_name = 'orders'
               AND {generic_owner}
               AND status = 'failed'
               AND error_message IS NOT NULL"
    );
    let mut stmt = conn
        .prepare(&select_sql)
        .map_err(|e| format!("sync_queue retry_failed_legacy_order_insert_items prepare: {e}"))?;
    let candidates: Vec<(String, String, String, String, String)> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(|e| format!("sync_queue retry_failed_legacy_order_insert_items query: {e}"))?
        .filter_map(|row| row.ok())
        .collect();

    let mut queue_ids = Vec::new();
    let mut repaired = 0;
    for (queue_id, record_id, operation, payload_raw, error_message) in candidates {
        if queue_ids.len() + repaired >= limit {
            break;
        }
        if operation == "INSERT"
            && (error_message == HTTP_500_SERVER_ERROR
                || monetary_500_since(&error_message).is_some()
                || error_message
                    .to_ascii_lowercase()
                    .contains("total mismatch"))
        {
            if let Some(data) = serde_json::from_str::<Value>(&payload_raw)
                .ok()
                .as_ref()
                .and_then(queued_reward_discount)
            {
                let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
                repaired += conn.execute(
                    &format!("UPDATE parity_sync_queue SET data=?1, status='pending', attempts=0,
                              error_message=NULL, next_retry_at=NULL, last_attempt=NULL, retry_delay_ms=?2
                              WHERE id=?3 AND data=?4 AND status='failed' AND organization_id=?5
                              AND {generic_owner} AND {not_set_aside}"),
                    params![data.to_string(), DEFAULT_INITIAL_RETRY_DELAY_MS, queue_id, payload_raw,
                        runtime_credential(conn, "organization_id")],
                ).map_err(|e| format!("repair queued sale discount: {e}"))?;
            }
            continue;
        }
        if !is_retryable_legacy_order_insert_error(&error_message) {
            continue;
        }

        let payload = serde_json::from_str::<Value>(&payload_raw)
            .unwrap_or_else(|_| Value::Object(Map::new()));
        if operation.eq_ignore_ascii_case("INSERT")
            && build_order_insert_body(conn, record_id.as_str(), &payload).is_err()
        {
            continue;
        }
        if !operation.eq_ignore_ascii_case("INSERT") && !operation.eq_ignore_ascii_case("UPDATE") {
            continue;
        }

        queue_ids.push(queue_id);
    }

    let mut result = requeue_failed_items(
        conn,
        &queue_ids,
        "Requeued order parity rows after canonical request auto-heal",
    )?;
    result.retried += repaired as i64;
    Ok(result)
}

fn resolve_failed_payment_total_conflict_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let select_sql = format!(
        "SELECT id, record_id, error_message
             FROM parity_sync_queue
             WHERE table_name = 'payments'
               AND {generic_owner}
               AND {not_set_aside}
               AND operation = 'INSERT'
               AND status = 'failed'
               AND error_message IS NOT NULL
             ORDER BY created_at ASC"
    );
    let mut stmt = conn.prepare(&select_sql).map_err(|e| {
        format!("sync_queue resolve_failed_payment_total_conflict_items prepare: {e}")
    })?;

    let candidates: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|e| format!("sync_queue resolve_failed_payment_total_conflict_items query: {e}"))?
        .filter_map(|row| row.ok())
        .collect();

    let mut resolved = 0_i64;
    let resolved_at = Utc::now().to_rfc3339();

    for (queue_id, payment_id, error_message) in candidates {
        if resolved as usize >= limit {
            break;
        }
        if resolve_payment_total_conflict_parity_row_with_conn(
            conn,
            queue_id.as_str(),
            payment_id.as_str(),
            error_message.as_str(),
            resolved_at.as_str(),
        )? {
            resolved += 1;
        }
    }

    if resolved > 0 {
        info!(
            retried = resolved,
            "Resolved stale parity payment rows blocked by payment total conflicts"
        );
    }

    Ok(RetryItemsResult { retried: resolved })
}

fn retry_failed_customer_address_not_found_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let select_sql = format!(
        "SELECT id, record_id, data, error_message
             FROM parity_sync_queue
             WHERE table_name = 'customer_addresses'
               AND {generic_owner}
               AND operation = 'UPDATE'
               AND status = 'failed'
               AND error_message IS NOT NULL
             ORDER BY created_at ASC"
    );
    let mut stmt = conn.prepare(&select_sql).map_err(|e| {
        format!("sync_queue retry_failed_customer_address_not_found_items prepare: {e}")
    })?;

    let candidates: Vec<(String, String, String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map_err(|e| {
            format!("sync_queue retry_failed_customer_address_not_found_items query: {e}")
        })?
        .filter_map(|row| row.ok())
        .collect();

    let mut queue_ids = Vec::new();
    for (queue_id, record_id, payload_raw, error_message) in candidates {
        if queue_ids.len() >= limit {
            break;
        }
        if !(is_customer_address_not_found_error(&error_message)
            || is_customer_address_missing_street_error(&error_message))
            || !is_local_placeholder_id(record_id.as_str())
        {
            continue;
        }

        let payload = serde_json::from_str::<Value>(&payload_raw)
            .unwrap_or_else(|_| Value::Object(Map::new()));
        let Some(customer_id) = payload
            .get("customer_id")
            .or_else(|| payload.get("customerId"))
            .and_then(Value::as_str)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        else {
            continue;
        };

        let hydrated_payload = merge_customer_address_payload_for_recreate(
            conn,
            customer_id.as_str(),
            record_id.as_str(),
            &payload,
        );
        if !has_customer_address_street(&hydrated_payload) {
            continue;
        }

        let update_sql = format!(
            "UPDATE parity_sync_queue
             SET data = ?1
             WHERE id = ?2
               AND status = 'failed'
               AND table_name = 'customer_addresses'
               AND {generic_owner}"
        );
        conn.execute(
            &update_sql,
            params![hydrated_payload.to_string(), queue_id.as_str()],
        )
        .map_err(|e| {
            format!("sync_queue retry_failed_customer_address_not_found_items hydrate: {e}")
        })?;
        queue_ids.push(queue_id);
    }

    requeue_failed_items(
        conn,
        &queue_ids,
        "Requeued stale customer address parity rows after cache-backed recreate auto-heal",
    )
}

#[derive(Debug, Clone, Copy, Default)]
struct CustomerAddressDefaultRecoveryGuard {
    attempts: i64,
    last_probe_at: Option<chrono::DateTime<Utc>>,
}

fn customer_address_default_recovery_guard_key(queue_id: &str) -> String {
    format!(
        "{}.v{}:{}",
        CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_ID,
        CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_VERSION,
        queue_id
    )
}

/// Reads the persisted probe guard for one queue row. Backed by
/// `local_settings` (via `db::get_setting`), so the attempt count and last
/// probe time survive an app restart -- a fresh process must not reset the
/// cooldown/cap for a row it has already probed.
fn read_customer_address_default_recovery_guard(
    conn: &Connection,
    queue_id: &str,
) -> CustomerAddressDefaultRecoveryGuard {
    // Missing state is a first probe; malformed state or a read failure closes
    // automatic recovery instead of accidentally replenishing its budget.
    let blocked = CustomerAddressDefaultRecoveryGuard {
        attempts: CUSTOMER_ADDRESS_DEFAULT_RECOVERY_MAX_PROBES,
        last_probe_at: None,
    };
    let raw: Option<String> = match conn.query_row(
        "SELECT setting_value FROM local_settings WHERE setting_category = ?1 AND setting_key = ?2",
        params![CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY,
                customer_address_default_recovery_guard_key(queue_id)], |row| row.get(0)
    ).optional() {
        Ok(raw) => raw,
        Err(_) => return blocked,
    };
    let Some(raw) = raw else {
        return CustomerAddressDefaultRecoveryGuard::default();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return blocked;
    };
    let Some(attempts) = parsed
        .get("attempts")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
    else {
        return blocked;
    };
    let last_probe_at = parsed
        .get("lastProbeAt")
        .and_then(Value::as_str)
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    if parsed.get("recipeId").and_then(Value::as_str)
        != Some(CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_ID)
        || parsed.get("recipeVersion").and_then(Value::as_i64)
            != Some(CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_VERSION)
        || last_probe_at.is_none()
    {
        return blocked;
    }
    CustomerAddressDefaultRecoveryGuard {
        attempts,
        last_probe_at,
    }
}

fn write_customer_address_default_recovery_guard(
    conn: &Connection,
    queue_id: &str,
    guard: CustomerAddressDefaultRecoveryGuard,
) -> Result<(), String> {
    let payload = serde_json::json!({
        "recipeId": CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_ID,
        "recipeVersion": CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_VERSION,
        "attempts": guard.attempts,
        "lastProbeAt": guard.last_probe_at.map(|value| value.to_rfc3339()),
    });
    db::set_setting(
        conn,
        CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY,
        &customer_address_default_recovery_guard_key(queue_id),
        &payload.to_string(),
    )
}

/// Bounded, cooldown-gated recovery for the *known* customer-address
/// default-switch failure signature (see
/// `is_customer_address_default_write_conflict_error`). Unlike the other
/// `retry_failed_*_limited` helpers in this module, this recipe schedules at
/// most one probe per persisted cooldown window and stops issuing probes
/// once its total cap is spent -- exhausting the queue's normal retry budget
/// must never turn into a tight requeue loop. Manual retry
/// (`retry_item`/`renderer_retry_item`) stays available regardless of this
/// recipe's own cap. The row's payload is never rewritten: only queue
/// status/attempts/error bookkeeping is reset, exactly like a manual retry,
/// so success still requires an authoritative server acknowledgement.
fn retry_failed_customer_address_default_conflict_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    retry_customer_address_default_conflict_items_targeted(conn, limit, None)
}

pub(crate) fn schedule_customer_address_default_retry(
    conn: &Connection,
    target: &str,
) -> Result<RetryItemsResult, String> {
    retry_customer_address_default_conflict_items_targeted(conn, 1, Some(target))
}

fn retry_customer_address_default_conflict_items_targeted(
    conn: &Connection,
    limit: usize,
    target: Option<&str>,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let organization_id = infer_organization_id(conn, &Value::Null);
    if organization_id == "pending-org" {
        return Ok(RetryItemsResult { retried: 0 });
    }
    retry_transaction(conn, |conn| {
        let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
        let select_sql = format!(
            "SELECT id, error_message, json_object(
                'status', status, 'attempts', attempts,
                'error_message', 'CUSTOMER_ADDRESS_DEFAULT_CONFLICT', 'errorMessageRedacted', json('true'),
                'next_retry_at', next_retry_at, 'last_attempt', last_attempt,
                'retry_delay_ms', retry_delay_ms)
             FROM parity_sync_queue WHERE table_name = 'customer_addresses'
               AND {generic_owner} AND (?2 IS NULL OR id=?2) AND module_type = 'customers' AND organization_id = ?1
               AND json_valid(data) AND json_type(data) = 'object'
               AND coalesce(json_extract(data, '$.is_default'), json_extract(data, '$.isDefault')) = 1
               AND NOT EXISTS (SELECT 1 FROM json_each(data) WHERE key IN
                   ('total', 'subtotal', 'tax', 'discount_amount', 'payment_amount', 'refund_amount',
                    'amount', 'price', 'unit_price', 'order_total', 'grand_total', 'tip', 'tip_amount',
                    'privacy_redacted', 'privacyRedacted', 'erased_at', 'deleted_at'))
               AND operation IN ('INSERT', 'UPDATE') AND status = 'failed'
               AND error_message IS NOT NULL ORDER BY created_at ASC"
        );
        let mut stmt = conn.prepare(&select_sql).map_err(|e| e.to_string())?;
        let candidates = stmt
            .query_map(params![organization_id, target], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(stmt);
        let now = Utc::now();
        let mut retried = 0;
        for (queue_id, error_message, preimage) in candidates {
            if retried as usize >= limit {
                break;
            }
            if !is_eligible_customer_address_default_failure(&error_message) {
                continue;
            }
            let guard = read_customer_address_default_recovery_guard(conn, &queue_id);
            if guard.attempts >= CUSTOMER_ADDRESS_DEFAULT_RECOVERY_MAX_PROBES
                || guard.last_probe_at.is_some_and(|last| {
                    now.signed_duration_since(last)
                        < ChronoDuration::seconds(CUSTOMER_ADDRESS_DEFAULT_RECOVERY_COOLDOWN_SECS)
                })
            {
                continue;
            }

            let audit_id = Uuid::new_v4().to_string();
            // Metadata-only recovery: capture every field we change before the
            // mutation in this same IMMEDIATE transaction. Native replay owns a
            // Connection, not DatabaseState; no unlocked full-DB snapshot seam.
            // Business payload/financial rows are untouched. The error preimage
            // is normalized to the known code, so SQL key values cannot expose
            // personal data in either the local snapshot or support audit.
            db::set_setting(
                conn,
                CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY,
                &format!("preimage:{audit_id}"),
                &preimage,
            )?;
            let payload = serde_json::json!({"outcome": "pending", "queueId": queue_id,
                "attempt": guard.attempts + 1, "snapshotKind": "retry_bookkeeping",
                "snapshotKey": format!("preimage:{audit_id}")});
            let payload = crate::incident_reporting::recipe_audit_scope(conn, payload);
            conn.execute("INSERT INTO recovery_action_log
                (id, action_id, issue_code, recipe_id, recipe_version, entity_type, entity_id,
                 success, message, payload_json)
                VALUES (?1, 'auto_retry', 'CUSTOMER_ADDRESS_DEFAULT_CONFLICT', ?2, ?3,
                    'parity_sync_queue', ?4, 0, 'Retry scheduled; server confirmation pending', ?5)",
                params![audit_id, CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_ID,
                    CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_VERSION, queue_id, payload.to_string()])
                .map_err(|e| e.to_string())?;
            write_customer_address_default_recovery_guard(
                conn,
                &queue_id,
                CustomerAddressDefaultRecoveryGuard {
                    attempts: guard.attempts + 1,
                    last_probe_at: Some(now),
                },
            )?;
            conn.execute(
                "UPDATE parity_sync_queue SET status = 'pending', attempts = 0,
                error_message = NULL, next_retry_at = NULL, last_attempt = NULL, retry_delay_ms = ?1
                WHERE id = ?2 AND status = 'failed' AND organization_id = ?3",
                params![DEFAULT_INITIAL_RETRY_DELAY_MS, queue_id, organization_id],
            )
            .map_err(|e| e.to_string())?;
            retried += 1;
        }
        Ok(RetryItemsResult { retried })
    })
}

/// Called only inside the live-claim transaction. Scheduling or deleting a row
/// elsewhere is deliberately not confirmation of this recipe's server write.
fn record_customer_address_default_recovery_outcome(
    conn: &Connection,
    queue_id: &str,
    outcome: &str,
) -> Result<(), String> {
    if db::get_setting(
        conn,
        CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY,
        &customer_address_default_recovery_guard_key(queue_id),
    )
    .is_none()
    {
        return Ok(());
    }
    let message = match outcome {
        "resolved" => "Server confirmed the customer address write",
        "failed" => "Server rejected the retry; customer address remains unsaved",
        _ => "Retry outcome unknown; server confirmation required",
    };
    conn.execute(
        "UPDATE recovery_action_log SET success = ?1, message = ?2,
        payload_json = json_set(payload_json, '$.outcome', ?3, '$.verifiedAt', ?4)
        WHERE recipe_id = ?5 AND entity_type = 'parity_sync_queue' AND entity_id = ?6
          AND id = (SELECT id FROM recovery_action_log WHERE recipe_id = ?5
              AND entity_type = 'parity_sync_queue' AND entity_id = ?6 ORDER BY rowid DESC LIMIT 1)
          AND json_extract(payload_json, '$.outcome') IN ('pending', 'unknown', 'failed')",
        params![
            i64::from(outcome == "resolved"),
            message,
            outcome,
            Utc::now().to_rfc3339(),
            CUSTOMER_ADDRESS_DEFAULT_RECOVERY_RECIPE_ID,
            queue_id
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// True when an admin replay failed because a `restaurant_table_sessions`
/// UPDATE/DELETE was routed through an obsolete local-placeholder path.
///
/// These rows predate `prepare_table_session_request` learning to either defer
/// until the remote session UUID is known or consume paid/completed orphan
/// closes locally. Requeuing them lets the new path take over instead of
/// leaving a permanently `failed` row that keeps tripping queue-age warnings.
fn is_table_session_local_placeholder_uuid_error(error: &str) -> bool {
    let normalized = error.to_ascii_lowercase();
    (normalized.contains("invalid input syntax for type uuid")
        && normalized.contains(LOCAL_TABLE_SESSION_PREFIX))
        || normalized.contains("http 405")
        || normalized.contains("method not allowed")
}

fn retry_failed_table_session_local_placeholder_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let select_sql = format!(
        "SELECT id, record_id, operation, error_message
             FROM parity_sync_queue
             WHERE table_name = 'restaurant_table_sessions'
               AND {generic_owner}
               AND status = 'failed'
               AND error_message IS NOT NULL
             ORDER BY created_at ASC"
    );
    let mut stmt = conn.prepare(&select_sql).map_err(|e| {
        format!("sync_queue retry_failed_table_session_local_placeholder_items prepare: {e}")
    })?;

    let candidates: Vec<(String, String, String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map_err(|e| {
            format!("sync_queue retry_failed_table_session_local_placeholder_items query: {e}")
        })?
        .filter_map(|row| row.ok())
        .collect();

    let mut queue_ids = Vec::new();
    for (queue_id, record_id, operation, error_message) in candidates {
        if queue_ids.len() >= limit {
            break;
        }
        // Only UPDATE/DELETE rows can carry the renderer's session-id key; INSERT
        // rows post to the collection endpoint and never hit the uuid path.
        if !(operation.eq_ignore_ascii_case("UPDATE") || operation.eq_ignore_ascii_case("DELETE")) {
            continue;
        }
        if local_table_session_order_id(record_id.as_str()).is_none() {
            continue;
        }
        if !is_table_session_local_placeholder_uuid_error(error_message.as_str()) {
            continue;
        }
        queue_ids.push(queue_id);
    }

    requeue_failed_items(
        conn,
        &queue_ids,
        "Requeued table session rows after local placeholder id routing fix",
    )
}

fn is_invalid_fiscal_issued_at_error(error: &str) -> bool {
    let normalized = error.to_ascii_lowercase();
    let compact: String = normalized
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect();
    compact.contains("invalidfiscalreceiptinput")
        && normalized.contains("issuedat")
        && normalized.contains("datetime")
}

fn normalize_fiscal_request_payload(payload: &Value) -> Value {
    let mut normalized = payload.clone();
    let Some(object) = normalized.as_object_mut() else {
        return normalized;
    };

    let issued_at = object
        .get("issuedAt")
        .or_else(|| object.get("issued_at"))
        .and_then(Value::as_str)
        .map(crate::fiscal::payload_builder::normalize_issued_at);

    if let Some(issued_at) = issued_at {
        object.insert("issuedAt".to_string(), Value::String(issued_at));
    }

    normalized
}

fn retry_failed_invalid_fiscal_issued_at_items_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }

    if resolve_request_terminal_id(conn, &Value::Object(Map::new())).is_none() {
        return Ok(RetryItemsResult { retried: 0 });
    }

    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    // A set-aside receipt keeps its payload untouched (Ω4).
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let select_sql = format!(
        "SELECT id, data, error_message
             FROM parity_sync_queue
             WHERE module_type = 'fiscal'
               AND {generic_owner}
               AND {not_set_aside}
               AND status = 'failed'
               AND error_message IS NOT NULL
             ORDER BY created_at ASC"
    );
    let mut stmt = conn.prepare(&select_sql).map_err(|e| {
        format!("sync_queue retry_failed_invalid_fiscal_issued_at_items prepare: {e}")
    })?;

    let candidates: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|e| format!("sync_queue retry_failed_invalid_fiscal_issued_at_items query: {e}"))?
        .filter_map(|row| row.ok())
        .collect();

    let mut queue_ids = Vec::new();
    for (queue_id, payload_raw, error_message) in candidates {
        if queue_ids.len() >= limit {
            break;
        }
        if !is_invalid_fiscal_issued_at_error(&error_message) {
            continue;
        }

        let Ok(payload) = serde_json::from_str::<Value>(&payload_raw) else {
            continue;
        };
        let normalized_payload = normalize_fiscal_request_payload(&payload);
        let update_sql = format!(
            "UPDATE parity_sync_queue
             SET data = ?1
             WHERE id = ?2
               AND status = 'failed'
               AND module_type = 'fiscal'
               AND {generic_owner}"
        );
        conn.execute(
            &update_sql,
            params![normalized_payload.to_string(), queue_id.as_str()],
        )
        .map_err(|e| {
            format!("sync_queue retry_failed_invalid_fiscal_issued_at_items normalize: {e}")
        })?;
        queue_ids.push(queue_id);
    }

    requeue_failed_items(
        conn,
        &queue_ids,
        "Requeued fiscal parity rows after issuedAt datetime normalization",
    )
}

fn is_store_menu_table(table: &str) -> bool {
    matches!(
        table,
        "menu_categories" | "menu_subcategories" | "menu_ingredients" | "menu_combos"
    )
}

fn store_menu_queue_scope(conn: &Connection) -> Value {
    serde_json::json!({
        "organization_id": runtime_credential(conn, "organization_id"),
        "branch_id": runtime_credential(conn, "branch_id"),
        "terminal_id": runtime_credential(conn, "terminal_id"),
    })
}

pub fn enqueue_payload_item(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    operation: &str,
    payload: &Value,
    priority: Option<i64>,
    module_type: Option<&str>,
    conflict_strategy: Option<&str>,
    version: Option<i64>,
) -> Result<String, String> {
    enqueue_payload_item_with_scope(
        conn,
        table_name,
        record_id,
        operation,
        payload,
        priority,
        module_type,
        conflict_strategy,
        version,
        None,
        None,
    )
}

/// Openings and their handoff use the ordinary shift queue. A support
/// opening already has its organization from the observed terminal scope.
pub(crate) fn enqueue_shift_payload(
    conn: &Connection,
    record_id: &str,
    operation: &str,
    payload: &Value,
    support_organization_id: Option<&str>,
) -> Result<String, String> {
    enqueue_payload_item_with_scope(
        conn,
        "staff_shifts",
        record_id,
        operation,
        payload,
        Some(1),
        Some("shifts"),
        Some("manual"),
        Some(1),
        None,
        support_organization_id,
    )
}

/// Enqueue the usual catalogue update. Support supplies a verified local
/// scope and a durable step id, including while rehearsing on a scratch copy.
pub(crate) fn enqueue_menu_availability(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    payload: &Value,
    support: Option<(&Value, &str)>,
) -> Result<String, String> {
    enqueue_payload_item_with_scope(
        conn,
        table_name,
        record_id,
        "UPDATE",
        payload,
        Some(0),
        Some("catalog"),
        Some("manual"),
        Some(1),
        support,
        None,
    )
}

fn enqueue_payload_item_with_scope(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    operation: &str,
    payload: &Value,
    priority: Option<i64>,
    module_type: Option<&str>,
    conflict_strategy: Option<&str>,
    version: Option<i64>,
    support: Option<(&Value, &str)>,
    organization_id: Option<&str>,
) -> Result<String, String> {
    let mut payload = payload.clone();
    if is_store_menu_table(table_name) {
        let scope =
            support.map_or_else(|| store_menu_queue_scope(conn), |(scope, _)| scope.clone());
        if scope["branch_id"].is_string() {
            if payload.get("_menu_scope").is_some_and(|old| *old != scope)
                || payload
                    .get("branch_id")
                    .is_some_and(|branch| *branch != scope["branch_id"])
            {
                return Err("MENU_STORE_SCOPE_MISMATCH".into());
            }
            payload["branch_id"] = scope["branch_id"].clone();
            payload["_menu_scope"] = scope;
        }
    }
    let organization_id = match support {
        Some((scope, _)) => scope["organization_id"]
            .as_str()
            .ok_or("MENU_STORE_SCOPE_MISMATCH")?
            .to_owned(),
        None => {
            organization_id.map_or_else(|| infer_organization_id(conn, &payload), str::to_owned)
        }
    };
    let input = EnqueueInput {
        table_name: table_name.to_string(),
        record_id: record_id.to_string(),
        operation: operation.to_string(),
        data: payload.to_string(),
        organization_id,
        priority,
        module_type: module_type.map(ToString::to_string),
        conflict_strategy: conflict_strategy.map(ToString::to_string),
        version,
    };
    in_own_transaction(conn, |conn| {
        let sale = matches!(
            (table_name, operation),
            ("orders" | "payments", "INSERT")
                | ("driver_earnings" | "staff_shifts", "INSERT" | "UPDATE")
        ) || (table_name == "orders"
            && operation == "UPDATE"
            && payload.get("paymentStatus").is_some());
        enqueue_with_scope(conn, &input, support.map(|(_, id)| id), sale)
    })
}

pub fn clear_unsynced_items(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
) -> Result<usize, String> {
    let predicate = unsynced_item_predicate();
    conn.execute(
        &format!("DELETE FROM parity_sync_queue WHERE {predicate}"),
        params![table_name, record_id],
    )
    .map_err(|e| format!("sync_queue clear_unsynced_items: {e}"))
}

pub(crate) fn support_count_queue_replacements(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    organization_id: &str,
) -> rusqlite::Result<Option<u64>> {
    let predicate = unsynced_item_predicate();
    conn.query_row(
        &format!(
            "SELECT count(*), COALESCE(SUM(organization_id IS NOT ?3), 0)
            FROM parity_sync_queue WHERE {predicate}"
        ),
        params![table_name, record_id, organization_id],
        |row| {
            let count = row.get(0)?;
            let foreign: u64 = row.get(1)?;
            Ok((foreign == 0).then_some(count))
        },
    )
}

fn unsynced_item_predicate() -> String {
    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let gift_close_bound = gift_close_bound_predicate("parity_sync_queue");
    // A set-aside row is never deleted: a replacement queues beside it.
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    format!(
        "table_name = ?1 AND record_id = ?2
           AND {generic_owner}
           AND NOT {gift_close_bound}
           AND {not_set_aside}
           AND status IN ('pending', 'failed', 'conflict')"
    )
}

/// Dequeue the next item to process (highest priority first, then oldest).
///
/// Returns `None` if the queue is empty or all items are scheduled for later.
/// Only considers items with status `pending` whose `next_retry_at` has passed.
fn map_internal_queue_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncQueueItem> {
    Ok(SyncQueueItem {
        id: row.get(0)?,
        table_name: row.get(1)?,
        record_id: row.get(2)?,
        operation: row.get(3)?,
        data: row.get(4)?,
        organization_id: row.get(5)?,
        created_at: row.get(6)?,
        attempts: row.get(7)?,
        last_attempt: row.get(8)?,
        error_message: row.get(9)?,
        next_retry_at: row.get(10)?,
        retry_delay_ms: row.get(11)?,
        priority: row.get(12)?,
        module_type: row.get(13)?,
        conflict_strategy: row.get(14)?,
        version: row.get(15)?,
        claim_generation: row.get(16)?,
        status: row.get(17)?,
    })
}

pub fn dequeue(conn: &Connection) -> Result<Option<SyncQueueItem>, String> {
    dequeue_with_quarantine_count(conn).map(|(item, _)| item)
}

/// Atomically quarantine semantic repair-owner lookalikes and claim the next
/// safe item. `BEGIN IMMEDIATE` closes the former two-statement insertion gap:
/// another SQLite writer can insert only before this transaction starts or
/// after its claim commits. The affected-row count is returned so the batch
/// result cannot report success after silently parking newly discovered work.
fn dequeue_with_quarantine_count(
    conn: &Connection,
) -> Result<(Option<SyncQueueItem>, i64), String> {
    dequeue_due_by_with_quarantine_count(conn, None)
}

/// [`dequeue_with_quarantine_count`] limited to rows due by `due_by` (an
/// RFC 3339 instant; `None` = now). A queue pass passes its own start, so it
/// claims each row at most once: a row it reschedules (a parent wait, a
/// transport backoff) waits for the next pass instead of being claimed again
/// in this one. Without it a pass slower than the 15 s parent-wait recheck
/// (a few hundred waiting rows offline at 20,000 rows) re-claimed its own
/// waiting rows forever and never returned (measured 13/10/2026).
fn dequeue_due_by_with_quarantine_count(
    conn: &Connection,
    due_by: Option<&str>,
) -> Result<(Option<SyncQueueItem>, i64), String> {
    dequeue_due_by_with_repair_gate(conn, due_by, true)
}

/// [`dequeue_due_by_with_quarantine_count`] that claims a canonical repair
/// row only when `include_repair` is set, which the queue pass does only
/// while it holds a repair lease. Otherwise repair rows are skipped and stay
/// pending untouched: no claim, no attempt, no dead letter.
fn dequeue_due_by_with_repair_gate(
    conn: &Connection,
    due_by: Option<&str>,
    include_repair: bool,
) -> Result<(Option<SyncQueueItem>, i64), String> {
    retry_transaction(conn, |conn| {
        let table_quarantined = quarantine_existing_refused_table_batches(conn)? as i64;
        crate::group_scope::set_aside_unclaimable(conn)?;
        let quarantined = quarantine_reserved_repair_lookalikes(conn)? + table_quarantined;
        claim_next_internal_item(conn, due_by, include_repair).map(|item| (item, quarantined))
    })
}

/// Whether any canonical repair row is waiting to be claimed. The queue pass
/// asks once, so a terminal without Repairs never pays for a repair lease
/// per item.
pub(crate) fn has_pending_canonical_repair_rows(conn: &Connection) -> Result<bool, String> {
    let canonical = canonical_repair_owner_predicate("parity_sync_queue");
    conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1 FROM parity_sync_queue
                  WHERE status = 'pending' AND {canonical}
             )"
        ),
        [],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue repair rows: {e}"))
}

/// Repair rows parked because nobody on shift had the right to send them
/// (`mark_repair_prerequisite`) are due now that a right has arrived. Only
/// their retry time changes; a row parked for another reason keeps it.
pub(crate) fn release_rows_waiting_for_repair_right(conn: &Connection) -> Result<usize, String> {
    let canonical = canonical_repair_owner_predicate("parity_sync_queue");
    conn.execute(
        &format!(
            "UPDATE parity_sync_queue
                SET next_retry_at = NULL
              WHERE status = 'pending' AND next_retry_at IS NOT NULL AND {canonical}
                AND error_message IN (
                    'REPAIR_ACTOR_ATTESTATION_REQUIRED', 'REPAIR_ACTOR_ATTESTATION_INVALID',
                    'REPAIR_ACTOR_EXPIRED', 'REPAIR_ACTOR_MISMATCH', 'REPAIR_EXPIRED_SESSION',
                    'REPAIR_PERMISSION_DENIED', 'REPAIR_STAFF_SESSION_REQUIRED',
                    'STAFF_SESSION_INVALID'
                )"
        ),
        [],
    )
    .map_err(|e| format!("sync_queue release repair rows: {e}"))
}

// A later close must not make the older revision impossible to prove.
fn drawer_revision_ready(alias: &str) -> String {
    format!("({alias}.table_name <> 'staff_shifts' OR {alias}.operation <> 'UPDATE'
        OR json_type(CASE WHEN json_valid({alias}.data) THEN {alias}.data END, '$.cashDrawer') IS NULL
        OR NOT EXISTS (
            SELECT 1 FROM parity_sync_queue prior
            WHERE prior.table_name='staff_shifts' AND prior.operation='UPDATE'
              AND prior.organization_id={alias}.organization_id
              AND prior.record_id={alias}.record_id AND prior.rowid < {alias}.rowid
              AND prior.status IN ('pending','processing','failed','conflict')
              AND json_type(CASE WHEN json_valid(prior.data) THEN prior.data END, '$.cashDrawer')='object'
        ))")
}

fn claim_next_internal_item(
    conn: &Connection,
    due_by: Option<&str>,
    include_repair: bool,
) -> Result<Option<SyncQueueItem>, String> {
    let now = Utc::now().to_rfc3339();
    let revision_ready = drawer_revision_ready("candidate");
    let candidate_generic = semantic_generic_nonfinancial_owner_predicate("candidate");
    let claim_generic = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let claim_canonical = canonical_repair_owner_predicate("parity_sync_queue");
    let unsafe_reserved = semantic_reserved_repair_owner_predicate("unsafe_repair");
    let unsafe_canonical = canonical_repair_owner_predicate("unsafe_repair");
    let table_order = format!(
        "({}) AND ({})",
        table_mutation_dispatch_predicate("candidate"),
        crate::group_scope::queue_predicate("candidate")
    );
    // A row a manager set aside is never sent on its own (Ω4), whatever its
    // status became.
    let not_set_aside = set_aside_exclusion_sql("candidate");
    let sql = format!(
        "UPDATE parity_sync_queue
            SET status = 'processing',
                last_attempt = ?1,
                claim_generation = claim_generation + 1
          WHERE id = (
                SELECT candidate.id
                 FROM parity_sync_queue AS candidate
                 WHERE candidate.status = 'pending'
                   AND {table_order}
                   AND {not_set_aside}
                   AND {revision_ready}
                   AND (
                        candidate.next_retry_at IS NULL
                        OR julianday(candidate.next_retry_at) <= julianday(COALESCE(?2, 'now'))
                   )
                   AND (
                        {candidate_generic}
                        OR (
                            ?3
                            AND COALESCE(candidate.module_type, '') = 'repairs'
                            AND candidate.table_name IN ('repairs', 'repair_attachments')
                            AND
                            candidate.repair_aggregate_id IS NOT NULL
                            AND length(candidate.repair_aggregate_id) = 36
                            AND substr(candidate.repair_aggregate_id, 9, 1) = '-'
                            AND substr(candidate.repair_aggregate_id, 14, 1) = '-'
                            AND substr(candidate.repair_aggregate_id, 19, 1) = '-'
                            AND substr(candidate.repair_aggregate_id, 24, 1) = '-'
                            AND length(replace(candidate.repair_aggregate_id, '-', '')) = 32
                            AND replace(candidate.repair_aggregate_id, '-', '')
                                NOT GLOB '*[^0-9a-f]*'
                            AND lower(candidate.repair_aggregate_id)
                                = candidate.repair_aggregate_id
                            AND candidate.operation = 'INSERT'
                            AND candidate.conflict_strategy = 'manual'
                            AND candidate.version BETWEEN 0 AND 9007199254740991
                            AND length(candidate.organization_id) = 36
                            AND substr(candidate.organization_id, 9, 1) = '-'
                            AND substr(candidate.organization_id, 14, 1) = '-'
                            AND substr(candidate.organization_id, 19, 1) = '-'
                            AND substr(candidate.organization_id, 24, 1) = '-'
                            AND length(replace(candidate.organization_id, '-', '')) = 32
                            AND replace(candidate.organization_id, '-', '')
                                NOT GLOB '*[^0-9a-f]*'
                            AND lower(candidate.organization_id) = candidate.organization_id
                            AND length(candidate.record_id) = 36
                            AND substr(candidate.record_id, 9, 1) = '-'
                            AND substr(candidate.record_id, 14, 1) = '-'
                            AND substr(candidate.record_id, 19, 1) = '-'
                            AND substr(candidate.record_id, 24, 1) = '-'
                            AND length(replace(candidate.record_id, '-', '')) = 32
                            AND replace(candidate.record_id, '-', '')
                                NOT GLOB '*[^0-9a-f]*'
                            AND lower(candidate.record_id) = candidate.record_id
                            AND (
                                (candidate.table_name = 'repairs'
                                 AND candidate.record_id = candidate.repair_aggregate_id)
                                OR (
                                    candidate.table_name = 'repair_attachments'
                                    AND (
                                        SELECT COUNT(*)
                                          FROM repair_attachment_staging AS staging
                                         WHERE staging.organization_id = candidate.organization_id
                                           AND staging.attachment_id = candidate.record_id
                                           AND staging.operation_id = candidate.id
                                           AND staging.queue_id = candidate.id
                                           AND staging.expected_version = candidate.version
                                           AND staging.repair_id = candidate.repair_aggregate_id
                                           AND staging.state = 'queued'
                                    ) = 1
                                )
                            )
                            AND NOT EXISTS (
                                SELECT 1
                                  FROM parity_sync_queue AS unsafe_repair
                                 WHERE unsafe_repair.organization_id = candidate.organization_id
                                   AND unsafe_repair.id <> candidate.id
                                   AND unsafe_repair.status IN (
                                        'pending', 'processing', 'failed', 'conflict'
                                   )
                                   AND {unsafe_reserved}
                                   AND NOT (
                                        {unsafe_canonical}
                                        AND unsafe_repair.repair_aggregate_id IS NOT NULL
                                        AND length(unsafe_repair.repair_aggregate_id) = 36
                                        AND substr(unsafe_repair.repair_aggregate_id, 9, 1) = '-'
                                        AND substr(unsafe_repair.repair_aggregate_id, 14, 1) = '-'
                                        AND substr(unsafe_repair.repair_aggregate_id, 19, 1) = '-'
                                        AND substr(unsafe_repair.repair_aggregate_id, 24, 1) = '-'
                                        AND length(replace(
                                            unsafe_repair.repair_aggregate_id, '-', ''
                                        )) = 32
                                        AND replace(
                                            unsafe_repair.repair_aggregate_id, '-', ''
                                        ) NOT GLOB '*[^0-9a-f]*'
                                        AND lower(unsafe_repair.repair_aggregate_id)
                                            = unsafe_repair.repair_aggregate_id
                                   )
                            )
                            AND NOT EXISTS (
                                SELECT 1
                                  FROM parity_sync_queue AS blocker
                                 WHERE blocker.organization_id = candidate.organization_id
                                   AND blocker.repair_aggregate_id = candidate.repair_aggregate_id
                                   AND blocker.id <> candidate.id
                                   AND COALESCE(blocker.module_type, '') = 'repairs'
                                   AND blocker.table_name IN ('repairs', 'repair_attachments')
                                   AND (
                                        blocker.status IN ('processing', 'conflict')
                                        OR (
                                            blocker.status IN ('pending', 'failed')
                                            AND (
                                                blocker.version < candidate.version
                                                OR (blocker.version = candidate.version
                                                    AND blocker.created_at < candidate.created_at)
                                                OR (blocker.version = candidate.version
                                                    AND blocker.created_at = candidate.created_at
                                                    AND blocker.id < candidate.id)
                                            )
                                        )
                                   )
                            )
                        )
                   )
                 ORDER BY candidate.priority DESC, candidate.created_at ASC, candidate.id ASC
                 LIMIT 1
          )
            AND status = 'pending'
            AND ({claim_generic} OR (?3 AND {claim_canonical}))
            AND (
                next_retry_at IS NULL
                OR julianday(next_retry_at) <= julianday(COALESCE(?2, 'now'))
            )
        RETURNING id, table_name, record_id, operation, data, organization_id,
                  created_at, attempts, last_attempt, error_message, next_retry_at,
                  retry_delay_ms, priority, COALESCE(module_type, 'orders'),
                  conflict_strategy, version, claim_generation, status"
    );
    conn.query_row(
        &sql,
        params![now, due_by, include_repair],
        map_internal_queue_item,
    )
    .optional()
    .map_err(|e| format!("sync_queue dequeue: {e}"))
}

/// Renderer-facing dequeue. Repair payloads are native-only and must never be
/// returned across the generic IPC boundary, even when they have the highest
/// queue priority.
pub(crate) fn renderer_dequeue(conn: &Connection) -> Result<Option<SyncQueueItem>, String> {
    renderer_dequeue_due_by(conn, None)
}

/// [`renderer_dequeue`] limited to rows due by `due_by` (`None` = now); see
/// [`dequeue_due_by_with_quarantine_count`].
fn renderer_dequeue_due_by(
    conn: &Connection,
    due_by: Option<&str>,
) -> Result<Option<SyncQueueItem>, String> {
    crate::group_scope::set_aside_unclaimable(conn)?;
    let now = Utc::now().to_rfc3339();
    let revision_ready = drawer_revision_ready("candidate");
    let candidate_generic = renderer_visible_owner_predicate("candidate");
    let claim_generic = renderer_visible_owner_predicate("parity_sync_queue");
    let candidate_exclusion = renderer_non_repair_owned_predicate("candidate");
    let claim_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let table_order = format!(
        "({}) AND ({})",
        table_mutation_dispatch_predicate("candidate"),
        crate::group_scope::queue_predicate("candidate")
    );
    let not_set_aside = set_aside_exclusion_sql("candidate");
    let sql = format!(
        "UPDATE parity_sync_queue
         SET status = 'processing', last_attempt = ?1,
             claim_generation = claim_generation + 1
         WHERE id = (
             SELECT candidate.id
             FROM parity_sync_queue candidate
             WHERE candidate.status = 'pending'
                   AND {table_order}
               AND {not_set_aside}
                   AND {revision_ready}
               AND {candidate_generic}
               AND (
                    candidate.next_retry_at IS NULL
                    OR julianday(candidate.next_retry_at) <= julianday(COALESCE(?2, 'now'))
               )
               AND {candidate_exclusion}
             ORDER BY candidate.priority DESC, candidate.created_at ASC, candidate.id ASC
             LIMIT 1
         )
           AND status = 'pending'
           AND {claim_generic}
           AND (
                next_retry_at IS NULL
                OR julianday(next_retry_at) <= julianday(COALESCE(?2, 'now'))
           )
           AND {claim_exclusion}
         RETURNING id, table_name, record_id, operation, data, organization_id,
                   created_at, attempts, last_attempt, error_message, next_retry_at,
                   retry_delay_ms, priority, COALESCE(module_type, 'orders'),
                   conflict_strategy, version, claim_generation, status"
    );
    conn.query_row(&sql, params![now, due_by], |row| {
        Ok(SyncQueueItem {
            id: row.get(0)?,
            table_name: row.get(1)?,
            record_id: row.get(2)?,
            operation: row.get(3)?,
            data: row.get(4)?,
            organization_id: row.get(5)?,
            created_at: row.get(6)?,
            attempts: row.get(7)?,
            last_attempt: row.get(8)?,
            error_message: row.get(9)?,
            next_retry_at: row.get(10)?,
            retry_delay_ms: row.get(11)?,
            priority: row.get(12)?,
            module_type: row.get(13)?,
            conflict_strategy: row.get(14)?,
            version: row.get(15)?,
            claim_generation: row.get(16)?,
            status: row.get(17)?,
        })
    })
    .optional()
    .map_err(|e| format!("sync_queue renderer_dequeue: {e}"))
}

/// Atomically resets and claims one renderer-safe row for a manual retry.
///
/// This deliberately does not fall back to the next FIFO row. The caller must
/// hold its terminal-binding gate for the entire transaction, remote request,
/// and acknowledgement window.
fn renderer_retry_and_dequeue_exact(
    conn: &Connection,
    item_id: &str,
) -> Result<Option<SyncQueueItem>, String> {
    if item_id.trim().is_empty() {
        return Err("PARITY_ITEM_ID_INVALID".to_string());
    }
    retry_transaction(conn, |conn| {
        refuse_terminal_table_retry(conn, item_id)?;
        let semantic_reserved = semantic_reserved_repair_owner_predicate("parity_sync_queue");
        let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
        let ownership_sql = format!(
            "SELECT ({semantic_reserved}), NOT ({ownership_exclusion})
               FROM parity_sync_queue
              WHERE id = ?1"
        );
        let ownership = conn
            .query_row(&ownership_sql, [item_id], |row| {
                Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?))
            })
            .optional()
            .map_err(|error| format!("sync_queue exact renderer retry guard: {error}"))?;
        match ownership {
            Some((true, _)) => return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string()),
            Some((false, true)) => return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".to_string()),
            None => return Ok(None),
            _ => {}
        }

        if !crate::group_scope::queue_item_allowed(conn, item_id)? {
            return Err(
                "SHARED_GROUP_CHANGED: original queued operation is kept for its group".into(),
            );
        }
        if !table_mutation_dispatch_ready(conn, item_id)? {
            return Err("TABLE_MUTATION_BLOCKED: Resolve the earlier original batch item before retrying this suffix.".into());
        }
        // A set-aside row is sent only after a manager undoes the set-aside.
        if queue_row_is_set_aside(conn, item_id)? {
            return Err(PARITY_ITEM_SET_ASIDE.to_string());
        }
        let eligible: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM parity_sync_queue
               WHERE id=?1 AND status IN ('pending','failed')
                 AND COALESCE(error_message,'') NOT LIKE '%UNKNOWN_CONFLICT_REVIEW%')",
                [item_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !eligible {
            return Ok(None);
        }
        let ready: bool = conn
            .query_row(
                &format!(
                    "SELECT {} FROM parity_sync_queue WHERE id=?1",
                    drawer_revision_ready("parity_sync_queue")
                ),
                [item_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !ready {
            return Ok(None);
        }
        audit_transient_schedule(conn, item_id, "exact_renderer_retry")?;
        let now = Utc::now().to_rfc3339();
        let generic_owner = renderer_visible_owner_predicate("parity_sync_queue");
        let sql = format!(
            "UPDATE parity_sync_queue
                SET status = 'processing', attempts = 0, error_message = NULL,
                    next_retry_at = NULL, last_attempt = ?1,
                    retry_delay_ms = ?2, claim_generation = claim_generation + 1
              WHERE id = ?3
                AND status IN ('pending', 'failed')
                AND COALESCE(error_message, '') NOT LIKE '%UNKNOWN_CONFLICT_REVIEW%'
                AND {generic_owner}
                AND {ownership_exclusion}
             RETURNING id, table_name, record_id, operation, data, organization_id,
                       created_at, attempts, last_attempt, error_message, next_retry_at,
                       retry_delay_ms, priority, COALESCE(module_type, 'orders'),
                       conflict_strategy, version, claim_generation, status"
        );
        conn.query_row(
            &sql,
            params![now, DEFAULT_INITIAL_RETRY_DELAY_MS, item_id],
            map_internal_queue_item,
        )
        .optional()
        .map_err(|error| format!("sync_queue exact renderer retry claim: {error}"))
    })
}

fn recover_stale_processing_items(conn: &Connection) -> Result<i64, String> {
    let generic_recovered = recover_stale_non_repair_processing_items(conn)?;
    let lease_modifier = format!("-{} seconds", PROCESSING_LEASE_SECS);
    // Native recovery is deliberately exact-shape only. Semantic lookalikes are
    // excluded here and remain available for the caller's counted quarantine;
    // malformed exact native envelopes stay parked for typed repair recovery.
    let native_recovered = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending', next_retry_at = NULL,
                 claim_generation = claim_generation + 1
             WHERE status = 'processing'
               AND COALESCE(module_type, '') = 'repairs'
               AND table_name IN ('repairs', 'repair_attachments')
               AND operation = 'INSERT'
               AND conflict_strategy = 'manual'
               AND version BETWEEN 0 AND 9007199254740991
               AND length(id) = 36
               AND substr(id, 9, 1) = '-'
               AND substr(id, 14, 1) = '-'
               AND substr(id, 19, 1) = '-'
               AND substr(id, 24, 1) = '-'
               AND length(replace(id, '-', '')) = 32
               AND replace(id, '-', '') NOT GLOB '*[^0-9a-f]*'
               AND lower(id) = id
               AND length(organization_id) = 36
               AND substr(organization_id, 9, 1) = '-'
               AND substr(organization_id, 14, 1) = '-'
               AND substr(organization_id, 19, 1) = '-'
               AND substr(organization_id, 24, 1) = '-'
               AND length(replace(organization_id, '-', '')) = 32
               AND replace(organization_id, '-', '') NOT GLOB '*[^0-9a-f]*'
               AND lower(organization_id) = organization_id
               AND length(record_id) = 36
               AND substr(record_id, 9, 1) = '-'
               AND substr(record_id, 14, 1) = '-'
               AND substr(record_id, 19, 1) = '-'
               AND substr(record_id, 24, 1) = '-'
               AND length(replace(record_id, '-', '')) = 32
               AND replace(record_id, '-', '') NOT GLOB '*[^0-9a-f]*'
               AND lower(record_id) = record_id
               AND repair_aggregate_id IS NOT NULL
               AND length(repair_aggregate_id) = 36
               AND substr(repair_aggregate_id, 9, 1) = '-'
               AND substr(repair_aggregate_id, 14, 1) = '-'
               AND substr(repair_aggregate_id, 19, 1) = '-'
               AND substr(repair_aggregate_id, 24, 1) = '-'
               AND length(replace(repair_aggregate_id, '-', '')) = 32
               AND replace(repair_aggregate_id, '-', '') NOT GLOB '*[^0-9a-f]*'
               AND lower(repair_aggregate_id) = repair_aggregate_id
               AND (
                    (table_name = 'repairs' AND record_id = repair_aggregate_id)
                    OR (
                        table_name = 'repair_attachments'
                        AND (
                            SELECT COUNT(*)
                              FROM repair_attachment_staging AS staging
                             WHERE staging.organization_id = parity_sync_queue.organization_id
                               AND staging.attachment_id = parity_sync_queue.record_id
                               AND staging.operation_id = parity_sync_queue.id
                               AND staging.queue_id = parity_sync_queue.id
                               AND staging.expected_version = parity_sync_queue.version
                               AND staging.repair_id = parity_sync_queue.repair_aggregate_id
                               AND staging.state = 'queued'
                        ) = 1
                    )
               )
               AND julianday(COALESCE(last_attempt, created_at))
                   <= julianday('now', ?1)",
            params![lease_modifier.as_str()],
        )
        .map_err(|e| format!("sync_queue recover native stale processing items: {e}"))?
        as i64;

    if generic_recovered > 0 {
        warn!(
            recovered = generic_recovered,
            lease_secs = PROCESSING_LEASE_SECS,
            "Recovered stale generic parity processing rows"
        );
    }
    if native_recovered > 0 {
        warn!(
            recovered = native_recovered,
            lease_secs = PROCESSING_LEASE_SECS,
            "Recovered stale native repair processing rows"
        );
    }

    Ok(generic_recovered + native_recovered)
}

fn recover_stale_non_repair_processing_items(conn: &Connection) -> Result<i64, String> {
    let lease_modifier = format!("-{} seconds", PROCESSING_LEASE_SECS);
    let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let sql = format!(
        "UPDATE parity_sync_queue
         SET status = 'pending', next_retry_at = NULL,
             claim_generation = claim_generation + 1
         WHERE status = 'processing'
           AND {generic_owner}
           AND {ownership_exclusion}
           AND julianday(COALESCE(last_attempt, created_at))
               <= julianday('now', ?1)"
    );
    let recovered = conn
        .execute(&sql, params![lease_modifier])
        .map_err(|e| format!("sync_queue generic stale recovery: {e}"))?;
    Ok(recovered as i64)
}

fn recover_stale_processing_items_renderer_safe(conn: &Connection) -> Result<i64, String> {
    recover_stale_non_repair_processing_items(conn)
}

fn cleanup_superseded_synced_order_status_updates(conn: &Connection) -> Result<usize, String> {
    retry_transaction(
        conn,
        cleanup_superseded_synced_order_status_updates_in_transaction,
    )
}

fn cleanup_superseded_synced_order_status_updates_in_transaction(
    conn: &Connection,
) -> Result<usize, String> {
    let rows: Vec<(
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
    )> = {
        let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
        let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
        // Sweeps never touch a set-aside row (Ω4).
        let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
        let sql = format!(
            "SELECT id, record_id, operation, data, status, error_message, conflict_strategy
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND operation = 'UPDATE'
                   AND status IN ('pending', 'processing', 'failed', 'conflict')
                   AND {generic_owner}
                   AND {ownership_exclusion}
                   AND {not_set_aside}
                ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("sync_queue superseded order cleanup prepare: {e}"))?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })
            .map_err(|e| format!("sync_queue superseded order cleanup query: {e}"))?;
        mapped.filter_map(|row| row.ok()).collect()
    };

    let mut handled = 0usize;
    for (queue_id, record_id, operation, data, queue_status, error_message, conflict_strategy) in
        rows
    {
        let Ok(mut payload) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if is_identified_order_edit_payload(&payload)
            || payload.get("base_before_create") == Some(&Value::Bool(true))
        {
            // A failed atomic event cannot be repaired by changing its body
            // under the same event identity. Leave the conflict reviewable.
            continue;
        }
        if let Some(reason) = superseded_synced_order_status_update_reason(
            conn,
            record_id.as_str(),
            operation.as_str(),
            &payload,
        )? {
            let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
            let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
            let delete_sql = format!(
                "DELETE FROM parity_sync_queue
                     WHERE id = ?1
                       AND table_name = 'orders'
                       AND operation = 'UPDATE'
                       AND {generic_owner}
                       AND {ownership_exclusion}"
            );
            let affected = conn
                .execute(&delete_sql, params![queue_id.as_str()])
                .map_err(|e| format!("sync_queue superseded order cleanup delete: {e}"))?;

            if affected > 0 {
                handled += affected;
                info!(
                    item_id = %queue_id,
                    record_id = %record_id,
                    reason = %reason,
                    "Removed superseded order status parity row"
                );
            }
            continue;
        }

        let is_failed_invalid_transition = queue_status == "failed"
            && conflict_strategy == "server-wins"
            && error_message.as_deref().is_some_and(|message| {
                message
                    .to_ascii_lowercase()
                    .contains("invalid status transition")
            })
            && payload.get("syncRecoveryReason").and_then(Value::as_str)
                != Some(SUPERSEDED_ORDER_STATUS_REBASE_REASON);
        if !is_failed_invalid_transition || is_status_only_order_update_payload(&payload) {
            continue;
        }

        let Some((queued_status, local_status)) = superseding_synced_local_order_statuses(
            conn,
            record_id.as_str(),
            operation.as_str(),
            &payload,
        )?
        else {
            continue;
        };
        if local_status != "cancelled" {
            continue;
        }
        let Some(object) = payload.as_object_mut() else {
            continue;
        };
        object.insert("status".to_string(), Value::String(local_status.clone()));
        object.insert(
            "syncRecoveryReason".to_string(),
            Value::String(SUPERSEDED_ORDER_STATUS_REBASE_REASON.to_string()),
        );

        // Requeue this recovery only once. If the rebased request is rejected
        // too, the marker above leaves it failed for operator review.
        let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
        let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
        let update_sql = format!(
            "UPDATE parity_sync_queue
                 SET data = ?1,
                     status = 'pending',
                     attempts = 0,
                     last_attempt = NULL,
                     error_message = NULL,
                     next_retry_at = NULL,
                     retry_delay_ms = 1000
                 WHERE id = ?2
                   AND status = 'failed'
                   AND conflict_strategy = 'server-wins'
                   AND {generic_owner}
                   AND {ownership_exclusion}"
        );
        let affected = conn
            .execute(&update_sql, params![payload.to_string(), queue_id.as_str()])
            .map_err(|e| format!("sync_queue superseded order metadata rebase: {e}"))?;

        if affected > 0 {
            handled += affected;
            info!(
                item_id = %queue_id,
                record_id = %record_id,
                queued_status = %queued_status,
                local_status = %local_status,
                "Rebased failed order metadata parity row to synced local status"
            );
        }
    }

    Ok(handled)
}

/// Peek at the next item without removing or marking it.
pub fn peek(conn: &Connection) -> Result<Option<SyncQueueItem>, String> {
    let revision_ready = drawer_revision_ready("candidate");
    crate::group_scope::set_aside_unclaimable(conn)?;
    quarantine_reserved_repair_lookalikes(conn)?;
    let candidate_generic = semantic_generic_nonfinancial_owner_predicate("candidate");
    let unsafe_reserved = semantic_reserved_repair_owner_predicate("unsafe_repair");
    let unsafe_canonical = canonical_repair_owner_predicate("unsafe_repair");
    let not_set_aside = set_aside_exclusion_sql("candidate");
    let table_order = format!(
        "({}) AND ({})",
        table_mutation_dispatch_predicate("candidate"),
        crate::group_scope::queue_predicate("candidate")
    );
    let sql = format!(
        "SELECT candidate.id, candidate.table_name, candidate.record_id,
                candidate.operation, candidate.data, candidate.organization_id,
                candidate.created_at, candidate.attempts, candidate.last_attempt,
                candidate.error_message, candidate.next_retry_at,
                candidate.retry_delay_ms, candidate.priority,
                COALESCE(candidate.module_type, 'orders'), candidate.conflict_strategy,
                candidate.version, candidate.claim_generation, candidate.status
           FROM parity_sync_queue AS candidate
          WHERE candidate.status = 'pending' AND {not_set_aside}
            AND {revision_ready}
                   AND {table_order}
            AND (
                candidate.next_retry_at IS NULL
                OR julianday(candidate.next_retry_at) <= julianday('now')
            )
            AND (
                 {candidate_generic}
                 OR (
                    COALESCE(candidate.module_type, '') = 'repairs'
                    AND candidate.table_name IN ('repairs', 'repair_attachments')
                    AND
                    candidate.repair_aggregate_id IS NOT NULL
                    AND length(candidate.repair_aggregate_id) = 36
                    AND substr(candidate.repair_aggregate_id, 9, 1) = '-'
                    AND substr(candidate.repair_aggregate_id, 14, 1) = '-'
                    AND substr(candidate.repair_aggregate_id, 19, 1) = '-'
                    AND substr(candidate.repair_aggregate_id, 24, 1) = '-'
                    AND length(replace(candidate.repair_aggregate_id, '-', '')) = 32
                    AND replace(candidate.repair_aggregate_id, '-', '')
                        NOT GLOB '*[^0-9a-f]*'
                    AND lower(candidate.repair_aggregate_id) = candidate.repair_aggregate_id
                    AND candidate.operation = 'INSERT'
                    AND candidate.conflict_strategy = 'manual'
                    AND candidate.version BETWEEN 0 AND 9007199254740991
                    AND length(candidate.organization_id) = 36
                    AND substr(candidate.organization_id, 9, 1) = '-'
                    AND substr(candidate.organization_id, 14, 1) = '-'
                    AND substr(candidate.organization_id, 19, 1) = '-'
                    AND substr(candidate.organization_id, 24, 1) = '-'
                    AND length(replace(candidate.organization_id, '-', '')) = 32
                    AND replace(candidate.organization_id, '-', '')
                        NOT GLOB '*[^0-9a-f]*'
                    AND lower(candidate.organization_id) = candidate.organization_id
                    AND length(candidate.record_id) = 36
                    AND substr(candidate.record_id, 9, 1) = '-'
                    AND substr(candidate.record_id, 14, 1) = '-'
                    AND substr(candidate.record_id, 19, 1) = '-'
                    AND substr(candidate.record_id, 24, 1) = '-'
                    AND length(replace(candidate.record_id, '-', '')) = 32
                    AND replace(candidate.record_id, '-', '')
                        NOT GLOB '*[^0-9a-f]*'
                    AND lower(candidate.record_id) = candidate.record_id
                    AND (
                        (candidate.table_name = 'repairs'
                         AND candidate.record_id = candidate.repair_aggregate_id)
                        OR (
                            candidate.table_name = 'repair_attachments'
                            AND (
                                SELECT COUNT(*)
                                  FROM repair_attachment_staging AS staging
                                 WHERE staging.organization_id = candidate.organization_id
                                   AND staging.attachment_id = candidate.record_id
                                   AND staging.operation_id = candidate.id
                                   AND staging.queue_id = candidate.id
                                   AND staging.expected_version = candidate.version
                                   AND staging.repair_id = candidate.repair_aggregate_id
                                   AND staging.state = 'queued'
                            ) = 1
                        )
                    )
                    AND NOT EXISTS (
                        SELECT 1
                          FROM parity_sync_queue AS unsafe_repair
                         WHERE unsafe_repair.organization_id = candidate.organization_id
                           AND unsafe_repair.id <> candidate.id
                           AND unsafe_repair.status IN (
                                'pending', 'processing', 'failed', 'conflict'
                           )
                           AND {unsafe_reserved}
                           AND NOT (
                                {unsafe_canonical}
                                AND unsafe_repair.repair_aggregate_id IS NOT NULL
                                AND length(unsafe_repair.repair_aggregate_id) = 36
                                AND substr(unsafe_repair.repair_aggregate_id, 9, 1) = '-'
                                AND substr(unsafe_repair.repair_aggregate_id, 14, 1) = '-'
                                AND substr(unsafe_repair.repair_aggregate_id, 19, 1) = '-'
                                AND substr(unsafe_repair.repair_aggregate_id, 24, 1) = '-'
                                AND length(replace(
                                    unsafe_repair.repair_aggregate_id, '-', ''
                                )) = 32
                                AND replace(
                                    unsafe_repair.repair_aggregate_id, '-', ''
                                ) NOT GLOB '*[^0-9a-f]*'
                                AND lower(unsafe_repair.repair_aggregate_id)
                                    = unsafe_repair.repair_aggregate_id
                           )
                    )
                    AND NOT EXISTS (
                        SELECT 1
                          FROM parity_sync_queue AS blocker
                         WHERE blocker.organization_id = candidate.organization_id
                           AND blocker.repair_aggregate_id = candidate.repair_aggregate_id
                           AND blocker.id <> candidate.id
                           AND COALESCE(blocker.module_type, '') = 'repairs'
                           AND blocker.table_name IN ('repairs', 'repair_attachments')
                           AND (
                                blocker.status IN ('processing', 'conflict')
                                OR (
                                    blocker.status IN ('pending', 'failed')
                                    AND (
                                        blocker.version < candidate.version
                                        OR (blocker.version = candidate.version
                                            AND blocker.created_at < candidate.created_at)
                                        OR (blocker.version = candidate.version
                                            AND blocker.created_at = candidate.created_at
                                            AND blocker.id < candidate.id)
                                    )
                                )
                           )
                    )
                 )
            )
          ORDER BY candidate.priority DESC, candidate.created_at ASC, candidate.id ASC
         LIMIT 1"
    );
    conn.query_row(&sql, [], map_internal_queue_item)
        .optional()
        .map_err(|e| format!("sync_queue peek: {e}"))
}

pub(crate) fn renderer_peek(conn: &Connection) -> Result<Option<SyncQueueItem>, String> {
    let generic_owner = renderer_visible_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let table_order = table_mutation_dispatch_predicate("parity_sync_queue");
    let sql = format!(
        "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, COALESCE(module_type, 'orders'), conflict_strategy, version,
                claim_generation, status
         FROM parity_sync_queue
         WHERE status = 'pending'
           AND {table_order}
           AND {generic_owner}
           AND {ownership_exclusion}
           AND (
                next_retry_at IS NULL
                OR julianday(next_retry_at) <= julianday('now')
           )
         ORDER BY priority DESC, created_at ASC
         LIMIT 1"
    );
    conn.query_row(&sql, [], |row| {
        Ok(SyncQueueItem {
            id: row.get(0)?,
            table_name: row.get(1)?,
            record_id: row.get(2)?,
            operation: row.get(3)?,
            data: row.get(4)?,
            organization_id: row.get(5)?,
            created_at: row.get(6)?,
            attempts: row.get(7)?,
            last_attempt: row.get(8)?,
            error_message: row.get(9)?,
            next_retry_at: row.get(10)?,
            retry_delay_ms: row.get(11)?,
            priority: row.get(12)?,
            module_type: row.get(13)?,
            conflict_strategy: row.get(14)?,
            version: row.get(15)?,
            claim_generation: row.get(16)?,
            status: row.get(17)?,
        })
    })
    .optional()
    .map_err(|e| format!("sync_queue renderer_peek: {e}"))
}

/// Clear all items from the queue.
pub fn clear(conn: &Connection) -> Result<(), String> {
    let deleted: usize = conn
        .execute("DELETE FROM parity_sync_queue", [])
        .map_err(|e| format!("sync_queue clear: {e}"))?;

    info!(deleted = deleted, "Cleared parity sync queue");
    Ok(())
}

pub(crate) fn renderer_clear(conn: &Connection) -> Result<(), String> {
    let generic_owner = renderer_visible_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let sql = format!(
        "DELETE FROM parity_sync_queue
         WHERE {generic_owner}
           AND {ownership_exclusion}"
    );
    conn.execute(&sql, [])
        .map_err(|e| format!("sync_queue renderer_clear: {e}"))?;
    Ok(())
}

/// Get the current number of items in the queue.
pub fn get_length(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM parity_sync_queue WHERE status<>'superseded'",
        [],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue length: {e}"))
}

pub(crate) fn renderer_get_length(conn: &Connection) -> Result<i64, String> {
    let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let sql = format!(
        "SELECT COUNT(*) FROM parity_sync_queue
         WHERE {generic_owner}
           AND {ownership_exclusion} AND status<>'superseded'"
    );
    conn.query_row(&sql, [], |row| row.get(0))
        .map_err(|e| format!("sync_queue renderer length: {e}"))
}

fn oldest_queue_item_age_ms(
    conn: &Connection,
    predicate: Option<&str>,
) -> Result<Option<i64>, String> {
    let where_clause = predicate
        .map(|value| format!(" WHERE {value}"))
        .unwrap_or_default();
    let sql = format!(
        "SELECT CASE
             WHEN MIN(julianday(created_at)) IS NULL THEN NULL
             ELSE CAST(MAX(
                 0,
                 (julianday('now') - MIN(julianday(created_at))) * 86400000
             ) AS INTEGER)
         END
         FROM parity_sync_queue{where_clause}"
    );
    conn.query_row(&sql, [], |row| row.get(0))
        .map_err(|e| format!("sync_queue status oldest: {e}"))
}

/// Get detailed queue status including counts by status and oldest item age.
pub fn get_status(conn: &Connection) -> Result<QueueStatus, String> {
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status<>'superseded'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status total: {e}"))?;

    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status pending: {e}"))?;

    let in_progress: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'processing'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status in_progress: {e}"))?;

    let failed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'failed'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status failed: {e}"))?;

    let conflicts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'conflict'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status conflicts: {e}"))?;

    let quarantined: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
             WHERE status = 'failed' AND error_message = ?1",
            [REPAIR_RESERVED_OWNER_QUARANTINED],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status quarantined: {e}"))?;

    let dead_lettered: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
             WHERE status = 'failed'
               AND attempts >= ?1
               AND COALESCE(error_message, '') <> ?2",
            params![MAX_RETRY_ATTEMPTS, REPAIR_RESERVED_OWNER_QUARANTINED],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue status dead_lettered: {e}"))?;

    let oldest_item_age = oldest_queue_item_age_ms(conn, Some("status<>'superseded'"))?;

    Ok(QueueStatus {
        total,
        pending,
        in_progress,
        failed,
        conflicts,
        quarantined,
        dead_lettered,
        oldest_item_age,
    })
}

/// Queue status for the pre-Z closeout decision only. Identical counting to
/// [`get_status`] but without the closeout-exempt customer-directory rows,
/// which never block the Z. Background sync, Sync health and every other
/// reader keep using the queue-wide [`get_status`].
pub(crate) fn get_closeout_blocking_status(conn: &Connection) -> Result<QueueStatus, String> {
    // A row a manager set aside no longer holds the Z (Ω4): it stays queued
    // and is listed on the Z as "not on the server".
    let predicate = closeout_blocking_queue_predicate();
    let count = |status_filter: &str| -> Result<i64, String> {
        let sql = format!(
            "SELECT COUNT(*) FROM parity_sync_queue
             WHERE {predicate}{status_filter}"
        );
        conn.query_row(&sql, [], |row| row.get(0))
            .map_err(|e| format!("sync_queue closeout status count: {e}"))
    };
    let quarantined: i64 = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE {predicate}
                   AND status = 'failed'
                   AND error_message = ?1"
            ),
            [REPAIR_RESERVED_OWNER_QUARANTINED],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue closeout status quarantined: {e}"))?;
    let dead_lettered: i64 = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE {predicate}
                   AND status = 'failed'
                   AND attempts >= ?1
                   AND COALESCE(error_message, '') <> ?2"
            ),
            params![MAX_RETRY_ATTEMPTS, REPAIR_RESERVED_OWNER_QUARANTINED],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue closeout status dead_lettered: {e}"))?;
    Ok(QueueStatus {
        total: count("")?,
        pending: count(" AND status = 'pending'")?,
        in_progress: count(" AND status = 'processing'")?,
        failed: count(" AND status = 'failed'")?,
        conflicts: count(" AND status = 'conflict'")?,
        quarantined,
        dead_lettered,
        oldest_item_age: oldest_queue_item_age_ms(conn, Some(&predicate))?,
    })
}

// A confirmed gift close remains usable while its own cashier reviews a correction.
fn confirmed_gift_correction(alias: &str) -> String {
    format!(
        "({alias}.table_name='staff_shifts' AND {alias}.operation='UPDATE'
        AND {alias}.id GLOB 'gift-close-correction:*'
        AND EXISTS (SELECT 1 FROM gift_financial_closings c
            WHERE c.shift_id={alias}.record_id AND c.organization_id={alias}.organization_id
              AND c.state='confirmed' AND (c.closing_key=json_extract(
                CASE WHEN json_valid({alias}.data) THEN {alias}.data END, '$.idempotencyKey'))))"
    )
}

fn closeout_blocking_queue_predicate() -> String {
    format!(
        "status<>'superseded' AND NOT {} AND NOT {} AND {}",
        closeout_exempt_row_predicate(),
        confirmed_gift_correction("parity_sync_queue"),
        set_aside_exclusion_sql("parity_sync_queue")
    )
}

/// The same parity rows the pre-Z drain counts. Only bounded identifiers and
/// machine codes leave the queue owner. Call inside the readiness read transaction.
pub(crate) fn closeout_blocking_row_evidence(conn: &Connection) -> Result<Value, String> {
    const SAMPLE_LIMIT: i64 = 5;
    let count = get_closeout_blocking_status(conn)?.total;
    let mut query = conn.prepare(&format!(
        "SELECT id,table_name,status,error_message FROM parity_sync_queue WHERE {}
         ORDER BY CASE status WHEN 'conflict' THEN 0 WHEN 'failed' THEN 1 ELSE 2 END,created_at,id LIMIT ?",
        closeout_blocking_queue_predicate()
    )).map_err(|e| format!("sync_queue closeout evidence prepare: {e}"))?;
    let rows = query.query_map([SAMPLE_LIMIT], |row| {
        let error: Option<String> = row.get(3)?;
        let code = error.as_deref().and_then(bounded_queue_error_code).filter(|code| {
            code.contains('_') && code.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b':')
                && crate::diagnostics::scrub_and_bound_text(code,96) == *code
        });
        Ok(serde_json::json!({"queue_id":row.get::<_,String>(0)?,"table":row.get::<_,String>(1)?,
            "status":row.get::<_,String>(2)?,"code":code,"set_aside":false}))
    }).map_err(|e| format!("sync_queue closeout evidence query: {e}"))?
        .collect::<Result<Vec<_>,_>>().map_err(|e| format!("sync_queue closeout evidence row: {e}"))?;
    Ok(
        serde_json::json!({"count":count,"omitted":count.saturating_sub(rows.len() as i64),"rows":rows}),
    )
}

/// One closeout-exempt row that is still unsynced when the Z runs. Only
/// identifiers and bounded codes: no payload, no customer data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloseoutExemptQueueItem {
    pub(crate) id: String,
    pub(crate) table_name: String,
    pub(crate) operation: String,
    pub(crate) status: String,
    pub(crate) attempts: i64,
    pub(crate) error_code: Option<String>,
}

/// Leading machine-code part of a stored `error_message`
/// (`HTTP_400_CLIENT_ERROR:INVALID_PHONE`, `SERVER_CONFLICT_DUPLICATE:`),
/// cut before any free text so a log line never carries server sentences.
fn bounded_queue_error_code(error_message: &str) -> Option<String> {
    let code: String = error_message
        .trim()
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == ':')
        .take(96)
        .collect();
    let code = code.trim_end_matches(':').to_string();
    (!code.is_empty()).then_some(code)
}

/// Closeout-exempt rows still in the queue, oldest first, plus their total.
/// The pre-Z drain logs these: they did not block this Z but remain in Sync
/// health for the operator.
pub(crate) fn list_closeout_exempt_queue_items(
    conn: &Connection,
    limit: i64,
) -> Result<(i64, Vec<CloseoutExemptQueueItem>), String> {
    let exempt_predicate = closeout_exempt_row_predicate();
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM parity_sync_queue WHERE {exempt_predicate}"),
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue closeout exempt count: {e}"))?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id, table_name, operation, status, attempts, error_message
               FROM parity_sync_queue
              WHERE {exempt_predicate}
              ORDER BY created_at ASC, id ASC
              LIMIT ?1"
        ))
        .map_err(|e| format!("sync_queue closeout exempt prepare: {e}"))?;
    let items = stmt
        .query_map([limit.max(0)], |row| {
            let error_message: Option<String> = row.get(5)?;
            Ok(CloseoutExemptQueueItem {
                id: row.get(0)?,
                table_name: row.get(1)?,
                operation: row.get(2)?,
                status: row.get(3)?,
                attempts: row.get(4)?,
                error_code: error_message.as_deref().and_then(bounded_queue_error_code),
            })
        })
        .map_err(|e| format!("sync_queue closeout exempt query: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sync_queue closeout exempt row: {e}"))?;
    Ok((total, items))
}

/// The renderer's queue counts in one pass over the queue (02/11/2026). The
/// owner filter costs a few key lookups per row, and Health used to run it
/// eight times, once per count: 11–35 ms each at 5,000 queued rows. Same
/// rows, same counts.
pub(crate) fn renderer_get_status(conn: &Connection) -> Result<QueueStatus, String> {
    let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let sql = format!(
        "SELECT COUNT(*),
                COUNT(CASE WHEN status = 'pending' THEN 1 END),
                COUNT(CASE WHEN status = 'processing' THEN 1 END),
                COUNT(CASE WHEN status = 'failed' THEN 1 END),
                COUNT(CASE WHEN status = 'conflict' THEN 1 END),
                COUNT(CASE WHEN status = 'failed' AND error_message = ?1 THEN 1 END),
                COUNT(CASE WHEN status = 'failed'
                            AND attempts >= ?2
                            AND COALESCE(error_message, '') <> ?1 THEN 1 END),
                CASE
                    WHEN MIN(julianday(created_at)) IS NULL THEN NULL
                    ELSE CAST(MAX(
                        0,
                        (julianday('now') - MIN(julianday(created_at))) * 86400000
                    ) AS INTEGER)
                END
         FROM parity_sync_queue
         WHERE {generic_owner}
           AND {ownership_exclusion} AND status<>'superseded'"
    );
    conn.query_row(
        &sql,
        params![REPAIR_RESERVED_OWNER_QUARANTINED, MAX_RETRY_ATTEMPTS],
        |row| {
            Ok(QueueStatus {
                total: row.get(0)?,
                pending: row.get(1)?,
                in_progress: row.get(2)?,
                failed: row.get(3)?,
                conflicts: row.get(4)?,
                quarantined: row.get(5)?,
                dead_lettered: row.get(6)?,
                oldest_item_age: row.get(7)?,
            })
        },
    )
    .map_err(|e| format!("sync_queue renderer status: {e}"))
}

fn sync_telemetry_scope(conn: &Connection) -> SyncTelemetryScope {
    SyncTelemetryScope {
        organization_id: runtime_credential(conn, "organization_id")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
        terminal_id: runtime_credential(conn, "terminal_id")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
    }
}

fn classify_sync_error(error: Option<&str>, http_status: Option<u16>) -> &'static str {
    let normalized = error.unwrap_or_default().to_ascii_lowercase();
    if normalized.contains("missing terminal_id")
        || normalized.contains("terminal_id context")
        || normalized.contains("missing_terminal_id")
        || normalized.contains("missing api key")
        || normalized.contains("terminal not configured")
        || normalized.contains("invalid terminal")
        || normalized.contains("revoked terminal")
        || normalized.contains("terminal auth")
    {
        return "terminal_auth";
    }

    if http_status == Some(429) || normalized.contains("rate limit") {
        return "rate_limited";
    }

    if matches!(http_status, Some(409 | 412))
        || normalized.contains("version conflict")
        || normalized.contains("version mismatch")
        || normalized.contains("stale version")
        || normalized.contains("conflict detected")
    {
        return "conflict";
    }

    if normalized.contains("network error") {
        return "network";
    }

    if normalized.contains("deferred") || normalized.contains("waiting for") {
        return "deferred";
    }

    if let Some(status) = http_status {
        if (400..500).contains(&status) {
            return "client_error";
        }
        if status >= 500 {
            return "server_error";
        }
    }

    "unknown"
}

pub fn list_actionable_items(
    conn: &Connection,
    query: &QueueListQuery,
) -> Result<Vec<SyncQueueItem>, String> {
    let limit = query.limit.unwrap_or(200).clamp(1, 500);

    let sql = if query
        .module_type
        .as_deref()
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, module_type, conflict_strategy, version,
                claim_generation, status
         FROM parity_sync_queue
         WHERE status IN ('pending', 'processing', 'failed', 'conflict')
           AND module_type = ?1
         ORDER BY
            CASE status
                WHEN 'conflict' THEN 0
                WHEN 'failed' THEN 1
                WHEN 'pending' THEN 2
                ELSE 3
            END,
            priority DESC,
            created_at ASC
         LIMIT ?2"
    } else {
        "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, module_type, conflict_strategy, version,
                claim_generation, status
         FROM parity_sync_queue
         WHERE status IN ('pending', 'processing', 'failed', 'conflict')
         ORDER BY
            CASE status
                WHEN 'conflict' THEN 0
                WHEN 'failed' THEN 1
                WHEN 'pending' THEN 2
                ELSE 3
            END,
            priority DESC,
            created_at ASC
         LIMIT ?1"
    };

    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("sync_queue list_actionable_items prepare: {e}"))?;

    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<SyncQueueItem> {
        Ok(SyncQueueItem {
            id: row.get(0)?,
            table_name: row.get(1)?,
            record_id: row.get(2)?,
            operation: row.get(3)?,
            data: row.get(4)?,
            organization_id: row.get(5)?,
            created_at: row.get(6)?,
            attempts: row.get(7)?,
            last_attempt: row.get(8)?,
            error_message: row.get(9)?,
            next_retry_at: row.get(10)?,
            retry_delay_ms: row.get(11)?,
            priority: row.get(12)?,
            module_type: row.get(13)?,
            conflict_strategy: row.get(14)?,
            version: row.get(15)?,
            claim_generation: row.get(16)?,
            status: row.get(17)?,
        })
    };

    let rows = if let Some(module_type) = query
        .module_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        stmt.query_map(params![module_type, limit], map_row)
            .map_err(|e| format!("sync_queue list_actionable_items query: {e}"))?
    } else {
        stmt.query_map(params![limit], map_row)
            .map_err(|e| format!("sync_queue list_actionable_items query: {e}"))?
    };

    Ok(rows.filter_map(Result::ok).collect())
}

pub(crate) fn renderer_list_actionable_items(
    conn: &Connection,
    query: &QueueListQuery,
) -> Result<Vec<SyncQueueItem>, String> {
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let has_module = query
        .module_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if has_module.is_some_and(|module_type| module_type.eq_ignore_ascii_case("repairs")) {
        return Ok(Vec::new());
    }
    let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let sql = if has_module.is_some() {
        format!(
            "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, COALESCE(module_type, 'orders'), conflict_strategy, version,
                claim_generation, status
         FROM parity_sync_queue
         WHERE status IN ('pending', 'processing', 'failed', 'conflict')
           AND {generic_owner}
           AND {ownership_exclusion}
           AND module_type = ?1
         ORDER BY CASE status WHEN 'conflict' THEN 0 WHEN 'failed' THEN 1
                              WHEN 'pending' THEN 2 ELSE 3 END,
                  priority DESC, created_at ASC
         LIMIT ?2"
        )
    } else {
        format!(
            "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, COALESCE(module_type, 'orders'), conflict_strategy, version,
                claim_generation, status
         FROM parity_sync_queue
         WHERE status IN ('pending', 'processing', 'failed', 'conflict')
           AND {generic_owner}
           AND {ownership_exclusion}
         ORDER BY CASE status WHEN 'conflict' THEN 0 WHEN 'failed' THEN 1
                              WHEN 'pending' THEN 2 ELSE 3 END,
                  priority DESC, created_at ASC
         LIMIT ?1"
        )
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue renderer list prepare: {e}"))?;
    let map = |row: &rusqlite::Row<'_>| -> rusqlite::Result<SyncQueueItem> {
        Ok(SyncQueueItem {
            id: row.get(0)?,
            table_name: row.get(1)?,
            record_id: row.get(2)?,
            operation: row.get(3)?,
            data: row.get(4)?,
            organization_id: row.get(5)?,
            created_at: row.get(6)?,
            attempts: row.get(7)?,
            last_attempt: row.get(8)?,
            error_message: row.get(9)?,
            next_retry_at: row.get(10)?,
            retry_delay_ms: row.get(11)?,
            priority: row.get(12)?,
            module_type: row.get(13)?,
            conflict_strategy: row.get(14)?,
            version: row.get(15)?,
            claim_generation: row.get(16)?,
            status: row.get(17)?,
        })
    };
    let rows = if let Some(module_type) = has_module {
        stmt.query_map(params![module_type, limit], map)
            .map_err(|e| format!("sync_queue renderer list query: {e}"))?
    } else {
        stmt.query_map(params![limit], map)
            .map_err(|e| format!("sync_queue renderer list query: {e}"))?
    };
    Ok(rows.filter_map(Result::ok).collect())
}

fn retry_transaction<T>(
    conn: &Connection,
    operation: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|error| format!("sync_queue retry begin: {error}"))?;
    match operation(conn) {
        Ok(value) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(value),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(format!("sync_queue retry commit: {error}"))
            }
        },
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

fn live_generic_claim_predicate(alias: &str) -> String {
    let generic_owner = semantic_generic_nonfinancial_owner_predicate(alias);
    format!(
        "{alias}.id = ?1
         AND {alias}.status = 'processing'
         AND {alias}.claim_generation = ?2
         AND {generic_owner}"
    )
}

fn is_live_generic_claim(conn: &Connection, item: &SyncQueueItem) -> Result<bool, String> {
    let live_claim = live_generic_claim_predicate("parity_sync_queue");
    let sql = format!(
        "SELECT EXISTS(
             SELECT 1
               FROM parity_sync_queue
              WHERE {live_claim}
         )"
    );
    conn.query_row(&sql, params![item.id, item.claim_generation], |row| {
        row.get::<_, bool>(0)
    })
    .map_err(|error| format!("sync_queue inspect live generic claim: {error}"))
}

/// Execute a local post-response effect only while the original generic
/// claimant still owns the exact semantic row/generation. `BEGIN IMMEDIATE`
/// makes the ownership recheck and mutation one atomic SQLite writer action.
fn with_live_generic_claim<T>(
    conn: &Connection,
    item: &SyncQueueItem,
    operation: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let result = retry_transaction(conn, |conn| {
        if !is_live_generic_claim(conn, item)? {
            return Ok(None);
        }
        operation(conn).map(Some)
    })?;
    if result.is_some()
        && matches!(
            item.table_name.as_str(),
            "orders" | "payments" | "payment_adjustments"
        )
    {
        crate::order_notice_recovery::notify_queue_changed();
    }
    Ok(result)
}

pub fn retry_item(conn: &Connection, item_id: &str) -> Result<(), String> {
    in_own_transaction(conn, |conn| {
        let terminal: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND status='superseded')",[item_id],|r|r.get(0)).map_err(|e|e.to_string())?;
        if terminal {
            return Err("ORDER_STATUS_ALREADY_ADOPTED".into());
        }
        quarantine_existing_refused_table_batches(conn)?;
        refuse_terminal_table_retry(conn, item_id)?;
        let semantic_reserved = semantic_reserved_repair_owner_predicate("parity_sync_queue");
        let financial = semantic_repair_financial_queue_owner_predicate("parity_sync_queue");
        let ownership = conn
            .query_row(
                &format!(
                    "SELECT ({semantic_reserved}), ({financial})
                       FROM parity_sync_queue
                      WHERE id = ?1"
                ),
                [item_id],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()
            .map_err(|error| format!("sync_queue retry repair guard: {error}"))?;
        match ownership {
            Some((true, _)) => return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string()),
            Some((false, true)) => return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".to_string()),
            _ => {}
        }
        if queue_row_is_set_aside(conn, item_id)? {
            return Err(PARITY_ITEM_SET_ASIDE.to_string());
        }
        let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
        let update_sql = format!(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 attempts = 0,
                 error_message = NULL,
                 next_retry_at = NULL,
                 last_attempt = NULL,
                 retry_delay_ms = ?1
             WHERE id = ?2
               AND {generic_owner}"
        );
        conn.execute(
            &update_sql,
            params![DEFAULT_INITIAL_RETRY_DELAY_MS, item_id],
        )
        .map_err(|e| format!("sync_queue retry_item: {e}"))?;
        Ok(())
    })
}

/// Support v2 can reschedule only a retained, replayable original. Unlike the
/// bulk owner path, this does not quarantine or wake any neighbouring rows.
pub(crate) fn confirm_parked_retry_ready(conn: &Connection, item_id: &str) -> Result<(), String> {
    let row = load_queue_row(conn, item_id)?.ok_or("PAYLOAD_DRIFT")?;
    if !matches!(row.status.as_str(), "failed" | "conflict")
        || !is_refused_for_good(
            row.error_message.as_deref().unwrap_or_default(),
            &row.module_type,
        )
        || queue_row_is_set_aside(conn, item_id)?
    {
        return Err("SET_ASIDE_NOT_ELIGIBLE".into());
    }
    refuse_terminal_table_retry(conn, item_id)?;
    let generic = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let repair = semantic_reserved_repair_owner_predicate("parity_sync_queue");
    let money = semantic_repair_financial_queue_owner_predicate("parity_sync_queue");
    let (allowed, repair, money): (bool, bool, bool) = conn
        .query_row(
            &format!(
                "SELECT ({generic}), ({repair}), ({money}) FROM parity_sync_queue WHERE id=?1"
            ),
            [item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| "POLICY_REFUSED")?;
    if repair {
        return Err("REPAIR_TYPED_CONFLICT_REQUIRED".into());
    }
    if money {
        return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".into());
    }
    if !allowed {
        return Err("PROTECTED_RECORD".into());
    }
    let payload: Value = serde_json::from_str(&row.data).map_err(|_| "POLICY_REFUSED")?;
    if row.table_name != "orders"
        || row.operation != "UPDATE"
        || !has_only_order_header_keys(&payload)
        || !is_identified_order_edit_payload(&payload)
    {
        return Err("REPAIR_TYPED_CONFLICT_REQUIRED".into());
    }
    let remote: Option<String> = conn
        .query_row(
            "SELECT supabase_id FROM orders WHERE id=?1 AND organization_id=?2",
            params![row.record_id, row.organization_id],
            |record| record.get(0),
        )
        .map_err(|_| "PROTECTED_RECORD")?;
    if remote.as_deref().is_none_or(|id| id.trim().is_empty())
        || payload["id"]
            .as_str()
            .is_some_and(|id| remote.as_deref() != Some(id))
    {
        return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".into());
    }
    support_retry_dependencies_ready(conn, item_id)
}

pub(crate) fn retry_confirmed_parked_row(conn: &Connection, item_id: &str) -> Result<(), String> {
    confirm_parked_retry_ready(conn, item_id)?;
    let changed = conn
        .execute(
            "UPDATE parity_sync_queue SET status='pending', attempts=0, error_message=NULL,
             next_retry_at=NULL, last_attempt=NULL, retry_delay_ms=?1 WHERE id=?2",
            params![DEFAULT_INITIAL_RETRY_DELAY_MS, item_id],
        )
        .map_err(|_| "POLICY_REFUSED")?;
    if changed != 1 {
        return Err("PAYLOAD_DRIFT".into());
    }
    Ok(())
}

/// Read on the confirmed command's writer reservation. A scheduling reset
/// cannot make an unacknowledged parent ready or bypass a set-aside original.
pub(crate) fn support_retry_dependencies_ready(
    conn: &Connection,
    item_id: &str,
) -> Result<(), String> {
    let row = load_queue_row(conn, item_id)?.ok_or("POLICY_REFUSED")?;
    let data: Value = serde_json::from_str(&row.data).map_err(|_| "POLICY_REFUSED")?;
    let order = if row.table_name == "orders" {
        Some(row.record_id.clone())
    } else {
        string_field(&data, &["orderId", "order_id"])
    };
    if let Some(order) = order {
        let parent:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE organization_id=?1 AND table_name='orders' AND record_id=?2 AND id<>?3 AND status IN ('pending','processing','failed','conflict') AND (?4=0 OR operation='INSERT'))",params![row.organization_id,order,item_id,i64::from(row.table_name=="orders")],|r|r.get(0)).map_err(|_|"POLICY_REFUSED")?;
        if parent {
            return Err("POLICY_REFUSED".into());
        }
    }
    if let Some(shift) = string_field(
        &data,
        &["staffShiftId", "staff_shift_id", "shiftId", "shift_id"],
    ) {
        let waiting:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE organization_id=? AND table_name='staff_shifts' AND record_id=? AND operation='INSERT' AND id<>? AND status IN ('pending','processing','failed','conflict'))",params![row.organization_id,shift,item_id],|r|r.get(0)).map_err(|_|"POLICY_REFUSED")?;
        if waiting {
            return Err("POLICY_REFUSED".into());
        }
    }
    Ok(())
}

pub(crate) fn renderer_retry_item(conn: &Connection, item_id: &str) -> Result<(), String> {
    let terminal: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND status='superseded')",
            [item_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if terminal {
        return Err("ORDER_STATUS_ALREADY_ADOPTED".into());
    }
    retry_transaction(conn, |conn| {
        quarantine_existing_refused_table_batches(conn)?;
        refuse_terminal_table_retry(conn, item_id)?;
        let semantic_reserved = semantic_reserved_repair_owner_predicate("parity_sync_queue");
        let generic_owner = renderer_visible_owner_predicate("parity_sync_queue");
        let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
        let ownership_sql = format!(
            "SELECT
                 ({semantic_reserved}),
                 NOT ({ownership_exclusion})
             FROM parity_sync_queue
             WHERE id = ?1"
        );
        let ownership = conn
            .query_row(&ownership_sql, [item_id], |row| {
                Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?))
            })
            .optional()
            .map_err(|e| format!("sync_queue renderer retry guard: {e}"))?;
        match ownership {
            Some((true, _)) => return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string()),
            Some((false, true)) => return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".to_string()),
            _ => {}
        }
        // Health's retry never re-sends a set-aside row: undo it first (Ω4).
        if queue_row_is_set_aside(conn, item_id)? {
            return Err(PARITY_ITEM_SET_ASIDE.to_string());
        }
        let update_sql = format!(
            "UPDATE parity_sync_queue
             SET status = 'pending', attempts = 0, error_message = NULL,
                 next_retry_at = NULL, last_attempt = NULL, retry_delay_ms = ?1
             WHERE id = ?2
               AND {generic_owner}
               AND {ownership_exclusion} AND status<>'superseded'"
        );
        conn.execute(
            &update_sql,
            params![DEFAULT_INITIAL_RETRY_DELAY_MS, item_id],
        )
        .map_err(|e| format!("sync_queue renderer retry_item: {e}"))?;
        Ok(())
    })
}

/// Rows one Health "Sync now" may make due, so its audit entry stays bounded
/// (Android records at most as many: MAX_ATTEMPT_ROW_IDS).
pub(crate) const MAX_MAKE_DUE_ROWS: usize = 20;
/// Rows a Health action reads back by id.
pub(crate) const MAX_ITEMS_BY_ID: usize = 100;

/// A row a Health "Sync now" made due, with the retry time it had.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MadeDueRow {
    pub id: String,
    pub next_retry_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MakeDueResult {
    pub made_due: Vec<MadeDueRow>,
    /// The recovery_action_log entry holding the retry times; None when no row changed.
    pub audit_id: Option<String>,
}

/// Health "Sync now" (review 30/09/2026): make these renderer-visible
/// pending rows due now. The replay cycle takes only due rows, so a row
/// waiting out its retry delay was never tried, yet the Health view judged
/// the attempt on it. Only the retry time changes (next_retry_at becomes
/// NULL): attempts, errors, payloads and the retry delay stay, so the retry
/// budget is never reset. In one IMMEDIATE transaction the previous retry
/// times are written to recovery_action_log (the scheduling-only exception
/// of the health-recovery rule), then the rows change, each only while it
/// still has that time. Repair-owned rows, rows routed to repair settlement,
/// rows not pending and rows already due are left alone.
pub(crate) fn renderer_make_items_due(
    conn: &Connection,
    item_ids: &[String],
    issue_code: &str,
) -> Result<MakeDueResult, String> {
    let issue_code = match issue_code.trim() {
        code if !code.is_empty()
            && code.len() <= 64
            && code
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')) =>
        {
            code
        }
        _ => "sync",
    };
    retry_transaction(conn, |conn| {
        let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
        let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
        let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
        let waiting_sql = format!(
            "SELECT next_retry_at FROM parity_sync_queue
              WHERE id = ?1
                AND status = 'pending'
                AND next_retry_at IS NOT NULL
                AND julianday(next_retry_at) > julianday('now')
                AND {generic_owner}
                AND {ownership_exclusion}
                AND {not_set_aside}"
        );
        let mut seen = std::collections::HashSet::new();
        let mut made_due = Vec::new();
        for id in item_ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
        {
            if made_due.len() >= MAX_MAKE_DUE_ROWS {
                break;
            }
            if !seen.insert(id.to_string()) {
                continue;
            }
            let retry_at: Option<String> = conn
                .query_row(&waiting_sql, [id], |row| row.get(0))
                .optional()
                .map_err(|e| format!("sync_queue make due read: {e}"))?;
            if let Some(retry_at) = retry_at {
                made_due.push(MadeDueRow {
                    id: id.to_string(),
                    next_retry_at: Some(retry_at),
                });
            }
        }
        if made_due.is_empty() {
            return Ok(MakeDueResult {
                made_due,
                audit_id: None,
            });
        }

        let audit_id = Uuid::new_v4().to_string();
        let payload = serde_json::json!({
            "actionId": "syncNow",
            "issueCode": issue_code,
            "outcome": "pending",
            "snapshotKind": "retry_schedule",
            "madeDue": made_due,
        });
        conn.execute(
            "INSERT INTO recovery_action_log
                (id, action_id, issue_code, entity_type, success, message, payload_json)
             VALUES (?1, 'syncNow', ?2, 'parity_sync_queue', 0, ?3, ?4)",
            params![
                audit_id,
                issue_code,
                format!("{} row(s) made due", made_due.len()),
                payload.to_string()
            ],
        )
        .map_err(|e| format!("sync_queue make due audit: {e}"))?;

        let update_sql = format!(
            "UPDATE parity_sync_queue SET next_retry_at = NULL
              WHERE id = ?1
                AND status = 'pending'
                AND next_retry_at = ?2
                AND {generic_owner}
                AND {ownership_exclusion}"
        );
        for row in &made_due {
            conn.execute(&update_sql, params![row.id, row.next_retry_at])
                .map_err(|e| format!("sync_queue make due: {e}"))?;
        }
        Ok(MakeDueResult {
            made_due,
            audit_id: Some(audit_id),
        })
    })
}

/// Renderer-visible parity rows by id: a Health action reads the rows it
/// works on before and after, and a row not returned is gone. The list the
/// Health view shows is capped and sorted by status, so a row could leave it
/// without being sent.
pub(crate) fn renderer_items_by_id(
    conn: &Connection,
    item_ids: &[String],
) -> Result<Vec<SyncQueueItem>, String> {
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<&str> = item_ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty() && seen.insert(id.to_string()))
        .take(MAX_ITEMS_BY_ID)
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let placeholders = (1..=ids.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, COALESCE(module_type, 'orders'), conflict_strategy, version,
                claim_generation, CASE WHEN {not_set_aside} THEN status ELSE 'set_aside' END
           FROM parity_sync_queue
          WHERE id IN ({placeholders})
            AND {generic_owner}
            AND {ownership_exclusion}
          ORDER BY created_at ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue items by id prepare: {e}"))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(ids.iter()), |row| {
            Ok(SyncQueueItem {
                id: row.get(0)?,
                table_name: row.get(1)?,
                record_id: row.get(2)?,
                operation: row.get(3)?,
                data: row.get(4)?,
                organization_id: row.get(5)?,
                created_at: row.get(6)?,
                attempts: row.get(7)?,
                last_attempt: row.get(8)?,
                error_message: row.get(9)?,
                next_retry_at: row.get(10)?,
                retry_delay_ms: row.get(11)?,
                priority: row.get(12)?,
                module_type: row.get(13)?,
                conflict_strategy: row.get(14)?,
                version: row.get(15)?,
                claim_generation: row.get(16)?,
                status: row.get(17)?,
            })
        })
        .map_err(|e| format!("sync_queue items by id query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sync_queue items by id row: {e}"))
}

pub fn retry_items_by_module(
    conn: &Connection,
    module_type: &str,
) -> Result<RetryItemsResult, String> {
    retry_transaction(conn, |conn| {
        let semantic_reserved = semantic_reserved_repair_owner_predicate("parity_sync_queue");
        let financial = semantic_repair_financial_queue_owner_predicate("parity_sync_queue");
        let includes_repair = if module_type.trim().eq_ignore_ascii_case("repairs") {
            true
        } else {
            conn.query_row(
                &format!(
                    "SELECT EXISTS(
                     SELECT 1 FROM parity_sync_queue
                      WHERE module_type = ?1
                        AND {semantic_reserved}
                 )"
                ),
                [module_type],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| format!("sync_queue retry module repair guard: {error}"))?
        };
        if includes_repair {
            return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string());
        }
        let includes_repair_financial = conn
            .query_row(
                &format!(
                    "SELECT EXISTS(
                         SELECT 1 FROM parity_sync_queue
                          WHERE module_type = ?1
                            AND {financial}
                     )"
                ),
                [module_type],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| format!("sync_queue retry module financial guard: {error}"))?;
        if includes_repair_financial {
            return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".to_string());
        }
        let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
        // "Retry all" skips every set-aside row (Ω4).
        let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
        let update_sql = format!(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 attempts = 0,
                 error_message = NULL,
                 next_retry_at = NULL,
                 last_attempt = NULL,
                 retry_delay_ms = ?1
             WHERE module_type = ?2
               AND status IN ('pending', 'failed', 'conflict')
               AND {generic_owner}
               AND {not_set_aside}"
        );
        let retried = conn
            .execute(
                &update_sql,
                params![DEFAULT_INITIAL_RETRY_DELAY_MS, module_type],
            )
            .map_err(|e| format!("sync_queue retry_items_by_module: {e}"))?;

        Ok(RetryItemsResult {
            retried: retried as i64,
        })
    })
}

pub(crate) fn renderer_retry_items_by_module(
    conn: &Connection,
    module_type: &str,
) -> Result<RetryItemsResult, String> {
    if module_type.trim().eq_ignore_ascii_case("repairs") {
        return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string());
    }
    retry_transaction(conn, quarantine_existing_refused_table_batches)?;
    let generic_owner = renderer_visible_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let replayable = table_mutation_replayable_predicate("parity_sync_queue");
    // Health "retry all" skips every set-aside row (Ω4).
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let sql = format!(
        "UPDATE parity_sync_queue
         SET status = 'pending', attempts = 0, error_message = NULL,
             next_retry_at = NULL, last_attempt = NULL, retry_delay_ms = ?1
         WHERE module_type = ?2
           AND {generic_owner}
           AND {replayable}
           AND {ownership_exclusion}
           AND {not_set_aside}
           AND status IN ('pending', 'failed', 'conflict')"
    );
    let retried = conn
        .execute(&sql, params![DEFAULT_INITIAL_RETRY_DELAY_MS, module_type])
        .map_err(|e| format!("sync_queue renderer retry module: {e}"))?;
    Ok(RetryItemsResult {
        retried: retried as i64,
    })
}

pub(crate) fn renderer_retryable_item_ids_by_module(
    conn: &Connection,
    module_type: &str,
    limit: usize,
) -> Result<Vec<String>, String> {
    let module_type = module_type.trim();
    if module_type.is_empty() {
        return Err("PARITY_MODULE_REQUIRED".to_string());
    }
    if module_type.eq_ignore_ascii_case("repairs") {
        return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string());
    }
    let generic_owner = renderer_visible_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");
    let replayable = table_mutation_replayable_predicate("parity_sync_queue");
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let sql = format!(
        "SELECT id
           FROM parity_sync_queue
          WHERE module_type = ?1
            AND status IN ('pending', 'failed', 'conflict')
            AND {generic_owner}
           AND {replayable}
            AND {ownership_exclusion}
            AND {not_set_aside}
          ORDER BY priority DESC, created_at ASC, id ASC
          LIMIT ?2"
    );
    let bounded_limit = limit.clamp(1, 500) as i64;
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| format!("sync_queue renderer module list prepare: {error}"))?;
    let rows = statement
        .query_map(params![module_type, bounded_limit], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| format!("sync_queue renderer module list query: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("sync_queue renderer module list row: {error}"))
}

pub fn list_conflict_audit_entries(
    conn: &Connection,
    limit: i64,
) -> Result<Vec<ConflictAuditEntry>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, operation_type, entity_id, entity_type, local_version,
                    server_version, timestamp, discarded_payload, resolution,
                    is_monetary, reviewed_by_operator
             FROM conflict_audit_log
             ORDER BY timestamp DESC
             LIMIT ?1",
        )
        .map_err(|e| format!("sync_queue list_conflict_audit_entries prepare: {e}"))?;

    let rows = stmt
        .query_map(params![limit.clamp(1, 500)], |row| {
            Ok(ConflictAuditEntry {
                id: row.get(0)?,
                operation_type: row.get(1)?,
                entity_id: row.get(2)?,
                entity_type: row.get(3)?,
                local_version: row.get(4)?,
                server_version: row.get(5)?,
                timestamp: row.get(6)?,
                discarded_payload: row.get(7)?,
                resolution: row.get(8)?,
                is_monetary: row.get::<_, i64>(9)? != 0,
                reviewed_by_operator: row.get::<_, i64>(10)? != 0,
            })
        })
        .map_err(|e| format!("sync_queue list_conflict_audit_entries query: {e}"))?;

    Ok(rows.filter_map(Result::ok).collect())
}

pub(crate) fn renderer_list_conflict_audit_entries(
    conn: &Connection,
    limit: i64,
) -> Result<Vec<ConflictAuditEntry>, String> {
    let direct_exclusion = format!(
        "NOT ({})",
        semantic_repair_audit_owner_predicate("conflict_audit_log")
    );
    let ownership_exclusion = renderer_non_repair_conflict_owner_predicate("conflict_audit_log");
    let sql = format!(
        "SELECT id, operation_type, entity_id, entity_type, local_version,
                server_version, timestamp, discarded_payload, resolution,
                is_monetary, reviewed_by_operator
         FROM conflict_audit_log
         WHERE {direct_exclusion}
           AND {ownership_exclusion}
         ORDER BY timestamp DESC
         LIMIT ?1"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue renderer conflict list prepare: {e}"))?;
    let rows = stmt
        .query_map(params![limit.clamp(1, 500)], |row| {
            Ok(ConflictAuditEntry {
                id: row.get(0)?,
                operation_type: row.get(1)?,
                entity_id: row.get(2)?,
                entity_type: row.get(3)?,
                local_version: row.get(4)?,
                server_version: row.get(5)?,
                timestamp: row.get(6)?,
                discarded_payload: row.get(7)?,
                resolution: row.get(8)?,
                is_monetary: row.get::<_, i64>(9)? != 0,
                reviewed_by_operator: row.get::<_, i64>(10)? != 0,
            })
        })
        .map_err(|e| format!("sync_queue renderer conflict list query: {e}"))?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// Mark an item as successfully processed and remove it from the queue.
///
/// Wave 10 H8: takes the caller's `expected_generation` (the
/// `claim_generation` from the `SyncQueueItem` returned by `dequeue`)
/// and only deletes the row when the caller's generation matches the
/// row's current generation. A late ack from a worker whose lease
/// expired (and whose generation was bumped by
/// `recover_stale_processing_items`) is silently dropped — the row
/// stays in its current state (already reclaimed by another worker,
/// or already success-deleted by the worker that owned the new
/// generation).
///
/// Returns `Ok(())` in BOTH cases (deleted and no-op). Callers do not
/// need to distinguish — the only relevant invariant is "this caller's
/// success ack will not corrupt a fresh in-flight claim". A debug log
/// records the no-op for observability.
pub fn mark_success(
    conn: &Connection,
    item_id: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let rows_affected = conn
        .execute(
            "DELETE FROM parity_sync_queue
             WHERE id = ?1 AND claim_generation = ?2",
            params![item_id, expected_generation],
        )
        .map_err(|e| format!("sync_queue mark_success: {e}"))?;

    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "Wave 10 H8: mark_success no-op — claim_generation mismatch (row reclaimed by another worker or already deleted)"
        );
    } else {
        // Ω2: the row left the queue, and its scheduling history with it.
        delete_retry_schedule_audit(conn, item_id)?;
        let _ = crate::order_notice_recovery::observe("queue_employee_ack",
            conn.execute("UPDATE recovery_action_log SET success=1,payload_json=json_set(payload_json,'$.outcome','resolved') WHERE issue_id=?1 AND json_extract(payload_json,'$.employeeOrderAttempt')=1",[item_id]).map_err(|e|e.to_string()));
    }

    Ok(())
}

/// The office's own token for "this phone or email already belongs to a record
/// I hold", as `server_conflict_reason` renders its 409 body.
pub const SERVER_CONFLICT_DUPLICATE_MARKER: &str = "SERVER_CONFLICT_DUPLICATE";

/// A customer INSERT the office rejected as a duplicate.
///
/// The office refuses to merge on the till's behalf, and that refusal is
/// deliberate: a terminal must not be able to pull a stranger's record by
/// guessing a phone number, and two people behind one number must never be
/// fused by a background worker. So it answers `DUPLICATE` and tells the
/// operator to "select it explicitly" — which no replay worker can do.
///
/// That is the whole of the 17/09/2026 incident. One such row sat in the queue
/// for twenty hours with `attempts = 0` and no `next_retry_at`, holding the
/// sync card red, while the recovery assistant offered only «retry» — an
/// action that cannot, by construction, resolve a duplicate.
#[derive(Clone, Debug, PartialEq)]
pub struct DuplicateCustomerConflict {
    pub item_id: String,
    pub record_id: String,
    pub claim_generation: i64,
    pub phone: Option<String>,
    pub email: Option<String>,
}

/// What adopting the office's record actually changed on this terminal.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateCustomerAdoption {
    pub remote_customer_id: String,
    pub local_record_id: String,
    pub relinked_orders: usize,
    pub relinked_queue_rows: usize,
}

fn duplicate_conflict_payload_field(payload: &Value, keys: &[&str]) -> Option<String> {
    string_field(payload, keys).filter(|value| !value.trim().is_empty())
}

/// Read one blocked row and decide whether it is a duplicate-customer conflict.
///
/// Returns `Ok(None)` for anything else, so the caller can tell "not this kind
/// of problem" from "the lookup failed" without matching on an error string.
pub fn find_duplicate_customer_conflict(
    conn: &Connection,
    item_id: &str,
) -> Result<Option<DuplicateCustomerConflict>, String> {
    let row = conn
        .query_row(
            "SELECT record_id, operation, status, data, error_message, claim_generation
             FROM parity_sync_queue
             WHERE id = ?1
               AND table_name = 'customers'",
            params![item_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("sync_queue find_duplicate_customer_conflict: {error}"))?;

    let Some((record_id, operation, status, data, error_message, claim_generation)) = row else {
        return Ok(None);
    };

    if !operation.eq_ignore_ascii_case("INSERT") || status != "conflict" {
        return Ok(None);
    }
    if !error_message
        .as_deref()
        .unwrap_or_default()
        .contains(SERVER_CONFLICT_DUPLICATE_MARKER)
    {
        return Ok(None);
    }

    let payload =
        serde_json::from_str::<Value>(&data).unwrap_or_else(|_| Value::Object(Map::new()));

    Ok(Some(DuplicateCustomerConflict {
        item_id: item_id.to_string(),
        record_id,
        claim_generation,
        phone: duplicate_conflict_payload_field(
            &payload,
            &[
                "phone",
                "customerPhone",
                "customer_phone",
                "mobile",
                "telephone",
            ],
        ),
        email: duplicate_conflict_payload_field(
            &payload,
            &["email", "customerEmail", "customer_email"],
        ),
    }))
}

/// Adopt the office's existing customer in place of the local duplicate.
///
/// This is the operator's «select it explicitly», carried out on the record the
/// office itself handed back: the cached copy becomes the office's, every local
/// row that pointed at the local placeholder points at the office id instead,
/// and the INSERT that can never succeed leaves the queue. Nothing is merged
/// upward — no write of any kind reaches the office from here.
pub fn adopt_remote_customer_for_conflict(
    conn: &Connection,
    conflict: &DuplicateCustomerConflict,
    remote_customer: &Value,
) -> Result<DuplicateCustomerAdoption, String> {
    let remote_id = duplicate_conflict_payload_field(remote_customer, &["id", "customerId"])
        .ok_or_else(|| "DUPLICATE_CONFLICT_REMOTE_CUSTOMER_HAS_NO_ID".to_string())?;
    if remote_id == conflict.record_id {
        return Err("DUPLICATE_CONFLICT_REMOTE_CUSTOMER_IS_THE_LOCAL_ROW".to_string());
    }

    retry_transaction(conn, |conn| {
        // Re-read inside the transaction. The office lookup between finding
        // this row and applying the adoption is a real window: a conflict can
        // be requeued by `revalidate_parked_conflicts` while it is open, and a
        // requeued row is the queue's to replay, not ours to retire.
        let live = find_duplicate_customer_conflict(conn, conflict.item_id.as_str())?;
        if live.as_ref() != Some(conflict) {
            return Err("DUPLICATE_CONFLICT_ROW_MOVED_WHILE_RESOLVING".to_string());
        }

        let mut cache = read_local_json_array_setting(conn, "customer_cache_v1");
        cache.retain(|entry| {
            !string_field(entry, &["id", "customerId"])
                .is_some_and(|candidate| candidate == conflict.record_id)
        });
        let normalized = remote_customer.clone();
        if let Some(existing) = cache.iter_mut().find(|entry| {
            string_field(entry, &["id", "customerId"])
                .is_some_and(|candidate| candidate == remote_id)
        }) {
            *existing = normalized;
        } else {
            cache.push(normalized);
        }
        write_local_json_array_setting(conn, "customer_cache_v1", &cache)?;

        let relinked_orders = conn
            .execute(
                "UPDATE orders SET customer_id = ?1 WHERE customer_id = ?2",
                params![remote_id.as_str(), conflict.record_id.as_str()],
            )
            .map_err(|error| format!("sync_queue adopt_remote_customer relink orders: {error}"))?;

        let relinked_queue_rows =
            relink_queued_customer_children(conn, conflict.record_id.as_str(), remote_id.as_str())?;

        mark_success(conn, conflict.item_id.as_str(), conflict.claim_generation)?;

        Ok(DuplicateCustomerAdoption {
            remote_customer_id: remote_id.clone(),
            local_record_id: conflict.record_id.clone(),
            relinked_orders,
            relinked_queue_rows,
        })
    })
}

/// Queued rows that name the local customer in their payload — addresses above
/// all — would replay against an id the office has never seen. Point them at
/// the adopted record while they are still in the queue.
fn relink_queued_customer_children(
    conn: &Connection,
    local_customer_id: &str,
    remote_customer_id: &str,
) -> Result<usize, String> {
    relink_queued_customer_children_ids(conn, local_customer_id, remote_customer_id)
        .map(|relinked| relinked.len())
}

/// `relink_queued_customer_children`, returning the queue ids it relinked.
fn relink_queued_customer_children_ids(
    conn: &Connection,
    local_customer_id: &str,
    remote_customer_id: &str,
) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, data
             FROM parity_sync_queue
             WHERE table_name IN ('customer_addresses', 'customers')
               AND data LIKE ?1",
        )
        .map_err(|error| format!("sync_queue relink_queued_customer_children prepare: {error}"))?;
    let rows: Vec<(String, String)> = statement
        .query_map(params![format!("%{local_customer_id}%")], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("sync_queue relink_queued_customer_children query: {error}"))?
        .filter_map(Result::ok)
        .collect();
    drop(statement);

    let mut relinked = Vec::new();
    for (queue_id, data) in rows {
        let Ok(mut payload) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(object) = payload.as_object_mut() else {
            continue;
        };
        let mut changed = false;
        for key in ["customer_id", "customerId"] {
            if object
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| value == local_customer_id)
            {
                object.insert(
                    key.to_string(),
                    Value::String(remote_customer_id.to_string()),
                );
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        conn.execute(
            "UPDATE parity_sync_queue SET data = ?1 WHERE id = ?2",
            params![payload.to_string(), queue_id.as_str()],
        )
        .map_err(|error| format!("sync_queue relink_queued_customer_children update: {error}"))?;
        relinked.push(queue_id);
    }

    Ok(relinked)
}

/// Cache field that remembers the local `cust-` id a synced customer replaced,
/// so an edit started on the local id (a form opened before the INSERT
/// landed) still reaches the office record.
pub const LOCAL_CUSTOMER_ALIAS_FIELD: &str = "local_customer_id";

/// What happened to an edit of a record that so far exists only as a queued
/// INSERT on this terminal (a customer or address saved while offline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedInsertMerge {
    /// The edit was folded into the queued INSERT. `requeued`: the INSERT had
    /// failed or was parked, and goes back to pending with the corrected
    /// record (the old failure belonged to the old payload).
    Merged { queue_id: String, requeued: bool },
    /// The INSERT is being sent right now. Merging could lose the edit (the
    /// in-flight request carries the old payload and its success deletes the
    /// row), so the caller asks the cashier to retry in a moment.
    InFlight,
    /// No INSERT for this id is queued: it already synced, or never existed.
    NotQueued,
}

/// Status of the newest queued INSERT for a customer-directory record.
pub fn queued_customer_directory_insert_status(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
) -> Result<Option<String>, String> {
    if !matches!(table_name, "customers" | "customer_addresses") {
        return Ok(None);
    }
    conn.query_row(
        "SELECT status FROM parity_sync_queue
          WHERE table_name = ?1 AND operation = 'INSERT' AND record_id = ?2
          ORDER BY created_at DESC, id DESC
          LIMIT 1",
        params![table_name, record_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| format!("sync_queue queued_customer_directory_insert_status: {error}"))
}

/// Fold an edit into the queued INSERT of a customer or address that the
/// office has not acknowledged yet, instead of queueing an UPDATE against an
/// id the office has never seen (it replays to 404 forever — the 2026-09-28
/// audit, VERIFY (d)). Covers every unsynced INSERT state: pending rows keep
/// their schedule; failed and conflict rows go back to pending with a fresh
/// retry budget because their payload changed; a processing row is never
/// touched. A `null` change removes the key, except a customer's `name` and
/// `phone`, which a create cannot do without.
pub fn merge_into_queued_customer_directory_insert(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    changes: &Map<String, Value>,
) -> Result<QueuedInsertMerge, String> {
    if !matches!(table_name, "customers" | "customer_addresses") {
        return Ok(QueuedInsertMerge::NotQueued);
    }
    retry_transaction(conn, |conn| {
        let row = conn
            .query_row(
                "SELECT id, status, data FROM parity_sync_queue
                  WHERE table_name = ?1 AND operation = 'INSERT' AND record_id = ?2
                  ORDER BY created_at DESC, id DESC
                  LIMIT 1",
                params![table_name, record_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("sync_queue merge queued insert read: {error}"))?;
        let Some((queue_id, status, data)) = row else {
            return Ok(QueuedInsertMerge::NotQueued);
        };
        if status == "processing" {
            return Ok(QueuedInsertMerge::InFlight);
        }

        let mut payload = serde_json::from_str::<Value>(&data)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        if let Some(object) = payload.as_object_mut() {
            for (key, value) in changes {
                if matches!(key.as_str(), "id" | "version" | "expected_version") {
                    continue;
                }
                if value.is_null() {
                    if table_name == "customers" && matches!(key.as_str(), "name" | "phone") {
                        continue;
                    }
                    object.remove(key);
                } else {
                    object.insert(key.clone(), value.clone());
                }
            }
        }

        let requeued = status != "pending";
        let changed_rows = if requeued {
            conn.execute(
                "UPDATE parity_sync_queue
                    SET data = ?1, status = 'pending', attempts = 0,
                        error_message = NULL, next_retry_at = NULL,
                        last_attempt = NULL, retry_delay_ms = ?2
                  WHERE id = ?3 AND status = ?4",
                params![
                    payload.to_string(),
                    DEFAULT_INITIAL_RETRY_DELAY_MS,
                    queue_id.as_str(),
                    status.as_str()
                ],
            )
        } else {
            conn.execute(
                "UPDATE parity_sync_queue SET data = ?1 WHERE id = ?2 AND status = 'pending'",
                params![payload.to_string(), queue_id.as_str()],
            )
        }
        .map_err(|error| format!("sync_queue merge queued insert write: {error}"))?;
        if changed_rows == 0 {
            return Ok(QueuedInsertMerge::InFlight);
        }

        // Keys only: the payload carries the customer's contact details.
        info!(
            queue_id = %queue_id,
            table_name,
            previous_status = %status,
            requeued,
            fields = %changes.keys().cloned().collect::<Vec<_>>().join(","),
            "Merged an edit into a queued customer-directory INSERT"
        );
        Ok(QueuedInsertMerge::Merged { queue_id, requeued })
    })
}

/// What happened to a queued address INSERT when its address was deleted
/// before it ever reached the office.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedInsertWithdrawal {
    Withdrawn {
        queue_id: String,
    },
    /// Being sent right now; left alone.
    InFlight,
    NotQueued,
}

/// Drop the queued INSERT of an address the cashier deleted before it was
/// ever sent. Replaying it would create an address the cashier removed.
pub fn withdraw_queued_customer_address_insert(
    conn: &Connection,
    address_id: &str,
) -> Result<QueuedInsertWithdrawal, String> {
    retry_transaction(conn, |conn| {
        let row = conn
            .query_row(
                "SELECT id, status FROM parity_sync_queue
                  WHERE table_name = 'customer_addresses' AND operation = 'INSERT'
                    AND record_id = ?1
                  ORDER BY created_at DESC, id DESC
                  LIMIT 1",
                params![address_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| format!("sync_queue withdraw address insert read: {error}"))?;
        let Some((queue_id, status)) = row else {
            return Ok(QueuedInsertWithdrawal::NotQueued);
        };
        if status == "processing" {
            return Ok(QueuedInsertWithdrawal::InFlight);
        }
        let deleted = conn
            .execute(
                "DELETE FROM parity_sync_queue WHERE id = ?1 AND status = ?2",
                params![queue_id.as_str(), status.as_str()],
            )
            .map_err(|error| format!("sync_queue withdraw address insert: {error}"))?;
        if deleted == 0 {
            return Ok(QueuedInsertWithdrawal::InFlight);
        }
        info!(
            queue_id = %queue_id,
            previous_status = %status,
            "Withdrew the queued INSERT of an address deleted before it synced"
        );
        Ok(QueuedInsertWithdrawal::Withdrawn { queue_id })
    })
}

/// The office id that replaced a local `cust-` customer, from the cached
/// record's alias (`LOCAL_CUSTOMER_ALIAS_FIELD`). A row queued after that
/// customer's INSERT synced (or one the relink missed) replays against the
/// office record instead of the local id the office has never seen.
fn synced_office_customer_id(conn: &Connection, customer_id: &str) -> Option<String> {
    let customer_id = customer_id.trim();
    if !customer_id.starts_with("cust-") {
        return None;
    }
    let mut aliases = read_local_json_array_setting(conn, "customer_cache_v1");
    aliases.extend(read_local_json_array_setting(
        conn,
        "customer_replay_aliases_v1",
    ));
    aliases.iter().find_map(|entry| {
        let alias = string_field(entry, &[LOCAL_CUSTOMER_ALIAS_FIELD])?;
        if alias.trim() != customer_id {
            return None;
        }
        string_field(entry, &["id", "customerId"])
            .filter(|office_id| !office_id.trim().is_empty() && office_id != customer_id)
    })
}

/// The office's record for a customer INSERT that just succeeded.
fn synced_customer_record(response: Option<&Value>) -> Option<(String, Value)> {
    let response = response?;
    let record = response
        .get("data")
        .filter(|value| value.is_object())
        .or_else(|| response.get("customer").filter(|value| value.is_object()))?;
    let remote_id = string_field(record, &["id"]).filter(|id| !id.trim().is_empty())?;
    Some((remote_id, record.clone()))
}

/// A customer created on this terminal (`cust-…`) just reached the office,
/// which answered with its own id. Replace the local placeholder everywhere
/// this terminal still names it: the cached customer (keeping the local id
/// as an alias), local orders, and queued rows (addresses added meanwhile,
/// legacy UPDATE rows). Rows that already failed with a 404 *because* the
/// office did not know the local id yet go back to pending — the only
/// automatic requeue here, and it is limited to exactly that failure.
fn remap_synced_local_customer(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> Result<(), String> {
    if item.operation != "INSERT" {
        return Ok(());
    }
    let Some((remote_id, record)) = synced_customer_record(response) else {
        return Ok(());
    };
    let local_id = item.record_id.trim();
    if local_id.is_empty() || remote_id == local_id {
        return Ok(());
    }

    let mut cache = read_local_json_array_setting(conn, "customer_cache_v1");
    let take = |cache: &mut Vec<Value>, id: &str| {
        cache
            .iter()
            .position(|entry| {
                string_field(entry, &["id", "customerId"]).is_some_and(|candidate| candidate == id)
            })
            .map(|index| cache.remove(index))
    };
    let local_entry = take(&mut cache, local_id);
    let remote_entry = take(&mut cache, remote_id.as_str());
    let mut merged = remote_entry
        .or(local_entry)
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    if let (Some(target), Some(source)) = (merged.as_object_mut(), record.as_object()) {
        for (key, value) in source {
            let keep_cached_addresses = key == "addresses"
                && value.as_array().map(Vec::is_empty).unwrap_or(true)
                && target
                    .get("addresses")
                    .and_then(Value::as_array)
                    .is_some_and(|addresses| !addresses.is_empty());
            if !keep_cached_addresses {
                target.insert(key.clone(), value.clone());
            }
        }
        target.insert("id".to_string(), Value::String(remote_id.clone()));
        target.insert(
            LOCAL_CUSTOMER_ALIAS_FIELD.to_string(),
            Value::String(local_id.to_string()),
        );
    }
    cache.push(merged);
    write_local_json_array_setting(conn, "customer_cache_v1", &cache)?;

    let relinked_orders = conn
        .execute(
            "UPDATE orders SET customer_id = ?1 WHERE customer_id = ?2",
            params![remote_id.as_str(), local_id],
        )
        .map_err(|error| format!("sync_queue remap local customer orders: {error}"))?;

    let mut relinked_rows = relink_queued_customer_children_ids(conn, local_id, &remote_id)?;
    let mut statement = conn
        .prepare(
            "SELECT id FROM parity_sync_queue
              WHERE table_name = 'customers' AND record_id = ?1
                AND operation <> 'INSERT' AND id <> ?2",
        )
        .map_err(|error| format!("sync_queue remap local customer rows prepare: {error}"))?;
    let customer_rows: Vec<String> = statement
        .query_map(params![local_id, item.id.as_str()], |row| row.get(0))
        .map_err(|error| format!("sync_queue remap local customer rows query: {error}"))?
        .filter_map(Result::ok)
        .collect();
    drop(statement);
    for queue_id in &customer_rows {
        conn.execute(
            "UPDATE parity_sync_queue SET record_id = ?1 WHERE id = ?2",
            params![remote_id.as_str(), queue_id.as_str()],
        )
        .map_err(|error| format!("sync_queue remap local customer row: {error}"))?;
    }
    relinked_rows.extend(customer_rows);
    relinked_rows.sort();
    relinked_rows.dedup();

    let mut requeued = 0usize;
    for queue_id in &relinked_rows {
        requeued += conn
            .execute(
                "UPDATE parity_sync_queue
                    SET status = 'pending', attempts = 0, error_message = NULL,
                        next_retry_at = NULL, last_attempt = NULL, retry_delay_ms = ?1
                  WHERE id = ?2
                    AND status = 'failed'
                    AND error_message LIKE 'HTTP_404_CLIENT_ERROR%'",
                params![DEFAULT_INITIAL_RETRY_DELAY_MS, queue_id.as_str()],
            )
            .map_err(|error| format!("sync_queue remap local customer requeue: {error}"))?;
    }

    info!(
        local_customer_id = %local_id,
        remote_customer_id = %remote_id,
        relinked_orders,
        relinked_queue_rows = relinked_rows.len(),
        requeued_not_found_rows = requeued,
        "Local customer reached the office; placeholder id replaced"
    );
    Ok(())
}

/// Mark an item as failed with exponential backoff for retry.
///
/// If max retries are exhausted, the item status changes to `failed`.
///
/// Returns an authoritative, generation-fenced mutation outcome. The
/// transition bit is true exactly when this call changed a live processing
/// row into a max-attempt terminal failure; the optional monetary notice is
/// produced by that same transition and is therefore exactly-once.
pub fn mark_failure(
    conn: &Connection,
    item_id: &str,
    error_message: &str,
    expected_generation: i64,
) -> Result<MarkFailureOutcome, String> {
    retry_transaction(conn, |conn| {
        mark_failure_in_transaction(conn, item_id, error_message, expected_generation)
    })
}

/// A queue failure must not leave its payment mirror looking like an active
/// network request. Also repairs mirrors left behind by older application runs.
fn reconcile_payment_queue_mirrors(conn: &Connection, item_id: Option<&str>) -> Result<(), String> {
    let owner = semantic_generic_nonfinancial_owner_predicate("q");
    let query = format!("SELECT p.id, q.status, q.attempts, q.error_message, q.next_retry_at FROM order_payments p
        JOIN parity_sync_queue q ON q.id = (SELECT latest.id FROM parity_sync_queue latest
          WHERE latest.table_name = 'payments' AND latest.record_id = p.id ORDER BY latest.created_at DESC LIMIT 1)
        WHERE {owner} AND (?1 IS NULL OR q.id = ?1)");
    let mut statement = conn.prepare(&query).map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![item_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(statement);
    for (id, status, attempts, error, next_retry) in rows {
        let state = match status.as_str() {
            "processing" => "syncing",
            "failed" | "conflict" => "failed",
            _ if error
                .as_deref()
                .is_some_and(|reason| reason.starts_with("Waiting for parent order")) =>
            {
                "waiting_parent"
            }
            _ => "pending",
        };
        let sync_status = if state == "failed" {
            "failed"
        } else {
            "pending"
        };
        let next_retry = if state == "failed" { None } else { next_retry };
        conn.execute("UPDATE order_payments SET sync_state = ?1, sync_status = ?2, sync_retry_count = ?3, sync_last_error = ?4, sync_next_retry_at = ?6
            WHERE id = ?5 AND (sync_state <> ?1 OR sync_status <> ?2 OR sync_retry_count <> ?3 OR sync_last_error IS NOT ?4 OR sync_next_retry_at IS NOT ?6)",
            params![state, sync_status, attempts, error, id, next_retry]).map_err(|error| error.to_string())?;
    }
    conn.execute(&format!("UPDATE parity_sync_queue AS q SET next_retry_at = NULL WHERE q.table_name = 'payments' AND q.status IN ('failed', 'conflict') AND q.next_retry_at IS NOT NULL AND {owner} AND (?1 IS NULL OR q.id = ?1)"), params![item_id])
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn mark_failure_in_transaction(
    conn: &Connection,
    item_id: &str,
    error_message: &str,
    expected_generation: i64,
) -> Result<MarkFailureOutcome, String> {
    let now = Utc::now().to_rfc3339();
    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let canonical_repair = canonical_repair_owner_predicate("parity_sync_queue");
    let live_owner = format!("({generic_owner} OR {canonical_repair})");

    // Get current attempts, retry delay, and module type. The module
    // type drives the per-class retry cap below (Wave 2a).
    let read_sql = format!(
        "SELECT attempts, retry_delay_ms, module_type, error_message,
                table_name IN ('orders', 'staff_shifts') AND operation='INSERT'
           FROM parity_sync_queue
          WHERE id = ?1
            AND status = 'processing'
            AND claim_generation = ?2
            AND {live_owner}"
    );
    let Some((attempts, retry_delay_ms, module_type, previous_error, order_or_shift_create)): Option<(
        i64,
        i64,
        String,
        Option<String>,
        bool,
    )> = conn
        .query_row(&read_sql, params![item_id, expected_generation], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .optional()
        .map_err(|e| format!("sync_queue mark_failure read: {e}"))?
    else {
        return Ok(MarkFailureOutcome::default());
    };

    record_customer_address_default_recovery_outcome(
        conn,
        item_id,
        if error_message == "NETWORK_ERROR" {
            "unknown"
        } else {
            "failed"
        },
    )?;

    let new_attempts = attempts.saturating_add(1);
    let transient = is_safe_transient_retry(error_message, &module_type);
    // Ω9: a 500 on money retries for 24 h from its first 500, then
    // dead-letters as before. The stored code carries that first time.
    let monetary_500 = if order_or_shift_create {
        order_create_500_window(
            conn,
            item_id,
            previous_error.as_deref(),
            error_message == HTTP_500_SERVER_ERROR,
        )?
        .filter(|_| error_message == HTTP_500_SERVER_ERROR)
        .map(|(stored_code, within)| Monetary500Window {
            stored_code,
            within,
        })
    } else {
        monetary_500_window(
            error_message,
            is_monetary_module(&module_type),
            previous_error.as_deref(),
            Utc::now(),
        )
    };
    let keeps_retrying = transient || monetary_500.as_ref().is_some_and(|window| window.within);
    let stored_error = match monetary_500.as_ref() {
        Some(window) if window.within => window.stored_code.as_str(),
        _ => error_message,
    };

    if (new_attempts >= MAX_RETRY_ATTEMPTS && !keeps_retrying)
        || (order_or_shift_create && monetary_500.as_ref().is_some_and(|window| !window.within))
    {
        // Max retries exhausted -- mark as permanently failed.
        // Wave 10 H8 sub-follow-up: the guard predicate
        // `claim_generation = ?N` mirrors the `mark_success` shape.
        // If the row was reclaimed (generation bumped beneath us)
        // the UPDATE affects 0 rows, we skip the dead-letter path
        // entirely, and return Ok(None) — the fresh claimer's own
        // ack determines the row's terminal state.
        let terminal_sql = format!(
            "UPDATE parity_sync_queue
                 SET status = 'failed', attempts = ?1, last_attempt = ?2,
                     error_message = ?3, next_retry_at = NULL
                 WHERE id = ?4
                   AND status = 'processing'
                   AND claim_generation = ?5
                   AND {live_owner}"
        );
        let rows_affected = conn
            .execute(
                &terminal_sql,
                params![
                    new_attempts,
                    now,
                    error_message,
                    item_id,
                    expected_generation
                ],
            )
            .map_err(|e| format!("sync_queue mark_failed: {e}"))?;
        if rows_affected == 0 {
            debug!(
                expected_generation,
                "Wave 10 H8: mark_failure (terminal) no-op — claim_generation mismatch"
            );
            return Ok(MarkFailureOutcome::default());
        }

        // Wave 4 H: log at ERROR for monetary items so the audit log
        // has a specific searchable marker. Non-monetary items stay at
        // WARN.
        let monetary_category = monetary_dead_letter_category(&module_type);
        if let Some(category) = monetary_category {
            tracing::error!(
                category = ?category,
                attempts = new_attempts,
                "MONETARY sync_queue item dead-lettered (operator intervention required)"
            );
        } else {
            warn!(
                attempts = new_attempts,
                "Sync queue item exhausted max retries, marked as failed"
            );
        }
        reconcile_payment_queue_mirrors(conn, Some(item_id))?;
        return Ok(MarkFailureOutcome {
            applied: true,
            transitioned_to_dead_letter: true,
            monetary_notice: monetary_category.map(|category| MonetaryDeadLetter { category }),
        });
    } else {
        // Wave 2a: jittered exponential backoff with per-class caps.
        // Without jitter, a whole fleet of terminals recovering from
        // the same outage retries in perfect lockstep and re-DoSes the
        // server. Monetary items use a longer cap (5 min) so the
        // same bucket of failing payments does not hammer the server
        // at 60 s intervals indefinitely.
        let new_delay = compute_next_retry_delay_ms(retry_delay_ms, &module_type);
        let next_retry = Utc::now() + ChronoDuration::milliseconds(new_delay);

        // Wave 10 H8 sub-follow-up: same `claim_generation` guard
        // as the terminal-failed branch above. If a stale claimer's
        // failure ack lands after recover_stale bumped the
        // generation, the UPDATE affects 0 rows and we drop the
        // attempts bump silently — the fresh claimer's `attempts`
        // counter is preserved.
        let retry_sql = format!(
            "UPDATE parity_sync_queue
                 SET status = 'pending', attempts = ?1, last_attempt = ?2,
                     error_message = ?3, retry_delay_ms = ?4,
                     next_retry_at = ?5
                 WHERE id = ?6
                   AND status = 'processing'
                   AND claim_generation = ?7
                   AND {live_owner}"
        );
        if transient {
            audit_transient_schedule(conn, item_id, "transport_retry_scheduled")?;
        }
        let rows_affected = conn
            .execute(
                &retry_sql,
                params![
                    new_attempts,
                    now,
                    stored_error,
                    new_delay,
                    next_retry.to_rfc3339(),
                    item_id,
                    expected_generation,
                ],
            )
            .map_err(|e| format!("sync_queue schedule_retry: {e}"))?;
        if rows_affected == 0 {
            debug!(
                expected_generation,
                "Wave 10 H8: mark_failure (schedule-retry) no-op — claim_generation mismatch"
            );
            return Ok(MarkFailureOutcome::default());
        }
    }

    reconcile_payment_queue_mirrors(conn, Some(item_id))?;
    Ok(MarkFailureOutcome {
        applied: true,
        transitioned_to_dead_letter: false,
        monetary_notice: None,
    })
}

pub fn mark_rate_limited(
    conn: &Connection,
    item_id: &str,
    error_message: &str,
    retry_after_secs: i64,
    expected_generation: i64,
) -> Result<(), String> {
    let now = Utc::now();
    let retry_after_secs = retry_after_secs.max(1);
    let retry_delay_ms =
        (retry_after_secs * 1000).clamp(DEFAULT_INITIAL_RETRY_DELAY_MS, MAX_RETRY_DELAY_MS);
    let next_retry = now + ChronoDuration::seconds(retry_after_secs);

    // Wave 10 H8 sub-follow-up: claim_generation guard mirrors the
    // mark_success / mark_failure shape. A stale claimer's
    // rate-limit ack must NOT clobber the fresh claimer's row state.
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 last_attempt = ?1,
                 error_message = ?2,
                 retry_delay_ms = ?3,
                 next_retry_at = ?4
             WHERE id = ?5 AND claim_generation = ?6",
            params![
                now.to_rfc3339(),
                error_message,
                retry_delay_ms,
                next_retry.to_rfc3339(),
                item_id,
                expected_generation,
            ],
        )
        .map_err(|e| format!("sync_queue mark_rate_limited: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "Wave 10 H8: mark_rate_limited no-op — claim_generation mismatch"
        );
    }
    if rows_affected > 0 {
        reconcile_payment_queue_mirrors(conn, Some(item_id))?;
    }
    Ok(())
}

pub fn mark_deferred(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
) -> Result<(), String> {
    // Wave 4: increment `attempts` so deferral cannot loop forever.
    // Before this fix a row deferred with e.g. "Waiting for parent
    // order sync" would re-enter `pending` with a 5s retry and no
    // counter bump — if the parent never synced, the child deferred
    // indefinitely with no operator-visible alarm. We now cap at
    // `MAX_DEFERRAL_CYCLES` and escalate to `conflict` status when
    // exceeded so it surfaces in the actionable-items list.
    let current_attempts: i64 = conn
        .query_row(
            "SELECT attempts FROM parity_sync_queue WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let new_attempts = current_attempts + 1;

    if new_attempts >= MAX_DEFERRAL_CYCLES {
        // Wave 10 H8 sub-follow-up: claim_generation guard. A stale
        // claimer must not escalate the row to 'conflict' if the
        // fresh claimer has already taken over.
        let rows_affected = conn
            .execute(
                "UPDATE parity_sync_queue
                 SET status = 'conflict',
                     attempts = ?1,
                     error_message = ?2
                 WHERE id = ?3 AND claim_generation = ?4",
                params![
                    new_attempts,
                    format!(
                        "Deferred too many times ({new_attempts}× \"{reason}\"); escalated to conflict"
                    ),
                    item_id,
                    expected_generation,
                ],
            )
            .map_err(|e| format!("sync_queue mark_deferred escalate: {e}"))?;
        if rows_affected == 0 {
            debug!(
                item_id = %item_id,
                expected_generation,
                "Wave 10 H8: mark_deferred (escalate-to-conflict) no-op — claim_generation mismatch"
            );
            return Ok(());
        }
        warn!(
            id = %item_id,
            attempts = new_attempts,
            reason,
            "parity_sync_queue deferral cap reached; item escalated to conflict"
        );
        reconcile_payment_queue_mirrors(conn, Some(item_id))?;
        return Ok(());
    }

    let next_retry = Utc::now() + ChronoDuration::seconds(5);
    // Wave 10 H8 sub-follow-up: same guard for the reschedule branch.
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 attempts = ?1,
                 error_message = ?2,
                 next_retry_at = ?3
             WHERE id = ?4 AND claim_generation = ?5",
            params![
                new_attempts,
                reason,
                next_retry.to_rfc3339(),
                item_id,
                expected_generation,
            ],
        )
        .map_err(|e| format!("sync_queue mark_deferred: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "Wave 10 H8: mark_deferred (reschedule) no-op — claim_generation mismatch"
        );
    }
    if rows_affected > 0 {
        reconcile_payment_queue_mirrors(conn, Some(item_id))?;
    }
    Ok(())
}

/// How long a payment or refund waits before it looks at its parent again
/// while that parent's own write is still queued here (Android:
/// `PARENT_WAIT_RECHECK_MS`).
pub(crate) const PARENT_WAIT_RECHECK_SECS: i64 = 15;

/// Park a payment or refund that waits for a parent (its order, or its
/// original payment) whose own write is still queued on this till.
///
/// Unlike [`mark_deferred`], this never spends `attempts`: a payment of an
/// order created offline used to burn one attempt per 5 s deferral and turn
/// into a `conflict` after 50 (about 13 minutes offline), and
/// `sync::reconcile_deferred_payments` never revived it once the order did
/// sync. Waiting is not a failure (Android: `deferQueueItemAsync`, rows that
/// wait for an earlier write of their order). The parent's own row stays the
/// visible one: it is pending, failed or a conflict in Sync health.
pub(crate) fn mark_waiting_for_parent(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let next_retry = Utc::now() + ChronoDuration::seconds(PARENT_WAIT_RECHECK_SECS);
    mark_waiting_until(conn, item_id, reason, expected_generation, next_retry)
}

/// Park a row that waits for its order's create, still queued on this till
/// (an order update, a fiscal receipt), without spending its budget. It
/// looks again when the create itself does, never sooner than
/// `PARENT_WAIT_RECHECK_SECS`: offline the create backs off to a minute, and
/// rechecking its waiting rows every 15 s only cost claims (at 20,000 rows a
/// claim is a few full-table scans). When the create lands its waiting rows
/// are woken at once ([`wake_rows_waiting_for_order_create`]).
fn mark_waiting_for_order_create(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
    local_order_id: &str,
) -> Result<(), String> {
    let floor = Utc::now() + ChronoDuration::seconds(PARENT_WAIT_RECHECK_SECS);
    let create_next_attempt: Option<String> = conn
        .query_row(
            "SELECT MAX(next_retry_at)
             FROM parity_sync_queue
             WHERE table_name = 'orders'
               AND record_id = ?1
               AND operation = 'INSERT'
               AND status = 'pending'",
            params![local_order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("sync_queue order create next attempt: {e}"))?;
    let next_retry = create_next_attempt
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(&value).ok())
        .map(|value| value.with_timezone(&Utc))
        .filter(|create_next| *create_next > floor)
        .unwrap_or(floor);
    mark_waiting_until(conn, item_id, reason, expected_generation, next_retry)
}

/// Wake the rows that wait for this order's create, now that it landed: its
/// queued updates and its fiscal receipt go out in the same pass instead of
/// at their next recheck (a Z drain does not wait for a recheck).
fn wake_rows_waiting_for_order_create(
    conn: &Connection,
    local_order_id: &str,
) -> Result<(), String> {
    conn.execute(
        "UPDATE parity_sync_queue
         SET next_retry_at = NULL
         WHERE record_id = ?1
           AND status = 'pending'
           AND next_retry_at IS NOT NULL
           AND (
                (table_name = 'orders' AND operation <> 'INSERT'
                 AND error_message = 'Waiting for parent order sync')
             OR (module_type = 'fiscal' AND error_message = ?2)
           )",
        params![local_order_id, FISCAL_ORDER_WAIT_REASON],
    )
    .map(|_| ())
    .map_err(|e| format!("sync_queue wake rows waiting for order create: {e}"))
}

// ---------------------------------------------------------------------------
// Offline week Ω1 / Ω3 (22/10/2026): the shift chain and the Zs replay in order
// ---------------------------------------------------------------------------
//
// A week offline queues every check-in and check-out of every person, then
// one Z per evening. On reconnection they used to race: a transient failure
// on day N's close let day N+1's opening go first, which the server refused
// for good (`unresolved_shift`), and that day's orders and earnings then
// failed on a missing shift. Now an opening waits for the same person's
// earlier shift rows, the rows of a shift wait for its opening, and a Z waits
// for the Z before it and for the money of its own window. None of these
// waits spends an attempt; each row looks again when what it waits for lands.

/// The stored reason of a shift opening that waits for an earlier shift row
/// of the same person (Ω1).
pub(crate) const WAITING_FOR_EARLIER_SHIFT_REASON: &str =
    "SHIFT_WAITING_FOR_EARLIER_SHIFT: Waiting for this person's earlier shift to reach the server";

/// Leading code of the reason of a row that waits for its shift's opening
/// (Ω1); [`waiting_for_shift_open_reason`] names the shift after it.
pub(crate) const SHIFT_WAITING_FOR_CHECK_IN: &str = "SHIFT_WAITING_FOR_CHECK_IN";

/// The stored reason of a Z that waits for an earlier Z of this till (Ω3).
pub(crate) const WAITING_FOR_EARLIER_Z_REASON: &str =
    "Z_WAITING_FOR_EARLIER_Z: Waiting for an earlier Z report of this till to reach the server";

/// The stored reason of a Z that waits for the money, shift and drawer rows
/// of its window (Ω3).
pub(crate) const WAITING_FOR_WINDOW_MONEY_REASON: &str = "Z_WAITING_FOR_WINDOW_MONEY: Waiting for the payments, shifts and drawers of this Z to reach the server";

/// How long a row waits between looks while its shift's opening is refused
/// for good (failed or a conflict): only a manager's retry or set-aside moves
/// that opening, and its success wakes the row at once.
const SHIFT_OPEN_REFUSED_RECHECK_SECS: i64 = 300;

/// The queue tables whose rows a Z's window waits for (Ω3): money, shift and
/// drawer rows (the Z gate's tables, Android's ten included).
const Z_WINDOW_MONEY_TABLES_SQL: &str = "('staff_shifts', 'cash_drawer_sessions', 'payments', \
     'order_payments', 'payment_adjustments', 'driver_earnings', 'driver_earning', \
     'shift_expenses', 'staff_payments', 'staff_order_cash_returns')";

/// Whether a queue table is one a Z's window waits for.
fn is_z_window_money_table(table_name: &str) -> bool {
    matches!(
        table_name,
        "staff_shifts"
            | "cash_drawer_sessions"
            | "payments"
            | "order_payments"
            | "payment_adjustments"
            | "driver_earnings"
            | "driver_earning"
            | "shift_expenses"
            | "staff_payments"
            | "staff_order_cash_returns"
    )
}

/// The stored reason of a row that waits for this shift's opening.
pub(crate) fn waiting_for_shift_open_reason(shift_id: &str) -> String {
    format!(
        "{SHIFT_WAITING_FOR_CHECK_IN}: Waiting for the shift's check-in to reach the server (shift {})",
        shift_id.trim()
    )
}

/// The shift ids a row names, when it is one that needs its shift on the
/// server first (Ω1): an order create, a driver earning, a shift expense, a
/// staff payment (the paying cashier's shift) or a staff cash return (both
/// shifts it moves cash between).
fn shift_ids_named_by(item: &SyncQueueItem, payload: &Value) -> Vec<String> {
    if item.table_name == "orders" && item.operation == "UPDATE" {
        let context = &payload["settlement_context"];
        let payments = context["payments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| &p["metadata"]);
        let refunds = context["refunds"].as_array().into_iter().flatten();
        let mut ids = Vec::new();
        for row in payments.chain(refunds) {
            if let Some(id) = string_field(row, &["staff_shift_id", "staffShiftId"]) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        return ids;
    }
    let keys: &[&str] = match item.table_name.as_str() {
        "orders" if item.operation == "INSERT" => &["staffShiftId", "staff_shift_id"],
        "driver_earnings" | "driver_earning" => &["staff_shift_id", "staffShiftId"],
        "shift_expenses" => &["shiftId", "staffShiftId", "staff_shift_id", "shift_id"],
        "staff_payments" => &[
            "paidByCashierShiftId",
            "cashierShiftId",
            "staffShiftId",
            "staff_shift_id",
        ],
        "staff_order_cash_returns" => &["source_staff_shift_id", "receiving_cashier_shift_id"],
        _ => return Vec::new(),
    };
    let mut shift_ids: Vec<String> = Vec::new();
    for key in keys {
        if let Some(shift_id) = payload
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if !shift_ids.iter().any(|known| known == shift_id) {
                shift_ids.push(shift_id.to_string());
            }
        }
    }
    shift_ids
}

/// Whether this shift's opening is still queued here (pending, processing,
/// failed or a conflict): the server does not have the shift yet. A refused
/// opening is the row Sync health shows; the rows of its shift wait with it
/// and can be set aside with it as one group.
fn shift_open_in_flight(conn: &Connection, shift_id: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM parity_sync_queue
             WHERE table_name = 'staff_shifts'
               AND record_id = ?1
               AND operation = 'INSERT'
               AND COALESCE(module_type, '') <> 'repairs'
               AND status IN ('pending', 'processing', 'failed', 'conflict')
         )",
        params![shift_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue shift opening in flight: {e}"))
}

/// The person of a shift row: its payload's, else the local shift's.
fn shift_row_staff_id(conn: &Connection, payload: &Value, shift_id: &str) -> Option<String> {
    string_field(payload, &["staffId", "staff_id"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            conn.query_row(
                "SELECT NULLIF(TRIM(COALESCE(staff_id, '')), '') FROM staff_shifts WHERE id = ?1",
                params![shift_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
        })
}

/// Whether `earlier` was queued before `item` (by `created_at`, then id).
fn queued_before(earlier_created_at: &str, earlier_id: &str, item: &SyncQueueItem) -> bool {
    match (
        parse_queue_timestamp(earlier_created_at),
        parse_queue_timestamp(&item.created_at),
    ) {
        (Some(earlier), Some(own)) => {
            earlier < own || (earlier == own && earlier_id < item.id.as_str())
        }
        _ => (earlier_created_at, earlier_id) < (item.created_at.as_str(), item.id.as_str()),
    }
}

/// Ω1: whether an older row of the same person, an opening, close, transfer
/// or expense of an EARLIER shift, is still pending or processing here and
/// not set aside. A failed one does not hold the opening: it is the row
/// Sync health shows, and the server answers the opening for itself.
fn earlier_shift_row_in_flight(
    conn: &Connection,
    item: &SyncQueueItem,
    shift_id: &str,
    staff_id: &str,
) -> Result<bool, String> {
    let not_set_aside = set_aside_exclusion_sql("earlier");
    let correction = confirmed_gift_correction("earlier");
    let sql = format!(
        "SELECT earlier.id, earlier.table_name, earlier.record_id, earlier.data, earlier.created_at
           FROM parity_sync_queue AS earlier
          WHERE earlier.table_name IN ('staff_shifts', 'shift_expenses')
            AND earlier.id <> ?1
            AND earlier.status IN ('pending', 'processing')
            AND COALESCE(earlier.module_type, '') <> 'repairs'
            AND NOT {correction}
            AND {not_set_aside}"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue earlier shift rows prepare: {e}"))?;
    let rows = statement
        .query_map(params![item.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| format!("sync_queue earlier shift rows query: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sync_queue earlier shift rows read: {e}"))?;
    drop(statement);
    for (id, table_name, record_id, data, created_at) in rows {
        if !queued_before(&created_at, &id, item) {
            continue;
        }
        let payload = serde_json::from_str::<Value>(&data).unwrap_or(Value::Null);
        let their_shift = if table_name == "staff_shifts" {
            string_field(&payload, &["shiftId", "shift_id"])
                .unwrap_or_else(|| record_id.trim().to_string())
        } else {
            string_field(
                &payload,
                &["shiftId", "staffShiftId", "staff_shift_id", "shift_id"],
            )
            .unwrap_or_default()
        };
        let their_shift = their_shift.trim();
        if their_shift.is_empty() || their_shift == shift_id {
            continue;
        }
        if shift_row_staff_id(conn, &payload, their_shift).as_deref() == Some(staff_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The frozen cutoff of a queued Z: its row's `window_cutoff` (migration
/// v104), else the `periodEnd` its submission carries.
fn z_report_window_cutoff(conn: &Connection, z_report_id: &str, payload: &Value) -> Option<String> {
    conn.query_row(
        "SELECT NULLIF(TRIM(COALESCE(window_cutoff, '')), '') FROM z_reports WHERE id = ?1",
        params![z_report_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
    .or_else(|| {
        nested_string_field_from_sources(
            &[payload],
            &[
                &["report_data", "periodEnd"],
                &["report_data", "period_end"],
            ],
        )
    })
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

/// Ω3: whether an older Z of this till (an earlier window) is still queued
/// here and not set aside. Zs reach the server in window order.
fn earlier_z_report_in_flight(
    conn: &Connection,
    item: &SyncQueueItem,
    cutoff: &str,
) -> Result<bool, String> {
    let Some(own_cutoff) = parse_queue_timestamp(cutoff) else {
        return Ok(false);
    };
    let not_set_aside = set_aside_exclusion_sql("other");
    let sql = format!(
        "SELECT other.record_id, other.data
           FROM parity_sync_queue AS other
          WHERE other.table_name = 'z_reports'
            AND other.id <> ?1
            AND other.status IN ('pending', 'processing', 'failed', 'conflict')
            AND {not_set_aside}"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue earlier z reports prepare: {e}"))?;
    let rows = statement
        .query_map(params![item.id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("sync_queue earlier z reports query: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sync_queue earlier z reports read: {e}"))?;
    drop(statement);
    for (record_id, data) in rows {
        if record_id == item.record_id {
            continue;
        }
        let payload = serde_json::from_str::<Value>(&data).unwrap_or(Value::Null);
        let earlier = z_report_window_cutoff(conn, &record_id, &payload)
            .as_deref()
            .and_then(parse_queue_timestamp)
            .is_some_and(|their_cutoff| their_cutoff < own_cutoff);
        if earlier {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ω3: whether a money, shift or drawer row created at or before `cutoff` is
/// still queued here (pending, processing, failed or a conflict) and not set
/// aside. A Z never reaches the server before its own window's money.
fn window_money_in_flight(conn: &Connection, cutoff: &str) -> Result<bool, String> {
    let not_set_aside = set_aside_exclusion_sql("money");
    let correction = confirmed_gift_correction("money");
    conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1
                 FROM parity_sync_queue AS money
                 WHERE money.table_name IN {Z_WINDOW_MONEY_TABLES_SQL}
                   AND money.status IN ('pending', 'processing', 'failed', 'conflict')
                   AND {not_set_aside}
                   AND NOT {correction}
                   AND julianday(money.created_at) <= julianday(?1)
             )"
        ),
        params![cutoff],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue z window money in flight: {e}"))
}

/// The waits that come before a row's own preparation (Ω1, Ω3).
fn prepare_dependency_wait(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
) -> Result<Option<RequestPreparation>, String> {
    if item.module_type == "repairs" {
        return Ok(None);
    }
    match item.table_name.as_str() {
        "staff_shifts" => {
            let shift_id = string_field(payload, &["shiftId", "shift_id"])
                .unwrap_or_else(|| item.record_id.trim().to_string());
            if item.operation != "INSERT" {
                // Ω1 (W8's 7-day test): a shift's close or transfer never
                // overtakes its own opening. After a week of offline retries
                // the opening sat in a long backoff and its close went first;
                // the server then recorded the shift closed and answered the
                // opening `skipped`, so the re-check of its `offline_check_in`
                // (carried by the opening alone) never ran.
                if shift_open_in_flight(conn, shift_id.trim())? {
                    return Ok(Some(RequestPreparation::WaitingForShiftOpen {
                        reason: waiting_for_shift_open_reason(shift_id.trim()),
                        shift_id: shift_id.trim().to_string(),
                    }));
                }
                return Ok(None);
            }
            let Some(staff_id) = shift_row_staff_id(conn, payload, shift_id.trim()) else {
                return Ok(None);
            };
            if earlier_shift_row_in_flight(conn, item, shift_id.trim(), &staff_id)? {
                return Ok(Some(RequestPreparation::WaitingForEarlierShift {
                    reason: WAITING_FOR_EARLIER_SHIFT_REASON.to_string(),
                }));
            }
            Ok(None)
        }
        "z_reports" => {
            let Some(cutoff) = z_report_window_cutoff(conn, &item.record_id, payload) else {
                return Ok(None);
            };
            if earlier_z_report_in_flight(conn, item, &cutoff)? {
                return Ok(Some(RequestPreparation::WaitingForEarlierZ {
                    reason: WAITING_FOR_EARLIER_Z_REASON.to_string(),
                }));
            }
            if window_money_in_flight(conn, &cutoff)? {
                return Ok(Some(RequestPreparation::WaitingForWindowMoney {
                    reason: WAITING_FOR_WINDOW_MONEY_REASON.to_string(),
                }));
            }
            Ok(None)
        }
        _ => {
            for shift_id in shift_ids_named_by(item, payload) {
                if shift_open_in_flight(conn, &shift_id)? {
                    return Ok(Some(RequestPreparation::WaitingForShiftOpen {
                        reason: waiting_for_shift_open_reason(&shift_id),
                        shift_id,
                    }));
                }
            }
            // Ω11 (W10's order race): an order create waits for the loyalty
            // release of its own checkout. If the order reached the server
            // first, the release would get `LOYALTY_ORDER_EXISTS` and the
            // customer would lose the points.
            if item.table_name == "orders" && item.operation == "INSERT" {
                for checkout_id in order_checkout_ids(conn, item, payload) {
                    if loyalty_release_in_flight(conn, &checkout_id)? {
                        return Ok(Some(RequestPreparation::WaitingForParent {
                            reason: waiting_for_loyalty_release_reason(&checkout_id),
                        }));
                    }
                }
            }
            Ok(None)
        }
    }
}

/// Leading code of the reason of an order create that waits for its
/// checkout's loyalty release (Ω11); the checkout id ends the reason.
pub(crate) const LOYALTY_WAITING_FOR_RELEASE: &str = "LOYALTY_WAITING_FOR_RELEASE";

/// The stored reason of an order create waiting for its checkout's release.
fn waiting_for_loyalty_release_reason(checkout_id: &str) -> String {
    format!(
        "{LOYALTY_WAITING_FOR_RELEASE}: Waiting for this checkout's loyalty release to reach the server (checkout {})",
        checkout_id.trim()
    )
}

/// The checkout ids an order create answers to: the order's
/// `client_request_id` (the renderer's checkout id, which a loyalty release
/// names as its `order_id`), the payload's, and the local id.
fn order_checkout_ids(conn: &Connection, item: &SyncQueueItem, payload: &Value) -> Vec<String> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT NULLIF(TRIM(COALESCE(client_request_id, '')), '') FROM orders WHERE id = ?1",
            params![item.record_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten();
    let mut checkout_ids: Vec<String> = Vec::new();
    for candidate in [
        stored,
        string_field(payload, &["client_request_id", "clientRequestId"]),
        Some(item.record_id.clone()),
    ]
    .into_iter()
    .flatten()
    {
        let candidate = candidate.trim().to_string();
        if !candidate.is_empty() && !checkout_ids.contains(&candidate) {
            checkout_ids.push(candidate);
        }
    }
    checkout_ids
}

/// Whether a loyalty RELEASE op of this checkout (`commands::loyalty`,
/// `transaction_type: release`, queued as a `loyalty_transactions` DELETE)
/// is still pending or processing here and not set aside (Ω11).
fn loyalty_release_in_flight(conn: &Connection, checkout_id: &str) -> Result<bool, String> {
    let not_set_aside = set_aside_exclusion_sql("loyalty_release");
    conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1
                 FROM parity_sync_queue AS loyalty_release
                 WHERE loyalty_release.table_name = 'loyalty_transactions'
                   AND loyalty_release.operation = 'DELETE'
                   AND loyalty_release.status IN ('pending', 'processing')
                   AND {not_set_aside}
                   AND json_valid(loyalty_release.data)
                   AND json_extract(loyalty_release.data, '$.transaction_type') = 'release'
                   AND json_extract(loyalty_release.data, '$.order_id') = ?1
             )"
        ),
        params![checkout_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue loyalty release in flight: {e}"))
}

/// Ω11: a checkout's loyalty release landed, was settled for good or set
/// aside: the order create waiting for it goes out in this same pass.
fn wake_orders_waiting_for_loyalty_release(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<(), String> {
    if !is_loyalty_release_item(item) {
        return Ok(());
    }
    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    let Some(checkout_id) = string_field(&payload, &["order_id"]) else {
        return Ok(());
    };
    conn.execute(
        "UPDATE parity_sync_queue
         SET next_retry_at = NULL
         WHERE table_name = 'orders'
           AND operation = 'INSERT'
           AND status = 'pending'
           AND next_retry_at IS NOT NULL
           AND error_message = ?1",
        params![waiting_for_loyalty_release_reason(&checkout_id)],
    )
    .map(|_| ())
    .map_err(|e| format!("sync_queue wake orders waiting for a loyalty release: {e}"))
}

/// Park a row that waits for its shift's opening (Ω1), without spending its
/// budget. It looks again with the opening's own next attempt, never sooner
/// than `PARENT_WAIT_RECHECK_SECS`, and every `SHIFT_OPEN_REFUSED_RECHECK_SECS`
/// while the opening is refused; the opening's success wakes it at once
/// ([`wake_rows_waiting_for_shift_rows`]).
fn mark_waiting_for_shift_open(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
    shift_id: &str,
) -> Result<(), String> {
    let now = Utc::now();
    let floor = now + ChronoDuration::seconds(PARENT_WAIT_RECHECK_SECS);
    let opening: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, next_retry_at
             FROM parity_sync_queue
             WHERE table_name = 'staff_shifts'
               AND record_id = ?1
               AND operation = 'INSERT'
               AND status IN ('pending', 'processing', 'failed', 'conflict')
             ORDER BY created_at ASC
             LIMIT 1",
            params![shift_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("sync_queue shift opening next attempt: {e}"))?;
    let next_retry = match opening {
        Some((status, _)) if matches!(status.as_str(), "failed" | "conflict") => {
            now + ChronoDuration::seconds(SHIFT_OPEN_REFUSED_RECHECK_SECS)
        }
        Some((_, Some(next_attempt))) => parse_queue_timestamp(&next_attempt)
            .filter(|next_attempt| *next_attempt > floor)
            .unwrap_or(floor),
        _ => floor,
    };
    mark_waiting_until(conn, item_id, reason, expected_generation, next_retry)
}

/// Ω1: a shift row landed. The openings waiting for an earlier shift row look
/// again now; when it was an opening, the rows waiting for that shift go out
/// in this same pass.
fn wake_rows_waiting_for_shift_rows(conn: &Connection, item: &SyncQueueItem) -> Result<(), String> {
    if !matches!(item.table_name.as_str(), "staff_shifts" | "shift_expenses") {
        return Ok(());
    }
    conn.execute(
        "UPDATE parity_sync_queue
         SET next_retry_at = NULL
         WHERE table_name = 'staff_shifts'
           AND status = 'pending'
           AND next_retry_at IS NOT NULL
           AND error_message = ?1",
        params![WAITING_FOR_EARLIER_SHIFT_REASON],
    )
    .map_err(|e| format!("sync_queue wake shift openings: {e}"))?;
    if item.table_name == "staff_shifts" && item.operation == "INSERT" {
        let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
        let shift_id = string_field(&payload, &["shiftId", "shift_id"])
            .unwrap_or_else(|| item.record_id.trim().to_string());
        conn.execute(
            "UPDATE parity_sync_queue
             SET next_retry_at = NULL
             WHERE status = 'pending'
               AND next_retry_at IS NOT NULL
               AND error_message = ?1",
            params![waiting_for_shift_open_reason(&shift_id)],
        )
        .map_err(|e| format!("sync_queue wake rows of a shift: {e}"))?;
    }
    Ok(())
}

/// Ω3: a Z landed (or was set aside): the Zs waiting for an earlier one look
/// again now. A money, shift or drawer row landed (or was set aside): a Z
/// waiting for its window goes out in this same pass, or the next, once
/// nothing of that window is left.
fn wake_z_reports_after_success(conn: &Connection, item: &SyncQueueItem) -> Result<(), String> {
    if item.table_name == "z_reports" {
        conn.execute(
            "UPDATE parity_sync_queue
             SET next_retry_at = NULL
             WHERE table_name = 'z_reports'
               AND status = 'pending'
               AND next_retry_at IS NOT NULL
               AND error_message = ?1",
            params![WAITING_FOR_EARLIER_Z_REASON],
        )
        .map_err(|e| format!("sync_queue wake later z reports: {e}"))?;
        return Ok(());
    }
    if !is_z_window_money_table(&item.table_name) {
        return Ok(());
    }
    let waiting: Vec<(String, String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT id, record_id, data
                 FROM parity_sync_queue
                 WHERE table_name = 'z_reports'
                   AND status = 'pending'
                   AND next_retry_at IS NOT NULL
                   AND error_message = ?1",
            )
            .map_err(|e| format!("sync_queue z reports waiting for money prepare: {e}"))?;
        let rows = statement
            .query_map(params![WAITING_FOR_WINDOW_MONEY_REASON], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|e| format!("sync_queue z reports waiting for money query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("sync_queue z reports waiting for money read: {e}"))?;
        rows
    };
    for (queue_id, record_id, data) in waiting {
        let payload = serde_json::from_str::<Value>(&data).unwrap_or(Value::Null);
        let Some(cutoff) = z_report_window_cutoff(conn, &record_id, &payload) else {
            continue;
        };
        if !window_money_in_flight(conn, &cutoff)? {
            conn.execute(
                "UPDATE parity_sync_queue SET next_retry_at = NULL
                 WHERE id = ?1 AND status = 'pending' AND error_message = ?2",
                params![queue_id, WAITING_FOR_WINDOW_MONEY_REASON],
            )
            .map_err(|e| format!("sync_queue wake z report for its window: {e}"))?;
        }
    }
    Ok(())
}

/// Everything a row's success wakes (Ω1, Ω3), after its own row left the
/// queue in the same transaction.
fn wake_rows_after_success(conn: &Connection, item: &SyncQueueItem) -> Result<(), String> {
    wake_rows_waiting_for_shift_rows(conn, item)?;
    wake_orders_waiting_for_loyalty_release(conn, item)?;
    if item.table_name == "orders" {
        conn.execute(
            &format!(
                "UPDATE parity_sync_queue SET next_retry_at=NULL
            WHERE table_name='orders' AND record_id=?1 AND status='pending'
            AND error_message=?2 AND {}",
                set_aside_exclusion_sql("parity_sync_queue")
            ),
            params![item.record_id, ORDER_STATUS_WAITING_FOR_EDIT],
        )
        .map_err(|e| e.to_string())?;
    }
    wake_z_reports_after_success(conn, item)
}

/// Server machine codes for "the shift this row needs is not on the server
/// yet" (Ω1, `/api/pos/shifts/sync` and `/api/pos/financial/sync`; the orders
/// route's `ORDER_SHIFT_NOT_SYNCED`). Each is a wait, never a conflict, never
/// "server wins", never a refusal for good.
pub(crate) const SHIFT_PREDECESSOR_PENDING: &str = "SHIFT_PREDECESSOR_PENDING";
pub(crate) const SHIFT_NOT_SYNCED: &str = "SHIFT_NOT_SYNCED";
const ORDER_SHIFT_NOT_SYNCED: &str = "ORDER_SHIFT_NOT_SYNCED";

fn is_shift_wait_code(code: &str) -> bool {
    matches!(
        code,
        SHIFT_PREDECESSOR_PENDING | SHIFT_NOT_SYNCED | ORDER_SHIFT_NOT_SYNCED
    )
}

/// The shift wait code a stored transient code carries
/// (`PARITY_ITEM_RETRYABLE:SHIFT_NOT_SYNCED`).
fn shift_wait_code_of_retryable(code: &str) -> Option<&str> {
    code.strip_prefix(PARITY_ITEM_RETRYABLE)
        .and_then(|rest| rest.strip_prefix(':'))
        .filter(|server_code| is_shift_wait_code(server_code))
}

/// The sibling of [`is_parent_order_wait_response`] for shifts (Ω1): a `409`
/// (or `425`) whose body names a shift wait code. Answers that code.
fn shift_parent_wait_response_code(status: u16, response_body: &str) -> Option<String> {
    if !matches!(status, 409 | 425) {
        return None;
    }
    let body = serde_json::from_str::<Value>(response_body).ok()?;
    let code = body
        .get("code")
        .or_else(|| body.pointer("/error/code"))
        .and_then(Value::as_str)
        .and_then(bounded_parity_machine_code)?;
    is_shift_wait_code(&code).then_some(code)
}

/// Leading code of the reason of a row the server holds because it does not
/// have the row's shift yet, while nothing of that shift is queued here (Ω1):
/// `SHIFT_WAITING_ON_SERVER:<server code>: …`.
pub(crate) const SHIFT_WAITING_ON_SERVER: &str = "SHIFT_WAITING_ON_SERVER";

/// The stored reason of a row the server holds for its shift (Ω1).
fn waiting_on_server_shift_reason(server_code: &str) -> String {
    format!(
        "{SHIFT_WAITING_ON_SERVER}:{server_code}: Waiting for the server to have this row's shift"
    )
}

/// What a server's "shift not on the server yet" answer does to a row (Ω1).
/// It is always a wait that spends no attempt (W7: `SHIFT_PREDECESSOR_PENDING`
/// per shift event, `SHIFT_NOT_SYNCED` per financial item, both
/// `retryable: true`): for the shift row it needs while that row is still
/// queued here, else on the server with its own backoff.
enum ShiftWaitDisposition {
    WaitForEarlierShift,
    WaitForShiftOpen(String),
    WaitOnServer,
}

fn shift_wait_disposition(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<ShiftWaitDisposition, String> {
    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    if item.table_name == "staff_shifts" && item.operation == "INSERT" {
        let shift_id = string_field(&payload, &["shiftId", "shift_id"])
            .unwrap_or_else(|| item.record_id.trim().to_string());
        if let Some(staff_id) = shift_row_staff_id(conn, &payload, shift_id.trim()) {
            if earlier_shift_row_in_flight(conn, item, shift_id.trim(), &staff_id)? {
                return Ok(ShiftWaitDisposition::WaitForEarlierShift);
            }
        }
        return Ok(ShiftWaitDisposition::WaitOnServer);
    }
    for shift_id in shift_ids_named_by(item, &payload) {
        if shift_open_in_flight(conn, &shift_id)? {
            return Ok(ShiftWaitDisposition::WaitForShiftOpen(shift_id));
        }
    }
    Ok(ShiftWaitDisposition::WaitOnServer)
}

/// Park a row the server holds for its shift (Ω1) without spending an
/// attempt: its retry delay grows as a transport retry's would (to the 60 s
/// cap, 5 min for money), only `attempts` stays. It is the row Sync health
/// shows, and a manager may set it aside when the shift never comes.
fn mark_waiting_on_server_shift(
    conn: &Connection,
    item: &SyncQueueItem,
    server_code: &str,
) -> Result<(), String> {
    let now = Utc::now();
    let delay = compute_next_retry_delay_ms(item.retry_delay_ms, &item.module_type);
    let next_retry = now + ChronoDuration::milliseconds(delay);
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 retry_delay_ms = ?2,
                 next_retry_at = ?3,
                 last_attempt = ?4
             WHERE id = ?5 AND claim_generation = ?6",
            params![
                waiting_on_server_shift_reason(server_code),
                delay,
                next_retry.to_rfc3339(),
                now.to_rfc3339(),
                item.id,
                item.claim_generation,
            ],
        )
        .map_err(|e| format!("sync_queue mark waiting on server shift: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item.id,
            "mark_waiting_on_server_shift no-op: claim_generation mismatch"
        );
        return Ok(());
    }
    reconcile_payment_queue_mirrors(conn, Some(&item.id))
}

/// Apply a server's shift wait answer to a live claim (Ω1): the row waits,
/// for free, for whatever holds it.
fn apply_shift_wait_answer(
    conn: &Connection,
    item: &SyncQueueItem,
    server_code: &str,
) -> Result<(), String> {
    match shift_wait_disposition(conn, item)? {
        ShiftWaitDisposition::WaitForEarlierShift => mark_waiting_for_parent(
            conn,
            &item.id,
            WAITING_FOR_EARLIER_SHIFT_REASON,
            item.claim_generation,
        ),
        ShiftWaitDisposition::WaitForShiftOpen(shift_id) => mark_waiting_for_shift_open(
            conn,
            &item.id,
            &waiting_for_shift_open_reason(&shift_id),
            item.claim_generation,
            &shift_id,
        ),
        ShiftWaitDisposition::WaitOnServer => mark_waiting_on_server_shift(conn, item, server_code),
    }
}

fn mark_waiting_until(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
    next_retry: chrono::DateTime<Utc>,
) -> Result<(), String> {
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 next_retry_at = ?2
             WHERE id = ?3 AND claim_generation = ?4",
            params![
                reason,
                next_retry.to_rfc3339(),
                item_id,
                expected_generation
            ],
        )
        .map_err(|e| format!("sync_queue mark_waiting_for_parent: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "mark_waiting_for_parent no-op: claim_generation mismatch"
        );
        return Ok(());
    }
    reconcile_payment_queue_mirrors(conn, Some(item_id))
}

/// Whether a parent order is still on this till with a write of its own in
/// the queue (its insert, or an update not yet applied remotely). Only then
/// does a child wait without spending its budget: a parent that is gone, or
/// that has nothing queued, leaves the child on the budgeted deferral, which
/// escalates to a visible conflict.
fn parent_order_write_in_flight(conn: &Connection, order_ref: &str) -> bool {
    let order_ref = order_ref.trim();
    if order_ref.is_empty() {
        return false;
    }
    let local_id: Option<String> = conn
        .query_row(
            "SELECT id
             FROM orders
             WHERE (id = ?1 OR supabase_id = ?1)
               AND lower(trim(COALESCE(order_context, ''))) <> 'repair_settlement'
             LIMIT 1",
            params![order_ref],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    local_id.is_some_and(|id| sync::has_outstanding_local_order_queue(conn, &id))
}

/// Whether this local order's own create is still in the queue: its
/// `orders` INSERT row is pending, processing, failed or a conflict. The
/// rows that need the order on the server first (its later updates, its
/// fiscal receipt) wait for it without spending their budget; the create's
/// row is the one Sync health shows. Narrower than
/// [`parent_order_write_in_flight`], which also counts the order's queued
/// updates and so would count an update waiting on itself.
fn order_create_in_flight(conn: &Connection, local_order_id: &str) -> bool {
    let local_order_id = local_order_id.trim();
    if local_order_id.is_empty() {
        return false;
    }
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM parity_sync_queue
             WHERE table_name = 'orders'
               AND record_id = ?1
               AND operation = 'INSERT'
               AND COALESCE(module_type, '') <> 'repairs'
               AND status IN ('pending', 'processing', 'failed', 'conflict')
         )",
        params![local_order_id],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Whether a parent payment still has its own row in the queue.
fn parent_payment_write_in_flight(conn: &Connection, payment_id: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM parity_sync_queue
             WHERE table_name = 'payments'
               AND record_id = ?1
               AND COALESCE(module_type, '') <> 'repairs'
               AND status IN ('pending', 'processing', 'failed', 'conflict')
         )",
        params![payment_id],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Why a table-session close waits (item D1): its table's payment is still on
/// this till.
pub(crate) const TABLE_SESSION_CLOSE_LOCAL_PAYMENT_WAIT_REASON: &str =
    "Waiting for this table's payment to reach the server";

/// How long a close waiting on its table's local payment waits between tries.
const TABLE_SESSION_CLOSE_LOCAL_PAYMENT_RETRY_SECS: i64 = 30;

/// Whether a completed payment of this table session (or of its order) has
/// not reached the server yet: the server's "outstanding balance" refusal of
/// the close is then only that payment still on its way. A payment set aside
/// for review is not money the session holds.
pub(crate) fn table_session_payment_in_flight(
    conn: &Connection,
    session_record_id: &str,
) -> Result<bool, String> {
    let local_order_id = local_table_session_order_id(session_record_id).unwrap_or("");
    let not_set_aside = format!("NOT {}", crate::payment_review::set_aside_payment_sql("op"));
    conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1
                 FROM order_payments op
                 WHERE LOWER(TRIM(COALESCE(op.status, ''))) = 'completed'
                   AND LOWER(TRIM(COALESCE(op.sync_state, ''))) <> 'applied'
                   AND {not_set_aside}
                   AND (op.table_session_id = ?1
                        OR op.order_id IN (SELECT id FROM orders WHERE table_session_id = ?1)
                        OR (?2 <> '' AND op.order_id = ?2))
             )"
        ),
        params![session_record_id, local_order_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue table-session payment in flight: {e}"))
}

/// Park a table-session close whose table's payment is still on this till
/// (item D1). Like [`mark_module_required`], this does NOT consume
/// `attempts`: 50 deferrals at 5s used to escalate the close to `conflict`
/// (a Z blocker) while the real problem was the payment row it waits for.
pub fn mark_waiting_on_local_payment(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let next_retry =
        Utc::now() + ChronoDuration::seconds(TABLE_SESSION_CLOSE_LOCAL_PAYMENT_RETRY_SECS);
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 next_retry_at = ?2
             WHERE id = ?3 AND claim_generation = ?4",
            params![
                reason,
                next_retry.to_rfc3339(),
                item_id,
                expected_generation
            ],
        )
        .map_err(|e| format!("sync_queue mark_waiting_on_local_payment: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "mark_waiting_on_local_payment no-op: claim_generation mismatch"
        );
    }
    Ok(())
}

/// Park a module-denied item (THE-306 gating sweep item 3).
///
/// The admin API answered `403 {"error":"MODULE_REQUIRED",...}`: the
/// organization has not acquired the vertical module this item belongs to.
/// That is an operator/billing state, not a data problem — the row must stay
/// queued so re-acquiring the module drains it (fail closed, queue
/// retained). Unlike `mark_deferred` this therefore does NOT consume
/// `attempts` (50 deferral cycles at 5s would escalate to `conflict` within
/// minutes) and reschedules on the slow `MODULE_REQUIRED_RETRY_SECS`
/// cadence instead.
pub fn mark_module_required(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let next_retry = Utc::now() + ChronoDuration::seconds(MODULE_REQUIRED_RETRY_SECS);
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 next_retry_at = ?2
             WHERE id = ?3 AND claim_generation = ?4",
            params![
                reason,
                next_retry.to_rfc3339(),
                item_id,
                expected_generation,
            ],
        )
        .map_err(|e| format!("sync_queue mark_module_required: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "mark_module_required no-op — claim_generation mismatch"
        );
    }
    Ok(())
}

/// How long a queued Z refused for open phone shifts waits before it asks
/// the server again.
pub(crate) const Z_REPORT_UNIT_SHIFTS_RETRY_SECS: i64 = 60;

/// Park a queued Z the server refused with `409 Z_REPORT_UNIT_SHIFTS_OPEN`
/// (founder rule 13/10/2026: no Z while a phone shift of the unit is open).
///
/// Neither a conflict nor a failure: the Z is right, the phones are not
/// closed yet, and it must reach the server once they are. Like
/// [`mark_module_required`] it never spends `attempts`, so the retry budget
/// never parks it as `failed`; it asks again every
/// [`Z_REPORT_UNIT_SHIFTS_RETRY_SECS`] (or at once when the Z's own readiness
/// check sees no open phone shift: [`wake_z_reports_waiting_for_unit_shifts`]).
/// `error_message` carries the server's sentence naming the shifts, which is
/// what Sync health and the Z's closeout blockers show for this row.
pub(crate) fn mark_waiting_for_unit_shifts(
    conn: &Connection,
    item_id: &str,
    record_id: &str,
    reason: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let now = Utc::now();
    let next_retry = now + ChronoDuration::seconds(Z_REPORT_UNIT_SHIFTS_RETRY_SECS);
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 last_attempt = ?2,
                 next_retry_at = ?3
             WHERE id = ?4 AND claim_generation = ?5",
            params![
                reason,
                now.to_rfc3339(),
                next_retry.to_rfc3339(),
                item_id,
                expected_generation,
            ],
        )
        .map_err(|e| format!("sync_queue mark_waiting_for_unit_shifts: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "mark_waiting_for_unit_shifts no-op: claim_generation mismatch"
        );
        return Ok(());
    }
    conn.execute(
        "UPDATE z_reports
         SET sync_state = 'pending', sync_last_error = ?1, updated_at = ?2
         WHERE id = ?3 AND COALESCE(sync_state, '') <> 'applied'",
        params![reason, now.to_rfc3339(), record_id],
    )
    .map_err(|e| format!("sync_queue mark z-report waiting for unit shifts: {e}"))?;
    Ok(())
}

/// The queued Z rows that wait for phone shifts, by their stored reason.
pub(crate) fn z_reports_waiting_for_unit_shifts(conn: &Connection) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare(
            "SELECT error_message
             FROM parity_sync_queue
             WHERE table_name = 'z_reports'
               AND status IN ('pending', 'processing')
               AND error_message LIKE ?1
             ORDER BY created_at ASC, id ASC",
        )
        .map_err(|e| format!("prepare z-reports waiting for unit shifts: {e}"))?;
    let reasons = statement
        .query_map(
            params![format!(
                "{}%",
                crate::unit_shift_readiness::Z_REPORT_UNIT_SHIFTS_OPEN
            )],
            |row| row.get::<_, String>(0),
        )
        .map_err(|e| format!("query z-reports waiting for unit shifts: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read z-reports waiting for unit shifts: {e}"))?;
    Ok(reasons)
}

/// Send the queued Z rows that wait for phone shifts on the next pass instead
/// of at their next recheck: the Z's own readiness check just saw no open
/// phone shift, and its drain must not wait a minute for them.
pub(crate) fn wake_z_reports_waiting_for_unit_shifts(conn: &Connection) -> Result<usize, String> {
    let pattern = format!(
        "{}%",
        crate::unit_shift_readiness::Z_REPORT_UNIT_SHIFTS_OPEN
    );
    let parity = conn
        .execute(
            "UPDATE parity_sync_queue
             SET next_retry_at = NULL
             WHERE table_name = 'z_reports'
               AND status = 'pending'
               AND next_retry_at IS NOT NULL
               AND error_message LIKE ?1",
            params![pattern],
        )
        .map_err(|e| format!("wake parity z-reports waiting for unit shifts: {e}"))?;
    let legacy = conn
        .execute(
            "UPDATE sync_queue
             SET next_retry_at = NULL
             WHERE entity_type = 'z_report'
               AND status = 'pending'
               AND next_retry_at IS NOT NULL
               AND last_error LIKE ?1",
            params![pattern],
        )
        .map_err(|e| format!("wake legacy z-reports waiting for unit shifts: {e}"))?;
    Ok(parity + legacy)
}

/// Retry cadence of a retained gift-card financial opening item.
const FINANCIAL_OPENING_RETRY_SECS: i64 = 30;

/// Retain a gift-card financial opening item: the original row returns to
/// `pending` under its claim fence without consuming `attempts`, carrying
/// only a nonsecret code. It is never escalated, dead-lettered or released by
/// age; only its exact persisted confirmation consumes it.
pub(crate) fn retain_financial_opening_item(
    conn: &Connection,
    item: &SyncQueueItem,
    code: &str,
) -> Result<bool, String> {
    if !crate::gift_financial_opening::is_financial_opening_item(item) {
        return Err(
            "sync_queue retain_financial_opening_item: not a financial opening".to_string(),
        );
    }
    let next_retry = Utc::now() + ChronoDuration::seconds(FINANCIAL_OPENING_RETRY_SECS);
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 next_retry_at = ?2
             WHERE id = ?3 AND table_name = ?4
               AND status = 'processing' AND claim_generation = ?5",
            params![
                code,
                next_retry.to_rfc3339(),
                item.id,
                item.table_name,
                item.claim_generation,
            ],
        )
        .map_err(|e| format!("sync_queue retain_financial_opening_item: {e}"))?;
    Ok(rows_affected > 0)
}

/// Claim-fenced consumption of a financial opening item. The row goes only
/// while this claimant still owns it and its original is already persisted
/// as confirmed; a pending original can never be consumed.
pub(crate) fn consume_financial_opening_item(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<bool, String> {
    if !crate::gift_financial_opening::is_financial_opening_item(item) {
        return Err(
            "sync_queue consume_financial_opening_item: not a financial opening".to_string(),
        );
    }
    let rows_affected = conn
        .execute(
            "DELETE FROM parity_sync_queue
             WHERE id = ?1 AND table_name = ?2
               AND status = 'processing' AND claim_generation = ?3
               AND EXISTS (
                   SELECT 1 FROM gift_financial_openings opening
                    WHERE opening.queue_item_id = parity_sync_queue.id
                      AND opening.state IN ('confirmed_usable', 'confirmed_unusable')
               )",
            params![item.id, item.table_name, item.claim_generation],
        )
        .map_err(|e| format!("sync_queue consume_financial_opening_item: {e}"))?;
    Ok(rows_affected > 0)
}

use crate::gift_financial_closing as gift_closing;

/// Retry cadence of a retained gift-card financial close item.
const GIFT_CLOSE_RETRY_SECS: i64 = 30;
/// A close original is always its frozen raw `staff_shifts` UPDATE payload,
/// carrying `idempotencyKey = closing_key`.
const GIFT_CLOSE_TABLE: &str = "staff_shifts";
const GIFT_CLOSE_OPERATION: &str = "UPDATE";
const GIFT_CLOSE_SYNC_PATH: &str = "/api/pos/shifts/sync";
const GIFT_CLOSE_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const GIFT_CLOSE_TRANSPORT_UNCONFIRMED: &str = "TRANSPORT_UNCONFIRMED";
const GIFT_CLOSE_REPLY_UNPROVEN: &str = "GIFT_CLOSING_REPLY_UNPROVEN";
const GIFT_CLOSE_LOCAL_FAILED: &str = "GIFT_CLOSING_LOCAL_FAILED";
const GIFT_CLOSE_CONSUME_FAILED: &str = "GIFT_CLOSING_CONSUME_FAILED";

/// Outcome of one gift-card financial close dispatch: `consumed` only when the
/// claimed row was deleted in the transaction that adopted its original's
/// proof; otherwise the retained row's safe code, or neither when a newer
/// claim owns the row.
pub(crate) struct GiftCloseDispatchOutcome {
    pub consumed: bool,
    pub code: Option<String>,
}

impl GiftCloseDispatchOutcome {
    fn consumed() -> Self {
        Self {
            consumed: true,
            code: None,
        }
    }

    fn retained(code: &str) -> Self {
        Self {
            consumed: false,
            code: Some(code.to_string()),
        }
    }

    fn stale() -> Self {
        Self {
            consumed: false,
            code: None,
        }
    }
}

/// The one hosted request of a retained original close: its frozen payload
/// wrapped once, and the authorized closer's private staff-session header
/// value, which is never persisted, logged or returned to the renderer.
pub(crate) struct GiftCloseRequest {
    pub body: Value,
    pub staff_session_id: String,
}

enum GiftClosePlan {
    Send {
        original: gift_closing::ClosingOriginal,
        request: GiftCloseRequest,
    },
    Done(GiftCloseDispatchOutcome),
}

enum GiftCloseResolution {
    Original(gift_closing::ClosingOriginal),
    Refused(&'static str),
}

/// True when the queued row belongs to the native gift-card financial close
/// dispatcher ([`gift_close_bound_predicate`]).
pub(crate) fn is_gift_close_bound_item(conn: &Connection, item_id: &str) -> Result<bool, String> {
    let bound = gift_close_bound_predicate("parity_sync_queue");
    conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM parity_sync_queue WHERE id = ?1 AND {bound})"),
        params![item_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|bound| bound != 0)
    .map_err(|e| format!("sync_queue is_gift_close_bound_item: {e}"))
}

/// True while this claimant still holds `item` exactly as it was claimed.
fn gift_close_claim_is_live(conn: &Connection, item: &SyncQueueItem) -> Result<bool, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM parity_sync_queue
          WHERE id = ?1 AND status = 'processing' AND claim_generation = ?2
            AND table_name = ?3 AND record_id = ?4 AND operation = ?5
            AND organization_id = ?6 AND data = ?7",
        params![
            item.id,
            item.claim_generation,
            item.table_name,
            item.record_id,
            item.operation,
            item.organization_id,
            item.data,
        ],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count == 1)
    .map_err(|e| format!("sync_queue gift close claim: {e}"))
}

pub(crate) fn queue_gift_close_correction(
    conn: &Connection,
    original: &gift_closing::ClosingOriginal,
    body: &Value,
) -> Result<(), String> {
    let key = gift_closing::correction_id(&original.closing_key);
    let id = format!("{key}:{}", Uuid::new_v4());
    enqueue_with_scope(
        conn,
        &EnqueueInput {
            table_name: "staff_shifts".into(),
            record_id: original.shift_id.clone(),
            operation: "UPDATE".into(),
            data: body.to_string(),
            organization_id: original.organization_id.clone(),
            priority: Some(1),
            module_type: Some("shifts".into()),
            conflict_strategy: Some("manual".into()),
            version: Some(1),
        },
        Some(&id),
        false,
    )?;
    Ok(())
}

/// The original close naming `item` by queue id, when the claimed row is its
/// exact frozen raw `staff_shifts` UPDATE: same shift and organization, and a
/// payload structurally equal to the stored one whose `idempotencyKey` is the
/// closing key. Anything else is a coded refusal.
fn resolve_gift_close_original(
    conn: &Connection,
    item: &SyncQueueItem,
) -> Result<GiftCloseResolution, String> {
    let closing_key = conn
        .query_row(
            "SELECT closing_key FROM gift_financial_closings WHERE queue_item_id = ?1",
            params![item.id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("sync_queue gift close original: {e}"))?;
    let closing_key = closing_key.or_else(|| {
        item.id
            .strip_prefix(gift_closing::CORRECTION_PREFIX)
            .and_then(|id| id.split(':').next())
            .map(str::to_owned)
    });
    let Some(closing_key) = closing_key else {
        let other_original: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM gift_financial_closings WHERE lower(shift_id) = lower(trim(?1))",
                params![item.record_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("sync_queue gift close original: {e}"))?;
        return Ok(GiftCloseResolution::Refused(if other_original > 0 {
            "GIFT_CLOSING_QUEUE_MISMATCH"
        } else {
            "GIFT_CLOSING_ORIGINAL_MISSING"
        }));
    };
    let Some(original) = gift_closing::load_original(conn, &closing_key)? else {
        return Ok(GiftCloseResolution::Refused(
            "GIFT_CLOSING_ORIGINAL_MISSING",
        ));
    };
    let mut queued = serde_json::from_str::<Value>(&item.data).ok();
    let original = if item.id.starts_with(gift_closing::CORRECTION_PREFIX) {
        if queued
            .as_ref()
            .is_some_and(|body| body["cashDrawer"].get("driverCashReturned").is_none())
        {
            gift_closing::upgrade_queued_handbacks(conn, &original)?;
            let raw: String = conn
                .query_row(
                    "SELECT data FROM parity_sync_queue WHERE id=?1",
                    [&item.id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            queued = serde_json::from_str(&raw).ok();
        }
        gift_closing::pending_close(conn, original)?
    } else {
        original
    };
    if original.queue_item_id != item.id
        || item.table_name != GIFT_CLOSE_TABLE
        || item.operation != GIFT_CLOSE_OPERATION
        || !item.record_id.eq_ignore_ascii_case(&original.shift_id)
        || !item
            .organization_id
            .eq_ignore_ascii_case(&original.organization_id)
    {
        return Ok(GiftCloseResolution::Refused("GIFT_CLOSING_QUEUE_MISMATCH"));
    }
    let stored = serde_json::from_str::<Value>(&original.request_body_json).ok();
    let frozen = match (stored, queued) {
        (Some(stored), Some(queued)) => {
            let changed = stored != queued;
            let matches = gift_closing::matches_closing_body(&original, &stored, queued);
            if matches && changed {
                conn.execute(
                    "UPDATE parity_sync_queue SET data=?1
                    WHERE id=?2 AND claim_generation=?3 AND status='processing'",
                    params![stored.to_string(), item.id, item.claim_generation],
                )
                .map_err(|e| e.to_string())?
                    == 1
            } else {
                matches
            }
        }
        _ => false,
    };
    if !frozen {
        return Ok(GiftCloseResolution::Refused(
            "GIFT_CLOSING_PAYLOAD_MISMATCH",
        ));
    }
    Ok(GiftCloseResolution::Original(original))
}

/// The current trusted terminal scope is still the original's.
fn gift_close_scope_matches(conn: &Connection, original: &gift_closing::ClosingOriginal) -> bool {
    crate::gift_financial_opening::trusted_scope(conn).is_some_and(|scope| {
        scope
            .organization_id
            .eq_ignore_ascii_case(&original.organization_id)
            && scope.branch_id.eq_ignore_ascii_case(&original.branch_id)
            && scope.terminal_id == original.terminal_id
    })
}

/// Every immutable field of the original is unchanged; only its state,
/// pending reason and update time may move.
fn same_frozen_gift_close(
    current: &gift_closing::ClosingOriginal,
    planned: &gift_closing::ClosingOriginal,
) -> bool {
    let mut current = current.clone();
    current.state = planned.state.clone();
    current.pending_reason = planned.pending_reason.clone();
    current.updated_at = planned.updated_at.clone();
    current == *planned
}

/// `candidate` when it is a safe nonsecret code (`[A-Z][A-Z0-9_]{0,99}`),
/// otherwise `fallback`.
fn safe_gift_close_code<'a>(candidate: &'a str, fallback: &'a str) -> &'a str {
    let safe = (1..=100).contains(&candidate.len())
        && candidate.starts_with(|c: char| c.is_ascii_uppercase())
        && candidate
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if safe {
        candidate
    } else {
        fallback
    }
}

/// Claim-fenced consumption of a gift close item: exactly the claimed row,
/// still holding its frozen tuple and payload, once its original is
/// `confirmed`. Anything but one deleted row is an error, so the caller's
/// rollback also undoes the adoption.
fn consume_gift_close_item(
    conn: &Connection,
    item: &SyncQueueItem,
    original: &gift_closing::ClosingOriginal,
) -> Result<(), String> {
    let deleted = conn
        .execute(
            "DELETE FROM parity_sync_queue
              WHERE id = ?1 AND table_name = ?2 AND operation = ?3
                AND organization_id = ?4 AND record_id = ?5 AND data = ?6
                AND status = 'processing' AND claim_generation = ?7
                AND EXISTS (
                    SELECT 1 FROM gift_financial_closings gift_close
                     WHERE (gift_close.queue_item_id = parity_sync_queue.id OR parity_sync_queue.id=?9)
                       AND gift_close.closing_key = ?8
                       AND gift_close.state = 'confirmed'
                )",
            params![
                item.id,
                GIFT_CLOSE_TABLE,
                GIFT_CLOSE_OPERATION,
                item.organization_id,
                item.record_id,
                item.data,
                item.claim_generation,
                original.closing_key,
                if item.id.starts_with(gift_closing::CORRECTION_PREFIX) {
                    original.queue_item_id.as_str()
                } else {
                    ""
                },
            ],
        )
        .map_err(|e| format!("{GIFT_CLOSE_CONSUME_FAILED}: {e}"))?;
    if deleted == 1 {
        Ok(())
    } else {
        Err(format!(
            "{GIFT_CLOSE_CONSUME_FAILED}: {deleted} rows deleted"
        ))
    }
}

/// Retain a gift close item: the same row returns to `pending` under its
/// claim fence with a later retry and a safe code, keeping `attempts`, its raw
/// payload and key. It is never escalated or released by age; only its
/// adopted proof consumes it.
fn retain_gift_close_item(
    conn: &Connection,
    item: &SyncQueueItem,
    code: &str,
) -> Result<bool, String> {
    let next_retry = Utc::now() + ChronoDuration::seconds(GIFT_CLOSE_RETRY_SECS);
    conn.execute(
        "UPDATE parity_sync_queue
         SET status = 'pending',
             error_message = ?1,
             next_retry_at = ?2
         WHERE id = ?3 AND table_name = ?4
           AND status = 'processing' AND claim_generation = ?5",
        params![
            code,
            next_retry.to_rfc3339(),
            item.id,
            item.table_name,
            item.claim_generation,
        ],
    )
    .map(|rows_affected| rows_affected > 0)
    .map_err(|e| format!("sync_queue retain_gift_close_item: {e}"))
}

fn retained_gift_close(
    conn: &Connection,
    item: &SyncQueueItem,
    code: &str,
) -> Result<GiftCloseDispatchOutcome, String> {
    Ok(if retain_gift_close_item(conn, item, code)? {
        GiftCloseDispatchOutcome::retained(code)
    } else {
        GiftCloseDispatchOutcome::stale()
    })
}

/// After a rolled-back local failure, retain the claimed row with the safe
/// leading code of the error.
fn retain_gift_close_after_failure(
    conn: &Connection,
    item: &SyncQueueItem,
    error: &str,
) -> Result<GiftCloseDispatchOutcome, String> {
    let code = safe_gift_close_code(
        error.split(':').next().unwrap_or_default(),
        GIFT_CLOSE_LOCAL_FAILED,
    );
    warn!(queue_id = %item.id, code, "gift financial close retained after a local failure");
    retained_gift_close(conn, item, code)
}

/// Under the live claim, in one writer transaction and with no network:
/// resolve the exact original, consume an already adopted original's leftover
/// row without resending, or take the authorized person's live session and
/// wrap the frozen payload once.
fn plan_gift_close(
    conn: &Connection,
    item: &SyncQueueItem,
    now: chrono::DateTime<Utc>,
) -> Result<GiftClosePlan, String> {
    retry_transaction(conn, |conn| {
        if !gift_close_claim_is_live(conn, item)? {
            return Ok(GiftClosePlan::Done(GiftCloseDispatchOutcome::stale()));
        }
        let original = match resolve_gift_close_original(conn, item)? {
            GiftCloseResolution::Original(original) => original,
            GiftCloseResolution::Refused(code) => {
                return retained_gift_close(conn, item, code).map(GiftClosePlan::Done);
            }
        };
        if original.state == gift_closing::ClosingState::Confirmed {
            if !matches!(
                gift_closing::load_adopted(conn, &original.closing_key),
                Ok(Some(_))
            ) {
                return retained_gift_close(conn, item, "GIFT_CLOSING_PROOF_UNAVAILABLE")
                    .map(GiftClosePlan::Done);
            }
            if !gift_close_scope_matches(conn, &original) {
                return retained_gift_close(conn, item, "CLOSING_SCOPE_CHANGED")
                    .map(GiftClosePlan::Done);
            }
            consume_gift_close_item(conn, item, &original)?;
            return Ok(GiftClosePlan::Done(GiftCloseDispatchOutcome::consumed()));
        }
        let cashier = match crate::gift_financial_opening::closing_hosted_cashier(
            conn,
            &original.closing_key,
            &item.id,
            now,
        ) {
            Ok(cashier) => cashier,
            Err(error) => {
                return retained_gift_close(conn, item, error.code()).map(GiftClosePlan::Done)
            }
        };
        let stored: Value = serde_json::from_str(&original.request_body_json)
            .map_err(|e| format!("GIFT_CLOSING_PAYLOAD_MISMATCH: {e}"))?;
        let body = serde_json::json!({
            "terminal_id": original.terminal_id,
            "branch_id": original.branch_id,
            "events": [{
                "event_type": "shift_close",
                "shift_id": original.shift_id,
                "idempotency_key": original.closing_key,
                "data": stored,
            }],
        });
        let request = GiftCloseRequest {
            body,
            staff_session_id: cashier.staff_session_header().to_string(),
        };
        Ok(GiftClosePlan::Send { original, request })
    })
}

/// After the reply, in one writer transaction: the live claim, the unchanged
/// row and original and the current trusted scope, then the adoption and the
/// consumption of exactly the claimed row. A reply without its proof retains
/// the row; an adoption or consumption error rolls back every write. The
/// flag asks the caller to drop a session the server rejected.
fn settle_gift_close(
    conn: &Connection,
    item: &SyncQueueItem,
    planned: &gift_closing::ClosingOriginal,
    data: Option<&Value>,
    error: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<(GiftCloseDispatchOutcome, bool), String> {
    retry_transaction(conn, |conn| {
        if !gift_close_claim_is_live(conn, item)? {
            return Ok((GiftCloseDispatchOutcome::stale(), false));
        }
        let correction = item.id.starts_with(gift_closing::CORRECTION_PREFIX);
        let mut current = gift_closing::load_original(conn, &planned.closing_key)?;
        if correction {
            current = current
                .map(|o| gift_closing::pending_close(conn, o))
                .transpose()?;
        }
        let unchanged = current.is_some_and(|current| same_frozen_gift_close(&current, planned));
        if !unchanged {
            return retained_gift_close(conn, item, "GIFT_CLOSING_ORIGINAL_CHANGED")
                .map(|outcome| (outcome, false));
        }
        if !gift_close_scope_matches(conn, planned) {
            return retained_gift_close(conn, item, "CLOSING_SCOPE_CHANGED")
                .map(|outcome| (outcome, false));
        }
        if correction {
            let payload: Value =
                serde_json::from_str(&planned.request_body_json).map_err(|e| e.to_string())?;
            let result = response_results(data)
                .filter(|rows| rows.len() == 1)
                .map(|rows| &rows[0])
                .filter(|row| row["shift_id"] == planned.shift_id);
            let ack = result
                .map(|row| &row["close_correction"])
                .unwrap_or(&Value::Null);
            if gift_closing::rebase_posted_repair(conn, planned, &payload, ack)? {
                return retained_gift_close(conn, item, GIFT_CLOSE_REPLY_UNPROVEN)
                    .map(|outcome| (outcome, false));
            }
            match gift_closing::judge_closing_response(planned, data, error) {
                gift_closing::ClosingVerdict::Proof(proof) => {
                    if result
                        .is_some_and(|row| matches!(row["status"].as_str(), Some("ok" | "skipped")))
                        && matches_close_correction(&payload, ack)
                        && ack["repair_projection_version"] == payload["repair_projection_version"]
                        && ack["repair_cash_sales_cents"] == payload["repair_cash_sales_cents"]
                        && gift_closing::accept_correction(conn, planned, proof)?
                    {
                        consume_gift_close_item(conn, item, planned)?;
                        return Ok((GiftCloseDispatchOutcome::consumed(), false));
                    }
                    return retained_gift_close(conn, item, GIFT_CLOSE_REPLY_UNPROVEN)
                        .map(|o| (o, false));
                }
                gift_closing::ClosingVerdict::Retain(reason) => {
                    let code = safe_gift_close_code(&reason.code, GIFT_CLOSE_REPLY_UNPROVEN);
                    return retained_gift_close(conn, item, code)
                        .map(|o| (o, reason.status == gift_closing::RetainStatus::AuthRequired));
                }
            }
        }
        let adoption =
            gift_closing::adopt_closing_response(conn, &planned.closing_key, data, error, now)
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
        match adoption {
            gift_closing::ClosingAdoption::Adopted { .. } => {
                consume_gift_close_item(conn, item, planned)?;
                // Keep all receipts that arrived before the first confirmed count.
                gift_closing::reconcile_first_close(conn, planned)?;
                Ok((GiftCloseDispatchOutcome::consumed(), false))
            }
            gift_closing::ClosingAdoption::Retained(retained) => {
                let auth_required = retained.status == gift_closing::RetainStatus::AuthRequired;
                let code = safe_gift_close_code(&retained.code, GIFT_CLOSE_REPLY_UNPROVEN);
                retained_gift_close(conn, item, code).map(|outcome| (outcome, auth_required))
            }
        }
    })
}

/// Native dispatch of one claimed gift-card financial close row; it never
/// takes the generic prepare/send path.
pub(crate) async fn process_gift_close_item(
    conn: &std::sync::Mutex<Connection>,
    item: &SyncQueueItem,
    api_base_url: &str,
    api_key: &str,
) -> Result<GiftCloseDispatchOutcome, String> {
    process_gift_close_item_with(conn, item, |request| async move {
        crate::api::post_admin_json_with_staff_session_reply(
            api_base_url,
            api_key,
            GIFT_CLOSE_SYNC_PATH,
            &request.body,
            &request.staff_session_id,
            GIFT_CLOSE_HTTP_TIMEOUT,
        )
        .await
    })
    .await
}

/// [`process_gift_close_item`] with the HTTP send supplied by the caller.
async fn process_gift_close_item_with<F, Fut>(
    conn: &std::sync::Mutex<Connection>,
    item: &SyncQueueItem,
    send: F,
) -> Result<GiftCloseDispatchOutcome, String>
where
    F: FnOnce(GiftCloseRequest) -> Fut,
    Fut: std::future::Future<
        Output = Result<crate::api::AdminJsonReply, crate::api::AdminFetchError>,
    >,
{
    let plan = {
        let db = conn.lock().map_err(|e| format!("lock: {e}"))?;
        match plan_gift_close(&db, item, Utc::now()) {
            Ok(plan) => plan,
            Err(error) => return retain_gift_close_after_failure(&db, item, &error),
        }
    };
    let (original, request) = match plan {
        GiftClosePlan::Send { original, request } => (original, request),
        GiftClosePlan::Done(outcome) => return Ok(outcome),
    };
    // A refreshed repair component may have been frozen while planning.
    let mut sent_item = item.clone();
    if item.id.starts_with(gift_closing::CORRECTION_PREFIX) {
        sent_item.data = original.request_body_json.clone();
    }
    let item = &sent_item;
    let sent_session = request.staff_session_id.clone();
    // No lock or transaction is held across the request.
    let (data, error) = match send(request).await {
        Ok(reply) if (200..300).contains(&reply.status) => (reply.body, None),
        Ok(reply) => {
            let code = reply
                .code
                .unwrap_or_else(|| format!("HTTP_{}", reply.status));
            (reply.body, Some(code))
        }
        Err(_) => (None, Some(GIFT_CLOSE_TRANSPORT_UNCONFIRMED.to_string())),
    };
    let db = conn.lock().map_err(|e| format!("lock: {e}"))?;
    match settle_gift_close(
        &db,
        item,
        &original,
        data.as_ref(),
        error.as_deref(),
        Utc::now(),
    ) {
        Ok((outcome, auth_required)) => {
            let code = outcome.code.as_deref().unwrap_or_default();
            if auth_required || code == "GIFT_CARD_SCOPE_REJECTED" {
                // Drop the rejected session unless a renewal already replaced it.
                if let Ok(still_installed) = crate::gift_financial_opening::closing_hosted_cashier(
                    &db,
                    &original.closing_key,
                    &item.id,
                    Utc::now(),
                ) {
                    if still_installed.staff_session_header() == sent_session {
                        crate::gift_financial_opening::reject_closing_session(
                            &original,
                            still_installed,
                            code,
                        );
                    }
                }
            }
            Ok(outcome)
        }
        Err(error) => retain_gift_close_after_failure(&db, item, &error),
    }
}

/// Park a repair row that needs a fresh staff sign-in or a later cache hook.
/// This is an environmental prerequisite rather than a bad command, so it
/// intentionally leaves `attempts` unchanged and avoids a hot same-batch loop.
fn mark_repair_prerequisite(
    conn: &Connection,
    item_id: &str,
    reason_code: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let next_retry = Utc::now() + ChronoDuration::seconds(MODULE_REQUIRED_RETRY_SECS);
    conn.execute(
        "UPDATE parity_sync_queue
         SET status = 'pending',
             error_message = ?1,
             next_retry_at = ?2
         WHERE id = ?3 AND claim_generation = ?4",
        params![
            reason_code,
            next_retry.to_rfc3339(),
            item_id,
            expected_generation,
        ],
    )
    .map_err(|error| format!("sync_queue mark_repair_prerequisite: {error}"))?;
    Ok(())
}

pub(crate) fn release_z_reports_after_auth(
    conn: &Connection,
    scope: &crate::support::guards::Scope,
    reconnected: bool,
) {
    // A regular heartbeat can wake a bare 401 only once. Another refusal
    // waits for a verified reconnection, even across a restart.
    let not_set_aside = set_aside_exclusion_sql("q");
    let sql = format!(
        "SELECT q.id FROM parity_sync_queue AS q
          WHERE q.organization_id=?1 AND q.table_name='z_reports'
            AND q.module_type='z_report' AND q.operation='INSERT'
            AND q.status='failed' AND q.error_message='HTTP_401_CLIENT_ERROR'
            AND (?4 OR NOT EXISTS (SELECT 1 FROM sync_retry_schedule_audit_v1 a
                WHERE a.queue_id=q.id AND a.organization_id=q.organization_id
                  AND a.outcome='z_report_auth_retry'))
            AND {not_set_aside}
            AND CASE WHEN json_valid(q.data) THEN
                json_extract(q.data, '$.branch_id')=?2
                AND json_extract(q.data, '$.terminal_id')=?3
                AND json_type(q.data, '$.report_data')='object' END
            AND EXISTS (SELECT 1 FROM z_reports z WHERE z.id=q.record_id
                AND z.branch_id=?2 AND z.terminal_id=?3
                AND COALESCE(z.sync_state, '') <> 'applied')"
    );
    let result = (|| -> Result<(), String> {
        let mut statement = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let args = params![
            scope.organization_id,
            scope.branch_id,
            scope.terminal_id,
            reconnected
        ];
        if !statement.exists(args).map_err(|e| e.to_string())? {
            return Ok(());
        }
        in_own_transaction(conn, |conn| {
            let ids = statement
                .query_map(args, |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?;
            for id in ids {
                audit_transient_schedule(conn, &id, "z_report_auth_retry")?;
                conn.execute(
                    "UPDATE parity_sync_queue
                     SET status='pending', next_retry_at=NULL, error_message=NULL WHERE id=?1",
                    [&id],
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    })();
    // A report retry must never prevent the other queues from resuming.
    if result.is_err() {
        warn!("Could not wake refused Z reports after terminal verification");
    }
}

pub(crate) fn release_terminal_auth_pending(
    conn: &Connection,
    organization_id: &str,
) -> Result<(), String> {
    // Use the same bounded wire codes as the refusal handler.
    let failed = |_| "TERMINAL_AUTH_RETRY_FAILED".to_string();
    let mut reasons = conn
        .prepare(
            "SELECT DISTINCT error_message FROM parity_sync_queue
             WHERE organization_id = ?1 AND status = 'pending' AND next_retry_at IS NOT NULL
               AND error_message IS NOT NULL",
        )
        .map_err(failed)?;
    let codes = reasons
        .query_map([organization_id], |row| row.get::<_, String>(0))
        .map_err(failed)?
        .filter_map(|reason| {
            reason
                .map(|s| ParityTerminalAuthCode::from_wire(&s))
                .transpose()
        })
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(failed)?;
    for code in codes {
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = NULL
             WHERE organization_id = ?1 AND status = 'pending' AND next_retry_at IS NOT NULL
               AND error_message = ?2",
            params![organization_id, code.as_str()],
        )
        .map_err(failed)?;
    }
    if let Ok(scope) = crate::support::identity::local(conn) {
        if scope.organization_id == organization_id {
            release_z_reports_after_auth(conn, &scope, true);
        }
    }
    Ok(())
}

fn mark_terminal_auth_pending(
    conn: &Connection,
    item: &SyncQueueItem,
    failure: ParityTerminalAuthFailure,
) -> Result<(), String> {
    // A definitive refusal pauses the entire dispatcher until re-authentication.
    let next_retry = (!failure.code.is_hard())
        .then(|| (Utc::now() + ChronoDuration::seconds(MODULE_REQUIRED_RETRY_SECS)).to_rfc3339());
    let bounded_code = failure.code.as_str();
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'pending',
                 error_message = ?1,
                 next_retry_at = ?2
             WHERE id = ?3
               AND status = 'processing'
               AND claim_generation = ?4",
            params![bounded_code, next_retry, item.id, item.claim_generation,],
        )
        .map_err(|error| format!("sync_queue park bounded terminal auth: {error}"))?;
    if rows_affected != 1 {
        return Err("sync_queue terminal-auth claim no longer live".to_string());
    }
    Ok(())
}

/// Mark an item as having a conflict.
/// Fallback reason for a conflict whose cause the caller could not name. Every
/// path should supply something better; this exists so that "no reason" is
/// impossible rather than merely discouraged.
pub const CONFLICT_REASON_UNSPECIFIED: &str = "SYNC_CONFLICT_UNSPECIFIED";

/// The office already holds a newer version of this repair than the terminal is
/// replaying; the encrypted conflict store keeps the local envelope for review.
pub const REPAIR_CONFLICT_SERVER_VERSION_AHEAD: &str = "REPAIR_CONFLICT_SERVER_VERSION_AHEAD";

/// Same, for a repair attachment's ciphertext.
pub const REPAIR_ATTACHMENT_CONFLICT_SERVER_VERSION_AHEAD: &str =
    "REPAIR_ATTACHMENT_CONFLICT_SERVER_VERSION_AHEAD";

/// A generic replay whose server response said the office copy has moved on.
/// Refined with the server's own error code when the 409 body carries one.
pub const SERVER_CONFLICT_PREFIX: &str = "SERVER_CONFLICT";

/// Build a conflict reason from the server's own 409 answer.
///
/// The admin API replies `{ success: false, error, code }`; `code` is the stable
/// machine token (`DUPLICATE` when a customer's phone already belongs to another
/// record) and `error` the sentence a human wrote. We keep the code as the
/// leading token so the renderer can match on it and the operator still sees the
/// sentence. A body that carries neither still yields a reason naming the table
/// and operation, because a blank is what stranded a live shop for twelve hours.
fn server_conflict_reason(response_body: &str, table_name: &str, operation: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(response_body).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.get("code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("error").or_else(|| value.get("message")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match (code, message) {
        (Some(code), Some(message)) => {
            format!(
                "{SERVER_CONFLICT_PREFIX}_{}: {message}",
                code.to_uppercase()
            )
        }
        (Some(code), None) => format!("{SERVER_CONFLICT_PREFIX}_{}", code.to_uppercase()),
        (None, Some(message)) => format!("{SERVER_CONFLICT_PREFIX}: {message}"),
        (None, None) => {
            format!("{SERVER_CONFLICT_PREFIX}: {operation} on {table_name} rejected as a conflict")
        }
    }
}

/// Keep a conflict reason short, single-line and never empty. The value is shown
/// to an operator and exported in support diagnostics, so it must survive a
/// round trip through JSON and a table cell.
fn normalize_conflict_reason(reason: &str) -> String {
    let collapsed = reason
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    if collapsed.is_empty() {
        return CONFLICT_REASON_UNSPECIFIED.to_string();
    }
    if collapsed.chars().count() > 400 {
        // The stored reason is exported: the cut never keeps part of an
        // email or a phone number (review 30/09/2026).
        return crate::diagnostics::scrub_and_bound_text(&collapsed, 400);
    }
    collapsed
}

pub fn mark_conflict(
    conn: &Connection,
    item_id: &str,
    expected_generation: i64,
    reason: &str,
) -> Result<(), String> {
    // Wave 10 H8 sub-follow-up: claim_generation guard. A stale
    // claimer's HTTP-409 ack must not flip a row already reclaimed
    // by a fresh worker into 'conflict'.
    //
    // `reason` is not optional. This function used to set the status and leave
    // `error_message` alone, so a server 409 produced a row that was blocked
    // forever with nothing to show the operator, nothing in the exported
    // diagnostics, and no way to tell one cause from another. A conflict the
    // shop cannot read is a conflict the shop cannot clear.
    let stored_reason = normalize_conflict_reason(reason);
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'conflict', error_message = ?1, next_retry_at = NULL
             WHERE id = ?2 AND claim_generation = ?3",
            params![stored_reason, item_id, expected_generation],
        )
        .map_err(|e| format!("sync_queue mark_conflict: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "Wave 10 H8: mark_conflict no-op — claim_generation mismatch"
        );
    }

    Ok(())
}

/// Park a legacy customer replay that cannot be interpreted without an ISO
/// country context. The reason is a stable non-PII code, attempts are not
/// consumed, and `conflict` keeps the row out of future dequeue passes after
/// process restart.
fn park_customer_phone_country_resolution(
    conn: &Connection,
    item_id: &str,
    expected_generation: i64,
    reason_code: &str,
) -> Result<(), String> {
    let rows_affected = conn
        .execute(
            "UPDATE parity_sync_queue
             SET status = 'conflict', error_message = ?1, next_retry_at = NULL
             WHERE id = ?2 AND claim_generation = ?3",
            params![reason_code, item_id, expected_generation],
        )
        .map_err(|e| format!("sync_queue park customer country resolution: {e}"))?;
    if rows_affected == 0 {
        debug!(
            item_id = %item_id,
            expected_generation,
            "Customer country manual-resolution park ignored for stale claim"
        );
    }
    Ok(())
}

/// Log a conflict to the audit trail.
pub fn log_conflict(
    conn: &Connection,
    operation_type: &str,
    entity_id: &str,
    entity_type: &str,
    local_version: i64,
    server_version: i64,
    discarded_payload: &str,
    resolution: &str,
    is_monetary: bool,
    reviewed: bool,
) -> Result<String, String> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    conn.execute(
        "INSERT INTO conflict_audit_log
            (id, operation_type, entity_id, entity_type, local_version,
             server_version, timestamp, discarded_payload, resolution,
             is_monetary, reviewed_by_operator)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id,
            operation_type,
            entity_id,
            entity_type,
            local_version,
            server_version,
            now,
            discarded_payload,
            resolution,
            is_monetary as i32,
            reviewed as i32,
        ],
    )
    .map_err(|e| format!("sync_queue log_conflict: {e}"))?;

    info!(
        id = %id,
        entity = %entity_id,
        entity_type = %entity_type,
        resolution = %resolution,
        is_monetary = is_monetary,
        "Logged conflict to audit trail"
    );

    Ok(id)
}

/// Check for items older than the age warning threshold and log warnings.
///
/// Only rows that can still sync count. A `superseded` row is terminal: the
/// till adopted the server's order state and keeps the row only as evidence
/// (`order_state::adopt`), so it never syncs again. Counting it logged the
/// warning every cycle on a healthy till (a live shop, 22/11/2026).
pub fn check_age_warnings(conn: &Connection) -> Result<Vec<String>, String> {
    let threshold = Utc::now() - ChronoDuration::milliseconds(AGE_WARNING_THRESHOLD_MS);
    let threshold_str = threshold.to_rfc3339();

    let mut stmt = conn
        .prepare(
            "SELECT id, table_name, record_id, created_at
             FROM parity_sync_queue
             WHERE created_at <= ?1
               AND status<>'superseded'",
        )
        .map_err(|e| format!("sync_queue age_warnings prepare: {e}"))?;

    let warnings: Vec<String> = stmt
        .query_map(params![threshold_str], |row| {
            let id: String = row.get(0)?;
            let table: String = row.get(1)?;
            let record: String = row.get(2)?;
            let created: String = row.get(3)?;
            Ok(format!(
                "Item {id} ({table}/{record}) enqueued at {created} exceeds age threshold"
            ))
        })
        .map_err(|e| format!("sync_queue age_warnings query: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    // Cap per-item logging: with the raised queue cap, a multi-day offline
    // backlog can put thousands of rows past the age threshold, and this
    // runs at the top of every processing cycle. A summary line keeps the
    // signal without flooding the log. The returned Vec is intentionally
    // complete -- only the logging is capped.
    if !warnings.is_empty() {
        warn!(
            total = warnings.len(),
            "Sync queue items exceed the age threshold"
        );
    }

    Ok(warnings)
}

pub(crate) fn resolve_appointment_id(
    conn: &Connection,
    org: &str,
    local: &str,
) -> Result<String, String> {
    let key = format!("salon_appointment_alias::{org}::{local}");
    let remote: Option<String> = conn
        .query_row(
            "SELECT setting_value FROM local_settings WHERE setting_category='local' AND setting_key=?1",
            [&key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(remote.unwrap_or_else(|| local.to_string()))
}

fn prepare_appointment_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: String,
) -> Result<RequestPreparation, String> {
    let mut body = payload.clone();
    let endpoint = if item.operation == "INSERT" {
        body["client_request_id"] =
            serde_json::json!(string_field(payload, &["client_request_id"])
                .unwrap_or_else(|| item.record_id.clone()));
        if let Some(object) = body.as_object_mut() {
            object.remove("id");
        }
        "/api/pos/appointments".to_string()
    } else {
        let id = resolve_appointment_id(conn, &item.organization_id, &item.record_id)?;
        if Uuid::parse_str(&id).is_err() {
            return Ok(RequestPreparation::WaitingForParent {
                reason: "Waiting for appointment create acknowledgement".to_string(),
            });
        }
        body["id"] = serde_json::json!(id);
        format!("/api/pos/appointments/{id}/status")
    };
    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint,
        method: resolve_http_method(item),
        body: Some(body.to_string()),
        terminal_id,
    }))
}

fn remap_synced_appointment(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> Result<(), String> {
    if item.operation != "INSERT" {
        return Ok(());
    }
    let record = response
        .and_then(|r| {
            r.get("appointment")
                .or_else(|| r.get("data").and_then(|d| d.get("appointment")))
        })
        .ok_or("SALON_APPOINTMENT_ACK_MISSING")?;
    let remote = string_field(record, &["id"])
        .filter(|id| Uuid::parse_str(id).is_ok())
        .ok_or("SALON_APPOINTMENT_ACK_INVALID")?;
    // Fail closed on a cross-scope acknowledgement.
    if string_field(record, &["organization_id"]).is_some_and(|org| org != item.organization_id) {
        return Err("SALON_APPOINTMENT_ACK_SCOPE".into());
    }
    let key = format!(
        "salon_appointment_alias::{}::{}",
        item.organization_id, item.record_id
    );
    conn.execute("INSERT INTO local_settings (setting_category,setting_key,setting_value,updated_at) VALUES ('local',?1,?2,datetime('now')) ON CONFLICT(setting_category,setting_key) DO UPDATE SET setting_value=excluded.setting_value,updated_at=excluded.updated_at", params![key, remote]).map_err(|e| e.to_string())?;
    conn.execute("UPDATE parity_sync_queue SET record_id=?1,data=json_set(data,'$.id',?1) WHERE organization_id=?2 AND table_name='appointments' AND record_id=?3 AND operation<>'INSERT'", params![remote, item.organization_id, item.record_id]).map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare("SELECT setting_key,setting_value FROM local_settings WHERE setting_category='local' AND setting_key LIKE 'admin_api_get::/api/pos/appointments%'").map_err(|e| e.to_string())?;
    let caches = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for (key, raw) in caches {
        let mut envelope: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let Some(data) = envelope.get_mut("data") else {
            continue;
        };
        let patch = |row: &mut Value| {
            if string_field(row, &["id"]).as_deref() == Some(item.record_id.as_str())
                && string_field(row, &["organization_id"]).as_deref()
                    == Some(item.organization_id.as_str())
            {
                // Preserve a locally queued status and the rich cached record.
                row["id"] = serde_json::json!(remote);
                row["client_request_id"] = serde_json::json!(item.record_id);
            }
        };
        if let Some(rows) = data.get_mut("appointments").and_then(Value::as_array_mut) {
            for row in rows {
                patch(row);
            }
        }
        if let Some(row) = data.get_mut("appointment") {
            patch(row);
        }
        conn.execute(
            "UPDATE local_settings SET setting_value=?1 WHERE setting_category='local' AND setting_key=?2",
            params![envelope.to_string(), key],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn prepare_request(conn: &Connection, item: &SyncQueueItem) -> Result<RequestPreparation, String> {
    let mut payload =
        serde_json::from_str::<Value>(&item.data).unwrap_or_else(|_| Value::Object(Map::new()));
    if is_store_menu_table(&item.table_name) {
        let scope = store_menu_queue_scope(conn);
        let owned: bool = conn.query_row("SELECT json_extract(data, '$.store_menu.mode')='store_owned' FROM menu_cache WHERE cache_key='store_menu_identity'", [], |row| row.get(0)).unwrap_or(false);
        let mismatch = (owned && payload.get("_menu_scope").is_none())
            || payload
                .get("_menu_scope")
                .is_some_and(|original| *original != scope)
            || payload
                .get("branch_id")
                .is_some_and(|branch| *branch != scope["branch_id"]);
        if mismatch {
            return Ok(RequestPreparation::Deferred {
                reason: "MENU_STORE_SCOPE_MISMATCH".into(),
            });
        }
    }
    let terminal_id = match resolve_request_terminal_id(conn, &payload) {
        Some(value) => value,
        None => {
            return Ok(RequestPreparation::Failed {
                reason: "Parity sync request is missing terminal_id context".to_string(),
            })
        }
    };

    // Ω1 / Ω3 (offline week, 22/10/2026): the shift chain and the Zs go out in
    // order; a row whose predecessor is still queued here waits for free.
    if let Some(waiting) = prepare_dependency_wait(conn, item, &payload)? {
        return Ok(waiting);
    }

    if item.module_type == "fiscal" {
        return prepare_fiscal_request(conn, item, &payload, terminal_id);
    }

    // Older captures predate the opening field. Freeze it before the first send
    // so a later order refresh cannot move an already dispatched event.
    let table_open = item.table_name == "restaurant_table_sessions"
        && matches!(
            payload.get("action").and_then(Value::as_str),
            None | Some("open")
        );
    if item.operation == "INSERT"
        && (table_open || item.table_name == "room_checkins")
        && payload.is_object()
        && string_field(&payload, &["created_at", "createdAt"]).is_none()
    {
        let mut opened = None;
        if table_open {
            for key in [
                "active_order_client_id",
                "client_order_id",
                "active_order_id",
            ] {
                let Some(reference) = string_field(&payload, &[key]) else {
                    continue;
                };
                let stored: Option<String> = conn
                    .query_row(
                        "SELECT created_at FROM orders WHERE organization_id=?1
                     AND ?2 IN (id,client_request_id,supabase_id) LIMIT 1",
                        params![item.organization_id, reference],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| format!("read table opening: {e}"))?;
                opened = stored.as_deref().and_then(parse_queue_timestamp);
                if opened.is_some() {
                    break;
                }
            }
        }
        if let Some(at) = opened.or_else(|| parse_queue_timestamp(&item.created_at)) {
            payload["created_at"] =
                Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            conn.execute(
                "UPDATE parity_sync_queue SET data=?1 WHERE id=?2 AND organization_id=?3
                 AND data=?4 AND status IN ('pending','processing')",
                params![
                    payload.to_string(),
                    item.id,
                    item.organization_id,
                    item.data
                ],
            )
            .map_err(|e| format!("retain queued opening: {e}"))?;
        }
    }

    match item.table_name.as_str() {
        "reservations" => prepare_reservation_request(conn, item, &payload, terminal_id.as_str()),
        "appointments" => prepare_appointment_request(conn, item, &payload, terminal_id),
        "orders" => prepare_order_request(conn, item, &payload, terminal_id.as_str()),
        "payments" => prepare_payment_request(conn, item, &payload, terminal_id.as_str()),
        "payment_adjustments" => {
            prepare_adjustment_request(conn, item, &payload, terminal_id.as_str())
        }
        "staff_order_cash_returns" => Ok(RequestPreparation::Ready(RequestSpec {
            endpoint: "/api/pos/staff-cash-returns/sync".to_string(),
            method: Method::POST,
            body: Some(payload.to_string()),
            terminal_id,
        })),
        "staff_shifts" => prepare_shift_request(conn, item, &payload, terminal_id.as_str()),
        "driver_earnings" | "driver_earning" | "shift_expenses" | "staff_payments" => {
            prepare_financial_request(conn, item, &payload, terminal_id.as_str())
        }
        "loyalty_transactions" => {
            prepare_loyalty_request(conn, item, &payload, terminal_id.as_str())
        }
        "housekeeping_tasks" => prepare_housekeeping_request(item, &payload, terminal_id.as_str()),
        "restaurant_table_sessions" => {
            prepare_table_session_request(conn, item, &payload, terminal_id.as_str())
        }
        "restaurant_tables" if item.operation == "UPDATE" => Ok(prepare_table_status_request(
            item,
            &payload,
            terminal_id.as_str(),
        )),
        // The schedule collection accepts shift_id in JSON even for DELETE.
        "salon_staff_shifts" => Ok(RequestPreparation::Ready(RequestSpec {
            endpoint: "/api/pos/staff-schedule".to_string(),
            method: resolve_http_method(item),
            body: Some(item.data.clone()),
            terminal_id,
        })),
        "room_checkins" => prepare_room_checkin_request(item, &payload, terminal_id.as_str()),
        "po_receipts" => prepare_po_receipt_request(item, &payload, terminal_id.as_str()),
        "supplier_import_commits" => {
            prepare_supplier_import_commit_request(item, &payload, terminal_id.as_str())
        }
        "customer_addresses" => {
            prepare_customer_address_request(conn, item, &payload, terminal_id.as_str())
        }
        "customers" => prepare_customer_request(conn, item, &payload, terminal_id.as_str()),
        _ => Ok(RequestPreparation::Ready(RequestSpec {
            endpoint: resolve_endpoint(item),
            method: resolve_http_method(item),
            body: if resolve_http_method(item) == Method::DELETE {
                None
            } else {
                if is_store_menu_table(&item.table_name) {
                    let mut body = payload.clone();
                    if let Some(object) = body.as_object_mut() {
                        if object.remove("_menu_scope").is_some() {
                            object.remove("branch_id");
                        }
                    }
                    Some(body.to_string())
                } else {
                    Some(item.data.clone())
                }
            },
            terminal_id,
        })),
    }
}

fn prepare_reservation_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let branch = string_field(payload, &["branch_id", "branchId"])
        .or_else(|| runtime_credential(conn, "branch_id"))
        .unwrap_or_default();
    if runtime_credential(conn, "branch_id").is_some_and(|active| active != branch) {
        return Ok(RequestPreparation::Deferred {
            reason: "RESERVATION_BRANCH_SCOPE_MISMATCH".into(),
        });
    }
    let identity = conn
        .query_row(
            "SELECT server_id FROM reservation_local_identity
      WHERE (local_id=?1 OR server_id=?1) AND organization_id=?2 AND branch_id=?3",
            params![item.record_id, item.organization_id, branch],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let mut body = payload.clone();
    let id = if item.operation == "INSERT" {
        body["clientRequestId"] = serde_json::json!(item.record_id);
        item.record_id.clone()
    } else {
        match identity {
            Some(None) => {
                return Ok(RequestPreparation::WaitingForParent {
                    reason: "Waiting for reservation create acknowledgement".into(),
                })
            }
            Some(Some(remote)) => remote,
            None => item.record_id.clone(),
        }
    };
    // Retain only this intent. Do not turn a status write into a detail reset.
    if item.operation != "INSERT" {
        let mut patch = Map::new();
        for key in [
            "status",
            "cancellation_reason",
            "cancellationReason",
            "table_id",
            "tableId",
            "customerName",
            "customerPhone",
            "customerEmail",
            "customerId",
            "partySize",
            "reservationDate",
            "reservationTime",
            "durationMinutes",
            "specialRequests",
            "notes",
            "roomId",
            "roomNumber",
            "checkInDate",
            "checkOutDate",
        ] {
            if let Some(value) = body.get(key) {
                patch.insert(key.into(), value.clone());
            }
        }
        body = Value::Object(patch);
    }
    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: if item.operation == "INSERT" {
            "/api/pos/reservations".into()
        } else {
            format!("/api/pos/reservations/{id}")
        },
        method: resolve_http_method(item),
        body: Some(body.to_string()),
        terminal_id: terminal_id.into(),
    }))
}

/// Stored reason of a reservation status change the server refused because
/// the reservation moved on elsewhere (vertical salon follow-ups item 3,
/// 21/10/2026). Android keeps the same code on its conflict draft.
pub(crate) const RESERVATION_STATUS_REJECTED: &str = "RESERVATION_STATUS_REJECTED";

/// The server's code for a status transition its rules refuse
/// (`PATCH /api/pos/reservations/{id}`, HTTP 400). Older servers send only the
/// sentence [`RESERVATION_STATUS_TRANSITION_INVALID_MESSAGE`].
const RESERVATION_STATUS_TRANSITION_INVALID: &str = "RESERVATION_STATUS_TRANSITION_INVALID";
const RESERVATION_STATUS_TRANSITION_INVALID_MESSAGE: &str = "Invalid status transition";

/// The server's 409 code for a revision-guarded PATCH whose revision is stale.
/// Its body carries the current `reservation`.
const RESERVATION_CHANGED: &str = "RESERVATION_CHANGED";

/// The reservation fields a status change writes on the server. When newer
/// local edits of the same reservation are still queued, only these come
/// back from the server, so those edits stay visible until they replay.
const RESERVATION_STATUS_FIELDS: [&str; 7] = [
    "status",
    "confirmed_at",
    "seated_at",
    "completed_at",
    "cancelled_at",
    "cancellation_reason",
    "updated_at",
];

/// A reservation status change the server refused.
struct ReservationStatusRefusal {
    /// The reservation as the server holds it, when the refusal carried it
    /// (409 `RESERVATION_CHANGED`). A 400 carries none; the replay reads it.
    server_row: Option<Value>,
    /// The server's own sentence, kept on the conflict for the operator.
    detail: Option<String>,
}

/// Is this answer the server refusing a queued reservation *status* change?
///
/// Another till cancelled (or completed, or marked no-show) the reservation,
/// so the transition this till asked for is no longer allowed. Replaying it
/// can never succeed, and the generic failure kept the refused status on
/// screen. Matches the code `RESERVATION_STATUS_TRANSITION_INVALID`, the
/// sentence `Invalid status transition` of older servers, and a 409
/// `RESERVATION_CHANGED` on a status intent. Any other answer, and any
/// reservation change without a status, keeps its existing path.
fn reservation_status_refusal(
    status: u16,
    response_body: &str,
    item: &SyncQueueItem,
) -> Option<ReservationStatusRefusal> {
    if item.table_name != "reservations"
        || item.operation != "UPDATE"
        || matches!(status, 408 | 429)
        || !(400..500).contains(&status)
    {
        return None;
    }
    let intent = serde_json::from_str::<Value>(&item.data).ok()?;
    if !intent.get("status").is_some_and(Value::is_string) {
        return None;
    }
    let body = serde_json::from_str::<Value>(response_body).unwrap_or(Value::Null);
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let code = text("code");
    let error = text("error");
    let refused = code == Some(RESERVATION_STATUS_TRANSITION_INVALID)
        || (status == 400
            && error.is_some_and(|message| {
                message.eq_ignore_ascii_case(RESERVATION_STATUS_TRANSITION_INVALID_MESSAGE)
            }))
        || (status == 409
            && (code == Some(RESERVATION_CHANGED) || error == Some(RESERVATION_CHANGED)));
    if !refused {
        return None;
    }
    Some(ReservationStatusRefusal {
        server_row: body
            .get("reservation")
            .filter(|row| row.is_object())
            .cloned(),
        detail: text("details")
            .or_else(|| text("message"))
            .or(error)
            .map(str::to_string),
    })
}

/// Read one reservation as the server holds it
/// (`GET /api/pos/reservations/{id}`, the endpoint the refused PATCH used).
async fn fetch_reservation_server_row(
    client: &reqwest::Client,
    api_base_url: &str,
    api_key: &str,
    terminal_id: &str,
    endpoint: &str,
) -> Option<Value> {
    let url = format!("{}{}", api_base_url.trim_end_matches('/'), endpoint);
    let mut response = client
        .get(&url)
        .header("x-pos-api-key", api_key)
        .header("x-terminal-id", terminal_id)
        .header("Content-Type", "application/json")
        .send()
        .await
        .ok()?;
    crate::api::observe_account_response(&mut response).await;
    if !response.status().is_success() {
        return None;
    }
    let body = response.json::<Value>().await.ok()?;
    body.get("reservation")
        .or_else(|| body.pointer("/data/reservation"))
        .filter(|row| row.is_object())
        .cloned()
}

/// Write the server's reservation into this till's local reservation document,
/// so every screen (online overlay and offline fallback) shows it again.
///
/// The row must belong to the queue item's organization and to the branch of
/// the local document. With no other live change of the reservation queued,
/// the document becomes the server row; otherwise only the status fields come
/// back, so the newer queued edits stay visible. Returns whether a document
/// was written.
fn refresh_reservation_document(
    conn: &Connection,
    item: &SyncQueueItem,
    server_row: &Value,
) -> Result<bool, String> {
    let Some(server_id) = server_row.get("id").and_then(Value::as_str) else {
        return Ok(false);
    };
    if server_row.get("organization_id").and_then(Value::as_str)
        != Some(item.organization_id.as_str())
    {
        return Ok(false);
    }
    let Some(branch) = server_row.get("branch_id").and_then(Value::as_str) else {
        return Ok(false);
    };
    let stored = conn
        .query_row(
            "SELECT local_id, data FROM reservation_local_identity
              WHERE (local_id = ?1 OR server_id = ?1 OR server_id = ?2)
                AND organization_id = ?3 AND branch_id = ?4",
            params![item.record_id, server_id, item.organization_id, branch],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|e| format!("reservation refusal: read local document: {e}"))?;
    let Some((local_id, text)) = stored else {
        return Ok(false);
    };
    // Parked conflicts are drafts, not live changes: they never replay.
    let has_followups: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue
              WHERE organization_id = ?1 AND table_name = 'reservations'
                AND record_id IN (?2, ?3, ?4) AND id <> ?5 AND status <> 'conflict')",
            params![
                item.organization_id,
                local_id,
                server_id,
                item.record_id,
                item.id
            ],
            |row| row.get(0),
        )
        .map_err(|e| format!("reservation refusal: read follow-ups: {e}"))?;
    let doc = if has_followups {
        let mut doc = serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| server_row.clone());
        for key in RESERVATION_STATUS_FIELDS {
            if let Some(value) = server_row.get(key) {
                doc[key] = value.clone();
            }
        }
        doc
    } else {
        server_row.clone()
    };
    conn.execute(
        "UPDATE reservation_local_identity SET data = ?1
          WHERE local_id = ?2 AND organization_id = ?3 AND branch_id = ?4",
        params![doc.to_string(), local_id, item.organization_id, branch],
    )
    .map_err(|e| format!("reservation refusal: write local document: {e}"))?;
    Ok(true)
}

/// Keep a refused reservation status change as a conflict draft (its original
/// payload, never replayed again) and show the server's reservation again.
fn apply_reservation_status_refusal(
    conn: &Connection,
    item: &SyncQueueItem,
    refusal: &ReservationStatusRefusal,
    response_body: &str,
) -> Result<(), String> {
    if let Some(server_row) = refusal.server_row.as_ref() {
        refresh_reservation_document(conn, item, server_row)?;
    }
    let server_version =
        derive_server_version(refusal.server_row.as_ref(), response_body, item.version);
    log_conflict(
        conn,
        &item.operation,
        &item.record_id,
        &item.table_name,
        item.version,
        server_version,
        &item.data,
        "manual",
        false,
        false,
    )?;
    let reason = match refusal.detail.as_deref() {
        Some(detail) => format!("{RESERVATION_STATUS_REJECTED}: {detail}"),
        None => RESERVATION_STATUS_REJECTED.to_string(),
    };
    mark_conflict(conn, &item.id, item.claim_generation, &reason)
}

/// Why a fiscal receipt waits: the server must know its order first.
const FISCAL_ORDER_WAIT_REASON: &str = "Waiting for parent order sync before fiscal submission";

/// The fiscal route's code for a receipt whose order it does not know
/// (`/api/plugins/fiscal/submit`, HTTP 409).
const FISCAL_ORDER_NOT_FOUND: &str = "fiscal_order_not_found";

/// Prepare a fiscal receipt row (offline-week audit #8).
///
/// A receipt needs its order on the server. Receipts have priority 100, so
/// they used to go out before their order's create, got 409
/// `fiscal_order_not_found`, and the generic conflict path resolved that
/// as "server wins" and deleted the receipt unsent. Now:
/// - while the order's own create is still queued here, the receipt waits
///   for it without spending its budget;
/// - the receipt names its order by the id the server knows
///   (`payload_builder::fiscal_order_reference`: the server id once the
///   order synced), whatever the stored payload says: receipts queued before
///   this fix carry the local `orders.id`, which the server never knows;
/// - an order no longer on this till keeps the stored id.
///
/// A 409 that still comes back is never resolved "server wins" (see the
/// fiscal branch of the response handling in `process_queue`).
fn prepare_fiscal_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: String,
) -> Result<RequestPreparation, String> {
    let mut body = normalize_fiscal_request_payload(payload);
    let local_order: Option<(String, bool)> = conn
        .query_row(
            "SELECT id, NULLIF(TRIM(COALESCE(supabase_id, '')), '') IS NOT NULL
             FROM orders
             WHERE id = ?1
             LIMIT 1",
            params![item.record_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("sync_queue prepare_fiscal_request order: {e}"))?;
    if let Some((local_order_id, synced)) = local_order {
        if !synced && order_create_in_flight(conn, &local_order_id) {
            return Ok(RequestPreparation::WaitingForOrderCreate {
                reason: FISCAL_ORDER_WAIT_REASON.to_string(),
                local_order_id,
            });
        }
        let reference =
            crate::fiscal::payload_builder::fiscal_order_reference(conn, &local_order_id)?;
        if let Some(object) = body.as_object_mut() {
            object.insert("orderId".to_string(), Value::String(reference));
        }
    }
    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: resolve_endpoint(item),
        method: Method::POST,
        body: Some(body.to_string()),
        terminal_id,
    }))
}

/// Whether a fiscal route answer says the server does not know the
/// receipt's order yet (409 `fiscal_order_not_found`).
fn is_fiscal_order_not_found_response(status: u16, response_body: &str) -> bool {
    if status != 409 {
        return false;
    }
    serde_json::from_str::<Value>(response_body)
        .ok()
        .and_then(|body| {
            body.pointer("/error/code")
                .or_else(|| body.get("code"))
                .and_then(Value::as_str)
                .map(|code| code == FISCAL_ORDER_NOT_FOUND)
        })
        .unwrap_or_else(|| response_body.contains(FISCAL_ORDER_NOT_FOUND))
}

fn prepare_table_status_request(
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> RequestPreparation {
    let mut body = payload.clone();
    let body = if let Some(object) = body.as_object_mut() {
        let missing_event_id = match object.get("client_event_id") {
            None | Some(Value::Null) => true,
            Some(Value::String(id)) => id.trim().is_empty(),
            _ => false,
        };
        if missing_event_id {
            // Older table-status producers omitted the workflow event ID. The
            // persisted queue identity survives retry/restart; keep the original
            // action and server revision intact rather than minting a new event.
            object.insert(
                "client_event_id".to_string(),
                Value::String(format!("pos-tauri-table:{}", item.id)),
            );
        }
        body.to_string()
    } else {
        item.data.clone()
    };
    RequestPreparation::Ready(RequestSpec {
        endpoint: resolve_endpoint(item),
        method: Method::PATCH,
        body: Some(body),
        terminal_id: terminal_id.to_string(),
    })
}

const CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED: &str = "CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED";
const CUSTOMER_PHONE_COUNTRY_CONTEXT_INVALID: &str = "CUSTOMER_PHONE_COUNTRY_CONTEXT_INVALID";
// Kept in parity with libphonenumber-js' supported calling-code metadata used
// by the renderer and Android customer flows.  ISO-looking placeholders such
// as ZZ must never be sent to the strict server parser.
const SUPPORTED_CUSTOMER_PHONE_COUNTRIES: &str =
    "AC AD AE AF AG AI AL AM AO AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ BR BS BT BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GT GU GW GY HK HN HR HT HU ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK PL PM PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV SX SY SZ TA TC TD TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG US UY UZ VA VC VE VG VI VN VU WF WS XK YE YT ZA ZM ZW";

fn normalize_supported_customer_phone_country(value: &str) -> Option<String> {
    let normalized = value.trim().to_ascii_uppercase();
    if normalized.len() != 2 || !normalized.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    SUPPORTED_CUSTOMER_PHONE_COUNTRIES
        .split_ascii_whitespace()
        .any(|supported| supported == normalized)
        .then_some(normalized)
}

/// The terminal's authoritative ISO-3166 country for phone normalization.
///
/// Cached from `/api/pos/settings/{terminal_id}` → `branch_info.phone_country_code`,
/// which the server resolves from the branch row the till stands in. `None` is a
/// real answer — the branch has no country this platform recognises — and callers
/// must refuse rather than substitute one. Notably this is NOT the organization's
/// country: live data has an organization recorded in the United States whose only
/// branch is in Greece, and normalizing Greek numbers against it would be wrong in
/// a way nobody would notice until the customer records had merged.
fn terminal_phone_country(conn: &Connection) -> Option<String> {
    let raw = db::get_setting(conn, "restaurant", "phone_country_code")?;
    normalize_supported_customer_phone_country(raw.trim())
}

/// What a post-upgrade conflict revalidation pass changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ConflictRevalidation {
    /// Conflicts that carried no reason at all and were given one.
    pub reasons_backfilled: usize,
    /// Customer rows whose phone-country context now resolves; returned to the
    /// queue as `pending` so the ordinary replay picks them up.
    pub customers_requeued: usize,
    /// Customer rows still without an authoritative country, now carrying an
    /// explicit reason instead of a blank.
    pub customers_still_blocked: usize,
}

/// Re-examine parked conflicts once, at startup, after the binary is upgraded.
///
/// Two narrow jobs, in this order:
///
/// 1. **No conflict may sit without a reason.** `mark_conflict` used to write the
///    status and leave `error_message` untouched, so a server 409 produced a row
///    that blocked the queue with nothing to show anyone. Those rows are given a
///    reason so the invariant holds from this version on, including for rows
///    parked by the old binary.
///
/// 2. **Customer rows blocked only on phone country are re-judged.** The terminal
///    now resolves its branch's country, so a row parked before that existed may
///    simply be fine. It goes back to `pending` and syncs normally.
///
/// What this deliberately does NOT do is re-queue conflicts in general. A
/// conflict is a row the office disagreed with; replaying every one of them
/// blindly is how a sync bug becomes a data bug. The candidate set is only
/// `customers` INSERT/UPDATE rows whose recorded reason is a phone-country
/// refusal or the blank left by the old binary, and each such row is replayed at
/// most once: the replay either succeeds or comes back with the server's own
/// reason, which no longer matches the filter. Financial queues are not touched
/// at all — they live in their own tables and no statement here names one.
///
/// A row with no recorded reason is replayed rather than guessed at, because the
/// blank could have come from a phone-country park or from a server 409, and the
/// only honest way to tell them apart is to ask the server again. That single
/// round trip is what turns an unexplained block into an explained one.
pub fn revalidate_parked_conflicts(conn: &Connection) -> Result<ConflictRevalidation, String> {
    let mut outcome = ConflictRevalidation::default();

    // Repair-owned rows are excluded throughout. Native repair state is
    // separately owned and encrypted; this pass has no business rewriting its
    // bookkeeping, and keeping it out is what lets v82 run on a private-beta
    // repair terminal at all.
    let generic_owner = renderer_generic_owner_predicate("parity_sync_queue");
    let ownership_exclusion = renderer_non_repair_owned_predicate("parity_sync_queue");

    outcome.reasons_backfilled = conn
        .execute(
            &format!(
                "UPDATE parity_sync_queue
                    SET error_message = ?1
                  WHERE status = 'conflict'
                    AND (error_message IS NULL OR TRIM(error_message) = '')
                    AND {generic_owner}
                    AND {ownership_exclusion}"
            ),
            params![CONFLICT_REASON_UNSPECIFIED],
        )
        .map_err(|error| format!("sync_queue backfill conflict reasons: {error}"))?;

    // Only the customer rows whose recorded reason is a phone-country refusal,
    // or the blank we just backfilled (which is what the 409 bug and the old
    // park path both left behind).
    let candidates: Vec<(String, String)> = {
        let mut statement = conn
            .prepare(&format!(
                "SELECT id, data
                   FROM parity_sync_queue
                  WHERE status = 'conflict'
                    AND table_name = 'customers'
                    AND operation IN ('INSERT', 'UPDATE')
                    AND error_message IN (?1, ?2, ?3)
                    AND {generic_owner}
                    AND {ownership_exclusion}"
            ))
            .map_err(|error| format!("sync_queue select revalidation candidates: {error}"))?;
        let rows = statement
            .query_map(
                params![
                    CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED,
                    CUSTOMER_PHONE_COUNTRY_CONTEXT_INVALID,
                    CONFLICT_REASON_UNSPECIFIED
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|error| format!("sync_queue map revalidation candidates: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("sync_queue read revalidation candidates: {error}"))?
    };

    for (item_id, data) in candidates {
        let Ok(payload) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(object) = payload.as_object() else {
            continue;
        };
        match resolve_customer_phone_country(conn, object) {
            CustomerPhoneContext::Blocked(reason_code) => {
                conn.execute(
                    "UPDATE parity_sync_queue
                        SET error_message = ?1
                      WHERE id = ?2 AND status = 'conflict'",
                    params![reason_code, item_id],
                )
                .map_err(|error| format!("sync_queue restate blocked customer: {error}"))?;
                outcome.customers_still_blocked += 1;
            }
            CustomerPhoneContext::Resolved(_) | CustomerPhoneContext::Untouched => {
                // The context exists now. Hand the row back to the ordinary
                // replay with a clean slate; it earns its outcome from the
                // server like any other pending item.
                let updated = conn
                    .execute(
                        "UPDATE parity_sync_queue
                            SET status = 'pending',
                                error_message = NULL,
                                next_retry_at = NULL,
                                attempts = 0
                          WHERE id = ?1 AND status = 'conflict'",
                        params![item_id],
                    )
                    .map_err(|error| format!("sync_queue requeue customer: {error}"))?;
                outcome.customers_requeued += updated;
            }
        }
    }

    Ok(outcome)
}

/// What the phone block of a customer payload resolves to.
#[derive(Debug)]
enum CustomerPhoneContext {
    /// A country was established: `Some` to stamp on the payload, `None` when
    /// the number is international (or absent) and needs no context.
    Resolved(Option<String>),
    /// No authoritative country. The row must be parked with this reason rather
    /// than sent with a guessed one.
    Blocked(&'static str),
    /// The payload carries no phone key at all; leave it exactly as it is.
    Untouched,
}

/// Decide the phone-normalization country for one customer payload.
///
/// Shared by the replay path and the post-upgrade revalidation so the two can
/// never disagree about whether a parked row is still blocked.
fn resolve_customer_phone_country(
    conn: &Connection,
    object: &serde_json::Map<String, Value>,
) -> CustomerPhoneContext {
    let Some(phone) = object.get("phone").and_then(Value::as_str) else {
        return if object.get("phone").is_some_and(Value::is_null) {
            CustomerPhoneContext::Resolved(None)
        } else {
            CustomerPhoneContext::Untouched
        };
    };

    let trimmed_phone = phone.trim();
    let submitted_country = object
        .get("phone_country_code")
        .or_else(|| object.get("phoneCountryCode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let normalized_country = submitted_country.and_then(normalize_supported_customer_phone_country);

    if submitted_country.is_some() && normalized_country.is_none() {
        return CustomerPhoneContext::Blocked(CUSTOMER_PHONE_COUNTRY_CONTEXT_INVALID);
    }

    let international = trimmed_phone.starts_with('+') || trimmed_phone.starts_with("00");
    if trimmed_phone.is_empty() {
        // An empty string is not a number to normalize. Stamp a country only if
        // one was explicitly supplied, matching the pre-existing contract — do
        // not start writing a null where the payload previously kept its shape.
        return match normalized_country {
            Some(country) => CustomerPhoneContext::Resolved(Some(country)),
            None => CustomerPhoneContext::Untouched,
        };
    }
    if international {
        return CustomerPhoneContext::Resolved(normalized_country);
    }

    // A national number carries no country of its own. The row used to be parked
    // here outright, which stranded every customer an operator saved with a local
    // number — one such row blocked a live shop's whole parity queue for twelve
    // hours. The till's own branch is the authoritative context, so consult it
    // before refusing. It is still a refusal when the branch has no recognised
    // country: this resolves the context, it does not invent one.
    match normalized_country.or_else(|| terminal_phone_country(conn)) {
        Some(country) => CustomerPhoneContext::Resolved(Some(country)),
        None => CustomerPhoneContext::Blocked(CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED),
    }
}

fn prepare_customer_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let mut body = payload.clone();
    let Some(object) = body.as_object_mut() else {
        return Ok(RequestPreparation::Failed {
            reason: "Customer replay payload must be a JSON object".to_string(),
        });
    };

    match resolve_customer_phone_country(conn, object) {
        CustomerPhoneContext::Blocked(reason_code) => {
            return Ok(RequestPreparation::ManualResolution {
                reason_code: reason_code.to_string(),
            });
        }
        CustomerPhoneContext::Resolved(Some(country)) => {
            object.insert("phone_country_code".to_string(), Value::String(country));
            object.remove("phoneCountryCode");
        }
        CustomerPhoneContext::Resolved(None) => {
            // Upgrade pre-country-context rows into the current explicit
            // payload contract. An international prefix is self-contained, and
            // an absent phone needs no country at all, so no guess is needed
            // or permitted in either case.
            object.insert("phone_country_code".to_string(), Value::Null);
            object.remove("phoneCountryCode");
        }
        CustomerPhoneContext::Untouched => {}
    }

    let endpoint = match synced_office_customer_id(conn, &item.record_id) {
        Some(office_id) if item.operation != "INSERT" => {
            format!("/api/pos/customers/{office_id}")
        }
        _ => resolve_customers_endpoint(item),
    };

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint,
        method: resolve_http_method(item),
        body: if resolve_http_method(item) == Method::DELETE {
            None
        } else {
            Some(body.to_string())
        },
        terminal_id: terminal_id.to_string(),
    }))
}

#[cfg(test)]
pub(crate) fn support_shift_test_request(
    conn: &Connection,
    item: &SyncQueueItem,
) -> (String, String, Value) {
    let RequestPreparation::Ready(spec) = prepare_request(conn, item).unwrap() else {
        panic!("the queued support opening should be ready");
    };
    (
        spec.endpoint,
        spec.method.to_string(),
        serde_json::from_str(spec.body.as_deref().unwrap()).unwrap(),
    )
}

fn shift_event_type(item: &SyncQueueItem, payload: &Value) -> &'static str {
    if item.operation == "INSERT" {
        return "shift_open";
    }

    let is_transfer_update = payload.get("isTransferPending").is_some()
        || payload.get("is_transfer_pending").is_some()
        || payload.get("transferredToCashierShiftId").is_some()
        || payload.get("transferred_to_cashier_shift_id").is_some();
    if is_transfer_update {
        return "shift_transfer";
    }

    "shift_close"
}

fn prepare_shift_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let (_, runtime_branch_id, _) = resolve_runtime_context(conn, payload);
    let branch_id = string_field(payload, &["branchId", "branch_id"])
        .or_else(|| {
            let trimmed = runtime_branch_id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_default();
    if branch_id.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "Shift sync request is missing branch_id context".to_string(),
        });
    }

    let shift_id = string_field(payload, &["shiftId", "shift_id"])
        .unwrap_or_else(|| item.record_id.trim().to_string());
    if shift_id.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "Shift sync request is missing shift_id".to_string(),
        });
    }

    let idempotency_key = string_field(payload, &["idempotencyKey", "idempotency_key"])
        .unwrap_or_else(|| {
            format!(
                "{}:{}",
                crate::idempotency::make_entity_key(
                    conn,
                    item.table_name.as_str(),
                    &item.record_id
                ),
                item.operation.to_ascii_lowercase()
            )
        });

    let event_type = shift_event_type(item, payload);
    let mut data = payload.clone();
    // This intent is recomputed at dispatch, never blindly replayed from the
    // queue. Financial history still syncs after close, but cannot reopen efood.
    if let Some(fields) = data.as_object_mut() {
        fields.insert(
            "efoodDayStartEligible".to_string(),
            Value::Bool(
                event_type == "shift_open"
                    && crate::shifts::efood_day_start_eligible(
                        conn,
                        &shift_id,
                        &branch_id,
                        terminal_id,
                        payload,
                    ),
            ),
        );
    }
    let body = serde_json::json!({
        "terminal_id": terminal_id,
        "branch_id": branch_id,
        "events": [{
            "event_type": event_type,
            "shift_id": shift_id,
            "idempotency_key": idempotency_key,
            "data": data,
        }],
    });

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: "/api/pos/shifts/sync".to_string(),
        method: Method::POST,
        body: Some(body.to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

/// Resolves the order reference a loyalty request should carry. The admin
/// server re-keys orders on sync ingest (server `orders.id` != POS-local id)
/// and resolves client-sent ids via `orders.id` then `orders.client_order_id`.
/// The order sync sends the local row's `client_request_id` as
/// `client_order_id` when present and the local id otherwise (see
/// `prepare_order_request`), so mirroring that pick is what keeps loyalty
/// ledger rows linked to their order. Lookup failures degrade to the payload
/// id unchanged — the admin route then stores an unlinked ledger row rather
/// than rejecting the award.
fn resolve_loyalty_order_reference(conn: &Connection, payload: &Value) -> Option<String> {
    let local_order_id = payload
        .get("order_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?;

    let client_request_id = conn
        .query_row(
            "SELECT client_request_id FROM orders WHERE id = ?1 LIMIT 1",
            params![local_order_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .unwrap_or_else(|error| {
            warn!(
                order_id = %local_order_id,
                "Loyalty order reference lookup failed; sending local order id: {error}"
            );
            None
        })
        .flatten();

    Some(
        client_request_id
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| local_order_id.to_string()),
    )
}

fn is_loyalty_order_ended_response(
    item: &SyncQueueItem,
    status: u16,
    body: Option<&Value>,
) -> bool {
    item.table_name == "loyalty_transactions"
        && status == 409
        && body.and_then(|v| v.get("success")).and_then(Value::as_bool) == Some(false)
        && match body.and_then(|v| v.get("code")).and_then(Value::as_str) {
            Some("LOYALTY_ORDER_ENDED") => true,
            // Ω11: a reservation queued before the upgrade whose checkout was
            // released meets the server's tombstone; nothing was debited
            // there, so its local debit is reversed.
            Some(code) if code == crate::commands::loyalty::LOYALTY_REDEMPTION_RELEASED => {
                !is_loyalty_release_item(item)
            }
            // Ω11: a release the server refuses for good. An order owns the
            // redemption (cancelling it returns the points), or the
            // redemption is another customer's.
            Some(code)
                if code == crate::commands::loyalty::LOYALTY_ORDER_EXISTS
                    || code == crate::commands::loyalty::LOYALTY_RELEASE_CUSTOMER_MISMATCH =>
            {
                is_loyalty_release_item(item)
            }
            _ => false,
        }
}

/// The loyalty routes' code for a store without an active programme, and the
/// earn route's code for an order its programme gives no points (retail
/// simulation, 03/12/2026).
pub(crate) const LOYALTY_PROGRAM_INACTIVE: &str = "LOYALTY_PROGRAM_INACTIVE";
pub(crate) const LOYALTY_NO_POINTS: &str = "LOYALTY_NO_POINTS";

/// The office's final answer that its programme awards nothing here: the
/// store has no active loyalty programme, or the order earns no points under
/// it. Offices before the codes answered the same 400 with these sentences.
pub(crate) fn is_loyalty_programme_refusal(status: u16, body: Option<&Value>) -> bool {
    let Some(body) = body else {
        return false;
    };
    if status != 400 || body.get("success").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    match body.get("code").and_then(Value::as_str) {
        Some(code) => code == LOYALTY_PROGRAM_INACTIVE || code == LOYALTY_NO_POINTS,
        None => matches!(
            body.get("error").and_then(Value::as_str),
            Some("Loyalty program is not active for this organization")
                | Some("Purchase amount too small to earn points")
        ),
    }
}

/// Retail simulation (02/12/2026): a store with the loyalty module and no
/// programme. The till awarded points, the office refused the award for good
/// and the row, parked `failed`, held the Z («PARITY_SYNC_PARTIAL»). Nothing
/// happened on the server, so an award (or a legacy queued redemption) the
/// office refuses this way retires like an ended order: its local credit or
/// debit is reversed and the row leaves the queue.
fn is_loyalty_programme_refusal_response(
    item: &SyncQueueItem,
    status: u16,
    body: Option<&Value>,
) -> bool {
    item.table_name == "loyalty_transactions"
        && !is_loyalty_release_item(item)
        && is_loyalty_programme_refusal(status, body)
}

/// Marker on the ledger row of a loyalty award sent once more by
/// [`recheck_failed_loyalty_refusals_limited`]: it is never sent again that way.
const LOYALTY_REFUSAL_RECHECKED: &str = "LOYALTY_REFUSAL_RECHECKED";

/// Loyalty awards parked `failed` as a bare `HTTP_400_CLIENT_ERROR` by builds
/// that dropped the office's answer: the retail simulation's refused award is
/// one, and it held the Z. Only the office can say again why it refused, so
/// each such row is sent once more (the earn route answers a repeat of the
/// same order idempotently) and the answer now retires it, or saves it when the
/// store has a programme by then. Awards only: a redemption sent again days
/// later could debit points the customer has since spent. The ledger row's marker, written in the same
/// transaction as the move, makes it once per row; the queue row's scheduling
/// metadata is audited before it moves. A manager's set-aside row stays put.
fn recheck_failed_loyalty_refusals_limited(
    conn: &Connection,
    limit: usize,
) -> Result<RetryItemsResult, String> {
    if limit == 0 {
        return Ok(RetryItemsResult { retried: 0 });
    }
    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let not_set_aside = set_aside_exclusion_sql("parity_sync_queue");
    let select_sql = format!(
        "SELECT parity_sync_queue.id, parity_sync_queue.record_id, parity_sync_queue.organization_id
           FROM parity_sync_queue
           JOIN loyalty_transactions AS ledger
             ON ledger.id = parity_sync_queue.record_id
            AND ledger.organization_id = parity_sync_queue.organization_id
          WHERE parity_sync_queue.table_name = 'loyalty_transactions'
            AND parity_sync_queue.operation = 'INSERT'
            AND parity_sync_queue.status = 'failed'
            AND parity_sync_queue.error_message = 'HTTP_400_CLIENT_ERROR'
            AND ledger.transaction_type = 'earn'
            AND ledger.sync_last_error IS NULL
            AND {generic_owner}
            AND {not_set_aside}
          ORDER BY parity_sync_queue.created_at ASC
          LIMIT ?1"
    );
    retry_transaction(conn, |conn| {
        let candidates = conn
            .prepare(&select_sql)
            .and_then(|mut statement| {
                statement
                    .query_map(params![limit as i64], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| format!("sync_queue recheck loyalty refusals select: {e}"))?;
        let mut queue_ids = Vec::new();
        for (queue_id, ledger_id, organization_id) in candidates {
            audit_transient_schedule(conn, &queue_id, "loyalty_refusal_recheck")?;
            conn.execute(
                "UPDATE loyalty_transactions SET sync_last_error = ?3
                  WHERE id = ?1 AND organization_id = ?2 AND sync_last_error IS NULL",
                params![ledger_id, organization_id, LOYALTY_REFUSAL_RECHECKED],
            )
            .map_err(|e| format!("sync_queue recheck loyalty refusals mark: {e}"))?;
            queue_ids.push(queue_id);
        }
        requeue_failed_items(
            conn,
            &queue_ids,
            "Sent refused loyalty awards once more to read the office's answer",
        )
    })
}

/// A checkout redemption's RELEASE op (Ω11, `commands::loyalty`).
fn is_loyalty_release_item(item: &SyncQueueItem) -> bool {
    item.table_name == "loyalty_transactions"
        && serde_json::from_str::<Value>(&item.data)
            .ok()
            .and_then(|payload| {
                payload
                    .get("transaction_type")
                    .and_then(Value::as_str)
                    .map(|kind| kind == "release")
            })
            .unwrap_or(false)
}

fn retire_ended_loyalty_item(conn: &Connection, item: &SyncQueueItem) -> Result<(), String> {
    crate::commands::loyalty::reverse_local_loyalty_transaction(
        conn,
        &item.organization_id,
        &item.record_id,
    )?;
    // A released checkout redemption waits `pending` for its RELEASE op.
    conn.execute(
        "UPDATE loyalty_transactions SET sync_state = 'applied'
         WHERE id = ?1 AND organization_id = ?2
           AND COALESCE(sync_last_error, '') = 'LOYALTY_LOCAL_REVERSED'",
        params![item.record_id, item.organization_id],
    )
    .map_err(|e| format!("sync_queue retire loyalty item: {e}"))?;
    mark_success(conn, &item.id, item.claim_generation)
}

/// Wave 5 Session 6: loyalty dispatcher. The admin loyalty API exposes two
/// distinct endpoints (`/api/pos/loyalty/earn` and `/api/pos/loyalty/redeem`)
/// with narrow payload shapes — a raw pass-through of the producer payload
/// would hit neither. This function mirrors the legacy `sync_loyalty_transaction`
/// at `sync.rs:13015`: inspects `transaction_type`, selects the
/// endpoint, and reshapes the body (extracts the fields admin expects;
/// flips `points` sign for redeem because the local row stores the redemption
/// as a negative delta). On top of the legacy shape it swaps the POS-local
/// `order_id` for the server-resolvable reference via
/// `resolve_loyalty_order_reference`.
///
/// Ω11 (22/10/2026): a checkout redemption is debited live and never queued.
/// A `checkout_reservation` row below is one queued before the upgrade and
/// still drains. A `release` row returns a live redemption whose checkout
/// never became an order, under the checkout key it was debited with.
fn prepare_loyalty_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    if payload.get("transaction_type").and_then(Value::as_str) == Some("release") {
        let order_id = payload
            .get("order_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let customer_id = payload
            .get("customer_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if order_id.trim().is_empty() || customer_id.trim().is_empty() {
            return Ok(RequestPreparation::Failed {
                reason: "Loyalty release is missing its checkout or customer".to_string(),
            });
        }
        return Ok(RequestPreparation::Ready(RequestSpec {
            endpoint: crate::commands::loyalty::REDEEM_RELEASE_PATH.to_string(),
            method: Method::POST,
            body: Some(
                serde_json::json!({ "order_id": order_id, "customer_id": customer_id }).to_string(),
            ),
            terminal_id: terminal_id.to_string(),
        }));
    }
    if payload.get("checkout_reservation").and_then(Value::as_bool) == Some(true) {
        let checkout_id = payload
            .get("order_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE organization_id = ?1 AND (id = ?2 OR client_request_id = ?2))",
            params![item.organization_id, checkout_id], |row| row.get(0),
        ).map_err(|e| format!("loyalty reservation parent: {e}"))?;
        if !exists {
            return Ok(RequestPreparation::WaitingForParent {
                reason: "Waiting for loyalty checkout save".into(),
            });
        }
    }
    let order_id = resolve_loyalty_order_reference(conn, payload);
    let tx_type = payload
        .get("transaction_type")
        .and_then(Value::as_str)
        .unwrap_or("earn");

    let endpoint = match tx_type {
        "earn" => "/api/pos/loyalty/earn",
        "redeem" => "/api/pos/loyalty/redeem",
        other => {
            return Ok(RequestPreparation::Failed {
                reason: format!("Unknown loyalty transaction type: {other}"),
            });
        }
    };

    let body = match tx_type {
        "earn" => {
            // Wave 4d: prefer integer `amount_cents`; fall back to legacy
            // float `amount` for any pre-cutover payload still in-flight.
            let amount_cents = payload
                .get("amount_cents")
                .and_then(Value::as_i64)
                .or_else(|| {
                    payload
                        .get("amount")
                        .and_then(Value::as_f64)
                        .map(|v| Cents::round_half_even(v).as_i64())
                })
                .unwrap_or(0);
            serde_json::json!({
                "customer_id": payload.get("customer_id").and_then(Value::as_str).unwrap_or_default(),
                "order_id": order_id,
                "amount_cents": amount_cents,
                "description": payload.get("description").and_then(Value::as_str),
                // Replay-safe fallback for order-less awards. The admin route
                // prefers its per-order key when order_id is present, so this
                // only anchors the rare order-less case to the local row.
                "idempotency_key": format!("loyalty:{}", item.record_id),
            })
        }
        "redeem" => {
            // Local row stores redemption as negative points; admin expects
            // positive. Take absolute value so server-side validation holds.
            let points = payload
                .get("points")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .abs();
            serde_json::json!({
                "customer_id": payload.get("customer_id").and_then(Value::as_str).unwrap_or_default(),
                "points": points,
                "order_id": order_id,
                "description": payload.get("description").and_then(Value::as_str),
                // Replay-safe fallback for order-less redemptions (see earn).
                "idempotency_key": format!("loyalty:{}", item.record_id),
            })
        }
        _ => unreachable!("tx_type validated above"),
    };

    // record_id is in scope if the admin ever needs to log which local
    // loyalty_transactions row this came from; the body itself does not
    // carry it because the admin dedup is on (customer_id, order_id).
    let _ = item.record_id.as_str();

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: endpoint.to_string(),
        method: Method::POST,
        body: Some(body.to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

fn prepare_customer_address_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let Some(customer_id) = extract_customer_id_from_sync_payload(item) else {
        return Ok(RequestPreparation::Failed {
            reason: "Customer address sync payload is missing customer_id".to_string(),
        });
    };
    let customer_id = synced_office_customer_id(conn, &customer_id).unwrap_or(customer_id);

    let should_create = item.operation == "INSERT"
        || (item.operation == "UPDATE" && is_local_placeholder_id(item.record_id.as_str()));
    let method = if item.operation == "DELETE" && !should_create {
        Method::DELETE
    } else if should_create {
        Method::POST
    } else {
        Method::PATCH
    };
    let endpoint = if should_create {
        format!("/api/pos/customers/{customer_id}/addresses")
    } else {
        format!(
            "/api/pos/customers/{customer_id}/addresses/{}",
            item.record_id
        )
    };

    let body = if method == Method::DELETE {
        None
    } else {
        let mut request_payload = if should_create {
            merge_customer_address_payload_for_recreate(
                conn,
                customer_id.as_str(),
                item.record_id.as_str(),
                payload,
            )
        } else {
            // Canonical PATCH is the captured mutation: omitted destination
            // fields stay omitted and explicit nulls stay clears. Hydration is
            // only for a local/legacy address that must first be materialized.
            payload.clone()
        };

        if should_create && !has_customer_address_street(&request_payload) {
            return Ok(RequestPreparation::Failed {
                reason: "Customer address recreate is missing street_address details".to_string(),
            });
        }

        if let Some(object) = request_payload.as_object_mut() {
            object.insert(
                "customer_id".to_string(),
                Value::String(customer_id.clone()),
            );
            if should_create {
                object.remove("id");
                object.remove("addressId");
                object.remove("version");
                object.remove("expected_version");
            }
        }

        Some(request_payload.to_string())
    };

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint,
        method,
        body,
        terminal_id: terminal_id.to_string(),
    }))
}

pub(crate) fn is_identified_order_edit_payload(payload: &Value) -> bool {
    string_field(payload, &["client_event_id"])
        .filter(|value| !value.trim().is_empty())
        .is_some()
        && payload
            .get("expected_version")
            .and_then(Value::as_i64)
            .is_some_and(|version| version > 0)
}

pub(crate) fn is_marked_precreate_order_edit(payload: &Value) -> bool {
    payload.get("base_before_create") == Some(&Value::Bool(true))
        && string_field(payload, &["client_event_id"]).is_some_and(|event| !event.trim().is_empty())
}

pub(crate) fn has_only_order_header_keys(payload: &Value) -> bool {
    payload.as_object().is_some_and(|object| {
        object.keys().all(|key| {
            matches!(
                key.as_str(),
                "id" | "orderId"
                    | "order_id"
                    | "remoteOrderId"
                    | "remote_order_id"
                    | "canonicalOrderId"
                    | "canonical_order_id"
                    | "supabase_id"
                    | "organization_id"
                    | "status"
                    | "expected_version"
                    | "client_event_id"
                    | "header_edit_original"
                    | "base_before_create"
                    | "customerId"
                    | "customer_id"
                    | "customerName"
                    | "customer_name"
                    | "customerPhone"
                    | "customer_phone"
                    | "customerEmail"
                    | "customer_email"
                    | "deliveryAddress"
                    | "delivery_address"
                    | "deliveryAddressId"
                    | "delivery_address_id"
                    | "deliveryCity"
                    | "delivery_city"
                    | "deliveryPostalCode"
                    | "delivery_postal_code"
                    | "deliveryFloor"
                    | "delivery_floor"
                    | "deliveryNotes"
                    | "delivery_notes"
                    | "nameOnRinger"
                    | "name_on_ringer"
                    | "deliveryLatitude"
                    | "delivery_latitude"
                    | "deliveryLongitude"
                    | "delivery_longitude"
                    | "deliveryAddressFingerprint"
                    | "delivery_address_fingerprint"
                    | "deliveryZoneId"
                    | "delivery_zone_id"
            )
        })
    })
}

/// Money still waits for every order write except a parked, identified
/// customer/delivery correction. the shop's refused correction held cash and
/// the Z for hours on 17/11/2026 even though it could no longer be sent.
pub(crate) fn order_write_holds_payment(conn: &Connection, order_id: &str) -> Result<bool, String> {
    let protected: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1
             AND lower(trim(COALESCE(order_context,'')))='repair_settlement')
         OR EXISTS(SELECT 1 FROM sync_queue WHERE entity_type='order' AND entity_id=?1
             AND status IN ('pending','in_progress','queued_remote','deferred','failed')
             AND NOT (lower(operation)='update' AND CASE WHEN json_valid(payload) THEN COALESCE(json_extract(payload,'$.status'),'')='cancelled' ELSE 0 END))",
            [order_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if protected {
        return Ok(true);
    }
    let mut statement = conn
        .prepare(
            "SELECT q.operation,q.data,q.status,COALESCE(q.error_message,''),q.module_type,
                EXISTS(SELECT 1 FROM parity_sync_set_aside s WHERE s.queue_id=q.id)
         FROM parity_sync_queue q WHERE q.table_name='orders' AND q.record_id=?1
           AND COALESCE(q.module_type,'')<>'repairs'
           AND q.status IN ('pending','processing','failed','conflict')",
        )
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([order_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (operation, data, status, error, module, set_aside) = row.map_err(|e| e.to_string())?;
        let payload: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        // Its payment and adjustment must reach the server before the cancellation.
        if operation == "UPDATE" && order_change_status(&payload).as_deref() == Some("cancelled") {
            continue;
        }
        let parked = set_aside
            || status == "conflict"
            || (status == "failed"
                && is_refused_for_good(&error, module.as_deref().unwrap_or_default()));
        if !(operation == "UPDATE"
            && parked
            && (is_identified_order_edit_payload(&payload)
                || is_marked_precreate_order_edit(&payload))
            && has_only_order_header_keys(&payload))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn is_status_only_order_update_payload(payload: &Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };

    if object.is_empty() {
        return false;
    }

    object.keys().all(|key| {
        matches!(
            key.as_str(),
            "orderId"
                | "order_id"
                | "id"
                | "status"
                | "estimatedTime"
                | "estimated_time"
                | "cancellationReason"
                | "cancellation_reason"
                | "reason"
                | "cancelledAt"
                | "cancelled_at"
                | "remoteOrderId"
                | "remote_order_id"
                | "canonicalOrderId"
                | "canonical_order_id"
                | "supabase_id"
                | "organization_id"
                | "syncRecoveryReason"
        )
    })
}

pub(crate) const ORDER_STATUS_WAITING_FOR_EDIT: &str =
    "Waiting for queued order edit before status sync";
const ORDER_EDIT_BASE_UNAVAILABLE: &str = "ORDER_EDIT_BASE_UNAVAILABLE";

/// Ordinary till status writes follow its sendable edits. Provider decisions
/// keep their existing immediate accept/decline/ready behavior.
pub(crate) fn order_status_waits_for_queued_edit(
    conn: &Connection,
    order_id: &str,
) -> Result<bool, String> {
    let order: Option<(String,String)> = conn.query_row(
        "SELECT id,lower(trim(COALESCE(plugin,''))) FROM orders WHERE id=?1 OR supabase_id=?1 LIMIT 1",
        [order_id],|row|Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(|e|e.to_string())?;
    let Some((local, plugin)) = order else {
        return Ok(false);
    };
    if !matches!(plugin.as_str(), "" | "pos") {
        return Ok(false);
    }
    let mut statement = conn.prepare(
        "SELECT data FROM parity_sync_queue q WHERE table_name='orders' AND operation='UPDATE'
         AND record_id=?1 AND status IN ('pending','processing') AND COALESCE(module_type,'')<>'repairs'
         AND NOT EXISTS(SELECT 1 FROM parity_sync_set_aside s WHERE s.queue_id=q.id)",
    ).map_err(|e|e.to_string())?;
    let rows = statement
        .query_map([local], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    for row in rows {
        let data = row.map_err(|e| e.to_string())?;
        let payload: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        if is_identified_order_edit_payload(&payload) || is_marked_precreate_order_edit(&payload) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn superseded_synced_order_status_update_reason(
    conn: &Connection,
    record_id: &str,
    operation: &str,
    payload: &Value,
) -> Result<Option<String>, String> {
    if operation != "UPDATE" || !is_status_only_order_update_payload(payload) {
        return Ok(None);
    }

    let Some((queued_status, local_status)) =
        superseding_synced_local_order_statuses(conn, record_id, operation, payload)?
    else {
        return Ok(None);
    };

    Ok(Some(format!(
        "{SUPERSEDED_ORDER_UPDATE_REASON}: queued {queued_status}, local {local_status}"
    )))
}

fn superseding_synced_local_order_statuses(
    conn: &Connection,
    record_id: &str,
    operation: &str,
    payload: &Value,
) -> Result<Option<(String, String)>, String> {
    if operation != "UPDATE" {
        return Ok(None);
    }

    let Some(queued_status) = string_field(payload, &["status"])
        .map(|status| normalize_status_for_storage(&status))
        .filter(|status| !status.is_empty())
    else {
        return Ok(None);
    };

    let local_row: Option<(String, String)> = conn
        .query_row(
            "SELECT COALESCE(status, ''), COALESCE(sync_status, '')
             FROM orders
             WHERE id = ?1",
            params![record_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("sync_queue superseded order update lookup: {e}"))?;

    let Some((local_status_raw, local_sync_status_raw)) = local_row else {
        return Ok(None);
    };

    let local_status = normalize_status_for_storage(&local_status_raw);
    if local_status.is_empty() || local_status == queued_status {
        return Ok(None);
    }

    let local_sync_status = local_sync_status_raw.trim().to_ascii_lowercase();
    if !matches!(local_sync_status.as_str(), "synced" | "applied") {
        return Ok(None);
    }

    if !can_transition_locally(&queued_status, &local_status) {
        return Ok(None);
    }

    Ok(Some((queued_status, local_status)))
}

pub(crate) fn order_change_status(payload: &Value) -> Option<String> {
    // Older clients also froze the current status in header and money snapshots.
    let status = string_field(payload, &["status"])?;
    let assignment = payload["driverId"].is_string()
        && payload["driverReassigned"] != true
        && status == "delivered";
    let pickup = payload["orderType"] == "pickup"
        && payload.get("driverId") == Some(&Value::Null)
        && status == "ready";
    if is_status_only_order_update_payload(payload)
        || payload["resetToActive"] == true
        || payload["reset_to_active"] == true
        || ((assignment || pickup) && !is_identified_order_edit_payload(payload))
    {
        return Some(normalize_status_for_storage(&status));
    }
    None
}

pub(crate) fn cancellation_waits_for_adjustment(
    conn: &Connection,
    id: &str,
) -> Result<bool, String> {
    conn.query_row("WITH parent AS (SELECT id,supabase_id FROM orders WHERE id=?1 OR supabase_id=?1)
        SELECT EXISTS(
            SELECT 1 FROM parity_sync_queue q LEFT JOIN payment_adjustments a ON a.id=q.record_id
            JOIN parent p ON COALESCE(a.order_id,CASE WHEN json_valid(q.data) THEN COALESCE(json_extract(q.data,'$.orderId'),json_extract(q.data,'$.order_id')) END) IN (p.id,p.supabase_id)
            WHERE q.table_name='payment_adjustments' AND q.status IN ('pending','processing','failed','conflict')
        ) OR EXISTS(
            SELECT 1 FROM sync_queue q LEFT JOIN payment_adjustments a ON a.id=q.entity_id
            JOIN parent p ON COALESCE(a.order_id,CASE WHEN json_valid(q.payload) THEN COALESCE(json_extract(q.payload,'$.orderId'),json_extract(q.payload,'$.order_id')) END) IN (p.id,p.supabase_id)
            WHERE q.entity_type='payment_adjustment' AND q.status IN ('pending','in_progress','queued_remote','deferred','failed')
        )",[id],|r|r.get(0)).map_err(|e|format!("read cancellation dependencies: {e}"))
}

pub(crate) fn adopt_ignored_order_status(
    conn: &Connection,
    local_id: &str,
    sent_status: &str,
    response: &Value,
) -> Result<(), String> {
    let answer = response.get("data").unwrap_or(response);
    if answer["status_replay_ignored"] != true {
        return Ok(());
    }
    let Some(status) = string_field(answer, &["status"]) else {
        return Ok(());
    };
    // A reset or another transition may have committed while the PATCH was in flight.
    let current: Option<String> = conn
        .query_row(
            "SELECT status FROM orders WHERE id=?1 AND (supabase_id=?2 OR ?2 IS NULL)",
            params![local_id, answer["id"].as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some(current) = current else {
        return Ok(());
    };
    if normalize_status_for_storage(&current) == sent_status {
        conn.execute(
            "UPDATE orders SET status=?1,remote_version=0 WHERE id=?2",
            params![normalize_status_for_storage(&status), local_id],
        )
        .map_err(|e| e.to_string())?;
    }
    // Pending writes can make a pull skip the order even after the cursor moved.
    if let Some(updated) = answer["updated_at"]
        .as_str()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
    {
        let before = (updated.with_timezone(&Utc) - ChronoDuration::milliseconds(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        crate::db::set_setting(conn, "sync", &format!("order_refresh:{local_id}"), &before)?;
        let since = crate::db::get_setting(conn, "sync", "orders_since")
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok());
        if since.is_some_and(|since| updated <= since) {
            crate::db::set_setting(conn, "sync", "orders_page_cursor", "null")?;
            crate::db::set_setting(conn, "sync", "orders_since", &before)?;
        }
    }
    Ok(())
}

fn next_queued_cancellation_status(
    conn: &Connection,
    item: &SyncQueueItem,
    queued_status: &str,
) -> Result<Option<String>, String> {
    let generic_owner = semantic_generic_nonfinancial_owner_predicate("parity_sync_queue");
    let sql = format!(
        "SELECT data
         FROM parity_sync_queue
         WHERE table_name = 'orders'
           AND record_id = ?1
           AND operation = 'UPDATE'
           AND status IN ('pending', 'processing')
           AND {generic_owner}
           AND (
                created_at > ?2
                OR (created_at = ?2 AND id > ?3)
           )
         ORDER BY created_at ASC, id ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue newer order cancellation prepare: {e}"))?;
    let rows = stmt
        .query_map(
            params![
                item.record_id.as_str(),
                item.created_at.as_str(),
                item.id.as_str()
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(|e| format!("sync_queue newer order cancellation query: {e}"))?;

    for row in rows {
        let data = row.map_err(|e| format!("sync_queue newer order cancellation row: {e}"))?;
        let Ok(payload) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(status) = order_change_status(&payload)
            .filter(|status| status == "cancelled" && status != queued_status)
        else {
            continue;
        };
        // Cancellation is forward-reachable from every active status accepted
        // here. Do not collapse reactivation/reset-to-pending rows: those carry
        // distinct remote side effects and must replay in FIFO order.
        if can_transition_locally(queued_status, &status) {
            return Ok(Some(status));
        }
    }

    Ok(None)
}

fn prepare_order_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    if item.operation == "INSERT" {
        let repaired = queued_reward_discount(payload);
        if let Some(data) = &repaired {
            conn.execute(
                "UPDATE parity_sync_queue SET data=?1 WHERE id=?2 AND organization_id=?3
                 AND data=?4 AND status IN ('pending','processing')",
                params![data.to_string(), item.id, item.organization_id, item.data],
            )
            .map_err(|e| format!("repair pending sale discount: {e}"))?;
        }
        let mut body = match build_order_insert_body(
            conn,
            item.record_id.as_str(),
            repaired.as_ref().unwrap_or(payload),
        ) {
            Ok(body) => body,
            Err(reason) => return Ok(RequestPreparation::Failed { reason }),
        };

        if body.get("created_at").is_none() {
            if let Some(at) = parse_queue_timestamp(&item.created_at) {
                body["created_at"] =
                    Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            }
        }
        return Ok(RequestPreparation::Ready(RequestSpec {
            endpoint: "/api/pos/orders".to_string(),
            method: Method::POST,
            body: Some(body.to_string()),
            terminal_id: terminal_id.to_string(),
        }));
    }

    let local_order_remote_id: Option<Option<String>> = conn
        .query_row(
            "SELECT NULLIF(TRIM(COALESCE(supabase_id, '')), '')
             FROM orders
             WHERE id = ?1",
            params![item.record_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("sync_queue prepare_order_request remote id: {e}"))?;
    let local_order_missing = local_order_remote_id.is_none();
    let local_remote_id = local_order_remote_id.flatten();
    let remote_id = local_remote_id.or_else(|| {
        string_field(
            payload,
            &[
                "remote_order_id",
                "remoteOrderId",
                "canonical_order_id",
                "canonicalOrderId",
                "supabase_id",
            ],
        )
    });

    let Some(remote_id) = remote_id else {
        if local_order_missing {
            return Ok(RequestPreparation::Failed {
                reason: STALE_ORDER_UPDATE_PARENT_WAIT_REASON.to_string(),
            });
        }
        let reason = "Waiting for parent order sync".to_string();
        // Offline-week audit #14: the order's own create is still queued
        // here (offline, or in its backoff), so its update waits for it
        // without spending its budget. Each wait used to cost an attempt:
        // 50 made the update a conflict in about four minutes offline, and
        // 1,000 conflicts stop every write. The create's own row stays the
        // visible one in Sync health. With no create in flight the deferral
        // stays budgeted, so an order that can never sync still surfaces.
        if order_create_in_flight(conn, item.record_id.as_str()) {
            return Ok(RequestPreparation::WaitingForOrderCreate {
                reason,
                local_order_id: item.record_id.clone(),
            });
        }
        return Ok(RequestPreparation::Deferred { reason });
    };

    let awaiting_create_base = payload.get("base_before_create") == Some(&Value::Bool(true))
        && !is_identified_order_edit_payload(payload);
    if awaiting_create_base {
        // The server id is already known, so no future create acknowledgement
        // is promised. Keep the correction for review instead of holding its
        // payment and statuses forever (field incident).
        return Ok(RequestPreparation::Failed {
            reason: ORDER_EDIT_BASE_UNAVAILABLE.into(),
        });
    }

    if is_status_only_order_update_payload(payload)
        && order_status_waits_for_queued_edit(conn, &item.record_id)?
    {
        return Ok(RequestPreparation::WaitingForParent {
            reason: ORDER_STATUS_WAITING_FOR_EDIT.into(),
        });
    }

    if let Some(reason) = superseded_synced_order_status_update_reason(
        conn,
        item.record_id.as_str(),
        &item.operation,
        payload,
    )? {
        return Ok(RequestPreparation::Consumed { reason });
    }

    fn payload_has_any(payload: &Value, keys: &[&str]) -> bool {
        keys.iter().any(|key| payload.get(*key).is_some())
    }

    let payload_requests_order_hydration = payload_has_any(
        payload,
        &[
            "items",
            "totalAmount",
            "total_amount",
            "totalAmountCents",
            "total_amount_cents",
            "subtotal",
            "subtotalCents",
            "subtotal_cents",
            "discountAmount",
            "discount_amount",
            "discountAmountCents",
            "discount_amount_cents",
            "discountPercentage",
            "discount_percentage",
            "taxAmount",
            "tax_amount",
            "taxAmountCents",
            "tax_amount_cents",
            "deliveryFee",
            "delivery_fee",
            "deliveryFeeCents",
            "delivery_fee_cents",
            "tipAmount",
            "tip_amount",
            "tipAmountCents",
            "tip_amount_cents",
            "paymentStatus",
            "payment_status",
            "paymentMethod",
            "payment_method",
            "customerId",
            "customer_id",
            "customerName",
            "customer_name",
            "customerPhone",
            "customer_phone",
            "customerEmail",
            "customer_email",
            "deliveryAddress",
            "delivery_address",
            "deliveryAddressId",
            "delivery_address_id",
            "deliveryCity",
            "delivery_city",
            "deliveryPostalCode",
            "delivery_postal_code",
            "deliveryFloor",
            "delivery_floor",
            "deliveryLatitude",
            "delivery_latitude",
            "deliveryLongitude",
            "delivery_longitude",
            "deliveryAddressFingerprint",
            "delivery_address_fingerprint",
            "deliveryZoneId",
            "delivery_zone_id",
            "nameOnRinger",
            "name_on_ringer",
            "tableNumber",
            "table_number",
            "tableId",
            "table_id",
            "tableSessionId",
            "table_session_id",
            "guestCount",
            "guest_count",
        ],
    );

    // Atomic edits are identified requests, not hints to hydrate from the latest
    // local order. Changing any input on replay changes the server request hash.
    let identified_edit = is_identified_order_edit_payload(payload);
    let legacy_items =
        !identified_edit && payload.get("items").is_some_and(|items| !items.is_null());
    if legacy_items {
        if let Some(saved) = crate::db::get_setting(conn, "order_edit_replay", &item.id) {
            let frozen: Value = serde_json::from_str(&saved).map_err(|e| e.to_string())?;
            if frozen["id"] != remote_id {
                return Ok(RequestPreparation::Failed {
                    reason: ORDER_EDIT_BASE_UNAVAILABLE.into(),
                });
            }
            return Ok(RequestPreparation::Ready(RequestSpec {
                endpoint: "/api/pos/orders".into(),
                method: Method::PATCH,
                body: Some(saved),
                terminal_id: terminal_id.into(),
            }));
        }
    }
    let explicit_edit_notes = identified_edit
        && payload.get("notes").is_some()
        && payload.get("special_instructions").is_some();
    let local_order_fallback = if payload_requests_order_hydration && !identified_edit {
        load_local_order_insert_fallback(conn, item.record_id.as_str())?
    } else {
        None
    };
    let mut sources = Vec::new();
    if let Some(local_order_fallback) = local_order_fallback.as_ref() {
        sources.push(local_order_fallback);
    }
    sources.push(payload);
    if legacy_items {
        sources.reverse();
    }

    let mut body = Map::new();
    body.insert("id".to_string(), Value::String(remote_id));
    if let Some(status) = order_change_status(payload) {
        if status == "cancelled" && cancellation_waits_for_adjustment(conn, &item.record_id)? {
            return Ok(RequestPreparation::WaitingForParent {
                reason: "Waiting for order refund or void".into(),
            });
        }
        // A newer cancellation has its own row, including its reason and actor.
        if next_queued_cancellation_status(conn, item, &status)?.is_none() {
            copy_payload_field(
                &mut body,
                payload,
                &["cancellation_reason", "cancellationReason", "reason"],
                "cancellation_reason",
                true,
            );
            copy_payload_field(
                &mut body,
                payload,
                &["cancelled_at", "cancelledAt"],
                "cancelled_at",
                true,
            );
            body.insert("status".to_string(), Value::String(status));
        }
    }
    if identified_edit {
        body.insert(
            "client_event_id".to_string(),
            payload["client_event_id"].clone(),
        );
        body.insert(
            "expected_version".to_string(),
            payload["expected_version"].clone(),
        );
        if let Some(settlement) = payload.get("settlement_context") {
            body.insert("settlement_context".to_string(), settlement.clone());
        }
    }

    fn copy_payload_field(
        body: &mut Map<String, Value>,
        payload: &Value,
        sources: &[&str],
        target: &str,
        include_null: bool,
    ) {
        for source_key in sources {
            if let Some(value) = payload.get(*source_key) {
                if include_null || !value.is_null() {
                    body.insert(target.to_string(), value.clone());
                }
                return;
            }
        }
    }

    fn copy_source_field(
        body: &mut Map<String, Value>,
        sources: &[&Value],
        source_keys: &[&str],
        target: &str,
        include_null: bool,
    ) {
        for source in sources {
            for source_key in source_keys {
                if let Some(value) = source.get(*source_key) {
                    if include_null || !value.is_null() {
                        body.insert(target.to_string(), value.clone());
                    }
                    return;
                }
            }
        }
    }

    fn copy_financial_source_field(
        body: &mut Map<String, Value>,
        sources: &[&Value],
        source_keys: &[&str],
        target: &str,
    ) {
        let mut zero_value: Option<Value> = None;
        for source in sources {
            for source_key in source_keys {
                let Some(value) = source.get(*source_key) else {
                    continue;
                };
                if value.is_null() {
                    continue;
                }
                let is_zero = value.as_f64().map(|number| number == 0.0).unwrap_or(false);
                if is_zero {
                    zero_value.get_or_insert_with(|| value.clone());
                    continue;
                }
                body.insert(target.to_string(), value.clone());
                return;
            }
        }
        if let Some(value) = zero_value {
            body.insert(target.to_string(), value);
        }
    }

    copy_source_field(
        &mut body,
        &sources,
        &["estimatedTime", "estimated_time"],
        "estimated_time",
        false,
    );
    if explicit_edit_notes {
        body.insert("notes".into(), payload["notes"].clone());
        body.insert(
            "special_instructions".into(),
            payload["special_instructions"].clone(),
        );
    } else {
        copy_source_field(
            &mut body,
            &sources,
            &[
                "notes",
                "reason",
                "orderNotes",
                "order_notes",
                "special_instructions",
            ],
            "notes",
            true,
        );
    }
    copy_source_field(
        &mut body,
        &sources,
        &["orderType", "order_type"],
        "order_type",
        false,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["customerId", "customer_id"],
        "customer_id",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["customerName", "customer_name"],
        "customer_name",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["customerPhone", "customer_phone"],
        "customer_phone",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["customerEmail", "customer_email"],
        "customer_email",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryAddress", "delivery_address"],
        "delivery_address",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryAddressId", "delivery_address_id"],
        "delivery_address_id",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryCity", "delivery_city"],
        "delivery_city",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryPostalCode", "delivery_postal_code"],
        "delivery_postal_code",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryFloor", "delivery_floor"],
        "delivery_floor",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryNotes", "delivery_notes"],
        "delivery_notes",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryLatitude", "delivery_latitude"],
        "delivery_latitude",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryLongitude", "delivery_longitude"],
        "delivery_longitude",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryAddressFingerprint", "delivery_address_fingerprint"],
        "delivery_address_fingerprint",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["deliveryZoneId", "delivery_zone_id"],
        "delivery_zone_id",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["nameOnRinger", "name_on_ringer"],
        "name_on_ringer",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["tableNumber", "table_number"],
        "table_number",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["tableId", "table_id"],
        "table_id",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["tableSessionId", "table_session_id"],
        "table_session_id",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["guestCount", "guest_count"],
        "guest_count",
        true,
    );
    copy_source_field(
        &mut body,
        &sources,
        &["fiscalReceiptNumber", "fiscal_receipt_number"],
        "fiscal_receipt_number",
        false,
    );
    // Driver ids stored in local delivery rows are staff ids bound to the
    // driver's local shift lifecycle. Replaying a non-null id on a status
    // PATCH after checkout can make admin reject the whole order update as
    // "Invalid driver". RESET is different: explicit nulls are safe and
    // required so the remote order is unassigned too.
    let is_reset_to_active = payload
        .get("resetToActive")
        .or_else(|| payload.get("reset_to_active"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_reset_to_active {
        body.insert("driver_id".to_string(), Value::Null);
        body.insert("driver_name".to_string(), Value::Null);
    } else {
        copy_payload_field(
            &mut body,
            payload,
            &["driverName", "driver_name"],
            "driver_name",
            false,
        );
        // A driver change (`commands::orders::order_change_driver`) names the
        // driver who carried the order, so the server's order follows its
        // earning. It goes with the driver's name on a delivered order: the
        // server keeps the update and ignores only an id it cannot verify
        // (`isRecoverableStaleDriverReplay`), so a replay after checkout
        // never refuses the whole update.
        let driver_changed = payload
            .get("driverReassigned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if driver_changed
            && body.contains_key("driver_name")
            && conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1
                AND status IN ('delivered','completed','out_for_delivery'))",
                    [&item.record_id],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?
        {
            copy_payload_field(
                &mut body,
                payload,
                &["driverId", "driver_id"],
                "driver_id",
                false,
            );
        }
    }
    for (camel, snake) in [
        ("totalAmount", "total_amount"),
        ("subtotal", "subtotal"),
        ("discountAmount", "discount_amount"),
        ("discountPercentage", "discount_percentage"),
        ("taxAmount", "tax_amount"),
        ("deliveryFee", "delivery_fee"),
        ("tipAmount", "tip_amount"),
    ] {
        if legacy_items {
            copy_source_field(&mut body, &sources, &[camel, snake], snake, false);
        } else {
            copy_financial_source_field(&mut body, &sources, &[camel, snake], snake);
        }
    }
    copy_payload_field(
        &mut body,
        payload,
        &["paymentStatus", "payment_status"],
        "payment_status",
        false,
    );
    if !body.contains_key("payment_status") {
        // A write that does not name a payment status (items, customer,
        // delivery fields) carries the local one only when it records money
        // the ledger holds. Pushing the local default `pending` overwrote a
        // ledger-backed `paid` on 29/09/2026; the server may know better.
        copy_source_field(
            &mut body,
            &sources,
            &["paymentStatus", "payment_status"],
            "payment_status",
            false,
        );
        let records_money = body
            .get("payment_status")
            .and_then(Value::as_str)
            .map(|status| {
                matches!(
                    status.trim().to_ascii_lowercase().as_str(),
                    "paid" | "completed" | "partially_paid" | "refunded"
                )
            })
            .unwrap_or(false);
        if !records_money {
            body.remove("payment_status");
        }
    }
    if identified_edit {
        // The atomic server editor derives this from its ledger. Always omit the
        // claim: consulting the changing local ledger would mutate a replay.
        body.remove("payment_status");
    } else {
        settle_order_update_payment_claim(conn, item.record_id.as_str(), &mut body);
    }
    for source in &sources {
        if let Some(value) = source
            .get("paymentMethod")
            .or_else(|| source.get("payment_method"))
        {
            if let Some(payment_method) =
                normalize_payment_method_for_update(string_from_value(value).as_deref())
            {
                body.insert("payment_method".to_string(), Value::String(payment_method));
            }
            break;
        }
    }
    for (camel, snake) in [
        ("totalAmountCents", "total_amount_cents"),
        ("subtotalCents", "subtotal_cents"),
        ("discountAmountCents", "discount_amount_cents"),
        ("taxAmountCents", "tax_amount_cents"),
        ("deliveryFeeCents", "delivery_fee_cents"),
        ("tipAmountCents", "tip_amount_cents"),
        ("couponDiscountAmountCents", "coupon_discount_amount_cents"),
        ("manualDiscountValueCents", "manual_discount_value_cents"),
    ] {
        if legacy_items {
            // A saved decimal and its cents must come from the same edit.
            let decimal = snake.trim_end_matches("_cents");
            let camel_decimal = camel.trim_end_matches("Cents");
            if let Some(cents) = payload
                .get(camel)
                .or_else(|| payload.get(snake))
                .and_then(Value::as_i64)
            {
                body.insert(snake.into(), Value::from(cents));
                if !payload_has_any(payload, &[decimal, camel_decimal]) {
                    body.insert(decimal.into(), Value::from(Cents::new(cents).to_f64_dp2()));
                }
            } else if let Some(amount) = payload
                .get(camel_decimal)
                .or_else(|| payload.get(decimal))
                .and_then(number_from_value)
            {
                body.insert(
                    snake.into(),
                    Value::from(Cents::round_half_even(amount).as_i64()),
                );
            } else {
                copy_source_field(&mut body, &sources, &[camel, snake], snake, false);
            }
        } else {
            copy_financial_source_field(&mut body, &sources, &[camel, snake], snake);
        }
    }
    if identified_edit {
        for (camel, snake) in [
            ("taxRate", "tax_rate"),
            ("serviceFee", "service_fee"),
            ("serviceFeeCents", "service_fee_cents"),
            ("manualDiscountMode", "manual_discount_mode"),
            ("manualDiscountValue", "manual_discount_value"),
            ("couponId", "coupon_id"),
            ("couponCode", "coupon_code"),
            ("couponDiscountAmount", "coupon_discount_amount"),
        ] {
            copy_payload_field(&mut body, payload, &[camel, snake], snake, true);
        }
    }
    if let Some(items) = payload.get("items") {
        if !items.is_null() {
            let order_discount_amount = body
                .get("discount_amount")
                .and_then(number_from_value)
                .or_else(|| {
                    body.get("discount_amount_cents")
                        .and_then(number_from_value)
                        .map(|cents| cents / 100.0)
                });
            let order_subtotal = body
                .get("subtotal")
                .and_then(number_from_value)
                .or_else(|| {
                    body.get("subtotal_cents")
                        .and_then(number_from_value)
                        .map(|cents| cents / 100.0)
                });
            if identified_edit {
                // The shared normalizer retains the sold quantity, vertical
                // identities and fiscal fields. The atomic editor also needs
                // the canonical order-item UUID and original category details.
                let originals = parse_json_array(items);
                let mut normalized = normalize_order_insert_items(items);
                if normalized.is_empty() {
                    return Ok(RequestPreparation::Failed {
                        reason: "Identified order edit is missing its complete item snapshot"
                            .to_string(),
                    });
                }
                for (line, original) in normalized.iter_mut().zip(originals.iter()) {
                    let Some(line) = line.as_object_mut() else {
                        continue;
                    };
                    if let Some(id) = [
                        "source_order_item_id",
                        "sourceOrderItemId",
                        "order_item_id",
                        "orderItemId",
                        "original_order_item_id",
                        "originalOrderItemId",
                        "id",
                    ]
                    .iter()
                    .find_map(|key| {
                        string_field(original, &[*key]).filter(|id| Uuid::parse_str(id).is_ok())
                    }) {
                        line.insert("id".to_string(), Value::String(id));
                    }
                    for key in ["category_id", "category_name"] {
                        if let Some(value) = original.get(key) {
                            line.insert(key.to_string(), value.clone());
                        }
                    }
                }
                body.insert("items".to_string(), Value::Array(normalized));
            } else if let Some(normalized_items) = normalize_order_update_items_for_request(
                items,
                order_discount_amount,
                order_subtotal,
            ) {
                body.insert("items".to_string(), normalized_items);
            }
        }
    }
    if !explicit_edit_notes {
        copy_source_field(
            &mut body,
            &sources,
            &["orderNotes", "order_notes", "special_instructions"],
            "order_notes",
            true,
        );
    }

    let body = Value::Object(body).to_string();
    if legacy_items && item.status == "processing" {
        // The server derives the legacy event identity from this complete request.
        crate::db::set_setting(conn, "order_edit_replay", &item.id, &body)?;
    }
    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: "/api/pos/orders".to_string(),
        method: Method::PATCH,
        body: Some(body),
        terminal_id: terminal_id.to_string(),
    }))
}

/// Forward receipt-owned provenance; replay never chooses a new collector.
fn merge_recorded_payment_metadata(payload: &Value, trace: Value) -> Value {
    let original = payload.get("metadata").cloned().unwrap_or(Value::Null);
    let original = match original {
        Value::String(raw) => serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
        value => value,
    };
    let mut metadata = original.as_object().cloned().unwrap_or_default();
    if let Some(trace) = trace.as_object() {
        for (key, value) in trace {
            if value.is_null() {
                metadata.entry(key.clone()).or_insert(Value::Null);
            } else {
                metadata.insert(key.clone(), value.clone());
            }
        }
    }
    for (field, aliases) in [
        ("staff_id", ["staff_id", "staffId"]),
        ("staff_shift_id", ["staff_shift_id", "staffShiftId"]),
        ("collected_by", ["collected_by", "collectedBy"]),
    ] {
        if aliases.iter().any(|alias| {
            metadata
                .get(*alias)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        }) {
            continue;
        }
        if let Some(value) = aliases.iter().find_map(|alias| {
            payload
                .get(*alias)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        }) {
            metadata.insert(field.into(), Value::String(value.into()));
        }
    }
    if payload.get("tip_recipient_role").and_then(Value::as_str) == Some("waiter") {
        if let (Some(staff), Some(shift)) = (
            payload
                .get("tip_recipient_staff_id")
                .and_then(Value::as_str),
            payload
                .get("tip_recipient_staff_shift_id")
                .and_then(Value::as_str),
        ) {
            metadata.insert("tip_recipient_role".into(), Value::String("waiter".into()));
            metadata.insert("tip_recipient_staff_id".into(), Value::String(staff.into()));
            metadata.insert(
                "tip_recipient_staff_shift_id".into(),
                Value::String(shift.into()),
            );
        }
    }
    Value::Object(metadata)
}

/// Offline week Ω13 (22/10/2026): when the money moved at this till. A
/// payment or refund sent days later carried no time of its own, so the
/// admin dated it by its arrival (`created_at` is server time). Every
/// payment and adjustment body now carries `clientOccurredAt`: the local
/// row's `created_at` (else its payload's, else the queue row's), RFC 3339
/// in UTC. The server stores it clamped (never later than its own now) and
/// keeps `created_at` as server time.
/// Salon simulation #77 (29/11/2026): a tip the cashier gave to a stylist («Υπάλληλος») is recorded on the
/// till (`order_payments.tip_recipient_role = 'staff'`) but this request carried no recipient, so the server's
/// payment row, the other devices and the admin never knew whose tip it was. The stylist recipient travels
/// with the payment now, from the queued body or else from the recorded payment. Only `staff`: cashier,
/// driver and waiter receipts keep the bodies they had (their recipients are settled by their own flows).
fn attach_stylist_tip_recipient(
    conn: &Connection,
    payment_id: &str,
    payload: &Value,
    body: &mut Value,
) {
    let recorded: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT tip_recipient_role, tip_recipient_staff_id, tip_recipient_staff_shift_id
             FROM order_payments WHERE id = ?1",
            params![payment_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    let pick = |keys: &[&str], recorded: Option<String>| {
        string_field(payload, keys).or_else(|| {
            recorded
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
    };
    let (recorded_role, recorded_staff, recorded_shift) = recorded.unwrap_or((None, None, None));
    let role = pick(&["tip_recipient_role", "tipRecipientRole"], recorded_role);
    if role.as_deref() != Some("staff") {
        return;
    }
    let Some(staff) = pick(
        &["tip_recipient_staff_id", "tipRecipientStaffId"],
        recorded_staff,
    ) else {
        return;
    };
    body["metadata"]["tip_recipient_role"] = Value::String("staff".into());
    body["metadata"]["tip_recipient_staff_id"] = Value::String(staff);
    if let Some(shift) = pick(
        &["tip_recipient_staff_shift_id", "tipRecipientStaffShiftId"],
        recorded_shift,
    ) {
        body["metadata"]["tip_recipient_staff_shift_id"] = Value::String(shift);
    }
}

fn client_occurred_at(
    conn: &Connection,
    local_table: &str,
    record_id: &str,
    payload: &Value,
    item: &SyncQueueItem,
) -> Option<String> {
    let local_created_at: Option<String> = match local_table {
        "order_payments" => conn
            .query_row(
                "SELECT created_at FROM order_payments WHERE id = ?1",
                params![record_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten(),
        "payment_adjustments" => conn
            .query_row(
                "SELECT created_at FROM payment_adjustments WHERE id = ?1",
                params![record_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten(),
        _ => None,
    };
    local_created_at
        .as_deref()
        .and_then(parse_queue_timestamp)
        .or_else(|| {
            string_field(payload, &["createdAt", "created_at"])
                .as_deref()
                .and_then(parse_queue_timestamp)
        })
        .or_else(|| parse_queue_timestamp(&item.created_at))
        .map(|occurred_at| occurred_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// Collector annotations are disposable at reset and never count as unsent money.
/// Capture only the original receipt fields, outside both financial queues.
pub(crate) fn queue_delivery_cash(conn: &Connection, id: &str, previous: Value) {
    let result = conn.execute(
        "INSERT INTO local_settings(setting_category,setting_key,setting_value)
         SELECT 'local','delivery_cash_custody:'||p.id,json_object(
            'organization',COALESCE(NULLIF(o.organization_id,''),NULLIF(q.organization_id,''),active.organization_id),
            'branch',o.branch_id,'terminal',COALESCE(NULLIF(active.terminal_id,''),o.terminal_id),
            'order',o.id,'generation',lower(hex(randomblob(16))),
            'body',json_object(
                'order_id',o.supabase_id,
                'payment_id',CASE WHEN p.sync_state='applied' AND p.sync_status='synced'
                    AND NULLIF(TRIM(o.supabase_id),'') IS NOT NULL THEN NULLIF(TRIM(p.remote_payment_id),'') END,
                'payment_method',p.method,'currency',p.currency,
                'amount_cents',COALESCE(p.amount_cents,CAST(ROUND(p.amount*100) AS INTEGER)),
                'tip_amount_cents',COALESCE(p.tip_amount_cents,CAST(ROUND(p.tip_amount*100) AS INTEGER),0),
                'idempotency_key',CASE WHEN p.idempotency_key GLOB 'edit:*:payment:[0-9]*'
                    THEN p.idempotency_key ELSE 'payment:'||p.id END,
                'metadata',json_object(
                    'staff_id',p.staff_id,'staff_shift_id',p.staff_shift_id,
                    'collected_by',CASE WHEN s.role_type='driver' THEN 'driver_shift' ELSE 'cashier_drawer' END,
                    'delivery_cash_custody',json('true'),
                    'delivery_cash_origin',json(COALESCE(json_extract(p.metadata,'$.delivery_cash_origin'),?2)),
                    'delivery_cash_previous',json(COALESCE(json_extract(old.setting_value,'$.body.metadata.delivery_cash_previous'),?2)))))
         FROM order_payments p JOIN orders o ON o.id=p.order_id
         JOIN staff_shifts s ON s.id=p.staff_shift_id AND s.staff_id=p.staff_id AND s.branch_id=o.branch_id
         CROSS JOIN pos_shared_scope active
         LEFT JOIN local_settings old ON old.setting_category='local' AND old.setting_key='delivery_cash_custody:'||p.id
         LEFT JOIN parity_sync_queue q ON q.table_name='payments' AND q.record_id=p.id
         WHERE p.id=?1 AND p.method='cash' AND p.status='completed' AND p.table_session_id IS NULL
           AND s.role_type IN ('cashier','manager','driver') AND s.status='active' AND s.check_out_time IS NULL
           AND TRIM(p.currency)<>''
           AND COALESCE(p.payment_origin,'')<>'sync_reconstructed'
           AND (NULLIF(TRIM(p.remote_payment_id),'') IS NOT NULL OR q.id IS NOT NULL)
         ORDER BY q.created_at DESC LIMIT 1
         ON CONFLICT(setting_category,setting_key) DO UPDATE SET
            setting_value=excluded.setting_value,updated_at=datetime('now')",
        params![id, previous.to_string()],
    );
    if result.is_err() {
        warn!("Could not save delivery cash collector annotation");
    }
}

/// Only an acknowledgement can supply the two server ids. Keep them through a
/// confirmed Z sweep, which can remove the local receipt before a retry.
pub(crate) fn bind_delivery_cash(conn: &Connection, id: &str) {
    let _ = conn.execute(
        "UPDATE local_settings AS work SET setting_value=json_set(work.setting_value,
            '$.body.payment_id',p.remote_payment_id,'$.body.order_id',o.supabase_id)
         FROM order_payments p JOIN orders o ON o.id=p.order_id
         WHERE work.setting_category='local' AND work.setting_key='delivery_cash_custody:'||?1 AND p.id=?1
           AND p.sync_state='applied' AND p.status='completed' AND p.method='cash'
           AND NULLIF(TRIM(p.remote_payment_id),'') IS NOT NULL AND NULLIF(TRIM(o.supabase_id),'') IS NOT NULL
           AND json_extract(work.setting_value,'$.order')=p.order_id
           AND json_extract(work.setting_value,'$.body.payment_id') IS NULL",
        [id],
    );
}

pub(crate) fn next_delivery_cash(
    conn: &Connection,
    organization: &str,
    branch: &str,
    terminal: &str,
) -> Result<Option<(String, String, Value)>, String> {
    let mut stmt = conn.prepare(
        "SELECT substr(w.setting_key,length('delivery_cash_custody:')+1),w.setting_value FROM local_settings w
         LEFT JOIN order_payments p ON p.id=substr(w.setting_key,length('delivery_cash_custody:')+1)
         LEFT JOIN orders o ON o.id=p.order_id
         WHERE w.setting_category='local' AND w.setting_key GLOB 'delivery_cash_custody:*' AND json_valid(w.setting_value)
           AND json_extract(w.setting_value,'$.organization')=?1
           AND json_extract(w.setting_value,'$.branch')=?2
           AND json_extract(w.setting_value,'$.terminal')=?3
           AND COALESCE(json_extract(w.setting_value,'$.due'),0)<=?4
           AND json_extract(w.setting_value,'$.body.payment_id') IS NOT NULL
           AND ((p.id IS NULL AND EXISTS (
               SELECT 1 FROM local_settings z WHERE z.setting_category='z_order'
                 AND z.setting_key IN ('server:'||json_extract(w.setting_value,'$.body.order_id'),
                                       'client:'||json_extract(w.setting_value,'$.order'))))
             OR (p.sync_state='applied' AND p.sync_status='synced'
               AND o.supabase_id=json_extract(w.setting_value,'$.body.order_id')
               AND o.branch_id=?2 AND COALESCE(NULLIF(o.organization_id,''),?1)=?1
               AND COALESCE(p.payment_origin,'')<>'sync_reconstructed'
               AND p.status='completed' AND p.method='cash' AND p.order_id=json_extract(w.setting_value,'$.order')
               AND p.remote_payment_id=json_extract(w.setting_value,'$.body.payment_id')
               AND p.staff_shift_id=json_extract(w.setting_value,'$.body.metadata.staff_shift_id')
               AND p.staff_id=json_extract(w.setting_value,'$.body.metadata.staff_id')
               AND p.currency=json_extract(w.setting_value,'$.body.currency')
               AND COALESCE(p.amount_cents,CAST(ROUND(p.amount*100) AS INTEGER))=json_extract(w.setting_value,'$.body.amount_cents')
               AND COALESCE(p.tip_amount_cents,CAST(ROUND(p.tip_amount*100) AS INTEGER),0)=json_extract(w.setting_value,'$.body.tip_amount_cents')))
         ORDER BY w.setting_key",
    ).map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(params![
            organization,
            branch,
            terminal,
            Utc::now().timestamp_millis()
        ])
        .map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        let raw: String = row.get(1).map_err(|e| e.to_string())?;
        let Ok(work) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let mut body = work["body"].clone();
        let Some(order) = work["order"].as_str() else {
            continue;
        };
        let (Some(amount), Some(tip)) = (
            body["amount_cents"].as_i64(),
            body["tip_amount_cents"].as_i64(),
        ) else {
            continue;
        };
        if !["payment_id", "order_id"].iter().all(|key| {
            body[*key]
                .as_str()
                .is_some_and(|value| Uuid::parse_str(value).is_ok())
        }) || !["idempotency_key", "currency"].iter().all(|key| {
            body[*key]
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
        }) || body["payment_method"] != "cash"
            || body["metadata"]["delivery_cash_custody"] != true
            || parent_payment_write_in_flight(conn, &id)
            || order_write_holds_payment(conn, order)?
        {
            continue;
        }
        let meta = &mut body["metadata"];
        let Some(shift) = meta["staff_shift_id"].as_str() else {
            continue;
        };
        let Some(previous) = meta["delivery_cash_previous"]["shiftId"].as_str() else {
            continue;
        };
        if shift_open_in_flight(conn, shift)? || shift_open_in_flight(conn, previous)? {
            continue;
        }
        // Older servers merge aliases. Leave no stale cashier alias behind.
        meta["staffId"] = meta["staff_id"].clone();
        meta["staffShiftId"] = meta["staff_shift_id"].clone();
        meta["collectedBy"] = meta["collected_by"].clone();
        body["remote_payment_id"] = body["payment_id"].clone();
        body["amount"] = Value::from(Cents::new(amount).to_f64_dp2());
        body["tip_amount"] = Value::from(Cents::new(tip).to_f64_dp2());
        return Ok(Some((id, raw, body)));
    }
    Ok(None)
}

pub(crate) fn finish_delivery_cash(
    conn: &Connection,
    id: &str,
    raw: &str,
    status: u16,
) -> Result<(), String> {
    // The cashier may have changed driver again while the request was away.
    if (200..300).contains(&status) || matches!(status, 400 | 403 | 404 | 409 | 422) {
        if status >= 400 {
            warn!(status, "Delivery cash collector annotation declined");
        }
        let removed = conn
            .execute(
                "DELETE FROM local_settings WHERE setting_category='local'
             AND setting_key='delivery_cash_custody:'||?1 AND setting_value=?2",
                params![id, raw],
            )
            .map_err(|e| e.to_string())?;
        if removed == 0 && status < 300 {
            // A newer, unsent destination now follows the acknowledged collector.
            conn.execute(
                "UPDATE local_settings SET setting_value=json_set(setting_value,
                    '$.body.metadata.delivery_cash_previous',json_object(
                        'staffId',json_extract(?2,'$.body.metadata.staff_id'),
                        'shiftId',json_extract(?2,'$.body.metadata.staff_shift_id'),
                        'handler',json_extract(?2,'$.body.metadata.collected_by')))
                 WHERE setting_category='local' AND setting_key='delivery_cash_custody:'||?1
                   AND json_extract(setting_value,'$.body.payment_id')=json_extract(?2,'$.body.payment_id')
                   AND json_extract(setting_value,'$.body.metadata.delivery_cash_previous.shiftId')
                       =json_extract(?2,'$.body.metadata.delivery_cash_previous.shiftId')",
                params![id,raw],
            ).map_err(|e| e.to_string())?;
        }
    } else {
        let work: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let delay = compute_next_retry_delay_ms(
            work["retry_ms"]
                .as_i64()
                .unwrap_or(DEFAULT_INITIAL_RETRY_DELAY_MS),
            "delivery_cash",
        );
        conn.execute(
            "UPDATE local_settings SET setting_value=json_set(setting_value,'$.retry_ms',?3,'$.due',?4),
                updated_at=datetime('now') WHERE setting_category='local'
                AND setting_key='delivery_cash_custody:'||?1 AND setting_value=?2",
            params![id,raw,delay,Utc::now().timestamp_millis()+delay],
        ).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Only the scheduled sync loop sends these, never a checkout or manual drain.
pub(crate) async fn drain_delivery_cash(
    conn: &std::sync::Mutex<Connection>,
    base: &str,
    api_key: &str,
    current: impl Fn() -> bool,
) -> Option<ParityAuthOutcome> {
    if rate_limit_pause_remaining(base).is_some() || !current() {
        return None;
    }
    let scope = {
        let db = conn.try_lock().ok()?;
        let pending: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM local_settings WHERE setting_category='local'
                AND setting_key GLOB 'delivery_cash_custody:*')",
                [],
                |r| r.get(0),
            )
            .ok()?;
        if !pending {
            return None;
        }
        crate::group_scope::SharedScope::read(&db)
    };
    if scope.organization.is_empty() || scope.branch.is_empty() || scope.terminal.is_empty() {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    for _ in 0..MAX_AUTO_REQUEUE_ITEMS_PER_CYCLE {
        let (id, raw, body) = {
            let db = conn.try_lock().ok()?;
            next_delivery_cash(&db, &scope.organization, &scope.branch, &scope.terminal).ok()??
        };
        // Do not keep reset or re-pair waiting on an annotation's HTTP request.
        if !current() || rate_limit_pause_remaining(base).is_some() {
            break;
        }
        let response = client
            .post(format!("{}/api/pos/payments", base.trim_end_matches('/')))
            .header("x-pos-api-key", api_key)
            .header("x-terminal-id", scope.terminal.as_str())
            .header(POS_REPLAY_HEADER, "1")
            .json(&body)
            .send()
            .await;
        let mut auth = None;
        let status = match response {
            Ok(reply) => {
                let status = reply.status().as_u16();
                if status == 401 {
                    auth = parse_parity_terminal_auth_failure(
                        status,
                        &reply.text().await.unwrap_or_default(),
                    )
                    .map(ParityAuthOutcome::terminal);
                } else if status == 429 {
                    let seconds = reply
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()?.trim().parse::<i64>().ok())
                        .filter(|v| *v > 0)
                        .unwrap_or(DEFAULT_RATE_LIMIT_RETRY_SECS);
                    pause_queue_for_rate_limit(base, seconds);
                }
                status
            }
            Err(_) => 0,
        };
        if !current() {
            return None;
        }
        {
            let db = conn.lock().ok()?;
            finish_delivery_cash(&db, &id, &raw, status).ok()?;
        }
        if matches!(status, 0 | 401 | 429 | 500..=599) {
            return auth;
        }
    }
    None
}

fn prepare_payment_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    // A payment set aside for review is never sent: the server already has
    // the order paid by other money and refused it once (`already_paid`).
    if crate::payment_review::payment_is_set_aside(conn, item.record_id.as_str())? {
        return Ok(RequestPreparation::Consumed {
            reason: "Payment set aside for review; it is never sent".to_string(),
        });
    }

    let local_order_id = string_field(payload, &["orderId", "order_id"]).unwrap_or_default();
    if local_order_id.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "Payment sync payload is missing orderId".to_string(),
        });
    }

    let remote_order_id: Option<String> = conn
        .query_row(
            "SELECT NULLIF(TRIM(COALESCE(supabase_id, '')), '')
             FROM orders
             WHERE id = ?1 OR supabase_id = ?1
             LIMIT 1",
            params![local_order_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("sync_queue prepare_payment_request remote order: {e}"))?
        .flatten();

    let Some(remote_order_id) = remote_order_id else {
        let _ = conn.execute(
            "UPDATE order_payments
             SET sync_state = 'waiting_parent',
                 sync_status = 'pending',
                 updated_at = datetime('now')
             WHERE id = ?1",
            params![item.record_id.as_str()],
        );
        let reason = "Waiting for parent order sync".to_string();
        // An order created offline still has its own insert queued: the
        // payment waits for it without spending its budget. Without a write
        // of the order in flight the deferral stays budgeted, and a parent
        // that never syncs still ends as a visible conflict.
        if parent_order_write_in_flight(conn, local_order_id.as_str()) {
            return Ok(RequestPreparation::WaitingForParent { reason });
        }
        return Ok(RequestPreparation::Deferred { reason });
    };

    if order_write_holds_payment(conn, local_order_id.as_str())? {
        let _ = conn.execute(
            "UPDATE order_payments
             SET sync_state = 'waiting_parent',
                 sync_status = 'pending',
                 sync_last_error = 'Order update not yet synced',
                 updated_at = datetime('now')
             WHERE id = ?1",
            params![item.record_id.as_str()],
        );
        // The order's own update is still queued here: waiting for it is
        // not a failed attempt (Android: WAITS_FOR_EARLIER_ORDER_WRITE).
        return Ok(RequestPreparation::WaitingForParent {
            reason: "Waiting for parent order update sync".to_string(),
        });
    }

    let amount = payload
        .get("amount")
        .and_then(Value::as_f64)
        .unwrap_or_default();
    if amount <= 0.0 {
        return Ok(RequestPreparation::Failed {
            reason: "Payment sync payload has invalid amount".to_string(),
        });
    }
    let payment_method = string_field(payload, &["method", "paymentMethod", "payment_method"])
        .unwrap_or_else(|| "other".to_string());
    let canonical_idempotency_key = if let Some(event) =
        string_field(payload, &["parentEditEventId", "parent_edit_event_id"])
    {
        // Earlier edit receipts persisted this key on the payment, while their
        // child outbox only carried the parent event. Reuse that exact durable
        // identity, including after a parent-wait exhausted retry bookkeeping.
        // Never synthesize another key or change the immutable outbox payload.
        let scope = crate::table_session_cache::current_scope(conn)?;
        if scope.organization != item.organization_id
            || scope.terminal != terminal_id
            || string_field(payload, &["parentEditOrderId", "parent_edit_order_id"]).as_deref()
                != Some(local_order_id.as_str())
        {
            return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
        }
        let stored:Option<String> = conn.query_row(
            "SELECT p.idempotency_key FROM order_payments p JOIN orders o ON o.id=p.order_id
             WHERE p.id=?1 AND p.order_id=?2 AND o.organization_id=?3 AND o.supabase_id=?4 AND o.branch_id=?5",
            params![item.record_id,local_order_id,item.organization_id,remote_order_id,scope.branch], |row| row.get(0))
            .optional().map_err(|error|error.to_string())?.flatten();
        if crate::edit_settlement_recovery::inspect(conn, &event, &local_order_id)?
            .is_none_or(|receipt| receipt["state"] != "applied")
        {
            return Err("Journaled edit payment has no applied parent receipt".into());
        }
        let key = stored.ok_or("Journaled edit payment is missing its original idempotency key")?;
        let prefix = format!("edit:{event}:payment:");
        if !key
            .strip_prefix(&prefix)
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
            || string_field(payload, &["idempotency_key", "idempotencyKey"])
                .is_some_and(|sent| sent != key)
        {
            return Err("Journaled edit payment identity differs from its parent event".into());
        }
        key
    } else {
        format!("payment:{}", item.record_id)
    };

    // W4d-iv additive emission: payment-sync POST body now ships `amount_cents`
    // alongside the legacy `amount` float. tip_amount gets the same treatment
    // when present.
    let mut body = serde_json::json!({
        "order_id": remote_order_id,
        "paymentId": item.record_id,
        "payment_id": item.record_id,
        "amount": amount,
        "amount_cents": Cents::round_half_even(amount).as_i64(),
        "payment_method": payment_method,
        "idempotency_key": canonical_idempotency_key.clone(),
        "metadata": merge_recorded_payment_metadata(payload, serde_json::json!({
            "terminal_id": terminal_id,
            "local_order_id": local_order_id,
            "local_payment_id": item.record_id,
            "canonical_idempotency_key": canonical_idempotency_key.clone(),
            "payment_origin": string_field(payload, &["paymentOrigin", "payment_origin"]),
        }))
    });
    if let Some(value) = string_field(
        payload,
        &[
            "remote_payment_id",
            "remotePaymentId",
            "canonical_payment_id",
            "canonicalPaymentId",
        ],
    ) {
        body["remote_payment_id"] = Value::String(value.clone());
        body["canonical_payment_id"] = Value::String(value.clone());
        body["metadata"]["remote_payment_id"] = Value::String(value.clone());
        body["metadata"]["canonical_payment_id"] = Value::String(value);
    }
    if let Some(value) = string_field(payload, &["idempotency_key", "idempotencyKey"]) {
        if value != canonical_idempotency_key {
            body["metadata"]["legacy_idempotency_key"] = Value::String(value);
        }
    }
    attach_stylist_tip_recipient(conn, &item.record_id, payload, &mut body);
    if let Some(value) = string_field(payload, &["transactionRef", "transaction_ref"]) {
        body["external_transaction_id"] = Value::String(value);
        body["metadata"]["transaction_ref"] = body["external_transaction_id"].clone();
    }
    if let Some(value) = payload
        .get("tipAmount")
        .or_else(|| payload.get("tip_amount"))
        .and_then(Value::as_f64)
    {
        body["tip_amount"] = Value::from(value);
        body["tip_amount_cents"] = Value::from(Cents::round_half_even(value).as_i64());
    }
    if let Some(value) = string_field(payload, &["table_session_id", "tableSessionId"]) {
        if Uuid::parse_str(value.as_str()).is_ok() {
            body["table_session_id"] = Value::String(value);
        } else {
            body["metadata"]["local_table_session_id"] = Value::String(value);
        }
    }
    if let Some(value) = payload
        .get("seat_number")
        .or_else(|| payload.get("seatNumber"))
        .and_then(Value::as_i64)
    {
        body["seat_number"] = Value::from(value);
    }
    if let Some(value) = string_field(payload, &["currency"]) {
        body["currency"] = Value::String(value);
    }
    // Ω13: the till's own time of this payment.
    if let Some(occurred_at) =
        client_occurred_at(conn, "order_payments", &item.record_id, payload, item)
    {
        body["clientOccurredAt"] = Value::String(occurred_at);
    }
    if let Some(items) = payload.get("items") {
        if items
            .as_array()
            .map(|rows| !rows.is_empty())
            .unwrap_or(false)
        {
            body["items"] = items.clone();
        }
    }
    if let Some(settlement_adjustments) = payload
        .get("settlement_adjustments")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
    {
        let settlement_refund_total = settlement_adjustments
            .iter()
            .filter_map(|row| {
                row.get("amount_cents")
                    .and_then(Value::as_i64)
                    .map(|cents| Cents::new(cents).to_f64_dp2())
                    .or_else(|| row.get("amount").and_then(Value::as_f64))
            })
            .sum::<f64>();
        body["settlement_adjustments"] = Value::Array(settlement_adjustments.clone());
        body["metadata"]["settlement_adjustments"] = Value::Array(settlement_adjustments.clone());
        body["metadata"]["settlement_refund_total"] =
            Value::from(Cents::round_half_even(settlement_refund_total).to_f64_dp2());
        body["metadata"]["settlement_net_payment_amount"] =
            Value::from(Cents::round_half_even(amount - settlement_refund_total).to_f64_dp2());
    }

    let _ = conn.execute(
        "UPDATE order_payments
         SET sync_state = 'syncing',
             sync_last_error = NULL,
             updated_at = datetime('now')
         WHERE id = ?1",
        params![item.record_id.as_str()],
    );

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: "/api/pos/payments".to_string(),
        method: Method::POST,
        body: Some(body.to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

fn prepare_adjustment_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let payment_id = string_field(payload, &["paymentId", "payment_id"]).unwrap_or_default();
    if payment_id.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "Adjustment sync payload is missing paymentId".to_string(),
        });
    }

    let payment_context: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT COALESCE(sync_state, ''), remote_payment_id, order_id
             FROM order_payments
             WHERE id = ?1",
            params![payment_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| format!("sync_queue prepare_adjustment_request payment context: {e}"))?;

    let Some((payment_sync_state, remote_payment_id, order_id)) = payment_context else {
        // The parent payment row is gone from this till (an older Z erased
        // it while this refund was still unsent, 06/10/2026). The refund is
        // money that left the till: it is sent from its own payload when that
        // names the server's payment or order, and otherwise parked for a
        // manager. Never a silent failure loop, and never a guessed payment.
        return prepare_orphan_adjustment_request(conn, item, payload, terminal_id, &payment_id);
    };

    if string_field(payload, &["parentEditEventId", "parent_edit_event_id"]).is_some()
        && match order_id.as_deref() {
            Some(id) => order_write_holds_payment(conn, id)?,
            None => false,
        }
    {
        // The order's own edit is still queued here: waiting for it spends
        // no attempt.
        return Ok(RequestPreparation::WaitingForParent {
            reason: "Waiting for atomic order edit settlement sync".to_string(),
        });
    }

    let canonical_payment_id = remote_payment_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);

    if payment_sync_state != "applied" || canonical_payment_id.is_none() {
        let _ = conn.execute(
            "UPDATE payment_adjustments
             SET sync_state = 'waiting_parent',
                 sync_last_error = NULL,
                 updated_at = datetime('now')
             WHERE id = ?1",
            params![item.record_id.as_str()],
        );
        let reason = "Waiting for parent payment sync".to_string();
        // The parent payment's own row is still queued here (for example a
        // payment of an order created offline): the refund waits for it
        // without spending its budget.
        if parent_payment_write_in_flight(conn, payment_id.as_str()) {
            return Ok(RequestPreparation::WaitingForParent { reason });
        }
        return Ok(RequestPreparation::Deferred { reason });
    }

    build_adjustment_request(
        conn,
        item,
        payload,
        terminal_id,
        payment_id.as_str(),
        order_id,
        canonical_payment_id,
    )
}

/// Stored reason of a refund or void whose original payment row this till no
/// longer has, and whose own record does not name the server's payment: it
/// cannot be sent, so it parks as a conflict for a manager.
pub(crate) const ADJUSTMENT_PARENT_PAYMENT_MISSING: &str = "ADJUSTMENT_PARENT_PAYMENT_MISSING";

/// A refund or void whose original payment row is gone from this till.
///
/// Incident 06/10/2026: a manual cancellation queued a card refund at 01:36;
/// the Z at 01:38 deleted the refund's local row and its parent payment while
/// the refund was still unsent, and the row then failed forever with
/// "Adjustment parent payment was not found locally". The server never got
/// the refund.
///
/// The refund is still money that left the till. When its own payload names
/// the server's payment (`canonicalPaymentId` / `remotePaymentId`), it is
/// sent from that payload exactly as it would have been. Otherwise nothing
/// on this till can say which server payment it reverses: it parks as a
/// conflict that a manager sees (Sync health, and the Recovery Center's
/// orphan entry, whose clear action still applies). No payment is guessed.
fn prepare_orphan_adjustment_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
    payment_id: &str,
) -> Result<RequestPreparation, String> {
    let canonical_payment_id = string_field(
        payload,
        &[
            "canonicalPaymentId",
            "canonical_payment_id",
            "remotePaymentId",
            "remote_payment_id",
        ],
    )
    .filter(|value| is_uuid(value));
    let has_order_reference = string_field(
        payload,
        &["orderId", "order_id", "clientOrderId", "client_order_id"],
    )
    .is_some();
    let Some(canonical_payment_id) = canonical_payment_id.filter(|_| has_order_reference) else {
        let order_reference = string_field(
            payload,
            &["clientOrderId", "client_order_id", "orderId", "order_id"],
        )
        .unwrap_or_else(|| "unknown".to_string());
        warn!(
            adjustment_id = %item.record_id,
            "Refund parked: its original payment is no longer on this till and the refund does not name the server payment"
        );
        return Ok(RequestPreparation::Conflict {
            reason: format!(
                "{ADJUSTMENT_PARENT_PAYMENT_MISSING}: the original payment of this refund is no longer on this till and the refund does not name the server payment (order {order_reference}); a manager must record it on the server"
            ),
        });
    };
    info!(
        adjustment_id = %item.record_id,
        "Refund sent from its own record: its original payment is no longer on this till"
    );
    build_adjustment_request(
        conn,
        item,
        payload,
        terminal_id,
        payment_id,
        None,
        Some(canonical_payment_id),
    )
}

/// The `/api/pos/payments/adjustments/sync` request of a refund or void.
/// `local_order_id` is the parent payment's local order (absent for an
/// orphan, whose payload names its orders itself).
fn build_adjustment_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
    payment_id: &str,
    local_order_id: Option<String>,
    canonical_payment_id: Option<String>,
) -> Result<RequestPreparation, String> {
    let order_id = local_order_id;
    let (_, branch_id, _) = resolve_runtime_context(conn, payload);
    let adjustment_type =
        string_field(payload, &["adjustmentType", "adjustment_type"]).unwrap_or_default();
    let order_id_for_sync =
        string_field(payload, &["orderId", "order_id"]).or_else(|| order_id.clone());
    let client_order_id_for_sync =
        string_field(payload, &["clientOrderId", "client_order_id"]).or_else(|| order_id.clone());
    let idempotency_key = if string_field(payload, &["parentEditEventId", "parent_edit_event_id"])
        .is_some()
        || payload.get("staff_cash_return").is_some()
    {
        string_field(payload, &["idempotency_key", "idempotencyKey"])
            .ok_or("Journaled edit refund is missing its original idempotency key")?
    } else {
        format!("adjustment:{}", item.record_id)
    };
    let mut body = sync::build_adjustment_sync_body(
        item.record_id.as_str(),
        payment_id,
        order_id_for_sync.as_deref(),
        client_order_id_for_sync.as_deref(),
        if adjustment_type.is_empty() {
            None
        } else {
            Some(adjustment_type.as_str())
        },
        payload.get("amount").and_then(Value::as_f64),
        string_field(payload, &["reason"]).as_deref(),
        string_field(payload, &["staffId", "staff_id"]).as_deref(),
        string_field(payload, &["staffShiftId", "staff_shift_id"]).as_deref(),
        terminal_id,
        branch_id.as_str(),
        idempotency_key.as_str(),
        string_field(payload, &["refundMethod", "refund_method"]).as_deref(),
        string_field(payload, &["cashHandler", "cash_handler"]).as_deref(),
        string_field(payload, &["adjustmentContext", "adjustment_context"]).as_deref(),
        canonical_payment_id.as_deref(),
        canonical_payment_id.as_deref(),
    );
    if let Some(receipt) = payload.get("staff_cash_return") {
        body["staff_cash_return"] = receipt.clone();
    }
    // Ω13: the till's own time of this refund or void.
    if let Some(occurred_at) =
        client_occurred_at(conn, "payment_adjustments", &item.record_id, payload, item)
    {
        body["clientOccurredAt"] = Value::String(occurred_at);
    }

    let _ = conn.execute(
        "UPDATE payment_adjustments
         SET sync_state = 'syncing',
             sync_last_error = NULL,
             updated_at = datetime('now')
         WHERE id = ?1",
        params![item.record_id.as_str()],
    );

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: "/api/pos/payments/adjustments/sync".to_string(),
        method: Method::POST,
        body: Some(body.to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

fn financial_entity_type(table_name: &str) -> &str {
    match table_name {
        "driver_earnings" => "driver_earning",
        "shift_expenses" => "shift_expense",
        "staff_payments" => "staff_payment",
        other => other,
    }
}

fn financial_operation(operation: &str) -> &str {
    match operation {
        "DELETE" => "delete",
        _ => "create",
    }
}

/// A driver earning names its order by this till's local id, but the server
/// knows a desktop order by its own id: the order went up under the
/// renderer's request id (`client_order_id`), so the server answered
/// "Referenced order ... was not found" for every earning and the Z waited
/// for them (field incident). Send the order's server id, as a payment
/// does (`prepare_payment_request`). A local order not on the server yet is
/// waited for; one this till no longer holds goes as recorded, and the
/// server resolves it through this till's payments.
fn driver_earning_with_server_order(
    conn: &Connection,
    payload: &mut Value,
) -> Result<Option<RequestPreparation>, String> {
    let Some(local_order_id) = string_field(payload, &["order_id", "orderId"]) else {
        return Ok(None);
    };
    let local_order: Option<Option<String>> = conn
        .query_row(
            "SELECT NULLIF(TRIM(COALESCE(supabase_id, '')), '')
             FROM orders
             WHERE id = ?1 OR supabase_id = ?1
             LIMIT 1",
            params![local_order_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("sync_queue prepare_financial_request remote order: {e}"))?;
    match local_order {
        None => Ok(None),
        Some(Some(remote_order_id)) => {
            for key in ["order_id", "orderId"] {
                if payload.get(key).is_some() {
                    payload[key] = Value::String(remote_order_id.clone());
                }
            }
            Ok(None)
        }
        Some(None) => {
            let reason = "Waiting for parent order sync".to_string();
            if parent_order_write_in_flight(conn, local_order_id.as_str()) {
                return Ok(Some(RequestPreparation::WaitingForParent { reason }));
            }
            Ok(Some(RequestPreparation::Deferred { reason }))
        }
    }
}

fn prepare_financial_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let mut payload = payload.clone();
    if financial_entity_type(item.table_name.as_str()) == "driver_earning" {
        let scope = "table_name IN ('driver_earnings','driver_earning') AND record_id=?1
            AND organization_id=?2 AND module_type<>'repairs'";
        if item.operation == "DELETE" {
            let sending: bool = conn
                .query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE {scope}
                    AND operation<>'DELETE' AND status='processing')"
                    ),
                    params![item.record_id, item.organization_id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if sending {
                return Ok(RequestPreparation::WaitingForParent {
                    reason: "Waiting for driver earning sync".into(),
                });
            }
            // An expired send may have returned to pending after local removal.
            conn.execute(
                &format!(
                    "DELETE FROM parity_sync_queue WHERE {scope}
                AND operation<>'DELETE' AND status IN ('pending','failed','conflict')"
                ),
                params![item.record_id, item.organization_id],
            )
            .map_err(|e| e.to_string())?;
        } else if conn
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE {scope}
                AND operation='DELETE' AND status IN ('pending','processing','failed','conflict'))"
                ),
                params![item.record_id, item.organization_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|e| e.to_string())?
        {
            return Ok(RequestPreparation::Consumed {
                reason: "Driver earning removed".into(),
            });
        } else if let Some(waiting) = driver_earning_with_server_order(conn, &mut payload)? {
            return Ok(waiting);
        }
    }
    let payload = &payload;
    let (_, branch_id, _) = resolve_runtime_context(conn, payload);
    // Wave 5 C17: the idempotency key is anchored on the entity row's own
    // `idempotency_key` column (populated by migration v47+ / trigger v49)
    // instead of the volatile `parity_sync_queue.id`. That way, a re-enqueue
    // after a failed retry produces the SAME key the server already saw,
    // and its dedup can recognise the two submissions as one logical op.
    // The previous key — `parity:{item.id}` — was stamped from the queue
    // row's UUID which rotates on every re-enqueue, defeating exactly-once.
    let idempotency_key =
        crate::idempotency::make_entity_key(conn, item.table_name.as_str(), &item.record_id);
    let body = serde_json::json!({
        "terminal_id": terminal_id,
        "branch_id": branch_id,
        "items": [{
            "entity_type": financial_entity_type(item.table_name.as_str()),
            "entity_id": item.record_id,
            "operation": financial_operation(item.operation.as_str()),
            "idempotency_key": idempotency_key,
            "payload": payload,
        }],
    });

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: "/api/pos/financial/sync".to_string(),
        method: Method::POST,
        body: Some(body.to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

fn prepare_housekeeping_request(
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let endpoint = if payload.get("status").is_some() {
        "/api/pos/housekeeping".to_string()
    } else {
        format!("/api/pos/housekeeping/{}", item.record_id)
    };

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint,
        method: Method::PATCH,
        body: Some(item.data.clone()),
        terminal_id: terminal_id.to_string(),
    }))
}

/// Build the replay request for an offline room check-in
/// (hotel-rooms-full-pass task 10.2).
///
/// Queue rows come from `offline_room_checkin` (entity `room_checkins`,
/// `record_id` = `client_request_id`, snake_case capture payload). The
/// server contract is `POST /api/pos/rooms/{roomId}/checkin` with a
/// camelCase Zod body; `clientRequestId` is the exactly-once replay key,
/// so a lost-ack repeat comes back as `200 idempotentReplay` and both 2xx
/// shapes complete the item. A `403 MODULE_REQUIRED` parks the row via
/// `mark_module_required` (Req 12.2) and a genuine 409 (e.g.
/// `ROOM_HAS_ACTIVE_FOLIO`) flows to the existing conflict-review
/// machinery for staff review — all downstream of this preparation.
fn prepare_room_checkin_request(
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let Some(room_id) = string_field(payload, &["room_id", "roomId"]) else {
        return Ok(RequestPreparation::Failed {
            reason: "Room check-in sync request is missing room_id".to_string(),
        });
    };
    let Some(guest_name) = string_field(payload, &["guest_name", "guestName"]) else {
        return Ok(RequestPreparation::Failed {
            reason: "Room check-in sync request is missing guest_name".to_string(),
        });
    };
    let Some(check_in_date) = string_field(payload, &["check_in_date", "checkInDate"]) else {
        return Ok(RequestPreparation::Failed {
            reason: "Room check-in sync request is missing check_in_date".to_string(),
        });
    };
    let Some(check_out_date) = string_field(payload, &["check_out_date", "checkOutDate"]) else {
        return Ok(RequestPreparation::Failed {
            reason: "Room check-in sync request is missing check_out_date".to_string(),
        });
    };
    // The replay key is persisted inside the queued payload at capture time;
    // the queue row's record_id mirrors it, so a legacy row without the
    // payload copy still replays exactly-once.
    let client_request_id = string_field(payload, &["client_request_id", "clientRequestId"])
        .unwrap_or_else(|| item.record_id.trim().to_string());
    if client_request_id.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "Room check-in sync request is missing client_request_id".to_string(),
        });
    }

    let mut body = Map::new();
    body.insert("guestName".to_string(), Value::String(guest_name));
    body.insert("checkInDate".to_string(), Value::String(check_in_date));
    body.insert("checkOutDate".to_string(), Value::String(check_out_date));
    body.insert(
        "clientRequestId".to_string(),
        Value::String(client_request_id),
    );
    if let Some(opened) = string_field(payload, &["created_at", "createdAt"]) {
        body.insert("createdAt".into(), Value::String(opened));
    }
    // Null means an explicit walk-in; absence is a legacy capture. Preserve
    // that distinction and never turn a malformed booking ID into a walk-in.
    let mut expected_reservation: Option<Value> = None;
    for key in ["expected_reservation_id", "expectedReservationId"] {
        if let Some(value) = payload.get(key) {
            let normalized = if value.is_null() {
                Value::Null
            } else if let Some(id) = value
                .as_str()
                .and_then(|id| Uuid::parse_str(id.trim()).ok())
            {
                Value::String(id.to_string())
            } else {
                return Ok(RequestPreparation::Failed {
                    reason: "Room check-in has an invalid expected_reservation_id".to_string(),
                });
            };
            if expected_reservation
                .as_ref()
                .is_some_and(|prior| prior != &normalized)
            {
                return Ok(RequestPreparation::Failed {
                    reason: "Room check-in has conflicting expected_reservation_id aliases"
                        .to_string(),
                });
            }
            expected_reservation = Some(normalized);
        }
    }
    if let Some(expected_reservation) = expected_reservation {
        body.insert("expectedReservationId".to_string(), expected_reservation);
    }
    // Optional capture fields are queued as explicit nulls; the server
    // schema accepts nullable+optional, so only concrete values are sent.
    if let Some(guest_email) = string_field(payload, &["guest_email", "guestEmail"]) {
        body.insert("guestEmail".to_string(), Value::String(guest_email));
    }
    if let Some(guest_phone) = string_field(payload, &["guest_phone", "guestPhone"]) {
        body.insert("guestPhone".to_string(), Value::String(guest_phone));
    }
    if let Some(party_size) = payload
        .get("party_size")
        .or_else(|| payload.get("partySize"))
        .and_then(Value::as_i64)
    {
        body.insert("partySize".to_string(), Value::from(party_size));
    }
    if let Some(notes) = string_field(payload, &["notes"]) {
        body.insert("notes".to_string(), Value::String(notes));
    }

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: format!("/api/pos/rooms/{room_id}/checkin"),
        method: Method::POST,
        body: Some(Value::Object(body).to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

/// Build the replay request for an offline goods receipt
/// (procurement-loop Task 10.3).
///
/// Queue rows come from `offline_po_receipt` (entity `po_receipts`,
/// `record_id` = the capture-time `idempotency_key`, snake_case envelope
/// with the receipt lines kept in the shared camelCase
/// `ReceiptCommitRequest` line shape). The server contract is
/// `POST /api/pos/purchase-orders/{purchaseOrderId}/receipts` with a
/// camelCase Zod body; the capture-time key is the exactly-once replay
/// key and is sent BOTH as the mandatory `Idempotency-Key` header (via
/// `replay_idempotency_header`) and as the body `idempotencyKey`
/// fallback, so a lost-ack repeat comes back as `200 wasReplay` and
/// completes the item [R11.4]. A `403 MODULE_REQUIRED` parks the row via
/// `mark_module_required` (queue retained) [R11.6] and a genuine
/// `409 PO_STATE_CONFLICT` flows to the manual-strategy conflict-review
/// machinery so staff resolve it — never a silent drop [R11.7].
fn prepare_po_receipt_request(
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    let Some(purchase_order_id) = string_field(payload, &["purchase_order_id", "purchaseOrderId"])
    else {
        return Ok(RequestPreparation::Failed {
            reason: "PO receipt sync request is missing purchase_order_id".to_string(),
        });
    };
    // The PO id is interpolated into an admin API path; capture stores the
    // server-issued UUID, so anything else is a corrupted row.
    if !is_uuid(&purchase_order_id) {
        return Ok(RequestPreparation::Failed {
            reason: "PO receipt sync request has a non-UUID purchase_order_id".to_string(),
        });
    }
    let Some(staff_id) = string_field(payload, &["staff_id", "staffId"]) else {
        return Ok(RequestPreparation::Failed {
            reason: "PO receipt sync request is missing staff_id".to_string(),
        });
    };
    // Original capture time must survive replay [R11.3]; a row without it
    // cannot honor the contract and dead-letters with a clear reason.
    let Some(recorded_at) = string_field(payload, &["recorded_at", "recordedAt"]) else {
        return Ok(RequestPreparation::Failed {
            reason: "PO receipt sync request is missing recorded_at".to_string(),
        });
    };
    let lines = payload
        .get("lines")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if lines.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "PO receipt sync request has no receipt lines".to_string(),
        });
    }
    // The replay key is persisted inside the queued payload at capture time;
    // the queue row's record_id mirrors it, so either source replays
    // exactly-once with the SAME capture-time key (never a fresh one).
    let idempotency_key = string_field(payload, &["idempotency_key", "idempotencyKey"])
        .unwrap_or_else(|| item.record_id.trim().to_string());
    if idempotency_key.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "PO receipt sync request is missing idempotency_key".to_string(),
        });
    }

    let mut body = Map::new();
    body.insert("idempotencyKey".to_string(), Value::String(idempotency_key));
    body.insert("staffId".to_string(), Value::String(staff_id));
    body.insert(
        "source".to_string(),
        Value::String(
            string_field(payload, &["source"]).unwrap_or_else(|| "pos_desktop".to_string()),
        ),
    );
    body.insert("recordedAt".to_string(), Value::String(recorded_at));
    body.insert(
        "kind".to_string(),
        Value::String(string_field(payload, &["kind"]).unwrap_or_else(|| "delivery".to_string())),
    );
    if let Some(notes) = string_field(payload, &["notes"]) {
        body.insert("notes".to_string(), Value::String(notes));
    }
    // Lines are stored at capture in the shared camelCase line shape
    // (purchaseOrderItemId / unplanned / quantityReceived / unitCost /
    // confirmOverReceipt / confirmUnplanned) — pass through untouched.
    body.insert("lines".to_string(), Value::Array(lines));

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: format!("/api/pos/purchase-orders/{purchase_order_id}/receipts"),
        method: Method::POST,
        body: Some(Value::Object(body).to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

/// Capture source kinds the commit route's zod enum accepts. A row carrying
/// anything else was not written by this client and cannot be repaired here.
const CAPTURE_SOURCE_KINDS: [&str; 5] = [
    "connected_scanner",
    "watched_folder",
    "camera",
    "usb_scanner",
    "file_pick",
];

/// Build the replay request for an offline supplier-invoice import commit
/// (invoice-scan-capture Task 11.3, design surface D-Rust5).
///
/// Queue rows come from `offline_supplier_import_commit` (entity
/// `supplier_import_commits`, `record_id` = the capture id, which IS the
/// capture-time idempotency key). The envelope is snake_case, exactly like
/// `po_receipts`, while the three blocks the server reads (`draft`,
/// `capture`, `poLinkage`) are stored in their camelCase wire shape and
/// passed through untouched — the renderer already built them for
/// `POST /api/pos/suppliers/import/commit`, so re-deriving them here could
/// only introduce drift.
///
/// The capture id travels BOTH as the `Idempotency-Key` header (via
/// [`replay_idempotency_header`]) and as `capture.captureId`; the route
/// rejects a request where the two disagree, so this function forces them
/// equal rather than trusting the stored blocks. A lost-ack repeat therefore
/// comes back `200 alreadyCommitted` and completes the item, and the server's
/// commit claim plus the `(organization_id, capture_id)` index guarantee one
/// invoice and one stock effect [R9.5]. `403 MODULE_REQUIRED` parks the row
/// via `mark_module_required` (queue retained) [R11.7].
fn prepare_supplier_import_commit_request(
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    // The draft is the invoice itself. Without it there is nothing to commit
    // and no way to reconstruct one — dead-letter with a reason a person can
    // act on rather than replaying an empty commit.
    let Some(draft) = payload
        .get("draft")
        .filter(|value| value.is_object())
        .cloned()
    else {
        return Ok(RequestPreparation::Failed {
            reason: "Supplier import commit sync request is missing draft".to_string(),
        });
    };

    let Some(capture) = payload.get("capture").and_then(Value::as_object).cloned() else {
        return Ok(RequestPreparation::Failed {
            reason: "Supplier import commit sync request is missing capture".to_string(),
        });
    };
    let mut capture = capture;

    // The replay key is persisted inside the queued payload at capture time;
    // the queue row's record_id mirrors it, so either source replays
    // exactly-once with the SAME capture-time key (never a fresh one).
    let capture_id = string_field(payload, &["capture_id", "captureId"])
        .or_else(|| string_field(payload, &["idempotency_key", "idempotencyKey"]))
        .unwrap_or_else(|| item.record_id.trim().to_string());
    if capture_id.is_empty() {
        return Ok(RequestPreparation::Failed {
            reason: "Supplier import commit sync request is missing capture_id".to_string(),
        });
    }

    // Original capture time must survive replay [R13.1]; a row without it
    // cannot honor the provenance contract.
    let Some(captured_at) = string_field(
        &Value::Object(capture.clone()),
        &["capturedAt", "captured_at"],
    )
    .or_else(|| string_field(payload, &["recorded_at", "recordedAt"])) else {
        return Ok(RequestPreparation::Failed {
            reason: "Supplier import commit sync request is missing captured_at".to_string(),
        });
    };

    let source_kind = string_field(
        &Value::Object(capture.clone()),
        &["sourceKind", "source_kind"],
    )
    .unwrap_or_default();
    if !CAPTURE_SOURCE_KINDS.contains(&source_kind.as_str()) {
        return Ok(RequestPreparation::Failed {
            reason: "Supplier import commit sync request has an unknown source_kind".to_string(),
        });
    }

    // Header and body can never disagree about which capture is being
    // committed — the route 400s on a mismatch, which would dead-letter a
    // perfectly good invoice.
    capture.insert("captureId".to_string(), Value::String(capture_id.clone()));
    capture.insert("capturedAt".to_string(), Value::String(captured_at));
    capture.insert("sourceKind".to_string(), Value::String(source_kind));
    if !capture.contains_key("committedByStaffId") {
        if let Some(staff_id) = string_field(payload, &["staff_id", "staffId"]) {
            capture.insert("committedByStaffId".to_string(), Value::String(staff_id));
        }
    }

    let mut body = Map::new();
    body.insert("draft".to_string(), draft);
    body.insert("capture".to_string(), Value::Object(capture));

    if let Some(linkage) = payload
        .get("po_linkage")
        .or_else(|| payload.get("poLinkage"))
        .and_then(Value::as_object)
    {
        let purchase_order_id = string_field(
            &Value::Object(linkage.clone()),
            &["purchaseOrderId", "purchase_order_id"],
        )
        .unwrap_or_default();
        // The id reaches a `uuid()` zod field and a procurement RPC; anything
        // else is a corrupted row, not a request worth sending.
        if !is_uuid(&purchase_order_id) {
            return Ok(RequestPreparation::Failed {
                reason: "Supplier import commit sync request has a non-UUID purchase_order_id"
                    .to_string(),
            });
        }
        let mode = string_field(&Value::Object(linkage.clone()), &["mode"]).unwrap_or_default();
        if mode != "confirm_existing" && mode != "record_delivery" {
            return Ok(RequestPreparation::Failed {
                reason: "Supplier import commit sync request has an unknown poLinkage mode"
                    .to_string(),
            });
        }
        body.insert("poLinkage".to_string(), Value::Object(linkage.clone()));
    }

    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: "/api/pos/suppliers/import/commit".to_string(),
        method: Method::POST,
        body: Some(Value::Object(body).to_string()),
        terminal_id: terminal_id.to_string(),
    }))
}

/// Entity-keyed replay headers (procurement-loop Task 10.3; extended by
/// invoice-scan-capture Task 11.3).
///
/// `POST /api/pos/purchase-orders/:id/receipts` requires the capture-time
/// idempotency key as the `Idempotency-Key` header (body `idempotencyKey`
/// is the documented fallback, and the prepared body carries it too).
/// `POST /api/pos/suppliers/import/commit` takes the same header, where the
/// key IS the capture id — the route refuses a header that disagrees with
/// `capture.captureId`, and honours a match as transport-level dedupe.
/// The key is read from the queued payload with the queue row's
/// `record_id` as the fallback — the SAME stored key on every retry, so
/// crash-retry duplicates collapse server-side to one effect [R11.4, R9.5].
/// Returns `None` for every other entity, leaving their requests
/// byte-identical to before.
fn replay_idempotency_header(item: &SyncQueueItem) -> Option<(&'static str, String)> {
    if !matches!(
        item.table_name.as_str(),
        "po_receipts" | "supplier_import_commits"
    ) {
        return None;
    }
    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    let key = string_field(
        &payload,
        // `capture_id` is the supplier-import commit's spelling of the same
        // capture-time key; both entities fall back to the record_id mirror.
        &[
            "idempotency_key",
            "idempotencyKey",
            "capture_id",
            "captureId",
        ],
    )
    .unwrap_or_else(|| item.record_id.trim().to_string());
    if key.is_empty() {
        return None;
    }
    Some(("Idempotency-Key", key))
}

/// Renderer-side prefix for table-session ids that have not been assigned a
/// remote Supabase UUID yet. The renderer builds these as
/// `local-table-session:{localOrderId}` (see
/// `TableCheckManagerModal.buildLocalSessionFromOrder`) so the cart can show a
/// table check before the open INSERT has round-tripped.
const LOCAL_TABLE_SESSION_PREFIX: &str = "local-table-session:";

/// Deferral reason used when a table-session UPDATE/DELETE still only carries a
/// local placeholder id and the remote UUID is not yet known locally.
const TABLE_SESSION_REMOTE_ID_WAIT_REASON: &str = "Waiting for remote table session id";

fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value.trim()).is_ok()
}

/// If `record_id` is a `local-table-session:{localOrderId}` placeholder, return
/// the embedded local order id. Returns `None` for real remote UUIDs (and any
/// other id shape), which are passed through unchanged.
fn local_table_session_order_id(record_id: &str) -> Option<&str> {
    record_id
        .strip_prefix(LOCAL_TABLE_SESSION_PREFIX)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// Read the remote table-session UUID that a prior INSERT-success persisted onto
/// the local order row (see `apply_success` for `restaurant_table_sessions`).
fn lookup_order_table_session_uuid(conn: &Connection, local_order_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT NULLIF(TRIM(COALESCE(table_session_id, '')), '')
         FROM orders
         WHERE id = ?1",
        params![local_order_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
    .filter(|candidate| is_uuid(candidate))
}

/// Resolve the remote Supabase UUID for a local table-session placeholder.
///
/// Preference order (mirrors the suggested fix): the durable
/// `orders.table_session_id` mapping captured at INSERT-success time, then a
/// UUID carried directly in the replay payload as a fallback. Returns `None`
/// when no remote id is known yet so the caller can defer instead of sending an
/// invalid `/api/pos/table-sessions/local-table-session:...` path that admin
/// rejects with HTTP 500 (`invalid input syntax for type uuid`).
fn resolve_remote_table_session_id(
    conn: &Connection,
    local_order_id: &str,
    payload: &Value,
) -> Option<String> {
    if let Some(remote) = lookup_order_table_session_uuid(conn, local_order_id) {
        return Some(remote);
    }

    string_field(
        payload,
        &[
            "remote_session_id",
            "remoteSessionId",
            "table_session_id",
            "tableSessionId",
            "session_id",
            "sessionId",
        ],
    )
    .map(|value| value.trim().to_string())
    .filter(|candidate| is_uuid(candidate))
}

struct ObsoleteTableSessionClose {
    reason: String,
}

fn is_table_session_close_payload(payload: &Value) -> bool {
    string_field(payload, &["action"])
        .map(|action| action.eq_ignore_ascii_case("close"))
        .unwrap_or(false)
}

fn local_order_payment_is_settled(payment_status: &str) -> bool {
    matches!(
        payment_status.trim().to_ascii_lowercase().as_str(),
        "paid" | "completed"
    )
}

fn local_order_lifecycle_is_complete(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("completed")
}

fn completed_local_payments_cover_order(
    conn: &Connection,
    local_order_id: &str,
) -> Result<bool, String> {
    let order_total: f64 = conn
        .query_row(
            "SELECT COALESCE(total_amount, 0)
             FROM orders
             WHERE id = ?1",
            params![local_order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("sync_queue completed_local_payments_cover_order total: {e}"))?
        .unwrap_or(0.0);

    if order_total <= 0.0 {
        return Ok(true);
    }

    let paid_total: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(amount), 0)
             FROM order_payments
             WHERE order_id = ?1
               AND status = 'completed'
               AND (voided_at IS NULL OR TRIM(COALESCE(voided_at, '')) = '')",
            params![local_order_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("sync_queue completed_local_payments_cover_order paid: {e}"))?
        .unwrap_or(0.0);

    Ok(paid_total + 0.005 >= order_total)
}

fn classify_obsolete_table_session_close(
    conn: &Connection,
    local_order_id: &str,
    payload: &Value,
) -> Result<Option<ObsoleteTableSessionClose>, String> {
    if !is_table_session_close_payload(payload) {
        return Ok(None);
    }

    let order = conn
        .query_row(
            "SELECT
                 NULLIF(TRIM(COALESCE(supabase_id, '')), ''),
                 COALESCE(status, ''),
                 COALESCE(payment_status, ''),
                 NULLIF(TRIM(COALESCE(table_id, '')), ''),
                 NULLIF(TRIM(COALESCE(table_number, '')), ''),
                 guest_count,
                 NULLIF(TRIM(COALESCE(branch_id, '')), ''),
                 NULLIF(TRIM(COALESCE(client_request_id, '')), '')
             FROM orders
             WHERE id = ?1",
            params![local_order_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("sync_queue table-session close reconciliation order: {e}"))?;

    let Some((
        Some(remote_order_id),
        status,
        payment_status,
        _table_id,
        _table_number,
        _guest_count,
        _branch_id,
        _client_request_id,
    )) = order
    else {
        return Ok(None);
    };

    if !is_uuid(&remote_order_id)
        || !local_order_lifecycle_is_complete(&status)
        || !local_order_payment_is_settled(&payment_status)
        || !completed_local_payments_cover_order(conn, local_order_id)?
    {
        return Ok(None);
    }

    Ok(Some(ObsoleteTableSessionClose {
        reason: format!(
            "Obsolete local table-session close consumed; order {local_order_id} is completed, paid, and synced as {remote_order_id}"
        ),
    }))
}

/// The uploaded order of a queued table open, when it has been paid or has
/// ended since. A new table order queues its own open, and the upload of the
/// order opens the table too: sent after the payment closed the check, the
/// queued open opened the paid table again, and the next order on that table
/// was refused (07/12/2026).
fn ended_order_of_table_open(conn: &Connection, payload: &Value) -> Result<Option<String>, String> {
    if !matches!(
        payload.get("action").and_then(Value::as_str),
        None | Some("open")
    ) {
        return Ok(None);
    }
    for key in ["active_order_id", "active_order_client_id"] {
        let Some(reference) = string_field(payload, &[key]) else {
            continue;
        };
        let order = conn
            .query_row(
                "SELECT id, COALESCE(status, ''), COALESCE(payment_status, '')
                 FROM orders
                 WHERE ?1 IN (id, client_request_id, supabase_id)
                   AND NULLIF(TRIM(COALESCE(supabase_id, '')), '') IS NOT NULL
                 LIMIT 1",
                params![reference],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("sync_queue table open order: {e}"))?;
        if let Some((order_id, status, payment_status)) = order {
            let ended = local_order_payment_is_settled(&payment_status)
                || local_order_lifecycle_is_complete(&status)
                || status.trim().eq_ignore_ascii_case("cancelled");
            return Ok(ended.then_some(order_id));
        }
    }
    Ok(None)
}

/// Build the request for a `restaurant_table_sessions` row.
///
/// INSERT rows POST to the collection endpoint unchanged, unless their order
/// has ended ([`ended_order_of_table_open`]). UPDATE/DELETE rows are
/// keyed by the renderer's session id, which is the remote UUID once the open
/// INSERT has synced but a `local-table-session:{localOrderId}` placeholder
/// while it is still pending. For the placeholder we resolve the remote UUID
/// from the INSERT-success mapping; if it is not available yet we defer rather
/// than send the invalid local path to admin. Real UUID (and any non-local)
/// ids pass through with the existing behavior.
fn prepare_table_session_request(
    conn: &Connection,
    item: &SyncQueueItem,
    payload: &Value,
    terminal_id: &str,
) -> Result<RequestPreparation, String> {
    if item.operation == "INSERT" {
        if let Some(order_id) = ended_order_of_table_open(conn, payload)? {
            return Ok(RequestPreparation::Consumed {
                reason: format!("Obsolete table open consumed; order {order_id} has ended"),
            });
        }
        return Ok(RequestPreparation::Ready(RequestSpec {
            endpoint: "/api/pos/table-sessions".to_string(),
            method: Method::POST,
            body: Some(payload.to_string()),
            terminal_id: terminal_id.to_string(),
        }));
    }

    let session_id = match local_table_session_order_id(&item.record_id) {
        Some(local_order_id) => {
            match resolve_remote_table_session_id(conn, local_order_id, payload) {
                Some(remote_id) => remote_id,
                None => {
                    if item.operation == "UPDATE" {
                        if let Some(obsolete_close) =
                            classify_obsolete_table_session_close(conn, local_order_id, payload)?
                        {
                            return Ok(RequestPreparation::Consumed {
                                reason: obsolete_close.reason,
                            });
                        }
                    }
                    return Ok(RequestPreparation::Deferred {
                        reason: TABLE_SESSION_REMOTE_ID_WAIT_REASON.to_string(),
                    });
                }
            }
        }
        None => item.record_id.clone(),
    };

    let method = resolve_http_method(item);
    let body = if method == Method::DELETE {
        None
    } else {
        Some(item.data.clone())
    };
    Ok(RequestPreparation::Ready(RequestSpec {
        endpoint: format!("/api/pos/table-sessions/{session_id}"),
        method,
        body,
        terminal_id: terminal_id.to_string(),
    }))
}

fn extract_response_string(response: Option<&Value>, paths: &[&str]) -> Option<String> {
    for path in paths {
        let mut current = response?;
        let mut found = true;
        for segment in path.split('.') {
            current = match current.get(segment) {
                Some(value) => value,
                None => {
                    found = false;
                    break;
                }
            };
        }

        if found {
            if let Some(value) = current.as_str() {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }

    None
}

fn extract_response_number(response: Option<&Value>, paths: &[&str]) -> Option<f64> {
    for path in paths {
        let mut current = response?;
        let mut found = true;
        for segment in path.split('.') {
            current = match current.get(segment) {
                Some(value) => value,
                None => {
                    found = false;
                    break;
                }
            };
        }

        if found {
            if let Some(value) = current.as_f64() {
                if value.is_finite() {
                    return Some(value);
                }
            }
        }
    }

    None
}

/// Apply only authoritative table ownership to a local order. Allocated session
/// items/totals are projections, never replacements for the full source order.
pub(crate) fn apply_table_session_snapshot(
    conn: &Connection,
    payload: &Value,
) -> Result<Value, String> {
    let session = payload
        .get("session")
        .or_else(|| payload.pointer("/data/session"))
        .unwrap_or(payload);
    let order = session.get("order");
    let remote_order_id = order
        .and_then(|value| string_field(value, &["id"]))
        .or_else(|| string_field(session, &["active_order_id"]));
    let Some(remote_order_id) = remote_order_id else {
        return Ok(serde_json::json!({"success": true, "applied": false}));
    };
    let local_hint = string_field(payload, &["localOrderId", "local_order_id"]);
    let local_order_id: Option<String> = conn.query_row(
        "SELECT id FROM orders WHERE (id = ?1 OR supabase_id = ?1 OR (id = ?2 AND (supabase_id IS NULL OR TRIM(supabase_id) = '')))
         AND LOWER(TRIM(COALESCE(order_context, ''))) <> 'repair_settlement' LIMIT 1",
        params![remote_order_id, local_hint], |row| row.get(0),
    ).optional().map_err(|error| format!("table snapshot order lookup: {error}"))?;
    let Some(local_order_id) = local_order_id else {
        return Ok(serde_json::json!({"success": true, "applied": false}));
    };
    let owner_session = order.and_then(|value| string_field(value, &["table_session_id"]));
    let Some(owner_session) = owner_session else {
        return Ok(serde_json::json!({"success": true, "applied": false}));
    };
    if !is_uuid(&owner_session) {
        return Err("Invalid authoritative table session ID".to_string());
    }
    let table_id = order.and_then(|value| string_field(value, &["table_id"]));
    let table_number =
        order.and_then(|value| string_field(value, &["table_display_number", "table_number"]));
    let guest_count = order
        .and_then(|value| value.get("guest_count"))
        .and_then(Value::as_i64);
    let mut merged_ids: Vec<String> = session
        .pointer("/metadata/merged_session_ids")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| is_uuid(value))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    // Payments captured before the session-open response use this durable
    // local alias. Canonicalizing the order must canonicalize those receipts
    // and their queued payloads in the same transaction.
    merged_ids.push(format!("local-table-session:{local_order_id}"));
    conn.execute_batch("SAVEPOINT table_session_snapshot")
        .map_err(|error| error.to_string())?;
    let result = (|| -> Result<(), String> {
        conn.execute(
            "UPDATE orders SET table_session_id = ?1, table_id = COALESCE(?2, table_id), table_number = COALESCE(?3, table_number), guest_count = COALESCE(?4, guest_count), updated_at = datetime('now') WHERE id = ?5",
            params![owner_session, table_id, table_number, guest_count, local_order_id],
        ).map_err(|error| format!("table snapshot identity update: {error}"))?;
        if string_field(session, &["id"]).as_deref() == Some(owner_session.as_str()) {
            for merged_id in &merged_ids {
                conn.execute("UPDATE order_payments SET table_session_id = ?1 WHERE order_id = ?2 AND table_session_id = ?3",
                    params![owner_session, local_order_id, merged_id]).map_err(|error| format!("table snapshot payment ownership: {error}"))?;
            }
            if !merged_ids.is_empty() {
                let mut statement = conn.prepare("SELECT id, data FROM parity_sync_queue WHERE table_name = 'payments' AND record_id IN (SELECT id FROM order_payments WHERE order_id = ?1)").map_err(|error| error.to_string())?;
                let rows = statement
                    .query_map(params![local_order_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|error| error.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.to_string())?;
                drop(statement);
                for (id, raw) in rows {
                    let mut data: Value =
                        serde_json::from_str(&raw).map_err(|error| error.to_string())?;
                    if string_field(&data, &["tableSessionId", "table_session_id"])
                        .is_some_and(|id| merged_ids.contains(&id))
                    {
                        data["tableSessionId"] = Value::String(owner_session.clone());
                        data["table_session_id"] = Value::String(owner_session.clone());
                        // Fence an in-flight acknowledgement of the old session;
                        // retry the same payment ID against its authoritative owner.
                        conn.execute("UPDATE parity_sync_queue SET data = ?1,
                            claim_generation = claim_generation + CASE WHEN status = 'processing' THEN 1 ELSE 0 END,
                            next_retry_at = CASE WHEN status = 'processing' THEN NULL ELSE next_retry_at END,
                            status = CASE WHEN status = 'processing' THEN 'pending' ELSE status END
                            WHERE id = ?2", params![data.to_string(), id]).map_err(|error| error.to_string())?;
                    }
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn
            .execute_batch("RELEASE table_session_snapshot")
            .map_err(|error| error.to_string())?,
        Err(error) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO table_session_snapshot; RELEASE table_session_snapshot",
            );
            return Err(error);
        }
    }
    Ok(serde_json::json!({"success": true, "applied": true, "orderId": local_order_id}))
}

/// Metadata corrections advance the canonical revision before another edit.
fn apply_header_edit_ack(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
    now: &str,
) -> Result<bool, String> {
    if item.operation != "UPDATE" {
        return Ok(false);
    }
    let payload: Value = serde_json::from_str(&item.data).map_err(|e| e.to_string())?;
    if payload.get("items").is_some()
        || payload.get("settlement_context").is_some()
        || payload["client_event_id"]
            .as_str()
            .filter(|v| !v.is_empty())
            .is_none()
        || payload["expected_version"]
            .as_i64()
            .filter(|v| *v > 0)
            .is_none()
    {
        return Ok(false);
    }
    let scope = crate::table_session_cache::current_scope(conn)?;
    let (remote,org,branch,remote_version,notes,kitchen):(Option<String>,Option<String>,Option<String>,Option<i64>,Option<String>,Option<String>)=conn.query_row(
        "SELECT supabase_id,organization_id,branch_id,remote_version,notes,special_instructions FROM orders WHERE id=?1",[&item.record_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).map_err(|e|e.to_string())?;
    if org.as_deref() != Some(&scope.organization)
        || branch.as_deref() != Some(&scope.branch)
        || item.organization_id != scope.organization
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let live:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND claim_generation=?2 AND data=?3 AND status='processing')",params![item.id,item.claim_generation,item.data],|r|r.get(0)).map_err(|e|e.to_string())?;
    let newer:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1 AND id<>?2)",params![item.record_id,item.id],|r|r.get(0)).map_err(|e|e.to_string())?;
    if !live {
        return Ok(true);
    }
    let _ = crate::order_notice_recovery::observe(
        "queue_header_response",
        crate::order_notice_recovery::acknowledge_response(
            conn,
            &item.id,
            &item.record_id,
            &payload,
            response,
            now,
        ),
    );
    if newer {
        return Ok(true);
    }
    let answer = response
        .filter(|v| v["success"] == true)
        .ok_or("ORDER_HEADER_ACK_SNAPSHOT_REQUIRED")?;
    let canonical = &answer["data"];
    if canonical["id"].as_str() != remote.as_deref()
        || canonical["organization_id"] != scope.organization
        || canonical["branch_id"] != scope.branch
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let version = canonical["version"]
        .as_i64()
        .filter(|v| *v > payload["expected_version"].as_i64().unwrap())
        .ok_or("ORDER_HEADER_ACK_SNAPSHOT_REQUIRED")?;
    if remote_version.is_some_and(|old| old > version) {
        return Ok(true);
    }
    let mut local = crate::edit_settlement_recovery::capture_order_headers(conn, &item.record_id)?;
    local["notes"] = serde_json::json!(notes);
    local["special_instructions"] = serde_json::json!(kitchen);
    // A coordinate is rendered with 15 significant digits by `json_object`
    // while the queued value keeps all 17; an exact compare made this ACK
    // treat its own edit as a newer local change and skip the projection.
    let equal = crate::edit_settlement_recovery::same_canonical_header;
    // Fix 2 (06/10/2026): the server may link a customer the request named
    // only by name/phone (`customer_id: null`), resolve the address identity
    // or normalize a contact field. That is the canonical header of the same
    // correction and is adopted; only a different fulfillment is a
    // different outcome. Requiring byte equality failed every such ACK.
    let mut adopted: Vec<(&str, Value)> = Vec::new();
    for (camel, snake) in crate::edit_settlement_recovery::EDIT_HEADER_FIELDS
        .iter()
        .copied()
        .chain([
            ("notes", "notes"),
            ("special_instructions", "special_instructions"),
        ])
    {
        if let Some(expected) = payload.get(snake).or_else(|| payload.get(camel)) {
            if !equal(&local[snake], expected) {
                return Ok(true);
            }
            if !equal(&canonical[snake], expected) {
                if snake == "order_type" {
                    return Err("ORDER_HEADER_ACK_SNAPSHOT_REQUIRED".into());
                }
                // A key the answer does not carry is not a NULL.
                if let Some(value) = canonical.get(snake) {
                    adopted.push((snake, value.clone()));
                }
            }
        } else if snake != "order_type" {
            // The server's customer/address resolution may rewrite headers
            // this edit did not name (field incident); nothing newer
            // is queued, so its canonical values are the order's.
            if let Some(value) = canonical
                .get(snake)
                .filter(|value| !equal(&local[snake], value))
            {
                adopted.push((snake, value.clone()));
            }
        }
    }
    let projected = conn
        .execute(
            "UPDATE orders SET remote_version=?1,sync_status='synced',last_synced_at=?2 WHERE id=?3",
            params![version, now, item.record_id],
        )
        .map_err(|e| e.to_string())?;
    if projected == 1 {
        // A header edit moves no money; the canonical snapshot's VAT is the
        // order's canonical VAT (07/10/2026).
        crate::fiscal::greece_vat::adopt_server_order_vat(conn, &item.record_id, canonical);
        let (notes, others): (Vec<_>, Vec<_>) = adopted
            .into_iter()
            .partition(|(column, _)| matches!(*column, "notes" | "special_instructions"));
        adopt_edit_ack_headers(conn, &item.record_id, &scope.organization, &others)?;
        let _ = crate::order_notice_recovery::observe(
            "queue_header_ack",
            crate::order_notice_recovery::acknowledged(conn, &item.id, now),
        );
        for (column, value) in notes {
            conn.execute(
                &format!("UPDATE orders SET {column}=?1 WHERE id=?2 AND organization_id=?3"),
                params![value.as_str(), item.record_id, scope.organization],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(true)
}

/// An identified paid edit's ACK supplies canonical UUIDs for new item lines.
/// Without this projection a second edit sees transient renderer IDs and cannot
/// prove its original. This runs inside the same fenced ACK transaction as the
/// queue deletion, and never rewrites the applied receipt or its local version.
///
/// Fix 2 (06/10/2026): the server spreads an order-level discount across the
/// lines (and prices tax-exclusive lines net plus VAT) and may link a customer
/// the request named only by contact, so per-line totals and contact headers
/// are not an identity contract. Requiring them made every ACK of a discounted
/// paid edit fail, so the difference never uploaded and the order could not be
/// edited again. The canonical result is accepted when its identity (order,
/// scope, retained line UUIDs, products, quantities) and its economics (order
/// total and the journaled settlement receipts) are the confirmed ones; the
/// server's lines and the headers this edit named are then adopted locally, as
/// the Android mirror does. A different money outcome is still refused.
fn apply_edit_settlement_ack(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
    now: &str,
) -> Result<bool, String> {
    if item.operation != "UPDATE" {
        return Ok(false);
    }
    let payload: Value = serde_json::from_str(&item.data).map_err(|error| error.to_string())?;
    if crate::edit_settlement_recovery::is_legacy_edit_payload(&payload) {
        // Fix 1: the server adopted the unchanged 1.4.122 edit; its parked
        // difference rows now sync on their original identity. The generic
        // order acknowledgement still runs (`Ok(false)`).
        let live:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND claim_generation=?2 AND data=?3 AND status='processing')",
            params![item.id,item.claim_generation,item.data],|row|row.get(0)).map_err(|error|error.to_string())?;
        if live && response.is_some_and(|answer| answer["success"] == true) {
            crate::edit_settlement_recovery::release_legacy_edit_dependents(conn, &item.record_id)?;
        }
        return Ok(false);
    }
    let context = &payload["settlement_context"];
    if context["kind"] != "pos_edit_settlement" || context["version"] != 1 {
        return Ok(false);
    }
    let invalid = || "EDIT_SETTLEMENT_ACK_CANONICAL_SNAPSHOT_REQUIRED".to_string();
    let event = payload["client_event_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid)?;
    if context["client_event_id"] != event {
        return Err(invalid());
    }
    let scope = crate::table_session_cache::current_scope(conn)?;
    if item.organization_id != scope.organization {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let live:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1 AND claim_generation=?2 AND data=?3 AND status='processing')",
        params![item.id,item.claim_generation,item.data],|row|row.get(0)).map_err(|error|error.to_string())?;
    if !live {
        return Ok(true);
    }
    let Some(journal) = crate::edit_settlement_recovery::inspect(conn, event, &item.record_id)?
    else {
        return Err(invalid());
    };
    // Native item merging can enrich raw renderer items with preserved stored
    // customizations. The scoped applied receipt binds the event/order/result;
    // its raw request bytes must remain untouched, not rewritten to that merge.
    if journal["state"] != "applied"
        || journal["request"]["client_event_id"] != event
        || journal["response"]["success"] != true
        || journal["response"]["nextTotal"]
            .as_f64()
            .map(|n| Cents::round_half_even(n).as_i64())
            != context["next_total_cents"].as_i64()
    {
        return Err(invalid());
    }
    if journal["response"]
        .get("frozenItems")
        .is_some_and(|items| items != &payload["items"])
    {
        return Err(invalid());
    }
    let (remote_id,organization,branch,terminal,local_items,local_total,local_notes,local_status,remote_version,local_order_notes):
        (Option<String>,Option<String>,Option<String>,Option<String>,String,f64,Option<String>,String,Option<i64>,Option<String>)=
        conn.query_row("SELECT supabase_id,organization_id,branch_id,terminal_id,items,total_amount,special_instructions,status,remote_version,notes FROM orders WHERE id=?1",
            [&item.record_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?,row.get(7)?,row.get(8)?,row.get(9)?))).map_err(|error|error.to_string())?;
    if organization.as_deref() != Some(&scope.organization)
        || branch.as_deref() != Some(&scope.branch)
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let newer:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1 AND id<>?2)",
        params![item.record_id,item.id],|row|row.get(0)).map_err(|error|error.to_string())?;
    let explicit_notes =
        payload.get("notes").is_some() && payload.get("special_instructions").is_some();
    let notes_changed = if explicit_notes {
        local_order_notes.as_deref().unwrap_or("") != payload["notes"].as_str().unwrap_or("")
            || local_notes.as_deref().unwrap_or("")
                != payload["special_instructions"].as_str().unwrap_or("")
    } else {
        local_notes.as_deref().unwrap_or("") != payload["orderNotes"].as_str().unwrap_or("")
    };
    if newer
        || serde_json::from_str::<Value>(&local_items).ok().as_ref() != Some(&payload["items"])
        || Some(Cents::round_half_even(local_total).as_i64())
            != context["next_total_cents"].as_i64()
        || notes_changed
        || payload["status"]
            .as_str()
            .is_some_and(|status| status != local_status)
    {
        // The original server mutation is acknowledged, but a newer local
        // edit must remain pending and must not be overwritten by this reply.
        return Ok(true);
    }
    let answer = response
        .filter(|value| value["success"] == true)
        .ok_or_else(invalid)?;
    let canonical = answer.get("data").ok_or_else(invalid)?;
    if canonical["id"].as_str() != remote_id.as_deref()
        || canonical["organization_id"] != scope.organization
        || canonical["branch_id"] != scope.branch
        || terminal
            .as_deref()
            .zip(canonical["terminal_id"].as_str())
            .is_some_and(|(original, returned)| original != returned)
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let version = canonical["version"]
        .as_i64()
        .filter(|v| *v > payload["expected_version"].as_i64().unwrap_or(i64::MAX))
        .ok_or_else(invalid)?;
    if remote_version.is_some_and(|old| old > version) {
        return Ok(true);
    }
    let total = canonical["total_amount"]
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(invalid)?;
    if Some(Cents::round_half_even(total).as_i64()) != context["next_total_cents"].as_i64() {
        return Err(invalid());
    }
    // The server's own settlement receipts, when it reports them, must be
    // exactly the journaled ones: a different money outcome is refused.
    let receipts = canonical.get("edit_settlement").unwrap_or(&Value::Null);
    if !receipts.is_null() && !edit_ack_receipts_match(context, receipts) {
        return Err(invalid());
    }
    let local_headers =
        crate::edit_settlement_recovery::capture_order_headers(conn, &item.record_id)?;
    let same = crate::edit_settlement_recovery::same_canonical_header;
    let mut adopted_headers: Vec<(&str, Value)> = Vec::new();
    for (camel, snake) in crate::edit_settlement_recovery::EDIT_HEADER_FIELDS {
        if let Some(expected) = payload.get(*camel).or_else(|| payload.get(*snake)) {
            if !same(&local_headers[*snake], expected) {
                return Ok(true);
            }
            if !same(&canonical[*snake], expected) {
                // A changed fulfillment is a different outcome; a linked
                // customer, a normalized phone or a resolved address is the
                // server's canonical header for the same edit.
                if *snake == "order_type" {
                    return Err(invalid());
                }
                // A key the answer does not carry is not a NULL.
                if let Some(value) = canonical.get(*snake) {
                    adopted_headers.push((*snake, value.clone()));
                }
            }
        } else if *snake != "order_type" {
            // Headers this edit did not name but the server resolved
            // (field incident); nothing newer is queued.
            if let Some(value) = canonical
                .get(*snake)
                .filter(|value| !same(&local_headers[*snake], value))
            {
                adopted_headers.push((*snake, value.clone()));
            }
        }
    }
    let submitted = payload["items"].as_array().ok_or_else(invalid)?;
    let returned = canonical["items"]
        .as_array()
        .filter(|rows| rows.len() == submitted.len())
        .ok_or_else(invalid)?;
    crate::edit_settlement_recovery::items(&canonical["items"])?;
    if !edit_ack_lines_match(submitted, returned) {
        return Err(invalid());
    }
    let number = |key: &str| {
        canonical[key]
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(invalid)
    };
    let subtotal = number("subtotal")?;
    let tax = number("tax_amount")?;
    let discount = number("discount_amount")?;
    let delivery = number("delivery_fee")?;
    let tip = number("tip_amount")?;
    let projected = conn.execute("UPDATE orders SET items=?1,remote_version=?2,subtotal=?3,tax_amount=?4,discount_amount=?5,delivery_fee=?6,tip_amount=?7,
        subtotal_cents=?8,tax_amount_cents=?9,discount_amount_cents=?10,delivery_fee_cents=?11,tip_amount_cents=?12,
        sync_status='synced',last_synced_at=?13,notes=?17,special_instructions=?18 WHERE id=?14 AND organization_id=?15 AND items=?16",
        params![canonical["items"].to_string(),version,subtotal,tax,discount,delivery,tip,
            Cents::round_half_even(subtotal).as_i64(),Cents::round_half_even(tax).as_i64(),Cents::round_half_even(discount).as_i64(),Cents::round_half_even(delivery).as_i64(),Cents::round_half_even(tip).as_i64(),
            now,item.record_id,scope.organization,local_items,
            if canonical.get("notes").is_some() { canonical["notes"].as_str().map(str::to_string) } else { local_order_notes.clone() },
            if canonical.get("special_instructions").is_some() { canonical["special_instructions"].as_str().map(str::to_string) } else { local_notes.clone() }]).map_err(|error|error.to_string())?;
    if projected == 1 {
        crate::fiscal::greece_vat::adopt_server_order_vat(conn, &item.record_id, canonical);
        adopt_edit_ack_headers(conn, &item.record_id, &scope.organization, &adopted_headers)?;
    }
    Ok(true)
}

/// The create acknowledgement carries the server's canonical lines. Their
/// UUIDs replace the renderer's cart ids, each former id kept as
/// `client_line_id` (field incident: a paid order's lines never
/// learned their UUIDs; the payment acknowledgement then stamps the order
/// newer than the server, the pull skips it, and every paid correction was
/// refused). Only the same sale is projected, and never over a newer queued
/// change of the order.
fn project_insert_ack_lines(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> Result<(), String> {
    let Some(canonical) = response
        .and_then(|answer| answer.pointer("/data/items"))
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
    else {
        return Ok(());
    };
    let newer: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1 AND id<>?2
             AND status NOT IN ('completed','synced','superseded'))",
            params![item.record_id, item.id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if newer {
        return Ok(());
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT items FROM orders WHERE id=?1",
            [&item.record_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .flatten();
    let Some(raw) = raw else {
        return Ok(());
    };
    let Ok(local) = serde_json::from_str::<Vec<Value>>(&raw) else {
        return Ok(());
    };
    if let Some(adopted) = crate::edit_settlement_recovery::lines_with_client_ids(&local, canonical)
    {
        conn.execute(
            "UPDATE orders SET items=?1 WHERE id=?2 AND items=?3",
            params![Value::Array(adopted).to_string(), item.record_id, raw],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// A canonical line's own UUID (never a renderer transient or menu id).
fn edit_ack_line_identity(line: &Value) -> Option<String> {
    string_field(
        line,
        &[
            "source_order_item_id",
            "sourceOrderItemId",
            "order_item_id",
            "orderItemId",
            "id",
        ],
    )
    .filter(|id| Uuid::parse_str(id).is_ok())
}

/// What an ACK line must keep: its product and its quantity. Prices and line
/// totals are the server's (order-level discounts are allocated per line).
fn edit_ack_line_key(line: &Value) -> (Option<String>, Option<String>, Option<i64>) {
    let product = |keys: &[&str]| {
        string_field(line, keys).filter(|id| {
            let id = id.trim();
            !id.is_empty() && !id.eq_ignore_ascii_case("manual")
        })
    };
    let quantity = line
        .get("quantity")
        .and_then(number_from_value)
        .filter(|quantity| quantity.is_finite())
        .map(|quantity| (quantity * 1000.0).round() as i64);
    (
        product(&["menu_item_id", "menuItemId"]),
        product(&["retail_product_id", "retailProductId"]),
        quantity,
    )
}

/// Retained lines match by canonical UUID, product and quantity; new lines
/// (no UUID yet) match the remaining canonical lines as an exact multiset of
/// product and quantity. Response ordering is not an identity contract.
fn edit_ack_lines_match(submitted: &[Value], returned: &[Value]) -> bool {
    if submitted.len() != returned.len() {
        return false;
    }
    let mut unmatched: Vec<usize> = (0..returned.len()).collect();
    let mut candidates: Vec<&Value> = submitted.iter().collect();
    candidates.sort_by_key(|line| edit_ack_line_identity(line).is_none());
    for line in candidates {
        let identity = edit_ack_line_identity(line);
        let key = edit_ack_line_key(line);
        if key.2.is_none() {
            return false;
        }
        let Some(position) = unmatched.iter().position(|index| {
            let candidate = &returned[*index];
            let candidate_identity = edit_ack_line_identity(candidate);
            let identity_matches = match identity.as_ref() {
                Some(id) => candidate_identity.as_ref() == Some(id),
                // A new line takes a canonical line no retained UUID claims.
                None => !submitted.iter().any(|other| {
                    edit_ack_line_identity(other)
                        .is_some_and(|other| candidate_identity.as_ref() == Some(&other))
                }),
            };
            identity_matches && edit_ack_line_key(candidate) == key
        }) else {
            return false;
        };
        unmatched.remove(position);
    }
    unmatched.is_empty()
}

/// The server's settlement receipts are exactly the journaled ones: the same
/// local receipt ids, amounts and refunded originals, nothing more.
fn edit_ack_receipts_match(context: &Value, receipts: &Value) -> bool {
    let empty = Vec::new();
    let expected_payments = context["payments"].as_array().unwrap_or(&empty);
    let expected_refunds = context["refunds"].as_array().unwrap_or(&empty);
    if receipts.is_null() {
        return expected_payments.is_empty() && expected_refunds.is_empty();
    }
    let (Some(payments), Some(refunds)) = (
        receipts["payments"].as_array(),
        receipts["refunds"].as_array(),
    ) else {
        return false;
    };
    if receipts["version"] != 1
        || receipts["client_event_id"] != context["client_event_id"]
        || payments.len() != expected_payments.len()
        || refunds.len() != expected_refunds.len()
    {
        return false;
    }
    expected_payments.iter().all(|expected| {
        payments.iter().any(|row| {
            row["local_payment_id"] == expected["payment_id"]
                && row["amount_cents"].as_i64() == expected["amount_cents"].as_i64()
                && row["payment_id"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty())
        })
    }) && expected_refunds.iter().all(|expected| {
        refunds.iter().any(|row| {
            row["adjustment_id"] == expected["adjustment_id"]
                && row["payment_id"] == expected["payment_id"]
                && row["amount_cents"].as_i64() == expected["amount_cents"].as_i64()
        })
    })
}

/// Adopt the canonical value of each header this edit named (a linked
/// customer, a normalized phone, a resolved address identity).
pub(crate) fn adopt_edit_ack_headers(
    conn: &Connection,
    order: &str,
    organization: &str,
    headers: &[(&str, Value)],
) -> Result<(), String> {
    for (column, value) in headers {
        if !crate::edit_settlement_recovery::EDIT_HEADER_FIELDS
            .iter()
            .any(|(_, known)| known == column)
        {
            continue;
        }
        let bound = crate::edit_settlement_recovery::bind_canonical_value(value);
        conn.execute(
            &format!("UPDATE orders SET {column}=?1 WHERE id=?2 AND organization_id=?3"),
            params![bound, order, organization],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The request body the newest queued `table`/`record` row would send now,
/// without claiming or acknowledging it.
#[cfg(test)]
pub(crate) fn request_body_for_test(
    conn: &Connection,
    table: &str,
    record: &str,
) -> Result<Value, String> {
    let item=conn.query_row("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE table_name=?1 AND record_id=?2 ORDER BY rowid DESC LIMIT 1",
        params![table,record],map_internal_queue_item).map_err(|error|error.to_string())?;
    match prepare_request(conn, &item)? {
        RequestPreparation::Ready(spec) => spec
            .body
            .map(|body| serde_json::from_str::<Value>(&body).map_err(|error| error.to_string()))
            .unwrap_or(Ok(Value::Null)),
        other => Err(format!("Unexpected test request: {other:?}")),
    }
}

#[cfg(test)]
pub(crate) fn apply_ack_for_test(
    conn: &Connection,
    table: &str,
    record: &str,
    response: &Value,
) -> Result<Value, String> {
    let mut item=conn.query_row("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE table_name=?1 AND record_id=?2",
        params![table,record],map_internal_queue_item).map_err(|error|error.to_string())?;
    item.claim_generation += 1;
    item.status = "processing".into();
    conn.execute(
        "UPDATE parity_sync_queue SET status='processing',claim_generation=?1 WHERE id=?2",
        params![item.claim_generation, item.id],
    )
    .map_err(|error| error.to_string())?;
    let body = match prepare_request(conn, &item)? {
        RequestPreparation::Ready(spec) => spec
            .body
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .unwrap_or(Value::Null),
        other => return Err(format!("Unexpected test request: {other:?}")),
    };
    with_live_generic_claim(conn, &item, |conn| {
        apply_success(conn, &item, Some(response))?;
        mark_success(conn, &item.id, item.claim_generation)
    })?
    .ok_or("Test ACK lost its claim")?;
    Ok(body)
}

/// The create acknowledgement carries the server's row, whose VAT is the
/// order's canonical VAT (07/10/2026). The till adopts it while no later local
/// change of the order waits to sync: a queued edit means the row answers an
/// older version of the order, and the edit's own acknowledgement or the next
/// pull brings the VAT of the current one.
fn adopt_insert_ack_vat(conn: &Connection, item: &SyncQueueItem, response: Option<&Value>) {
    let Some(created) = response
        .and_then(|answer| answer.get("data"))
        .filter(|data| data.is_object())
    else {
        return;
    };
    let later_local_change: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM parity_sync_queue
                WHERE table_name = 'orders' AND record_id = ?1 AND id <> ?2
                  AND status IN ('pending', 'processing', 'failed', 'conflict'))",
            params![item.record_id, item.id],
            |row| row.get(0),
        )
        .unwrap_or(true);
    if !later_local_change {
        crate::fiscal::greece_vat::adopt_server_order_vat(conn, &item.record_id, created);
    }
}

pub(crate) fn enqueue_table_transfer_batch(
    conn: &Connection,
    inputs: &[EnqueueInput],
) -> Result<Vec<String>, String> {
    if inputs.is_empty() || inputs.len() > 128 {
        return Err("Invalid table transfer batch".into());
    }
    let scope = crate::table_session_cache::current_scope(conn)?;
    let source = &inputs[0].record_id;
    let first: Value = serde_json::from_str(&inputs[0].data).map_err(|error| error.to_string())?;
    let batch = first["client_batch_id"]
        .as_str()
        .filter(|batch| !batch.trim().is_empty())
        .ok_or("Table batch identity required")?;
    let mut events = std::collections::HashSet::new();
    let mut normalized = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        if input.table_name != "restaurant_table_session_item_transfers"
            || input.operation != "INSERT"
            || input.module_type.as_deref() != Some("table_service")
            || input.organization_id != scope.organization
            || input.record_id != *source
        {
            return Err("Invalid table batch scope".into());
        }
        let mut payload: Value =
            serde_json::from_str(&input.data).map_err(|error| error.to_string())?;
        if payload["client_batch_id"].as_str() != Some(batch)
            || payload["client_batch_index"].as_u64() != Some(index as u64)
            || payload["source_session_id"].as_str() != Some(source)
        {
            return Err("Invalid table batch order".into());
        }
        let event = payload["client_event_id"]
            .as_str()
            .filter(|event| !event.trim().is_empty())
            .ok_or("Table event required")?;
        if !events.insert(event.to_string()) {
            return Err("Duplicate table batch event".into());
        }
        let object = payload.as_object_mut().ok_or("Invalid table batch body")?;
        if object.keys().any(|key| {
            let key = key.to_ascii_lowercase();
            key.contains("pin")
                || key.contains("approval")
                || key.contains("token")
                || key.contains("secret")
        }) {
            return Err("TABLE_MUTATION_SENSITIVE_BODY_REFUSED".into());
        }
        for (key, value) in [
            ("organization_id", &scope.organization),
            ("organizationId", &scope.organization),
            ("branch_id", &scope.branch),
            ("branchId", &scope.branch),
            ("terminal_id", &scope.terminal),
            ("terminalId", &scope.terminal),
        ] {
            object.insert(key.into(), Value::String(value.clone()));
        }
        let mut input = input.clone();
        input.data = payload.to_string();
        normalized.push(input);
    }
    retry_transaction(conn, |conn| {
        quarantine_existing_refused_table_batches(conn)?;
        require_table_mutations_resolved(conn, &scope.organization, source)?;
        for input in &normalized {
            let payload: Value =
                serde_json::from_str(&input.data).map_err(|error| error.to_string())?;
            require_table_mutation_targets_resolved(
                conn,
                &scope.organization,
                source,
                payload["target_table_id"].as_str(),
            )?;
        }
        normalized
            .iter()
            .map(|input| enqueue(conn, input))
            .collect()
    })
}

fn apply_table_mutation_answer(
    conn: &Connection,
    item: &SyncQueueItem,
    response: &Value,
) -> Result<(), String> {
    if response.get("success").and_then(Value::as_bool) == Some(false) {
        return Err("Table mutation answer refused".into());
    }
    let answer = response.get("data").unwrap_or(response);
    let sessions: Vec<&Value> = if item.table_name == "restaurant_table_session_item_transfers" {
        vec![
            answer
                .get("source_session")
                .ok_or("Missing source check acknowledgement")?,
            answer
                .get("target_session")
                .ok_or("Missing target check acknowledgement")?,
        ]
    } else {
        vec![answer
            .get("session")
            .ok_or("Missing check acknowledgement")?]
    };
    let scope = crate::table_session_cache::current_scope(conn)?;
    if scope.organization != item.organization_id {
        return Err("Table acknowledgement scope changed".into());
    }
    if is_uuid(&item.record_id) && sessions[0]["id"].as_str() != Some(item.record_id.as_str()) {
        return Err("Table acknowledgement source changed".into());
    }
    let mut source_adopted = false;
    for (index, session) in sessions.iter().enumerate() {
        if session["organization_id"].as_str() != Some(scope.organization.as_str())
            || session["branch_id"].as_str() != Some(scope.branch.as_str())
            || session["snapshot_revision"]
                .as_i64()
                .is_none_or(|revision| revision < 0)
        {
            return Err("Table acknowledgement snapshot unavailable".into());
        }
        if session
            .get("active_order_id")
            .is_some_and(|order| !order.is_null())
        {
            let adopted = crate::table_session_cache::save(conn, session)?;
            if index == 0 {
                source_adopted = adopted;
            }
        }
    }
    // A target projection never replaces the complete parent or its ownership.
    // A delayed original ACK can resolve its journal while a newer snapshot
    // already owns the local identity. Never regress that identity on replay.
    if source_adopted {
        apply_table_session_snapshot(conn, sessions[0])?;
    }
    conn.execute_batch("CREATE TABLE IF NOT EXISTS table_mutation_receipts_v1 (queue_id TEXT PRIMARY KEY,organization_id TEXT NOT NULL,original_json TEXT NOT NULL,response_json TEXT NOT NULL,acknowledged_at TEXT NOT NULL);")
        .map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT OR REPLACE INTO table_mutation_receipts_v1 VALUES(?1,?2,?3,?4,?5)",
        params![
            item.id,
            scope.organization,
            item.data,
            response.to_string(),
            Utc::now().to_rfc3339()
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

// Replace only the root revision token. Re-serializing the document could
// change other bytes in a frozen request (including customer text or numbers).
fn bind_expected_version_bytes(data: &str, version: i64) -> Result<String, String> {
    let bytes = data.as_bytes();
    let mut depth = 0;
    let mut cursor = 0;
    let mut revision = None;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b'"' => {
                let start = cursor;
                cursor += 1;
                while cursor < bytes.len() {
                    if bytes[cursor] == b'\\' {
                        cursor += 2;
                    } else if bytes[cursor] == b'"' {
                        break;
                    } else {
                        cursor += 1;
                    }
                }
                if depth == 1
                    && serde_json::from_str::<String>(&data[start..=cursor])
                        .is_ok_and(|key| key == "expected_version")
                {
                    let mut value_start = cursor + 1;
                    while bytes.get(value_start).is_some_and(u8::is_ascii_whitespace) {
                        value_start += 1;
                    }
                    if bytes.get(value_start) == Some(&b':') {
                        value_start += 1;
                        while bytes.get(value_start).is_some_and(u8::is_ascii_whitespace) {
                            value_start += 1;
                        }
                        let mut end = value_start;
                        while bytes
                            .get(end)
                            .is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b',' | b'}'))
                        {
                            end += 1;
                        }
                        if revision.replace(value_start..end).is_some() {
                            return Err("Duplicate queued expected_version".into());
                        }
                    }
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    let span = revision.ok_or("Queued expected_version is missing")?;
    let mut bound = data.to_owned();
    bound.replace_range(span, &version.to_string());
    Ok(bound)
}

/// The create answer is the first canonical base for edits made before it.
/// Called inside the create acknowledgement transaction, before its identity
/// is installed. Never advance a proven original or touch a parked request.
pub(crate) fn acknowledge_created_order_version(
    conn: &Connection,
    order_id: &str,
    response: Option<&Value>,
) -> Result<(), String> {
    let Some(version) = response
        .and_then(|answer| {
            answer
                .pointer("/data/version")
                .or_else(|| answer.get("version"))
        })
        .and_then(Value::as_i64)
        .filter(|version| *version > 0)
    else {
        return Ok(());
    };
    let context: Option<(Option<i64>, Option<String>)> = conn
        .query_row(
            "SELECT remote_version,organization_id FROM orders WHERE id=?1",
            [order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((previous, organization)) = context else {
        return Ok(());
    };
    // A replayed create must not rebind an already sent edit or roll back a
    // canonical version subsequently learned from an edit acknowledgement.
    if previous.is_some() {
        return Ok(());
    }
    let organization =
        organization.or_else(|| db::get_setting(conn, "terminal", "organization_id"));
    let mut statement = conn.prepare(
        "SELECT id,data FROM parity_sync_queue q WHERE table_name='orders' AND operation='UPDATE'
           AND record_id=?1 AND status='pending' AND COALESCE(module_type,'')<>'repairs'
           AND organization_id=?2
           AND NOT EXISTS(SELECT 1 FROM parity_sync_set_aside s WHERE s.queue_id=q.id)
           AND NOT EXISTS(SELECT 1 FROM recovery_action_log a WHERE a.id='order-create-base:'||q.id)",
    ).map_err(|e|e.to_string())?;
    let rows = statement
        .query_map(params![order_id, organization], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    for (queue_id, data) in rows {
        let Ok(payload) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if payload.get("header_edit_original").is_some() {
            continue;
        }
        let marked = payload.get("base_before_create") == Some(&Value::Bool(true));
        let event = string_field(&payload, &["client_event_id"])
            .is_some_and(|event| !event.trim().is_empty());
        let eligible = if marked {
            event
                && (payload["expected_version"].is_null()
                    || is_identified_order_edit_payload(&payload))
                && payload.get("items").is_none()
                && payload.get("settlement_context").is_none()
        } else {
            payload.get("base_before_create").is_none()
                && is_identified_order_edit_payload(&payload)
                && has_only_order_header_keys(&payload)
        };
        if !eligible {
            continue;
        }
        let bound = bind_expected_version_bytes(&data, version)?;
        conn.execute(
            "UPDATE parity_sync_queue SET data=?1 WHERE id=?2 AND status='pending' AND data=?3",
            params![bound, queue_id, data],
        )
        .map_err(|e| e.to_string())?;
        conn.execute("INSERT INTO recovery_action_log(id,action_id,issue_code,entity_type,entity_id,order_id,success,payload_json,created_at)
            VALUES(?1,'bind_order_create_base','ORDER_CREATE_BASE_BOUND','sync_queue',?2,?3,1,?4,?5)",
            params![format!("order-create-base:{queue_id}"),queue_id,order_id,
                serde_json::json!({"queueId":queue_id,"oldVersion":payload["expected_version"],"newVersion":version}).to_string(),Utc::now().to_rfc3339()])
            .map_err(|e|e.to_string())?;
    }
    conn.execute(
        "UPDATE orders SET remote_version=?1 WHERE id=?2 AND remote_version IS NULL",
        params![version, order_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn apply_success(
    conn: &Connection,
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> Result<(), String> {
    let now = Utc::now().to_rfc3339();

    match item.table_name.as_str() {
        "staff_shifts" if item.operation == "INSERT" => {
            crate::db::delete_setting(conn, "order_create_500", &item.id)?;
        }
        "reservations" => {
            let remote = response
                .and_then(|v| {
                    v.get("reservation")
                        .or_else(|| v.pointer("/data/reservation"))
                })
                .ok_or("RESERVATION_ACK_MISSING")?;
            let remote_id = remote
                .get("id")
                .and_then(Value::as_str)
                .ok_or("RESERVATION_ACK_MISSING")?;
            let branch = remote
                .get("branch_id")
                .and_then(Value::as_str)
                .ok_or("RESERVATION_ACK_SCOPE_MISSING")?;
            if remote.get("organization_id").and_then(Value::as_str)
                != Some(item.organization_id.as_str())
            {
                return Err("RESERVATION_ACK_SCOPE_MISMATCH".into());
            }
            let mut doc: Value = conn
                .query_row(
                    "SELECT data FROM reservation_local_identity WHERE
              (local_id=?1 OR server_id=?1) AND organization_id=?2 AND branch_id=?3",
                    params![item.record_id, item.organization_id, branch],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| e.to_string())?
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_else(|| remote.clone());
            // A parked conflict is a kept draft, not a newer edit to preserve.
            let has_followups: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE organization_id=?1
              AND table_name='reservations' AND record_id IN (?2,?3) AND id<>?4
              AND status<>'conflict')",
                    params![item.organization_id, item.record_id, remote_id, item.id],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if !has_followups {
                doc = remote.clone();
            }
            // Preserve newer queued edits while installing the canonical identity.
            doc["id"] = serde_json::json!(remote_id);
            if let Some(number) = remote.get("reservation_number") {
                doc["reservation_number"] = number.clone();
            }
            conn.execute(
                "UPDATE reservation_local_identity SET server_id=?1,data=?2 WHERE
              (local_id=?3 OR server_id=?3) AND organization_id=?4 AND branch_id=?5",
                params![
                    remote_id,
                    doc.to_string(),
                    item.record_id,
                    item.organization_id,
                    branch
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        "orders" => {
            if item.operation == "UPDATE" {
                if let Ok(payload) = serde_json::from_str::<Value>(&item.data) {
                    if payload.get("items").is_some() {
                        crate::db::delete_setting(conn, "order_edit_replay", &item.id)?;
                    }
                    if let (Some(answer), Some(sent)) = (response, order_change_status(&payload)) {
                        adopt_ignored_order_status(conn, &item.record_id, &sent, answer)?;
                    }
                }
            }
            if apply_edit_settlement_ack(conn, item, response, &now)?
                || apply_header_edit_ack(conn, item, response, &now)?
            {
                return Ok(());
            }
            let response_customer_id = extract_response_string(
                response,
                &[
                    "data.customer_id",
                    "data.customerId",
                    "data.customer.id",
                    "customer_id",
                    "customerId",
                    "customer.id",
                ],
            );
            let response_delivery_address_id = extract_response_string(
                response,
                &[
                    "data.delivery_address_id",
                    "data.deliveryAddressId",
                    "delivery_address_id",
                    "deliveryAddressId",
                ],
            );
            let response_delivery_latitude = extract_response_number(
                response,
                &[
                    "data.delivery_latitude",
                    "data.deliveryLatitude",
                    "delivery_latitude",
                    "deliveryLatitude",
                ],
            );
            let response_delivery_longitude = extract_response_number(
                response,
                &[
                    "data.delivery_longitude",
                    "data.deliveryLongitude",
                    "delivery_longitude",
                    "deliveryLongitude",
                ],
            );
            let response_delivery_address_fingerprint = extract_response_string(
                response,
                &[
                    "data.delivery_address_fingerprint",
                    "data.deliveryAddressFingerprint",
                    "delivery_address_fingerprint",
                    "deliveryAddressFingerprint",
                ],
            );
            let response_delivery_zone_id = extract_response_string(
                response,
                &[
                    "data.delivery_zone_id",
                    "data.deliveryZoneId",
                    "delivery_zone_id",
                    "deliveryZoneId",
                ],
            );

            if item.operation == "INSERT" {
                let remote_id = created_order_id(response).ok_or("ORDER_CREATE_ACK_MISSING")?;
                acknowledge_created_order_version(conn, &item.record_id, response)?;
                conn.execute(
                    "UPDATE orders
                     SET sync_status = 'synced',
                         last_synced_at = ?1,
                         supabase_id = COALESCE(NULLIF(supabase_id, ''), ?2),
                         customer_id = COALESCE(?3, customer_id),
                         delivery_address_id = COALESCE(?4, delivery_address_id),
                         delivery_latitude = COALESCE(?5, delivery_latitude),
                         delivery_longitude = COALESCE(?6, delivery_longitude),
                         delivery_address_fingerprint = COALESCE(?7, delivery_address_fingerprint),
                         delivery_zone_id = COALESCE(?8, delivery_zone_id),
                         updated_at = ?1
                     WHERE id = ?9",
                    params![
                        now,
                        remote_id,
                        response_customer_id,
                        response_delivery_address_id,
                        response_delivery_latitude,
                        response_delivery_longitude,
                        response_delivery_address_fingerprint,
                        response_delivery_zone_id,
                        item.record_id.as_str()
                    ],
                )
                .map_err(|e| format!("sync_queue apply_success order insert: {e}"))?;
                if let Some(response) = response {
                    sync::persist_room_charge_response(conn, &item.record_id, response)?;
                }
                adopt_insert_ack_vat(conn, item, response);
                project_insert_ack_lines(conn, item, response)?;
                sync::promote_payments_for_order(conn, item.record_id.as_str());
                if item.attempts > 0 {
                    crate::db::delete_setting(conn, "order_create_500", &item.id)?;
                }
                wake_rows_waiting_for_order_create(conn, item.record_id.as_str())?;
            } else {
                conn.execute(
                    "UPDATE orders
                     SET sync_status = CASE WHEN EXISTS (
                            SELECT 1 FROM parity_sync_queue WHERE table_name='orders'
                            AND record_id=?8 AND id<>?9 AND status IN ('pending','processing','failed','conflict')
                         ) OR EXISTS (
                            SELECT 1 FROM sync_queue WHERE entity_type='order' AND entity_id=?8
                            AND status IN ('pending','in_progress','queued_remote','deferred','failed')
                         ) THEN 'pending' ELSE 'synced' END,
                         last_synced_at = ?1,
                         customer_id = COALESCE(?2, customer_id),
                         delivery_address_id = COALESCE(?3, delivery_address_id),
                         delivery_latitude = COALESCE(?4, delivery_latitude),
                         delivery_longitude = COALESCE(?5, delivery_longitude),
                         delivery_address_fingerprint = COALESCE(?6, delivery_address_fingerprint),
                         delivery_zone_id = COALESCE(?7, delivery_zone_id)
                     WHERE id = ?8",
                    params![
                        now,
                        response_customer_id,
                        response_delivery_address_id,
                        response_delivery_latitude,
                        response_delivery_longitude,
                        response_delivery_address_fingerprint,
                        response_delivery_zone_id,
                        item.record_id, item.id.as_str()
                    ],
                )
                .map_err(|e| format!("sync_queue apply_success order update: {e}"))?;
            }
        }
        "payments" => {
            let remote_payment_id =
                extract_response_string(response, &["payment_id", "id", "data.id"]);
            if crate::payment_review::response_reports_already_paid(response) {
                // The server did NOT record this payment: the order was
                // already fully paid by other money, and `payment_id` names
                // THAT payment. Linking our row to it made one server payment
                // two local rows (B1, fix review 30/09/2026). The row is set
                // aside for review instead; the next sync pass mirrors the
                // order's server payments (`restore_ledgers_after_set_aside`).
                let outcome = sync::acknowledge_already_paid(
                    conn,
                    item.record_id.as_str(),
                    remote_payment_id.as_deref(),
                    now.as_str(),
                    response.unwrap_or(&Value::Null),
                )?;
                if let crate::payment_review::SetAsideOutcome::StatusUnavailable { .. } = outcome {
                    // Never linked, never counted as synced: held failed so
                    // the closeout gate names it for support.
                    crate::payment_review::hold_payment_unlinked(
                        conn,
                        item.record_id.as_str(),
                        now.as_str(),
                    )?;
                }
            } else {
                let sent = serde_json::from_str::<Value>(&item.data)
                    .map_err(|error| format!("parse acknowledged payment tender: {error}"))?;
                sync::mark_local_payment_applied_if_tender_unchanged(
                    conn,
                    item.record_id.as_str(),
                    now.as_str(),
                    remote_payment_id.as_deref(),
                    &sent,
                )?;
            }
        }
        "staff_order_cash_returns" => {
            conn.execute(
                "UPDATE staff_order_cash_returns SET sync_status='synced' WHERE id=?1",
                [&item.record_id],
            )
            .map_err(|error| error.to_string())?;
        }
        "payment_adjustments" => {
            conn.execute(
                "UPDATE payment_adjustments
                 SET sync_state = 'applied',
                     sync_retry_count = 0,
                     sync_last_error = NULL,
                     sync_next_retry_at = NULL,
                     updated_at = ?1
                 WHERE id = ?2",
                params![now, item.record_id.as_str()],
            )
            .map_err(|e| format!("sync_queue apply_success adjustment: {e}"))?;

            let payload = serde_json::from_str::<Value>(&item.data)
                .unwrap_or_else(|_| Value::Object(Map::new()));
            if let Some(id) = payload
                .pointer("/staff_cash_return/id")
                .and_then(Value::as_str)
            {
                conn.execute("UPDATE staff_order_cash_returns SET sync_status='synced' WHERE id=?1 AND adjustment_id=?2",params![id,item.record_id]).map_err(|error|error.to_string())?;
            }
            let adjustment_type =
                string_field(&payload, &["adjustmentType", "adjustment_type"]).unwrap_or_default();
            if adjustment_type.eq_ignore_ascii_case("void") {
                if let Some(payment_id) = string_field(&payload, &["paymentId", "payment_id"]) {
                    let _ = conn.execute(
                        "UPDATE order_payments
                         SET sync_status = 'synced',
                             sync_retry_count = 0,
                             sync_last_error = NULL,
                             sync_next_retry_at = NULL,
                             updated_at = ?1
                         WHERE id = ?2",
                        params![now, payment_id],
                    );
                }
            }
        }
        "z_reports" => {
            conn.execute(
                "UPDATE z_reports
                 SET sync_state = 'applied',
                     sync_retry_count = 0,
                     sync_last_error = NULL,
                     sync_next_retry_at = NULL,
                     updated_at = ?1
                 WHERE id = ?2",
                params![now, item.record_id.as_str()],
            )
            .map_err(|e| format!("sync_queue apply_success z_report: {e}"))?;
        }
        "customer_addresses" => {
            update_customer_address_cache_after_sync(conn, item, response)?;
        }
        "customers" => {
            remap_synced_local_customer(conn, item, response)?;
        }
        "appointments" => remap_synced_appointment(conn, item, response)?,
        "driver_earnings" | "driver_earning" => {
            if item.operation != "DELETE" {
                let remote_id = response
                    .and_then(|value| value.get("results"))
                    .and_then(Value::as_array)
                    .and_then(|rows| rows.first())
                    .and_then(|result| {
                        result
                            .get("server_id")
                            .or_else(|| result.get("supabase_id"))
                            .and_then(Value::as_str)
                    })
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| item.record_id.clone());
                let _ = conn.execute(
                    "UPDATE driver_earnings
                     SET supabase_id = ?1,
                         updated_at = ?2
                     WHERE id = ?3",
                    params![remote_id, now, item.record_id.as_str()],
                );
            }
        }
        "restaurant_table_sessions" => {
            if let Some(response) = response {
                if item.operation == "UPDATE" && is_uuid(&item.record_id) {
                    apply_table_mutation_answer(conn, item, response)?;
                } else {
                    apply_table_session_snapshot(conn, response)?;
                }
            }
            // Capture the remote (Supabase) session UUID minted by the open
            // INSERT and persist it onto the related local order so a later
            // close/update row keyed by `local-table-session:{localOrderId}`
            // can resolve the real UUID instead of replaying the local
            // placeholder (which admin rejects with HTTP 500). Only the INSERT
            // mints a new id; UPDATE/DELETE responses carry no new mapping.
            if item.operation == "INSERT" {
                let remote_session_id = extract_response_string(
                    response,
                    &[
                        "session.id",
                        "data.session.id",
                        "data.id",
                        "session_id",
                        "sessionId",
                        "id",
                    ],
                )
                .filter(|candidate| is_uuid(candidate));

                if let Some(remote_session_id) = remote_session_id {
                    let payload = serde_json::from_str::<Value>(&item.data)
                        .unwrap_or_else(|_| Value::Object(Map::new()));
                    let local_order_id = string_field(
                        &payload,
                        &[
                            "active_order_client_id",
                            "activeOrderClientId",
                            "client_order_id",
                            "clientOrderId",
                            "order_id",
                            "orderId",
                            "active_order_id",
                            "activeOrderId",
                        ],
                    );

                    if let Some(local_order_id) = local_order_id {
                        // Conservative: only fill an empty mapping or replace a
                        // local placeholder; never clobber an existing UUID.
                        conn.execute(
                            "UPDATE orders
                             SET table_session_id = ?1,
                                 updated_at = ?2
                             WHERE id = ?3
                               AND (
                                 table_session_id IS NULL
                                 OR TRIM(table_session_id) = ''
                                 OR table_session_id LIKE 'local-table-session:%'
                               )",
                            params![remote_session_id, now, local_order_id],
                        )
                        .map_err(|e| {
                            format!("sync_queue apply_success table_session insert: {e}")
                        })?;
                    }
                }
            }
        }
        "restaurant_table_session_item_transfers" => {
            apply_table_mutation_answer(
                conn,
                item,
                response.ok_or("Missing table transfer acknowledgement")?,
            )?;
        }
        "loyalty_transactions" => {
            // Wave 5 Session 6: mirror legacy `sync_loyalty_items`
            // (sync.rs:12875) which flipped `sync_state='applied'` on
            // success. Without this case, successfully-synced loyalty
            // rows would silently remain `sync_state='pending'` and
            // parity gates would keep surfacing them as unsynced.
            conn.execute(
                "UPDATE loyalty_transactions
                 SET sync_state = 'applied'
                 WHERE id = ?1",
                params![item.record_id.as_str()],
            )
            .map_err(|e| format!("sync_queue apply_success loyalty_transaction: {e}"))?;
        }
        _ => {}
    }

    Ok(())
}

fn is_replay_conflict_response(status: u16, response_body: &str, item: &SyncQueueItem) -> bool {
    // The default-address write gate's advisory-lock retry and unique-index
    // conflict are not optimistic-concurrency version conflicts: treating
    // them as one here would auto-resolve via `mark_success` without the
    // write ever landing. Let them fall through to the generic failure path
    // below so the bounded recovery probe (not blind success) owns retries.
    if item.table_name == "customer_addresses"
        && is_customer_address_default_write_conflict_error(response_body)
    {
        return false;
    }

    if status == 409 {
        return true;
    }
    if status == 429 || !(400..500).contains(&status) {
        return false;
    }
    if matches!(item.table_name.as_str(), "payments" | "payment_adjustments")
        && sync::is_payment_total_conflict_error(response_body)
    {
        return false;
    }

    let lower = response_body.to_ascii_lowercase();
    let conflict_language = status == 412
        || lower.contains("version conflict")
        || lower.contains("version mismatch")
        || lower.contains("stale version")
        || lower.contains("expected_version")
        || lower.contains("expected version")
        || lower.contains("optimistic lock")
        || lower.contains("updated by another terminal")
        || lower.contains("already changed");
    if !conflict_language {
        return false;
    }

    matches!(
        item.table_name.as_str(),
        "orders"
            | "menu_categories"
            | "menu_subcategories"
            | "menu_ingredients"
            | "menu_combos"
            | "products"
            | "rooms"
            | "branch_settings"
            | "terminal_settings"
            | "local_settings"
    ) || matches!(
        item.module_type.as_str(),
        "orders" | "catalog" | "settings" | "operations"
    )
}

/// What a 2xx answer says about the one item a per-item endpoint carried.
///
/// `/api/pos/financial/sync` answers `207` with `results[0].success = false`
/// for every refused item except the remote-handover lock (503), and
/// `/api/pos/shifts/sync` answers `207` with `results[].status = 'error'`.
/// Treating the 2xx envelope as the acknowledgement deleted those rows as
/// synced: the money never reached the server and nobody saw it (06/10/2026).
/// Android parity: `SyncService.syncFinancialRecordViaAdmin`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ItemAcknowledgement {
    /// Not a per-item endpoint: the 2xx envelope is the acknowledgement.
    NotPerItem,
    /// The item's own result confirms it.
    Confirmed,
    /// Refused for now (lock, serialization, a parent not on the server
    /// yet, no per-item result): `code` is the stored transient code.
    Retryable { code: String },
    /// Refused: `reason` is the stored reason. `frozen` names a write against
    /// a shift a remote close froze, which parks as a conflict.
    Rejected { reason: String, frozen: bool },
}

impl ItemAcknowledgement {
    fn acknowledges(&self) -> bool {
        matches!(self, Self::NotPerItem | Self::Confirmed)
    }
}

fn created_order_id(response: Option<&Value>) -> Option<String> {
    extract_response_string(response, &["data.id", "data.order_id", "order_id", "id"])
}

fn per_item_acknowledgement(item: &SyncQueueItem, response: Option<&Value>) -> ItemAcknowledgement {
    match item.table_name.as_str() {
        // An interrupted create can have committed. Replay the original identity.
        "orders" if item.operation == "INSERT" && created_order_id(response).is_none() => {
            missing_item_result()
        }
        "payments" if crate::payment_review::response_reports_already_paid(response) => {
            ItemAcknowledgement::Confirmed
        }
        "payments" | "payment_adjustments" | "z_reports" => {
            let success = response
                .and_then(|body| body.get("success"))
                .and_then(Value::as_bool);
            let confirmed = match item.table_name.as_str() {
                "payments" => {
                    extract_response_string(response, &["payment_id", "id", "data.id"]).is_some()
                }
                "payment_adjustments" => {
                    extract_response_string(response, &["adjustment_id"]).is_some()
                }
                // Older servers confirm a Z with just the success flag.
                _ => success == Some(true),
            };
            if confirmed && success != Some(false) {
                ItemAcknowledgement::Confirmed
            } else {
                missing_item_result()
            }
        }
        "driver_earnings" | "driver_earning" | "shift_expenses" | "staff_payments" => {
            financial_item_acknowledgement(item, response)
        }
        "staff_shifts" => shift_item_acknowledgement(item, response),
        _ => ItemAcknowledgement::NotPerItem,
    }
}

fn missing_item_result() -> ItemAcknowledgement {
    ItemAcknowledgement::Retryable {
        code: format!("{PARITY_ITEM_RETRYABLE}:ITEM_RESULT_MISSING"),
    }
}

fn response_results(response: Option<&Value>) -> Option<&Vec<Value>> {
    response
        .and_then(|body| {
            body.get("results")
                .or_else(|| body.pointer("/data/results"))
        })
        .and_then(Value::as_array)
        .filter(|results| !results.is_empty())
}

fn result_text(result: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| result.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// Financial items: the request carries exactly this row, so its own
/// `results[]` entry must say `success: true`.
fn financial_item_acknowledgement(
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> ItemAcknowledgement {
    let Some(results) = response_results(response) else {
        return missing_item_result();
    };
    let own = results
        .iter()
        .find(|result| result_text(result, &["entity_id"]).as_deref() == Some(&item.record_id));
    let Some(result) = own.or_else(|| (results.len() == 1).then(|| &results[0])) else {
        return missing_item_result();
    };
    let status = result_text(result, &["status"]).map(|value| value.to_ascii_lowercase());
    let confirmed = match result.get("success").and_then(Value::as_bool) {
        Some(success) => success,
        // An older answer without `success`: its status decides.
        None => matches!(status.as_deref(), Some("ok" | "skipped")),
    };
    if confirmed {
        return ItemAcknowledgement::Confirmed;
    }
    classify_item_failure(
        result.get("retryable").and_then(Value::as_bool),
        result_text(result, &["code"]),
        result_text(result, &["message", "error"]),
    )
}

// Rebuilt closes carry the frozen cents. The first checkout sends only the decimal fields.
fn ordinary_drawer_correction(body: &Value) -> bool {
    body["checkOutTime"].is_string()
        && body["cashDrawer"].is_object()
        && body["closingCash"].is_number()
        && (body["updatedAt"].is_string()
            || (body["closing_cash_cents"].is_i64() && body["expected_cash_cents"].is_i64()))
}

// Run under the live claim, after the protected gift dispatcher. Keep all revisions in order.
fn prepare_drawer_revisions(conn: &Connection, item: &SyncQueueItem) -> Result<String, String> {
    let sent: Value = serde_json::from_str(&item.data).map_err(|e| e.to_string())?;
    if !ordinary_drawer_correction(&sent) {
        return Ok(item.data.clone());
    }
    let projection: Option<(i64, i64, i64)> = conn.query_row(
        "SELECT repair_projection_version, CAST(ROUND(repair_cash_sales*100) AS INTEGER), closing_cash_amount_cents
         FROM staff_shifts WHERE id=?1 AND status='closed' AND repair_projection_synced_at IS NOT NULL
           AND repair_projection_version>0 AND closing_cash_amount_cents IS NOT NULL",
        [&item.record_id], |r| Ok((r.get(0)?, r.get::<_,i64>(1)?, r.get(2)?)),
    ).optional().map_err(|e| e.to_string())?;
    let parse = |v: &Value| {
        v.as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    };
    let newer = projection.filter(|(version, _, count)| {
        sent["repair_projection_version"]
            .as_i64()
            .is_some_and(|v| v < *version)
            && sent["closing_cash_cents"].as_i64() == Some(*count)
    });
    let mut stmt = conn.prepare(
        "SELECT id,data FROM parity_sync_queue
         WHERE table_name='staff_shifts' AND operation='UPDATE' AND record_id=?1 AND organization_id=?2
           AND (id=?3 OR status='pending') AND id NOT LIKE 'gift-close-correction:%'
           AND json_type(CASE WHEN json_valid(data) THEN data END,'$.cashDrawer')='object'
           AND rowid >= (SELECT rowid FROM parity_sync_queue WHERE id=?3) ORDER BY rowid"
    ).map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query_map(
            params![item.record_id, item.organization_id, item.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .map_err(|e| e.to_string())?
        .map(|row| {
            let (key, raw) = row.map_err(|e| e.to_string())?;
            Ok((
                key,
                serde_json::from_str::<Value>(&raw).map_err(|e| e.to_string())?,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut result = item.data.clone();
    let mut previous = parse(&sent["checkOutTime"]);
    let mut rewrite = false;
    let latest = rows
        .iter()
        .filter_map(|(_, b)| parse(&b["updatedAt"]))
        .max()
        .max(chrono::DateTime::parse_from_rfc3339(&item.created_at).ok());
    for (key, body) in &mut rows {
        if !ordinary_drawer_correction(body) {
            continue;
        }
        let at = parse(&body["updatedAt"]);
        rewrite |= newer.is_some()
            || at.is_none_or(|at| {
                at.timestamp_subsec_nanos() % 1000 != 0
                    || previous.is_some_and(|last| at.timestamp_micros() <= last.timestamp_micros())
            });
        if !rewrite {
            previous = at;
            continue;
        }
        if let Some((version, cash, count)) = newer {
            let prior = body["repair_projection_version"]
                .as_i64()
                .ok_or("Missing repair revision")?;
            let delta = cash
                - body["repair_cash_sales_cents"]
                    .as_i64()
                    .ok_or("Missing repair cash")?;
            if prior > version
                || (prior == version && delta != 0)
                || body["closing_cash_cents"].as_i64() != Some(count)
            {
                return Err("Conflicting frozen drawer evidence".into());
            }
            let drawer = &mut body["cashDrawer"];
            let sales = drawer["totalCashSales"]
                .as_f64()
                .ok_or("Missing drawer sales")?;
            let sales = Cents::round_half_even(sales).as_i64() + delta;
            drawer["totalCashSales"] = Value::from(Cents::new(sales).to_f64_dp2());
            drawer["total_cash_sales_cents"] = Value::from(sales);
            let expected = body["expected_cash_cents"]
                .as_i64()
                .ok_or("Missing frozen expectation")?
                + delta;
            for (decimal, cents, amount) in [
                ("expectedAmount", "expected_amount_cents", expected),
                ("varianceAmount", "variance_amount_cents", count - expected),
            ] {
                body["cashDrawer"][decimal] = Value::from(Cents::new(amount).to_f64_dp2());
                body["cashDrawer"][cents] = Value::from(amount);
            }
            body["expectedCash"] = Value::from(Cents::new(expected).to_f64_dp2());
            body["expected_cash_cents"] = Value::from(expected);
            body["variance"] = Value::from(Cents::new(count - expected).to_f64_dp2());
            body["cash_variance_cents"] = Value::from(count - expected);
            body["repair_projection_version"] = Value::from(version);
            body["repair_cash_sales_cents"] = Value::from(cash);
        }
        let next = previous
            .max(latest)
            .unwrap_or_else(|| Utc::now().fixed_offset())
            + ChronoDuration::milliseconds(1);
        previous = Some(next);
        body["updatedAt"] = Value::from(next.to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
        let raw = body.to_string();
        conn.execute(
            "UPDATE parity_sync_queue SET data=?1 WHERE id=?2",
            params![raw, key.as_str()],
        )
        .map_err(|e| e.to_string())?;
        if key.as_str() == item.id.as_str() {
            result = raw;
        }
    }
    // A pre-upgrade correction can leave the queue before any new local write.
    if let Some(last) = previous {
        let saved = crate::db::read_setting_strict(conn, "drawer_revision", &item.record_id)?
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok());
        if saved.is_none_or(|at| at < last) {
            crate::db::set_setting(
                conn,
                "drawer_revision",
                &item.record_id,
                &last.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            )?;
        }
    }
    Ok(result)
}

// The same net may be two different drawers. Match both accepted snapshots.
fn matches_close_correction(payload: &Value, proof: &Value) -> bool {
    let instant = |value: &Value| {
        value
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    };
    let Some(at) = instant(&payload["updatedAt"]) else {
        return false;
    };
    let drawer = &payload["cashDrawer"];
    let counter = |field: &str| {
        drawer[field]
            .as_f64()
            .map(|amount| Cents::round_half_even(amount).as_i64())
    };
    ["close_state_at", "close_drawer_state_at"]
        .iter()
        .all(|key| instant(&proof[*key]) == Some(at))
        && proof["total_cash_sales_cents"]
            .as_i64()
            .is_some_and(|sales| Some(sales) == counter("totalCashSales"))
        && proof["total_refunds_cents"]
            .as_i64()
            .is_some_and(|returns| Some(returns) == counter("totalRefunds"))
        && (drawer.get("driverCashReturned").is_none()
            || (proof.get("driver_cash_returned_cents").is_none()
                && counter("driverCashReturned") == Some(0))
            || proof["driver_cash_returned_cents"]
                .as_i64()
                .is_some_and(|returned| Some(returned) == counter("driverCashReturned")))
        && (payload["repair_projection_version"].is_null()
            || (proof["repair_projection_version"] == payload["repair_projection_version"]
                && proof["repair_cash_sales_cents"] == payload["repair_cash_sales_cents"]
                && proof["expected_cents"] == payload["expected_cash_cents"]))
}

/// Every result of this shift must be ok or skipped.
fn shift_item_acknowledgement(
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> ItemAcknowledgement {
    let Some(results) = response_results(response) else {
        return missing_item_result();
    };
    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    let shift_id = string_field(&payload, &["shiftId", "shift_id"])
        .unwrap_or_else(|| item.record_id.trim().to_string());
    let own: Vec<&Value> = results
        .iter()
        .filter(|result| result_text(result, &["shift_id"]).as_deref() == Some(shift_id.as_str()))
        .collect();
    if own.is_empty() {
        return missing_item_result();
    }
    let correction = ordinary_drawer_correction(&payload);
    let unconfirmed = correction
        && (results.len() != 1 || !matches_close_correction(&payload, &own[0]["close_correction"]));
    let refused = own.into_iter().find(|result| {
        !matches!(
            result_text(result, &["status"])
                .map(|value| value.to_ascii_lowercase())
                .as_deref(),
            Some("ok" | "skipped")
        )
    });
    match refused {
        None if unconfirmed => ItemAcknowledgement::Retryable {
            code: format!("{PARITY_ITEM_RETRYABLE}:SHIFT_CLOSE_UNCONFIRMED"),
        },
        None => ItemAcknowledgement::Confirmed,
        Some(result) => classify_item_failure(
            result.get("retryable").and_then(Value::as_bool),
            result_text(result, &["code"]),
            result_text(result, &["message", "error"]),
        ),
    }
}

/// The notice of a shift the server refused over the person's open shift,
/// or a refused offline check-in (`code: OFFLINE_CHECK_IN_CONFLICT`).
fn shift_conflict_notice(
    item: &SyncQueueItem,
    response: Option<&Value>,
) -> Option<ShiftConflictNotice> {
    if item.table_name != "staff_shifts" {
        return None;
    }
    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    let shift_id = string_field(&payload, &["shiftId", "shift_id"])
        .unwrap_or_else(|| item.record_id.trim().to_string());
    let result = response_results(response)?.iter().find(|result| {
        result_text(result, &["shift_id"]).as_deref() == Some(shift_id.as_str())
            && !matches!(
                result_text(result, &["status"])
                    .map(|value| value.to_ascii_lowercase())
                    .as_deref(),
                Some("ok" | "skipped")
            )
    })?;
    let code = result_text(result, &["code"]).and_then(|code| bounded_parity_machine_code(&code));
    if code.as_deref() == Some(OFFLINE_CHECK_IN_CONFLICT) {
        let reason = result_text(result, &["reason"]).filter(|reason| {
            reason.len() <= 64
                && reason
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        return Some(ShiftConflictNotice {
            shift_id,
            code: OFFLINE_CHECK_IN_CONFLICT.to_string(),
            reason,
        });
    }
    is_shift_conflict_message(&result_text(result, &["message", "error"]).unwrap_or_default()).then(
        || ShiftConflictNotice {
            shift_id,
            code: SHIFT_CONFLICT.to_string(),
            reason: None,
        },
    )
}

/// Classify a refused item the way Android does: the server's own
/// `retryable` flag first; without one (shift results, older servers) its
/// code and sentence. A remote-handover lock is always retried; a frozen
/// remote-close snapshot never is.
fn classify_item_failure(
    retryable: Option<bool>,
    code: Option<String>,
    message: Option<String>,
) -> ItemAcknowledgement {
    let code = code.and_then(|code| bounded_parity_machine_code(&code));
    let message = message.unwrap_or_default();
    let frozen = code.as_deref() == Some(REMOTE_HANDOVER_SNAPSHOT_FROZEN)
        || message.contains(REMOTE_HANDOVER_SNAPSHOT_FROZEN);
    if frozen {
        let sentence = if message.trim().is_empty() {
            "The shift this record belongs to was closed on another device".to_string()
        } else {
            message
        };
        return ItemAcknowledgement::Rejected {
            reason: normalize_conflict_reason(&format!(
                "{SERVER_CONFLICT_PREFIX}_{REMOTE_HANDOVER_SNAPSHOT_FROZEN}: {sentence}"
            )),
            frozen: true,
        };
    }
    let lock_contention = code.as_deref() == Some(REMOTE_HANDOVER_RETRY_CODE)
        || message.contains(REMOTE_HANDOVER_RETRY_CODE);
    // Ω1: "the shift is not on the server yet" is always a wait, whatever
    // flag the answer carries.
    let shift_wait = code.as_deref().is_some_and(is_shift_wait_code);
    let retry = lock_contention
        || shift_wait
        || retryable.unwrap_or_else(|| item_failure_text_is_retryable(code.as_deref(), &message));
    if retry {
        return ItemAcknowledgement::Retryable {
            code: match code {
                Some(code) => format!("{PARITY_ITEM_RETRYABLE}:{code}"),
                None => PARITY_ITEM_RETRYABLE.to_string(),
            },
        };
    }
    let prefix = match code {
        Some(code) => format!("{PARITY_ITEM_REJECTED}:{code}"),
        None => PARITY_ITEM_REJECTED.to_string(),
    };
    let reason = if message.trim().is_empty() {
        prefix
    } else {
        format!("{prefix}: {message}")
    };
    ItemAcknowledgement::Rejected {
        reason: normalize_conflict_reason(&reason),
        frozen: false,
    }
}

/// Whether a refused item's code or sentence names a temporary condition:
/// lock contention, a serialization or deadlock retry, a parent not on the
/// server yet, or a transport or database-availability problem. Used only
/// when the answer carries no `retryable` flag.
fn item_failure_text_is_retryable(code: Option<&str>, message: &str) -> bool {
    if code.is_some_and(|code| {
        matches!(
            code,
            "REMOTE_HANDOVER_RETRY" | "40001" | "40P01" | "55P03" | "57P03" | "53300" | "TIMEOUT"
        ) || code.starts_with("08")
    }) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    [
        "remote_handover_retry",
        "retry later",
        "not found on backend",
        "not found on the backend",
        "could not serialize access",
        "deadlock detected",
        "could not obtain lock",
        "lock not available",
        "lock_not_available",
        "canceling statement due to",
        "timed out",
        "timeout",
        "connection refused",
        "connection reset",
        "connection terminated",
        "connection closed",
        "could not connect",
        "network error",
        "fetch failed",
        "econnreset",
        "socket hang up",
        "temporarily unavailable",
        "too many connections",
        "the database system is",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// A refusal of a write against a shift whose money a remote close froze
/// (typed by the server as `REMOTE_HANDOVER_SNAPSHOT_FROZEN`, from SQLSTATE
/// 23514). It never succeeds on a retry, so it is never retried and never
/// auto-resolved: it parks as a conflict that names it.
fn is_remote_handover_frozen_response(status: u16, response_body: &str) -> bool {
    if (200..300).contains(&status) {
        return false;
    }
    let Ok(body) = serde_json::from_str::<Value>(response_body) else {
        return false;
    };
    body.get("code").and_then(Value::as_str) == Some(REMOTE_HANDOVER_SNAPSHOT_FROZEN)
        || ["error", "message"].iter().any(|key| {
            body.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(REMOTE_HANDOVER_SNAPSHOT_FROZEN))
        })
}

fn is_parent_order_wait_response(status: u16, response_body: &str) -> bool {
    if status != 409 {
        return false;
    }

    let lower = response_body.to_ascii_lowercase();
    lower.contains("waiting for parent order sync")
        || lower.contains("parent order sync")
        || lower.contains("parent_order_sync")
}

const TABLE_OPEN_PARENT_WAIT: &str = "Waiting for parent order sync before opening table session";

fn is_table_open_parent_wait(status: u16, response_body: &str, item: &SyncQueueItem) -> bool {
    if status != 409
        || item.module_type != "table_service"
        || item.table_name != "restaurant_table_sessions"
        || item.operation != "INSERT"
    {
        return false;
    }
    let Ok(response) = serde_json::from_str::<Value>(response_body) else {
        return false;
    };
    let Ok(payload) = serde_json::from_str::<Value>(&item.data) else {
        return false;
    };
    response["success"] == false
        && response["error"].as_str() == Some(TABLE_OPEN_PARENT_WAIT)
        && payload.as_object().is_some()
        && (payload.get("action").is_none()
            || matches!(
                payload.get("action").and_then(Value::as_str),
                Some("open" | "reopen")
            ))
        && string_field(
            &payload,
            &[
                "active_order_id",
                "active_order_client_id",
                "client_order_id",
            ],
        )
        .is_some_and(|id| !id.trim().is_empty())
}

/// Version 1, once per proven first-dispatch misclassification. Only scheduling
/// and its audit classification change; the original body/event and money stay
/// intact. The ordinary dispatcher must still obtain and apply a canonical ACK.
fn resume_table_opens_waiting_for_parent(conn: &Connection) -> Result<usize, String> {
    let Ok(scope) = crate::table_session_cache::current_scope(conn) else {
        return Ok(0);
    };
    // field incident: this took the file's write lock on every queue pass,
    // even on a till without tables, while the checkout waited for it. Without
    // a candidate it now takes no lock at all.
    let candidate: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE organization_id=?1
            AND module_type='table_service' AND table_name='restaurant_table_sessions'
            AND operation='INSERT' AND status='failed' AND attempts=1 AND claim_generation=1
            AND error_message LIKE 'HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED %')",
            [&scope.organization],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !candidate {
        return Ok(0);
    }
    retry_transaction(conn, |conn| {
        let mut statement = conn.prepare("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status
            FROM parity_sync_queue WHERE organization_id=?1 AND module_type='table_service'
            AND table_name='restaurant_table_sessions' AND operation='INSERT' AND status='failed'
            AND attempts=1 AND claim_generation=1
            AND error_message LIKE 'HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED %'
            ORDER BY created_at,id").map_err(|e|e.to_string())?;
        let rows = statement
            .query_map([&scope.organization], map_internal_queue_item)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(statement);
        let mut resumed = 0;
        for item in rows {
            // Bound remedies, not candidates: unrelated old refusals must not
            // permanently starve a later eligible original.
            if resumed == 3 {
                break;
            }
            let Some(body) = item
                .error_message
                .as_deref()
                .and_then(|e| e.strip_prefix("HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED "))
            else {
                continue;
            };
            if !is_table_open_parent_wait(409, body, &item) {
                continue;
            }
            let payload: Value = serde_json::from_str(&item.data).map_err(|e| e.to_string())?;
            if payload.get("client_batch_id").is_some()
                || [
                    ("organization_id", &scope.organization),
                    ("organizationId", &scope.organization),
                    ("branch_id", &scope.branch),
                    ("branchId", &scope.branch),
                    ("terminal_id", &scope.terminal),
                    ("terminalId", &scope.terminal),
                ]
                .iter()
                .any(|(k, v)| payload[*k].as_str() != Some(v.as_str()))
                || string_field(&payload, &["client_event_id"])
                    .is_none_or(|id| id.trim().is_empty())
            {
                continue;
            }
            // A durably acknowledged, still-open parent on this same table is
            // required before reviving a legacy failure. Never guess an alias.
            let Some(parent) = payload["active_order_id"].as_str() else {
                continue;
            };
            let Some(table) = payload["table_id"].as_str() else {
                continue;
            };
            let remote: Option<String> = conn
                .query_row(
                    "SELECT supabase_id FROM orders
                WHERE id=?1 AND organization_id=?2 AND branch_id=?3 AND table_id=?4
                AND sync_status='synced' AND status NOT IN ('cancelled','completed','delivered')
                AND payment_status IN ('pending','unpaid')",
                    params![parent, scope.organization, scope.branch, table],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?
                .flatten();
            if remote
                .as_deref()
                .is_none_or(|id| Uuid::parse_str(id).is_err())
            {
                continue;
            }
            let eligible: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM conflict_audit_log
                WHERE id=?1 AND entity_id=?2 AND entity_type='table_batch_original' AND operation_type='INSERT'
                AND discarded_payload=?3 AND local_version=?4 AND server_version=?4
                AND resolution='TABLE_MUTATION_FIRST_DISPATCH_REFUSED' AND reviewed_by_operator=0 AND is_monetary=0)",
                params![format!("table-mutation-terminal:{}",item.id),item.id,item.data,item.version], |r|r.get(0)).map_err(|e|e.to_string())?;
            if !eligible {
                continue;
            }
            audit_transient_schedule(conn, &item.id, "table_open_parent_wait_reclassified_v1")?;
            conn.execute("UPDATE conflict_audit_log SET resolution='TABLE_OPEN_PARENT_WAIT_RECLASSIFIED_V1'
                WHERE id=?1 AND resolution='TABLE_MUTATION_FIRST_DISPATCH_REFUSED' AND discarded_payload=?2",
                params![format!("table-mutation-terminal:{}",item.id),item.data]).map_err(|e|e.to_string())?;
            resumed += conn.execute("UPDATE parity_sync_queue SET status='pending',error_message='Waiting for parent order sync',
                next_retry_at=?1,claim_generation=claim_generation+1
                WHERE id=?2 AND organization_id=?3 AND data=?4 AND status='failed' AND attempts=1 AND claim_generation=1",
                params![(Utc::now()+ChronoDuration::seconds(5)).to_rfc3339(),item.id,item.organization_id,item.data]).map_err(|e|e.to_string())?;
        }
        Ok(resumed)
    })
}

pub(crate) fn is_table_session_close_waiting_payment_response(
    status: u16,
    response_body: &str,
    item: &SyncQueueItem,
) -> bool {
    if status != 409 || item.table_name != "restaurant_table_sessions" || item.operation != "UPDATE"
    {
        return false;
    }

    let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
    let action = string_field(&payload, &["action"]).unwrap_or_default();
    if !action.eq_ignore_ascii_case("close") {
        return false;
    }

    let lower = response_body.to_ascii_lowercase();
    lower.contains("cannot close a table session with an outstanding balance")
        || lower.contains("cannot close a table session with outstanding money")
        || (lower.contains("outstanding_balance") && lower.contains("paid_total"))
}

/// Returns the missing-module list when the response is the admin API's
/// uniform module-acquisition denial (THE-306 gating sweep):
/// `403 {"success":false,"error":"MODULE_REQUIRED","missingModules":[...]}`.
/// `Some("")` means the denial matched but carried no module list.
///
/// `pub(crate)` so the invoice-capture worker classifies the very same 403 with
/// the very same rule instead of growing a second, drift-prone opinion about
/// what a module denial looks like (invoice-scan-capture D-Rust4, R11.7).
pub(crate) fn parse_module_required_response(status: u16, response_body: &str) -> Option<String> {
    if status != 403 {
        return None;
    }
    let json = serde_json::from_str::<Value>(response_body).ok()?;
    if json.get("error").and_then(Value::as_str) != Some("MODULE_REQUIRED") {
        return None;
    }
    let missing = json
        .get("missingModules")
        .and_then(Value::as_array)
        .map(|modules| {
            modules
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    Some(missing)
}

#[derive(Debug)]
enum RepairQueueProcessOutcome {
    Processed,
    Conflict,
    Deferred(String),
    StaffSessionRequired(String),
    TerminalAuth(ParityTerminalAuthFailure),
    Failed { code: String, dead_lettered: bool },
    RateLimited(String),
    Stale,
}

fn repair_claim_generation_matches(conn: &Connection, item: &SyncQueueItem) -> bool {
    conn.query_row(
        "SELECT claim_generation = ?2
         FROM parity_sync_queue
         WHERE id = ?1",
        params![item.id.as_str(), item.claim_generation],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn force_repair_permanent_failure(
    conn: &Connection,
    item: &SyncQueueItem,
    reason_code: &str,
) -> Result<MarkFailureOutcome, String> {
    retry_transaction(conn, |conn| {
        let outcome =
            mark_failure_in_transaction(conn, &item.id, reason_code, item.claim_generation)?;
        if !outcome.applied {
            return Ok(outcome);
        }
        let canonical = canonical_repair_owner_predicate("parity_sync_queue");
        let sql = format!(
            "UPDATE parity_sync_queue
                SET status = 'failed'
              WHERE id = ?1
                AND claim_generation = ?2
                AND {canonical}"
        );
        let affected = conn
            .execute(&sql, params![item.id, item.claim_generation])
            .map_err(|error| format!("mark repair item permanently failed: {error}"))?;
        if affected != 1 {
            return Err("mark repair item permanently failed: live owner changed".to_string());
        }
        Ok(outcome)
    })
}

fn apply_repair_hook_failure(
    conn: &Connection,
    item: &SyncQueueItem,
    error: RepairHookError,
) -> Result<RepairQueueProcessOutcome, String> {
    if !repair_claim_generation_matches(conn, item) {
        return Ok(RepairQueueProcessOutcome::Stale);
    }
    let code = error.code().to_string();
    match error.kind() {
        RepairHookErrorKind::SignInRequired | RepairHookErrorKind::Unavailable => {
            mark_repair_prerequisite(conn, &item.id, &code, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::Deferred(code))
        }
        RepairHookErrorKind::Retryable => {
            let outcome = mark_failure(conn, &item.id, &code, item.claim_generation)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code,
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
        RepairHookErrorKind::Permanent => {
            let outcome = force_repair_permanent_failure(conn, item, &code)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code,
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
    }
}

/// `_lifecycle_lease` is the repair lease the pass took before it claimed
/// `item`; it is held through HTTP and the authoritative acknowledgement, so
/// a revoke purge waits for this row instead of deleting it mid-claim.
async fn process_repair_command_item(
    conn: &std::sync::Mutex<Connection>,
    client: &reqwest::Client,
    api_base_url: &str,
    api_key: &str,
    item: &SyncQueueItem,
    hooks: &dyn RepairQueueHooks,
    _lifecycle_lease: crate::repairs::RepairLifecycleLease,
) -> Result<RepairQueueProcessOutcome, String> {
    let safe_base = match crate::api::resolve_admin_base(api_base_url) {
        Ok(base) => base,
        Err(_) => {
            let db = crate::database_lock::lock(conn, "parity_queue_process")
                .map_err(|error| format!("lock: {error}"))?;
            return apply_repair_hook_failure(
                &db,
                item,
                RepairHookError::unavailable("REPAIR_API_ORIGIN_INVALID"),
            );
        }
    };
    let mut prepared = {
        let db = crate::database_lock::lock(conn, "parity_queue_process")
            .map_err(|error| format!("lock: {error}"))?;
        match prepare_repair_command_request(&db, item, hooks) {
            Ok(prepared) => prepared,
            Err(error) => return apply_repair_hook_failure(&db, item, error),
        }
    };

    let url = format!("{}/api/pos/repairs/sync", safe_base.trim_end_matches('/'));
    let request_body = std::mem::take(&mut *prepared.body);
    let response = client
        .post(url)
        .header("x-pos-api-key", api_key)
        .header("x-terminal-id", &prepared.terminal_id)
        .header("x-staff-session-id", &prepared.staff_session_id)
        .header("x-pos-client-version", env!("CARGO_PKG_VERSION"))
        .header("content-type", "application/json")
        .body(request_body)
        .send()
        .await;

    let response = match response {
        Ok(response) => match read_bounded_repair_response(response).await {
            Ok(response) => response,
            Err(error) => {
                let db = conn
                    .lock()
                    .map_err(|lock_error| format!("lock: {lock_error}"))?;
                return apply_repair_hook_failure(&db, item, error);
            }
        },
        Err(_) => {
            let db = crate::database_lock::lock(conn, "parity_queue_process")
                .map_err(|error| format!("lock: {error}"))?;
            if !repair_claim_generation_matches(&db, item) {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            let outcome =
                mark_failure(&db, &item.id, "REPAIR_NETWORK_ERROR", item.claim_generation)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            return Ok(RepairQueueProcessOutcome::Failed {
                code: "REPAIR_NETWORK_ERROR".to_string(),
                dead_lettered: outcome.transitioned_to_dead_letter,
            });
        }
    };

    let mut disposition = if response.exceeded_limit {
        RepairSyncDisposition::MalformedResponse
    } else {
        classify_repair_http_response(
            response.status,
            &response.body,
            response.retry_after.as_deref(),
            &prepared.expected_identity,
        )
    };

    if prepared.reattributed {
        if let RepairSyncDisposition::PermanentFailure(error) = &disposition {
            if matches!(
                error.code.as_str(),
                "REPAIR_PERMISSION_DENIED" | "REPAIR_EXPIRED_SESSION"
            ) {
                disposition = RepairSyncDisposition::SessionRequired(error.clone());
            }
        }
    }

    let db = crate::database_lock::lock(conn, "parity_queue_process")
        .map_err(|error| format!("lock: {error}"))?;
    if !repair_claim_generation_matches(&db, item) {
        return Ok(RepairQueueProcessOutcome::Stale);
    }
    match disposition {
        RepairSyncDisposition::Success(signal) => {
            if let Err(error) = hooks.reconcile_success(&db, &prepared.context, &signal) {
                return apply_repair_hook_failure(&db, item, error);
            }
            mark_success(&db, &item.id, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::Processed)
        }
        RepairSyncDisposition::Conflict(conflict) => {
            if let Err(error) = hooks.park_conflict(&db, &prepared.context, &conflict) {
                return apply_repair_hook_failure(&db, item, error);
            }
            if log_conflict(
                &db,
                &item.operation,
                &item.record_id,
                &item.table_name,
                item.version,
                i64::try_from(conflict.current_version).unwrap_or(i64::MAX),
                "[repair local envelope retained by encrypted conflict store]",
                "manual",
                false,
                false,
            )
            .is_err()
            {
                warn!("repair conflict audit telemetry write failed after durable native park");
            }
            mark_conflict(
                &db,
                &item.id,
                item.claim_generation,
                REPAIR_CONFLICT_SERVER_VERSION_AHEAD,
            )?;
            Ok(RepairQueueProcessOutcome::Conflict)
        }
        RepairSyncDisposition::SessionRequired(error) => {
            mark_repair_prerequisite(&db, &item.id, &error.code, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::StaffSessionRequired(error.code))
        }
        RepairSyncDisposition::TerminalAuth(failure) => {
            mark_terminal_auth_pending(&db, item, failure)?;
            Ok(RepairQueueProcessOutcome::TerminalAuth(failure))
        }
        RepairSyncDisposition::ModuleRequired(error) => {
            mark_module_required(&db, &item.id, &error.code, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::Deferred(error.code))
        }
        RepairSyncDisposition::RateLimited {
            retry_after_seconds,
        } => {
            let code = "REPAIR_RATE_LIMITED";
            mark_rate_limited(
                &db,
                &item.id,
                code,
                retry_after_seconds,
                item.claim_generation,
            )?;
            Ok(RepairQueueProcessOutcome::RateLimited(code.to_string()))
        }
        RepairSyncDisposition::PermanentFailure(error) => {
            if error.code == "STAFF_SESSION_MISMATCH" {
                if let Err(error) = hooks.park_session_refusal(&db, &prepared.context) {
                    return apply_repair_hook_failure(&db, item, error);
                }
                return Ok(RepairQueueProcessOutcome::Conflict);
            }
            let outcome = force_repair_permanent_failure(&db, item, &error.code)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code: error.code,
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
        RepairSyncDisposition::RetryableFailure(error) => {
            let outcome = mark_failure(&db, &item.id, &error.code, item.claim_generation)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code: error.code,
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
        RepairSyncDisposition::MalformedResponse => {
            let code = "REPAIR_RESPONSE_MALFORMED";
            let outcome = mark_failure(&db, &item.id, code, item.claim_generation)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code: code.to_string(),
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
    }
}

/// See [`process_repair_command_item`] for the pre-claim repair lease.
async fn process_repair_attachment_item(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
    item: &SyncQueueItem,
    hooks: &dyn RepairQueueHooks,
    _lifecycle_lease: crate::repairs::RepairLifecycleLease,
) -> Result<RepairQueueProcessOutcome, String> {
    if crate::api::resolve_admin_base(api_base_url).is_err() {
        let db = crate::database_lock::lock(conn, "parity_queue_process")
            .map_err(|error| format!("lock: {error}"))?;
        return apply_repair_hook_failure(
            &db,
            item,
            RepairHookError::unavailable("REPAIR_API_ORIGIN_INVALID"),
        );
    }
    let prepared = {
        let db = crate::database_lock::lock(conn, "parity_queue_process")
            .map_err(|error| format!("lock: {error}"))?;
        match prepare_repair_attachment_request(&db, item, hooks) {
            Ok(prepared) => prepared,
            Err(error) => return apply_repair_hook_failure(&db, item, error),
        }
    };

    let crate::repair_transport::PreparedRepairAttachmentRequest {
        context,
        session,
        upload,
    } = prepared;
    let disposition =
        match send_repair_raw_attachment(api_base_url, api_key, &session, upload).await {
            Ok(disposition) => disposition,
            Err(error) => {
                let db = conn
                    .lock()
                    .map_err(|lock_error| format!("lock: {lock_error}"))?;
                return apply_repair_hook_failure(&db, item, error);
            }
        };

    let db = crate::database_lock::lock(conn, "parity_queue_process")
        .map_err(|error| format!("lock: {error}"))?;
    if !repair_claim_generation_matches(&db, item) {
        return Ok(RepairQueueProcessOutcome::Stale);
    }
    match disposition {
        RepairAttachmentDisposition::Uploaded(result) => {
            if let Err(error) = hooks.reconcile_attachment_success(&db, &context, &result) {
                return apply_repair_hook_failure(&db, item, error);
            }
            mark_success(&db, &item.id, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::Processed)
        }
        RepairAttachmentDisposition::Conflict(conflict) => {
            if let Err(error) = hooks.park_conflict(&db, &context, &conflict) {
                return apply_repair_hook_failure(&db, item, error);
            }
            if log_conflict(
                &db,
                &item.operation,
                &item.record_id,
                &item.table_name,
                item.version,
                i64::try_from(conflict.current_version).unwrap_or(i64::MAX),
                "[repair attachment ciphertext retained by encrypted conflict store]",
                "manual",
                false,
                false,
            )
            .is_err()
            {
                warn!("repair attachment conflict audit telemetry write failed after durable native park");
            }
            mark_conflict(
                &db,
                &item.id,
                item.claim_generation,
                REPAIR_ATTACHMENT_CONFLICT_SERVER_VERSION_AHEAD,
            )?;
            Ok(RepairQueueProcessOutcome::Conflict)
        }
        RepairAttachmentDisposition::SessionRequired(error) => {
            mark_repair_prerequisite(&db, &item.id, &error.code, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::StaffSessionRequired(error.code))
        }
        RepairAttachmentDisposition::TerminalAuth(failure) => {
            mark_terminal_auth_pending(&db, item, failure)?;
            Ok(RepairQueueProcessOutcome::TerminalAuth(failure))
        }
        RepairAttachmentDisposition::ModuleRequired(error) => {
            mark_module_required(&db, &item.id, &error.code, item.claim_generation)?;
            Ok(RepairQueueProcessOutcome::Deferred(error.code))
        }
        RepairAttachmentDisposition::RateLimited {
            retry_after_seconds,
        } => {
            let code = "REPAIR_RATE_LIMITED";
            mark_rate_limited(
                &db,
                &item.id,
                code,
                retry_after_seconds,
                item.claim_generation,
            )?;
            Ok(RepairQueueProcessOutcome::RateLimited(code.to_string()))
        }
        RepairAttachmentDisposition::PermanentFailure(error) => {
            let outcome = force_repair_permanent_failure(&db, item, &error.code)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code: error.code,
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
        RepairAttachmentDisposition::RetryableFailure(error) => {
            let outcome = mark_failure(&db, &item.id, &error.code, item.claim_generation)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code: error.code,
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
        RepairAttachmentDisposition::MalformedResponse => {
            let code = "REPAIR_RESPONSE_MALFORMED";
            let outcome = mark_failure(&db, &item.id, code, item.claim_generation)?;
            if !outcome.applied {
                return Ok(RepairQueueProcessOutcome::Stale);
            }
            Ok(RepairQueueProcessOutcome::Failed {
                code: code.to_string(),
                dead_lettered: outcome.transitioned_to_dead_letter,
            })
        }
    }
}

/// Process all pending items in the queue by sending them to the admin API.
///
/// Items are processed FIFO within priority bands. On success, items are
/// removed. On transient failure (5xx / network), items are rescheduled
/// with exponential backoff. On replay conflicts (409, 412, or explicit
/// version-conflict responses), items are marked as `conflict`. On other
/// client errors, items are marked as `failed`.
pub async fn process_queue(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
) -> Result<SyncResult, String> {
    process_queue_with_claim_gate(conn, api_base_url, api_key, || Ok(())).await
}

pub(crate) async fn process_queue_with_claim_gate<Acquire, Lease>(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
    acquire_claim_gate: Acquire,
) -> Result<SyncResult, String>
where
    Acquire: FnMut() -> Result<Lease, ParityClaimGateBlock> + Send,
    Lease: Send,
{
    process_queue_with_visibility(
        conn,
        api_base_url,
        api_key,
        &crate::repairs::NATIVE_REPAIR_QUEUE_HOOKS,
        QueueProcessVisibility::InternalAll,
        QueueProcessSelection::All,
        acquire_claim_gate,
    )
    .await
}

/// Generic renderer trigger. It can process legacy parity work but cannot
/// claim, recover, count, return or otherwise mutate native repair rows.
#[cfg(test)]
pub(crate) async fn process_queue_renderer_safe(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
) -> Result<SyncResult, String> {
    process_queue_renderer_safe_with_claim_gate(conn, api_base_url, api_key, || Ok(())).await
}

/// Renderer-visible generic replay with the same lifecycle fence as the
/// background native processor. Production callers must supply the live
/// terminal-binding gate; the no-op wrapper above exists only for isolated
/// queue tests.
pub(crate) async fn process_queue_renderer_safe_with_claim_gate<Acquire, Lease>(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
    acquire_claim_gate: Acquire,
) -> Result<SyncResult, String>
where
    Acquire: FnMut() -> Result<Lease, ParityClaimGateBlock> + Send,
    Lease: Send,
{
    process_queue_with_visibility(
        conn,
        api_base_url,
        api_key,
        &UnavailableRepairQueueHooks,
        QueueProcessVisibility::RendererNonRepair,
        QueueProcessSelection::All,
        acquire_claim_gate,
    )
    .await
}

pub(crate) async fn process_queue_renderer_safe_item_with_claim_gate<Acquire, Lease>(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
    item_id: &str,
    acquire_claim_gate: Acquire,
) -> Result<SyncResult, String>
where
    Acquire: FnMut() -> Result<Lease, ParityClaimGateBlock> + Send,
    Lease: Send,
{
    process_queue_with_visibility(
        conn,
        api_base_url,
        api_key,
        &UnavailableRepairQueueHooks,
        QueueProcessVisibility::RendererNonRepair,
        QueueProcessSelection::ExactRendererItem(item_id),
        acquire_claim_gate,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn process_queue_with_repair_hooks(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
    repair_hooks: &dyn RepairQueueHooks,
) -> Result<SyncResult, String> {
    process_queue_with_visibility(
        conn,
        api_base_url,
        api_key,
        repair_hooks,
        QueueProcessVisibility::InternalAll,
        QueueProcessSelection::All,
        || Ok(()),
    )
    .await
}

async fn process_queue_with_visibility<Acquire, Lease>(
    conn: &std::sync::Mutex<Connection>,
    api_base_url: &str,
    api_key: &str,
    repair_hooks: &dyn RepairQueueHooks,
    visibility: QueueProcessVisibility,
    selection: QueueProcessSelection<'_>,
    mut acquire_claim_gate: Acquire,
) -> Result<SyncResult, String>
where
    Acquire: FnMut() -> Result<Lease, ParityClaimGateBlock> + Send,
    Lease: Send,
{
    let started_at = Utc::now().to_rfc3339();
    let exact_renderer_item = matches!(selection, QueueProcessSelection::ExactRendererItem(_));
    let queue_depth_before: i64;
    let mut quarantined = 0_i64;
    let mut exact_item = None;
    // Set by the prepass: whether this pass may need a repair lease at all.
    let mut repair_rows_pending = false;
    // Exact manual retry uses one lease from before its atomic retry+claim
    // through the sole HTTP request and acknowledgement. It intentionally
    // skips every queue-wide maintenance prepass.
    let _exact_gate_lease = if let QueueProcessSelection::ExactRendererItem(item_id) = selection {
        let lease = match acquire_claim_gate() {
            Ok(lease) => lease,
            Err(block) => {
                let db = crate::database_lock::lock(conn, "parity_queue_process")
                    .map_err(|e| format!("lock: {e}"))?;
                let queue_depth = renderer_get_length(&db)?;
                let telemetry = SyncTelemetryBuilder::new(started_at, queue_depth)
                    .finish(&db, 0, 0, 0, visibility)?;
                return Ok(SyncResult {
                    success: false,
                    processed: 0,
                    acknowledged_ids: Vec::new(),
                    failed: 0,
                    conflicts: 0,
                    quarantined: 0,
                    dead_lettered: 0,
                    errors: Vec::new(),
                    monetary_dead_letters: Vec::new(),
                    auth_outcome: None,
                    batch_block: Some(block),
                    telemetry,
                    closeout_exempt: CloseoutExemptCounts::default(),
                    shift_conflicts: Vec::new(),
                    stopped_on_transport_failure: false,
                });
            }
        };
        {
            let db = crate::database_lock::lock(conn, "parity_queue_process")
                .map_err(|e| format!("lock: {e}"))?;
            exact_item = renderer_retry_and_dequeue_exact(&db, item_id)?;
            queue_depth_before = renderer_get_length(&db)?;
        }
        Some(lease)
    } else {
        // Lifecycle fencing covers every mutation-heavy prepass, not only the
        // later per-item claim. A reset/rebind/pause that began after credential
        // resolution must leave queue and local domain rows byte-for-byte intact.
        let prepass_gate_lease = match acquire_claim_gate() {
            Ok(lease) => lease,
            Err(block) => {
                let db = crate::database_lock::lock(conn, "parity_queue_process")
                    .map_err(|e| format!("lock: {e}"))?;
                let queue_depth = match visibility {
                    QueueProcessVisibility::InternalAll => get_length(&db)?,
                    QueueProcessVisibility::RendererNonRepair => renderer_get_length(&db)?,
                };
                let telemetry = SyncTelemetryBuilder::new(started_at, queue_depth)
                    .finish(&db, 0, 0, 0, visibility)?;
                return Ok(SyncResult {
                    success: false,
                    processed: 0,
                    acknowledged_ids: Vec::new(),
                    failed: 0,
                    conflicts: 0,
                    quarantined: 0,
                    dead_lettered: 0,
                    errors: Vec::new(),
                    monetary_dead_letters: Vec::new(),
                    auth_outcome: None,
                    batch_block: Some(block),
                    telemetry,
                    closeout_exempt: CloseoutExemptCounts::default(),
                    shift_conflicts: Vec::new(),
                    stopped_on_transport_failure: false,
                });
            }
        };
        // Check for age warnings and perform bounded maintenance before processing.
        {
            let db = crate::database_lock::lock(conn, "parity_queue_process")
                .map_err(|e| format!("lock: {e}"))?;
            if visibility == QueueProcessVisibility::InternalAll {
                quarantined += quarantine_reserved_repair_lookalikes(&db)?;
                let _ = redact_identifiable_legacy_repair_audit_payloads(&db)?;
                let _ = check_age_warnings(&db);
                // Ω2: bounded clean-up of audit entries whose row is gone.
                if let Err(error) = prune_orphan_retry_schedule_audit(&db) {
                    warn!(error = %error, "Retry-schedule audit clean-up deferred");
                }
            }
            match visibility {
                QueueProcessVisibility::InternalAll => {
                    let _ = recover_stale_processing_items(&db)?;
                }
                QueueProcessVisibility::RendererNonRepair => {
                    let _ = recover_stale_processing_items_renderer_safe(&db)?;
                }
            }
            reconcile_payment_queue_mirrors(&db, None)?;
            resume_exhausted_transport_items(&db)?;
            resume_table_opens_waiting_for_parent(&db)?;
            let _ = cleanup_superseded_synced_order_status_updates(&db)?;
            if visibility == QueueProcessVisibility::InternalAll {
                // Fix 1 (06/10/2026): identity-less 1.4.122 paid edits go back
                // in line unchanged (bounded) or are named for a manager.
                if let Err(error) = crate::edit_settlement_recovery::requeue_legacy_edits(&db)
                    .and_then(|_| {
                        crate::edit_settlement_recovery::mark_legacy_edits_for_review(&db)
                    })
                {
                    warn!(error = %error, "Legacy edit recovery deferred");
                }
                let mut remaining_requeue_budget = MAX_AUTO_REQUEUE_ITEMS_PER_CYCLE;

                let terminal_context_retries =
                    retry_failed_terminal_context_items_limited(&db, remaining_requeue_budget)?;
                remaining_requeue_budget = remaining_requeue_budget
                    .saturating_sub(terminal_context_retries.retried as usize);

                let rate_limited_retries =
                    retry_failed_rate_limited_items_limited(&db, remaining_requeue_budget)?;
                remaining_requeue_budget =
                    remaining_requeue_budget.saturating_sub(rate_limited_retries.retried as usize);

                let fiscal_issued_at_retries = retry_failed_invalid_fiscal_issued_at_items_limited(
                    &db,
                    remaining_requeue_budget,
                )?;
                remaining_requeue_budget = remaining_requeue_budget
                    .saturating_sub(fiscal_issued_at_retries.retried as usize);

                let legacy_order_retries =
                    retry_failed_legacy_order_insert_items_limited(&db, remaining_requeue_budget)?;
                remaining_requeue_budget =
                    remaining_requeue_budget.saturating_sub(legacy_order_retries.retried as usize);

                let payment_conflict_resolutions =
                    resolve_failed_payment_total_conflict_items_limited(
                        &db,
                        remaining_requeue_budget,
                    )?;
                remaining_requeue_budget = remaining_requeue_budget
                    .saturating_sub(payment_conflict_resolutions.retried as usize);

                let customer_address_retries =
                    retry_failed_customer_address_not_found_items_limited(
                        &db,
                        remaining_requeue_budget,
                    )?;
                remaining_requeue_budget = remaining_requeue_budget
                    .saturating_sub(customer_address_retries.retried as usize);

                let customer_address_default_conflict_retries =
                    retry_failed_customer_address_default_conflict_items_limited(
                        &db,
                        remaining_requeue_budget,
                    )?;
                remaining_requeue_budget = remaining_requeue_budget
                    .saturating_sub(customer_address_default_conflict_retries.retried as usize);

                let table_session_retries =
                    retry_failed_table_session_local_placeholder_items_limited(
                        &db,
                        remaining_requeue_budget,
                    )?;
                remaining_requeue_budget =
                    remaining_requeue_budget.saturating_sub(table_session_retries.retried as usize);

                let _ = recheck_failed_loyalty_refusals_limited(&db, remaining_requeue_budget)?;
            }

            queue_depth_before = match visibility {
                QueueProcessVisibility::InternalAll => get_length(&db)?,
                QueueProcessVisibility::RendererNonRepair => renderer_get_length(&db)?,
            };
            repair_rows_pending = visibility == QueueProcessVisibility::InternalAll
                && has_pending_canonical_repair_rows(&db)?;
        }
        drop(prepass_gate_lease);
        None
    };

    if selection == QueueProcessSelection::All
        && visibility == QueueProcessVisibility::InternalAll
        && rate_limit_pause_remaining(api_base_url).is_none()
    {
        let _heal_lease = acquire_claim_gate().map_err(|_| "PARITY_CLAIM_BLOCKED")?;
        crate::order_state::heal_pass(conn, api_base_url, api_key).await;
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("sync_queue client build: {e}"))?;
    // Repair requests carry a live staff-session claim in addition to the
    // terminal API key. Never follow redirects: even reqwest's same-client
    // redirect handling could forward those native credentials to another
    // origin before the response classifier sees the 3xx status.
    let repair_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("repair sync client build: {e}"))?;
    let mut processed: i64 = 0;
    let mut acknowledged_ids = Vec::new();
    let mut failed: i64 = 0;
    let mut conflicts: i64 = 0;
    let mut dead_lettered: i64 = 0;
    let mut closeout_exempt = CloseoutExemptCounts::default();
    let mut auth_outcome: Option<ParityAuthOutcome> = None;
    let mut batch_block: Option<ParityClaimGateBlock> = None;
    let mut errors: Vec<SyncError> = Vec::new();
    // Wave 4 H: collect monetary dead-letters so the caller can emit
    // `sync:dead-letter:monetary` events in the Tauri command layer.
    let mut monetary_dead_letters: Vec<MonetaryDeadLetter> = Vec::new();
    let mut shift_conflicts: Vec<ShiftConflictNotice> = Vec::new();
    // Ω2 (offline week, 22/10/2026): the pass ends at its first transport
    // failure, as a 429 already ends it. Offline, every due row used to be
    // claimed and sent into the same dead connection, each with a full-queue
    // claim and an audit write: 530 rows took 18 minutes of DB lock per pass
    // (`desktop-offline-pass-probe`). Rows are claimed one at a time, so no
    // row after the failing one was claimed: they keep their order, attempts
    // and claim generation.
    let mut stopped_on_transport_failure = false;
    let mut telemetry = SyncTelemetryBuilder::new(started_at, queue_depth_before);
    let mut exact_claim_consumed = false;
    // One visit per row per pass: only rows due when the pass starts are
    // claimed (see `dequeue_due_by_with_quarantine_count`).
    let pass_due_by = Utc::now().to_rfc3339();

    for _ in 0..queue_depth_before.max(1) {
        if selection != QueueProcessSelection::All && exact_claim_consumed {
            break;
        }
        // A 429's Retry-After holds the whole queue, not only the refused row:
        // rows stay pending, unclaimed, until the window reopens. An exact
        // manual retry is the operator's own request and still goes.
        if selection == QueueProcessSelection::All {
            if let Some(remaining) = rate_limit_pause_remaining(api_base_url) {
                debug!(
                    remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
                    "Parity queue holds for the admin rate limit's Retry-After"
                );
                break;
            }
        }
        // The lifecycle gate is acquired before any queue candidate is read or
        // claimed and remains alive through HTTP plus authoritative local ack.
        let _claim_gate_lease = match selection {
            QueueProcessSelection::All => match acquire_claim_gate() {
                Ok(lease) => Some(lease),
                Err(block) => {
                    batch_block = Some(block);
                    break;
                }
            },
            QueueProcessSelection::ExactRendererItem(_) => None,
        };
        // A repair-owned row is claimed only under a repair lease taken before
        // the claim and held through HTTP and acknowledgement, so a revoke
        // purge (which drains repair readers) never deletes a row mid-claim.
        // While Repairs access is closed (revoked, latched, no entitlement or
        // a pending scope) the lease is refused and repair rows are skipped,
        // pending and untouched, as Android's repair drains do. Generic rows
        // need only the binding lease above.
        let mut repair_lease = if repair_rows_pending {
            crate::repairs::acquire_transport_lease().ok()
        } else {
            None
        };
        // Dequeue next item under lock, then release lock before HTTP call
        let item = match selection {
            QueueProcessSelection::ExactRendererItem(_) => {
                exact_claim_consumed = true;
                exact_item.take()
            }
            QueueProcessSelection::All => {
                let db = crate::database_lock::lock(conn, "parity_queue_process")
                    .map_err(|e| format!("lock: {e}"))?;
                match visibility {
                    QueueProcessVisibility::InternalAll => {
                        let (item, newly_quarantined) = dequeue_due_by_with_repair_gate(
                            &db,
                            Some(&pass_due_by),
                            repair_lease.is_some(),
                        )?;
                        quarantined += newly_quarantined;
                        item
                    }
                    QueueProcessVisibility::RendererNonRepair => {
                        renderer_dequeue_due_by(&db, Some(&pass_due_by))?
                    }
                }
            }
        };

        let mut item = match item {
            Some(i) => i,
            None => break,
        };
        let claimed_repair_row =
            matches!(item.table_name.as_str(), "repairs" | "repair_attachments");
        if !claimed_repair_row {
            // A generic row never holds up a Repairs access decision.
            repair_lease = None;
        }
        telemetry.record_attempt();

        if crate::gift_financial_opening::is_financial_opening_item(&item) {
            // A gift-card financial opening never takes the generic path: its
            // Shared18 result is parsed, persisted and adopted natively before
            // the claim-fenced consumption; anything else retains the original.
            let outcome = crate::gift_financial_opening::process_queue_item(
                conn,
                &item,
                api_base_url,
                api_key,
            )
            .await?;
            if outcome.consumed {
                processed += 1;
                telemetry.record_success(&item);
            } else if let Some(code) = outcome.code.as_deref() {
                telemetry.record_deferred(&item, code);
            }
            continue;
        }

        let gift_close_bound = {
            let db = crate::database_lock::lock(conn, "parity_queue_process")
                .map_err(|e| format!("lock: {e}"))?;
            is_gift_close_bound_item(&db, &item.id)?
        };
        if gift_close_bound {
            // A gift-card financial close never takes the generic path: its
            // frozen original is sent once, its proof adopted natively and
            // only then its claim consumed; anything else retains the row.
            let outcome = process_gift_close_item(conn, &item, api_base_url, api_key).await?;
            if outcome.consumed {
                processed += 1;
                telemetry.record_success(&item);
            } else if let Some(code) = outcome.code.as_deref() {
                telemetry.record_deferred(&item, code);
            }
            continue;
        }

        if item.table_name == "repairs" {
            let Some(lease) = repair_lease.take() else {
                return Err("sync_queue repair row claimed without its repair lease".to_string());
            };
            let outcome = process_repair_command_item(
                conn,
                &repair_client,
                api_base_url,
                api_key,
                &item,
                repair_hooks,
                lease,
            )
            .await?;
            match outcome {
                RepairQueueProcessOutcome::Processed => {
                    processed += 1;
                    telemetry.record_success(&item);
                }
                RepairQueueProcessOutcome::Conflict => {
                    conflicts += 1;
                    telemetry.record_error(&item, "conflict", "REPAIR_VERSION_CONFLICT", Some(409));
                    errors.push(safe_sync_error(&item, "REPAIR_VERSION_CONFLICT", Some(409)));
                }
                RepairQueueProcessOutcome::Deferred(code) => {
                    telemetry.record_deferred(&item, &code);
                }
                RepairQueueProcessOutcome::StaffSessionRequired(code) => {
                    merge_auth_outcome(&mut auth_outcome, ParityAuthOutcome::StaffSessionRequired);
                    telemetry.record_deferred(&item, &code);
                }
                RepairQueueProcessOutcome::TerminalAuth(failure) => {
                    merge_auth_outcome(&mut auth_outcome, ParityAuthOutcome::terminal(failure));
                    telemetry.record_error(&item, "pending", "terminal_auth", None);
                    break;
                }
                RepairQueueProcessOutcome::Failed {
                    code,
                    dead_lettered: transitioned_to_dead_letter,
                } => {
                    if transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    telemetry.record_error(&item, "failed", &code, None);
                    errors.push(safe_sync_error(&item, &code, None));
                }
                RepairQueueProcessOutcome::RateLimited(code) => {
                    failed += 1;
                    telemetry.record_error(&item, "pending", &code, Some(429));
                    errors.push(safe_sync_error(&item, &code, Some(429)));
                    break;
                }
                RepairQueueProcessOutcome::Stale => {}
            }
            continue;
        }

        if item.table_name == "repair_attachments" {
            let Some(lease) = repair_lease.take() else {
                return Err("sync_queue repair row claimed without its repair lease".to_string());
            };
            let outcome = process_repair_attachment_item(
                conn,
                api_base_url,
                api_key,
                &item,
                repair_hooks,
                lease,
            )
            .await?;
            match outcome {
                RepairQueueProcessOutcome::Processed => {
                    processed += 1;
                    telemetry.record_success(&item);
                }
                RepairQueueProcessOutcome::Conflict => {
                    conflicts += 1;
                    telemetry.record_error(&item, "conflict", "REPAIR_VERSION_CONFLICT", Some(409));
                    errors.push(safe_sync_error(&item, "REPAIR_VERSION_CONFLICT", Some(409)));
                }
                RepairQueueProcessOutcome::Deferred(code) => {
                    telemetry.record_deferred(&item, &code);
                }
                RepairQueueProcessOutcome::StaffSessionRequired(code) => {
                    merge_auth_outcome(&mut auth_outcome, ParityAuthOutcome::StaffSessionRequired);
                    telemetry.record_deferred(&item, &code);
                }
                RepairQueueProcessOutcome::TerminalAuth(failure) => {
                    merge_auth_outcome(&mut auth_outcome, ParityAuthOutcome::terminal(failure));
                    telemetry.record_error(&item, "pending", "terminal_auth", None);
                    break;
                }
                RepairQueueProcessOutcome::Failed {
                    code,
                    dead_lettered: transitioned_to_dead_letter,
                } => {
                    if transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    telemetry.record_error(&item, "failed", &code, None);
                    errors.push(safe_sync_error(&item, &code, None));
                }
                RepairQueueProcessOutcome::RateLimited(code) => {
                    failed += 1;
                    telemetry.record_error(&item, "pending", &code, Some(429));
                    errors.push(safe_sync_error(&item, &code, Some(429)));
                    break;
                }
                RepairQueueProcessOutcome::Stale => {}
            }
            continue;
        }

        // Failures of customer-directory rows are also tallied separately so
        // the pre-Z closeout drain can leave them out (they never block the
        // Z). A 429 is not tallied: it stops the whole batch, so rows after
        // it were never attempted and the Z must not proceed on that pass.
        let closeout_exempt_row = is_closeout_exempt_row(&item.table_name, &item.module_type)
            || fiscal_row_is_closeout_exempt(&item.module_type, &item.data);

        let request_spec = {
            let db = crate::database_lock::lock(conn, "parity_queue_process")
                .map_err(|e| format!("lock: {e}"))?;
            if item.table_name == "staff_shifts" && item.operation == "UPDATE" {
                match with_live_generic_claim(&db, &item, |db| prepare_drawer_revisions(db, &item))
                {
                    Ok(Some(raw)) => {
                        item.data = raw;
                        with_live_generic_claim(&db, &item, |db| prepare_request(db, &item))?
                    }
                    Ok(None) => continue,
                    Err(reason) => Some(RequestPreparation::Failed { reason }),
                }
            } else {
                with_live_generic_claim(&db, &item, |db| prepare_request(db, &item))?
            }
        };
        let Some(request_spec) = request_spec else {
            continue;
        };

        let request_spec = match request_spec {
            RequestPreparation::Ready(spec) => spec,
            RequestPreparation::Consumed { reason } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_success(db, &item.id, item.claim_generation)?;
                        wake_rows_after_success(db, &item)
                    })?
                };
                if applied.is_some() {
                    processed += 1;
                    telemetry.record_success(&item);
                    info!(reason = %reason, "Parity item consumed locally");
                }
                continue;
            }
            RequestPreparation::Deferred { reason } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_deferred(db, &item.id, &reason, item.claim_generation)
                    })?
                };
                if applied.is_some() {
                    telemetry.record_deferred(&item, &reason);
                }
                continue;
            }
            RequestPreparation::WaitingForParent { reason } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_waiting_for_parent(db, &item.id, &reason, item.claim_generation)
                    })?
                };
                if applied.is_some() {
                    telemetry.record_deferred(&item, &reason);
                }
                continue;
            }
            RequestPreparation::WaitingForOrderCreate {
                reason,
                local_order_id,
            } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_waiting_for_order_create(
                            db,
                            &item.id,
                            &reason,
                            item.claim_generation,
                            &local_order_id,
                        )
                    })?
                };
                if applied.is_some() {
                    telemetry.record_deferred(&item, &reason);
                }
                continue;
            }
            // Ω1 / Ω3: waits behind an earlier row of this till; no budget spent.
            RequestPreparation::WaitingForEarlierShift { reason }
            | RequestPreparation::WaitingForEarlierZ { reason }
            | RequestPreparation::WaitingForWindowMoney { reason } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_waiting_for_parent(db, &item.id, &reason, item.claim_generation)
                    })?
                };
                if applied.is_some() {
                    telemetry.record_deferred(&item, &reason);
                }
                continue;
            }
            RequestPreparation::WaitingForShiftOpen { reason, shift_id } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_waiting_for_shift_open(
                            db,
                            &item.id,
                            &reason,
                            item.claim_generation,
                            &shift_id,
                        )
                    })?
                };
                if applied.is_some() {
                    telemetry.record_deferred(&item, &reason);
                }
                continue;
            }
            RequestPreparation::Conflict { reason } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        log_conflict(
                            db,
                            &item.operation,
                            &item.record_id,
                            &item.table_name,
                            item.version,
                            item.version,
                            &item.data,
                            "manual",
                            is_monetary_item(&item),
                            false,
                        )?;
                        mark_conflict(db, &item.id, item.claim_generation, &reason)?;
                        reconcile_payment_queue_mirrors(db, Some(&item.id))
                    })?
                };
                if applied.is_some() {
                    conflicts += 1;
                    closeout_exempt.record_conflict(closeout_exempt_row);
                    let code = bounded_queue_error_code(&reason)
                        .unwrap_or_else(|| CONFLICT_REASON_UNSPECIFIED.to_string());
                    telemetry.record_error(&item, "conflict", &code, None);
                    errors.push(safe_sync_error(&item, &code, None));
                }
                continue;
            }
            RequestPreparation::ManualResolution { reason_code } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        park_customer_phone_country_resolution(
                            db,
                            &item.id,
                            item.claim_generation,
                            &reason_code,
                        )
                    })?
                };
                if applied.is_some() {
                    conflicts += 1;
                    closeout_exempt.record_conflict(closeout_exempt_row);
                    telemetry.record_error(&item, "conflict", &reason_code, None);
                    errors.push(safe_sync_error(&item, &reason_code, None));
                }
                continue;
            }
            RequestPreparation::Failed { reason } => {
                let applied = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        let outcome = mark_failure_in_transaction(
                            db,
                            &item.id,
                            &reason,
                            item.claim_generation,
                        )?;
                        if !outcome.applied {
                            return Ok(outcome);
                        }
                        db.execute(
                            "UPDATE parity_sync_queue
                             SET status = 'failed'
                             WHERE id = ?1 AND claim_generation = ?2",
                            params![item.id, item.claim_generation],
                        )
                        .map_err(|e| format!("mark parity item permanently failed: {e}"))?;
                        Ok(outcome)
                    })?
                };
                if let Some(outcome) = applied {
                    if !outcome.applied {
                        continue;
                    }
                    if let Some(dl) = outcome.monetary_notice {
                        monetary_dead_letters.push(dl);
                    }
                    if outcome.transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    closeout_exempt
                        .record_failure(closeout_exempt_row, outcome.transitioned_to_dead_letter);
                    telemetry.record_error(&item, "failed", &reason, None);
                    errors.push(safe_sync_error(&item, &reason, None));
                }
                continue;
            }
        };

        let url = format!(
            "{}{}",
            api_base_url.trim_end_matches('/'),
            request_spec.endpoint
        );

        let replay_send = is_replay_send(&item, Utc::now());
        let mut request = client
            .request(request_spec.method.clone(), &url)
            .header("x-pos-api-key", api_key)
            .header("x-terminal-id", request_spec.terminal_id.as_str())
            .header("Content-Type", "application/json");
        if replay_send {
            request = request.header(POS_REPLAY_HEADER, "1");
        }
        if let Some(capabilities) =
            crate::api::pos_capabilities_for(request_spec.method.as_str(), &request_spec.endpoint)
        {
            request = request.header(crate::api::POS_CAPABILITIES_HEADER, capabilities);
        }

        // Entity-keyed replay headers: po_receipts sends its stored
        // capture-time key as `Idempotency-Key` so retries are exactly-once
        // server-side (procurement-loop Task 10.3, R11.4).
        if let Some((name, value)) = replay_idempotency_header(&item) {
            request = request.header(name, value);
        }

        if let Some(body) = request_spec.body.as_ref() {
            request = request.body(body.clone());
        }

        let response = request.send().await;

        match response {
            Ok(resp) => {
                let received = std::time::Instant::now();
                let status = resp.status().as_u16();
                let is_success = resp.status().is_success();
                let retry_after_secs = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<i64>().ok())
                    .filter(|value| *value > 0)
                    .unwrap_or(DEFAULT_RATE_LIMIT_RETRY_SECS);
                let response_body = resp.text().await.unwrap_or_default();
                let response_json = serde_json::from_str::<Value>(&response_body).ok();
                crate::api::observe_account_reply(
                    received,
                    status,
                    response_json
                        .as_ref()
                        .and_then(|body| body["code"].as_str()),
                );
                {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    if !is_live_generic_claim(&db, &item)? {
                        continue;
                    }
                }

                if is_loyalty_order_ended_response(&item, status, response_json.as_ref())
                    || is_loyalty_programme_refusal_response(&item, status, response_json.as_ref())
                {
                    let retired = {
                        let db = conn.lock().map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            retire_ended_loyalty_item(db, &item)?;
                            // Ω11: a release settled for good frees the order
                            // create of its checkout in this same pass.
                            wake_rows_after_success(db, &item)
                        })?
                    };
                    if retired.is_some() {
                        processed += 1;
                        telemetry.record_success(&item);
                    }
                    continue;
                }

                if item.module_type == "table_service"
                    && matches!(
                        item.table_name.as_str(),
                        "restaurant_table_sessions" | "restaurant_table_session_item_transfers"
                    )
                    && item.claim_generation == 1
                    && item.attempts == 0
                    && matches!(status, 400 | 403 | 409 | 422)
                    && !is_table_open_parent_wait(status, &response_body, &item)
                    && !is_table_session_close_waiting_payment_response(
                        status,
                        &response_body,
                        &item,
                    )
                {
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|error| error.to_string())?;
                        if !is_live_generic_claim(&db, &item)? {
                            continue;
                        }
                        fail_table_mutation(&db,&item,&format!("HTTP {status}: TABLE_MUTATION_FIRST_DISPATCH_REFUSED {response_body}"),true)?;
                        table_mutation_was_refused(&db, &item)?
                    };
                    if marked {
                        failed += 1;
                        telemetry.record_error(
                            &item,
                            "failed",
                            "TABLE_MUTATION_REFUSED",
                            Some(status),
                        );
                        errors.push(safe_sync_error(
                            &item,
                            "TABLE_MUTATION_REFUSED",
                            Some(status),
                        ));
                    }
                    continue;
                }

                // An ambiguous original may never be retired by generic
                // server-wins conflict resolution. Only its canonical check
                // ACK and both local mirrors can consume it.
                if status == 409
                    && item.module_type == "table_service"
                    && !is_table_open_parent_wait(status, &response_body, &item)
                    && matches!(
                        item.table_name.as_str(),
                        "restaurant_table_sessions" | "restaurant_table_session_item_transfers"
                    )
                    && !is_table_session_close_waiting_payment_response(
                        status,
                        &response_body,
                        &item,
                    )
                {
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|error| error.to_string())?;
                        if !is_live_generic_claim(&db, &item)? {
                            continue;
                        }
                        fail_table_mutation(
                            &db,
                            &item,
                            &format!("HTTP 409: {response_body}"),
                            false,
                        )?;
                        table_mutation_is_unresolved(&db, &item)?
                    };
                    if marked {
                        failed += 1;
                        telemetry.record_error(
                            &item,
                            "pending",
                            "TABLE_MUTATION_RETAINED",
                            Some(status),
                        );
                        errors.push(safe_sync_error(
                            &item,
                            "TABLE_MUTATION_RETAINED",
                            Some(status),
                        ));
                    }
                    continue;
                }
                if let Some(failure) = parse_parity_terminal_auth_failure(status, &response_body) {
                    let parked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_terminal_auth_pending(db, &item, failure)
                        })?
                    };
                    if parked.is_some() {
                        merge_auth_outcome(&mut auth_outcome, ParityAuthOutcome::terminal(failure));
                        telemetry.record_error(&item, "pending", "terminal_auth", Some(status));
                        break;
                    }
                    continue;
                }
                let address_acknowledged = item.table_name != "customer_addresses"
                    || response_json
                        .as_ref()
                        .and_then(|body| body.get("success"))
                        .and_then(Value::as_bool)
                        == Some(true);
                let room_charge_acknowledged = item.table_name != "orders"
                    || item.operation != "INSERT"
                    || string_field(
                        &serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null),
                        &["payment_method", "paymentMethod"],
                    )
                    .as_deref()
                        != Some("room_charge")
                    || response_json
                        .as_ref()
                        .and_then(sync::room_charge_response_applied)
                        .is_some();
                // A 2xx batch answer acknowledges a financial or shift row
                // only through that row's own result (06/10/2026).
                let item_acknowledgement = if is_success {
                    per_item_acknowledgement(&item, response_json.as_ref())
                } else {
                    ItemAcknowledgement::NotPerItem
                };
                if is_success
                    && address_acknowledged
                    && room_charge_acknowledged
                    && item_acknowledgement.acknowledges()
                {
                    // Success -- remove from queue
                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            apply_success(db, &item, response_json.as_ref())?;
                            if item.table_name == "customer_addresses" {
                                record_customer_address_default_recovery_outcome(
                                    db, &item.id, "resolved",
                                )?;
                            }
                            mark_success(db, &item.id, item.claim_generation)?;
                            // Ω1 / Ω3: what waited on this row goes out now.
                            wake_rows_after_success(db, &item)
                        })?
                    };
                    if applied.is_some() {
                        processed += 1;
                        telemetry.record_success(&item);
                        if acknowledged_ids.len() < MAX_ITEMS_BY_ID {
                            acknowledged_ids.push(item.id.clone());
                        }
                        if item.table_name == "z_reports" {
                            // Ω3: the server confirmed this Z. Its own
                            // transaction (W2's `on_z_report_confirmed`) marks
                            // it confirmed and sweeps its window; a failure is
                            // logged and left to that sweep's next run, the
                            // acknowledgement stands.
                            let db = crate::database_lock::lock(conn, "parity_queue_process")
                                .map_err(|e| format!("lock: {e}"))?;
                            if let Err(error) =
                                crate::zreport::on_z_report_confirmed(&db, &item.record_id)
                            {
                                warn!(
                                    error = %error,
                                    "Confirmed Z: its window sweep did not run"
                                );
                            }
                        }
                    }
                } else if let Some(server_code) = match &item_acknowledgement {
                    ItemAcknowledgement::Retryable { code } => {
                        shift_wait_code_of_retryable(code).map(str::to_string)
                    }
                    _ => None,
                } {
                    // Ω1: the server does not have the shift this row needs
                    // yet (`SHIFT_PREDECESSOR_PENDING` per shift event,
                    // `SHIFT_NOT_SYNCED` per financial item, inside the 207).
                    // The row waits without spending an attempt: for that
                    // shift row while it is queued here, else with its own
                    // backoff. Never a conflict, never a refusal for good.
                    let waited = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            apply_shift_wait_answer(db, &item, &server_code)
                        })?
                    };
                    if waited.is_some() {
                        telemetry.record_deferred(&item, &server_code);
                    }
                } else if let ItemAcknowledgement::Retryable { code } = &item_acknowledgement {
                    // The server refused this one item for now (a lock, a
                    // serialization retry, a parent not on the server yet):
                    // the transport path, which reschedules with backoff and
                    // never turns the row into a dead letter.
                    let failure = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_failure_in_transaction(db, &item.id, code, item.claim_generation)
                        })?
                    };
                    let Some(failure) = failure else {
                        continue;
                    };
                    if !failure.applied {
                        continue;
                    }
                    if let Some(dl) = failure.monetary_notice {
                        monetary_dead_letters.push(dl);
                    }
                    if failure.transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    closeout_exempt
                        .record_failure(closeout_exempt_row, failure.transitioned_to_dead_letter);
                    telemetry.record_error(&item, "pending", PARITY_ITEM_RETRYABLE, Some(status));
                    errors.push(safe_sync_error(&item, PARITY_ITEM_RETRYABLE, Some(status)));
                } else if let ItemAcknowledgement::Rejected { reason, frozen } =
                    &item_acknowledgement
                {
                    if *frozen {
                        // A write against a shift a remote close froze: a
                        // conflict that names it, never retried.
                        let applied = {
                            let db = crate::database_lock::lock(conn, "parity_queue_process")
                                .map_err(|e| format!("lock: {e}"))?;
                            with_live_generic_claim(&db, &item, |db| {
                                log_conflict(
                                    db,
                                    &item.operation,
                                    &item.record_id,
                                    &item.table_name,
                                    item.version,
                                    item.version,
                                    &item.data,
                                    "manual",
                                    is_monetary_item(&item),
                                    false,
                                )?;
                                mark_conflict(db, &item.id, item.claim_generation, reason)
                            })?
                        };
                        if applied.is_some() {
                            conflicts += 1;
                            closeout_exempt.record_conflict(closeout_exempt_row);
                            telemetry.record_error(
                                &item,
                                "conflict",
                                REMOTE_HANDOVER_SNAPSHOT_FROZEN,
                                Some(status),
                            );
                            errors.push(safe_sync_error(
                                &item,
                                REMOTE_HANDOVER_SNAPSHOT_FROZEN,
                                Some(status),
                            ));
                        }
                        continue;
                    }
                    // Refused for good: the row stops as `failed` with the
                    // server's own sentence, exactly like a 4xx answer.
                    let failure = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            let failure = mark_failure_in_transaction(
                                db,
                                &item.id,
                                reason,
                                item.claim_generation,
                            )?;
                            if failure.applied {
                                db.execute(
                                    "UPDATE parity_sync_queue
                                     SET status = 'failed', next_retry_at = NULL
                                     WHERE id = ?1 AND claim_generation = ?2",
                                    params![item.id, item.claim_generation],
                                )
                                .map_err(|e| format!("mark refused item failed: {e}"))?;
                            }
                            Ok(failure)
                        })?
                    };
                    let Some(failure) = failure else {
                        continue;
                    };
                    if !failure.applied {
                        continue;
                    }
                    if let Some(dl) = failure.monetary_notice {
                        monetary_dead_letters.push(dl);
                    }
                    if failure.transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    closeout_exempt
                        .record_failure(closeout_exempt_row, failure.transitioned_to_dead_letter);
                    telemetry.record_error(&item, "failed", PARITY_ITEM_REJECTED, Some(status));
                    errors.push(safe_sync_error(&item, PARITY_ITEM_REJECTED, Some(status)));
                    shift_conflicts.extend(shift_conflict_notice(&item, response_json.as_ref()));
                } else if item.table_name == "z_reports"
                    && crate::unit_shift_readiness::response_reports_unit_shifts_open(
                        status,
                        &response_body,
                    )
                {
                    // Founder rule 13/10/2026: the server holds the Z while a
                    // phone shift of the unit is open, naming it. The Z is not
                    // wrong and the local day may already be closed here: the
                    // row waits (never a conflict, never failed by the retry
                    // budget) and goes through once the phones close.
                    let reason = crate::unit_shift_readiness::wait_reason_from_body(&response_body);
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_waiting_for_unit_shifts(
                                db,
                                &item.id,
                                &item.record_id,
                                &reason,
                                item.claim_generation,
                            )
                        })?
                    };
                    if marked.is_some() {
                        telemetry.record_deferred(
                            &item,
                            crate::unit_shift_readiness::Z_REPORT_UNIT_SHIFTS_OPEN,
                        );
                        errors.push(safe_sync_error(
                            &item,
                            crate::unit_shift_readiness::Z_REPORT_UNIT_SHIFTS_OPEN,
                            Some(status),
                        ));
                        warn!(
                            retry_secs = Z_REPORT_UNIT_SHIFTS_RETRY_SECS,
                            "Queued Z held by the server: phone shifts of this register are still open"
                        );
                    }
                } else if let Some(server_code) =
                    shift_parent_wait_response_code(status, &response_body)
                {
                    // Ω1, the sibling of the parent-order wait below: a `409`
                    // naming a shift the server does not have yet. Never a
                    // replay conflict, never "server wins".
                    let waited = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            apply_shift_wait_answer(db, &item, &server_code)
                        })?
                    };
                    if waited.is_some() {
                        telemetry.record_deferred(&item, &server_code);
                    }
                } else if is_remote_handover_frozen_response(status, &response_body) {
                    // The server refused a write against a shift whose money a
                    // remote close froze. A retry can never succeed and the
                    // write never landed, so it is never auto-resolved: a
                    // conflict that names it, for a manager.
                    let reason =
                        server_conflict_reason(&response_body, &item.table_name, &item.operation);
                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            log_conflict(
                                db,
                                &item.operation,
                                &item.record_id,
                                &item.table_name,
                                item.version,
                                item.version,
                                &item.data,
                                "manual",
                                is_monetary_item(&item),
                                false,
                            )?;
                            mark_conflict(db, &item.id, item.claim_generation, &reason)
                        })?
                    };
                    if applied.is_some() {
                        conflicts += 1;
                        closeout_exempt.record_conflict(closeout_exempt_row);
                        telemetry.record_error(
                            &item,
                            "conflict",
                            REMOTE_HANDOVER_SNAPSHOT_FROZEN,
                            Some(status),
                        );
                        errors.push(safe_sync_error(
                            &item,
                            REMOTE_HANDOVER_SNAPSHOT_FROZEN,
                            Some(status),
                        ));
                    }
                } else if item.table_name == "customer_addresses"
                    && ((status == 409 || status >= 500)
                        && is_customer_address_default_write_conflict_error(&response_body)
                        || is_success && !address_acknowledged)
                {
                    let error_code = if is_success {
                        "CUSTOMER_ADDRESS_WRITE_UNCONFIRMED"
                    } else if is_eligible_customer_address_default_failure(&response_body) {
                        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT"
                    } else {
                        "CUSTOMER_ADDRESS_WRITE_REQUIRES_REVIEW"
                    };
                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            record_customer_address_default_recovery_outcome(
                                db,
                                &item.id,
                                if is_success { "unknown" } else { "failed" },
                            )?;
                            db.execute(
                                "UPDATE parity_sync_queue SET status = 'failed',
                                attempts = attempts + 1, error_message = ?1, next_retry_at = NULL,
                                last_attempt = ?2 WHERE id = ?3 AND claim_generation = ?4",
                                params![
                                    error_code,
                                    Utc::now().to_rfc3339(),
                                    item.id,
                                    item.claim_generation
                                ],
                            )
                            .map_err(|e| e.to_string())?;
                            Ok(())
                        })?
                    };
                    if applied.is_some() {
                        failed += 1;
                        closeout_exempt.record_failure(closeout_exempt_row, false);
                        telemetry.record_error(&item, "failed", error_code, Some(status));
                        errors.push(safe_sync_error(&item, error_code, Some(status)));
                    }
                } else if item.table_name == "payments"
                    && crate::payment_review::response_reports_platform_held_refusal(
                        status,
                        &response_body,
                    )
                {
                    // Item D (founder decision 30/09/2026): the server refuses
                    // cash/card on money the delivery platform holds. The
                    // money already moved at the till, so the row is never
                    // parked as a conflict (that held the pre-Z sync as
                    // PARITY_SYNC_PARTIAL): it is set aside for review like an
                    // `already_paid` answer, its queue rows closed in the same
                    // step, and the next sync pass mirrors the order's server
                    // payments (`restore_ledgers_after_set_aside`).
                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            let now = Utc::now().to_rfc3339();
                            let outcome = crate::payment_review::set_aside_platform_held_payment(
                                db,
                                item.record_id.as_str(),
                                &now,
                            )?;
                            if let crate::payment_review::SetAsideOutcome::StatusUnavailable {
                                ..
                            } = outcome
                            {
                                crate::payment_review::hold_payment_unlinked(
                                    db,
                                    item.record_id.as_str(),
                                    &now,
                                )?;
                            }
                            mark_success(db, &item.id, item.claim_generation)
                        })?
                    };
                    if applied.is_some() {
                        processed += 1;
                        telemetry.record_outcome(&item, "processed", "platform_held_set_aside");
                    }
                } else if item.table_name == "payments"
                    && crate::payment_review::response_reports_reconciliation_required(
                        status,
                        &response_body,
                    )
                {
                    // The order changed on the server after this money was
                    // taken (another till cancelled it, or its total moved):
                    // the server admits no new receipt for it and asks for a
                    // reconciliation. The money already moved here, so it is
                    // set aside for a manager (`payments_need_review`) like a
                    // platform-held refusal, never retried into a failure.
                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            let now = Utc::now().to_rfc3339();
                            let outcome =
                                crate::payment_review::set_aside_reconciliation_required_payment(
                                    db,
                                    item.record_id.as_str(),
                                    &now,
                                )?;
                            if let crate::payment_review::SetAsideOutcome::StatusUnavailable {
                                ..
                            } = outcome
                            {
                                crate::payment_review::hold_payment_unlinked(
                                    db,
                                    item.record_id.as_str(),
                                    &now,
                                )?;
                            }
                            mark_success(db, &item.id, item.claim_generation)
                        })?
                    };
                    if applied.is_some() {
                        processed += 1;
                        telemetry.record_outcome(
                            &item,
                            "processed",
                            "reconciliation_required_set_aside",
                        );
                    }
                } else if item.module_type == "fiscal" && status == 409 {
                    // Offline-week audit #8: a fiscal 409 is never "server
                    // wins" -- that deleted the receipt unsent. When the
                    // server does not know the order yet, the receipt waits
                    // for its create (free while that create is still queued
                    // here, budgeted otherwise, so an order that never syncs
                    // ends as a visible conflict). Any other fiscal 409
                    // parks as a conflict for a manager.
                    let order_not_found =
                        is_fiscal_order_not_found_response(status, &response_body);
                    let outcome = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            if order_not_found {
                                if order_create_in_flight(db, &item.record_id) {
                                    mark_waiting_for_order_create(
                                        db,
                                        &item.id,
                                        FISCAL_ORDER_WAIT_REASON,
                                        item.claim_generation,
                                        &item.record_id,
                                    )?;
                                } else {
                                    mark_deferred(
                                        db,
                                        &item.id,
                                        FISCAL_ORDER_WAIT_REASON,
                                        item.claim_generation,
                                    )?;
                                }
                                return Ok(false);
                            }
                            let reason = server_conflict_reason(
                                &response_body,
                                &item.table_name,
                                &item.operation,
                            );
                            log_conflict(
                                db,
                                &item.operation,
                                &item.record_id,
                                &item.table_name,
                                item.version,
                                item.version,
                                &item.data,
                                "manual",
                                is_monetary_item(&item),
                                false,
                            )?;
                            mark_conflict(db, &item.id, item.claim_generation, &reason)?;
                            Ok(true)
                        })?
                    };
                    match outcome {
                        Some(false) => telemetry.record_deferred(&item, FISCAL_ORDER_WAIT_REASON),
                        Some(true) => {
                            conflicts += 1;
                            closeout_exempt.record_conflict(closeout_exempt_row);
                            telemetry.record_error(
                                &item,
                                "conflict",
                                "FISCAL_SUBMISSION_CONFLICT",
                                Some(status),
                            );
                            errors.push(safe_sync_error(
                                &item,
                                "FISCAL_SUBMISSION_CONFLICT",
                                Some(status),
                            ));
                        }
                        None => {}
                    }
                } else if is_parent_order_wait_response(status, &response_body) {
                    let reason = "Waiting for parent order sync";
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_deferred(db, &item.id, reason, item.claim_generation)
                        })?
                    };
                    if marked.is_some() {
                        telemetry.record_deferred(&item, reason);
                    }
                } else if is_table_session_close_waiting_payment_response(
                    status,
                    &response_body,
                    &item,
                ) {
                    // Item D1 (fix review 30/09/2026): while the table's own
                    // payment is still on this till, the close waits on it
                    // without spending its deferral budget; that payment's
                    // own sync state is what the operator sees. Only a close
                    // with nothing of its own in flight escalates as before.
                    let waiting_on_local_payment = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        // Unreadable: the close keeps today's deferral path.
                        table_session_payment_in_flight(&db, &item.record_id).unwrap_or_else(
                            |error| {
                                warn!(
                                    item_id = %item.id,
                                    error = %error,
                                    "table-session close: reading its table's payment failed"
                                );
                                false
                            },
                        )
                    };
                    let reason = if waiting_on_local_payment {
                        TABLE_SESSION_CLOSE_LOCAL_PAYMENT_WAIT_REASON
                    } else {
                        "Waiting for table payment sync"
                    };
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            if waiting_on_local_payment {
                                mark_waiting_on_local_payment(
                                    db,
                                    &item.id,
                                    reason,
                                    item.claim_generation,
                                )
                            } else {
                                mark_deferred(db, &item.id, reason, item.claim_generation)
                            }
                        })?
                    };
                    if marked.is_some() {
                        telemetry.record_deferred(&item, reason);
                    }
                } else if let Some(missing_modules) =
                    parse_module_required_response(status, &response_body)
                {
                    // THE-306 gating sweep item 3: fail closed, queue
                    // retained. Without this branch a MODULE_REQUIRED 403
                    // fell into the generic 4xx arm and dead-lettered the
                    // row permanently — re-acquiring the module could never
                    // drain it.
                    let reason = if missing_modules.is_empty() {
                        "MODULE_REQUIRED: organization has not acquired this item's module"
                            .to_string()
                    } else {
                        format!(
                            "MODULE_REQUIRED: organization is missing module(s): {missing_modules}"
                        )
                    };
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_module_required(db, &item.id, &reason, item.claim_generation)
                        })?
                    };
                    if marked.is_some() {
                        telemetry.record_deferred(&item, "module_required");
                        warn!(
                            module_count = missing_modules
                                .split(',')
                                .filter(|part| !part.trim().is_empty())
                                .count(),
                            "Parity item parked pending module acquisition"
                        );
                    }
                } else if let Some(mut refusal) =
                    reservation_status_refusal(status, &response_body, &item)
                {
                    // Vertical salon follow-ups item 3 (21/10/2026): another
                    // till moved the reservation on. The refused status is
                    // kept as a conflict draft and never replayed, and the
                    // till shows the server's reservation again. An exact
                    // renderer retry stays one request (see below): it parks
                    // the draft without reading the server row, and the
                    // reservation overlay stops applying it either way.
                    if refusal.server_row.is_none() && !exact_renderer_item {
                        refusal.server_row = fetch_reservation_server_row(
                            &client,
                            api_base_url,
                            api_key,
                            request_spec.terminal_id.as_str(),
                            &request_spec.endpoint,
                        )
                        .await;
                    }
                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            apply_reservation_status_refusal(db, &item, &refusal, &response_body)
                        })?
                    };
                    if applied.is_some() {
                        conflicts += 1;
                        closeout_exempt.record_conflict(closeout_exempt_row);
                        telemetry.record_error(
                            &item,
                            "conflict",
                            RESERVATION_STATUS_REJECTED,
                            Some(status),
                        );
                        errors.push(safe_sync_error(
                            &item,
                            RESERVATION_STATUS_REJECTED,
                            Some(status),
                        ));
                    }
                } else if is_replay_conflict_response(status, &response_body, &item) {
                    {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        if !is_live_generic_claim(&db, &item)? {
                            continue;
                        }
                    }
                    // A renderer exact-item retry is a single-request
                    // operation. Its authoritative conflict response is
                    // sufficient to park/classify the selected row; a lookup
                    // would violate the one-item/one-request recovery fence.
                    let server_record = if exact_renderer_item {
                        None
                    } else {
                        fetch_server_record(
                            &client,
                            api_base_url,
                            api_key,
                            request_spec.terminal_id.as_str(),
                            &item,
                        )
                        .await
                    };
                    let server_version =
                        derive_server_version(server_record.as_ref(), &response_body, item.version);
                    let is_monetary = is_monetary_item(&item);
                    // A fiscal receipt is a tax record: never auto-resolved
                    // (offline-week audit #8), whatever its stored strategy.
                    let fiscal_receipt = item.module_type == "fiscal";
                    let resolution = match item.conflict_strategy.as_str() {
                        _ if fiscal_receipt => "manual",
                        "manual" => "manual",
                        "client-wins" => "client-wins",
                        _ if is_monetary => "server-wins",
                        _ => "auto-server-wins",
                    };
                    // Ω4 (offline week, 22/10/2026): "auto server wins" deleted
                    // the row on any 409, and the record never reached the
                    // server. Only the known cases still resolve that way
                    // (`is_known_server_wins_conflict`); an unknown one parks
                    // as a conflict for review and set-aside, kept.
                    let unknown_conflict = resolution == "auto-server-wins"
                        && !is_known_server_wins_conflict(status, &response_body, &item);
                    let resolution = if unknown_conflict {
                        "manual"
                    } else {
                        resolution
                    };
                    let requires_operator_review = resolution == "manual"
                        || resolution == "client-wins"
                        || is_monetary
                        || (item.table_name == "orders" && item.operation == "UPDATE");
                    // Name the conflict from the server's own answer. The 409
                    // body carries a machine code (`DUPLICATE` for a customer
                    // whose phone already belongs to another record) and a
                    // human sentence; both are worth more to the shop than the
                    // blank the row used to get.
                    // Salon #95: a booking queued offline outside the staff schedule keeps the
                    // server's code, so Health can name it and offer «Επιβεβαίωση και αποστολή».
                    let conflict_reason = if unknown_conflict
                        && !is_schedule_confirmation_refusal(&item, &response_body)
                    {
                        UNKNOWN_CONFLICT_REVIEW.to_string()
                    } else {
                        server_conflict_reason(&response_body, &item.table_name, &item.operation)
                    };

                    let applied = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            log_conflict(
                                db,
                                &item.operation,
                                &item.record_id,
                                &item.table_name,
                                item.version,
                                server_version,
                                &item.data,
                                resolution,
                                is_monetary,
                                false,
                            )?;
                            if requires_operator_review {
                                mark_conflict(
                                    db,
                                    &item.id,
                                    item.claim_generation,
                                    conflict_reason.as_str(),
                                )
                            } else {
                                mark_success(db, &item.id, item.claim_generation)
                            }
                        })?
                    };
                    if applied.is_none() {
                        continue;
                    }

                    if requires_operator_review {
                        conflicts += 1;
                        closeout_exempt.record_conflict(closeout_exempt_row);
                        let error_message = format!(
                            "Conflict detected (HTTP {status}) requiring review: {}",
                            resolution
                        );
                        telemetry.record_error(&item, "conflict", &error_message, Some(status));
                        errors.push(safe_sync_error(&item, &error_message, Some(status)));
                    } else {
                        processed += 1;
                        telemetry.record_outcome(&item, "processed", "conflict_auto_resolved");
                    }
                } else if status == 429 {
                    let error_message = "HTTP_429_RATE_LIMITED".to_string();
                    let marked = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_rate_limited(
                                db,
                                &item.id,
                                &error_message,
                                retry_after_secs,
                                item.claim_generation,
                            )
                        })?
                    };
                    if marked.is_some() {
                        pause_queue_for_rate_limit(api_base_url, retry_after_secs);
                        failed += 1;
                        telemetry.record_error(&item, "pending", &error_message, Some(status));
                        errors.push(safe_sync_error(&item, &error_message, Some(status)));
                        warn!(
                            retry_after_secs = retry_after_secs,
                            replay = replay_send,
                            "Parity sync hit admin rate limiting; the queue holds for Retry-After"
                        );
                        break;
                    }
                } else if status == 408 {
                    let failure = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_failure_in_transaction(
                                db,
                                &item.id,
                                "HTTP_408_CLIENT_ERROR",
                                item.claim_generation,
                            )
                        })?
                    };
                    if failure.is_some_and(|f| f.applied) {
                        failed += 1;
                        telemetry.record_error(
                            &item,
                            "pending",
                            "HTTP_408_CLIENT_ERROR",
                            Some(status),
                        );
                        errors.push(safe_sync_error(
                            &item,
                            "HTTP_408_CLIENT_ERROR",
                            Some(status),
                        ));
                    }
                } else if (400..500).contains(&status) {
                    // Client error (not retriable)
                    let detailed_error = format!("HTTP {status}: {response_body}");
                    let error_code =
                        parity_client_error_code(&item.table_name, status, &response_body);
                    let resolved_at = Utc::now().to_rfc3339();
                    let outcome = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            if resolve_live_payment_total_conflict_with_conn(
                                db,
                                &item,
                                detailed_error.as_str(),
                                resolved_at.as_str(),
                            )? {
                                return Ok((true, None));
                            }
                            // A bare Z 401 waits for the same till to authenticate.
                            // It neither pauses unrelated work nor spends an attempt.
                            if item.table_name == "z_reports"
                                && error_code == "HTTP_401_CLIENT_ERROR"
                            {
                                let changed = db
                                    .execute(
                                        "UPDATE parity_sync_queue
                                         SET status='failed', next_retry_at=NULL, error_message=?3
                                         WHERE id=?1 AND claim_generation=?2 AND status='processing'",
                                        params![item.id, item.claim_generation, error_code],
                                    )
                                    .map_err(|e| format!("hold refused Z: {e}"))?;
                                let held = MarkFailureOutcome {
                                    applied: changed == 1,
                                    ..Default::default()
                                };
                                return Ok((false, Some(held)));
                            }
                            let failure = mark_failure_in_transaction(
                                db,
                                &item.id,
                                &error_code,
                                item.claim_generation,
                            )?;
                            if !failure.applied {
                                return Ok((false, Some(failure)));
                            }
                            db.execute(
                                "UPDATE parity_sync_queue
                                 SET status = 'failed', next_retry_at = NULL
                                 WHERE id = ?1 AND claim_generation = ?2",
                                params![item.id, item.claim_generation],
                            )
                            .map_err(|e| format!("mark client error failed: {e}"))?;
                            reconcile_payment_queue_mirrors(db, Some(&item.id))?;
                            Ok((false, Some(failure)))
                        })?
                    };
                    let Some((resolved, failure)) = outcome else {
                        continue;
                    };
                    if !resolved
                        && item.table_name == "orders"
                        && crate::order_state::status_only(&item.operation, &item.data)
                        && crate::order_state::transition_refused(status, &response_body)
                        && crate::order_state::heal_one(
                            conn,
                            api_base_url,
                            api_key,
                            &item.record_id,
                        )
                        .await
                        .is_ok()
                    {
                        processed += 1;
                        telemetry.record_outcome(&item, "processed", "server_order_state_adopted");
                        continue;
                    }
                    if resolved {
                        processed += 1;
                        telemetry.record_outcome(&item, "processed", "payment_total_auto_repaired");
                        continue;
                    }
                    let Some(failure) = failure else {
                        continue;
                    };
                    if !failure.applied {
                        continue;
                    }
                    if let Some(dl) = failure.monetary_notice {
                        monetary_dead_letters.push(dl);
                    }
                    if failure.transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    closeout_exempt
                        .record_failure(closeout_exempt_row, failure.transitioned_to_dead_letter);
                    telemetry.record_error(&item, "failed", &error_code, Some(status));
                    errors.push(safe_sync_error(&item, &error_code, Some(status)));
                } else {
                    // Only an acknowledgement of the complete edit can retire it.
                    let error_code = format!("HTTP_{status}_SERVER_ERROR");
                    // Ω2: a 502/503/504 is the transport failing, not this
                    // row: it is marked as before, then the pass ends.
                    let transport_failure = matches!(status, 502..=504);
                    let failure = {
                        let db = crate::database_lock::lock(conn, "parity_queue_process")
                            .map_err(|e| format!("lock: {e}"))?;
                        with_live_generic_claim(&db, &item, |db| {
                            mark_failure_in_transaction(
                                db,
                                &item.id,
                                &error_code,
                                item.claim_generation,
                            )
                        })?
                    };
                    if let Some(failure) = failure.filter(|failure| failure.applied) {
                        if let Some(dl) = failure.monetary_notice {
                            monetary_dead_letters.push(dl);
                        }
                        if failure.transitioned_to_dead_letter {
                            dead_lettered += 1;
                        }
                        failed += 1;
                        // Like a 429, a pass stopped by the transport is not
                        // tallied as closeout-exempt: the rows after it were
                        // never tried, and the Z must not proceed on it.
                        if !transport_failure {
                            closeout_exempt.record_failure(
                                closeout_exempt_row,
                                failure.transitioned_to_dead_letter,
                            );
                        }
                        telemetry.record_error(&item, "failed", &error_code, Some(status));
                        errors.push(safe_sync_error(&item, &error_code, Some(status)));
                    }
                    if transport_failure {
                        stopped_on_transport_failure = true;
                        warn!(
                            status,
                            "Parity queue pass stopped at its first transport failure"
                        );
                        break;
                    }
                }
            }
            Err(_) => {
                // Network error (retriable). Ω2: the row is marked as before,
                // then the pass ends; the rows after it were never claimed.
                let error_code = "NETWORK_ERROR".to_string();
                let failure = {
                    let db = crate::database_lock::lock(conn, "parity_queue_process")
                        .map_err(|e| format!("lock: {e}"))?;
                    with_live_generic_claim(&db, &item, |db| {
                        mark_failure_in_transaction(
                            db,
                            &item.id,
                            &error_code,
                            item.claim_generation,
                        )
                    })?
                };
                if let Some(failure) = failure.filter(|failure| failure.applied) {
                    if let Some(dl) = failure.monetary_notice {
                        monetary_dead_letters.push(dl);
                    }
                    if failure.transitioned_to_dead_letter {
                        dead_lettered += 1;
                    }
                    failed += 1;
                    telemetry.record_error(&item, "failed", &error_code, None);
                    errors.push(safe_sync_error(&item, &error_code, None));
                }
                stopped_on_transport_failure = true;
                debug!("Parity queue pass stopped at its first network failure");
                break;
            }
        }
    }

    let success = failed == 0
        && conflicts == 0
        && quarantined == 0
        && dead_lettered == 0
        && auth_outcome.is_none()
        && batch_block.is_none();
    let telemetry = {
        let db = crate::database_lock::lock(conn, "parity_queue_process")
            .map_err(|e| format!("lock: {e}"))?;
        if !exact_renderer_item {
            reconcile_payment_queue_mirrors(&db, None)?;
        }
        telemetry.finish(&db, processed, failed, conflicts, visibility)?
    };

    Ok(SyncResult {
        success,
        processed,
        acknowledged_ids,
        failed,
        conflicts,
        quarantined,
        dead_lettered,
        errors,
        monetary_dead_letters,
        auth_outcome,
        batch_block,
        telemetry,
        closeout_exempt,
        shift_conflicts,
        stopped_on_transport_failure,
    })
}

/// Longest server machine code kept on a failed customer-directory row.
const PARITY_CLIENT_ERROR_CODE_MAX_LEN: usize = 64;

/// A server machine code (`[A-Za-z0-9_]`, bounded), upper-cased, or `None`.
fn bounded_parity_machine_code(code: &str) -> Option<String> {
    let code = code.trim();
    if code.is_empty()
        || code.len() > PARITY_CLIENT_ERROR_CODE_MAX_LEN
        || !code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    Some(code.to_ascii_uppercase())
}

/// The admin application's bounded machine `code` from a JSON error body
/// (`INVALID_PHONE`, `NOT_FOUND`, ...). Display text is never kept.
fn parity_server_machine_code(response_body: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(response_body).ok()?;
    bounded_parity_machine_code(parsed.get("code")?.as_str()?)
}

/// The fiscal dispatcher's refusal code from a submit answer
/// (`422 { status: 'failed', error: { code: 'currency_unsupported', ... } }`),
/// bounded like [`parity_server_machine_code`]. Display text is never kept.
fn parity_fiscal_refusal_code(response_body: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(response_body).ok()?;
    let code = [
        parsed.pointer("/error/code"),
        parsed.get("code"),
        parsed.get("reason"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find_map(bounded_parity_machine_code);
    code
}

/// Stored `error_message` for a non-retriable 4xx replay. Customer-directory
/// rows keep the server's machine code (`HTTP_400_CLIENT_ERROR:INVALID_PHONE`)
/// so Sync health can say *why* the row stopped; the 2026-09-28 incident
/// could only be diagnosed from edge logs because the body was dropped.
/// Fiscal submissions keep the adapter's refusal code
/// (`HTTP_422_CLIENT_ERROR:CURRENCY_UNSUPPORTED`): the refused receipt holds
/// the Z, and the Z blocker and the diagnostics bundle must say why (the
/// store-currency release-safety check, see `fiscal::currency`). Z submissions
/// distinguish coded refusals from bare 401s that can resume after pairing.
fn parity_client_error_code(table_name: &str, status: u16, response_body: &str) -> String {
    if table_name == "payments"
        && status == 422
        && sync::is_payment_total_conflict_error(response_body)
    {
        return sync::payment_total_conflict_code(response_body);
    }
    let base = format!("HTTP_{status}_CLIENT_ERROR");
    if table_name == "z_reports" && status == 401 {
        // Canonical terminal codes were handled first. Never rearm a coded refusal.
        if serde_json::from_str::<Value>(response_body)
            .is_ok_and(|body| !body["code"].is_null() || !body["error"]["code"].is_null())
        {
            return format!("{base}:CODED_REFUSAL");
        }
    }
    if table_name == "orders" && crate::order_state::transition_refused(status, response_body) {
        return format!("{base}:ORDER_STATUS_TRANSITION_REFUSED");
    }
    let code = match table_name {
        "customers" | "customer_addresses" => parity_server_machine_code(response_body),
        "fiscal_submission" => parity_fiscal_refusal_code(response_body),
        // A loyalty row keeps the office's code: Sync health can say why,
        // and a coded refusal is never taken for a bare 400 of an older
        // build (`recheck_failed_loyalty_refusals_limited`).
        "loyalty_transactions" => parity_server_machine_code(response_body),
        _ => None,
    };
    match code {
        Some(code) => format!("{base}:{code}"),
        None => base,
    }
}

/// Map a queue item's module type to the appropriate admin API endpoint.
fn resolve_endpoint(item: &SyncQueueItem) -> String {
    if matches!(item.table_name.as_str(), "payments" | "payment_adjustments") {
        return resolve_financial_endpoint(item);
    }

    if let Some(endpoint) = resolve_special_entity_endpoint(item) {
        return endpoint;
    }

    match item.module_type.as_str() {
        "orders" => resolve_orders_endpoint(item),
        "customers" => resolve_customers_endpoint(item),
        "shifts" => "/api/pos/shifts/sync".to_string(),
        "financial" => "/api/pos/financial/sync".to_string(),
        "z_report" => "/api/pos/z-report/submit".to_string(),
        "loyalty" => "/api/pos/loyalty/sync".to_string(),
        // T21 (fiscalization-core THE-194): rows enqueued by
        // `fiscal::dispatcher::enqueue_for_order` go to the generic admin
        // submit endpoint, where the server-side FiscalReceiptDispatcher
        // (Req 12 — fiscalization is optional) returns HTTP 200 +
        // status='skipped' when no plugin is configured for the branch,
        // so an unset deployment cannot block the queue.
        "fiscal" => "/api/plugins/fiscal/submit".to_string(),
        _ => resolve_generic_endpoint(item),
    }
}

fn resolve_special_entity_endpoint(item: &SyncQueueItem) -> Option<String> {
    match item.table_name.as_str() {
        "inventory_adjustments" => Some("/api/pos/inventory".to_string()),
        "coupons" => Some(match item.operation.as_str() {
            "INSERT" => "/api/pos/coupons".to_string(),
            _ => format!("/api/pos/coupons/{}", item.record_id),
        }),
        "menu_categories" => Some(format!("/api/pos/sync/menu_categories/{}", item.record_id)),
        "menu_subcategories" => Some(format!("/api/pos/sync/subcategories/{}", item.record_id)),
        "menu_ingredients" => Some(format!("/api/pos/sync/ingredients/{}", item.record_id)),
        // Terminal-authenticated availability patch (pos-sync-policy: menu_combos ->
        // is_active only); the admin combos route rejects terminal keys.
        "menu_combos" => Some(format!("/api/pos/sync/menu_combos/{}", item.record_id)),
        "reservations" => Some(match item.operation.as_str() {
            "INSERT" => "/api/pos/reservations".to_string(),
            _ => format!("/api/pos/reservations/{}", item.record_id),
        }),
        "appointments" => Some(match item.operation.as_str() {
            "INSERT" => "/api/pos/appointments".to_string(),
            _ => format!("/api/pos/appointments/{}/status", item.record_id),
        }),
        "restaurant_table_sessions" => Some(match item.operation.as_str() {
            "INSERT" => "/api/pos/table-sessions".to_string(),
            _ => format!("/api/pos/table-sessions/{}", item.record_id),
        }),
        "restaurant_table_session_item_transfers" => {
            let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
            let session_id = string_field(
                &payload,
                &[
                    "source_session_id",
                    "table_session_id",
                    "tableSessionId",
                    "session_id",
                ],
            )
            .unwrap_or_else(|| item.record_id.clone());
            Some(format!(
                "/api/pos/table-sessions/{}/items/transfer",
                session_id
            ))
        }
        "restaurant_tables" => Some(format!("/api/pos/tables/{}", item.record_id)),
        "salon_staff_shifts" => Some("/api/pos/staff-schedule".to_string()),
        "drive_thru_orders" => Some("/api/pos/drive-through".to_string()),
        "rooms" => Some(format!("/api/pos/rooms/{}", item.record_id)),
        "room_checkins" => {
            // record_id is the client_request_id replay key, not the room —
            // the target room travels inside the queued capture payload.
            let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
            let room_id = string_field(&payload, &["room_id", "roomId"])
                .unwrap_or_else(|| item.record_id.clone());
            Some(format!("/api/pos/rooms/{room_id}/checkin"))
        }
        "po_receipts" => {
            // record_id is the capture-time idempotency key, not the PO —
            // the target purchase order travels inside the queued payload.
            let payload = serde_json::from_str::<Value>(&item.data).unwrap_or(Value::Null);
            let po_id = string_field(&payload, &["purchase_order_id", "purchaseOrderId"])
                .unwrap_or_else(|| item.record_id.clone());
            Some(format!("/api/pos/purchase-orders/{po_id}/receipts"))
        }
        // record_id is the capture id (also the replay key); the invoice
        // itself travels inside the queued payload.
        "supplier_import_commits" => Some("/api/pos/suppliers/import/commit".to_string()),
        "products" => Some(format!("/api/pos/products/{}", item.record_id)),
        _ => None,
    }
}

fn resolve_http_method(item: &SyncQueueItem) -> Method {
    match item.operation.as_str() {
        "UPDATE" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => Method::POST,
    }
}

fn resolve_orders_endpoint(item: &SyncQueueItem) -> String {
    match item.operation.as_str() {
        "INSERT" => "/api/pos/orders".to_string(),
        _ => "/api/pos/orders".to_string(),
    }
}

fn resolve_financial_endpoint(item: &SyncQueueItem) -> String {
    match item.table_name.as_str() {
        "payments" => "/api/pos/payments".to_string(),
        "payment_adjustments" => "/api/pos/payments/adjustments/sync".to_string(),
        "staff_order_cash_returns" => "/api/pos/staff-cash-returns/sync".to_string(),
        "driver_earnings" | "driver_earning" | "shift_expenses" | "staff_payments" => {
            "/api/pos/financial/sync".to_string()
        }
        _ => "/api/pos/financial/sync".to_string(),
    }
}

fn extract_customer_id_from_sync_payload(item: &SyncQueueItem) -> Option<String> {
    serde_json::from_str::<Value>(&item.data)
        .ok()
        .and_then(|payload| {
            payload
                .get("customer_id")
                .or_else(|| payload.get("customerId"))
                .and_then(Value::as_str)
                .map(|value| value.trim().to_string())
        })
        .filter(|value| !value.is_empty())
}

fn resolve_customers_endpoint(item: &SyncQueueItem) -> String {
    match item.table_name.as_str() {
        "customers" => match item.operation.as_str() {
            "INSERT" => "/api/pos/customers".to_string(),
            _ => format!("/api/pos/customers/{}", item.record_id),
        },
        "customer_addresses" => {
            if let Some(customer_id) = extract_customer_id_from_sync_payload(item) {
                match item.operation.as_str() {
                    "INSERT" => format!("/api/pos/customers/{customer_id}/addresses"),
                    _ => format!(
                        "/api/pos/customers/{customer_id}/addresses/{}",
                        item.record_id
                    ),
                }
            } else {
                resolve_generic_endpoint(item)
            }
        }
        _ => resolve_generic_endpoint(item),
    }
}

fn resolve_generic_endpoint(item: &SyncQueueItem) -> String {
    match item.operation.as_str() {
        "UPDATE" | "DELETE" => format!("/api/pos/sync/{}/{}", item.table_name, item.record_id),
        _ => format!("/api/pos/sync/{}", item.table_name),
    }
}

fn is_monetary_item(item: &SyncQueueItem) -> bool {
    let monetary_tables = [
        "payments",
        "payment_adjustments",
        "staff_order_cash_returns",
        "payment_transactions",
        "refund_transactions",
        "driver_earnings",
        "driver_earning",
    ];
    if monetary_tables.contains(&item.table_name.as_str()) {
        return true;
    }

    let monetary_fields = [
        "total",
        "subtotal",
        "tax",
        "discount_amount",
        "payment_amount",
        "refund_amount",
        "amount",
        "price",
        "unit_price",
        "order_total",
        "grand_total",
        "total_amount",
        "totalAmount",
        "delivery_fee",
        "deliveryFee",
        "tax_amount",
        "taxAmount",
        "discountAmount",
        "tipAmount",
        "items",
        "settlement_context",
        "tip",
        "tip_amount",
    ];

    serde_json::from_str::<Value>(&item.data)
        .ok()
        .and_then(|payload| payload.as_object().cloned())
        .map(|payload| {
            payload
                .keys()
                .any(|key| monetary_fields.contains(&key.as_str()))
        })
        .unwrap_or(false)
}

async fn fetch_server_record(
    client: &reqwest::Client,
    api_base_url: &str,
    api_key: &str,
    terminal_id: &str,
    item: &SyncQueueItem,
) -> Option<Value> {
    let endpoint = format!(
        "{}/api/pos/sync/{}/{}",
        api_base_url.trim_end_matches('/'),
        item.table_name,
        item.record_id
    );

    let mut response = client
        .get(&endpoint)
        .header("x-pos-api-key", api_key)
        .header("x-terminal-id", terminal_id)
        .header("Content-Type", "application/json")
        .send()
        .await
        .ok()?;

    crate::api::observe_account_response(&mut response).await;
    if !response.status().is_success() {
        return None;
    }

    let body = response.json::<Value>().await.ok()?;
    body.get("data").cloned().or(Some(body))
}

fn derive_server_version(
    server_record: Option<&Value>,
    conflict_body: &str,
    local_version: i64,
) -> i64 {
    let read_version = |value: &Value| -> Option<i64> {
        value
            .get("version")
            .and_then(|candidate| candidate.as_i64())
            .or_else(|| {
                value
                    .get("server_version")
                    .and_then(|candidate| candidate.as_i64())
            })
            .or_else(|| {
                value
                    .get("row_version")
                    .and_then(|candidate| candidate.as_i64())
            })
    };

    if let Some(record) = server_record {
        if let Some(version) = read_version(record) {
            return version;
        }
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(conflict_body) {
        if let Some(version) = read_version(&parsed) {
            return version;
        }
    }

    local_version + 1
}

// ---------------------------------------------------------------------------
// Set aside (offline week Ω4, founder decision 21/10/2026)
// ---------------------------------------------------------------------------
//
// A record the server refused for good used to hold every Z with no way
// round it but wiping the queue. A manager may now set its queue row aside
// (own-PIN approval, the 1.4.135 parking primitive, in the Health command):
// the row and its record stay on this till, keep their terminal status, are
// never sent again on their own, and leave the Z gates; the Z lists them as
// "not on the server". The listing is `parity_sync_set_aside` (migration
// v104). No row is ever set aside automatically (`.claude/rules/health-recovery.md`).

/// Refusal of a send or retry of a row a manager set aside: undo the
/// set-aside first.
pub(crate) const PARITY_ITEM_SET_ASIDE: &str = "PARITY_ITEM_SET_ASIDE";

/// The stored reason of a row the server answered with a `409` the till
/// does not know (Ω4). It used to resolve "server wins" and delete the row;
/// it now parks as a conflict for review, and may be set aside.
pub(crate) const UNKNOWN_CONFLICT_REVIEW: &str = "UNKNOWN_CONFLICT_REVIEW";

/// Rows [`rows_waiting_on_queue_row`] returns at most.
const SET_ASIDE_GROUP_LIMIT: i64 = 500;

/// SQL predicate: the queue row aliased `alias` is not set aside.
pub(crate) fn set_aside_exclusion_sql(alias: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM parity_sync_set_aside AS set_aside \
         WHERE set_aside.queue_id = {alias}.id)"
    )
}

/// Whether a manager set this queue row aside.
/// Salon #95 (founder 29/11/2026, «Προειδοποίηση»): the server's code for a booking outside the staff schedule
/// that needs a confirmation (`SCHEDULE_CONFIRMATION_REQUIRED`, HTTP 409).
pub(crate) const SCHEDULE_CONFIRMATION_REQUIRED_CODE: &str = "SCHEDULE_CONFIRMATION_REQUIRED";

fn is_schedule_confirmation_refusal(item: &SyncQueueItem, response_body: &str) -> bool {
    item.table_name == "appointments"
        && serde_json::from_str::<Value>(response_body)
            .ok()
            .and_then(|body| body.get("code").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|code| code == SCHEDULE_CONFIRMATION_REQUIRED_CODE)
}

/// Salon #95: the staff member on shift confirms a booking the server refused outside the schedule. In one
/// transaction the same queued write (same row, same client request id) gains the confirmation and is due again;
/// the audit log keeps its original payload and who confirmed. Only an appointment row parked as a conflict with
/// exactly that code, and not set aside, qualifies.
pub(crate) fn confirm_appointment_schedule(
    conn: &Connection,
    item_id: &str,
    staff_id: &str,
) -> Result<(), String> {
    if item_id.trim().is_empty() || staff_id.trim().is_empty() {
        return Err("SCHEDULE_CONFIRMATION_INVALID".into());
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("schedule confirmation: {e}"))?;
    let row: Option<(String, String, String, Option<String>, String, String, i64)> = tx
        .query_row(
            "SELECT table_name, operation, status, error_message, data, record_id, version
             FROM parity_sync_queue WHERE id = ?1",
            [item_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("schedule confirmation: {e}"))?;
    let Some((table, operation, status, error, data, record_id, version)) = row else {
        return Err("SCHEDULE_CONFIRMATION_ROW_MISSING".into());
    };
    if table != "appointments"
        || status != "conflict"
        || !error
            .as_deref()
            .unwrap_or("")
            .contains(SCHEDULE_CONFIRMATION_REQUIRED_CODE)
        || queue_row_is_set_aside(&tx, item_id)?
    {
        return Err("SCHEDULE_CONFIRMATION_NOT_ELIGIBLE".into());
    }
    let mut body: Value =
        serde_json::from_str(&data).map_err(|_| "SCHEDULE_CONFIRMATION_PAYLOAD_INVALID")?;
    body.as_object_mut()
        .ok_or("SCHEDULE_CONFIRMATION_PAYLOAD_INVALID")?
        .insert(
            "schedule_override".into(),
            serde_json::json!({ "confirmed": true, "confirmed_by_staff_id": staff_id }),
        );
    log_conflict(
        &tx,
        &operation,
        &record_id,
        "appointments",
        version,
        version,
        &data,
        &format!("schedule-confirmed-by:{staff_id}"),
        false,
        true,
    )?;
    let changed = tx
        .execute(
            "UPDATE parity_sync_queue
             SET data = ?1, status = 'pending', error_message = NULL, next_retry_at = NULL, attempts = 0
             WHERE id = ?2 AND data = ?3 AND status = 'conflict'",
            params![body.to_string(), item_id, data],
        )
        .map_err(|e| format!("schedule confirmation: {e}"))?;
    if changed != 1 {
        return Err("SCHEDULE_CONFIRMATION_ROW_CHANGED".into());
    }
    tx.commit()
        .map_err(|e| format!("schedule confirmation: {e}"))
}

pub(crate) fn queue_row_is_set_aside(conn: &Connection, queue_id: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM parity_sync_set_aside WHERE queue_id = ?1)",
        params![queue_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue read set-aside listing: {e}"))
}

/// One row of `parity_sync_set_aside`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAsideEntry {
    pub queue_id: String,
    pub table_name: String,
    pub record_id: String,
    pub z_report_id: Option<String>,
    pub reason_code: String,
    pub server_message: Option<String>,
    pub set_aside_by_staff_id: String,
    pub set_aside_at: String,
    pub organization_id: String,
}

fn map_set_aside_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<SetAsideEntry> {
    Ok(SetAsideEntry {
        queue_id: row.get(0)?,
        table_name: row.get(1)?,
        record_id: row.get(2)?,
        z_report_id: row.get(3)?,
        reason_code: row.get(4)?,
        server_message: row.get(5)?,
        set_aside_by_staff_id: row.get(6)?,
        set_aside_at: row.get(7)?,
        organization_id: row.get(8)?,
    })
}

const SET_ASIDE_ENTRY_COLUMNS: &str = "queue_id, table_name, record_id, z_report_id, reason_code, \
     server_message, set_aside_by_staff_id, set_aside_at, organization_id";

/// Every set-aside row, oldest first (the Z's "not on the server" lines and
/// Health read them).
#[allow(dead_code)] // Health / Z readers (W2) may read the table directly.
pub(crate) fn list_set_aside_entries(conn: &Connection) -> Result<Vec<SetAsideEntry>, String> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT {SET_ASIDE_ENTRY_COLUMNS} FROM parity_sync_set_aside
             ORDER BY set_aside_at ASC, queue_id ASC"
        ))
        .map_err(|e| format!("sync_queue list set-aside prepare: {e}"))?;
    let entries = statement
        .query_map([], map_set_aside_entry)
        .map_err(|e| format!("sync_queue list set-aside query: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sync_queue list set-aside read: {e}"))?;
    Ok(entries)
}

/// Run `operation` in its own `BEGIN IMMEDIATE` transaction, or inside the
/// caller's when one is already open (a Health command that authorizes and
/// sets aside in one transaction).
fn in_own_transaction<T>(
    conn: &Connection,
    operation: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    if conn.is_autocommit() {
        retry_transaction(conn, operation)
    } else {
        operation(conn)
    }
}

fn load_queue_row(conn: &Connection, queue_id: &str) -> Result<Option<SyncQueueItem>, String> {
    conn.query_row(
        "SELECT id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, next_retry_at,
                retry_delay_ms, priority, COALESCE(module_type, 'orders'),
                conflict_strategy, version, claim_generation, status
           FROM parity_sync_queue
          WHERE id = ?1",
        params![queue_id],
        map_internal_queue_item,
    )
    .optional()
    .map_err(|e| format!("sync_queue load queue row: {e}"))
}

/// Whether a stored failure is a refusal for good (Ω4 eligibility): a typed
/// non-retryable code, a 4xx other than 408/425/429, a refused offline
/// check-in, an unknown 409, a local preparation that cannot succeed. Not a
/// transport failure, a rate limit, a server error or a missing terminal
/// identity, which heal on their own or by a retry.
pub(crate) fn is_refused_for_good(error_message: &str, module_type: &str) -> bool {
    let error = error_message.trim();
    if error.is_empty() || error == REPAIR_RESERVED_OWNER_QUARANTINED {
        return false;
    }
    let code = bounded_queue_error_code(error).unwrap_or_default();
    if is_safe_transient_retry(&code, module_type) || is_safe_transient_retry(error, module_type) {
        return false;
    }
    if ["HTTP_5", "HTTP_408", "HTTP_425", "HTTP_429"]
        .iter()
        .any(|prefix| code.starts_with(prefix))
    {
        return false;
    }
    let lower = error.to_ascii_lowercase();
    !(lower.contains("terminal_id") || lower.contains("rate limit"))
}

/// Whether a queued row of `table_name`/`record_id` is set aside (`INSERT`
/// rows only when `insert_only`).
fn record_row_set_aside(
    conn: &Connection,
    table_name: &str,
    record_id: &str,
    insert_only: bool,
    organization_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM parity_sync_queue AS queued
             JOIN parity_sync_set_aside AS set_aside ON set_aside.queue_id = queued.id
             WHERE queued.table_name = ?1
               AND queued.record_id = ?2
               AND (?3 = 0 OR queued.operation = 'INSERT')
               AND queued.organization_id = ?4
         )",
        params![
            table_name,
            record_id,
            i64::from(insert_only),
            organization_id
        ],
        |row| row.get(0),
    )
    .map_err(|e| format!("sync_queue read parent set-aside: {e}"))
}

/// Whether a pending row waits for a parent a manager set aside: a row of a
/// shift whose opening is set aside, a row of an order whose create is set
/// aside, a refund of a payment set aside. Such a row can never go out on
/// its own, so it may be set aside with its parent as one group.
fn waiting_parent_is_set_aside(conn: &Connection, row: &SyncQueueItem) -> Result<bool, String> {
    let error = row.error_message.as_deref().unwrap_or_default();
    let payload = serde_json::from_str::<Value>(&row.data).unwrap_or(Value::Null);
    if error.starts_with(SHIFT_WAITING_FOR_CHECK_IN) {
        // A shift's own close or transfer waits for that shift's opening.
        let shift_ids = if row.table_name == "staff_shifts" {
            vec![string_field(&payload, &["shiftId", "shift_id"])
                .unwrap_or_else(|| row.record_id.trim().to_string())]
        } else {
            shift_ids_named_by(row, &payload)
        };
        for shift_id in shift_ids {
            if record_row_set_aside(
                conn,
                "staff_shifts",
                shift_id.trim(),
                true,
                &row.organization_id,
            )? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if error.starts_with("Waiting for parent order") || error == FISCAL_ORDER_WAIT_REASON {
        let order_id = if row.table_name == "orders" || row.module_type == "fiscal" {
            Some(row.record_id.clone())
        } else {
            string_field(&payload, &["orderId", "order_id"])
        };
        return match order_id {
            // Dispatch also waits behind an order UPDATE. Its retained edit
            // must be set aside with the money waiting on that same order.
            Some(order_id) => {
                record_row_set_aside(conn, "orders", order_id.trim(), false, &row.organization_id)
            }
            None => Ok(false),
        };
    }
    if error.starts_with("Waiting for parent payment") {
        return match string_field(&payload, &["paymentId", "payment_id"]) {
            Some(payment_id) => record_row_set_aside(
                conn,
                "payments",
                payment_id.trim(),
                false,
                &row.organization_id,
            ),
            None => Ok(false),
        };
    }
    Ok(false)
}

/// The pending rows that wait on this queue row and can never go out while it
/// is set aside: the rows of a shift's opening, the rows of an order's create,
/// the refunds of a payment. Health offers them with it as one group (the
/// caller sets each aside; nothing here changes).
#[allow(dead_code)] // For the Health group set-aside (W2).
pub(crate) fn rows_waiting_on_queue_row(
    conn: &Connection,
    queue_id: &str,
) -> Result<Vec<String>, String> {
    dependent_queue_rows(conn, queue_id, false)
}
/// The retained group can originate in Health as well as in support. Its
/// unchanged dependency waits prove membership even after markers were added.
pub(crate) fn retained_set_aside_group(
    conn: &Connection,
    root: &str,
) -> Result<Vec<String>, String> {
    if !queue_row_is_set_aside(conn, root)? {
        return Err("SET_ASIDE_NOT_FOUND".into());
    }
    let mut group = vec![root.to_string()];
    let mut i = 0;
    while i < group.len() {
        for id in dependent_queue_rows(conn, &group[i], true)? {
            if queue_row_is_set_aside(conn, &id)? && !group.contains(&id) {
                group.push(id)
            }
        }
        if group.len() > SET_ASIDE_GROUP_LIMIT as usize {
            return Err("SET_ASIDE_NOT_ELIGIBLE".into());
        }
        i += 1;
    }
    Ok(group)
}
fn dependent_queue_rows(
    conn: &Connection,
    queue_id: &str,
    including_set_aside: bool,
) -> Result<Vec<String>, String> {
    let Some(parent) = load_queue_row(conn, queue_id)? else {
        return Ok(Vec::new());
    };
    let not_set_aside = if including_set_aside {
        "1".to_string()
    } else {
        set_aside_exclusion_sql("waiting")
    };
    let payload = serde_json::from_str::<Value>(&parent.data).unwrap_or(Value::Null);
    let (sql, key): (String, String) = match (parent.table_name.as_str(), parent.operation.as_str())
    {
        ("staff_shifts", "INSERT") => {
            let shift_id = string_field(&payload, &["shiftId", "shift_id"])
                .unwrap_or_else(|| parent.record_id.trim().to_string());
            (
                format!(
                    "SELECT waiting.id FROM parity_sync_queue AS waiting
                      WHERE waiting.status = 'pending' AND waiting.id <> ?1
                        AND waiting.error_message = ?2 AND {not_set_aside}
                      ORDER BY waiting.created_at ASC, waiting.id ASC LIMIT ?3"
                ),
                waiting_for_shift_open_reason(&shift_id),
            )
        }
        ("orders", "INSERT" | "UPDATE") => (
            format!(
                "SELECT waiting.id FROM parity_sync_queue AS waiting
                  WHERE waiting.status = 'pending' AND waiting.id <> ?1
                    AND waiting.organization_id = (SELECT organization_id FROM parity_sync_queue WHERE id = ?1)
                    AND (waiting.error_message LIKE 'Waiting for parent order%'
                         OR waiting.error_message = '{FISCAL_ORDER_WAIT_REASON}')
                    AND (waiting.record_id = ?2
                         OR (json_valid(waiting.data) AND COALESCE(
                               json_extract(waiting.data, '$.orderId'),
                               json_extract(waiting.data, '$.order_id')) = ?2))
                    AND {not_set_aside}
                  ORDER BY waiting.created_at ASC, waiting.id ASC LIMIT ?3"
            ),
            parent.record_id.trim().to_string(),
        ),
        ("payments", _) => (
            format!(
                "SELECT waiting.id FROM parity_sync_queue AS waiting
                  WHERE waiting.status = 'pending' AND waiting.id <> ?1
                    AND waiting.table_name = 'payment_adjustments'
                    AND waiting.error_message LIKE 'Waiting for parent payment%'
                    AND json_valid(waiting.data) AND COALESCE(
                          json_extract(waiting.data, '$.paymentId'),
                          json_extract(waiting.data, '$.payment_id')) = ?2
                    AND {not_set_aside}
                  ORDER BY waiting.created_at ASC, waiting.id ASC LIMIT ?3"
            ),
            parent.record_id.trim().to_string(),
        ),
        _ => return Ok(Vec::new()),
    };
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| format!("sync_queue rows waiting on a row prepare: {e}"))?;
    let ids = statement
        .query_map(params![queue_id, key, SET_ASIDE_GROUP_LIMIT], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| format!("sync_queue rows waiting on a row query: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sync_queue rows waiting on a row read: {e}"))?;
    Ok(ids)
}

/// A bounded machine code for a set-aside reason: `[A-Za-z0-9_.-]`, at most
/// 64 characters, any other character folded to `_` (the Health command
/// passes the row's own leading error code). `None` when nothing is left.
fn bounded_set_aside_reason(reason: &str) -> Option<String> {
    let folded: String = reason
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let code = folded.trim_matches('_');
    (!code.is_empty()).then(|| code.to_string())
}

/// Set aside one queue row (Ω4). The caller has already approved the action
/// with the manager's own PIN (the 1.4.135 parking primitive) and passes the
/// approving staff member and a reason code. In one transaction: the
/// `parity_sync_set_aside` listing (who, when, why, the server's message)
/// and a `recovery_action_log` entry. The queue row keeps its status and
/// payload: nothing is deleted, nothing is sent. Eligible: a row the server
/// refused for good (`failed` / `conflict`, see [`is_refused_for_good`]), a
/// pending row the server holds for a shift not queued here
/// (`SHIFT_WAITING_ON_SERVER`), or a pending row that can only wait on a
/// parent already set aside ([`rows_waiting_on_queue_row`]). Rows that never
/// hold a Z (the customer directory) and native repair rows are refused.
pub(crate) fn set_aside_queue_row(
    conn: &Connection,
    queue_id: &str,
    staff_id: &str,
    reason: &str,
) -> Result<SetAsideEntry, String> {
    set_aside_exact_row(conn, queue_id, staff_id, reason, true)
}

/// Group membership and all writes are fenced by the confirmed executor.
pub(crate) fn set_aside_confirmed_row(
    conn: &Connection,
    queue_id: &str,
    actor: &str,
) -> Result<SetAsideEntry, String> {
    set_aside_exact_row(conn, queue_id, actor, "founder_confirmed", false)
}

pub(crate) fn support_set_aside_owner_check(
    conn: &Connection,
    queue_id: &str,
) -> Result<(), String> {
    let row = set_aside_owner_candidate(conn, queue_id)?;
    if is_closeout_exempt_row(&row.table_name, &row.module_type) {
        return Err("SET_ASIDE_NOT_A_Z_GATE".into());
    }
    Ok(())
}

fn set_aside_owner_candidate(conn: &Connection, queue_id: &str) -> Result<SyncQueueItem, String> {
    let row = load_queue_row(conn, queue_id)?.ok_or_else(|| "SET_ASIDE_NOT_FOUND".to_string())?;
    // Native repair rows and repair-settlement money have their own
    // recovery routes; a refused table batch (not replayable) may still
    // be set aside, so the replay predicate is not asked here.
    let reserved = semantic_reserved_repair_owner_predicate("parity_sync_queue");
    let repair_money = semantic_repair_financial_queue_owner_predicate("parity_sync_queue");
    let (reserved, repair_money): (bool, bool) = conn
        .query_row(
            &format!("SELECT ({reserved}), ({repair_money}) FROM parity_sync_queue WHERE id = ?1"),
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("sync_queue set-aside owner guard: {e}"))?;
    if reserved {
        return Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string());
    }
    if repair_money {
        return Err("REPAIR_SETTLEMENT_ROUTE_REQUIRED".to_string());
    }
    Ok(row)
}

fn set_aside_exact_row(
    conn: &Connection,
    queue_id: &str,
    staff_id: &str,
    reason: &str,
    wake_related: bool,
) -> Result<SetAsideEntry, String> {
    let staff_id = staff_id.trim();
    if staff_id.is_empty() || staff_id.len() > 128 {
        return Err("SET_ASIDE_STAFF_REQUIRED".to_string());
    }
    let reason_code =
        bounded_set_aside_reason(reason).ok_or_else(|| "SET_ASIDE_REASON_INVALID".to_string())?;
    in_own_transaction(conn, |conn| {
        let row = set_aside_owner_candidate(conn, queue_id)?;
        if queue_row_is_set_aside(conn, queue_id)? {
            return Err("SET_ASIDE_ALREADY".to_string());
        }
        if is_closeout_exempt_row(&row.table_name, &row.module_type) {
            return Err("SET_ASIDE_NOT_A_Z_GATE".to_string());
        }
        let eligible = match row.status.as_str() {
            "failed" | "conflict" => is_refused_for_good(
                row.error_message.as_deref().unwrap_or_default(),
                &row.module_type,
            ),
            // A row the server holds for a shift that is not queued here
            // (Ω1) may wait forever: like a refusal, a manager may set it
            // aside.
            "pending" => {
                row.error_message
                    .as_deref()
                    .is_some_and(|error| error.starts_with(SHIFT_WAITING_ON_SERVER))
                    || waiting_parent_is_set_aside(conn, &row)?
            }
            _ => false,
        };
        if !eligible {
            return Err("SET_ASIDE_NOT_ELIGIBLE".to_string());
        }

        let now = Utc::now().to_rfc3339();
        let server_message = row
            .error_message
            .as_deref()
            .map(normalize_conflict_reason)
            .filter(|message| !message.trim().is_empty());
        let entry = SetAsideEntry {
            queue_id: row.id.clone(),
            table_name: row.table_name.clone(),
            record_id: row.record_id.clone(),
            z_report_id: None,
            reason_code: reason_code.clone(),
            server_message,
            set_aside_by_staff_id: staff_id.to_string(),
            set_aside_at: now.clone(),
            organization_id: row.organization_id.clone(),
        };
        conn.execute(
            &format!(
                "INSERT INTO parity_sync_set_aside ({SET_ASIDE_ENTRY_COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
            ),
            params![
                entry.queue_id,
                entry.table_name,
                entry.record_id,
                entry.z_report_id,
                entry.reason_code,
                entry.server_message,
                entry.set_aside_by_staff_id,
                entry.set_aside_at,
                entry.organization_id,
            ],
        )
        .map_err(|e| format!("sync_queue write set-aside listing: {e}"))?;
        // What waited only for this row (a Z for its window's money or an
        // earlier Z, an order create for its checkout's loyalty release, a
        // shift opening for an earlier shift row) looks again in the next
        // pass, not at its recheck.
        if wake_related {
            wake_rows_after_success(conn, &row)?;
        }
        let evidence = serde_json::json!({
            "queueId": row.id,
            "tableName": row.table_name,
            "recordId": row.record_id,
            "operation": row.operation,
            "status": row.status,
            "errorCode": row.error_message.as_deref().and_then(bounded_queue_error_code),
            "reasonCode": reason_code,
        });
        conn.execute(
            "INSERT INTO recovery_action_log
                (id, action_id, issue_code, entity_type, entity_id, success, message,
                 actor_staff_id, payload_json, created_at)
             VALUES (?1, 'parity_set_aside', ?2, 'parity_sync_queue', ?3, 1, ?4, ?5, ?6, ?7)",
            params![
                Uuid::new_v4().to_string(),
                reason_code,
                row.id,
                "Queue row set aside: kept on this till, never sent on its own, out of the Z gates",
                staff_id,
                evidence.to_string(),
                now,
            ],
        )
        .map_err(|e| format!("sync_queue audit set-aside: {e}"))?;
        info!(
            queue_id = %row.id,
            table = %row.table_name,
            reason = %reason_code,
            "Parity row set aside by a manager"
        );
        Ok(entry)
    })
}

/// Undo a set-aside (Ω4, manager PIN approved by the caller): the listing
/// goes, in one transaction with its `recovery_action_log` entry. The row
/// keeps its status (failed or a conflict), so it holds the Z again and a
/// retry may send it.
pub(crate) fn undo_set_aside(
    conn: &Connection,
    queue_id: &str,
    staff_id: &str,
) -> Result<(), String> {
    let staff_id = staff_id.trim();
    if staff_id.is_empty() || staff_id.len() > 128 {
        return Err("SET_ASIDE_STAFF_REQUIRED".to_string());
    }
    in_own_transaction(conn, |conn| {
        let entry = conn
            .query_row(
                &format!(
                    "SELECT {SET_ASIDE_ENTRY_COLUMNS} FROM parity_sync_set_aside WHERE queue_id = ?1"
                ),
                params![queue_id],
                map_set_aside_entry,
            )
            .optional()
            .map_err(|e| format!("sync_queue read set-aside entry: {e}"))?
            .ok_or_else(|| "SET_ASIDE_NOT_FOUND".to_string())?;
        // A manager may still return a row a Z already lists (unchanged store
        // rule). Support refuses such a row before it calls this owner.
        conn.execute(
            "DELETE FROM parity_sync_set_aside WHERE queue_id = ?1",
            params![queue_id],
        )
        .map_err(|e| format!("sync_queue undo set-aside: {e}"))?;
        let now = Utc::now().to_rfc3339();
        let evidence = serde_json::to_value(&entry)
            .map_err(|e| format!("sync_queue undo set-aside evidence: {e}"))?;
        conn.execute(
            "INSERT INTO recovery_action_log
                (id, action_id, issue_code, entity_type, entity_id, success, message,
                 actor_staff_id, payload_json, created_at)
             VALUES (?1, 'parity_set_aside_undo', ?2, 'parity_sync_queue', ?3, 1, ?4, ?5, ?6, ?7)",
            params![
                Uuid::new_v4().to_string(),
                entry.reason_code,
                queue_id,
                "Set-aside undone: the row holds the Z again and may be retried",
                staff_id,
                evidence.to_string(),
                now,
            ],
        )
        .map_err(|e| format!("sync_queue audit undo set-aside: {e}"))?;
        info!(queue_id = %queue_id, "Parity row set-aside undone by a manager");
        Ok(())
    })
}

/// Ω4: the replay conflicts the till still resolves "server wins" (the row
/// is removed): a table's live status (`restaurant_tables`), and a version
/// conflict the server states (`412`, or a `409` naming a version) on the
/// server-owned catalog, settings and operations rows. Every other 409 that
/// used to be "auto server wins" is not understood here: it parks as a
/// conflict (`UNKNOWN_CONFLICT_REVIEW`) for review and set-aside, and the
/// record is kept.
fn is_known_server_wins_conflict(status: u16, response_body: &str, item: &SyncQueueItem) -> bool {
    if item.table_name == "restaurant_tables" && item.operation == "UPDATE" {
        return true;
    }
    if status != 409 {
        // Matched by `is_replay_conflict_response` only through its explicit
        // version-conflict language on the server-owned tables.
        return true;
    }
    let lower = response_body.to_ascii_lowercase();
    let states_version_conflict = [
        "version conflict",
        "version mismatch",
        "stale version",
        "expected_version",
        "expected version",
        "optimistic lock",
        "updated by another terminal",
        "already changed",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    states_version_conflict
        && (matches!(
            item.table_name.as_str(),
            "menu_categories"
                | "menu_subcategories"
                | "menu_ingredients"
                | "menu_combos"
                | "products"
                | "rooms"
                | "branch_settings"
                | "terminal_settings"
                | "local_settings"
        ) || matches!(
            item.module_type.as_str(),
            "catalog" | "settings" | "operations"
        ))
}

// ---------------------------------------------------------------------------
// Use rusqlite::OptionalExtension for query_row returning Option
// ---------------------------------------------------------------------------
use rusqlite::OptionalExtension;

#[cfg(test)]
#[path = "tests/sync_queue_engine.rs"]
pub(crate) mod tests;

/// A conflict reason is stored and exported: bounded without ever keeping
/// part of a number or email (review 30/09/2026).
#[cfg(test)]
mod conflict_reason_bound_tests {
    use super::*;

    #[test]
    fn a_long_conflict_reason_never_keeps_part_of_a_number() {
        for offset in 360..410 {
            let reason = format!(
                "{} Key (phone)=(+41 79 123 45 67) already exists for maria.papadopoulou@example.com",
                "detail ".repeat(offset / 7) + &"d".repeat(offset % 7)
            );
            let stored = normalize_conflict_reason(&reason);
            assert!(stored.chars().count() <= 400, "{offset}");
            assert!(
                !stored.contains("79 1") && !stored.contains("maria"),
                "{offset}: {stored}"
            );
        }
        // A short reason is stored as it came.
        assert_eq!(
            normalize_conflict_reason("  Order   already  paid "),
            "Order already paid"
        );
    }
}

/// Health "Sync now" on the desktop parity queue (review 30/09/2026).
#[cfg(test)]
mod health_make_due_tests {
    use super::*;

    fn connection() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        create_tables(&conn).expect("create sync queue tables");
        crate::db::set_setting(&conn, "terminal", "__ignore_keyring", "1")
            .expect("disable keyring reads");
        conn
    }

    fn seed(conn: &Connection, id: &str, status: &str, next_retry_at: Option<&str>) {
        conn.execute(
            "INSERT INTO parity_sync_queue
                (id, table_name, record_id, operation, data, organization_id, attempts,
                 last_attempt, error_message, next_retry_at, retry_delay_ms, status)
             VALUES (?1, 'orders', ?1, 'UPDATE', '{}', 'org-1', 2,
                 '2026-09-30T10:00:00Z', 'HTTP 503', ?2, 4000, ?3)",
            params![id, next_retry_at, status],
        )
        .expect("seed parity row");
    }

    fn row(conn: &Connection, id: &str) -> (i64, Option<String>, Option<String>, i64) {
        conn.query_row(
            "SELECT attempts, next_retry_at, error_message, retry_delay_ms
               FROM parity_sync_queue WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read parity row")
    }

    #[test]
    fn makes_only_waiting_pending_rows_due_and_records_their_retry_times_first() {
        let conn = connection();
        let later = (Utc::now() + ChronoDuration::minutes(12)).to_rfc3339();
        let earlier = (Utc::now() - ChronoDuration::minutes(1)).to_rfc3339();
        seed(&conn, "a-waiting", "pending", Some(&later));
        seed(&conn, "b-due", "pending", Some(&earlier));
        seed(&conn, "c-never-tried", "pending", None);
        seed(&conn, "d-failed", "failed", Some(&later));
        seed(&conn, "e-conflict", "conflict", Some(&later));
        seed(&conn, "f-processing", "processing", Some(&later));

        let ids: Vec<String> = [
            "a-waiting",
            "b-due",
            "c-never-tried",
            "d-failed",
            "e-conflict",
            "f-processing",
            "a-waiting",
            "missing",
        ]
        .iter()
        .map(|id| id.to_string())
        .collect();
        let result =
            renderer_make_items_due(&conn, &ids, "fiscal_queue_not_empty").expect("make due");

        assert_eq!(
            result.made_due,
            vec![MadeDueRow {
                id: "a-waiting".to_string(),
                next_retry_at: Some(later.clone()),
            }]
        );
        // Only the retry time changed: attempts, error and delay stay.
        assert_eq!(
            row(&conn, "a-waiting"),
            (2, None, Some("HTTP 503".to_string()), 4000)
        );
        for (id, retry_at) in [
            ("b-due", Some(earlier.clone())),
            ("c-never-tried", None),
            ("d-failed", Some(later.clone())),
            ("e-conflict", Some(later.clone())),
            ("f-processing", Some(later.clone())),
        ] {
            assert_eq!(row(&conn, id).1, retry_at, "{id}");
        }
        // The retry time is in the audit log, as pending (scheduling is not healing).
        let audit_id = result.audit_id.expect("audit id");
        let (action_id, issue_code, success, payload): (String, String, i64, String) = conn
            .query_row(
                "SELECT action_id, issue_code, success, payload_json
                   FROM recovery_action_log WHERE id = ?1",
                [&audit_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("audit row");
        assert_eq!(
            (action_id.as_str(), issue_code.as_str(), success),
            ("syncNow", "fiscal_queue_not_empty", 0)
        );
        let payload: Value = serde_json::from_str(&payload).expect("payload json");
        assert_eq!(payload["outcome"], "pending");
        assert_eq!(
            payload["madeDue"],
            serde_json::json!([{ "id": "a-waiting", "nextRetryAt": later }])
        );
    }

    #[test]
    fn writes_nothing_when_no_row_waits_and_caps_the_rows() {
        let conn = connection();
        seed(&conn, "due", "pending", None);
        let nothing =
            renderer_make_items_due(&conn, &["due".to_string()], "sync_stuck").expect("make due");
        assert_eq!(
            nothing,
            MakeDueResult {
                made_due: vec![],
                audit_id: None
            }
        );
        let audits: i64 = conn
            .query_row("SELECT COUNT(*) FROM recovery_action_log", [], |row| {
                row.get(0)
            })
            .expect("count audits");
        assert_eq!(audits, 0);

        let later = (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339();
        let ids: Vec<String> = (0..30).map(|index| format!("row-{index:02}")).collect();
        for id in &ids {
            seed(&conn, id, "pending", Some(&later));
        }
        let capped = renderer_make_items_due(&conn, &ids, "sync_stuck").expect("make due");
        assert_eq!(capped.made_due.len(), MAX_MAKE_DUE_ROWS);
    }

    #[test]
    fn reads_renderer_visible_rows_by_id() {
        let conn = connection();
        seed(&conn, "a", "pending", None);
        seed(&conn, "b", "failed", None);
        let items = renderer_items_by_id(
            &conn,
            &[
                "b".to_string(),
                "a".to_string(),
                "gone".to_string(),
                " ".to_string(),
            ],
        )
        .expect("items by id");
        let mut ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["a", "b"]);
        assert!(renderer_items_by_id(&conn, &[]).expect("empty").is_empty());
    }
}

#[cfg(test)]
#[path = "edit_canonical_drift_tests.rs"]
pub(crate) mod edit_canonical_drift_tests;

#[cfg(test)]
#[path = "sync_queue_scaling_tests.rs"]
mod scaling_tests;

#[cfg(test)]
mod confirmed_queue_tests;

/// «Υπηρεσίες» (founder 29/11/2026): a sale of services keeps its own type in the local queue.
#[cfg(test)]
mod service_sale_type_tests {
    #[test]
    fn a_service_sale_keeps_its_type_and_a_pickup_stays_a_pickup() {
        assert_eq!(
            super::normalize_order_type_for_insert(Some("service")),
            "service"
        );
        assert_eq!(
            super::normalize_order_type_for_insert(Some("pickup")),
            "pickup"
        );
        assert_eq!(
            super::normalize_order_type_for_insert(Some("unknown")),
            "pickup"
        );
    }
}
