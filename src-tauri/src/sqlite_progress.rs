//! Deadlines on connections already shared with a transaction.
//!
//! rusqlite requires a mutable connection to replace hooks. A progress
//! deadline sometimes has to be removed *before* an outstanding transaction
//! is rolled back, including from Drop. Never create an aliased &mut Connection.
//! SQLite owns the callback through a private client-data slot until replaced,
//! cleared or closed. No global registry and no key based on a recycled address.
use rusqlite::{ffi, Connection};
use std::ffi::{c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

const SLOT: &CStr = c"the-small-pos.progress.v1";
type Check = Arc<dyn Fn() -> bool + Send + Sync>;

// SQLite calls this synchronously on the thread using this connection.
unsafe extern "C" fn progress(data: *mut c_void) -> c_int {
    let cancel = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: install passes the pointer to a Check owned by SLOT. SQLite
        // cannot run this callback concurrently with changes to the same
        // connection. Keep a strong reference for the duration of the call.
        let check = unsafe { Arc::clone(&*data.cast::<Check>()) };
        check()
    }));
    // Never unwind into C or let a failed deadline check authorize more work.
    c_int::from(cancel.unwrap_or(true))
}

/// Stop the callback before SQLite can release its previous context.
fn detach(conn: &Connection) {
    // SAFETY: the live Connection is !Sync. The SQLite progress API permits
    // removal between statements, even inside an open transaction.
    unsafe { ffi::sqlite3_progress_handler(conn.handle(), 0, None, std::ptr::null_mut()) }
}

/// The check must only observe cancellation and clocks, never call SQLite.
/// Captures must drop without panicking or calling SQLite from its destructor.
pub(crate) fn install(
    conn: &Connection,
    period: i32,
    check: impl Fn() -> bool + Send + Sync + 'static,
) -> rusqlite::Result<()> {
    assert!(period > 0);
    let check: Check = Arc::new(check);
    detach(conn);
    // SAFETY: only this module writes SLOT. set_clientdata owns the allocation
    // and runs its destructor even on allocation failure. Register the C hook
    // only after the store succeeds. Never retain a borrowed Rust pointer.
    unsafe {
        let ptr = conn.set_clientdata(SLOT, Some(check))?;
        ffi::sqlite3_progress_handler(conn.handle(), period, Some(progress), ptr.cast());
    }
    Ok(())
}

pub(crate) fn clear(conn: &Connection) {
    detach(conn);
    // SAFETY: no callback can reference this slot after detach. If removal
    // fails, SQLite still owns the inactive context until the connection closes.
    if unsafe { conn.set_clientdata(SLOT, None::<Check>) }.is_err() {
        tracing::warn!("could not retire inactive SQLite progress context");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn cancellation_does_not_block_rollback_or_the_next_write() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE pending(id INTEGER PRIMARY KEY)")
            .unwrap();
        let tx = crate::db::immediate_transaction(&conn).unwrap();
        tx.execute("INSERT INTO pending VALUES (1)", []).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        install(&conn, 1, move || flag.load(Ordering::Acquire)).unwrap();
        cancelled.store(true, Ordering::Release);
        let err = tx
            .query_row("SELECT count(*) FROM pending", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap_err();
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        clear(&conn);
        drop(tx);
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.execute("INSERT INTO pending VALUES (1)", []).unwrap(),
            1
        );
        assert_eq!(Arc::strong_count(&cancelled), 1);
    }

    #[test]
    fn replacement_clear_and_close_release_only_their_own_callbacks() {
        let first = Connection::open_in_memory().unwrap();
        let second = Connection::open_in_memory().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let flag = alive.clone();
        install(&first, 1, move || flag.load(Ordering::Acquire)).unwrap();
        assert!(first.execute_batch("SELECT 1").is_err());
        second.execute_batch("SELECT 1").unwrap();
        install(&first, 1, || false).unwrap();
        assert_eq!(Arc::strong_count(&alive), 1);
        first.execute_batch("SELECT 1").unwrap();
        clear(&first);
        clear(&first);
        let flag = alive.clone();
        install(&second, 1, move || flag.load(Ordering::Acquire)).unwrap();
        drop(second);
        assert_eq!(Arc::strong_count(&alive), 1);
    }
}
