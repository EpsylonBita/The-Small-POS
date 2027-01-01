use super::*;
use crate::db;
use rusqlite::{params, Connection};

#[test]
fn precreate_header_enqueue_keeps_canonical_base_unbound() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = precreate_status_db(None);
    let conn = db.conn.lock().unwrap();
    conn.execute("UPDATE orders SET supabase_id=NULL,remote_version=NULL,version=9 WHERE id='status-after-edit'",[]).unwrap();
    update_customer_headers_in_connection(
        &conn,
        serde_json::json!({
            "orderId":"status-after-edit","customerName":"Corrected","customerPhone":"123",
            "deliveryAddress":"Street","expectedVersion":9,
        }),
        None,
    )
    .unwrap();
    let data: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE record_id='status-after-edit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queued: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(queued["expected_version"], Value::Null);
    assert_eq!(queued["base_before_create"], true);
    assert!(queued.get("header_edit_original").is_none());
}

fn precreate_status_db(edit_status: Option<&str>) -> db::DbState {
    let db = test_db();
    insert_order(&db, "status-after-edit", "pending");
    let conn = db.conn.lock().unwrap();
    crate::sync_queue::create_tables(&conn).unwrap();
    for (key, value) in [
        ("organization_id", "status-org"),
        ("terminal_id", "status-terminal"),
        ("branch_id", "status-branch"),
    ] {
        db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    conn.execute("UPDATE orders SET supabase_id='remote-status-after-edit',organization_id='status-org',branch_id='status-branch',remote_version=1 WHERE id='status-after-edit'",[]).unwrap();
    if let Some(status) = edit_status {
        conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,module_type,conflict_strategy,version,status)
                VALUES('original-edit','orders','status-after-edit','UPDATE',?1,'status-org',datetime('now'),'orders','manual',1,?2)",
                params![serde_json::json!({"orderId":"status-after-edit","status":"pending","client_event_id":"original-event","expected_version":1,"customer_name":"Corrected"}).to_string(),status]).unwrap();
    }
    drop(conn);
    db
}

fn assert_immediate_status(edit_status: Option<&str>, sends: bool) {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = precreate_status_db(edit_status);
    apply_order_status_locally(
        &db,
        "status-after-edit",
        "confirmed",
        None,
        None,
        "2026-11-17T10:00:00Z",
    )
    .unwrap();
    let conn = db.conn.lock().unwrap();
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM parity_sync_queue WHERE record_id='status-after-edit' AND json_extract(data,'$.status')='confirmed'",[],|row|row.get::<_,i64>(0)).unwrap(),1,"the suppressed PATCH still has its replay");
    let body =
        build_order_status_patch_body("remote-status-after-edit", "confirmed", None, None, None);
    let dispatched = immediate_order_status_bodies(&conn, vec![body.clone()]);
    if sends {
        assert_eq!(dispatched, vec![body]);
    } else {
        assert!(
            dispatched.is_empty(),
            "no immediate PATCH is dispatched before the edit"
        );
    }
}

#[test]
fn precreate_status_pending_edit_suppresses_immediate_patch_and_keeps_replay() {
    assert_immediate_status(Some("pending"), false);
}

#[test]
fn precreate_status_conflicted_edit_allows_immediate_patch() {
    assert_immediate_status(Some("conflict"), true);
}

#[test]
fn precreate_status_without_edit_keeps_immediate_patch() {
    assert_immediate_status(None, true);
}

#[test]
fn precreate_status_processing_blocks_but_parked_and_provider_edits_do_not() {
    let db = precreate_status_db(Some("processing"));
    let conn = db.conn.lock().unwrap();
    let body = serde_json::json!({"id":"remote-status-after-edit","status":"confirmed"});
    assert!(!order_status_patch_can_go_immediately(&conn, &body).unwrap());
    conn.execute("INSERT INTO parity_sync_set_aside(queue_id,table_name,record_id,reason_code,set_aside_by_staff_id,set_aside_at,organization_id)
            VALUES('original-edit','orders','status-after-edit','manager_reviewed','manager',datetime('now'),'status-org')",[]).unwrap();
    assert!(order_status_patch_can_go_immediately(&conn, &body).unwrap());
    drop(conn);
    let db = precreate_status_db(Some("failed"));
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE parity_sync_queue SET status='failed',error_message='ORDER_EDIT_CONFLICT'",
        [],
    )
    .unwrap();
    assert!(order_status_patch_can_go_immediately(&conn, &body).unwrap());
    conn.execute("UPDATE parity_sync_queue SET status='pending'", [])
        .unwrap();
    // Provider protocol timing stays with its existing owner.
    conn.execute("UPDATE orders SET plugin='wolt'", []).unwrap();
    assert!(order_status_patch_can_go_immediately(&conn, &body).unwrap());
}

fn test_db() -> db::DbState {
    let conn = Connection::open_in_memory().expect("open in-memory db");
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
    )
    .expect("pragma setup");
    db::run_migrations_for_test(&conn);
    db::DbState {
        conn: std::sync::Mutex::new(conn),
        db_path: std::path::PathBuf::from(":memory:"),
    }
}

fn insert_order(db: &db::DbState, order_id: &str, status: &str) {
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (10.0 → 1000).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES (?1, '[]', 10.0, 1000, ?2, 'pending', datetime('now'), datetime('now'))",
            params![order_id, status],
        )
        .unwrap();
}

#[tokio::test]
async fn remote_order_import_skips_z_history_on_a_fresh_till() {
    use serde_json::json;
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    db::set_setting(
        &db.conn.lock().unwrap(),
        "sync",
        "orders_open_from",
        "2000-01-01T00:00:00Z",
    )
    .unwrap();
    // A sync page carries the closure, then the Orders list offers the
    // same pickup without those fields. This till has no local Z yet.
    let closed = json!({"id":"old-pickup","is_closed":true,"z_report_id":"previous-z"});
    assert_eq!(
        sync::apply_remote_orders_page_for_test(&db.conn.lock().unwrap(), vec![closed]),
        None
    );
    for order in [
        json!({"id":"old-pickup","order_type":"pickup","status":"pending","created_at":"2026-01-01T10:00:00Z"}),
        json!({"id":"direct","is_closed":true}),
        json!({"id":"reported","z_report_id":"previous-z"}),
    ] {
        let result = save_remote_order(
            Some(json!({"orderData":order,"suppressAutoPrint":true,
                    "recoverySource":"orders_page_admin_recovery"})),
            &db,
            &crate::print::NoopPrintQueueInvalidator,
            |_| panic!("closed history must not emit order_created"),
        )
        .await
        .unwrap();
        assert_eq!(result["ignored"], true);
        assert_eq!(result["reason"], "already_z_closed");
    }
    let count: i64 = db
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn direct_orders_page_defers_legacy_mirrors_without_closure_evidence() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    db::set_setting(
        &db.conn.lock().unwrap(),
        "sync",
        "orders_open_from",
        "2000-01-01T00:00:00Z",
    )
    .unwrap();
    let result = save_remote_order(
        Some(serde_json::json!({"orderData":{"id":"remote","terminal_id":"other","order_type":"pickup",
             "created_at":"2026-02-16T19:59:00Z","status":"completed","items":[],"total_amount":12},
             "suppressAutoPrint":true,"recoverySource":"orders_page_admin_recovery"})),
        &db,&crate::print::NoopPrintQueueInvalidator, |_| {}
    ).await.unwrap();
    assert_eq!(result["ignored"], true);
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn remote_order_import_preserves_active_and_existing_identity() {
    use serde_json::json;
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    db::set_setting(
        &db.conn.lock().unwrap(),
        "sync",
        "orders_open_from",
        "2000-01-01T00:00:00Z",
    )
    .unwrap();
    let mut order = json!({"id":"live-pickup","order_type":"pickup","status":"pending",
            "created_at":"2026-01-01T10:00:00Z",
            "items":[],"total_amount":12.0,"tax_amount":0.0,"suppressAutoPrint":true});
    let saved = save_remote_order(
        Some(order.clone()),
        &db,
        &crate::print::NoopPrintQueueInvalidator,
        |_| {},
    )
    .await
    .unwrap();
    assert!(saved["orderId"].is_string());
    order["is_closed"] = json!(true);
    let existing = save_remote_order(
        Some(order),
        &db,
        &crate::print::NoopPrintQueueInvalidator,
        |_| panic!("existing row must not emit order_created"),
    )
    .await
    .unwrap();
    assert_eq!(existing["alreadyExists"], true);
    assert_eq!(existing["orderId"], saved["orderId"]);
}

fn room_charge_snapshot_fixture(db: &db::DbState) -> RoomChargeApprovalSnapshot {
    insert_order(db, "room-snapshot", "pending");
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "UPDATE orders SET ghost_metadata = '{\"kiosk\":{\"paymentMethod\":\"room_charge\"}}', sync_status = 'synced',
                    supabase_id = '11111111-1111-4111-8111-111111111111'
             WHERE id = 'room-snapshot'", [],
        ).unwrap();
    capture_room_charge_approval_snapshot(&conn, "room-snapshot").unwrap()
}

