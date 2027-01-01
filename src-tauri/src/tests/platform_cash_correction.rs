use chrono::{Duration, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::commands::orders;
use crate::gift_financial_opening::OpeningScope;
use crate::manual_order_cancellation::{self, tests as manual_cancel};
use crate::payment_review::{self, SetAsideReason};
use crate::payments::{self, PaymentInsertOptions};
use crate::tests::{fake_keyring, harness::TestDb};
use crate::{order_ownership, refunds, shifts};

const ORG: &str = "00000000-0000-4000-8000-000000000001";
const BRANCH: &str = "00000000-0000-4000-8000-000000000002";
const TILL: &str = "00000000-0000-4000-8000-000000000003";
const DRIVER: &str = "00000000-0000-4000-8000-000000000004";
const DRIVER_SHIFT: &str = "00000000-0000-4000-8000-000000000005";
const CASHIER: &str = "00000000-0000-4000-8000-000000000006";
const CASHIER_SHIFT: &str = "00000000-0000-4000-8000-000000000007";
const REMOTE: &str = "00000000-0000-4000-8000-000000000008";
const ORDER: &str = "00000000-0000-4000-8000-000000000009";
const PAYMENT: &str = "00000000-0000-4000-8000-000000000010";
const DRAWER: &str = "00000000-0000-4000-8000-000000000011";
const COD: &str = r#"{"food_delivery":{"payment_method":"cash","prepaid":false,"delivery_provider":"vendor_delivery","short_code":"2015"}}"#;
const SERVER_PAYMENT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

fn fixture() -> (TestDb, fake_keyring::Guard, String) {
    let keyring = fake_keyring::install_seeded([
        ("terminal_id", TILL),
        ("branch_id", BRANCH),
        ("organization_id", ORG),
    ]);
    let db = TestDb::open();
    let check_in = (Utc::now() - Duration::minutes(15)).to_rfc3339();
    let order_at = (Utc::now() - Duration::minutes(5)).to_rfc3339();
    {
        let conn = db.state.conn.lock().unwrap();
        for (category, key, value) in [
            ("terminal", "terminal_id", TILL),
            ("terminal", "branch_id", BRANCH),
            ("terminal", "organization_id", ORG),
            ("general", "language", "en"),
            ("restaurant", "store_currency_branch_id", BRANCH),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            crate::db::set_setting(&conn, category, key, value).unwrap();
        }
        seed_shift(
            &conn,
            (DRIVER_SHIFT, DRIVER, "Nikos", "driver"),
            TILL,
            0,
            &check_in,
        );
        seed_shift(
            &conn,
            (CASHIER_SHIFT, CASHIER, "Maria", "cashier"),
            TILL,
            10000,
            &check_in,
        );
        conn.execute(
            "INSERT INTO cash_drawer_sessions (id,staff_shift_id,cashier_id,branch_id,terminal_id,
                 opening_amount,opening_amount_cents,opened_at,created_at,updated_at,currency)
             VALUES (?1,?2,?3,?4,?5,100,10000,?6,?6,?6,'EUR')",
            params![DRAWER, CASHIER_SHIFT, CASHIER, BRANCH, TILL, check_in],
        )
        .unwrap();
    }
    (db, keyring, order_at)
}

fn seed_shift(
    conn: &Connection,
    (id, staff, name, role): (&str, &str, &str, &str),
    terminal: &str,
    opening: i64,
    at: &str,
) {
    conn.execute(
        "INSERT INTO staff_shifts (id,staff_id,staff_name,role_type,branch_id,terminal_id,
             check_in_time,opening_cash_amount,opening_cash_amount_cents,status,calculation_version,
             sync_status,created_at,updated_at,currency)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'active',2,'pending',?7,?7,'EUR')",
        params![
            id,
            staff,
            name,
            role,
            BRANCH,
            terminal,
            at,
            opening as f64 / 100.0,
            opening
        ],
    )
    .unwrap();
}

fn seed_order(conn: &Connection, at: &str, plugin: Option<&str>, metadata: Option<&str>) {
    conn.execute(
        "INSERT INTO orders (id,supabase_id,order_number,items,order_type,total_amount,total_amount_cents,
             status,payment_status,sync_status,branch_id,terminal_id,plugin,external_plugin_order_id,
             ghost_metadata,created_at,updated_at,currency)
         VALUES (?1,?2,'2015','[]','delivery',15,1500,'ready','pending','synced',?3,?4,
                 ?5,CASE WHEN ?5 IS NULL THEN NULL ELSE 'ext' END,?6,?7,?7,'EUR')",
        params![ORDER, REMOTE, BRANCH, TILL, plugin, metadata, at],
    ).unwrap();
}

fn assign(conn: &Connection, at: &str) {
    let assignment = order_ownership::assign_order_to_driver_shift(
        conn,
        ORDER,
        DRIVER,
        Some("Nikos"),
        DRIVER_SHIFT,
        at,
    )
    .unwrap();
    order_ownership::upsert_driver_earning(conn, ORDER, DRIVER, &assignment, at).unwrap();
}

fn record(conn: &Connection, id: &str, amount: f64, tender: &str, at: &str, cashier: bool) {
    let mut payload = json!({
        "orderId": ORDER, "method": tender, "amount": amount, "currency": "EUR",
        "paymentOrigin": "manual", "idempotencyKey": id,
        "staffId": if cashier { CASHIER } else { DRIVER },
        "staffShiftId": if cashier { CASHIER_SHIFT } else { DRIVER_SHIFT },
    });
    if cashier {
        payload["collectedBy"] = json!("cashier_drawer");
    }
    let input = payments::build_payment_record_input(&payload).unwrap();
    let mut options = PaymentInsertOptions::local();
    options.payment_id = Some(id.into());
    options.created_at = Some(at.into());
    let receipt = payments::record_payment_in_connection(conn, &input, &options).unwrap();
    assert_eq!(receipt.payment_id, id);
    assert_eq!(receipt.payment_origin, "manual");
}

/// An ordinary cash payment on a platform cash order, stamped with the
/// driver's staff and shift: the row every design under discussion ends in.
fn record_driver_cash(conn: &Connection, at: &str) {
    let tx = conn.unchecked_transaction().unwrap();
    record(&tx, PAYMENT, 15.0, "cash", at, false);
    order_ownership::refresh_existing_driver_earning_payment_snapshot(&tx, ORDER, at).unwrap();
    tx.commit().unwrap();
}

fn mark_receipt_synced(conn: &Connection, payment_id: &str) {
    conn.execute(
        "UPDATE order_payments SET remote_payment_id=?1,sync_state='applied',sync_status='synced'
         WHERE id=?2",
        params![SERVER_PAYMENT, payment_id],
    )
    .unwrap();
}

fn phone_driver_cash_fixture() -> (TestDb, fake_keyring::Guard, String) {
    let (db, guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, None, None);
        assign(&conn, &at);
        record_driver_cash(&conn, &at);
        mark_receipt_synced(&conn, PAYMENT);
    }
    (db, guard, at)
}

fn driver_cash_fixture() -> (TestDb, fake_keyring::Guard, String) {
    let (db, guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, Some("efood"), Some(COD));
        assign(&conn, &at);
        record_driver_cash(&conn, &at);
        let owner: (String, String, Option<String>) = conn
            .query_row(
                "SELECT staff_id,staff_shift_id,metadata FROM order_payments WHERE id=?1",
                [PAYMENT],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(owner, (DRIVER.into(), DRIVER_SHIFT.into(), None));
    }
    (db, guard, at)
}

fn void(db: &TestDb) {
    let answer =
        refunds::void_payment_with_adjustment(&db.state, PAYMENT, "Cash correction", None, None)
            .unwrap();
    assert_eq!(answer["success"], true);
}

fn close(db: &TestDb, shift: &str, count: f64) -> Value {
    let mut payload = json!({"shiftId": shift, "closingCash": count});
    if shift == DRIVER_SHIFT {
        payload["expectedDriverKeptTips"] = json!(0.0);
        payload["expectedDriverPayout"] = json!(0.0);
    }
    let answer = shifts::close_shift(&db.state, &payload).unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    answer
}

