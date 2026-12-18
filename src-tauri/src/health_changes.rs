//! Tells Health at once that something it shows has changed.
//!
//! Founder, 16/12/2026: Health must be «αντικειμενική και άμεσα ενημερωμένη
//! για οτιδήποτε συμβαίνει στο pos-tauri». It was read when opened and every
//! 30 seconds, so a payment or a closed shift showed up late, and many writes
//! (recording a payment among them) announce nothing to the screen.
//!
//! The database itself reports the write: the till's business connections
//! ([`crate::db::init`]) and the ones its recoveries write with
//! ([`crate::order_notice_recovery::observer_connection`]) mark a commit that
//! touched a table Health reads. A support command counts its own writes with
//! the same hook, so the 30-second read shows those.
//! Nothing is asked of the server and no write waits: the mark is one atomic
//! store, and the reads that follow use Health's own read-only connection.
//! The 30-second read stays as the safety net.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{hooks::Action, Connection};
use tokio::sync::Notify;

/// The tables behind what Health shows: orders, money, drivers, shifts, the
/// queues to the server, printing and the Z.
const WATCHED: [&str; 17] = [
    "orders",
    "order_payments",
    "payment_adjustments",
    "unresolved_remote_payments",
    "driver_earnings",
    "staff_shifts",
    "cash_drawer_sessions",
    "shift_expenses",
    "staff_payments",
    "staff_order_cash_returns",
    "sync_queue",
    "parity_sync_queue",
    "conflict_audit_log",
    "print_jobs",
    "printer_profiles",
    "checkout_draft_parks_v1",
    "z_reports",
];

/// One sale writes several times; they become one reading.
const SETTLE: Duration = Duration::from_secs(1);
/// A busy queue must not keep Health reading all the time.
const REST: Duration = Duration::from_secs(2);

static CHANGED: Notify = Notify::const_new();

/// Report this connection's commits that touch a watched table.
pub(crate) fn watch(conn: &mut Connection) {
    // Refresh notifications are optional. Never fail to open a till over a hook.
    if let Err(error) = watch_with(conn, || CHANGED.notify_one()) {
        tracing::warn!(%error, "Health change notifications unavailable");
    }
}

fn watch_with(conn: &mut Connection, announce: impl Fn() + Send + 'static) -> rusqlite::Result<()> {
    let touched = Arc::new(AtomicBool::new(false));
    let seen = touched.clone();
    conn.update_hook(Some(
        move |_: Action, database: &str, table: &str, _: i64| {
            if database == "main" && WATCHED.contains(&table) {
                seen.store(true, Ordering::Release);
            }
        },
    ))?;
    let undone = touched.clone();
    conn.rollback_hook(Some(move || undone.store(false, Ordering::Release)))?;
    conn.commit_hook(Some(move || {
        if touched.swap(false, Ordering::AcqRel) {
            announce();
        }
        // `false` lets the commit go on; this hook never refuses one.
        false
    }))
}

/// Ask the screen to read Health again after a change: about one second after
/// it, and at most once every three while changes keep coming.
pub(crate) fn start(cancel: tokio_util::sync::CancellationToken) {
    tauri::async_runtime::spawn(async move {
        let tell = async {
            loop {
                CHANGED.notified().await;
                tokio::time::sleep(SETTLE).await;
                let _ = crate::main_thread::emit(
                    "database_health_update",
                    serde_json::json!({ "source": "change" }),
                );
                tokio::time::sleep(REST).await;
            }
        };
        tokio::select! {
            _ = tell => {}
            _ = cancel.cancelled() => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn watched() -> (Connection, Arc<AtomicUsize>) {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        watch_with(&mut conn, move || {
            seen.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        (conn, count)
    }

    #[test]
    fn every_watched_table_exists_and_can_report() {
        let (conn, _) = watched();
        // The first checkout set aside creates this one.
        crate::checkout_drafts::park_schema(&conn).unwrap();
        for table in WATCHED {
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap_or_else(|_| panic!("{table} is not a table of the till"));
            // SQLite reports no change of a WITHOUT ROWID table.
            assert!(
                !sql.to_ascii_uppercase().contains("WITHOUT ROWID"),
                "{table}"
            );
        }
    }

    #[test]
    fn one_commit_is_one_report_and_a_rollback_or_an_unrelated_write_is_none() {
        let (conn, count) = watched();
        let order = |id: &str| {
            format!(
                "INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status,
                    created_at,updated_at,currency)
                 VALUES ('{id}','[]',1,100,'pending','pending','2026-12-16T20:00:00Z',
                    '2026-12-16T20:00:00Z','EUR');"
            )
        };
        conn.execute_batch(&format!("BEGIN; {} {} COMMIT;", order("a"), order("b")))
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);

        conn.execute_batch(&format!("BEGIN; {} ROLLBACK;", order("c")))
            .unwrap();
        crate::db::set_setting(&conn, "terminal", "heartbeat", "1").unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);

        conn.execute_batch("UPDATE orders SET status='completed' WHERE id='a'")
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    /// Reading Health must never ask for another reading.
    #[test]
    fn reading_health_reports_nothing() {
        let (conn, count) = watched();
        conn.execute_batch(
            "INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status,
                created_at,updated_at,currency)
             VALUES ('read','[]',1,100,'pending','pending','2026-12-16T20:00:00Z',
                '2026-12-16T20:00:00Z','EUR');",
        )
        .unwrap();
        let before = count.load(Ordering::SeqCst);
        let db = crate::db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: ":memory:".into(),
        };
        crate::diagnostics::build_system_health(&db, &db).unwrap();
        crate::commands::sync::collect_financial_integrity(&db).unwrap();
        crate::commands::sync::query_financial_queue_items(250, &db).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            crate::sync_queue::renderer_list_actionable_items(&conn, &Default::default()).unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), before);
    }
}