/// Offline week Ω9 (22/10/2026): at a full queue `order_update_status`
/// saved the status (and a cancel's drawer reversal, the estimated time)
/// and only then had its row refused, so the server never heard of the
/// change the till kept. A full queue now refuses before anything changes.
#[test]
fn a_status_change_at_a_full_queue_changes_nothing() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    insert_order(&db, "status-at-cap", "pending");
    {
        let conn = db.conn.lock().unwrap();
        let mut fill = conn
            .prepare(
                "INSERT INTO parity_sync_queue
                        (id, table_name, record_id, operation, data, organization_id,
                         created_at, attempts, retry_delay_ms, priority, module_type,
                         conflict_strategy, version, status)
                     VALUES (?1, 'orders', ?1, 'INSERT', '{}', 'org-1', '2026-10-21T17:00:00Z',
                             0, 1000, 0, 'orders', 'server-wins', 1, 'pending')",
            )
            .unwrap();
        for index in 0..crate::sync_queue::MAX_QUEUE_SIZE {
            fill.execute(params![format!("offline-{index}")]).unwrap();
        }
    }
    let read = |db: &db::DbState| -> (String, Option<i64>, i64) {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT status, estimated_time,
                        (SELECT COUNT(*) FROM parity_sync_queue WHERE record_id = 'status-at-cap')
                 FROM orders WHERE id = 'status-at-cap'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    };

    for (status, reason) in [("preparing", None), ("cancelled", Some("Customer left"))] {
        let error = match apply_order_status_locally(
            &db,
            "status-at-cap",
            status,
            Some(25),
            reason,
            "2026-10-22T10:00:00Z",
        ) {
            Ok(_) => panic!("a full queue refuses the {status} change"),
            Err(error) => error,
        };
        assert!(
            error.starts_with(crate::sync_queue::SYNC_QUEUE_FULL),
            "typed refusal: {error}"
        );
        assert_eq!(
            read(&db),
            ("pending".to_string(), None, 0),
            "nothing changed for {status}"
        );
    }

    // One slot free: the same change is written and queued together.
    db.conn
        .lock()
        .unwrap()
        .execute("DELETE FROM parity_sync_queue WHERE id = 'offline-0'", [])
        .unwrap();
    assert!(apply_order_status_locally(
        &db,
        "status-at-cap",
        "preparing",
        Some(25),
        None,
        "2026-10-22T10:00:00Z",
    )
    .is_ok());
    assert_eq!(read(&db), ("preparing".to_string(), Some(25), 1));
}

#[test]
fn room_charge_snapshot_rejects_unsynced_rows_and_both_outstanding_queues() {
    let db = test_db();
    room_charge_snapshot_fixture(&db);
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders SET sync_status = 'pending' WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_err());
    conn.execute(
        "UPDATE orders SET sync_status = 'synced' WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, status)
             VALUES ('room-edit', 'orders', 'room-snapshot', 'UPDATE', '{}', 'org-test', 'processing')", [],
        ).unwrap();
    assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_err());
    conn.execute("DELETE FROM parity_sync_queue WHERE id = 'room-edit'", [])
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('order', 'room-snapshot', 'update', '{}', 'room-edit', 'pending')", [],
        ).unwrap();
    assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_err());
    conn.execute(
        "DELETE FROM sync_queue WHERE idempotency_key = 'room-edit'",
        [],
    )
    .unwrap();
    assert!(capture_room_charge_approval_snapshot(&conn, "room-snapshot").is_ok());
}