fn earning(db: &TestDb) -> (i64, i64) {
    db.state.conn.lock().unwrap().query_row(
        "SELECT cash_collected_cents,cash_to_return_cents FROM driver_earnings WHERE order_id=?1",
        [ORDER], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap()
}

fn expected_return(db: &TestDb) -> Value {
    shifts::get_shift_summary(&db.state, DRIVER_SHIFT).unwrap()["amountToReturn"].clone()
}

fn frozen_close(db: &TestDb) -> (i64, i64, i64) {
    db.state
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT expected_cash_amount_cents,closing_cash_amount_cents,cash_variance_cents
         FROM staff_shifts WHERE id=?1",
            [DRIVER_SHIFT],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn drawer_movements(db: &TestDb) -> (i64, i64, i64) {
    db.state
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT COALESCE(total_cash_sales_cents,0),COALESCE(driver_cash_returned_cents,0),
                COALESCE(total_refunds_cents,0) FROM cash_drawer_sessions WHERE id=?1",
            [DRAWER],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn adopt_remote_cancel(db: &TestDb) {
    let conn = db.state.conn.lock().unwrap();
    // The assignment has already been acknowledged. Exercise the released
    // remote apply, including its rules around kept local financial receipts.
    conn.execute(
        "UPDATE orders SET sync_status='synced' WHERE id=?1",
        [ORDER],
    )
    .unwrap();
    let error = crate::sync::apply_remote_orders_page_for_test(
        &conn,
        vec![json!({
            "id": REMOTE, "status":"cancelled", "payment_status":"paid", "payment_method":"cash",
            "cancellation_reason":"Cancelled on platform", "updated_at":Utc::now().to_rfc3339(),
        })],
    );
    assert!(error.is_none(), "{error:?}");
    let status: String = conn
        .query_row("SELECT status FROM orders WHERE id=?1", [ORDER], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, "cancelled");
}

fn notice(db: &TestDb, id: &str) -> Value {
    serde_json::to_value(crate::platform_cash_notice::read_for_notice(&db.state, id)).unwrap()
}

fn driver_notice(amount: i64, name: Option<&str>) -> Value {
    json!({"state":"driver_cash","amountCents":amount,"currency":"EUR","collectorName":name})
}

#[test]
fn notice_reads_local_and_remote_ids_partial_refunds_and_closed_custody() {
    let (db, _guard, _) = driver_cash_fixture();
    assert_eq!(notice(&db, ORDER), driver_notice(1500, Some("Nikos")));
    assert_eq!(notice(&db, REMOTE), notice(&db, ORDER));
    let answer = refunds::refund_payment(
        &db.state,
        &json!({"paymentId":PAYMENT,"amount":4,"reason":"Partial"}),
    )
    .unwrap();
    assert_eq!(answer["cashHandler"], "driver_shift");
    assert_eq!(notice(&db, ORDER), driver_notice(1100, Some("Nikos")));
    close(&db, DRIVER_SHIFT, 11.0);
    assert_eq!(notice(&db, ORDER), driver_notice(1100, Some("Nikos")));
    for name in ["", " ", DRIVER] {
        db.state
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET staff_name=?1 WHERE id=?2",
                params![name, DRIVER_SHIFT],
            )
            .unwrap();
        assert_eq!(notice(&db, ORDER), driver_notice(1100, None));
    }
}

#[test]
fn notice_after_change_driver_follows_the_staff_cash_return_planner() {
    const OTHER_DRIVER: &str = "00000000-0000-4000-8000-000000000012";
    const OTHER_SHIFT: &str = "00000000-0000-4000-8000-000000000013";
    const MANAGER: &str = "00000000-0000-4000-8000-000000000014";
    let (db, _guard, at) = driver_cash_fixture();
    {
        let mut conn = db.state.conn.lock().unwrap();
        seed_shift(
            &conn,
            (OTHER_SHIFT, OTHER_DRIVER, "Eleni", "driver"),
            TILL,
            0,
            &at,
        );
        let actor = orders::DriverChangeActor {
            staff_id: Some(CASHIER.into()),
            approved_by: Some(MANAGER.into()),
            approval_via: Some("manager_pin".into()),
        };
        orders::change_order_driver_locally(
            &mut conn,
            ORDER,
            OTHER_DRIVER,
            &actor,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
        mark_receipt_synced(&conn, PAYMENT);
        let plan = crate::staff_cash_returns::plan(&conn, ORDER).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0]["source_staff_id"], OTHER_DRIVER);
        assert_eq!(plan[0]["amount_cents"], 1500);
    }
    assert_eq!(notice(&db, ORDER), driver_notice(1500, Some("Eleni")));
}

#[test]
fn notice_returns_null_for_no_cash_cashier_void_and_read_failure() {
    {
        let (db, _guard, at) = fixture();
        {
            let conn = db.state.conn.lock().unwrap();
            seed_order(&conn, &at, None, None);
        }
        assert_eq!(notice(&db, ORDER), Value::Null);
        record(
            &db.state.conn.lock().unwrap(),
            PAYMENT,
            15.0,
            "cash",
            &at,
            true,
        );
        assert_eq!(notice(&db, ORDER), Value::Null);
        db.state
            .conn
            .lock()
            .unwrap()
            .execute_batch("ALTER TABLE payment_adjustments RENAME TO unreadable_adjustments")
            .unwrap();
        assert_eq!(notice(&db, ORDER), Value::Null);
    }
    let (db, _guard, _) = driver_cash_fixture();
    void(&db);
    assert_eq!(notice(&db, ORDER), Value::Null);
}

#[test]
fn notice_checks_mixed_collectors_and_inconsistent_amounts() {
    let (db, _guard, at) = driver_cash_fixture();
    let answer = refunds::refund_payment(
        &db.state,
        &json!({"paymentId":PAYMENT,"amount":2,"reason":"Partial"}),
    )
    .unwrap();
    assert_eq!(answer["cashHandler"], "driver_shift");
    {
        let conn = db.state.conn.lock().unwrap();
        record(&conn, "second", 2.0, "cash", &at, true);
    }
    assert_eq!(notice(&db, ORDER), json!({"state":"check"}));
    {
        let conn = db.state.conn.lock().unwrap();
        conn.execute("DELETE FROM order_payments WHERE id='second'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO payment_adjustments (id,payment_id,order_id,adjustment_type,
                      amount,amount_cents,reason,created_at,updated_at)
                      VALUES ('bad',?1,?2,'refund',16,1600,'bad',?3,?3)",
            params![PAYMENT, ORDER, at],
        )
        .unwrap();
    }
    assert_eq!(notice(&db, ORDER), json!({"state":"check"}));
}

#[test]
fn notice_keeps_driver_cash_after_a_drawer_or_bank_refund() {
    for method in ["cash", "card"] {
        let (db, _guard, _) = driver_cash_fixture();
        let drawer_pays = method == "cash";
        if drawer_pays {
            db.state
                .conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE driver_earnings SET settled=1 WHERE order_id=?1",
                    [ORDER],
                )
                .unwrap();
        }
        for amount in [4, 11] {
            let answer = refunds::refund_payment(
                &db.state,
                &json!({"paymentId":PAYMENT,"amount":amount,"refundMethod":method,"reason":"Return",
                        "staffShiftId":drawer_pays.then_some(CASHIER_SHIFT)}),
            )
            .unwrap();
            assert_eq!(
                answer["cashHandler"],
                if drawer_pays {
                    json!("cashier_drawer")
                } else {
                    Value::Null
                }
            );
            assert_eq!(notice(&db, ORDER), driver_notice(1500, Some("Nikos")));
        }
        assert_eq!(
            drawer_movements(&db),
            (0, 0, if drawer_pays { 1500 } else { 0 })
        );
    }
}

#[test]
fn notice_checks_a_driver_funded_refund_of_cashiers_split_receipt() {
    let (db, _guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, Some("efood"), Some(COD));
        assign(&conn, &at);
        record(&conn, "cashier-part", 4.0, "cash", &at, true);
        record(&conn, PAYMENT, 11.0, "cash", &at, false);
        order_ownership::refresh_existing_driver_earning_payment_snapshot(&conn, ORDER, &at)
            .unwrap();
    }
    let answer = refunds::refund_payment(
        &db.state,
        &json!({"paymentId":"cashier-part","amount":4,"refundMethod":"cash","reason":"Return"}),
    )
    .unwrap();
    assert_eq!(answer["cashHandler"], "driver_shift");
    assert_eq!(answer["fullyRefunded"], true);
    assert_eq!(notice(&db, ORDER), json!({"state":"check"}));
}

#[test]
fn notice_counts_a_verified_handback_once_and_checks_wrong_collector_or_currency() {
    let (db, _guard, at) = driver_cash_fixture();
    let receipt = {
        let conn = db.state.conn.lock().unwrap();
        mark_receipt_synced(&conn, PAYMENT);
        let source = crate::staff_cash_returns::plan(&conn, ORDER)
            .unwrap()
            .remove(0);
        let scope = OpeningScope::resolve(&conn).unwrap();
        crate::staff_cash_returns::record(
            &conn,
            &scope,
            ORDER,
            &source,
            CASHIER_SHIFT,
            DRAWER,
            "notice-handback",
            CASHIER,
            "Cash handed in",
            &at,
        )
        .unwrap()
    };
    assert_eq!(notice(&db, ORDER), Value::Null);
    for (staff, unit) in [("different-collector", "EUR"), (DRIVER, "CHF")] {
        db.state
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_order_cash_returns SET source_staff_id=?1,currency=?2 WHERE id=?3",
                params![staff, unit, receipt["id"].as_str().unwrap()],
            )
            .unwrap();
        assert_eq!(notice(&db, ORDER), json!({"state":"check"}));
    }
}

#[test]
fn notice_counts_full_handback_linked_to_a_cashier_refund() {
    let (db, _guard, at) = phone_driver_cash_fixture();
    let conn = db.state.conn.lock().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let scope = OpeningScope::resolve(&tx).unwrap();
    let source = crate::staff_cash_returns::plan(&tx, ORDER)
        .unwrap()
        .remove(0);
    let event = "cash-handback";
    let reason = "Return";
    let receipt = crate::staff_cash_returns::record(
        &tx,
        &scope,
        ORDER,
        &source,
        CASHIER_SHIFT,
        DRAWER,
        event,
        CASHIER,
        reason,
        &at,
    )
    .unwrap();
    let refund = refunds::refund_manual_cancellation_in_connection(
        &tx,
        &json!({"paymentId":PAYMENT,"amount":15,"reason":reason,
                "staffId":CASHIER,"staffShiftId":CASHIER_SHIFT,
                "refundMethod":"cash","cashHandler":"cashier_drawer",
                "idempotencyKey":format!("manual-cancel:{event}:{PAYMENT}")}),
    )
    .unwrap();
    let adjustment = refund["adjustmentId"].as_str().unwrap();
    crate::staff_cash_returns::enqueue(&tx, &source, &receipt, CASHIER, reason, Some(adjustment))
        .unwrap();
    let linked: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM staff_order_cash_returns WHERE adjustment_id=?1)",
            [adjustment],
            |row| row.get(0),
        )
        .unwrap();
    assert!(linked);
    tx.commit().unwrap();
    drop(conn);
    assert_eq!(notice(&db, ORDER), Value::Null);
    assert_eq!(drawer_movements(&db), (0, 1500, 1500));
}

#[test]
fn notice_prioritizes_a_live_review_and_clears_a_resolved_one() {
    let (db, _guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, Some("efood"), Some(COD));
        assign(&conn, &at);
        record(&conn, "under-review", 2.0, "cash", &at, true);
        payment_review::set_aside_payment_in_connection(
            &conn,
            "under-review",
            SetAsideReason::ReconciliationRequired,
            None,
            &at,
        )
        .unwrap();
        record_driver_cash(&conn, &at);
    }
    assert_eq!(notice(&db, ORDER), json!({"state":"review"}));
    void(&db);
    assert_eq!(notice(&db, ORDER), json!({"state":"review"}));
    payment_review::resolve_set_aside_payment_in_connection(
        &db.state.conn.lock().unwrap(),
        "under-review",
        Some(CASHIER),
        &at,
    )
    .unwrap();
    assert_eq!(notice(&db, ORDER), Value::Null);
}

#[test]
fn active_void_releases_fifteen_and_allows_local_cancel() {
    let (db, _guard, _) = driver_cash_fixture();
    assert_eq!(earning(&db), (1500, 1500));
    assert_eq!(expected_return(&db), 15.0);
    void(&db);
    assert_eq!(earning(&db), (0, 0));
    assert_eq!(expected_return(&db), 0.0);
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    orders::decline_order_locally(&db.state, ORDER, "No cash taken", &Utc::now().to_rfc3339())
        .unwrap();
    db.state
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT status FROM orders WHERE id=?1", [ORDER], |row| {
            assert_eq!(row.get::<_, String>(0)?, "cancelled");
            Ok(())
        })
        .unwrap();
}

#[test]
fn void_after_checkout_preserves_the_zero_count_and_fifteen_short() {
    let (db, _guard, _) = driver_cash_fixture();
    adopt_remote_cancel(&db);
    close(&db, DRIVER_SHIFT, 0.0);
    assert_eq!(frozen_close(&db), (1500, 0, -1500));
    void(&db);
    assert_eq!(frozen_close(&db), (1500, 0, -1500));
    assert_eq!(earning(&db), (1500, 1500));
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    assert_eq!(close(&db, CASHIER_SHIFT, 100.0)["expected"], 100.0);
}

