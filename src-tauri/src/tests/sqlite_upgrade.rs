//! SQLite engine upgrades must preserve actual POS write and replay boundaries.
use super::{fake_keyring, harness::TestDb};
use crate::{db, sync_queue};
use rusqlite::Connection;

fn counts(conn: &Connection) -> (i64, i64) {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM orders WHERE id='upgrade-order'),
                (SELECT COUNT(*) FROM parity_sync_queue WHERE record_id='upgrade-order')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn write_order_and_queue(conn: &Connection) -> String {
    conn.execute(
        "INSERT INTO orders(id,items,total_amount,tax_amount,created_at,updated_at)
         VALUES ('upgrade-order','[]',12.45,0,'2026-12-16','2026-12-16')",
        [],
    )
    .unwrap();
    sync_queue::enqueue(
        conn,
        &sync_queue::EnqueueInput {
            table_name: "orders".into(),
            record_id: "upgrade-order".into(),
            operation: "INSERT".into(),
            data: r#"{"id":"upgrade-order","total_amount":12.45}"#.into(),
            organization_id: "upgrade-org".into(),
            priority: None,
            module_type: Some("orders".into()),
            conflict_strategy: None,
            version: Some(1),
        },
    )
    .unwrap()
}

#[test]
fn bundled_engine_and_unsigned_counters_are_checked() {
    let conn = Connection::open_in_memory().unwrap();
    let runtime: String = conn
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .unwrap();
    assert_eq!(runtime, rusqlite::version());
    assert!(rusqlite::version_number() >= 3_055_000, "{runtime}");
    let max = i64::MAX as u64;
    assert_eq!(
        conn.query_row("SELECT ?1", [max], |r| r.get::<_, u64>(0))
            .unwrap(),
        max
    );
    assert!(conn
        .query_row("SELECT ?1", [u64::MAX], |r| r.get::<_, u64>(0))
        .is_err());
    assert!(conn
        .query_row("SELECT -1", [], |r| r.get::<_, u64>(0))
        .is_err());
}

#[test]
fn order_and_replay_entry_are_atomic_across_busy_rollback_restart_and_late_ack() {
    let _keys = fake_keyring::install_empty();
    let db = TestDb::open();
    let queue_id = {
        let writer = db.state.conn.lock().unwrap();
        let reader = Connection::open(db.db_path()).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let journal: String = writer
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        assert_eq!(
            writer
                .query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            writer
                .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let tx = db::immediate_transaction(&writer).unwrap();
        write_order_and_queue(&tx);
        assert_eq!(counts(&tx), (1, 1));
        assert_eq!(counts(&reader), (0, 0));
        let busy = db::immediate_transaction(&reader)
            .err()
            .expect("writer reservation was lost");
        assert_eq!(
            busy.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        tx.rollback().unwrap();
        assert_eq!(counts(&writer), (0, 0));
        assert_eq!(counts(&reader), (0, 0));

        let id =
            db::with_immediate_admission(&writer, || Ok(write_order_and_queue(&writer))).unwrap();
        assert_eq!(counts(&reader), (1, 1));
        id
    };

    let db = db.restart();
    {
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(counts(&conn), (1, 1));
        let generation: i64 = conn
            .query_row(
                "SELECT claim_generation FROM parity_sync_queue
             WHERE id=?1 AND status='pending' AND attempts=0 AND organization_id='upgrade-org'",
                [&queue_id],
                |row| row.get(0),
            )
            .unwrap();
        // An old worker's success cannot retire the current generation.
        sync_queue::mark_success(&conn, &queue_id, generation - 1).unwrap();
        assert_eq!(counts(&conn), (1, 1));
        sync_queue::mark_success(&conn, &queue_id, generation).unwrap();
        sync_queue::mark_success(&conn, &queue_id, generation).unwrap();
        assert_eq!(counts(&conn), (1, 0));
    }
    let db = db.restart();
    let conn = db.state.conn.lock().unwrap();
    assert_eq!(counts(&conn), (1, 0));
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert!(!conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
}