#[test]
fn room_charge_ack_requires_authoritative_matching_total_and_unchanged_items() {
    let db = test_db();
    let snapshot = room_charge_snapshot_fixture(&db);
    let mut answer = serde_json::json!({"success": true, "data": {
        "id": snapshot.remote_id, "status": "ready", "payment_method": "room_charge",
        "payment_status": "paid", "total_amount": "10.00"
    }});
    assert_eq!(
        acknowledged_room_charge_status(&answer, &snapshot).unwrap(),
        "ready"
    );
    for total in [
        Value::Null,
        serde_json::json!(15),
        serde_json::json!(-10),
        serde_json::json!("NaN"),
    ] {
        answer["data"]["total_amount"] = total;
        assert!(acknowledged_room_charge_status(&answer, &snapshot).is_err());
    }
    let confirmation = RoomChargeApprovalConfirmation {
        snapshot,
        status: "ready".into(),
    };
    let conn = db.conn.lock().unwrap();
    // Even a later completed sync cannot hide an in-flight edit from this ACK.
    conn.execute(
        "UPDATE orders SET total_amount = 15, total_amount_cents = 1500 WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
    conn.execute("UPDATE orders SET total_amount = 10, total_amount_cents = 1000, items = '[{\"name\":\"changed item\"}]' WHERE id = 'room-snapshot'", []).unwrap();
    assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
    let (payment_status, charged): (String, i64) = conn
        .query_row(
            "SELECT payment_status, folio_charged FROM orders WHERE id = 'room-snapshot'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((payment_status.as_str(), charged), ("pending", 0));
}

#[test]
fn room_charge_recheck_preserves_advanced_backflow_and_rejects_cancellation() {
    let db = test_db();
    let snapshot = room_charge_snapshot_fixture(&db);
    let mut confirmation = RoomChargeApprovalConfirmation {
        snapshot,
        status: "ready".into(),
    };
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).unwrap(),
        "ready"
    );
    conn.execute(
        "UPDATE orders SET status = 'completed' WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    confirmation.status = "confirmed".into();
    assert_eq!(
        recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).unwrap(),
        "completed"
    );
    conn.execute(
        "UPDATE orders SET payment_status = 'refunded' WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
    conn.execute(
        "UPDATE orders SET payment_status = 'paid' WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE orders SET status = 'cancelled' WHERE id = 'room-snapshot'",
        [],
    )
    .unwrap();
    assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
    conn.execute("UPDATE orders SET status = 'pending', ghost_metadata = '{\"kiosk\":{\"paymentMethod\":\"cash\"}}' WHERE id = 'room-snapshot'", []).unwrap();
    assert!(recheck_room_charge_approval(&conn, "room-snapshot", &confirmation).is_err());
}

/// This terminal's own TWINT scope and a CHF store: the only authority
/// for a cashier-confirmed TWINT receipt.
fn seed_manual_twint_terminal(conn: &Connection) {
    for (key, value) in [
        ("organization_id", "manual-org"),
        ("branch_id", "manual-branch"),
        ("terminal_id", "manual-terminal"),
    ] {
        db::set_setting(conn, "terminal", key, value).unwrap();
    }
    for (key, value) in [
        ("currency", "CHF"),
        ("store_currency_available", "true"),
        ("store_currency_source", "branch_country"),
        ("store_currency_branch_id", "manual-branch"),
    ] {
        db::set_setting(conn, "restaurant", key, value).unwrap();
    }
}

/// The customer already paid by TWINT when the cashier confirms it: an
/// earlier card attempt of the same checkout refuses the order write, but
/// never the receipt, which is retained for a manager (fix review
/// 06/10/2026; before, nothing was kept at all).
#[tokio::test]
async fn twint_new_checkout_retains_the_receipt_and_refuses_its_write_after_an_earlier_card_attempt(
) {
    for prior in ["held", "sale", "fiscal", "orphan"] {
        for method_key in ["method", "paymentMethod", "payment_method"] {
            let db = test_db();
            let reference = format!("twint-checkout-{prior}-{method_key}");
            {
                let conn = db.conn.lock().unwrap();
                seed_manual_twint_terminal(&conn);
                if prior == "held" {
                    let card = serde_json::json!({"initialPayment":{"method":"card","amount":12,"currency":"CHF","transactionRef":"approved-card","terminalApproved":true,"paymentOrigin":"terminal"}});
                    let (entry, _) =
                        crate::unsaved_payments::UnsavedChargedPayment::for_new_order_checkout(
                            &reference, &card, "now",
                        )
                        .unwrap();
                    crate::unsaved_payments::record(&conn, &entry).unwrap();
                } else if prior == "orphan" {
                    db::set_setting(&conn,"ecr_orphaned_receipts",&reference,&serde_json::json!({"id":"orphan-approval","status":"approved","deviceId":"device"}).to_string()).unwrap();
                } else {
                    conn.execute("INSERT INTO ecr_devices(id,name,device_type,brand,protocol,connection_type,connection_details) VALUES ('device','Reader','payment_terminal','test','test','network','{}')",[]).unwrap();
                    conn.execute("INSERT INTO ecr_transactions(id,device_id,order_id,transaction_type,amount,currency,status,started_at) VALUES ('prior','device',?1,?2,1200,'CHF','timeout','now')",params![reference, if prior=="sale" {"sale"} else {"fiscal_receipt"}]).unwrap();
                }
            }
            let mut tender = serde_json::json!({"amount":12,"currency":"CHF","idempotencyKey":"twint-original","metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"confirm","qr_mode":"static_qr_manual"}});
            tender[method_key] = serde_json::json!(" TWINT ");
            let result = create_order_with_initial_payment(
                &db,
                &crate::ecr::DeviceManager::new(),
                &crate::print::NoopPrintQueueInvalidator,
                serde_json::json!({"clientRequestId":reference,"initialPayment":tender}),
                &[],
            )
            .await
            .unwrap();
            assert_eq!(result["errorCode"], "PAYMENT_NOT_SAVED", "{result}");
            assert_eq!(result["manualReceiptConfirmed"], true);
            assert_eq!(result["unsavedPayment"]["canSaveAgain"], false);
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                conn.query_row("SELECT count(*) FROM orders", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                conn.query_row("SELECT count(*) FROM order_payments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            let held = crate::unsaved_payments::list(&conn, Some(&reference)).unwrap();
            assert_eq!(held.len(), if prior == "held" { 2 } else { 1 });
            let receipt = held
                .iter()
                .find(|entry| entry.idempotency_key == "twint-original")
                .expect("the confirmed TWINT receipt is retained");
            assert!(receipt.is_manual_twint() && receipt.is_new_order_checkout());
            assert!(receipt.last_error.as_deref().is_some_and(
                |error| error.contains("TWINT_PRIOR_CHECKOUT_RECONCILIATION_REQUIRED")
            ));
            assert_eq!(receipt.request["branchId"], "manual-branch");
        }
    }
}

/// Fix review 06/10/2026: the payload `OrderService.createOrder` really
/// sends names no organization, branch or terminal. The receipt check
/// refused every new-order TWINT checkout with TWINT_RECEIPT_SCOPE_CHANGED,
/// so the renderer saved the order for retry without a receipt journal.
/// The scope is now stamped natively; a forged renderer alias is
/// overwritten.
#[tokio::test]
async fn twint_new_checkout_from_the_renderer_payload_is_scoped_natively_journaled_and_saved() {
    let db = crate::tests::harness::TestDb::open();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_manual_twint_terminal(&conn);
    }
    let tender = serde_json::json!({"method":"twint","payment_method":"twint","amount":12,"currency":"CHF",
            "idempotencyKey":"renderer-twint-key","staffId":"manual-cashier","staffShiftId":"manual-shift",
            "metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"confirm","qr_mode":"static_qr_manual"}});
    let payload = serde_json::json!({
        "customerId": null, "customer_id": null,
        "clientOrderId": "renderer-checkout", "client_order_id": "renderer-checkout",
        "clientRequestId": "renderer-checkout", "client_request_id": "renderer-checkout",
        "items": [{"name":"Coffee","quantity":1,"price":12}],
        "totalAmount": 12, "subtotal": 12, "discountAmount": 0, "currency": "CHF",
        "status": "completed", "orderType": "takeaway",
        "branch_id": "forged-branch",
        "initialPayment": tender, "initial_payment": tender,
        "staffShiftId": "manual-shift", "staffId": "manual-cashier",
    });
    for key in ["organizationId", "branchId", "terminalId"] {
        assert!(
            payload.get(key).is_none(),
            "the renderer shape has no {key}"
        );
    }
    let mgr = crate::ecr::DeviceManager::new();
    // No cashier shift yet: the order write fails after the customer paid,
    // and the receipt is held under this terminal's own scope.
    let first = create_order_with_initial_payment(
        &db.state,
        &mgr,
        &crate::print::NoopPrintQueueInvalidator,
        payload.clone(),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(first["errorCode"], "PAYMENT_NOT_SAVED", "{first}");
    assert_eq!(first["manualReceiptConfirmed"], true);
    {
        let conn = db.state.conn.lock().unwrap();
        let held = crate::unsaved_payments::list(&conn, None).unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(
            held[0].manual_scope.as_deref(),
            Some("manual-org|manual-branch|manual-terminal")
        );
        for (key, value) in [
            ("organizationId", "manual-org"),
            ("branchId", "manual-branch"),
            ("branch_id", "manual-branch"),
            ("terminalId", "manual-terminal"),
        ] {
            assert_eq!(held[0].request[key], value, "{key}");
        }
        assert_eq!(
            conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn.execute("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency) VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier','now',0,'active','pending','now','now','CHF')",[]).unwrap();
    }
    // The same press again replays the retained original: one order of
    // this terminal, one TWINT row, no record left.
    let again = create_order_with_initial_payment(
        &db.state,
        &mgr,
        &crate::print::NoopPrintQueueInvalidator,
        payload,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(again["success"], true, "{again}");
    let conn = db.state.conn.lock().unwrap();
    assert!(crate::unsaved_payments::list(&conn, None)
        .unwrap()
        .is_empty());
    let (branch, terminal): (String, String) = conn
        .query_row(
            "SELECT branch_id, terminal_id FROM orders WHERE client_request_id='renderer-checkout'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (branch.as_str(), terminal.as_str()),
        ("manual-branch", "manual-terminal")
    );
    assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM order_payments WHERE idempotency_key='renderer-twint-key' AND method='twint' AND currency='CHF'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
}

/// The order of this checkout already exists without this receipt (a
/// card of the same checkout booked it): the receipt is retained, never
/// answered as a success with no TWINT row.
#[tokio::test]
async fn twint_new_checkout_never_reports_success_for_an_order_saved_without_its_receipt() {
    let db = crate::tests::harness::TestDb::open();
    {
        let conn = db.state.conn.lock().unwrap();
        seed_manual_twint_terminal(&conn);
        conn.execute("INSERT INTO orders(id,client_request_id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,branch_id,created_at,updated_at) VALUES ('booked-order','booked-checkout','[]',12,1200,'completed','takeaway','paid','pending','manual-branch','now','now')",[]).unwrap();
    }
    let tender = serde_json::json!({"method":"twint","amount":12,"currency":"CHF","idempotencyKey":"late-twint-key",
            "metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"skip","qr_mode":"static_qr_manual"}});
    let answer = create_order_with_initial_payment(
            &db.state,
            &crate::ecr::DeviceManager::new(),
            &crate::print::NoopPrintQueueInvalidator,
            serde_json::json!({"clientRequestId":"booked-checkout","items":[{"name":"Coffee","quantity":1,"price":12}],"totalAmount":12,"initialPayment":tender}),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(answer["errorCode"], "PAYMENT_NOT_SAVED", "{answer}");
    assert_eq!(answer["unsavedPayment"]["canSaveAgain"], false);
    let conn = db.state.conn.lock().unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM order_payments WHERE method='twint'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let held = crate::unsaved_payments::list(&conn, None).unwrap();
    assert_eq!(held.len(), 1);
    assert!(held[0]
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("TWINT_RECEIPT_ORDER_CONTEXT_CHANGED")));
}

#[tokio::test]
async fn twint_manual_receipt_failure_restart_recovery_saves_original_once_without_provider_approval(
) {
    let db = crate::tests::harness::TestDb::open();
    {
        let conn = db.state.conn.lock().unwrap();
        for (key, value) in [
            ("organization_id", "manual-org"),
            ("branch_id", "manual-branch"),
            ("terminal_id", "manual-terminal"),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        for (key, value) in [
            ("currency", "CHF"),
            ("store_currency_available", "true"),
            ("store_currency_source", "branch_country"),
            ("store_currency_branch_id", "manual-branch"),
        ] {
            db::set_setting(&conn, "restaurant", key, value).unwrap();
        }
    }
    let payload = serde_json::json!({"clientRequestId":"manual-checkout","organizationId":"manual-org","branchId":"manual-branch","terminalId":"manual-terminal","items":[{"name":"Coffee","quantity":1,"price":12}],"totalAmount":12,"subtotal":12,"status":"completed","orderType":"takeaway","initialPayment":{"method":"twint","amount":12,"currency":"CHF","idempotencyKey":"manual-receipt-key","staffId":"manual-cashier","staffShiftId":"manual-shift","metadata":{"provider":"twint","confirmation":"cashier","confirmation_action":"skip","qr_mode":"static_qr_manual"}}});
    let mgr = crate::ecr::DeviceManager::new();
    let first = create_order_with_initial_payment(
        &db.state,
        &mgr,
        &crate::print::NoopPrintQueueInvalidator,
        payload.clone(),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(first["errorCode"], "PAYMENT_NOT_SAVED");
    assert_eq!(first["manualReceiptConfirmed"], true);
    assert!(first["paymentApproved"].is_null());
    let db = db.restart();
    {
        let conn = db.state.conn.lock().unwrap();
        let held = crate::unsaved_payments::list(&conn, None).unwrap();
        assert_eq!(held.len(), 1);
        assert!(held[0].is_manual_twint());
        assert_eq!(held[0].amount_cents, 1200);
        assert_eq!(
            held[0].request["initialPayment"]["metadata"]["confirmation_action"],
            "skip"
        );
        assert!(held[0].transaction_ref.is_none());
    }
    let mut changed = payload.clone();
    changed["totalAmount"] = serde_json::json!(15);
    let conflict = create_order_with_initial_payment(
        &db.state,
        &mgr,
        &crate::print::NoopPrintQueueInvalidator,
        changed,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(conflict["errorCode"], "PAYMENT_NOT_SAVED");
    {
        let conn = db.state.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn.execute("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency) VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier','now',0,'active','pending','now','now','CHF')",[]).unwrap();
    }
    // Recovery loads the durable original, rather than asking the QR UI
    // for another scan or cashier receipt confirmation.
    let saved = crate::unsaved_payments::save_unsaved_payments(
        &db.state,
        None,
        Some("manual-receipt-key"),
        &[],
        &crate::print::NoopPrintQueueInvalidator,
    )
    .await
    .unwrap();
    assert_eq!(saved["success"], true);
    assert_eq!(saved["saved"], 1);
    let again = create_order_with_initial_payment(
        &db.state,
        &mgr,
        &crate::print::NoopPrintQueueInvalidator,
        payload,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(again["success"], true);
    let conn = db.state.conn.lock().unwrap();
    assert!(crate::unsaved_payments::list(&conn, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let row:(String,String,Option<String>,String)=conn.query_row("SELECT method,currency,transaction_ref,metadata FROM order_payments WHERE idempotency_key='manual-receipt-key'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!((&row.0, &row.1), (&"twint".into(), &"CHF".into()));
    assert!(row.2.is_none());
    assert_eq!(
        serde_json::from_str::<Value>(&row.3).unwrap()["confirmation_action"],
        "skip"
    );
}

#[test]
fn food_item_readiness_cache_fill_is_durable_scoped_and_preserves_order_edits() {
    let db = test_db();
    insert_order(&db, "food-cache", "confirmed");
    let conn = db.conn.lock().unwrap();
    let remote_id = uuid::Uuid::new_v4().to_string();
    for (key, value) in [
        ("organization_id", "food-org"),
        ("branch_id", "food-branch"),
        ("terminal_id", "food-terminal"),
    ] {
        db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    conn.execute("UPDATE orders SET plugin = 'efood', supabase_id = ?1,
            branch_id = 'food-branch', estimated_time = 30, updated_at = '2026-10-02T16:08:26Z', notes = ?2
            WHERE id = 'food-cache'", params![remote_id, "Πολλά σχόλια 🙂\nδεύτερη γραμμή"]).unwrap();
    let fetched = serde_json::json!([
        {"name":"Waffle","quantity":1,"unit_price":8,"total_price":8,
         "notes":"χωρίς ζάχαρη", "customizations":[{"name":"σοκολάτα","quantity":1}]},
        {"name":"Drink","quantity":1,"unit_price":2,"total_price":2}
    ]);
    assert!(
        persist_fetched_food_order_items(&conn, "food-cache", "wrong-remote", &fetched)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        persist_fetched_food_order_items(&conn, "food-cache", &remote_id, &fetched).unwrap(),
        Some(fetched.clone())
    );
    let stored: (String, String, String, i64, String, f64) = conn
        .query_row(
            "SELECT items, status, sync_status, estimated_time, updated_at, total_amount
             FROM orders WHERE id = 'food-cache'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&stored.0).unwrap(), fetched);
    assert_eq!(
        (
            stored.1.as_str(),
            stored.2.as_str(),
            stored.3,
            stored.4.as_str(),
            stored.5
        ),
        ("confirmed", "pending", 30, "2026-10-02T16:08:26Z", 10.0)
    );
    // A transient empty fetch and a competing nonempty fetch cannot replace
    // the complete local list (which may contain legitimate local edits).
    assert_eq!(
        persist_fetched_food_order_items(&conn, "food-cache", &remote_id, &serde_json::json!([]))
            .unwrap(),
        Some(fetched.clone())
    );
    let competing = serde_json::json!([{"name":"Other","quantity":1}]);
    assert_eq!(
        persist_fetched_food_order_items(&conn, "food-cache", &remote_id, &competing).unwrap(),
        Some(fetched.clone())
    );
    for incoming in ["[]", "null", "\"[]\"", "[null]"] {
        assert!(preserve_food_items_on_incomplete_snapshot(
            &conn,
            "food-cache",
            Some(incoming.into()),
            None,
            None,
        )
        .unwrap()
        .is_none());
    }
    for (total, status) in [(Some(0.0), None), (None, Some("cancelled"))] {
        assert_eq!(
            preserve_food_items_on_incomplete_snapshot(
                &conn,
                "food-cache",
                Some("[]".into()),
                total,
                status,
            )
            .unwrap(),
            Some("[]".into()),
        );
        assert!(preserve_food_items_on_incomplete_snapshot(
            &conn,
            "food-cache",
            Some("null".into()),
            total,
            status,
        )
        .unwrap()
        .is_none());
    }
    conn.execute(
        "UPDATE orders SET plugin = 'pos' WHERE id = 'food-cache'",
        [],
    )
    .unwrap();
    assert_eq!(
        preserve_food_items_on_incomplete_snapshot(
            &conn,
            "food-cache",
            Some("[]".into()),
            None,
            None
        )
        .unwrap(),
        // Ordinary non-zero orders need the same protection as plugin orders.
        None
    );
}

#[tokio::test]
async fn food_item_readiness_authorized_fetch_persists_before_return_and_empty_fetch_keeps_cache() {
    let db = test_db();
    insert_order(&db, "food-fetch", "confirmed");
    let remote_id = uuid::Uuid::new_v4().to_string();
    {
        let conn = db.conn.lock().unwrap();
        for (key, value) in [
            ("organization_id", "food-org"),
            ("branch_id", "food-branch"),
            ("terminal_id", "food-terminal"),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        conn.execute(
            "UPDATE orders SET plugin = 'efood', supabase_id = ?1, branch_id = 'food-branch'
                WHERE id = 'food-fetch'",
            [&remote_id],
        )
        .unwrap();
        // Explicit detail hydration remains available after automatic recovery
        // has exhausted its persisted attempt cap.
        for _ in 0..6 {
            conn.execute("INSERT INTO recovery_action_log (id, action_id, issue_code, entity_id, payload_json)
                    VALUES (?1, 'hydrate_food_print_items', 'food_order_items_pending', 'food-fetch', ?2)",
                    params![uuid::Uuid::new_v4().to_string(), serde_json::json!({"remoteOrderId":remote_id,"version":1}).to_string()]).unwrap();
        }
    }
    let rows = serde_json::json!([
        {"id":"waffle-row", "menu_item_name":"Waffle", "quantity":1, "unit_price":8,
         "total_price":8, "notes":"χωρίς ζάχαρη 🙂", "customizations":[{"name":"σοκολάτα"}]},
        {"id":"drink-row", "menu_item_name":"Drink", "quantity":1, "unit_price":2, "total_price":2}
    ]);
    let empty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fetch = |path: String, params: Vec<(&'static str, String)>| {
        let remote_id = remote_id.clone();
        let rows = rows.clone();
        let empty = empty.clone();
        async move {
            match path.as_str() {
                "orders" => {
                    assert!(params.contains(&("id", format!("eq.{remote_id}"))));
                    assert!(params.contains(&("organization_id", "eq.food-org".into())));
                    assert!(params.contains(&("branch_id", "eq.food-branch".into())));
                    Ok(
                        serde_json::json!([{"id":remote_id, "organization_id":"food-org",
                            "branch_id":"food-branch", "terminal_id":"food-terminal"}]),
                    )
                }
                "order_items" => {
                    assert!(
                        params.contains(&("order_id", format!("eq.{remote_id}"))),
                        "must resolve the local ID to its remote ID"
                    );
                    Ok(if empty.load(std::sync::atomic::Ordering::SeqCst) {
                        serde_json::json!([])
                    } else {
                        rows
                    })
                }
                _ => panic!("unexpected network request: {path}"),
            }
        }
    };
    let returned = fetch_order_items_for_local_cache_with(&db, "food-fetch", false, &fetch)
        .await
        .unwrap();
    assert_eq!(returned.as_array().unwrap().len(), 2);
    assert_eq!(returned[0]["notes"], "χωρίς ζάχαρη 🙂");
    assert_eq!(returned[0]["customizations"], rows[0]["customizations"]);
    let stored: String = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT items FROM orders WHERE id = 'food-fetch'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), returned);
    empty.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        fetch_order_items_for_local_cache_with(&db, "food-fetch", false, &fetch)
            .await
            .unwrap(),
        returned
    );
}

#[test]
fn order_create_fiscal_failure_retains_admission_owed() {
    let db = test_db();
    insert_order(&db, "fiscal-owed", "pending");
    let conn = db.conn.lock().unwrap();
    // A missing branch is a real payload/admission failure after commit.
    assert!(enqueue_order_creation_fiscal(&conn, "fiscal-owed", &serde_json::json!({})).is_err());
    let retained: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM local_settings WHERE setting_category = 'fiscal_admission_owed'
             AND setting_key = 'fiscal-owed' AND json_extract(setting_value, '$.attempts') = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 1);
}

#[tokio::test]
async fn order_create_fiscal_failure_keeps_checkout_success_and_original_payment() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_manual_twint_terminal(&conn);
        crate::storage::seed_terminal_credential_for_test("terminal_id", "manual-terminal")
            .unwrap();
        conn.execute_batch("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,
                check_in_time,opening_cash_amount,status,sync_status,created_at,updated_at,currency)
                VALUES ('manual-shift','manual-cashier','Cashier','manual-branch','manual-terminal','cashier',
                'now',0,'active','pending','now','now','CHF');
                CREATE TRIGGER fail_checkout_fiscal BEFORE INSERT ON parity_sync_queue
                WHEN NEW.module_type='fiscal' BEGIN SELECT RAISE(ABORT, 'test fiscal failure'); END;").unwrap();
    }
    for recovery_writer in [false, true] {
        let request_id = if recovery_writer {
            "owed-recovery-checkout"
        } else {
            "owed-checkout"
        };
        let payload = serde_json::json!({"clientRequestId":request_id,
                "organizationId":"manual-org", "branchId":"manual-branch", "terminalId":"manual-terminal",
                "items":[{"name":"Coffee","quantity":1,"price":10}],"subtotal":10,"totalAmount":10,
                "currency":"CHF","orderType":"takeaway","status":"completed",
                "staffId":"manual-cashier","staffShiftId":"manual-shift",
                "initialPayment":{"method":"cash","amount":10,"currency":"CHF",
                    "staffId":"manual-cashier","staffShiftId":"manual-shift","idempotencyKey":request_id}});
        let response = if recovery_writer {
            crate::unsaved_payments::write_new_order_checkout(
                &db,
                &payload,
                &crate::print::NoopPrintQueueInvalidator,
            )
            .unwrap()
        } else {
            create_order_with_initial_payment(
                &db,
                &crate::ecr::DeviceManager::new(),
                &crate::print::NoopPrintQueueInvalidator,
                payload,
                &[],
            )
            .await
            .unwrap()
        };
        assert_eq!(response["success"], true, "{response}");
        let id = response["orderId"].as_str().unwrap();
        let conn = db.conn.lock().unwrap();
        assert!(crate::fiscal::admission_owed::list_owed(&conn, 25)
            .unwrap()
            .contains(&id.to_string()));
        let payment: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), SUM(amount_cents) FROM order_payments
                WHERE order_id=?1 AND method='cash'",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(payment, (1, 1000));
    }
}

#[test]
fn gift_create_fiscal_handoff_preserves_pending_order_without_a_fiscal_row() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, organization_id, branch_id, items, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'gift-create-original', 'org-gift-create', 'branch-gift-create', '[]', 10.0, 1000,
                 'pending', 'pending', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, module_type, status
             ) VALUES (
                 'gift-original-order-sync', 'orders', 'gift-create-original', 'INSERT',
                 '{\"paymentMethod\":\"gift_card\",\"paymentStatus\":\"pending\"}',
                 'org-gift-create', datetime('now'), 'orders', 'pending'
             )",
        [],
    )
    .unwrap();

    for original in [
        serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending"}),
        serde_json::json!({"payment_method":"gift_card", "payment_status":"pending"}),
        serde_json::json!({"paymentMethod":"gift_card", "payment_method":"gift_card",
                "paymentStatus":"pending", "payment_status":"pending"}),
    ] {
        enqueue_order_creation_fiscal(&conn, "gift-create-original", &original).unwrap();
        enqueue_order_creation_fiscal(&conn, "gift-create-original", &original).unwrap();
    }
    let retained: (String, String, i64) = conn.query_row(
            "SELECT payment_status, sync_status, total_amount_cents FROM orders WHERE id = 'gift-create-original'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
    assert_eq!(retained, ("pending".into(), "pending".into(), 1000));
    let rows: (i64, i64, i64, i64) = conn.query_row(
            "SELECT
                 (SELECT COUNT(*) FROM parity_sync_queue WHERE module_type = 'fiscal'),
                 (SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'gift-original-order-sync' AND status = 'pending'),
                 (SELECT COUNT(*) FROM order_payments),
                 (SELECT COUNT(*) FROM fiscal_sequence_counters)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
    assert_eq!(rows, (0, 1, 0, 0));
    assert!(crate::fiscal::admission_owed::list_owed(&conn, 25)
        .unwrap()
        .is_empty());
}

#[test]
fn gift_create_fiscal_handoff_keeps_ordinary_and_noncanonical_enqueue_behavior() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (index, payload) in [
            serde_json::json!({"paymentMethod":"cash", "paymentStatus":"pending"}),
            serde_json::json!({"paymentMethod":"card", "paymentStatus":"pending"}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"completed"}),
            serde_json::json!({"paymentMethod":"gift_card"}),
            serde_json::json!({"paymentMethod":"gift_card", "payment_method":"cash", "paymentStatus":"pending"}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending", "payment_status":"completed"}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending", "initialPayment":null}),
            serde_json::json!({"paymentMethod":"gift_card", "paymentStatus":"pending", "initial_payment":{}}),
        ].into_iter().enumerate() {
            let order_id = format!("ordinary-create-control-{index}");
            conn.execute(
                "INSERT INTO orders (
                     id, organization_id, branch_id, items, total_amount, total_amount_cents,
                     status, payment_status, sync_status, created_at, updated_at, currency
                 ) VALUES (?1, 'org-gift-control', 'branch-gift-control', '[]', 10.0, 1000,
                     'pending', 'pending', 'pending', datetime('now'), datetime('now'), 'EUR')",
                [&order_id],
            ).unwrap();
            enqueue_order_creation_fiscal(&conn, &order_id, &payload).unwrap();
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE module_type = 'fiscal' AND record_id = ?1",
                [&order_id], |row| row.get(0),
            ).unwrap();
            assert_eq!(count, 1, "ordinary fiscal handoff remains for control {index}");
            assert!(crate::fiscal::admission_owed::list_owed(&conn, 25).unwrap().is_empty());
        }
}

#[test]
fn delivery_driver_assignment_resolves_and_requeues_pending_tip_recipient() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, order_type, total_amount, total_amount_cents,
                 tip_amount, tip_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-driver-tip', 'remote-order-driver-tip', '[]', 'delivery',
                 12.0, 1200, 2.0, 200, 'pending', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert delivery order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents,
                 tip_amount, tip_amount_cents, tip_recipient_role,
                 status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-driver-tip', 'order-driver-tip', 'cash', 12.0, 1200,
                 2.0, 200, 'driver',
                 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert pending driver tip payment");

    let updated = resolve_delivery_tip_recipients_for_assignment(
        &conn,
        "order-driver-tip",
        "driver-1",
        "driver-shift-1",
        "2026-07-23T10:00:00Z",
    )
    .expect("resolve driver tip");
    assert_eq!(updated, 1);

    let (staff_id, shift_id, sync_status, sync_state): (
        Option<String>,
        Option<String>,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT tip_recipient_staff_id, tip_recipient_staff_shift_id,
                        sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'payment-driver-tip'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("load assigned driver tip payment");
    assert_eq!(staff_id.as_deref(), Some("driver-1"));
    assert_eq!(shift_id.as_deref(), Some("driver-shift-1"));
    assert_eq!(sync_status, "pending");
    assert_eq!(sync_state, "pending");

    let queue_data: String = conn
        .query_row(
            "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = 'payment-driver-tip'",
            [],
            |row| row.get(0),
        )
        .expect("load rebuilt payment sync payload");
    let queue_payload: serde_json::Value =
        serde_json::from_str(&queue_data).expect("parse rebuilt payment sync payload");
    assert_eq!(
        queue_payload
            .get("tipRecipientStaffId")
            .and_then(serde_json::Value::as_str),
        Some("driver-1")
    );
    assert_eq!(
        queue_payload
            .get("tipRecipientStaffShiftId")
            .and_then(serde_json::Value::as_str),
        Some("driver-shift-1")
    );

    let reassigned = resolve_delivery_tip_recipients_for_assignment(
        &conn,
        "order-driver-tip",
        "driver-2",
        "driver-shift-2",
        "2026-07-23T10:15:00Z",
    )
    .expect("reassign driver tip");
    assert_eq!(reassigned, 1);

    let (reassigned_staff_id, reassigned_shift_id): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT tip_recipient_staff_id, tip_recipient_staff_shift_id
                 FROM order_payments
                 WHERE id = 'payment-driver-tip'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("load reassigned driver tip payment");
    assert_eq!(reassigned_staff_id.as_deref(), Some("driver-2"));
    assert_eq!(reassigned_shift_id.as_deref(), Some("driver-shift-2"));

    let reassigned_queue_data: String = conn
        .query_row(
            "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = 'payment-driver-tip'",
            [],
            |row| row.get(0),
        )
        .expect("load requeued reassigned driver tip");
    let reassigned_queue_payload: serde_json::Value =
        serde_json::from_str(&reassigned_queue_data).expect("parse requeued reassigned driver tip");
    assert_eq!(
        reassigned_queue_payload
            .get("tipRecipientStaffId")
            .and_then(serde_json::Value::as_str),
        Some("driver-2")
    );
    assert_eq!(
        reassigned_queue_payload
            .get("tipRecipientStaffShiftId")
            .and_then(serde_json::Value::as_str),
        Some("driver-shift-2")
    );
}

fn insert_order_with_financials(
    db: &db::DbState,
    order_id: &str,
    items_json: &str,
    subtotal: f64,
    total_amount: f64,
    payment_status: &str,
) {
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate cents siblings via Cents::round_half_even.
    let subtotal_cents = Cents::round_half_even(subtotal).as_i64();
    let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
    conn.execute(
            "INSERT INTO orders (
                 id, items, subtotal, subtotal_cents, total_amount, total_amount_cents, status, payment_status,
                 sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, 'completed', ?7, 'pending', datetime('now'), datetime('now')
             )",
            params![order_id, items_json, subtotal, subtotal_cents, total_amount, total_amount_cents, payment_status],
        )
        .unwrap();
}

fn insert_payment_adjustment_refund(
    conn: &Connection,
    adjustment_id: &str,
    payment_id: &str,
    order_id: &str,
    amount: f64,
) {
    // W4e Step 0: dual-populate amount + amount_cents.
    let amount_cents = Cents::round_half_even(amount).as_i64();
    // An edit settlement refund (Ω12): it lowers the label as well as the
    // money, unlike a customer return.
    conn.execute(
        "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, amount_cents,
                 reason, staff_id, sync_state, adjustment_context, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, 'refund', ?4, ?5,
                 'edit settlement test', NULL, 'pending', 'edit_settlement',
                 datetime('now'), datetime('now')
             )",
        params![adjustment_id, payment_id, order_id, amount, amount_cents],
    )
    .unwrap();
}

fn insert_pickup_order_for_conversion(db: &db::DbState, order_id: &str) {
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (15.0 → 1500).
    conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, subtotal, subtotal_cents, total_amount, total_amount_cents, status, order_type,
                 sync_status, created_at, updated_at
             ) VALUES (
                 ?1, '00001', '[]', 15.0, 1500, 15.0, 1500, 'pending', 'pickup',
                 'synced', datetime('now'), datetime('now')
             )",
            params![order_id],
        )
        .unwrap();
}

#[test]
fn local_transition_validation_allows_completed_to_cancelled() {
    let db = test_db();
    insert_order(&db, "order-completed", "completed");
    let conn = db.conn.lock().unwrap();
    let previous = ensure_order_status_transition_allowed(&conn, "order-completed", "cancelled")
        .expect("completed history supports returned-order cancellation");
    assert_eq!(previous, "completed");
    assert!(!can_transition_locally("completed", "ready"));
    assert!(!can_transition_locally("refunded", "cancelled"));
}

#[test]
fn local_transition_validation_allows_delivered_to_cancelled() {
    let db = test_db();
    insert_order(&db, "order-delivered", "delivered");
    let conn = db.conn.lock().unwrap();

    let previous_status =
        ensure_order_status_transition_allowed(&conn, "order-delivered", "cancelled")
            .expect("delivered -> cancelled should be allowed for returned delivery corrections");
    assert_eq!(previous_status, "delivered");
}

#[test]
fn local_transition_validation_allows_same_status_and_aliases() {
    let db = test_db();
    insert_order(&db, "order-same", "confirmed");
    insert_order(&db, "order-alias", "canceled");
    let conn = db.conn.lock().unwrap();

    let same = ensure_order_status_transition_allowed(&conn, "order-same", "confirmed")
        .expect("same status should be idempotent");
    assert_eq!(same, "confirmed");

    let alias = ensure_order_status_transition_allowed(&conn, "order-alias", "pending")
        .expect("cancelled alias should normalize");
    assert_eq!(alias, "cancelled");
    assert!(can_transition_locally("approved", "ready"));
}

#[test]
fn pending_room_charge_cannot_bypass_online_approval_through_generic_status() {
    let db = test_db();
    insert_order(&db, "room-pending", "pending");
    let conn = db.conn.lock().unwrap();
    conn.execute("UPDATE orders SET ghost_metadata = '{\"kiosk\":{\"paymentMethod\":\"room_charge\"}}' WHERE id = 'room-pending'", []).unwrap();
    let error =
        ensure_order_status_transition_allowed(&conn, "room-pending", "confirmed").unwrap_err();
    assert!(error.starts_with("ROOM_CHARGE_UNAVAILABLE"));
    assert_eq!(
        load_canonical_order_status(&conn, "room-pending").unwrap(),
        "pending"
    );
    assert!(ensure_order_status_transition_with_room_confirmation(
        &conn,
        "room-pending",
        "confirmed",
        true
    )
    .is_ok());
    assert!(ensure_order_status_transition_allowed(&conn, "room-pending", "cancelled").is_ok());
}

#[test]
fn completion_guard_detects_order_without_persisted_payment() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (13.7 → 1370).
        conn.execute(
                "INSERT INTO orders (
                     id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                     sync_status, created_at, updated_at
                 ) VALUES (
                     'order-unpaid-final', 'ORD-guard-1', '[]', 13.7, 1370, 'pending', 'pending',
                     'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .unwrap();
    }

    let conn = db.conn.lock().unwrap();
    let blockers =
        crate::payment_integrity::load_order_payment_blockers(&conn, "order-unpaid-final")
            .expect("blockers should load");

    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0].order_number, "ORD-guard-1");
    assert_eq!(blockers[0].reason_code, "no_persisted_payment");

    let response = crate::payment_integrity::build_unsettled_payment_blocker_response(
        "Cannot mark order as completed",
        &blockers,
    );
    assert_eq!(response["success"], false);
    assert_eq!(response["errorCode"], "UNSETTLED_PAYMENT_BLOCKER");
}