#[test]
fn a_void_on_a_live_order_leaves_it_unpaid_and_the_cashier_close_waits_as_today() {
    let (db, _guard, _) = driver_cash_fixture();
    close(&db, DRIVER_SHIFT, 0.0);
    void(&db);
    let answer = shifts::close_shift(
        &db.state,
        &json!({"shiftId":CASHIER_SHIFT,"closingCash":100.0}),
    )
    .unwrap();
    assert_eq!(answer["success"], false, "{answer}");
    assert_eq!(answer["errorCode"], "UNSETTLED_PAYMENT_BLOCKER");
    assert_eq!(answer["blockers"][0]["reasonCode"], "no_persisted_payment");
}

#[test]
fn remote_cancel_keeps_the_receipt_and_driver_return() {
    let (db, _guard, _) = driver_cash_fixture();
    adopt_remote_cancel(&db);
    let status: String = db
        .state
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT status FROM order_payments WHERE id=?1",
            [PAYMENT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(earning(&db), (1500, 1500));
    assert_eq!(expected_return(&db), 15.0);
    assert_eq!(close(&db, DRIVER_SHIFT, 15.0)["expected"], 15.0);
}

fn z_report(db: &TestDb) -> Value {
    let response =
        crate::zreport::preview_z_report_for_date(&db.state, &json!({"branchId":BRANCH})).unwrap();
    assert_eq!(response["success"], true, "{response}");
    response["report"]["reportJson"].clone()
}

fn enable_platform_cash(conn: &Connection) {
    crate::db::set_setting(
        conn,
        "terminal",
        "enabled_features",
        r#"{"platform_driver_cash_auto":true}"#,
    )
    .unwrap();
}

fn cash_receipt_owner(conn: &Connection, payment_id: &str) -> (String, String) {
    conn.query_row(
        "SELECT staff_id,staff_shift_id FROM order_payments WHERE id=?1",
        [payment_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn delivery_portion(db: &TestDb, key: &str, amount: f64) -> String {
    let payload = json!({
        "orderId": ORDER, "method": "cash", "amount": amount, "currency": "EUR",
        "staffId": CASHIER, "staffShiftId": CASHIER_SHIFT, "collectedBy": "cashier_drawer",
        "paymentOrigin": "manual", "idempotencyKey": key,
    });
    let saved = payments::record_payment(&db.state, &payload).unwrap();
    assert_eq!(saved["success"], true);
    saved["paymentId"].as_str().unwrap().to_owned()
}

fn assert_delivery_checkout(db: &TestDb, drawer: i64, carried: i64, net: i64) {
    let cashier = shifts::get_shift_summary(&db.state, CASHIER_SHIFT).unwrap();
    let cash = &cashier["cashierCash"];
    let collected =
        cash["cashCollectionsCents"].as_i64().unwrap() - cash["cashRefundsCents"].as_i64().unwrap();
    assert_eq!(collected, drawer);
    let preview = shifts::get_shift_summary(&db.state, DRIVER_SHIFT).unwrap();
    let due = preview["amountToReturn"].as_f64().unwrap();
    assert_eq!(due, carried as f64 / 100.0);
    assert_eq!(collected + carried, net);
    let slip_cash: f64 = preview["driverDeliveries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["cash_collected"].as_f64().unwrap())
        .sum();
    assert_eq!(slip_cash, due);
    assert_eq!(close(db, DRIVER_SHIFT, due)["expected"], due);
    assert_eq!(frozen_close(db), (carried, carried, 0));
    let checkout_slip = |shift: &str| {
        let document =
            crate::print::build_document_for_job(&db.state, "shift_checkout", shift, None).unwrap();
        let crate::receipt_renderer::ReceiptDocument::ShiftCheckout(slip) = document else {
            panic!("expected checkout slip");
        };
        slip
    };
    let driver_slip = checkout_slip(DRIVER_SHIFT);
    assert_eq!(driver_slip.amount_to_return, due);
    assert_eq!(driver_slip.driver_collections.tender_cents("cash"), carried);
    let (sales, returned, refunds) = drawer_movements(db);
    assert_eq!((sales - refunds, returned), (drawer, carried));
    assert_eq!(sales - refunds + returned, net);
    let counted = 100.0 + net as f64 / 100.0;
    assert_eq!(close(db, CASHIER_SHIFT, counted)["expected"], counted);
    let cashier_slip = checkout_slip(CASHIER_SHIFT);
    assert_eq!(cashier_slip.expected_amount, Some(counted));
    assert_eq!(cashier_slip.driver_cash_returned, due);
    assert_eq!(
        cashier_slip.cash_sales - cashier_slip.cash_refunds,
        drawer as f64 / 100.0
    );
    let report = z_report(db);
    assert_eq!(report["cashDrawer"]["expected_cents"], 10000 + net);
    let cash_line = report["tenderReconciliation"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["tender"] == "cash")
        .unwrap();
    assert_eq!(cash_line["keptCents"], net);
}

fn custody(conn: &Connection, id: &str) -> Value {
    crate::db::get_setting(conn, "local", &format!("delivery_cash_custody:{id}"))
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap_or(Value::Null)
}

#[test]
fn delivery_cash_replay_waits_for_receipt_and_shift_without_reopening_money() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    let id = delivery_portion(&db, "screen-key", 15.0);
    let conn = db.state.conn.lock().unwrap();
    let original = || {
        conn.query_row(
            "SELECT data FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1",
            [&id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let frozen = original();
    assign(&conn, &at);
    assert_eq!(original(), frozen);
    let ready = || crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL).unwrap();
    assert!(ready().is_none());
    assert_eq!(
        custody(&conn, &id)["body"]["metadata"]["staff_shift_id"],
        DRIVER_SHIFT
    );
    crate::sync::mark_local_payment_applied(&conn, &id, &at, Some(SERVER_PAYMENT)).unwrap();
    crate::sync_queue::enqueue_payload_item(
        &conn,
        "staff_shifts",
        DRIVER_SHIFT,
        "INSERT",
        &json!({"id":DRIVER_SHIFT}),
        Some(1),
        Some("shifts"),
        Some("manual"),
        Some(1),
    )
    .unwrap();
    assert!(ready().is_none());
    conn.execute(
        "DELETE FROM parity_sync_queue WHERE table_name='staff_shifts'",
        [],
    )
    .unwrap();
    assert!(
        crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, "another")
            .unwrap()
            .is_none()
    );
    let (_, raw, body) = ready().unwrap();
    assert_eq!(body["payment_id"], SERVER_PAYMENT);
    assert_eq!(body["remote_payment_id"], SERVER_PAYMENT);
    assert_eq!(body["order_id"], REMOTE);
    assert_eq!(body["idempotency_key"], format!("payment:{id}"));
    assert_eq!(body["payment_method"], "cash");
    assert_eq!(body["currency"], "EUR");
    assert_eq!(body["amount_cents"], 1500);
    assert_eq!(body["tip_amount_cents"], 0);
    let from = json!({"staffId":CASHIER,"shiftId":CASHIER_SHIFT,"handler":"cashier_drawer"});
    let meta = &body["metadata"];
    assert_eq!(meta["delivery_cash_custody"], true);
    assert_eq!(meta["delivery_cash_origin"], from);
    assert_eq!(meta["delivery_cash_previous"], from);
    assert_eq!(meta["staff_id"], DRIVER);
    assert_eq!(meta["staff_shift_id"], DRIVER_SHIFT);
    assert_eq!(meta["collected_by"], "driver_shift");
    let depth = crate::sync_queue::get_length(&conn).unwrap();
    crate::sync_queue::finish_delivery_cash(&conn, &id, &raw, 503).unwrap();
    assert!(ready().is_none());
    assert!(custody(&conn, &id)["retry_ms"].as_i64().unwrap() >= 2000);
    assert_eq!(crate::sync_queue::get_length(&conn).unwrap(), depth);
    assert!(conn
        .query_row(
            "SELECT sync_state='applied' AND sync_status='synced'
        AND remote_payment_id=?1 FROM order_payments WHERE id=?2",
            params![SERVER_PAYMENT, id],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    drop(conn);
    assert_delivery_checkout(&db, 0, 1500, 1500);
}

#[test]
fn delivery_cash_replay_coalesces_then_keeps_origin_across_driver_and_drawer_changes() {
    const NEXT: &str = "00000000-0000-4000-8000-000000000012";
    const SHIFT: &str = "00000000-0000-4000-8000-000000000013";
    for status in [200, 409] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        let id = delivery_portion(&db, "portion", 15.0);
        let conn = db.state.conn.lock().unwrap();
        crate::sync::mark_local_payment_applied(&conn, &id, &at, Some(SERVER_PAYMENT)).unwrap();
        seed_shift(&conn, (SHIFT, NEXT, "Courier", "driver"), TILL, 0, &at);
        assign(&conn, &at);
        let ready = || {
            crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL)
                .unwrap()
                .unwrap()
        };
        let (_, old, _) = ready();
        order_ownership::apply_order_attribution(
            &conn,
            ORDER,
            Some(SHIFT),
            Some(NEXT),
            Some(NEXT),
            None,
            Some("delivery"),
            None,
            true,
            &at,
        )
        .unwrap();
        conn.execute(
            "UPDATE driver_earnings SET driver_id=?1,staff_shift_id=?2 WHERE order_id=?3",
            params![NEXT, SHIFT, ORDER],
        )
        .unwrap();
        assert_eq!(
            ready().2["metadata"]["delivery_cash_previous"]["shiftId"],
            CASHIER_SHIFT
        );
        // If the first request did arrive, the second starts with that driver.
        crate::sync_queue::finish_delivery_cash(&conn, &id, &old, status).unwrap();
        let (_, latest, body) = ready();
        assert_eq!(
            body["metadata"]["delivery_cash_previous"]["shiftId"],
            if status == 200 {
                DRIVER_SHIFT
            } else {
                CASHIER_SHIFT
            }
        );
        assert_eq!(body["metadata"]["staff_shift_id"], SHIFT);
        crate::sync_queue::finish_delivery_cash(&conn, &id, &latest, 200).unwrap();
        assert!(custody(&conn, &id).is_null());
        order_ownership::assign_order_to_cashier_pickup(&conn, ORDER, Some(TILL), &at).unwrap();
        let (_, _, returned) = ready();
        assert_eq!(
            returned["metadata"]["delivery_cash_previous"]["shiftId"],
            SHIFT
        );
        assert_eq!(
            returned["metadata"]["delivery_cash_origin"]["shiftId"],
            CASHIER_SHIFT
        );
        assert_eq!(returned["metadata"]["collected_by"], "cashier_drawer");
        assert_eq!(returned["metadata"]["staff_shift_id"], CASHIER_SHIFT);
        assert_eq!(returned["payment_id"], SERVER_PAYMENT);
    }
}

#[test]
fn delivery_cash_mid_shift_update_keeps_each_existing_collector_through_checkout() {
    for cashier in [true, false] {
        let (db, _guard, at) = fixture();
        {
            let conn = db.state.conn.lock().unwrap();
            seed_order(&conn, &at, None, None);
            assign(&conn, &at);
            // A receipt captured before the upgrade has its own timestamp and no move marker.
            record(&conn, PAYMENT, 15.0, "cash", &at, cashier);
            let refreshed = order_ownership::refresh_existing_driver_earning_payment_snapshot(
                &conn, ORDER, &at,
            );
            if cashier {
                // The earlier version gave the order to the cashier who recorded the money.
                assert_eq!(refreshed.unwrap_err(), "DRIVER_SETTLEMENT_NOT_EDITABLE");
            } else {
                refreshed.unwrap();
            }
            assert!(custody(&conn, PAYMENT).is_null());
        }
        let carried = if cashier { 0 } else { 1500 };
        assert_delivery_checkout(&db, 1500 - carried, carried, 1500);
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(
            cash_receipt_owner(&conn, PAYMENT).1,
            if cashier { CASHIER_SHIFT } else { DRIVER_SHIFT }
        );
        assert!(custody(&conn, PAYMENT).is_null());
    }
}

#[test]
fn delivery_cash_replay_preserves_tip_after_a_week_and_ignores_a_stale_pull() {
    let (db, _guard, at) = fixture();
    let conn = db.state.conn.lock().unwrap();
    seed_order(&conn, &at, None, None);
    let input = payments::build_payment_record_input(&json!({
        "orderId":ORDER, "method":"cash", "amount":15, "tipAmount":1.25, "currency":"EUR",
        "staffId":CASHIER, "staffShiftId":CASHIER_SHIFT, "collectedBy":"cashier_drawer",
        "paymentOrigin":"manual", "idempotencyKey":"tipped"
    }))
    .unwrap();
    let mut options = PaymentInsertOptions::local();
    options.payment_id = Some(PAYMENT.into());
    payments::record_payment_in_connection(&conn, &input, &options).unwrap();
    crate::sync::mark_local_payment_applied(&conn, PAYMENT, &at, Some(SERVER_PAYMENT)).unwrap();
    assign(&conn, &at);
    let (_, raw, _) = crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL)
        .unwrap()
        .unwrap();
    crate::sync_queue::finish_delivery_cash(&conn, PAYMENT, &raw, 0).unwrap();
    conn.execute(
        "UPDATE local_settings SET updated_at=datetime('now','-8 days'),
        setting_value=json_set(setting_value,'$.due',json_extract(setting_value,'$.due')-691200000)
        WHERE setting_category='local' AND setting_key='delivery_cash_custody:'||?1",
        [PAYMENT],
    )
    .unwrap();
    drop(conn);
    let db = db.restart();
    let conn = db.state.conn.lock().unwrap();
    let ready = || crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL).unwrap();
    let (_, raw, body) = ready().unwrap();
    assert_eq!(body["amount"], 15.0);
    assert_eq!(body["tip_amount"], 1.25);
    assert_eq!(body["tip_amount_cents"], 125);
    crate::sync_queue::finish_delivery_cash(&conn, PAYMENT, &raw, 200).unwrap();
    let stale = json!({
        "id":SERVER_PAYMENT, "order_id":REMOTE, "status":"completed", "payment_method":"cash",
        "amount":15, "tip_amount":1.25, "currency":"EUR", "created_at":at,
        "idempotency_key":format!("payment:{PAYMENT}"),
        "metadata":{"staff_id":CASHIER,"staff_shift_id":CASHIER_SHIFT,"collected_by":"cashier_drawer"}
    });
    crate::sync::apply_order_payment_ledger_before_payment_decision(
        &conn,
        ORDER,
        REMOTE,
        &[stale],
        &at,
    )
    .unwrap();
    assert_eq!(cash_receipt_owner(&conn, PAYMENT).1, DRIVER_SHIFT);
    assert!(custody(&conn, PAYMENT).is_null());
}

#[test]
fn delivery_cash_annotation_storage_failure_cannot_stop_a_split_or_assignment() {
    let (db, _guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, None, None);
        conn.execute_batch(
            "CREATE TRIGGER no_annotation BEFORE INSERT ON local_settings
            WHEN NEW.setting_category='local' AND NEW.setting_key GLOB 'delivery_cash_custody:*'
            BEGIN SELECT RAISE(ABORT,'annotation unavailable'); END;",
        )
        .unwrap();
    }
    let first = delivery_portion(&db, "first", 4.0);
    assign(&db.state.conn.lock().unwrap(), &at);
    let second = delivery_portion(&db, "second", 11.0);
    {
        let conn = db.state.conn.lock().unwrap();
        for id in [first, second] {
            assert_eq!(cash_receipt_owner(&conn, &id).1, DRIVER_SHIFT);
            assert!(custody(&conn, &id).is_null());
        }
    }
    assert_delivery_checkout(&db, 0, 1500, 1500);
}

#[test]
fn delivery_cash_replay_without_a_local_receipt_requires_its_issued_z() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    let id = delivery_portion(&db, "before-z", 15.0);
    let conn = db.state.conn.lock().unwrap();
    assign(&conn, &at);
    crate::sync::mark_local_payment_applied(&conn, &id, &at, Some(SERVER_PAYMENT)).unwrap();
    let next = || crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL).unwrap();
    let original = next().unwrap().2;
    // Simulate rollover cleanup. A reset also removes the Z membership.
    conn.execute("DELETE FROM order_payments WHERE id=?1", [&id])
        .unwrap();
    assert!(next().is_none());
    crate::db::set_setting(&conn, "z_order", &format!("server:{REMOTE}"), "issued").unwrap();
    assert_eq!(next().unwrap().2, original);
}

