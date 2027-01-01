//! A kiosk delivery given to the store's driver is paid with the tender the
//! customer chose, and Health counts a driver's cash as the checkout does.
//!
//! Symptom (field incident, order K-d28cef2e-20261216-145709-0001): a
//! 7.70 cash delivery from the kiosk was given to a driver and became
//! delivered with no payment row, so it held the Z («η παραγγελία έχει
//! υπόλοιπο»). When the manager recorded the cash later, Health turned red
//! («η πληρωμή μετρητών και η καταχώριση του διανομέα διαφέρουν») while the
//! driver's checkout already showed the 7.70.
//!
//! Root causes: assignment never ran the payment check of a completion and the
//! kiosk tender was recorded only for counter orders; a payment recorded after
//! the assignment did not update the driver's saved record; and Health
//! compared that saved zero instead of the checkout's own count.

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::commands::orders::{assign_driver_locally_with_platform_cash, DriverAssignmentCash};
use crate::payments::kiosk_delivery_requested_tender;
use crate::{db, payments, shifts::repair_active_driver_earning_tenders, tests::harness::TestDb};

const BRANCH: &str = "kd-branch";
const ORG: &str = "kd-org";
const TERMINAL: &str = "kd-main";
const DRIVER: &str = "kd-driver";
const SHIFT: &str = "kd-driver-shift";
const OPENED: &str = "2026-12-16T14:00:00Z";
const CREATED: &str = "2026-12-16T19:50:34Z";
const NOW: &str = "2026-12-16T20:04:50Z";

fn till() -> db::DbState {
    let conn = Connection::open_in_memory().unwrap();
    db::run_migrations_for_test(&conn);
    seed_till(&conn);
    db::DbState {
        conn: std::sync::Mutex::new(conn),
        db_path: ":memory:".into(),
    }
}

fn seed_till(conn: &Connection) {
    for (category, key, value) in [
        ("terminal", "branch_id", BRANCH),
        ("terminal", "organization_id", ORG),
        ("terminal", "terminal_id", TERMINAL),
        ("restaurant", "store_currency_branch_id", BRANCH),
        ("restaurant", "store_currency_available", "true"),
        ("restaurant", "store_currency_source", "branch_country"),
        ("restaurant", "currency", "EUR"),
    ] {
        db::set_setting(conn, category, key, value).unwrap();
    }
    for (id, staff, role, float) in [
        ("kd-cash-shift", "kd-cashier", "cashier", 100),
        (SHIFT, DRIVER, "driver", 20),
    ] {
        conn.execute(
            "INSERT INTO staff_shifts(id,staff_id,staff_name,role_type,branch_id,terminal_id,
                check_in_time,opening_cash_amount,opening_cash_amount_cents,status,
                calculation_version,sync_status,created_at,updated_at,currency)
             VALUES (?1,?2,?2,?3,?4,?5,?6,?7,?8,'active',2,'synced',?6,?6,'EUR')",
            params![
                id,
                staff,
                role,
                BRANCH,
                TERMINAL,
                OPENED,
                float,
                float * 100
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
            opening_amount,opening_amount_cents,driver_cash_given,driver_cash_given_cents,
            total_cash_sales_cents,total_card_sales_cents,opened_at,created_at,updated_at,currency)
         VALUES ('kd-drawer','kd-cash-shift','kd-cashier',?1,?2,100,10000,20,2000,0,0,?3,?3,?3,'EUR')",
        params![BRANCH, TERMINAL, OPENED],
    )
    .unwrap();
}

/// A 7.70 delivery as the kiosk route writes it: web, unpaid, the customer's
/// tender only in `ghost_metadata.kiosk`. `None` is an ordinary till delivery.
fn delivery(conn: &Connection, id: &str, kiosk_method: Option<&str>) {
    let metadata = kiosk_method
        .map(|method| json!({"kiosk":{"entryMode":"delivery","paymentMethod":method}}).to_string());
    conn.execute(
        "INSERT INTO orders(id,supabase_id,order_number,items,order_type,total_amount,
            total_amount_cents,status,payment_status,sync_status,branch_id,terminal_id,
            organization_id,plugin,ghost_metadata,created_at,updated_at,currency)
         VALUES (?1,?2,?1,'[]','delivery',7.7,770,'confirmed','pending','synced',?3,?4,?5,?6,?7,
                 ?8,?8,'EUR')",
        params![
            id,
            format!("{id}-remote"),
            BRANCH,
            TERMINAL,
            ORG,
            kiosk_method.map(|_| "web"),
            metadata,
            CREATED
        ],
    )
    .unwrap();
}