#[test]
fn force_retry_inserts_parity_fallback_when_no_actionable_rows_exist() {
    let db = test_db();
    insert_order(&db, "order-history", "completed");

    let result = force_order_sync_retry_inner(&db, "order-history").expect("force retry");
    assert_eq!(
        result,
        ForceOrderSyncRetryResult {
            updated: 0,
            inserted_fallback: true,
            blocked_by_invalid_transition: false,
        }
    );

    let conn = db.conn.lock().unwrap();
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT status, data
                 FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = 'order-history'
                 ORDER BY created_at DESC",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .filter_map(|row| row.ok())
        .collect();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "pending");
    assert!(rows[0].1.contains("\"orderId\":\"order-history\""));
}

#[test]
fn force_retry_does_not_insert_fallback_for_invalid_transition_blocker() {
    let db = test_db();
    insert_order(&db, "order-blocked", "cancelled");
    {
        let conn = db.conn.lock().unwrap();
        crate::sync_queue::enqueue_payload_item(
            &conn,
            "orders",
            "order-blocked",
            "UPDATE",
            &serde_json::json!({
                "orderId": "order-blocked",
                "status": "cancelled",
            }),
            Some(0),
            Some("orders"),
            Some("server-wins"),
            Some(1),
        )
        .unwrap();
        conn.execute(
            "UPDATE parity_sync_queue
                 SET status = 'failed',
                     attempts = 3,
                     error_message = 'Permanent status update failure: Invalid status transition'
                 WHERE table_name = 'orders'
                   AND record_id = 'order-blocked'",
            [],
        )
        .unwrap();
    }

    let result = force_order_sync_retry_inner(&db, "order-blocked").expect("force retry");
    assert_eq!(
        result,
        ForceOrderSyncRetryResult {
            updated: 0,
            inserted_fallback: false,
            blocked_by_invalid_transition: true,
        }
    );

    let conn = db.conn.lock().unwrap();
    let queue_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = 'order-blocked'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let failed_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-blocked'
                   AND status = 'failed'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(queue_count, 1);
    assert_eq!(failed_count, 1);
}