#[test]
fn delivery_cash_replay_refusal_is_quiet_and_transient_failure_keeps_the_same_receipt() {
    for status in [0, 401, 429, 500, 503, 400, 403, 404, 409, 422] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        let id = delivery_portion(&db, "retry", 15.0);
        let conn = db.state.conn.lock().unwrap();
        assign(&conn, &at);
        crate::sync::mark_local_payment_applied(&conn, &id, &at, Some(SERVER_PAYMENT)).unwrap();
        let (_, raw, _) = crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL)
            .unwrap()
            .unwrap();
        let original = custody(&conn, &id);
        crate::sync_queue::finish_delivery_cash(&conn, &id, &raw, status).unwrap();
        let remaining = custody(&conn, &id);
        if matches!(status, 400 | 403 | 404 | 409 | 422) {
            assert!(remaining.is_null());
        } else {
            assert_eq!(remaining["body"], original["body"]);
        }
        assert_eq!(cash_receipt_owner(&conn, &id).1, DRIVER_SHIFT);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM order_payments WHERE sync_state='applied'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}

#[test]
fn delivery_cash_tender_correction_moves_the_receipt_and_card_cancels_the_replay() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    let saved = payments::record_payment(
        &db.state,
        &json!({
            "orderId":ORDER,"method":"card","amount":15,"currency":"EUR","staffId":CASHIER,
            "staffShiftId":CASHIER_SHIFT,"collectedBy":"cashier_drawer","paymentOrigin":"manual",
            "idempotencyKey":"change-tender"
        }),
    )
    .unwrap();
    let id = saved["paymentId"].as_str().unwrap();
    payments::update_payment_method_for_payment(&db.state, ORDER, Some(id), "cash").unwrap();
    {
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(cash_receipt_owner(&conn, id).1, DRIVER_SHIFT);
        assert_eq!(
            custody(&conn, id)["body"]["metadata"]["delivery_cash_previous"]["shiftId"],
            CASHIER_SHIFT
        );
        let rebuilt = payments::build_payment_sync_payload_for_payment(&conn, id).unwrap();
        let payload: Value = serde_json::from_str(&rebuilt).unwrap();
        assert_eq!(payload["collectedBy"], "driver_shift");
        assert!(
            crate::sync_queue::next_delivery_cash(&conn, ORG, BRANCH, TILL)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(expected_return(&db), 15.0);
    payments::update_payment_method_for_payment(&db.state, ORDER, Some(id), "card").unwrap();
    assert!(custody(&db.state.conn.lock().unwrap(), id).is_null());
    assert_eq!(expected_return(&db), 0.0);
}

#[test]
fn delivery_cash_assigned_first_drawer_1500_becomes_driver_1500() {
    let (db, _guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, None, None);
        assign(&conn, &at);
    }
    let id = delivery_portion(&db, "assigned-first", 15.0);
    {
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(
            cash_receipt_owner(&conn, &id),
            (DRIVER.into(), DRIVER_SHIFT.into())
        );
        let queued: (String, String) = conn
            .query_row(
                "SELECT json_extract(data,'$.collectedBy'),json_extract(data,'$.staffShiftId')
             FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(queued, ("driver_shift".into(), DRIVER_SHIFT.into()));
        assert_eq!(
            custody(&conn, &id)["body"]["metadata"]["collected_by"],
            "driver_shift"
        );
    }
    assert_delivery_checkout(&db, 0, 1500, 1500);
    assert_eq!(earning(&db), (1500, 1500));
}

#[test]
fn delivery_cash_paid_first_drawer_residue_becomes_zero_after_assignment() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    delivery_portion(&db, "before-dispatch", 15.0);
    assert_eq!(drawer_movements(&db), (1500, 0, 0));
    assign(&db.state.conn.lock().unwrap(), &at);
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    assert_delivery_checkout(&db, 0, 1500, 1500);
}

#[test]
fn delivery_cash_split_both_portions_follow_assignment_in_either_order() {
    for assign_after in [0, 1, 2] {
        for amounts in [[4.0, 11.0], [11.0, 4.0]] {
            let (db, _guard, at) = fixture();
            seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
            if assign_after == 0 {
                assign(&db.state.conn.lock().unwrap(), &at);
            }
            let first = delivery_portion(&db, "first", amounts[0]);
            if assign_after == 1 {
                assign(&db.state.conn.lock().unwrap(), &at);
            }
            let second = delivery_portion(&db, "second", amounts[1]);
            if assign_after == 2 {
                assert_eq!(drawer_movements(&db), (1500, 0, 0));
                assign(&db.state.conn.lock().unwrap(), &at);
            }
            {
                let conn = db.state.conn.lock().unwrap();
                for id in [first, second] {
                    assert_eq!(
                        custody(&conn, &id)["body"]["metadata"]["staff_shift_id"],
                        DRIVER_SHIFT
                    );
                    assert_eq!(
                        cash_receipt_owner(&conn, &id),
                        (DRIVER.into(), DRIVER_SHIFT.into())
                    );
                    let body =
                        payments::build_payment_sync_payload_for_payment(&conn, &id).unwrap();
                    let rebuilt: Value = serde_json::from_str(&body).unwrap();
                    assert!(rebuilt.get("metadata").is_none());
                }
            }
            assert_eq!(drawer_movements(&db), (0, 0, 0));
            assert_delivery_checkout(&db, 0, 1500, 1500);
            assert_eq!(earning(&db), (1500, 1500));
        }
    }
}

#[test]
fn delivery_cash_undispatched_stays_in_one_drawer_on_pickup_or_close() {
    for pickup in [false, true] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        let id = delivery_portion(&db, "unassigned", 15.0);
        if pickup {
            let conn = db.state.conn.lock().unwrap();
            order_ownership::assign_order_to_cashier_pickup(&conn, ORDER, Some(TILL), &at).unwrap();
        }
        assert_eq!(
            cash_receipt_owner(&db.state.conn.lock().unwrap(), &id),
            (CASHIER.into(), CASHIER_SHIFT.into())
        );
        assert_eq!(drawer_movements(&db), (1500, 0, 0));
        assert_delivery_checkout(&db, 1500, 0, 1500);
    }
}