fn assign(conn: &Connection, id: &str) -> String {
    let (_, _, status, refusal) = assign_driver_locally_with_platform_cash(
        conn,
        id,
        DRIVER,
        None,
        NOW,
        DriverAssignmentCash::Direct { actor: None },
    )
    .expect("a driver is always given");
    assert_eq!(refusal, None);
    status
}

/// (method, cents, shift, key) of every payment row of the order.
fn rows(conn: &Connection, id: &str) -> Vec<(String, i64, String, String)> {
    let mut statement = conn
        .prepare(
            "SELECT method, amount_cents, COALESCE(staff_shift_id,''), COALESCE(idempotency_key,'')
             FROM order_payments WHERE order_id=?1 AND status='completed'",
        )
        .unwrap();
    let rows = statement
        .query_map([id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// (cash, card, to return) of the driver's saved record, in cents.
fn earning(conn: &Connection, id: &str) -> (i64, i64, i64) {
    conn.query_row(
        "SELECT COALESCE(cash_collected_cents,0), COALESCE(card_amount_cents,0),
                COALESCE(cash_to_return_cents,0) FROM driver_earnings WHERE order_id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn payment_status(conn: &Connection, id: &str) -> String {
    conn.query_row(
        "SELECT payment_status FROM orders WHERE id=?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

fn courier_issues(conn: &Connection) -> Vec<Value> {
    crate::courier_integrity::collect(conn).unwrap()["issues"]
        .as_array()
        .unwrap()
        .clone()
}

fn drawer_cash(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT total_cash_sales_cents FROM cash_drawer_sessions WHERE id='kd-drawer'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// The manager's «Άνοιγμα πληρωμής»: no collector is named.
fn record_later(db: &db::DbState, id: &str, amount: f64) {
    payments::record_payment(
        db,
        &json!({"orderId":id,"method":"cash","amount":amount,"paymentOrigin":"manual"}),
    )
    .expect("a payment is never refused");
}

#[test]
#[serial_test::serial]
fn change_driver_records_the_first_kiosk_tender() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for method in ["cash", "card"] {
        let db = till();
        let mut conn = db.conn.lock().unwrap();
        delivery(&conn, "first", Some(method));
        crate::commands::orders::change_order_driver_locally(
            &mut conn,
            "first",
            DRIVER,
            &Default::default(),
            NOW,
        )
        .unwrap();
        assert_eq!(
            rows(&conn, "first"),
            vec![(
                method.to_string(),
                770,
                SHIFT.to_string(),
                "kiosk-requested-first".to_string()
            )]
        );
        assert_eq!(payment_status(&conn, "first"), "paid");
    }
}

#[test]
#[serial_test::serial]
fn a_kiosk_cash_delivery_is_paid_on_the_drivers_shift_when_it_is_given_to_him() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = till();
    let conn = db.conn.lock().unwrap();
    delivery(&conn, "kiosk-cash", Some("cash"));

    assert_eq!(assign(&conn, "kiosk-cash"), "delivered");
    let expected = vec![(
        "cash".to_string(),
        770,
        SHIFT.to_string(),
        "kiosk-requested-kiosk-cash".to_string(),
    )];
    assert_eq!(rows(&conn, "kiosk-cash"), expected);
    assert_eq!(payment_status(&conn, "kiosk-cash"), "paid");
    assert_eq!(earning(&conn, "kiosk-cash"), (770, 0, 770));
    assert_eq!(
        drawer_cash(&conn),
        0,
        "the driver holds it, not the cashier"
    );
    assert!(
        crate::payment_integrity::load_order_payment_blockers(&conn, "kiosk-cash")
            .unwrap()
            .is_empty(),
        "nothing holds the Z"
    );
    assert!(courier_issues(&conn).is_empty());

    assert_eq!(assign(&conn, "kiosk-cash"), "delivered");
    assert_eq!(
        rows(&conn, "kiosk-cash"),
        expected,
        "a retry records nothing"
    );
}

#[test]
#[serial_test::serial]
fn a_kiosk_card_delivery_is_a_plain_record_unless_a_payment_plugin_is_connected() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    {
        let db = till();
        let conn = db.conn.lock().unwrap();
        delivery(&conn, "kiosk-card", Some("card"));
        assert_eq!(assign(&conn, "kiosk-card"), "delivered");
        let recorded = rows(&conn, "kiosk-card");
        assert_eq!(recorded.len(), 1);
        assert_eq!((recorded[0].0.as_str(), recorded[0].1), ("card", 770));
        assert_eq!(payment_status(&conn, "kiosk-card"), "paid");
        assert_eq!(earning(&conn, "kiosk-card"), (0, 770, 0));
    }
    // The terminal charges the card, and the cash register prints its own
    // receipt: the normal collection runs. The driver still gets the order.
    for (device, method) in [
        (crate::device_admission::CARD_TERMINAL, "card"),
        (crate::device_admission::CASH_REGISTER, "cash"),
    ] {
        let db = till();
        let conn = db.conn.lock().unwrap();
        crate::device_admission::admit_for_test(&conn, &[device]);
        delivery(&conn, "kiosk-plugin", Some(method));
        assert_eq!(assign(&conn, "kiosk-plugin"), "delivered", "{device}");
        assert!(rows(&conn, "kiosk-plugin").is_empty(), "{device}");
        assert_eq!(payment_status(&conn, "kiosk-plugin"), "pending", "{device}");
    }
}

#[test]
#[serial_test::serial]
fn an_ordinary_or_already_paid_delivery_is_never_collected_by_the_assignment() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = till();
    let conn = db.conn.lock().unwrap();
    delivery(&conn, "phone", None);
    delivery(&conn, "kiosk-paid", Some("cash"));
    conn.execute(
        "UPDATE orders SET payment_status='paid' WHERE id='kiosk-paid'",
        [],
    )
    .unwrap();
    for id in ["phone", "kiosk-paid"] {
        assign(&conn, id);
        assert!(rows(&conn, id).is_empty(), "{id}");
    }
    // Another till holds this driver's shift: it may have closed it already.
    delivery(&conn, "kiosk-elsewhere", Some("cash"));
    conn.execute(
        "UPDATE staff_shifts SET terminal_id='kd-other' WHERE id=?1",
        [SHIFT],
    )
    .unwrap();
    assert_eq!(assign(&conn, "kiosk-elsewhere"), "delivered");
    assert!(rows(&conn, "kiosk-elsewhere").is_empty());
    assert_eq!(payment_status(&conn, "kiosk-elsewhere"), "pending");
}

#[test]
#[serial_test::serial]
fn late_driver_receipts_recover_after_restart_without_blocking_or_double_counting() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let _gate = crate::support::critical_op::install_test_gate();
    let fixture = TestDb::open();
    let db = &fixture.state;
    {
        let conn = db.conn.lock().unwrap();
        seed_till(&conn);
        delivery(&conn, "late", None);
        assign(&conn, "late");
        assert_eq!(earning(&conn, "late"), (0, 0, 0));
    }
    // As it happened: the manager split it into two cash portions.
    record_later(db, "late", 3.6);
    record_later(db, "late", 4.1);
    {
        let conn = db.conn.lock().unwrap();
        assert_eq!(earning(&conn, "late"), (0, 0, 0));
        assert_eq!(rows(&conn, "late").len(), 2);
        assert!(courier_issues(&conn).is_empty());
        // The payment queue may already have drained by the next sync tick.
        conn.execute("DELETE FROM parity_sync_queue", []).unwrap();
    }
    let fixture = fixture.restart();
    let db = &fixture.state;
    assert_eq!(repair_active_driver_earning_tenders(db).unwrap(), 1);
    assert_eq!(repair_active_driver_earning_tenders(db).unwrap(), 0);
    let conn = db.conn.lock().unwrap();
    assert_eq!(earning(&conn, "late"), (770, 0, 770));
    assert!(courier_issues(&conn).is_empty());
    let queued: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE table_name='driver_earnings'
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queued: Value = serde_json::from_str(&queued).unwrap();
    assert_eq!(
        queued["cash_collected"],
        json!(7.7),
        "the server learns it too"
    );
}

#[test]
#[serial_test::serial]
fn late_driver_repair_is_atomic_and_skips_closed_settled_and_transferred_history() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let _gate = crate::support::critical_op::install_test_gate();
    let fixture = TestDb::open();
    let db = &fixture.state;
    {
        let conn = db.conn.lock().unwrap();
        seed_till(&conn);
        delivery(&conn, "mixed", None);
        assign(&conn, "mixed");
        conn.execute_batch(
            "CREATE TRIGGER refuse_repair BEFORE INSERT ON parity_sync_queue
             WHEN NEW.table_name='driver_earnings' BEGIN SELECT RAISE(ABORT,'test'); END;",
        )
        .unwrap();
    }
    record_later(db, "mixed", 3.6);
    payments::record_payment(
        db,
        &json!({
            "orderId":"mixed","method":"card","amount":4.1,"paymentOrigin":"manual"
        }),
    )
    .unwrap();
    assert!(repair_active_driver_earning_tenders(db).is_err());
    {
        let conn = db.conn.lock().unwrap();
        assert_eq!(rows(&conn, "mixed").len(), 2);
        assert_eq!(earning(&conn, "mixed"), (0, 0, 0));
        conn.execute_batch("DROP TRIGGER refuse_repair").unwrap();
    }
    for (block, restore) in [
        (
            "UPDATE driver_earnings SET settled=1",
            "UPDATE driver_earnings SET settled=0",
        ),
        (
            "UPDATE driver_earnings SET is_transferred=1",
            "UPDATE driver_earnings SET is_transferred=0",
        ),
        (
            "UPDATE staff_shifts SET status='closed' WHERE role_type='driver'",
            "UPDATE staff_shifts SET status='active' WHERE role_type='driver'",
        ),
        (
            "UPDATE orders SET organization_id='another'",
            "UPDATE orders SET organization_id='kd-org'",
        ),
    ] {
        db.conn.lock().unwrap().execute_batch(block).unwrap();
        assert_eq!(
            repair_active_driver_earning_tenders(db).unwrap(),
            0,
            "{block}"
        );
        let conn = db.conn.lock().unwrap();
        assert_eq!(earning(&conn, "mixed"), (0, 0, 0));
        conn.execute_batch(restore).unwrap();
    }
    assert_eq!(repair_active_driver_earning_tenders(db).unwrap(), 1);
    assert_eq!(repair_active_driver_earning_tenders(db).unwrap(), 0);
    assert_eq!(earning(&db.conn.lock().unwrap(), "mixed"), (360, 410, 360));
}

#[test]
#[serial_test::serial]
fn health_counts_an_open_driver_shift_as_the_checkout_and_still_flags_a_closed_one() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = till();
    {
        let conn = db.conn.lock().unwrap();
        delivery(&conn, "handover", None);
        assign(&conn, "handover");
    }
    // The driver must already carry the cash when the cashier changes.
    record_later(&db, "handover", 7.7);
    {
        let conn = db.conn.lock().unwrap();
        // The cashier changed while the driver was out: his record is between
        // two drawers and is not rewritten.
        conn.execute("UPDATE driver_earnings SET is_transferred=1", [])
            .unwrap();
    }
    let conn = db.conn.lock().unwrap();
    assert_eq!(earning(&conn, "handover"), (0, 0, 0));
    conn.execute("UPDATE driver_earnings SET is_transferred=0", [])
        .unwrap();
    assert!(
        courier_issues(&conn).is_empty(),
        "the checkout already counts the 7.70"
    );

    // Closed with the zero still saved: the checkout can no longer charge it.
    conn.execute(
        "UPDATE staff_shifts SET status='closed', check_out_time=datetime('now') WHERE id=?1",
        [SHIFT],
    )
    .unwrap();
    conn.execute("UPDATE driver_earnings SET created_at=datetime('now')", [])
        .unwrap();
    let issues = courier_issues(&conn);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["differenceCents"], 770);
}

#[test]
fn only_a_kiosk_delivery_with_cash_or_card_names_a_driver_tender() {
    let kiosk = |entry: &str, method: &str| {
        json!({"kiosk":{"entryMode":entry,"paymentMethod":method}}).to_string()
    };
    for method in ["cash", "card"] {
        assert_eq!(
            kiosk_delivery_requested_tender(Some(&kiosk("delivery", method)), "delivery", None),
            Some(method)
        );
    }
    for (metadata, order_type, session) in [
        (kiosk("delivery", "room_charge"), "delivery", None),
        (kiosk("delivery", "cash"), "pickup", None),
        (kiosk("table", "cash"), "delivery", None),
        (kiosk("room", "cash"), "delivery", None),
        (kiosk("delivery", "cash"), "delivery", Some("session")),
        ("{}".to_string(), "delivery", None),
    ] {
        assert_eq!(
            kiosk_delivery_requested_tender(Some(&metadata), order_type, session),
            None,
            "{metadata} {order_type}"
        );
    }
    assert_eq!(
        kiosk_delivery_requested_tender(None, "delivery", None),
        None
    );
}