#[test]
fn enqueue_or_refresh_driver_earning_sync_row_replaces_stale_unsynced_rows() {
    for stale_status in ["pending", "failed", "conflict"] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        crate::sync_queue::enqueue_payload_item(
            &conn,
            "driver_earnings",
            "earning-1",
            "INSERT",
            &serde_json::json!({ "order_id": "order-old" }),
            Some(1),
            Some("financial"),
            Some("manual"),
            Some(1),
        )
        .unwrap();
        conn.execute(
            "UPDATE parity_sync_queue
                 SET status = ?1,
                     attempts = 3,
                     error_message = 'Parent shift not yet synced'
                 WHERE table_name = 'driver_earnings'
                   AND record_id = 'earning-1'",
            rusqlite::params![stale_status],
        )
        .unwrap();

        let payload = serde_json::json!({
            "id": "earning-1",
            "driver_id": "driver-1",
            "staff_shift_id": "shift-new",
            "order_id": "order-new"
        });

        order_ownership::enqueue_or_refresh_driver_earning_sync_row(&conn, "earning-1", &payload)
            .expect("refresh driver earning queue row");

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                     WHERE table_name = 'driver_earnings'
                       AND record_id = 'earning-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        let (status, retry_count, last_error, payload_text): (String, i64, Option<String>, String) =
            conn.query_row(
                "SELECT status, attempts, error_message, data
                     FROM parity_sync_queue
                     WHERE table_name = 'driver_earnings'
                       AND record_id = 'earning-1'
                     LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert_eq!(status, "pending");
        assert_eq!(retry_count, 0);
        assert_eq!(last_error, None);
        assert!(payload_text.contains("\"order_id\":\"order-new\""));
        assert!(payload_text.contains("\"staff_shift_id\":\"shift-new\""));
    }
}