#[test]
fn delivery_cash_undispatched_cancellation_refunds_the_drawer_once() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    let id = delivery_portion(&db, "cancel-unassigned", 15.0);
    {
        let conn = db.state.conn.lock().unwrap();
        mark_receipt_synced(&conn, &id);
        let plan = manual_cancel::prepare(&conn, ORDER).unwrap();
        assert_eq!(plan["requiresHandback"], false);
        let cancelled = manual_cancel::commit(
            &conn,
            &json!({"orderId":ORDER,"reason":"Returned","returnChannel":"cash_drawer",
                "requestId":"undispatched-cancellation","generation":plan["generation"]}),
            CASHIER,
        )
        .unwrap();
        assert_eq!(cancelled["success"], true);
    }
    assert_eq!(drawer_movements(&db), (1500, 0, 1500));
    close_driver_and_cashier_after_full_cash_correction(&db);
    assert_z_full_cash_correction(&db);
}

#[test]
fn delivery_cash_card_already_in_drawer_is_not_credited_again_on_pickup() {
    for assigned_first in [true, false] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        if assigned_first {
            assign(&db.state.conn.lock().unwrap(), &at);
        }
        let saved = payments::record_payment(
            &db.state,
            &json!({
                "orderId":ORDER, "method":"card", "amount":11, "currency":"EUR",
                "staffId":CASHIER, "staffShiftId":CASHIER_SHIFT, "collectedBy":"cashier_drawer",
                "paymentOrigin":"manual", "idempotencyKey":"card-in-drawer",
            }),
        )
        .unwrap();
        assert_eq!(saved["success"], true);
        delivery_portion(&db, "cash-with-driver", 4.0);
        {
            let conn = db.state.conn.lock().unwrap();
            let card_sales = || {
                conn.query_row(
                    "SELECT total_card_sales,total_card_sales_cents FROM cash_drawer_sessions WHERE id=?1",
                    [DRAWER],
                    |row| Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)?)),
                )
                .unwrap()
            };
            assert_eq!(card_sales(), (11.0, 1100));
            if !assigned_first {
                assign(&conn, &at);
                assert_eq!(card_sales(), (0.0, 0));
            }
            order_ownership::assign_order_to_cashier_pickup(&conn, ORDER, Some(TILL), &at).unwrap();
            order_ownership::remove_driver_earning_for_order(&conn, ORDER).unwrap();
            assert_eq!(card_sales(), (11.0, 1100));
        }
        assert_delivery_checkout(&db, 400, 0, 400);
    }
}

#[test]
fn delivery_cash_assignment_leaves_counted_card_and_cash_receipts_together() {
    let (db, _guard, at) = fixture();
    let conn = db.state.conn.lock().unwrap();
    seed_order(&conn, &at, None, None);
    record(&conn, "drawer-card", 11.0, "card", &at, true);
    record(&conn, PAYMENT, 4.0, "cash", &at, true);
    conn.execute(
        "UPDATE cash_drawer_sessions SET closed_at=?1,reconciled=1,closing_amount=104,
            closing_amount_cents=10400 WHERE id=?2",
        params![at, DRAWER],
    )
    .unwrap();
    conn.execute(
        "UPDATE staff_shifts SET status='closed',check_out_time=?1,closing_cash_amount=104,
            closing_cash_amount_cents=10400 WHERE id=?2",
        params![at, CASHIER_SHIFT],
    )
    .unwrap();
    assign(&conn, &at);
    for id in [PAYMENT, "drawer-card"] {
        assert_eq!(cash_receipt_owner(&conn, id).1, CASHIER_SHIFT);
    }
    let totals: (i64, i64) = conn
        .query_row(
            "SELECT total_cash_sales_cents,total_card_sales_cents FROM cash_drawer_sessions WHERE id=?1",
            [DRAWER],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (400, 1100));
}

#[test]
fn delivery_cash_late_mirror_already_with_driver_reaches_checkout_once() {
    let (db, _guard, _) = phone_driver_cash_fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        let metadata = json!({
            "staff_id":DRIVER, "staff_shift_id":DRIVER_SHIFT, "collected_by":"driver_shift",
            "server_created_at":(Utc::now() - Duration::days(1)).to_rfc3339(),
        });
        conn.execute(
            "UPDATE order_payments SET payment_origin='sync_reconstructed',metadata=?1 WHERE id=?2",
            params![metadata.to_string(), PAYMENT],
        )
        .unwrap();
        assert_eq!(
            order_ownership::courier_order_tender_cents(&conn, ORDER)
                .unwrap()
                .cash_cents,
            1500
        );
        assert_eq!(cash_receipt_owner(&conn, PAYMENT).1, DRIVER_SHIFT);
        assert_eq!(
            order_ownership::get_recorded_order_payment_totals(&conn, ORDER)
                .unwrap()
                .0,
            0.0
        );
    }
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    assert_delivery_checkout(&db, 0, 1500, 1500);
}

#[test]
fn delivery_cash_mixed_drawer_400_becomes_carried_400_card_1100_unchanged() {
    for cash_first in [true, false] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        assign(&db.state.conn.lock().unwrap(), &at);
        let card =
            || {
                let saved = payments::record_payment(&db.state, &json!({
                "orderId":ORDER,"method":"card","amount":11,"currency":"EUR",
                "staffId":CASHIER,"staffShiftId":CASHIER_SHIFT,"collectedBy":"cashier_drawer",
                "paymentOrigin":"manual","idempotencyKey":"card-leg",
            })).unwrap();
                assert_eq!(saved["success"], true);
            };
        if !cash_first {
            card();
        }
        delivery_portion(&db, "cash-leg", 4.0);
        if cash_first {
            card();
        }
        assert_delivery_checkout(&db, 0, 400, 400);
        let cents: i64 = db
            .state
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT card_amount_cents FROM driver_earnings WHERE order_id=?1",
                [ORDER],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cents, 1100);
    }
}

#[test]
fn delivery_cash_cashier_closes_first_zero_snapshot_becomes_carried_1500() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    delivery_portion(&db, "out-for-delivery", 15.0);
    assert_eq!(expected_return(&db), 15.0);
    assert_eq!(close(&db, CASHIER_SHIFT, 100.0)["expected"], 100.0);
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    assert_eq!(earning(&db), (1500, 1500));
    assert_eq!(expected_return(&db), 15.0);
}

#[tokio::test]
async fn delivery_cash_recovered_drawer_default_becomes_driver_once() {
    for split in [false, true] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        let mut request = json!({"orderId": ORDER, "method":"cash", "currency":"EUR", "amount":15,
        "staffId":CASHIER, "staffShiftId":CASHIER_SHIFT, "collectedBy":"cashier_drawer",
        "idempotencyKey":"recovered-delivery"});
        if split {
            request["splitPortion"] = json!(true);
        }
        let entry =
            crate::unsaved_payments::UnsavedChargedPayment::for_payment(ORDER, &request, None, &at)
                .unwrap();
        assign(&db.state.conn.lock().unwrap(), &at);
        let saved = crate::unsaved_payments::save_charged_payment(
            &db.state,
            entry.clone(),
            &[],
            None,
            crate::unsaved_payments::write_recorded_payment,
        )
        .await;
        assert_eq!(saved["success"], true);
        let replay = crate::unsaved_payments::save_charged_payment(
            &db.state,
            entry,
            &[],
            None,
            crate::unsaved_payments::write_recorded_payment,
        )
        .await;
        assert_eq!(replay["alreadySaved"], true);
        assert_eq!(saved["paymentId"], replay["paymentId"]);
        assert_delivery_checkout(&db, 0, 1500, 1500);
        assert_eq!(earning(&db), (1500, 1500));
    }
}

#[test]
fn delivery_cash_closed_cashier_moved_before_stays_counted_now() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    let id = delivery_portion(&db, "counted", 15.0);
    {
        let conn = db.state.conn.lock().unwrap();
        conn.execute(
            "UPDATE staff_shifts SET status='closed',check_out_time=?1,
            closing_cash_amount=115,closing_cash_amount_cents=11500 WHERE id=?2",
            params![at, CASHIER_SHIFT],
        )
        .unwrap();
        conn.execute(
            "UPDATE cash_drawer_sessions SET closed_at=?1,reconciled=1,
            closing_amount=115,closing_amount_cents=11500 WHERE id=?2",
            params![at, DRAWER],
        )
        .unwrap();
        assign(&conn, &at);
        assert_eq!(
            cash_receipt_owner(&conn, &id),
            (CASHIER.into(), CASHIER_SHIFT.into())
        );
    }
    assert_eq!(drawer_movements(&db), (1500, 0, 0));
    assert_eq!(expected_return(&db), 0.0);
    assert_eq!(earning(&db), (0, 0));
}

#[test]
fn delivery_cash_issued_z_moved_before_now_keeps_the_receipt_and_drawer() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    let id = delivery_portion(&db, "issued", 15.0);
    {
        let conn = db.state.conn.lock().unwrap();
        let context = json!({"branchId":BRANCH,"frozen":true,
            "cutoffAt":(Utc::now()+Duration::seconds(1)).to_rfc3339()});
        crate::db::set_setting(
            &conn,
            "system",
            crate::business_day::PENDING_Z_REPORT_CONTEXT_KEY,
            &context.to_string(),
        )
        .unwrap();
        assign(&conn, &at);
        assert_eq!(
            cash_receipt_owner(&conn, &id),
            (CASHIER.into(), CASHIER_SHIFT.into())
        );
    }
    assert_eq!(drawer_movements(&db), (1500, 0, 0));
    assert_eq!(earning(&db), (0, 0));
}

#[test]
fn delivery_cash_settled_transferred_closed_or_other_branch_stays_in_drawer() {
    for state in [
        "settled",
        "transferred",
        "closed",
        "counted",
        "other-branch",
        "two-open",
    ] {
        let (db, _guard, at) = fixture();
        {
            let conn = db.state.conn.lock().unwrap();
            seed_order(&conn, &at, None, None);
            assign(&conn, &at);
            if state == "two-open" {
                // Simulate an older store with ambiguous shifts.
                conn.execute_batch("DROP INDEX idx_one_active_shift_per_staff")
                    .unwrap();
                seed_shift(
                    &conn,
                    ("second-shift", DRIVER, "Courier", "driver"),
                    TILL,
                    0,
                    &at,
                );
            } else {
                let change = match state {
                    "settled" => "UPDATE driver_earnings SET settled=1",
                    "transferred" => "UPDATE driver_earnings SET is_transferred=1",
                    "closed" => "UPDATE staff_shifts SET status='closed',check_out_time=datetime('now') WHERE role_type='driver'",
                    "counted" => "UPDATE staff_shifts SET closing_cash_amount=0,closing_cash_amount_cents=0 WHERE role_type='driver'",
                    _ => "UPDATE staff_shifts SET branch_id='another' WHERE role_type='driver'",
                };
                conn.execute_batch(change).unwrap();
            }
        }
        let id = delivery_portion(&db, "after-handover", 10.0);
        let unhinted = payments::record_payment(
            &db.state,
            &json!({
                "orderId": ORDER, "method": "cash", "amount": 5, "paymentOrigin": "manual",
            }),
        )
        .unwrap();
        let second = unhinted["paymentId"].as_str().unwrap();
        assert_eq!(
            cash_receipt_owner(&db.state.conn.lock().unwrap(), second),
            (CASHIER.into(), CASHIER_SHIFT.into()),
            "{state}"
        );
        assert_eq!(
            cash_receipt_owner(&db.state.conn.lock().unwrap(), &id),
            (CASHIER.into(), CASHIER_SHIFT.into()),
            "{state}"
        );
        assert_eq!(drawer_movements(&db), (1500, 0, 0));
        assert_eq!(earning(&db), (0, 0));
        if matches!(state, "settled" | "transferred") {
            assert_delivery_checkout(&db, 1500, 0, 1500);
        }
    }
}

#[test]
fn delivery_cash_driver_refund_drawer_1200_becomes_carried_1200() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    let id = delivery_portion(&db, "refundable", 15.0);
    let answer = refunds::refund_payment(
        &db.state,
        &json!({
            "paymentId":id, "amount":3, "refundMethod":"cash", "reason":"Return",
            "staffShiftId":CASHIER_SHIFT,
        }),
    )
    .unwrap();
    assert_eq!(answer["cashHandler"], "driver_shift");
    assert_delivery_checkout(&db, 0, 1200, 1200);
}

#[test]
fn delivery_cash_after_driver_refund_moves_only_the_remainder_on_reset_or_pickup() {
    for action in ["pickup", "reset", "reassign", "card-refund"] {
        let (db, _guard, at) = fixture();
        seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
        assign(&db.state.conn.lock().unwrap(), &at);
        let (id, net) = if action == "card-refund" {
            let saved = payments::record_payment(
                &db.state,
                &json!({
                    "orderId":ORDER, "method":"card", "amount":4, "currency":"EUR",
                    "staffId":CASHIER, "staffShiftId":CASHIER_SHIFT, "collectedBy":"cashier_drawer",
                    "paymentOrigin":"manual", "idempotencyKey":"card-returned-in-cash",
                }),
            )
            .unwrap();
            (saved["paymentId"].as_str().unwrap().to_owned(), 800)
        } else {
            (delivery_portion(&db, "first", 4.0), 1200)
        };
        delivery_portion(&db, "second", 11.0);
        let refund = refunds::refund_payment(
            &db.state,
            &json!({
                "paymentId":id, "amount":3, "refundMethod":"cash", "reason":"Return",
                "staffShiftId":if action == "pickup" { CASHIER_SHIFT } else { DRIVER_SHIFT },
            }),
        )
        .unwrap();
        assert_eq!(refund["cashHandler"], "driver_shift");
        assert_eq!(expected_return(&db), net as f64 / 100.0);
        {
            let mut conn = db.state.conn.lock().unwrap();
            if action == "pickup" {
                order_ownership::assign_order_to_cashier_pickup(&conn, ORDER, Some(TILL), &at)
                    .unwrap();
                order_ownership::remove_driver_earning_for_order(&conn, ORDER).unwrap();
            } else {
                orders::reset_order_to_active_locally(&mut conn, ORDER, &Utc::now().to_rfc3339())
                    .unwrap();
            }
        }
        assert_eq!(drawer_movements(&db), (net, 0, 0));
        let report = z_report(&db);
        let driver = &report["cashDrawer"]["driverCashBreakdown"][0];
        assert_eq!(driver["cashRefunds"], 0.0, "{action}");
        assert_eq!(driver["cashToReturn"], 0.0, "{action}");
        if action == "reassign" {
            assign(&db.state.conn.lock().unwrap(), &at);
            assert_eq!(drawer_movements(&db), (0, 0, 0));
            assert_delivery_checkout(&db, 0, net, net);
        } else {
            assert_delivery_checkout(&db, net, 0, net);
        }
    }
}

#[test]
fn delivery_cash_cancel_after_assignment_drawer_refund_becomes_one_driver_return() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    let id = delivery_portion(&db, "cancel", 15.0);
    assert_eq!(expected_return(&db), 15.0);
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    {
        let conn = db.state.conn.lock().unwrap();
        mark_receipt_synced(&conn, &id);
        let plan = manual_cancel::prepare(&conn, ORDER).unwrap();
        assert_eq!(plan["requiresHandback"], true);
        let cancelled = manual_cancel::commit(
            &conn,
            &json!({"orderId":ORDER,"reason":"Returned","returnChannel":"cash_drawer",
                "requestId":"delivery-cancellation","generation":plan["generation"]}),
            CASHIER,
        )
        .unwrap();
        assert_eq!(cancelled["success"], true);
    }
    assert_eq!(expected_return(&db), 0.0);
    assert_eq!(drawer_movements(&db), (0, 1500, 1500));
    close_driver_and_cashier_after_full_cash_correction(&db);
    assert_eq!(drawer_movements(&db), (0, 1500, 1500));
    assert_z_full_cash_correction(&db);
}

#[test]
fn delivery_cash_changed_driver_moves_both_portions_once() {
    const NEXT: &str = "00000000-0000-4000-8000-000000000012";
    const SHIFT: &str = "00000000-0000-4000-8000-000000000013";
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    let first = delivery_portion(&db, "first", 4.0);
    let second = delivery_portion(&db, "second", 11.0);
    {
        let mut conn = db.state.conn.lock().unwrap();
        seed_shift(&conn, (SHIFT, NEXT, "Courier", "driver"), TILL, 0, &at);
        orders::change_order_driver_locally(
            &mut conn,
            ORDER,
            NEXT,
            &orders::DriverChangeActor {
                staff_id: Some(CASHIER.into()),
                approved_by: Some("00000000-0000-4000-8000-000000000014".into()),
                approval_via: Some("manager_pin".into()),
            },
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
        for id in [first, second] {
            assert_eq!(cash_receipt_owner(&conn, &id), (NEXT.into(), SHIFT.into()));
        }
    }
    assert_eq!(expected_return(&db), 0.0);
    assert_eq!(
        shifts::get_shift_summary(&db.state, SHIFT).unwrap()["amountToReturn"],
        15.0
    );
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    close(&db, DRIVER_SHIFT, 0.0);
    let closed = shifts::close_shift(
        &db.state,
        &json!({"shiftId":SHIFT, "closingCash":15,
        "expectedDriverKeptTips":0, "expectedDriverPayout":0}),
    )
    .unwrap();
    assert_eq!(closed["expected"], 15.0);
    assert_eq!(drawer_movements(&db), (0, 1500, 0));
    assert_eq!(close(&db, CASHIER_SHIFT, 115.0)["expected"], 115.0);
    assert_eq!(z_report(&db)["cashDrawer"]["expected_cents"], 11500);
}

#[test]
fn delivery_cash_reset_double_credit_becomes_drawer_1500_with_no_driver() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    let first = delivery_portion(&db, "first", 4.0);
    let second = delivery_portion(&db, "second", 11.0);
    assert_eq!(expected_return(&db), 15.0);
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    {
        let mut conn = db.state.conn.lock().unwrap();
        let (_, kind, removed, _) =
            orders::reset_order_to_active_locally(&mut conn, ORDER, &Utc::now().to_rfc3339())
                .unwrap();
        assert!(removed);
        assert_eq!(kind, "delivery");
        for id in [first, second] {
            assert_eq!(
                cash_receipt_owner(&conn, &id),
                (CASHIER.into(), CASHIER_SHIFT.into())
            );
        }
    }
    assert_eq!(drawer_movements(&db), (1500, 0, 0));
    assert_delivery_checkout(&db, 1500, 0, 1500);
}

#[test]
fn delivery_cash_pickup_double_credit_becomes_one_drawer_receipt_per_portion() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    assign(&db.state.conn.lock().unwrap(), &at);
    delivery_portion(&db, "first", 4.0);
    delivery_portion(&db, "second", 11.0);
    {
        let conn = db.state.conn.lock().unwrap();
        order_ownership::assign_order_to_cashier_pickup(&conn, ORDER, Some(TILL), &at).unwrap();
        order_ownership::remove_driver_earning_for_order(&conn, ORDER).unwrap();
    }
    assert_eq!(drawer_movements(&db), (1500, 0, 0));
    assert_delivery_checkout(&db, 1500, 0, 1500);
}

#[test]
fn delivery_cash_unclear_receipt_no_longer_hides_other_portions_or_stops_assignment() {
    let (db, _guard, at) = fixture();
    seed_order(&db.state.conn.lock().unwrap(), &at, None, None);
    let unclear = delivery_portion(&db, "unclear", 4.0);
    delivery_portion(&db, "clear", 11.0);
    {
        let conn = db.state.conn.lock().unwrap();
        conn.execute(
            "UPDATE order_payments SET metadata='unreadable' WHERE id=?1",
            [&unclear],
        )
        .unwrap();
        assign(&conn, &at);
        assert_eq!(
            cash_receipt_owner(&conn, &unclear),
            (CASHIER.into(), CASHIER_SHIFT.into())
        );
        assert!(matches!(crate::staff_cash_returns::original_cash_collector(
            &conn, Some(CASHIER), Some(CASHIER_SHIFT), BRANCH, Some("unreadable"),
        ), Err(error) if error == "STAFF_CASH_CUSTODY_AMBIGUOUS"));
    }
    assert_eq!(drawer_movements(&db), (400, 0, 0));
    assert_eq!(expected_return(&db), 11.0);
    assert_eq!(earning(&db), (1100, 1100));
}

#[test]
fn delivery_cash_mirror_arriving_after_assignment_drawer_becomes_carried_once() {
    let (db, _guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, None, None);
        assign(&conn, &at);
        // The order header can name a different shift from the driver's earning.
        conn.execute(
            "UPDATE orders SET staff_id=?1,staff_shift_id=?2 WHERE id=?3",
            params![CASHIER, CASHIER_SHIFT, ORDER],
        )
        .unwrap();
        let input = payments::build_applied_canonical_payment_record_input(&json!({
            "orderId":ORDER, "method":"cash", "amount":15, "currency":"EUR",
            "paymentOrigin":"sync_reconstructed",
        }))
        .unwrap();
        let mut options = PaymentInsertOptions::applied_canonical(
            SERVER_PAYMENT.into(),
            payments::AppliedCanonicalPaymentProvenance {
                staff_id: Some(CASHIER.into()),
                staff_shift_id: Some(CASHIER_SHIFT.into()),
                metadata: Some(json!({"staff_id":CASHIER, "staff_shift_id":CASHIER_SHIFT,
                    "collected_by":"cashier_drawer"})),
            },
        );
        options.created_at = Some(at.clone());
        let saved = payments::record_payment_in_connection(&conn, &input, &options).unwrap();
        assert_eq!(
            cash_receipt_owner(&conn, &saved.payment_id),
            (DRIVER.into(), DRIVER_SHIFT.into())
        );
        let uploads: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='payments'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(uploads, 0);
        assert!(custody(&conn, &saved.payment_id).is_null());
    }
    assert_delivery_checkout(&db, 0, 1500, 1500);
}