#[test]
fn derive_next_order_totals_preserves_non_item_offsets() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-edit-offsets",
        r#"[{"name":"Crepe","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
        10.0,
        12.5,
        "paid",
    );

    let conn = db.conn.lock().unwrap();
    let (next_total, next_subtotal) = derive_next_order_totals(
        &conn,
        "order-edit-offsets",
        &[serde_json::json!({
            "name": "Crepe",
            "quantity": 1,
            "unit_price": 8.0,
            "total_price": 8.0
        })],
    )
    .expect("next totals");

    assert!((next_total - 10.5).abs() < 0.001);
    assert!((next_subtotal - 8.0).abs() < 0.001);
}

#[test]
fn resolve_edit_settlement_totals_honors_financial_payload() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-delivery-reprice",
        r#"[{"name":"Crepe","quantity":1,"unit_price":12.8,"total_price":12.8}]"#,
        12.0,
        12.0,
        "paid",
    );

    let payload = OrderEditSettlementPayload {
        client_event_id: None,
        expected_version: None,
        expected_local_version: None,
        order_id: "order-delivery-reprice".to_string(),
        items: vec![serde_json::json!({
            "name": "Crepe",
            "quantity": 1,
            "unit_price": 12.8,
            "total_price": 12.8
        })],
        order_notes: None,
        order_updates: None,
        financials: Some(EditSettlementFinancialsPayload {
            total_amount: Some(12.8),
            subtotal: Some(12.8),
            tax_amount: Some(0.0),
            delivery_fee: Some(0.0),
            ..Default::default()
        }),
    };

    let conn = db.conn.lock().unwrap();
    let (derived_total, _) =
        derive_next_order_totals(&conn, "order-delivery-reprice", &payload.items)
            .expect("derived totals");
    let (next_total, next_subtotal) =
        resolve_edit_settlement_totals(&conn, "order-delivery-reprice", &payload)
            .expect("resolved totals");

    assert!((derived_total - 12.0).abs() < 0.001);
    assert!((next_total - 12.8).abs() < 0.001);
    assert!((next_subtotal - 12.8).abs() < 0.001);
}

#[test]
fn refresh_order_payment_snapshot_marks_edit_increase_as_partial() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-edit-partial",
        r#"[{"name":"Toast","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
        10.0,
        10.0,
        "paid",
    );

    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (10.0 → 1000).
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-edit-partial', 'order-edit-partial', 'cash', 10.0, 1000, 'completed',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    // W4e Step 0: dual-populate (12.0 → 1200).
    conn.execute(
        "UPDATE orders
             SET total_amount = 12.0,
                 total_amount_cents = 1200,
                 subtotal = 12.0,
                 subtotal_cents = 1200,
                 updated_at = datetime('now')
             WHERE id = 'order-edit-partial'",
        [],
    )
    .unwrap();

    let (payment_status, payment_method, total_paid) =
        refresh_order_payment_snapshot(&conn, "order-edit-partial", "2026-03-20T12:00:00Z")
            .expect("refresh payment snapshot");

    assert_eq!(payment_status, "partially_paid");
    // W6: with one completed cash row, derive_payment_method returns
    // "cash" (not "split"). The old `has_item_assignments` / sticky
    // stored-column logic that wrote "split" for partial states is
    // gone; partial-vs-paid now lives purely in `payment_status`.
    assert_eq!(payment_method, "cash");
    assert!((total_paid - 10.0).abs() < 0.001);
}

#[test]
fn payment_principal_tip_edit_preview_and_snapshot_do_not_invent_missing_money() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "tip-edit",
        r#"[{"name":"Coffee","quantity":1,"unit_price":12,"total_price":12}]"#,
        12.0,
        12.0,
        "paid",
    );
    let conn = db.conn.lock().unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,created_at,updated_at) VALUES ('tip-edit-payment','tip-edit','cash',14,1400,8,800,'completed','now','now')",[]).unwrap();
    let coverage = capture_proven_payment_coverage(&conn, "tip-edit").unwrap();
    assert_eq!(
        coverage.missing_cents, 0,
        "Known receipt tips must not manufacture missing historical money"
    );
    let payload = OrderEditSettlementPayload {
        client_event_id: None,
        expected_version: None,
        expected_local_version: None,
        order_id: "tip-edit".into(),
        items: vec![
            serde_json::json!({"name":"Coffee","quantity":1,"unit_price":12,"total_price":12}),
        ],
        order_notes: None,
        order_updates: None,
        financials: None,
    };
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["paidTotal"], 6.0);
    // Fix 7: an unchanged total causes no difference; the partly covered
    // principal stays open for the ordinary payment flow.
    assert_eq!(preview["requiredAction"], "none");
    let snapshot =
        refresh_order_payment_snapshot_with_coverage(&conn, "tip-edit", "now", &coverage).unwrap();
    assert_eq!(snapshot.status, "partially_paid");
    assert_eq!(snapshot.ledger_paid, 6.0);
    assert_eq!(
        payments::load_net_paid_for_order(&conn, "tip-edit").unwrap(),
        14.0
    );
}

/// Tip-inclusive coverage (06/10/2026): a desktop checkout's 2.00 tip is
/// inside its 22.00 total and on its 22.00 receipt. Editing the paid order
/// without changing its money asked to collect the tip again (1.4.122).
#[test]
fn tip_inside_total_edit_preview_asks_for_nothing() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "tip-inside-edit",
        r#"[{"name":"Coffee","quantity":1,"unit_price":20,"total_price":20}]"#,
        20.0,
        22.0,
        "paid",
    );
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders SET tip_amount=2,tip_amount_cents=200 WHERE id='tip-inside-edit'",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,created_at,updated_at) VALUES ('tip-inside-edit-payment','tip-inside-edit','cash',22,2200,2,200,'completed','now','now')",[]).unwrap();
    let payload = OrderEditSettlementPayload {
        client_event_id: None,
        expected_version: None,
        expected_local_version: None,
        order_id: "tip-inside-edit".into(),
        items: vec![
            serde_json::json!({"name":"Coffee","quantity":1,"unit_price":20,"total_price":20}),
        ],
        order_notes: None,
        order_updates: None,
        financials: None,
    };
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["nextTotal"], 22.0);
    assert_eq!(preview["paidTotal"], 22.0);
    assert_eq!(preview["ledgerPaidTotal"], 22.0);
    assert_eq!(preview["requiredAction"], "none");
    let coverage = capture_proven_payment_coverage(&conn, "tip-inside-edit").unwrap();
    let snapshot =
        refresh_order_payment_snapshot_with_coverage(&conn, "tip-inside-edit", "now", &coverage)
            .unwrap();
    assert_eq!(snapshot.status, "paid");
}