#[test]
fn delivery_cash_mirror_conflicting_aliases_become_consistent_only_for_open_shifts() {
    for late in [false, true] {
        let (db, _guard, at) = fixture();
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, None, None);
        record(&conn, PAYMENT, 15.0, "cash", &at, true);
        mark_receipt_synced(&conn, PAYMENT);
        let mut metadata = json!({"staff_id":CASHIER, "staff_shift_id":CASHIER_SHIFT,
            "collected_by":"cashier_drawer"});
        if late {
            metadata["server_created_at"] = json!(at);
        }
        conn.execute(
            "UPDATE order_payments SET payment_origin='sync_reconstructed',metadata=?1
            WHERE id=?2",
            params![metadata.to_string(), PAYMENT],
        )
        .unwrap();
        // A mirror never credited the local cache. This is unrelated drawer cash.
        conn.execute(
            "UPDATE cash_drawer_sessions SET total_cash_sales=8,total_cash_sales_cents=800",
            [],
        )
        .unwrap();
        assign(&conn, &at);
        let previous_sales: i64 = conn
            .query_row(
                "SELECT total_cash_sales_cents FROM cash_drawer_sessions",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(previous_sales, 800);
        let tender = order_ownership::courier_order_tender_cents(&conn, ORDER).unwrap();
        assert_eq!(tender.cash_cents, if late { 0 } else { 1500 });
        let owner = cash_receipt_owner(&conn, PAYMENT);
        assert_eq!(owner.1, if late { CASHIER_SHIFT } else { DRIVER_SHIFT });
        if !late {
            order_ownership::assign_order_to_cashier_pickup(&conn, ORDER, Some(TILL), &at).unwrap();
            assert_eq!(cash_receipt_owner(&conn, PAYMENT).1, CASHIER_SHIFT);
            let after_pickup: i64 = conn
                .query_row(
                    "SELECT total_cash_sales_cents FROM cash_drawer_sessions",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(after_pickup, 800);
        }
    }
}

#[test]
fn phone_cash_recorded_at_entry_returns_to_the_cashier_before_cancelling() {
    let (db, _guard, at) = fixture();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, None, None);
        record(&conn, PAYMENT, 15.0, "cash", &at, true);
        assert_eq!(
            cash_receipt_owner(&conn, PAYMENT),
            (CASHIER.to_owned(), CASHIER_SHIFT.to_owned())
        );
        mark_receipt_synced(&conn, PAYMENT);
    }
    assert_eq!(drawer_movements(&db), (1500, 0, 0));
    {
        let conn = db.state.conn.lock().unwrap();
        orders::assign_driver_locally(&conn, ORDER, DRIVER, None, &Utc::now().to_rfc3339())
            .unwrap();
    }
    staff_return_and_cancel(&db, PAYMENT, "phone");
}

#[test]
fn staff_return_and_cancel_takes_the_cash_off_the_driver() {
    let (db, _guard, at) = fixture();
    let payment_id: String = {
        let conn = db.state.conn.lock().unwrap();
        seed_order(&conn, &at, Some("efood"), Some(COD));
        enable_platform_cash(&conn);
        let now = Utc::now().to_rfc3339();
        crate::db::set_setting(
            &conn,
            "device_admission",
            "cash_register",
            &json!({
                "admitted":false, "fetchedAt":now, "organizationId":ORG,
                "branchId":BRANCH, "terminalId":TILL,
            })
            .to_string(),
        )
        .unwrap();
        use crate::fiscal::active_cache::{pin_for_test, CacheVerdict};
        pin_for_test(BRANCH, CacheVerdict::Inactive);
        orders::assign_driver_locally_with_platform_cash(
            &conn,
            ORDER,
            DRIVER,
            None,
            &now,
            orders::DriverAssignmentCash::Direct {
                actor: Some(CASHIER),
            },
        )
        .unwrap();
        let payment_id: String = conn
            .query_row(
                "SELECT json_extract(payload_json,'$.paymentId') FROM recovery_action_log
                 WHERE order_id=?1 AND action_id='platform_cash_at_assignment' AND success=1",
                [ORDER],
                |row| row.get(0),
            )
            .expect("automatic writer must record and audit the receipt");
        mark_receipt_synced(&conn, &payment_id);
        payment_id
    };
    staff_return_and_cancel(&db, &payment_id, "platform");
}

fn staff_return_and_cancel(db: &TestDb, payment_id: &str, flow: &str) {
    assert_eq!(earning(db), (1500, 1500), "{flow}");
    assert_eq!(expected_return(db), 15.0, "{flow}");
    assert_eq!(drawer_movements(db), (0, 0, 0), "{flow}");
    {
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(
            cash_receipt_owner(&conn, payment_id),
            (DRIVER.to_owned(), DRIVER_SHIFT.to_owned()),
            "{flow}"
        );
        let plan = manual_cancel::prepare(&conn, ORDER).unwrap();
        assert_eq!(plan["requiresReturn"], true);
        assert_eq!(plan["requiresHandback"], true);
        assert_eq!(plan["amountCents"], 1500);
        let result = manual_cancel::commit(
            &conn,
            &json!({
                "orderId":ORDER, "reason":"Customer did not open", "returnChannel":"cash_drawer",
                "requestId":"return-and-cancel", "generation":plan["generation"],
            }),
            CASHIER,
        )
        .unwrap();
        assert_eq!(result["success"], true);
        let (order_status, payment_status, refunded): (String, String, i64) = conn
            .query_row(
                "SELECT o.status,p.status,a.amount_cents FROM orders o
                 JOIN order_payments p ON p.order_id=o.id
                 JOIN payment_adjustments a ON a.payment_id=p.id AND a.adjustment_type='refund'
                 WHERE o.id=?1 AND p.id=?2",
                params![ORDER, payment_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (order_status.as_str(), payment_status.as_str(), refunded),
            ("cancelled", "refunded", 1500)
        );
        let queued_reason: String = conn
            .query_row(
                "SELECT json_extract(data,'$.cancellationReason') FROM parity_sync_queue
                 WHERE table_name='orders' AND record_id=?1 AND json_extract(data,'$.status')='cancelled'",
                [ORDER],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(queued_reason, "Customer did not open");
    }
    let summary = shifts::get_shift_summary(&db.state, DRIVER_SHIFT).unwrap();
    let delivery = &summary["driverDeliveries"][0];
    assert_eq!(delivery["cash_collected"], 0.0);
    assert_eq!(delivery["cash_to_return"], 0.0);
    assert_eq!(summary["amountToReturn"], 0.0);
    assert_eq!(drawer_movements(db), (0, 1500, 1500), "{flow}");
    let driver = close(db, DRIVER_SHIFT, 0.0);
    let cashier = close(db, CASHIER_SHIFT, 100.0);
    eprintln!(
        "{flow}: driver expected {} variance {}; cashier expected {} variance {}",
        driver["expected"], driver["variance"], cashier["expected"], cashier["variance"]
    );
    assert_eq!(driver["expected"], 0.0, "{flow}");
    assert_eq!(driver["variance"], 0.0, "{flow}");
    assert_eq!(frozen_close(db), (0, 0, 0), "{flow}");
    assert_eq!(cashier["expected"], 100.0, "{flow}");
    assert_eq!(cashier["variance"], 0.0, "{flow}");
    assert_z_full_cash_correction(db);
}

#[test]
fn platform_manual_return_requires_the_rollout_switch() {
    let (db, _guard, _) = driver_cash_fixture();
    let conn = db.state.conn.lock().unwrap();
    mark_receipt_synced(&conn, PAYMENT);
    enable_platform_cash(&conn);
    let plan = manual_cancel::prepare(&conn, ORDER).unwrap();
    assert_eq!(plan["requiresReturn"], true);
    assert_eq!(plan["requiresHandback"], true);
    assert_eq!(plan["amountCents"], 1500);

    conn.execute(
        "DELETE FROM local_settings WHERE setting_category='terminal' AND setting_key='enabled_features'",
        [],
    )
    .unwrap();
    assert_platform_return_refused(&conn, &plan, "missing");
    for (case, raw) in [
        ("off", r#"{"platform_driver_cash_auto":false}"#),
        ("unreadable", "{"),
    ] {
        crate::db::set_setting(&conn, "terminal", "enabled_features", raw).unwrap();
        assert_platform_return_refused(&conn, &plan, case);
    }
    enable_platform_cash(&conn);
    let committed = manual_cancel::commit(
        &conn,
        &json!({
            "orderId":ORDER, "reason":"Return", "returnChannel":"cash_drawer",
            "requestId":"enabled-return", "generation":plan["generation"],
        }),
        CASHIER,
    )
    .unwrap();
    assert_eq!(committed["success"], true);
}

#[test]
fn platform_manual_return_refusals_write_nothing() {
    let settlement_ref = Some("platform_settlement:cod:order");
    let external_courier = json!({
        "food_delivery": json!({
            "platform":"efood", "payment_method":"cash", "prepaid":false,
            "delivery_provider":"platform_delivery",
        }).to_string(),
    })
    .to_string();
    for (case, order_status, metadata, extra_receipt) in [
        (
            "prepaid",
            "delivered",
            Some(
                r#"{"food_delivery":{"prepaid":true,"payment_method":"online","delivery_provider":"vendor_delivery"}}"#,
            ),
            None,
        ),
        // Pending bypasses the earlier platform-courier status guard.
        (
            "platform held",
            "pending",
            Some(
                r#"{"food_delivery":{"payment_method":"cash","delivery_provider":"platform_delivery"}}"#,
            ),
            None,
        ),
        (
            "mixed cash and card",
            "delivered",
            Some(COD),
            Some(("card", "manual", "completed", None)),
        ),
        (
            "settlement",
            "delivered",
            Some(COD),
            Some(("other", "manual", "completed", settlement_ref)),
        ),
        (
            "voided settlement without disposition",
            "pending",
            Some(COD),
            Some(("other", "manual", "voided", settlement_ref)),
        ),
        (
            "unproven cash",
            "delivered",
            Some(COD),
            Some(("cash", "terminal", "completed", None)),
        ),
        (
            "canonical check unavailable",
            "delivered",
            Some(COD),
            Some(("cash", "sync_reconstructed", "completed", None)),
        ),
        (
            "metadata-only external courier",
            "delivered",
            Some(external_courier.as_str()),
            None,
        ),
        (
            "stringified external courier",
            "pending",
            Some(external_courier.as_str()),
            None,
        ),
        (
            "receipt in review",
            "delivered",
            Some(COD),
            Some(("card", "manual", "duplicate_review", None)),
        ),
        ("unresolved gift debit", "delivered", Some(COD), None),
        ("unsaved charge", "delivered", Some(COD), None),
    ] {
        let (db, _guard, at) = driver_cash_fixture();
        let conn = db.state.conn.lock().unwrap();
        enable_platform_cash(&conn);
        mark_receipt_synced(&conn, PAYMENT);
        let original = manual_cancel::prepare(&conn, ORDER).unwrap();
        conn.execute(
            "UPDATE orders SET status=?1,ghost_metadata=?2 WHERE id=?3",
            params![order_status, metadata, ORDER],
        )
        .unwrap();
        match case {
            "metadata-only external courier" => {
                conn.execute(
                    "UPDATE orders SET plugin='',external_plugin_order_id=NULL WHERE id=?1",
                    [ORDER],
                )
                .unwrap();
            }
            "unresolved gift debit" => {
                conn.execute(
                    "INSERT INTO gift_card_redemption_attempts(
                        idempotency_key,organization_id,branch_id,terminal_id,local_order_id,
                        remote_order_id,amount_cents,currency,card_fingerprint,request_fingerprint,
                        status,created_at,updated_at)
                     VALUES ('gift-key',?1,?2,?3,?4,?5,100,'EUR','card','request','remote_applied',?6,?6)",
                    params![ORG, BRANCH, TILL, ORDER, REMOTE, at],
                )
                .unwrap();
            }
            "unsaved charge" => {
                let unsaved = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
                    REMOTE,
                    &json!({"orderId":REMOTE,"method":"card","amount":1.0,"currency":"EUR",
                           "idempotencyKey":"unsaved-key","paymentOrigin":"terminal",
                           "terminalApproved":true,"transactionRef":"approval"}),
                    None,
                    &at,
                )
                .unwrap();
                crate::unsaved_payments::record(&conn, &unsaved).unwrap();
            }
            _ => {}
        }
        if let Some((method, origin, status, reference)) = extra_receipt {
            conn.execute(
                "INSERT INTO order_payments(id,order_id,method,payment_origin,status,amount,amount_cents,
                    currency,staff_id,staff_shift_id,created_at,updated_at,transaction_ref)
                 VALUES('extra',?1,?2,?3,?4,1,100,'EUR',?5,?6,?7,?7,?8)",
                params![ORDER, method, origin, status, CASHIER, CASHIER_SHIFT, at, reference],
            )
            .unwrap();
            if origin == "sync_reconstructed" {
                // A mirrored receipt is synced; only its canonical check is missing here.
                conn.execute(
                    "UPDATE order_payments SET remote_payment_id='server-extra',
                        sync_state='applied',sync_status='synced' WHERE id='extra'",
                    [],
                )
                .unwrap();
            }
        }
        assert_platform_return_refused(&conn, &original, case);
    }
}

fn assert_platform_return_refused(conn: &Connection, original: &Value, case: &str) {
    let changes = || {
        conn.query_row("SELECT total_changes()", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = changes();
    assert_eq!(
        manual_cancel::prepare(conn, ORDER).unwrap_err(),
        manual_order_cancellation::PLATFORM_ORDER_RETURN_REQUIRED,
        "{case}"
    );
    assert_eq!(
        manual_cancel::commit(
            conn,
            &json!({
                "orderId":ORDER, "reason":"Return", "returnChannel":"cash_drawer",
                "requestId":"refused-return", "generation":original["generation"],
            }),
            CASHIER,
        )
        .unwrap_err(),
        manual_order_cancellation::PLATFORM_ORDER_RETURN_REQUIRED,
        "{case}"
    );
    assert_eq!(changes(), before, "{case}");
}

#[test]
fn remote_cancel_then_void_releases_the_driver_and_the_z() {
    let (db, _guard, _) = driver_cash_fixture();
    adopt_remote_cancel(&db);
    assert_eq!(earning(&db), (1500, 1500));
    let result = payments::void_payment(&db.state, PAYMENT, "Cash correction", None, None).unwrap();
    assert_eq!(result["success"], true);
    assert_eq!(earning(&db), (0, 0));
    assert_eq!(expected_return(&db), 0.0);
    close_driver_and_cashier_after_full_cash_correction(&db);
    assert_z_full_cash_correction(&db);
}

fn close_driver_and_cashier_after_full_cash_correction(db: &TestDb) {
    close(db, DRIVER_SHIFT, 0.0);
    assert_eq!(frozen_close(db), (0, 0, 0));
    assert_eq!(close(db, CASHIER_SHIFT, 100.0)["expected"], 100.0);
}

fn assert_z_full_cash_correction(db: &TestDb) {
    let report = z_report(db);
    let cash = report["tenderReconciliation"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["tender"] == "cash")
        .unwrap();
    assert_eq!(cash["receivedCents"], 1500);
    assert_eq!(cash["refundedCents"], 1500);
    assert_eq!(cash["keptCents"], 0);
    assert_eq!(report["integrity"]["blockingFindings"], 0);
}

#[test]
fn z_kept_platform_cancellation_reports_cash_reconciliation_and_drawer() {
    let (db, _guard, _) = driver_cash_fixture();
    adopt_remote_cancel(&db);
    close(&db, DRIVER_SHIFT, 15.0);
    assert_eq!(drawer_movements(&db), (0, 1500, 0));
    assert_eq!(close(&db, CASHIER_SHIFT, 115.0)["expected"], 115.0);
    let report = z_report(&db);
    eprintln!(
        "cancelled and cash kept: {}",
        json!({"sales":report["sales"],"driver":report["driverEarnings"],"tender":report["tenderReconciliation"],"drawer":report["cashDrawer"],"integrity":report["integrity"]})
    );
    assert_eq!(report["sales"]["grossSales_cents"], 0);
    assert_eq!(report["sales"]["netSales_cents"], 0);
    assert_eq!(report["sales"]["cashSales_cents"], 0);
    assert_eq!(report["sales"]["totalOrders"], 0);
    assert_eq!(report["driverEarnings"]["cancelledDeliveries"], 1);
    assert_eq!(
        report["tenderReconciliation"]["totals"]["receivedCents"],
        1500
    );
    assert_eq!(report["tenderReconciliation"]["totals"]["refundedCents"], 0);
    assert_eq!(report["tenderReconciliation"]["totals"]["keptCents"], 1500);
    assert_eq!(report["cashDrawer"]["expected_cents"], 11500);
    assert_eq!(report["integrity"]["unexplainedDifference"], 0.0);
    assert_eq!(report["integrity"]["blockingFindings"], 0);
}

#[tokio::test]
async fn ended_order_conflict_sets_payment_aside_and_driver_can_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let (db, _guard, _) = driver_cash_fixture();
    let queue_id: String = db
        .state
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT id FROM parity_sync_queue WHERE table_name='payments' AND record_id=?1",
            [PAYMENT],
            |row| row.get(0),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 2048];
        loop {
            let count = stream.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
            if let Some(headers_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&request[..headers_end]).unwrap();
                let body_len: usize = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse().unwrap())
                    .unwrap_or(0);
                if request.len() >= headers_end + 4 + body_len {
                    break;
                }
            }
        }
        assert!(request.starts_with(b"POST /api/pos/payments "));
        let body = r#"{"success":false,"code":"PAYMENT_ADMISSION_CONFLICT","reconciliation_required":true,"error":"Order ended"}"#;
        stream.write_all(format!("HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    let batch = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::sync_queue::process_queue_renderer_safe_item_with_claim_gate(
            &db.state.conn,
            &base_url,
            "test-key",
            &queue_id,
            || Ok(()),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(batch.processed, 1, "{:?}", batch.errors);
    server.await.unwrap();
    {
        let conn = db.state.conn.lock().unwrap();
        let queued: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE id=?1)",
                [&queue_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!queued);
        let reason: String = conn.query_row(
            "SELECT json_extract(metadata, '$.duplicate_review.reason') FROM order_payments WHERE id=?1",
            [PAYMENT], |row| row.get(0),
        ).unwrap();
        assert_eq!(reason, "reconciliation_required");
    }
    assert_eq!(notice(&db, ORDER), json!({"state":"review"}));
    assert_eq!(earning(&db), (0, 0));
    assert_eq!(expected_return(&db), 0.0);
    assert_eq!(close(&db, DRIVER_SHIFT, 0.0)["expected"], 0.0);
    assert_eq!(drawer_movements(&db), (0, 0, 0));
    let report = z_report(&db);
    assert!(report["integrity"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|finding| finding["reasonCode"] == "payments_need_review"));
}

#[test]
fn z_same_window_canonical_void_keeps_the_replacement_sale() {
    let (db, _guard, _) = driver_cash_fixture();
    void(&db);
    let at = Utc::now().to_rfc3339();
    {
        let conn = db.state.conn.lock().unwrap();
        record(&conn, "again", 15.0, "cash", &at, false);
        conn.execute(
            "UPDATE order_payments SET status='completed', remote_payment_id='remote-original',
            metadata=json_object('canonical_return_status','voided') WHERE id=?1",
            [PAYMENT],
        )
        .unwrap();
        conn.execute(
            "UPDATE payment_adjustments SET imported_remote=1 WHERE payment_id=?1",
            [PAYMENT],
        )
        .unwrap();
        order_ownership::refresh_existing_driver_earning_payment_snapshot(&conn, ORDER, &at)
            .unwrap();
    }
    let report = z_report(&db);
    let totals = &report["tenderReconciliation"]["totals"];
    assert_eq!(totals["receivedCents"], 3000);
    assert_eq!(totals["refundedCents"], 1500);
    assert_eq!(totals["keptCents"], 1500);
    assert_eq!(report["sales"]["netSales_cents"], 1500);
}

#[test]
fn z_same_window_void_and_repayment_exposes_gross_voids_and_net() {
    let (db, _guard, _) = driver_cash_fixture();
    void(&db);
    let at = Utc::now().to_rfc3339();
    {
        let conn = db.state.conn.lock().unwrap();
        record(&conn, "again", 15.0, "cash", &at, false);
        order_ownership::refresh_existing_driver_earning_payment_snapshot(&conn, ORDER, &at)
            .unwrap();
    }
    let report = z_report(&db);
    eprintln!(
        "void and repayment: {}",
        json!({"sales":report["sales"],"tender":report["tenderReconciliation"],"integrity":report["integrity"]})
    );
    assert_eq!(report["sales"]["grossSales_cents"], 1500);
    assert_eq!(report["sales"]["voidsTotal_cents"], 1500);
    assert_eq!(report["sales"]["netSales_cents"], 1500);
    assert_eq!(report["sales"]["revenueVoidsTotal_cents"], 0);
    assert_eq!(
        report["tenderReconciliation"]["totals"]["receivedCents"],
        3000
    );
    assert_eq!(
        report["tenderReconciliation"]["totals"]["refundedCents"],
        1500
    );
    assert_eq!(report["tenderReconciliation"]["totals"]["keptCents"], 1500);
}