#[test]
fn determine_edit_settlement_required_action_selects_collect_refund_and_none() {
    assert_eq!(
        determine_edit_settlement_required_action(5.0, 6.9),
        "collect"
    );
    assert_eq!(
        determine_edit_settlement_required_action(7.4, 6.9),
        "refund"
    );
    assert_eq!(determine_edit_settlement_required_action(6.9, 6.9), "none");
}

#[test]
fn determine_edit_settlement_required_action_unpaid_orders_never_settle() {
    // Unpaid/pending order (no payment applied): a no-op edit keeps the same
    // total and a real edit changes it — neither may force collect/refund.
    // This is the live #00014 defect: a no-op edit on an €18.50 unpaid pickup
    // order opened an Extra Payment prompt for the full amount.
    assert_eq!(determine_edit_settlement_required_action(0.0, 18.5), "none");
    assert_eq!(determine_edit_settlement_required_action(0.0, 0.0), "none");
    assert_eq!(determine_edit_settlement_required_action(0.0, 25.0), "none");
    // Boundary: a residual cent of paid total is still treated as unpaid.
    assert_eq!(
        determine_edit_settlement_required_action(0.01, 18.5),
        "none"
    );
    // Partially paid still collects the remaining delta as before.
    assert_eq!(
        determine_edit_settlement_required_action(5.0, 18.5),
        "collect"
    );
}

#[test]
fn a_tip_is_not_an_overpayment_after_an_edit() {
    let db = test_db();
    insert_order_with_financials(&db, "tipped", "[]", 10.0, 10.0, "paid");
    let conn = db.conn.lock().unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,status,sync_status,sync_state,created_at,updated_at)
        VALUES ('tip','tipped','cash',11,1100,1,100,'completed','pending','pending',datetime('now'),datetime('now'))",[]).unwrap();
    assert!(resolve_stale_unsynced_overpay_payments_for_order(
        &conn,
        "tipped",
        "2026-03-28T10:00:00Z"
    )
    .unwrap()
    .is_empty());
}

#[test]
fn resolve_stale_unsynced_overpay_payments_for_order_reviews_unsynced_payment_after_total_drop() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-edit-stale",
        r#"[{"name":"Toast","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
        10.0,
        10.0,
        "partially_paid",
    );

    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (7.4 → 740).
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-edit-stale', 'order-edit-stale', 'cash', 7.4, 740, 'completed',
                 'failed', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-edit-stale', 'payments', 'payment-edit-stale', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-edit-stale-compat', 'order_payments', 'payment-edit-stale', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();

    update_order_items_in_connection(
        &conn,
        "order-edit-stale",
        &[serde_json::json!({
            "name": "Toast",
            "quantity": 1,
            "unit_price": 6.9,
            "total_price": 6.9
        })],
        None,
        6.9,
        6.9,
        "2026-03-28T10:00:00Z",
    )
    .unwrap();

    let resolved_ids = resolve_stale_unsynced_overpay_payments_for_order(
        &conn,
        "order-edit-stale",
        "2026-03-28T10:00:00Z",
    )
    .expect("resolve stale payment rows");
    assert_eq!(resolved_ids, vec!["payment-edit-stale".to_string()]);

    let (status, sync_status, sync_state): (String, String, String) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'payment-edit-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "duplicate_review");
    assert_eq!(sync_status, "synced");
    assert_eq!(sync_state, "applied");

    let remaining_queue_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE record_id = 'payment-edit-stale'
                   AND table_name IN ('payments', 'order_payments')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_queue_rows, 0);

    let (payment_status, payment_method, total_paid) =
        refresh_order_payment_snapshot(&conn, "order-edit-stale", "2026-03-28T10:00:00Z")
            .expect("refresh payment snapshot after stale cleanup");
    assert_eq!(payment_status, "pending");
    assert_eq!(payment_method, "pending");
    assert!(total_paid.abs() < 0.001);
}

#[test]
fn edit_settlement_refund_action_skips_overpayment_review() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-edit-refund-pending-payment",
        r#"[
                {"name":"Gianniotiki","quantity":2,"unit_price":6.9,"total_price":13.8},
                {"name":"Crepe","quantity":1,"unit_price":5.9,"total_price":5.9},
                {"name":"Crepe","quantity":1,"unit_price":5.6,"total_price":5.6}
            ]"#,
        25.3,
        25.3,
        "paid",
    );

    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (
                 'payment-edit-refund-pending', 'order-edit-refund-pending-payment',
                 'cash', 25.3, 2530, 'completed', 'pending', 'pending',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();

    update_order_items_in_connection(
        &conn,
        "order-edit-refund-pending-payment",
        &[
            serde_json::json!({
                "name": "Gianniotiki",
                "quantity": 1,
                "unit_price": 6.9,
                "total_price": 6.9
            }),
            serde_json::json!({
                "name": "Baguette",
                "quantity": 1,
                "unit_price": 5.9,
                "total_price": 5.9
            }),
            serde_json::json!({
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 5.9,
                "total_price": 5.9
            }),
            serde_json::json!({
                "name": "Crepe",
                "quantity": 1,
                "unit_price": 5.6,
                "total_price": 5.6
            }),
        ],
        None,
        24.3,
        24.3,
        "2026-05-19T00:27:00Z",
    )
    .unwrap();

    let action = EditSettlementActionPayload::Refund {
        refunds: vec![EditSettlementRefundPayload {
            payment_id: "payment-edit-refund-pending".to_string(),
            amount: 1.0,
            reason: "Edit settlement refund".to_string(),
            refund_method: Some("cash".to_string()),
            cash_handler: Some("cashier_drawer".to_string()),
            staff_id: None,
            staff_shift_id: None,
        }],
    };
    let stale_payment_ids = if should_resolve_stale_overpay_payments_before_edit_action(&action) {
        resolve_stale_unsynced_overpay_payments_for_order(
            &conn,
            "order-edit-refund-pending-payment",
            "2026-05-19T00:27:00Z",
        )
        .unwrap()
    } else {
        Vec::new()
    };

    assert!(
        stale_payment_ids.is_empty(),
        "refund settlement must preserve the parent payment so the refund can attach to it"
    );
    let status: String = conn
        .query_row(
            "SELECT status FROM order_payments WHERE id = 'payment-edit-refund-pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "completed");

    let paid_total = load_net_paid_for_order(&conn, "order-edit-refund-pending-payment").unwrap();
    assert!((paid_total - 25.3).abs() < 0.001);
}

#[test]
fn load_net_paid_for_order_subtracts_prior_refunds() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-net-paid",
        r#"[{"name":"Crepe","quantity":1,"unit_price":12.8,"total_price":12.8}]"#,
        12.8,
        12.8,
        "paid",
    );

    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (12.8 → 1280).
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-net-paid', 'order-net-paid', 'card', 12.8, 1280, 'completed',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    insert_payment_adjustment_refund(
        &conn,
        "adjustment-net-paid",
        "payment-net-paid",
        "order-net-paid",
        10.9,
    );

    let completed_payments =
        list_completed_payments_for_edit(&conn, "order-net-paid").expect("completed payments");
    assert_eq!(completed_payments.len(), 1);
    let remaining_refundable = completed_payments[0]
        .get("remainingRefundable")
        .and_then(serde_json::Value::as_f64)
        .expect("remaining refundable");
    assert!((remaining_refundable - 1.9).abs() < 0.001);

    let net_paid = load_net_paid_for_order(&conn, "order-net-paid").expect("net paid");
    assert!((net_paid - 1.9).abs() < 0.001);
}

// Same-method edit deltas must keep presenting as that method; only
// mixed-method rows collapse to "split". The test below covers the
// genuine cash+card case.

#[test]
fn refresh_order_payment_snapshot_flags_split_when_methods_actually_differ() {
    // Complementary test: if the two completed payments use different
    // methods (e.g. €10 cash + €2 card), the card SHOULD render the
    // split presentation. This keeps the genuine split flow intact.
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-delta-mixed",
        r#"[{"name":"Crepe","quantity":1,"unit_price":12.0,"total_price":12.0}]"#,
        12.0,
        12.0,
        "paid",
    );

    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (10.0 → 1000, 2.0 → 200).
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-mixed-1', 'order-delta-mixed', 'cash', 10.0, 1000, 'completed',
                 datetime('now', '-1 minute'), datetime('now', '-1 minute')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-mixed-2', 'order-delta-mixed', 'card', 2.0, 200, 'completed',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();

    let (payment_status, payment_method, _total_paid) =
        refresh_order_payment_snapshot(&conn, "order-delta-mixed", "2026-04-22T14:30:00Z")
            .expect("refresh payment snapshot");

    assert_eq!(payment_status, "paid");
    assert_eq!(
        payment_method, "split",
        "mixed methods must still render as split"
    );
}

#[test]
fn refresh_order_payment_snapshot_uses_net_paid_after_prior_refunds() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-edit-refunded",
        r#"[{"name":"Crepe","quantity":1,"unit_price":4.7,"total_price":4.7}]"#,
        4.7,
        4.7,
        "paid",
    );

    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (12.8 → 1280).
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, created_at, updated_at
             ) VALUES (
                 'payment-edit-refunded', 'order-edit-refunded', 'card', 12.8, 1280, 'completed',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    insert_payment_adjustment_refund(
        &conn,
        "adjustment-edit-refunded",
        "payment-edit-refunded",
        "order-edit-refunded",
        10.9,
    );

    let (payment_status, payment_method, total_paid) =
        refresh_order_payment_snapshot(&conn, "order-edit-refunded", "2026-03-24T16:55:00Z")
            .expect("refresh payment snapshot");

    assert_eq!(payment_status, "partially_paid");
    // W6: one completed card row + refund adjustment → derive
    // returns "card" (the sole method actually on file). The
    // partial state is signaled by `payment_status`, not by the
    // method label.
    assert_eq!(payment_method, "card");
    assert!((total_paid - 1.9).abs() < 0.001);
}

#[test]
fn order_update_financials_flow_reviews_stale_unsynced_payment_after_total_drop() {
    let db = test_db();
    insert_order_with_financials(
        &db,
        "order-financial-drop",
        r#"[{"name":"Toast","quantity":1,"unit_price":10.0,"total_price":10.0}]"#,
        10.0,
        10.0,
        "partially_paid",
    );

    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (7.4 → 740).
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-financial-drop', 'order-financial-drop', 'cash', 7.4, 740, 'completed',
                 'failed', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-financial-drop', 'payments', 'payment-financial-drop', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-payment-financial-drop-compat', 'order_payments', 'payment-financial-drop', 'INSERT', '{}', 'org-test',
                 datetime('now'), 5, 1000, 1, 'financial',
                 'manual', 1, 'failed', 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();

    let now = "2026-04-16T09:39:05Z";
    // W4e Step 0: dual-populate the financial-drop UPDATE — the seed
    // wrote total_amount_cents=1000 (from 10.0); after this UPDATE
    // production reads must see 690 (from 6.9), so we also write
    // total_amount_cents=690 here. Without this, production's
    // COALESCE-with-real shim prefers the stale 1000 and the
    // overpay-stale detector fails to flag the 7.4 payment.
    conn.execute(
        "UPDATE orders
             SET total_amount = 6.9,
                 total_amount_cents = 690,
                 subtotal = 6.9,
                 subtotal_cents = 690,
                 discount_amount = 0,
                 discount_amount_cents = 0,
                 discount_percentage = 0,
                 tax_amount = 0,
                 tax_amount_cents = 0,
                 delivery_fee = 0,
                 delivery_fee_cents = 0,
                 tip_amount = 0,
                 tip_amount_cents = 0,
                 sync_status = 'pending',
                 updated_at = ?2
             WHERE id = ?1",
        rusqlite::params!["order-financial-drop", now],
    )
    .unwrap();

    let stale_payment_ids =
        resolve_stale_unsynced_overpay_payments_for_order(&conn, "order-financial-drop", now)
            .expect("review stale payment during financial update");
    let (payment_status, payment_method, paid_total) =
        refresh_order_payment_snapshot(&conn, "order-financial-drop", now)
            .expect("refresh payment snapshot");
    enqueue_order_sync_payload(
        &conn,
        "order-financial-drop",
        &serde_json::json!({
            "orderId": "order-financial-drop",
            "totalAmount": 6.9,
            "subtotal": 6.9,
            "discountAmount": 0.0,
            "discountPercentage": 0.0,
            "taxAmount": 0.0,
            "deliveryFee": 0.0,
            "tipAmount": 0.0,
            "paymentStatus": payment_status,
            "paymentMethod": payment_method,
        }),
    )
    .expect("enqueue order financial sync");

    assert_eq!(
        stale_payment_ids,
        vec!["payment-financial-drop".to_string()]
    );
    assert_eq!(payment_status, "pending");
    assert_eq!(payment_method, "pending");
    assert!(paid_total.abs() < 0.001);

    let (payment_row_status, payment_row_sync_status, payment_row_sync_state): (
        String,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'payment-financial-drop'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_row_status, "duplicate_review");
    assert_eq!(payment_row_sync_status, "synced");
    assert_eq!(payment_row_sync_state, "applied");
}

#[test]
fn converting_a_pickup_to_delivery_adds_the_13_percent_delivery_line_to_its_vat() {
    let db = test_db();
    insert_pickup_order_for_conversion(&db, "order-convert-vat");
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET items = ?1, tax_amount = 2.9, tax_amount_cents = 290
                 WHERE id = 'order-convert-vat'",
            params![serde_json::json!([
                {"name": "Crepe", "quantity": 1, "unit_price": 15.0, "total_price": 15.0}
            ])
            .to_string()],
        )
        .unwrap();
    }
    convert_pickup_order_to_delivery_inner(
        &db,
        PickupToDeliveryConversionPayload {
            order_id: "order-convert-vat".into(),
            customer_id: None,
            customer_name: "Alice".into(),
            customer_phone: "123456".into(),
            customer_email: None,
            delivery_address: "Main St 42".into(),
            delivery_address_id: None,
            delivery_city: None,
            delivery_postal_code: None,
            delivery_floor: None,
            delivery_notes: None,
            name_on_ringer: None,
            delivery_latitude: None,
            delivery_longitude: None,
            delivery_address_fingerprint: None,
            delivery_zone_id: None,
            delivery_fee: 4.0,
            total_amount: 19.0,
        },
    )
    .expect("convert pickup order to delivery");
    let conn = db.conn.lock().unwrap();
    let (tax, cents, total): (f64, i64, f64) = conn
            .query_row(
                "SELECT tax_amount, tax_amount_cents, total_amount FROM orders WHERE id = 'order-convert-vat'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    // 15.00 at 24% (2.90) and the 4.00 fee at 13% (0.46); the total is
    // what the cashier converted to.
    assert_eq!((tax, cents, total), (3.36, 336, 19.0));
}

#[test]
fn convert_pickup_order_to_delivery_updates_order_and_enqueues_single_sync_row() {
    let db = test_db();
    insert_pickup_order_for_conversion(&db, "order-convert");

    let (order_id, order_json) = convert_pickup_order_to_delivery_inner(
        &db,
        PickupToDeliveryConversionPayload {
            order_id: "order-convert".into(),
            customer_id: Some("customer-1".into()),
            customer_name: "Alice".into(),
            customer_phone: "123456".into(),
            customer_email: Some("alice@example.com".into()),
            delivery_address: "Main St 42".into(),
            delivery_address_id: None,
            delivery_city: Some("Athens".into()),
            delivery_postal_code: Some("10558".into()),
            delivery_floor: Some("3".into()),
            delivery_notes: Some("Side door".into()),
            name_on_ringer: Some("Alice".into()),
            delivery_latitude: None,
            delivery_longitude: None,
            delivery_address_fingerprint: None,
            delivery_zone_id: None,
            delivery_fee: 4.0,
            total_amount: 19.0,
        },
    )
    .expect("convert pickup order to delivery");

    assert_eq!(order_id, "order-convert");
    assert_eq!(
        order_json.get("orderType").and_then(|value| value.as_str()),
        Some("delivery")
    );
    assert_eq!(
        order_json
            .get("customerId")
            .and_then(|value| value.as_str()),
        Some("customer-1")
    );
    assert_eq!(
        order_json
            .get("deliveryAddress")
            .and_then(|value| value.as_str()),
        Some("Main St 42")
    );
    assert_eq!(
        order_json
            .get("deliveryCity")
            .and_then(|value| value.as_str()),
        Some("Athens")
    );
    assert_eq!(
        order_json
            .get("deliveryFloor")
            .and_then(|value| value.as_str()),
        Some("3")
    );

    let conn = db.conn.lock().unwrap();
    let (
        order_type,
        customer_id,
        delivery_address,
        delivery_city,
        delivery_floor,
        delivery_fee,
        total_amount,
        sync_status,
    ): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        f64,
        f64,
        String,
    ) = conn
        .query_row(
            "SELECT
                     order_type,
                     customer_id,
                     delivery_address,
                     delivery_city,
                     delivery_floor,
                     delivery_fee,
                     total_amount,
                     sync_status
                 FROM orders
                 WHERE id = 'order-convert'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .unwrap();

    assert_eq!(order_type, "delivery");
    assert_eq!(customer_id.as_deref(), Some("customer-1"));
    assert_eq!(delivery_address.as_deref(), Some("Main St 42"));
    assert_eq!(delivery_city.as_deref(), Some("Athens"));
    assert_eq!(delivery_floor.as_deref(), Some("3"));
    assert!((delivery_fee - 4.0).abs() < 0.001);
    assert!((total_amount - 19.0).abs() < 0.001);
    assert_eq!(sync_status, "pending");

    let (queue_count, payload_text): (i64, Option<String>) = conn
        .query_row(
            "SELECT COUNT(*), MIN(data)
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-convert'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();

    assert_eq!(queue_count, 1);
    let payload_text = payload_text.expect("queued parity payload");
    assert!(payload_text.contains("\"customerId\":\"customer-1\""));
    assert!(payload_text.contains("\"orderType\":\"delivery\""));
}

#[test]
fn invalid_pickup_to_delivery_payload_does_not_mutate_order() {
    let db = test_db();
    insert_pickup_order_for_conversion(&db, "order-unchanged");

    let err = parse_pickup_to_delivery_conversion_payload(Some(serde_json::json!({
        "orderId": "order-unchanged",
        "customerName": "Alice",
        "customerPhone": "123456",
        "deliveryAddress": "Main St 42",
        "deliveryFee": -1,
        "totalAmount": 19.0
    })))
    .expect_err("negative delivery fee should be rejected");
    assert!(err.contains("Invalid deliveryFee"));

    let conn = db.conn.lock().unwrap();
    let (order_type, total_amount, queue_count): (String, f64, i64) = conn
            .query_row(
                "SELECT
                     order_type,
                     total_amount,
                     (SELECT COUNT(*) FROM sync_queue WHERE entity_type = 'order' AND entity_id = 'order-unchanged')
                 FROM orders
                 WHERE id = 'order-unchanged'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();

    assert_eq!(order_type, "pickup");
    assert!((total_amount - 15.0).abs() < 0.001);
    assert_eq!(queue_count, 0);
}

#[test]
fn immediate_cancellation_stays_queued_behind_a_return() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = precreate_status_db(None);
    let conn = db.conn.lock().unwrap();
    crate::sync_queue::enqueue_payload_item(
        &conn,
        "payment_adjustments",
        "adjustment",
        "INSERT",
        &serde_json::json!({"orderId":"status-after-edit","adjustmentType":"refund"}),
        Some(1),
        Some("financial"),
        Some("manual"),
        Some(1),
    )
    .unwrap();
    let body =
        build_order_status_patch_body("remote-status-after-edit", "cancelled", None, None, None);
    assert!(immediate_order_status_bodies(&conn, vec![body]).is_empty());
}
