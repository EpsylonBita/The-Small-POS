use super::*;

use crate::db;
use chrono::Local;
use rusqlite::{params, types::ValueRef, Connection};

/// POS audit Π8: the order-number date is the store's date; `None`
/// keeps the device's. The sequence does not depend on it.
#[test]
fn order_number_date_prefix_follows_the_store_zone() {
    let now = DateTime::parse_from_rfc3339("2026-10-13T12:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let auckland: chrono_tz::Tz = "Pacific/Auckland".parse().unwrap();
    let los_angeles: chrono_tz::Tz = "America/Los_Angeles".parse().unwrap();
    assert_eq!(order_number_date_prefix(now, Some(auckland)), "14102026");
    assert_eq!(order_number_date_prefix(now, Some(los_angeles)), "13102026");
    assert_eq!(
        order_number_date_prefix(now, None),
        now.with_timezone(&Local).format("%d%m%Y").to_string()
    );

    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "branch_id", "branch-zone").unwrap();
    db::set_setting(&conn, "terminal", "hotel_timezone", "Pacific/Auckland").unwrap();
    db::set_setting(&conn, "terminal", "hotel_timezone_branch_id", "branch-zone").unwrap();
    let before = order_number_date_prefix(Utc::now(), Some(auckland));
    let minted = next_order_number(&conn, "terminal-zone").unwrap();
    let after = order_number_date_prefix(Utc::now(), Some(auckland));
    assert!(
        [before, after]
            .iter()
            .any(|prefix| minted == format!("ORD-{prefix}-00001")),
        "{minted}"
    );
}

#[test]
fn legacy_loyalty_ended_refusal_requires_the_typed_server_code() {
    let ended = api::AdminFetchError::from_http_response_for_test(
        409,
        r#"{"success":false,"code":"LOYALTY_ORDER_ENDED"}"#,
    );
    assert!(loyalty_order_ended_error(&ended));
    let refused = api::AdminFetchError::from_http_response_for_test(
        409,
        r#"{"success":false,"code":"INSUFFICIENT_POINTS"}"#,
    );
    assert!(!loyalty_order_ended_error(&refused));
    assert!(!loyalty_order_ended_error(
        &api::AdminFetchError::statusless("LOYALTY_ORDER_ENDED")
    ));
}

/// Retail simulation (02/12/2026): the office's final «no points here»
/// retires a legacy queued loyalty row too, coded or in the sentence of an
/// office before the codes.
#[test]
fn legacy_loyalty_programme_refusal_retires_the_row() {
    for body in [
        r#"{"success":false,"code":"LOYALTY_PROGRAM_INACTIVE","error":"Loyalty program is not active for this organization"}"#,
        r#"{"success":false,"error":"Loyalty program is not active for this organization"}"#,
        r#"{"success":false,"code":"LOYALTY_NO_POINTS","error":"Purchase amount too small to earn points"}"#,
    ] {
        let refused = api::AdminFetchError::from_http_response_for_test(400, body);
        assert!(loyalty_order_ended_error(&refused), "{body}");
    }
    for (status, body) in [
        (400, r#"{"success":false,"error":"Customer not found"}"#),
        (
            500,
            r#"{"success":false,"code":"LOYALTY_PROGRAM_INACTIVE"}"#,
        ),
    ] {
        let other = api::AdminFetchError::from_http_response_for_test(status, body);
        assert!(!loyalty_order_ended_error(&other), "{status} {body}");
    }
}

fn payment_sync_metadata_fixture(data: &Value) -> Value {
    merge_recorded_payment_sync_metadata(
        data,
        serde_json::json!({
            "terminal_id": "recording-till",
            "local_payment_id": "original-local-receipt",
            "payment_origin": "manual",
            "tip_recipient_staff_id": null,
        }),
    )
}

#[test]
fn payment_sync_metadata_keeps_recorded_till_collector_instead_of_waiter() {
    let data = serde_json::json!({
        "staffId": "recorded-cashier", "staffShiftId": "recorded-till-shift",
        "collectedBy": "cashier_drawer", "order_staff_shift_id": "foreign-waiter-shift",
    });
    let metadata = payment_sync_metadata_fixture(&data);
    assert_eq!(metadata["staff_id"], "recorded-cashier");
    assert_eq!(metadata["staff_shift_id"], "recorded-till-shift");
    assert_eq!(metadata["collected_by"], "cashier_drawer");
}

#[test]
fn payment_sync_metadata_preserves_original_metadata_and_owned_trace_identity() {
    let data = serde_json::json!({"metadata": {
        "receipt_note": "original annotation", "provider": "original-provider",
        "provider_proof": {"reference": "original-reference"},
        "tip_recipient_staff_id": "original-tip-owner",
        "terminal_id": "caller-terminal", "local_payment_id": "caller-receipt",
    }});
    for data in [
        data.clone(),
        serde_json::json!({"metadata": data["metadata"].to_string()}),
    ] {
        let metadata = payment_sync_metadata_fixture(&data);
        assert_eq!(metadata["receipt_note"], "original annotation");
        assert_eq!(
            metadata["provider_proof"]["reference"],
            "original-reference"
        );
        assert_eq!(metadata["provider"], "original-provider");
        assert_eq!(metadata["tip_recipient_staff_id"], "original-tip-owner");
        assert_eq!(metadata["terminal_id"], "recording-till");
        assert_eq!(metadata["local_payment_id"], "original-local-receipt");
    }
}

#[test]
fn payment_sync_metadata_historical_missing_collector_never_guesses() {
    for metadata in [
        Value::Null,
        Value::String("unreadable legacy metadata".into()),
        serde_json::json!({}),
    ] {
        let data = serde_json::json!({"metadata":metadata,"staffId":null,
                "order_staff_id":"foreign-waiter", "order_staff_shift_id":"foreign-waiter-shift"});
        let result = payment_sync_metadata_fixture(&data);
        for field in [
            "staff_id",
            "staff_shift_id",
            "collected_by",
            "staffId",
            "staffShiftId",
        ] {
            assert!(result.get(field).is_none());
        }
    }
}

#[test]
fn payment_sync_metadata_retained_original_aliases_keep_the_same_owner_and_identity() {
    let data = serde_json::json!({"staffId":"later-cashier", "staffShiftId":"later-shift", "metadata": {
        "staffId": "original-cashier", "staffShiftId": "original-shift",
        "collectedBy": "cashier_drawer", "payment_origin": "manual",
        "retained_original": {"order_id":"original-order","key":"original-key","amount_cents":1050,"currency":"CHF"},
    }});
    let first = payment_sync_metadata_fixture(&data);
    let retry = payment_sync_metadata_fixture(&data);
    assert_eq!(first, retry);
    assert_eq!(retry["staffShiftId"], "original-shift");
    assert_eq!(retry["staffId"], "original-cashier");
    assert!(retry.get("staff_shift_id").is_none());
    assert_eq!(
        retry["retained_original"],
        data["metadata"]["retained_original"]
    );
    assert_eq!(retry["local_payment_id"], "original-local-receipt");
}

#[test]
fn folio_backflow_requires_settlement_status_instead_of_room_charge_intent() {
    for status in ["pending", "failed", "partial", "refunded"] {
        assert_eq!(
            remote_order_folio_charged(&serde_json::json!({
                "payment_method": "room_charge", "payment_status": status
            })),
            Some(false)
        );
    }
    for status in ["paid", "completed"] {
        assert_eq!(
            remote_order_folio_charged(&serde_json::json!({
                "paymentMethod": " Room-Charge ", "paymentStatus": status
            })),
            Some(true)
        );
    }
    assert_eq!(
        remote_order_folio_charged(&serde_json::json!({"payment_method": "room_charge"})),
        None
    );
    assert_eq!(
        remote_order_folio_charged(
            &serde_json::json!({"payment_method": "room_charge", "payment_status": null})
        ),
        None
    );
    assert_eq!(
        remote_order_folio_charged(
            &serde_json::json!({"payment_method": "cash", "payment_status": "paid"})
        ),
        Some(false)
    );
}

#[test]
fn folio_backflow_sqlite_preserves_partial_payload_and_stamps_only_settled_charge() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orders (id TEXT PRIMARY KEY, folio_charged INTEGER DEFAULT 0, payment_status TEXT);
         CREATE TABLE local_settings (setting_category TEXT, setting_key TEXT);
         INSERT INTO local_settings VALUES ('remote_payment_claim','room'),('remote_payment_claim','another');
         INSERT INTO orders (id) VALUES ('room'), ('another');",
    )
    .unwrap();
    let marker = || {
        conn.query_row(
            "SELECT folio_charged FROM orders WHERE id = 'room'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    stamp_remote_folio_charge(
        &conn,
        "room",
        &serde_json::json!({"payment_method": "room_charge", "payment_status": "pending"}),
    )
    .unwrap();
    assert_eq!(marker(), 0);
    stamp_remote_folio_charge(
        &conn,
        "room",
        &serde_json::json!({"payment_method": "room_charge", "payment_status": "paid"}),
    )
    .unwrap();
    assert_eq!(marker(), 1);
    assert_eq!(
        conn.query_row(
            "SELECT payment_status FROM orders WHERE id='room'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "paid"
    );
    assert_eq!(
        conn.query_row(
            "SELECT group_concat(setting_key) FROM local_settings",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "another"
    );
    stamp_remote_folio_charge(
        &conn,
        "room",
        &serde_json::json!({"payment_method": "room_charge"}),
    )
    .unwrap();
    assert_eq!(marker(), 1);
    stamp_remote_folio_charge(
        &conn,
        "room",
        &serde_json::json!({"payment_method": "room_charge", "payment_status": "pending"}),
    )
    .unwrap();
    assert_eq!(marker(), 0);
    let other: i64 = conn
        .query_row(
            "SELECT folio_charged FROM orders WHERE id = 'another'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(other, 0);
}

#[test]
fn realtime_platform_identity_accepts_the_server_platform_field() {
    // The server broadcasts the orders row verbatim: the channel column
    // is `platform`, not `plugin` — reading only `plugin` left platform
    // orders anonymous locally and THE-437 settlement never classified
    // them (a live shop, 31/08/2026).
    let payload = serde_json::json!({
        "platform": "efood",
        "external_plugin_order_id": "692650434"
    });
    assert_eq!(
        realtime_platform_identity(&payload),
        (Some("efood".to_string()), Some("692650434".to_string()))
    );

    // A payload that already speaks `plugin` keeps working.
    let legacy = serde_json::json!({
        "plugin": "wolt",
        "externalPluginOrderId": "w-1"
    });
    assert_eq!(
        realtime_platform_identity(&legacy),
        (Some("wolt".to_string()), Some("w-1".to_string()))
    );

    let plain = serde_json::json!({ "orderNumber": "00042" });
    assert_eq!(realtime_platform_identity(&plain), (None, None));
}

#[derive(Default)]
struct CountingPrintQueueInvalidator(std::sync::atomic::AtomicUsize);

impl crate::print::PrintQueueInvalidator for CountingPrintQueueInvalidator {
    fn invalidate_print_queue(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl CountingPrintQueueInvalidator {
    fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[test]
fn canonical_edit_refund_context_matches_local_and_upgrades_legacy_import() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (order, payment) in [
        ("context-local", "context-local-payment"),
        ("context-import", "context-import-payment"),
    ] {
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,currency,status,payment_status,created_at,updated_at) VALUES(?1,'[]',10,1000,'CHF','completed','paid','now','now')", [order]).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,created_at,updated_at) VALUES(?1,?2,'cash',10,1000,'CHF','completed','now','now')", params![payment,order]).unwrap();
    }
    conn.execute_batch(
        "INSERT OR IGNORE INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,check_in_time,created_at,updated_at)
         VALUES('refund-shift','cashier','branch','till','cashier','active',datetime('now'),datetime('now'),datetime('now'));
         INSERT OR IGNORE INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opened_at,created_at,updated_at)
         VALUES('refund-drawer','refund-shift','cashier','branch','till',100,datetime('now'),datetime('now'),datetime('now'));"
    ).unwrap();
    let local = crate::refunds::refund_payment_in_connection(&conn, &serde_json::json!({"paymentId":"context-local-payment","amount":6,"reason":"edit return","adjustmentContext":"edit_settlement","refundMethod":"cash"})).unwrap();
    let mut remote = serde_json::json!({"id":"context-canonical","order_id":"context-import","metadata":{"local_payment_id":"context-import-payment"},"payment_method":"cash","amount":10,"currency":"CHF","status":"completed","adjustments":[{"id":"context-return","adjustment_type":"refund","amount_cents":600,"currency":"CHF","created_at":"2026-10-20T10:00:00Z"}]});
    // An old API reply defaulted this imported copy to manual.
    sync_remote_payment_into_local_with_context(&conn, &remote).unwrap();
    assert_eq!(
        payments::load_order_payment_balance_snapshot(&conn, "context-import")
            .unwrap()
            .outstanding_amount,
        6.0
    );
    remote["adjustments"][0]["adjustment_context"] = serde_json::json!("edit_settlement");
    for _ in 0..2 {
        sync_remote_payment_into_local_with_context(&conn, &remote).unwrap();
    }
    let a = payments::load_order_payment_balance_snapshot(&conn, "context-local").unwrap();
    let b = payments::load_order_payment_balance_snapshot(&conn, "context-import").unwrap();
    assert_eq!((a.net_paid, a.outstanding_amount), (4.0, 6.0));
    assert_eq!(
        (a.net_paid, a.outstanding_amount),
        (b.net_paid, b.outstanding_amount)
    );
    for order in ["context-local", "context-import"] {
        assert_eq!(
            Cents::round_half_even(payments::load_principal_paid_for_order(&conn, order).unwrap())
                .as_i64(),
            400
        );
        assert_eq!(
            conn.query_row(
                "SELECT payment_status FROM orders WHERE id=?1",
                [order],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "partially_paid"
        );
        assert_eq!(
            conn.query_row(
                "SELECT 1000-SUM(amount_cents) FROM payment_adjustments WHERE order_id=?1",
                [order],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            400
        );
    }
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM payment_adjustments WHERE order_id='context-import'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='payment_adjustments' AND record_id='context-return'", [], |r|r.get::<_,i64>(0)).unwrap(),0);
    for (order, payment) in [
        ("context-local", "context-local-payment"),
        ("context-import", "context-import-payment"),
    ] {
        conn.execute(
            "UPDATE orders SET total_amount=4,total_amount_cents=400 WHERE id=?1",
            [order],
        )
        .unwrap();
        payments::recompute_order_payment_state(&conn, order, "now", payment).unwrap();
        let edited = payments::load_order_payment_balance_snapshot(&conn, order).unwrap();
        assert_eq!((edited.net_paid, edited.outstanding_amount), (4.0, 0.0));
    }
    // An own original keeps its attribution and its original queue entry.
    let own_id = local["adjustmentId"].as_str().unwrap();
    remote["id"] = serde_json::json!("own-canonical");
    remote["order_id"] = serde_json::json!("context-local");
    remote["metadata"]["local_payment_id"] = serde_json::json!("context-local-payment");
    remote["adjustments"][0]["id"] = serde_json::json!(own_id);
    sync_remote_payment_into_local_with_context(&conn, &remote).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT imported_remote FROM payment_adjustments WHERE id=?1",
            [own_id],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    remote["adjustments"][0]
        .as_object_mut()
        .unwrap()
        .remove("adjustment_context");
    sync_remote_payment_into_local_with_context(&conn, &remote).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT adjustment_context FROM payment_adjustments WHERE id=?1",
            [own_id],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "edit_settlement"
    );
    remote["adjustments"][0]["adjustment_context"] = serde_json::json!("manual");
    assert!(sync_remote_payment_into_local_with_context(&conn, &remote)
        .unwrap_err()
        .contains("context conflicts with local original"));
}

#[test]
fn canonical_adjustment_context_rejects_invalid_values_without_applying_the_page_row() {
    assert_eq!(
        canonical_adjustment_context(&serde_json::json!({})).unwrap(),
        "manual"
    );
    assert_eq!(
        canonical_adjustment_context(&serde_json::json!({"adjustment_context":null})).unwrap(),
        "manual"
    );
    for value in [
        serde_json::json!("unsupported"),
        serde_json::json!(42),
        serde_json::json!(""),
    ] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,created_at,updated_at) VALUES('bad-context-parent','[]',10,1000,'completed','now','now');").unwrap();
        let remote = serde_json::json!({"id":"bad-context-payment","order_id":"bad-context-parent","payment_method":"cash","amount":10,"currency":"CHF","status":"completed","adjustments":[{"id":"bad-context-return","adjustment_type":"refund","amount_cents":600,"currency":"CHF","created_at":"now","adjustment_context":value}]});
        assert_eq!(apply_or_retain_remote_payment(&conn, &remote).unwrap(), 0);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let error: String = conn
            .query_row(
                "SELECT last_error FROM unresolved_remote_payments",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(error.contains("invalid adjustment_context"), "{error}");
    }
}

#[test]
fn closure_marker_cache_is_bounded_and_pins_only_existing_local_parents() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO orders(id,supabase_id,items,total_amount,status,created_at,updated_at) VALUES('pinned-local','pinned-parent','[]',10,'completed','now','now');").unwrap();
    remember_closed_payment_parent(
        &conn,
        &serde_json::json!({"id":"pinned-parent","is_closed":true}),
    )
    .unwrap();
    for n in 0..300 {
        remember_closed_payment_parent(
            &conn,
            &serde_json::json!({"id":format!("cache-parent-{n}"),"is_closed":true}),
        )
        .unwrap();
    }
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM local_settings WHERE setting_category='sync' AND setting_key GLOB 'payments_closed_parent:*'", [], |r|r.get::<_,i64>(0)).unwrap(), CLOSED_PAYMENT_PARENT_CACHE_LIMIT+1);
    assert!(remote_payment_intentionally_excluded(
        &conn,
        &serde_json::json!({"order_id":"pinned-parent"})
    )
    .unwrap());
    conn.execute("DELETE FROM orders WHERE id='pinned-local'", [])
        .unwrap();
    compact_closed_payment_parent_markers(&conn).unwrap();
    assert!(db::get_setting(&conn, "sync", "payments_closed_parent:pinned-parent").is_none());
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM local_settings WHERE setting_category='sync' AND setting_key GLOB 'payments_closed_parent:*'", [], |r|r.get::<_,i64>(0)).unwrap(), CLOSED_PAYMENT_PARENT_CACHE_LIMIT);
}

#[tokio::test]
#[serial_test::serial]
async fn evicted_closure_marker_requires_fresh_verified_parent_evidence() {
    // The parent check sends this till's terminal id. Without a seeded keyring the
    // test read the developer machine's real POS credentials: green locally,
    // "missing terminal_id" on CI (1.4.134, 21/10/2026).
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-closure-check")]);
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        remember_closed_payment_parent(
            &conn,
            &serde_json::json!({"id":"evicted-parent","is_closed":true}),
        )
        .unwrap();
        for n in 0..256 {
            remember_closed_payment_parent(
                &conn,
                &serde_json::json!({"id":format!("new-parent-{n}"),"is_closed":true}),
            )
            .unwrap();
        }
        let old = serde_json::json!({"id":"old-payment","order_id":"evicted-parent","payment_method":"cash","amount":10,"currency":"CHF","status":"completed"});
        assert!(!remote_payment_intentionally_excluded(&conn, &old).unwrap());
        apply_or_retain_remote_payment(&conn, &old).unwrap();
        conn.execute(
            "UPDATE unresolved_remote_payments SET next_retry_at=datetime('now','-1 day')",
            [],
        )
        .unwrap();
    }
    let unknown = crate::tests::fake_http::MockServer::new("{}");
    retire_verified_closed_payment_parents(&db, &unknown.url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(unknown.count(), 2);
    {
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT retry_count FROM unresolved_remote_payments",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        conn.execute(
            "UPDATE unresolved_remote_payments SET next_retry_at=datetime('now','-1 day')",
            [],
        )
        .unwrap();
    }
    let closed = crate::tests::fake_http::MockServer::new(
        serde_json::json!({"orders":[{"id":"evicted-parent","is_closed":true}]}).to_string(),
    );
    retire_verified_closed_payment_parents(&db, &closed.url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(closed.count(), 1);
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn malformed_closure_evidence_never_retires_a_payment_snapshot() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    apply_or_retain_remote_payment(&conn,&serde_json::json!({"id":"unverified-receipt","order_id":"unverified-parent","payment_method":"cash","amount":10})).unwrap();
    assert!(remember_closed_payment_parent(
        &conn,
        &serde_json::json!({"id":"unverified-parent","is_closed":false,"z_report_id":{}})
    )
    .is_err());
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn canonical_return_without_adjustment_details_is_still_non_counting_history() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,created_at,updated_at) VALUES('empty-details-parent','[]',10,1000,'completed','now','now');").unwrap();
    let remote = serde_json::json!({"id":"empty-details-receipt","order_id":"empty-details-parent","payment_method":"cash","amount":10,"currency":"CHF","status":"refunded","adjustments":[]});
    assert_eq!(apply_or_retain_remote_payment(&conn, &remote).unwrap(), 1);
    assert_eq!(
        conn.query_row(
            "SELECT status FROM order_payments WHERE remote_payment_id='empty-details-receipt'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "refunded"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn retained_parent_closure_is_verified_and_retires_a_paused_snapshot() {
    // The parent check sends this till's terminal id. Without a seeded keyring the
    // test read the developer machine's real POS credentials: green locally,
    // "missing terminal_id" on CI (1.4.134, 21/10/2026).
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-closure-check")]);
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        apply_or_retain_remote_payment(&conn,&serde_json::json!({"id":"closed-receipt","order_id":"closed-exact","amount":10,"payment_method":"cash"})).unwrap();
        conn.execute("UPDATE unresolved_remote_payments SET retry_count=6,next_retry_at=datetime('now','-1 day')",[]).unwrap();
    }
    let server=crate::tests::fake_http::MockServer::new(serde_json::json!({"orders":[{"id":"closed-exact","is_closed":true,"z_report_id":"canonical-z"}]}).to_string());
    retire_verified_closed_payment_parents(&db, &server.url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(server.count(), 1);
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
#[serial_test::serial]
async fn unavailable_retained_payment_proof_preserves_retry_budget() {
    // The parent check sends this till's terminal id. Without a seeded keyring the
    // test read the developer machine's real POS credentials: green locally,
    // "missing terminal_id" on CI (1.4.134, 21/10/2026).
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-closure-check")]);
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        apply_or_retain_remote_payment(&conn,&serde_json::json!({"id":"unknown-receipt","order_id":"unknown-parent","amount":10,"payment_method":"cash"})).unwrap();
        conn.execute(
            "UPDATE unresolved_remote_payments SET next_retry_at=datetime('now','-1 day')",
            [],
        )
        .unwrap();
    }
    let server = crate::tests::fake_http::MockServer::new("{}");
    retire_verified_closed_payment_parents(&db, &server.url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(server.count(), 2);
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT retry_count FROM unresolved_remote_payments",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

fn retained_scope_payment_fixture(attempts: i64) -> DbState {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        apply_or_retain_remote_payment(
                &conn,
                &serde_json::json!({"id":"scope-receipt","order_id":"scope-parent","amount":10,"payment_method":"cash"}),
            )
            .unwrap();
        conn.execute(
                "UPDATE unresolved_remote_payments SET retry_count=?1,last_error=?2,next_retry_at=datetime('now','-1 day')",
                params![attempts, "Original retained error\nwith review context"],
            )
            .unwrap();
    }
    db
}

fn retained_scope_payment_state(db: &DbState) -> (String, i64, String, String) {
    db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT payload,retry_count,last_error,updated_at FROM unresolved_remote_payments WHERE id='scope-receipt'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
}

async fn assert_foreign_retained_scope_payment_dropped(attempts: i64) {
    let db = retained_scope_payment_fixture(attempts);
    let before = renderer_boundary_fingerprint(&db);
    let (url, seen) = spawn_routed_json_server(|request| {
        if request.starts_with("GET /api/pos/orders/sync?order_id=scope-parent&limit=1 ") {
            (200, r#"{"orders":[]}"#)
        } else if request.starts_with("GET /api/pos/payments?limit=200&order_id=scope-parent ") {
            (
                200,
                r#"{"success":true,"payments":[],"order_scope":"other_terminal_unit"}"#,
            )
        } else {
            (500, r#"{"error":"unexpected request"}"#)
        }
    });
    retire_verified_closed_payment_parents(&db, &url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(renderer_boundary_fingerprint(&db), before);
    let conn = db.conn.lock().unwrap();
    for table in [
        "unresolved_remote_payments",
        "orders",
        "order_payments",
        "sync_queue",
    ] {
        assert_eq!(
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "{table}"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_signal_drops_only_retained_foreign_payment() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    assert_foreign_retained_scope_payment_dropped(1).await;
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_signal_drops_paused_foreign_payment() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    assert_foreign_retained_scope_payment_dropped(6).await;
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_absent_keeps_missing_receipt_review() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    let db = retained_scope_payment_fixture(1);
    let before = renderer_boundary_fingerprint(&db);
    let (url, seen) = spawn_routed_json_server(|_| (200, r#"{"orders":[],"payments":[]}"#));
    retire_verified_closed_payment_parents(&db, &url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    let (_, attempts, error, _) = retained_scope_payment_state(&db);
    assert_eq!(attempts, 6);
    assert_eq!(
        error,
        "Canonical receipt absent from fresh order ledger; review required"
    );
    assert_eq!(renderer_boundary_fingerprint(&db), before);
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_absent_preserves_paused_original() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    let db = retained_scope_payment_fixture(6);
    let original = retained_scope_payment_state(&db);
    let before = renderer_boundary_fingerprint(&db);
    let (url, seen) = spawn_routed_json_server(|_| (200, r#"{"orders":[],"payments":[]}"#));
    retire_verified_closed_payment_parents(&db, &url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(retained_scope_payment_state(&db), original);
    assert_eq!(renderer_boundary_fingerprint(&db), before);
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_signal_with_local_parent_keeps_original() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    for (local_id, remote_id) in [
        ("scope-parent", None),
        ("local-scope-parent", Some("scope-parent")),
    ] {
        let db = retained_scope_payment_fixture(1);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                    "INSERT INTO orders(id,supabase_id,items,total_amount,status,created_at,updated_at) VALUES(?1,?2,'[]',10,'completed','now','now')",
                    params![local_id, remote_id],
                )
                .unwrap();
        }
        let original = retained_scope_payment_state(&db);
        let before = renderer_boundary_fingerprint(&db);
        let (url, seen) = spawn_routed_json_server(|_| {
            (
                200,
                r#"{"orders":[],"payments":[],"order_scope":"other_terminal_unit"}"#,
            )
        });
        retire_verified_closed_payment_parents(&db, &url, "fixture-key")
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(retry_unresolved_remote_payments(&conn).unwrap(), 0);
        }
        assert_eq!(retained_scope_payment_state(&db), original);
        assert_eq!(renderer_boundary_fingerprint(&db), before);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_failed_lookup_preserves_original() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    for attempts in [1, 6] {
        let db = retained_scope_payment_fixture(attempts);
        let original = retained_scope_payment_state(&db);
        let before = renderer_boundary_fingerprint(&db);
        let (url, seen) = spawn_routed_json_server(|request| {
            if request.contains("/api/pos/payments?") {
                (
                    500,
                    r#"{"error":"unavailable","order_scope":"other_terminal_unit"}"#,
                )
            } else {
                (200, r#"{"orders":[]}"#)
            }
        });
        retire_verified_closed_payment_parents(&db, &url, "fixture-key")
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(retained_scope_payment_state(&db), original);
        assert_eq!(renderer_boundary_fingerprint(&db), before);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn unresolved_scope_timed_out_lookup_preserves_original() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-scope-check")]);
    for attempts in [1, 6] {
        let db = retained_scope_payment_fixture(attempts);
        let original = retained_scope_payment_state(&db);
        let before = renderer_boundary_fingerprint(&db);
        let requests = std::sync::atomic::AtomicUsize::new(0);
        let server = crate::tests::fake_http::MockServer::new_with_request_hook(
            r#"{"orders":[],"payments":[],"order_scope":"other_terminal_unit"}"#,
            move || {
                if requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    std::thread::sleep(Duration::from_millis(3500));
                }
            },
        );
        retire_verified_closed_payment_parents(&db, &server.url, "fixture-key")
            .await
            .unwrap();
        assert_eq!(server.count(), 2);
        assert_eq!(retained_scope_payment_state(&db), original);
        assert_eq!(renderer_boundary_fingerprint(&db), before);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn operator_retry_reads_fresh_canonical_payment_instead_of_stale_payload() {
    // The parent check sends this till's terminal id. Without a seeded keyring the
    // test read the developer machine's real POS credentials: green locally,
    // "missing terminal_id" on CI (1.4.134, 21/10/2026).
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-closure-check")]);
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,created_at,updated_at) VALUES('fresh-parent','[]',10,1000,'completed','now','now');").unwrap();
        apply_or_retain_remote_payment(&conn,&serde_json::json!({"id":"fresh-receipt","order_id":"fresh-parent","amount":10,"payment_method":"cash","currency":"INVALID"})).unwrap();
        resume_unresolved_remote_payment_recovery(&conn).unwrap();
    }
    let server=crate::tests::fake_http::MockServer::new(serde_json::json!({"orders":[{"id":"fresh-parent","is_closed":false}],"payments":[{"id":"fresh-receipt","order_id":"fresh-parent","amount":10,"currency":"CHF","payment_method":"cash","status":"completed"}]}).to_string());
    retire_verified_closed_payment_parents(&db, &server.url, "fixture-key")
        .await
        .unwrap();
    assert_eq!(server.count(), 2);
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT currency FROM order_payments WHERE remote_payment_id='fresh-receipt'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "CHF"
    );
}

#[test]
fn returned_reconstructed_receipt_is_non_counting_history() {
    for status in ["refunded", "voided"] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,created_at,updated_at) VALUES('history-parent','[]',10,1000,'completed','now','now');").unwrap();
        let remote = serde_json::json!({"id":"history-receipt","order_id":"history-parent","payment_method":"cash","amount":10,"currency":"CHF","status":status,"adjustments":[{"id":"returned","adjustment_type":if status=="refunded" {"refund"} else {"void"},"amount_cents":1000,"currency":"CHF","created_at":"2026-10-20T10:00:00Z"}]});
        assert_eq!(apply_or_retain_remote_payment(&conn, &remote).unwrap(), 1);
        let (stored,origin):(String,String)=conn.query_row("SELECT status,payment_origin FROM order_payments WHERE remote_payment_id='history-receipt'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(stored, status);
        assert_eq!(origin, "sync_reconstructed");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM order_payments WHERE status='completed'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
}

#[test]
fn generic_adjustment_pull_leaves_gift_returns_to_dedicated_owner() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO orders(id,items,total_amount,status,created_at,updated_at) VALUES('gift-parent','[]',10,'completed','now','now');
            INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,created_at,updated_at) VALUES('gift-receipt','gift-parent','gift_card',10,1000,'CHF','completed','now','now');").unwrap();
    let remote = serde_json::json!({"status":"completed","adjustments":[{"id":"pending-gift-return","adjustment_type":"refund","amount_cents":600,"currency":"CHF","created_at":"2026-10-20T10:00:00Z"}]});
    import_canonical_payment_adjustments(&conn, "gift-parent", "gift-receipt", &remote).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn final_gift_and_verified_closed_parent_skips_do_not_remain_unresolved() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let gift = serde_json::json!({"id":"returned-gift","order_id":"absent-gift-parent","payment_method":"gift_card","status":"refunded","amount":10});
    apply_or_retain_remote_payment(&conn, &gift).unwrap();
    let missing = serde_json::json!({"id":"closed-payment","order_id":"closed-parent","payment_method":"cash","amount":10});
    apply_or_retain_remote_payment(&conn, &missing).unwrap();
    let closed =
        serde_json::json!({"id":"closed-parent","is_closed":true,"z_report_id":"verified-z"});
    materialize_remote_order(&conn, &closed).unwrap();
    apply_or_retain_remote_payment(&conn, &missing).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn unresolved_mirror_pauses_then_operator_retry_preserves_original_payload() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let missing = serde_json::json!({"id":"blocked-receipt","order_id":"not-here","amount":10,"payment_method":"cash"});
    for _ in 0..6 {
        apply_or_retain_remote_payment(&conn, &missing).unwrap();
    }
    let before: String = conn
        .query_row("SELECT payload FROM unresolved_remote_payments", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute(
        "UPDATE unresolved_remote_payments SET next_retry_at=datetime('now','-1 day')",
        [],
    )
    .unwrap();
    retry_unresolved_remote_payments(&conn).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT retry_count FROM unresolved_remote_payments",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        6
    );
    assert_eq!(resume_unresolved_remote_payment_recovery(&conn).unwrap(), 1);
    let (after, retries): (String, i64) = conn
        .query_row(
            "SELECT payload,retry_count FROM unresolved_remote_payments",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(before, after);
    assert_eq!(retries, 0);
}

#[test]
fn already_refunded_remote_receipt_imports_history_without_new_money() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,created_at,updated_at) VALUES('returned-parent','[]',10,1000,'completed',datetime('now'),datetime('now'));").unwrap();
        let remote = serde_json::json!({"id":"returned-receipt","order_id":"returned-parent","payment_method":"cash","amount":10,"currency":"EUR","status":"refunded","created_at":"2026-10-20T10:00:00Z","updated_at":"2026-10-20T11:00:00Z","adjustments":[{"id":"final-return","adjustment_type":"refund","amount_cents":600,"currency":"EUR","created_at":"2026-10-20T11:00:00Z"}]});
        assert_eq!(sync_remote_payment_into_local(&conn, &remote).unwrap(), 1);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM parity_sync_queue WHERE table_name IN ('payments','payment_adjustments')",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        let (status, origin): (String, String) = conn
                .query_row(
                    "SELECT status, payment_origin FROM order_payments WHERE remote_payment_id='returned-receipt'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
        assert_eq!(status, "refunded");
        assert_eq!(origin, "sync_reconstructed");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM order_payments WHERE status='completed'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            0
        );
    }
    let local: String = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT id FROM order_payments WHERE remote_payment_id='returned-receipt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let balance = crate::refunds::get_payment_balance(&db, &local).unwrap();
    assert_eq!(balance["balance"], 0.0);
    assert_eq!(balance["remaining"], 0.0);
    assert_eq!(balance["status"], "refunded");
}

#[test]
fn payment_cursor_is_opaque_and_empty_pages_never_advance() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    assert!(payment_pull_path(None, "2026-10-20T10:00:00Z").contains("&since="));
    assert_eq!(
        payment_pull_path(Some("opaque+/="), "ignored"),
        "/api/pos/payments?limit=50&cursor=opaque%2B%2F%3D"
    );
    crate::db::set_setting(&conn, "sync", "payments_cursor", "original").unwrap();
    apply_remote_payment_page(&conn,&serde_json::json!({"payments":[],"next_cursor":"must-not-advance","sync_timestamp":"2099-01-01T00:00:00Z"})).unwrap();
    assert_eq!(
        crate::db::get_setting(&conn, "sync", "payments_cursor").as_deref(),
        Some("original")
    );
}

#[test]
fn payment_page_retains_missing_parent_then_retries_after_parent_arrives() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let remote = serde_json::json!({"id":"canonical-pay","order_id":"late-parent","payment_method":"cash","amount":10,"currency":"EUR","created_at":"2026-10-20T10:00:00Z","updated_at":"2026-10-20T10:00:00Z"});
    assert_eq!(
        apply_remote_payment_page(
            &conn,
            &serde_json::json!({"payments":[remote],"next_cursor":"opaque-page-1"})
        )
        .unwrap(),
        0
    );
    assert_eq!(
        crate::db::get_setting(&conn, "sync", "payments_cursor").as_deref(),
        Some("opaque-page-1")
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    // The checkpoint survives the end of the page. The retained snapshot
    // repairs without replaying that page or creating a collection.
    conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status,created_at,updated_at) VALUES('late-parent','[]',10,1000,'completed','synced',datetime('now'),datetime('now'));
            UPDATE unresolved_remote_payments SET next_retry_at=datetime('now','-1 second');").unwrap();
    assert_eq!(retry_unresolved_remote_payments(&conn).unwrap(), 1);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM order_payments WHERE remote_payment_id='canonical-pay'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='payments'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn payment_page_failed_retention_rolls_back_page_and_cursor() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    crate::db::set_setting(&conn, "sync", "payments_cursor", "before").unwrap();
    conn.execute_batch("CREATE TRIGGER fail_payment_retention BEFORE INSERT ON unresolved_remote_payments WHEN NEW.id='second' BEGIN SELECT RAISE(ABORT,'disk failure fixture'); END;").unwrap();
    let response = serde_json::json!({"payments":[{"id":"first","order_id":"absent"},{"id":"second","order_id":"absent"}],"next_cursor":"after"});
    assert!(apply_remote_payment_page(&conn, &response).is_err());
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        crate::db::get_setting(&conn, "sync", "payments_cursor").as_deref(),
        Some("before")
    );
}

#[test]
fn payment_page_mirror_error_is_retained_without_stalling_next_row() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // Currency validation is an application error, not a missing parent.
    conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,created_at,updated_at) VALUES('parent','[]',10,1000,'completed',datetime('now'),datetime('now'));").unwrap();
    let response = serde_json::json!({"payments":[
            {"id":"invalid-currency","order_id":"parent","amount":10,"payment_method":"cash","currency":"INVALID"},
            {"id":"next-parent-missing","order_id":"absent","amount":10,"payment_method":"cash","currency":"EUR"}
        ],"next_cursor":"after-both"});
    assert_eq!(apply_remote_payment_page(&conn, &response).unwrap(), 0);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM unresolved_remote_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        crate::db::get_setting(&conn, "sync", "payments_cursor").as_deref(),
        Some("after-both")
    );
}

#[test]
fn partially_paid_order_without_mirror_is_a_repair_candidate() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,payment_status,created_at,updated_at) VALUES('partial-no-mirror','[]',10,1000,'pending','partially_paid',datetime('now'),datetime('now'));").unwrap();
    assert!(paid_orders_missing_local_mirror_candidates(&conn)
        .unwrap()
        .contains(&"partial-no-mirror".into()));
}

fn test_db() -> DbState {
    let db = fresh_test_db();
    // Registration predates the synthetic open-day orders.
    db::set_setting(
        &db.conn.lock().unwrap(),
        "sync",
        "orders_open_from",
        "2000-01-01T00:00:00Z",
    )
    .unwrap();
    db
}

fn fresh_test_db() -> DbState {
    let conn = Connection::open_in_memory().expect("open in-memory db");
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
    )
    .expect("pragma setup");
    db::run_migrations_for_test(&conn);
    db::set_setting(&conn, "terminal", "__ignore_keyring", "1")
        .expect("disable keyring reads for sync tests");
    DbState {
        conn: std::sync::Mutex::new(conn),
        db_path: std::path::PathBuf::from(":memory:"),
    }
}

#[derive(Default)]
struct NoopTerminalEventSink;

impl TerminalEventSink for NoopTerminalEventSink {
    fn emit_json(&self, _event: &str, _payload: serde_json::Value) {}
}

fn renderer_boundary_fingerprint(db: &DbState) -> String {
    fn bytes(value: &[u8]) -> String {
        value.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    let conn = db.conn.lock().expect("lock renderer boundary db");
    let mut output = String::new();
    for table in [
        "parity_sync_queue",
        "orders",
        "order_payments",
        "payment_adjustments",
        "conflict_audit_log",
    ] {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .expect("inspect renderer boundary table");
        output.push_str(table);
        output.push(':');
        if !exists {
            output.push_str("<absent>\n");
            continue;
        }
        let sql = format!("SELECT * FROM {table} ORDER BY rowid");
        let mut statement = conn.prepare(&sql).expect("prepare full-row fingerprint");
        let column_count = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                let mut values = Vec::with_capacity(column_count);
                for index in 0..column_count {
                    let encoded = match row.get_ref(index)? {
                        ValueRef::Null => "n".to_string(),
                        ValueRef::Integer(value) => format!("i:{value}"),
                        ValueRef::Real(value) => format!("r:{:016x}", value.to_bits()),
                        ValueRef::Text(value) => format!("t:{}", bytes(value)),
                        ValueRef::Blob(value) => format!("b:{}", bytes(value)),
                    };
                    values.push(encoded);
                }
                Ok(values.join("|"))
            })
            .expect("query full-row fingerprint");
        for row in rows {
            output.push_str(&row.expect("read full-row fingerprint"));
            output.push('\n');
        }
    }
    output
}

fn enqueue_renderer_probe(db: &DbState, record_id: &str, priority: i64) {
    let conn = db.conn.lock().expect("lock renderer probe db");
    let terminal = db::get_setting(&conn, "terminal", "terminal_id")
        .or_else(|| crate::tests::fake_keyring::get("terminal_id"))
        .unwrap_or_else(|| "renderer-terminal".into());
    let branch =
        db::get_setting(&conn, "terminal", "branch_id").unwrap_or_else(|| "renderer-store".into());
    for (key, value) in [
        (
            "group_organization_id",
            "00000000-0000-4000-8000-000000000001",
        ),
        ("group_terminal_id", terminal.as_str()),
        ("group_branch_id", branch.as_str()),
    ] {
        db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    sync_queue::enqueue_payload_item(
        &conn,
        "customers",
        record_id,
        "INSERT",
        &serde_json::json!({
            "id": record_id,
            "organization_id": "00000000-0000-4000-8000-000000000001",
            "name": "renderer-boundary-probe"
        }),
        Some(priority),
        Some("customers"),
        None,
        Some(1),
    )
    .expect("enqueue renderer boundary probe");
}

fn coherent_connection(api_key: &str, terminal_id: &str, admin_url: &str) -> String {
    serde_json::json!({ "key": api_key, "tid": terminal_id, "url": admin_url }).to_string()
}

async fn run_parent_wait_recovery_with_context(
    db: &DbState,
    admin_url: &str,
) -> Result<(usize, usize, usize), String> {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _keyring = crate::tests::fake_keyring::install_seeded([
        ("pos_api_key", "test-api-key"),
        ("terminal_id", "terminal-parent-recovery"),
        ("admin_dashboard_url", admin_url),
    ]);
    let sync_state = SyncState::new();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let context = RendererParityExecutionContext::new(db, &sync_state, &cancellation).await?;
    repair_order_update_parent_wait_blockers(db, &context).await
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn renderer_guard_rejects_cross_server_credential_tuple_without_http_or_mutation() {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let server_a = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
    let server_b = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
    let _keyring = crate::tests::fake_keyring::install_seeded([
        (
            "pos_api_key",
            coherent_connection("PRIVATE_KEY_B", "terminal-b", &server_b.url),
        ),
        ("terminal_id", "terminal-a".to_string()),
        ("admin_dashboard_url", server_a.url.clone()),
    ]);
    let db = test_db();
    enqueue_renderer_probe(&db, "tuple-conflict", 100);
    let before = renderer_boundary_fingerprint(&db);
    let sync_state = SyncState::new();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let events = NoopTerminalEventSink;

    let error = process_renderer_parity_queue_guarded(
        &db,
        &sync_state,
        &events,
        &cancellation,
        "test:renderer_tuple_conflict",
    )
    .await
    .expect_err("mixed canonical tuple must fail closed");

    assert_eq!(error, "PARITY_CREDENTIAL_TUPLE_CONFLICT");
    assert_eq!(server_a.count(), 0, "old URL must receive no request");
    assert_eq!(server_b.count(), 0, "new URL must receive no request");
    assert_eq!(renderer_boundary_fingerprint(&db), before);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn renderer_context_accepts_coherent_plain_and_connection_string_tuples() {
    let lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for connection_string in [false, true] {
        lifecycle.reset();
        let server = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
        let key = if connection_string {
            coherent_connection("PRIVATE_KEY", "terminal-coherent", &server.url)
        } else {
            "PRIVATE_KEY".to_string()
        };
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("pos_api_key", key),
            ("terminal_id", "terminal-coherent".to_string()),
            ("admin_dashboard_url", server.url.clone()),
        ]);
        let db = test_db();
        set_terminal_setting(&db, "terminal_id", "terminal-coherent");
        enqueue_renderer_probe(
            &db,
            if connection_string {
                "coherent-connection"
            } else {
                "coherent-plain"
            },
            100,
        );
        let sync_state = SyncState::new();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let events = NoopTerminalEventSink;

        process_renderer_parity_queue_guarded(
            &db,
            &sync_state,
            &events,
            &cancellation,
            "test:renderer_coherent_tuple",
        )
        .await
        .expect("coherent renderer tuple is accepted");

        assert_eq!(server.count(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn renderer_guard_strict_credential_read_failures_never_fallback_or_mutate() {
    let lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for failed_key in ["pos_api_key", "terminal_id", "admin_dashboard_url"] {
        lifecycle.reset();
        let server = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
        let _keyring = crate::tests::fake_keyring::install_seeded([
            (
                "pos_api_key",
                coherent_connection("PRIVATE_KEY", "terminal-canonical", &server.url),
            ),
            ("terminal_id", "terminal-canonical".to_string()),
            ("admin_dashboard_url", server.url.clone()),
        ]);
        crate::tests::fake_keyring::fail_reads_for(failed_key, "backend_unavailable");
        let db = test_db();
        {
            let conn = db.conn.lock().expect("lock fallback sentinel db");
            db::set_setting(&conn, "terminal", "pos_api_key", "SQLITE_PRIVATE_KEY")
                .expect("seed api-key fallback sentinel");
            db::set_setting(&conn, "terminal", "terminal_id", "sqlite-terminal")
                .expect("seed terminal fallback sentinel");
            db::set_setting(
                &conn,
                "terminal",
                "admin_dashboard_url",
                "http://127.0.0.1:9",
            )
            .expect("seed URL fallback sentinel");
        }
        enqueue_renderer_probe(&db, &format!("strict-{failed_key}"), 100);
        let before = renderer_boundary_fingerprint(&db);
        let sync_state = SyncState::new();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let events = NoopTerminalEventSink;

        let error = process_renderer_parity_queue_guarded(
            &db,
            &sync_state,
            &events,
            &cancellation,
            "test:renderer_strict_read_failure",
        )
        .await
        .expect_err("strict keyring failure must fail closed");

        assert_eq!(
            error, "PARITY_CREDENTIAL_READ_FAILED",
            "wrong bounded failure for {failed_key}"
        );
        assert_eq!(server.count(), 0, "{failed_key} failure reached HTTP");
        assert_eq!(
            renderer_boundary_fingerprint(&db),
            before,
            "{failed_key} failure mutated renderer boundary tables"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn blocked_order_recovery_does_not_prepare_rows_or_reach_parent_http() {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let server = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
    let _keyring = crate::tests::fake_keyring::install_seeded([
        (
            "pos_api_key",
            coherent_connection("PRIVATE_KEY", "terminal-order-recovery", &server.url),
        ),
        ("terminal_id", "terminal-order-recovery".to_string()),
        ("admin_dashboard_url", server.url.clone()),
    ]);
    let db = test_db();
    {
        let conn = db.conn.lock().expect("lock order recovery seed db");
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status, error_message, next_retry_at
                 ) VALUES (
                     'blocked-order-recovery', 'orders', 'blocked-order-recovery', 'UPDATE',
                     '{}', '00000000-0000-4000-8000-000000000001', datetime('now'), 50,
                     60000, 100, 'orders', 'server-wins', 1, 'failed',
                     'Network error: error sending request for url (https://https/api/pos/orders)',
                     '2026-08-06T03:00:00Z'
                 )",
            [],
        )
        .expect("seed blocked order recovery row");
    }
    let before = renderer_boundary_fingerprint(&db);
    let sync_state = SyncState::new();
    let cancellation = tokio_util::sync::CancellationToken::new();
    cancellation.cancel();
    let events = NoopTerminalEventSink;

    let error = repair_order_update_replay_blockers(&db, &sync_state, &events, &cancellation)
        .await
        .expect_err("blocked order recovery must fail before preparation");

    assert_eq!(error, "SYNC_CANCELLED");
    assert_eq!(server.count(), 0, "blocked parent recovery reached HTTP");
    assert_eq!(renderer_boundary_fingerprint(&db), before);
}

fn empty_parity_status() -> sync_queue::QueueStatus {
    sync_queue::QueueStatus {
        total: 0,
        pending: 0,
        in_progress: 0,
        failed: 0,
        conflicts: 0,
        quarantined: 0,
        dead_lettered: 0,
        oldest_item_age: None,
    }
}

fn empty_parity_summary() -> SafeParitySyncSummary {
    SafeParitySyncSummary::empty(empty_parity_status())
}

fn source_function<'a>(source: &'a str, function_name: &str) -> &'a str {
    let marker = format!("fn {function_name}");
    let start = source
        .find(&marker)
        .unwrap_or_else(|| panic!("missing source function {function_name}"));
    let open = start
        + source[start..]
            .find('{')
            .unwrap_or_else(|| panic!("missing opening brace for {function_name}"));
    let mut depth = 0_u32;
    for (offset, character) in source[open..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[start..=open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("missing closing brace for {function_name}");
}

fn source_occurrences(source: &str, needle: &str) -> usize {
    source.match_indices(needle).count()
}

#[test]
fn renderer_replay_inventory_routes_all_fourteen_calls_through_guarded_orchestrator() {
    let no_op = ["process_queue_renderer_", "safe("].concat();
    let guarded = ["process_renderer_parity_queue_", "guarded("].concat();
    let sources = [
        (
            "commands/sync_queue.rs",
            include_str!("../commands/sync_queue.rs"),
        ),
        ("commands/orders.rs", include_str!("../commands/orders.rs")),
        (
            "commands/recovery.rs",
            include_str!("../commands/recovery.rs"),
        ),
        ("sync.rs", include_str!("../sync.rs")),
    ];
    for (path, source) in sources {
        assert_eq!(
            source_occurrences(source, &no_op),
            0,
            "{path} still has a production no-op renderer replay bypass"
        );
    }

    let direct_command_calls =
        source_occurrences(include_str!("../commands/sync_queue.rs"), &guarded)
            + source_occurrences(include_str!("../commands/orders.rs"), &guarded);
    let recovery = source_function(
        include_str!("../commands/recovery.rs"),
        "recovery_execute_action_core",
    );
    let recovery_calls = source_occurrences(recovery, &guarded)
        + source_occurrences(recovery, "guarded_renderer_retry_item(")
        + source_occurrences(recovery, "guarded_renderer_retry_module(");
    let order_recovery = source_function(
        include_str!("../sync.rs"),
        "repair_order_update_replay_blockers",
    );
    let order_recovery_passes = source_occurrences(order_recovery, ".process_queue(");

    assert_eq!(
        direct_command_calls, 2,
        "both direct renderer commands stay guarded"
    );
    // Salon simulation #95 added the seventh: «Επιβεβαίωση και αποστολή» for a booking outside the
    // staff schedule (recovery:confirm_appointment_schedule), sent through the same guarded retry.
    assert_eq!(
        recovery_calls, 7,
        "the seven direct recovery replay actions stay guarded"
    );
    assert_eq!(
        order_recovery_passes, 5,
        "all five order-recovery passes stay guarded"
    );
    assert_eq!(
        direct_command_calls + recovery_calls + order_recovery_passes,
        14
    );
}

#[test]
fn renderer_no_op_queue_processor_is_removed_or_test_only() {
    let source = include_str!("../sync_queue.rs");
    let signature = ["pub(crate) async fn process_queue_renderer_", "safe("].concat();
    let Some(position) = source.find(&signature) else {
        return;
    };
    let previous_non_empty_line = source[..position]
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("wrapper has a preceding cfg line");
    assert_eq!(
        previous_non_empty_line.trim(),
        "#[cfg(test)]",
        "the no-op renderer processor must not remain production-callable"
    );
}

#[test]
fn guarded_renderer_orchestrator_orders_auth_binding_credentials_and_live_claim_gate() {
    let source = include_str!("../sync.rs");
    let context_start = source
        .find("pub(crate) struct RendererParityExecutionContext")
        .expect("renderer execution context");
    let wrapper_start = source[context_start..]
        .find("pub(crate) async fn process_renderer_parity_queue_guarded")
        .map(|offset| context_start + offset)
        .expect("guarded renderer wrapper");
    let function = &source[context_start..wrapper_start];
    let construction_boundaries = [
        "begin_remote_auth_attempt",
        "initial_parity_binding_lease",
        "generation()",
        "resolve_admin_endpoint",
        "drop(initial_lease)",
    ];
    let mut previous = 0_usize;
    for boundary in construction_boundaries {
        let position = function
            .find(boundary)
            .unwrap_or_else(|| panic!("guarded renderer orchestrator misses {boundary}"));
        assert!(
            position >= previous,
            "guarded renderer boundary {boundary} is out of order"
        );
        previous = position;
    }

    let constructor = source_function(function, "new");
    let process = source_function(function, "process_queue");
    let process_boundaries = [
        "process_queue_renderer_safe_with_claim_gate",
        "acquire_live_parity_claim_gate",
        "SyncTelemetryScope::default()",
        "safe_parity_summary",
        "classify_safe_parity_summary",
    ];
    let mut previous = 0_usize;
    for boundary in process_boundaries {
        let position = process
            .find(boundary)
            .unwrap_or_else(|| panic!("guarded renderer processor misses {boundary}"));
        assert!(
            position >= previous,
            "renderer process boundary {boundary} is out of order"
        );
        previous = position;
    }

    for required_input in ["SyncState", "CancellationToken", "TerminalEventSink"] {
        assert!(
            function.contains(required_input),
            "guarded renderer orchestrator misses managed {required_input}"
        );
    }
    assert!(function.contains("ParitySyncExecutionOutcome"));

    let guarded_boundary = format!("{constructor}\n{process}");
    let no_op = ["process_queue_renderer_", "safe("].concat();
    for forbidden in [
        no_op.as_str(),
        "hydrate_terminal_credentials_from_local_settings",
        "read_local_setting",
        "set_credential",
        "db::set_setting",
        "storage::get_credential",
        "load_zeroized_pos_api_key_optional",
        "last_sync",
        "response_body",
        "error_message",
        "organization_id",
        "terminal_id",
        "module_type",
        "payload",
    ] {
        assert!(
            !guarded_boundary.contains(forbidden),
            "guarded renderer orchestrator contains forbidden boundary {forbidden}"
        );
    }
}

#[test]
fn renderer_entry_points_require_managed_lifecycle_inputs_and_central_credentials() {
    let guarded = ["process_renderer_parity_queue_", "guarded("].concat();
    let no_op = ["process_queue_renderer_", "safe("].concat();
    let entry_points = [
        (
            "commands/sync_queue.rs::sync_queue_process",
            source_function(
                include_str!("../commands/sync_queue.rs"),
                "sync_queue_process",
            ),
        ),
        (
            "commands/orders.rs::order_process_retry_queue",
            source_function(
                include_str!("../commands/orders.rs"),
                "order_process_retry_queue",
            ),
        ),
        (
            "commands/recovery.rs::recovery_execute_action_core",
            source_function(
                include_str!("../commands/recovery.rs"),
                "recovery_execute_action_core",
            ),
        ),
        (
            "sync.rs::repair_order_update_replay_blockers",
            source_function(
                include_str!("../sync.rs"),
                "repair_order_update_replay_blockers",
            ),
        ),
    ];

    for (name, function) in entry_points {
        assert_eq!(
            source_occurrences(function, &no_op),
            0,
            "{name} still calls the no-op renderer processor"
        );
        for lifecycle_input in ["SyncState", "CancellationToken"] {
            assert!(
                function.contains(lifecycle_input),
                "{name} does not receive managed {lifecycle_input}"
            );
        }
        let event_boundary = if name.contains("recovery_execute_action_core")
            || name.contains("repair_order_update_replay_blockers")
        {
            "TerminalEventSink"
        } else {
            "AppHandle"
        };
        assert!(
            function.contains(event_boundary),
            "{name} does not receive managed {event_boundary}"
        );
    }

    let recovery = source_function(
        include_str!("../commands/recovery.rs"),
        "recovery_execute_action_core",
    );
    for required in [
        guarded.as_str(),
        "guarded_renderer_retry_item(",
        "guarded_renderer_retry_module(",
        "guarded_renderer_local_mutation(",
        "repair_order_update_replay_blockers(",
    ] {
        assert!(
            recovery.contains(required),
            "recovery does not use central renderer boundary {required}"
        );
    }
    let order_recovery = source_function(
        include_str!("../sync.rs"),
        "repair_order_update_replay_blockers",
    );
    assert!(order_recovery.contains("RendererParityExecutionContext::new("));
    assert_eq!(source_occurrences(order_recovery, ".process_queue("), 5);
    for forbidden in [
        "admin_url: &str",
        "api_key: &str",
        "storage::get_credential",
    ] {
        assert!(
            !order_recovery.contains(forbidden),
            "order recovery retains duplicate credential boundary {forbidden}"
        );
    }

    let direct_queue_source = include_str!("../commands/sync_queue.rs");
    for forbidden in [
        "resolve_sync_queue_credentials",
        "hydrate_terminal_credentials_from_local_settings",
        "read_local_setting",
        "set_credential",
        "db::set_setting",
    ] {
        assert!(
            !direct_queue_source.contains(forbidden),
            "direct queue command retains duplicate credential path {forbidden}"
        );
    }

    let order_retry = source_function(
        include_str!("../commands/orders.rs"),
        "order_process_retry_queue",
    );
    for forbidden in ["storage::get_credential", "db::get_setting", "pos_api_key"] {
        assert!(
            !order_retry.contains(forbidden),
            "order retry retains duplicate credential path {forbidden}"
        );
    }
}

#[test]
fn stale_menu_module_and_startup_refusals_leave_the_replacement_running() {
    struct UnexpectedPause;
    impl TerminalEventSink for UnexpectedPause {
        fn emit_json(&self, _: &str, _: Value) {
            panic!("a previous connection cannot notify the replacement");
        }
    }

    let db = test_db();
    let state = SyncState::new();
    let revision = state.remote_auth_revision();
    state.clear_remote_auth_pause();
    for source in [
        "menu_version_monitor",
        "menu_sync_command",
        "modules_fetch_from_admin",
        "startup_terminal_config_fetch",
    ] {
        for error in [
            r#"{"code":"invalid_terminal_api_key"}"#,
            r#"{"code":"terminal_identity_mismatch"}"#,
        ] {
            crate::handle_invalid_terminal_credentials(
                &db,
                &state,
                &UnexpectedPause,
                source,
                error,
                revision,
            );
            assert!(!state.is_remote_auth_paused());
        }
    }
    crate::handle_invalid_terminal_credentials(
        &db,
        &state,
        &NoopTerminalEventSink,
        "menu_sync_command",
        r#"{"code":"invalid_terminal_api_key"}"#,
        state.remote_auth_revision(),
    );
    state.clear_remote_auth_pause_at_revision(revision);
    assert!(state.is_remote_auth_paused());
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        state
            .resume_paused_terminal(&conn, "org-test", revision)
            .unwrap(),
        None
    );
    assert!(state.is_remote_auth_paused());
    let current = state.remote_auth_revision();
    assert_eq!(
        state
            .resume_paused_terminal(&conn, "org-test", current)
            .unwrap(),
        Some(current + 1)
    );
    assert!(!state.is_remote_auth_paused());
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn scheduled_heartbeat_alone_recovers_a_reactivated_terminal() {
    static REQUESTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let (url, seen) = spawn_routed_json_server(|line| {
        if !line.starts_with("POST /api/pos/terminal-heartbeat ") {
            return (404, r#"{"success":false}"#);
        }
        if REQUESTS.fetch_add(1, Ordering::SeqCst) == 0 {
            (401, r#"{"success":false,"code":"terminal_inactive"}"#)
        } else {
            (
                200,
                r#"{"success":true,"terminal":{"terminal_id":"terminal-cycle-test",
                    "organization_id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                    "branch_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"}}"#,
            )
        }
    });
    let _keyring = cycle_test_keyring(&url);
    let db = test_db();
    set_terminal_setting(
        &db,
        "organization_id",
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    );
    set_terminal_setting(&db, "branch_id", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb");
    set_terminal_setting(&db, "terminal_id", "terminal-cycle-test");
    let state = SyncState::new();
    handle_terminal_auth_failure_from_sync(
        &state,
        &NoopTerminalEventSink,
        "sync_loop",
        r#"{"code":"terminal_inactive"}"#,
        state.remote_auth_revision(),
    );
    let tick = || {
        send_terminal_heartbeat_with_auth_guard(
            &db,
            &state,
            &NoopTerminalEventSink,
            "terminal_heartbeat_loop",
        )
    };
    assert!(matches!(
        tick().await,
        RemoteAuthExecutionOutcome::Paused(_)
    ));
    assert!(state.is_remote_auth_paused());
    assert!(matches!(
        tick().await,
        RemoteAuthExecutionOutcome::Success(true, _)
    ));
    assert!(!state.is_remote_auth_paused());
    assert_eq!(REQUESTS.load(Ordering::SeqCst), 2);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn paused_heartbeat_resumes_only_the_same_till_and_releases_waiting_sales() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    set_terminal_setting(&db, "organization_id", "org-test");
    set_terminal_setting(&db, "branch_id", "heartbeat-branch");
    set_terminal_setting(&db, "terminal_id", "heartbeat-till");
    insert_parity_sync_queue_row(&db, "orders", "waiting-sale", "pending");
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE parity_sync_queue SET error_message = 'organization_inactive',
                next_retry_at = '2099-01-01T00:00:00Z' WHERE record_id = 'waiting-sale'",
            [],
        )
        .unwrap();
    let due = || {
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT next_retry_at IS NULL FROM parity_sync_queue
                 WHERE record_id = 'waiting-sale' AND status = 'pending' AND attempts = 0",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    };
    let state = SyncState::new();
    let pause = || {
        handle_terminal_auth_failure_from_sync(
            &state,
            &NoopTerminalEventSink,
            "sync_loop",
            r#"{"code":"terminal_inactive"}"#,
            state.remote_auth_revision(),
        );
    };
    pause();
    let accepted = json!({
        "success": true,
        "organization": {"id": "org-test", "logo_url": "reconnected.png"},
        "plugin_config_revision": "reconnected",
        "terminal": {
            "organization_id": "org-test",
            "branch_id": "heartbeat-branch",
            "terminal_id": "heartbeat-till"
        }
    });
    let mut denied = accepted.clone();
    denied["success"] = json!(false);
    let mut wrong_answers = vec![json!({"success": true}), denied];
    for field in ["organization_id", "branch_id", "terminal_id"] {
        let mut wrong = accepted.clone();
        wrong["terminal"][field] = json!("other");
        wrong_answers.push(wrong);
    }
    let revision = state.remote_auth_revision();
    for response in wrong_answers {
        let mut sent = false;
        let result = send_terminal_heartbeat_with_sender(&db, &state, true, |_| {
            sent = true;
            async move { Ok(response) }
        })
        .await;
        assert!(sent);
        assert!(!result.unwrap());
        assert_eq!(state.remote_auth_revision(), revision);
        assert!(state.is_remote_auth_paused());
        assert!(!due());
    }
    let refused = send_terminal_heartbeat_with_sender(&db, &state, true, |_| async {
        Err("HTTP 401".into())
    })
    .await;
    assert!(refused.is_err());
    assert!(state.is_remote_auth_paused());
    assert!(!due());
    for change_identity in [true, false] {
        let result = send_terminal_heartbeat_with_sender(&db, &state, true, |_| {
            if change_identity {
                set_terminal_setting(&db, "branch_id", "another-branch");
            } else {
                state.clear_remote_auth_pause();
                pause();
            }
            async { Ok(accepted.clone()) }
        })
        .await;
        assert!(!result.unwrap());
        assert!(state.is_remote_auth_paused());
        assert!(!due());
        set_terminal_setting(&db, "branch_id", "heartbeat-branch");
    }
    let latest = state.remote_auth_revision();
    let logo = || db::get_setting(&db.conn.lock().unwrap(), "organization", "logo_url");
    assert_eq!(logo(), None);
    assert!(state.plugin_revision.lock().unwrap().is_none());
    let result = send_terminal_heartbeat_with_sender(&db, &state, true, |payload| async move {
        assert_eq!(payload["include_branding"], true);
        Ok(accepted)
    })
    .await;
    assert!(result.unwrap());
    assert!(!state.is_remote_auth_paused());
    assert!(state.remote_auth_revision() > latest);
    assert!(state.begin_remote_auth_attempt().is_some());
    assert!(due());
    assert_eq!(logo().as_deref(), Some("reconnected.png"));
    assert_eq!(
        *state.plugin_revision.lock().unwrap(),
        Some((
            "org-test|heartbeat-branch|heartbeat-till".into(),
            json!("reconnected")
        ))
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn accepted_heartbeat_wakes_a_historical_z_401_without_a_global_pause() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    set_terminal_setting(&db, "organization_id", "org-test");
    let state = SyncState::new();
    let scope = {
        let conn = db.conn.lock().unwrap();
        crate::sync_queue::tests::seed_queued_z_report(&conn, "z-auth");
        conn.execute(
            "UPDATE parity_sync_queue SET status='failed', attempts=1,
                error_message='HTTP_401_CLIENT_ERROR' WHERE record_id='z-auth'",
            [],
        )
        .unwrap();
        crate::support::identity::local(&conn).unwrap()
    };
    let status = || {
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM parity_sync_queue WHERE record_id='z-auth' AND attempts=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let accepted = json!({"success":true,"terminal":{
        "organization_id":scope.organization_id,
        "branch_id":scope.branch_id,
        "terminal_id":scope.terminal_id
    }});
    let mut wrong_branch = accepted.clone();
    wrong_branch["terminal"]["branch_id"] = json!("different");
    for answer in [json!({"success":true}), wrong_branch] {
        send_terminal_heartbeat_with_sender(&db, &state, true, |_| async { Ok(answer) })
            .await
            .unwrap();
        assert_eq!(status(), "failed");
    }
    let stale = accepted.clone();
    send_terminal_heartbeat_with_sender(&db, &state, true, |_| {
        state.clear_remote_auth_pause();
        async move { Ok(stale) }
    })
    .await
    .unwrap();
    assert_eq!(status(), "failed");
    send_terminal_heartbeat_with_sender(&db, &state, true, |_| async { Ok(accepted) })
        .await
        .unwrap();
    assert_eq!(status(), "pending");
}

#[test]
fn older_sync_success_cannot_clear_a_newer_heartbeat_pause_revision() {
    let sync_state = SyncState::new();
    let older_sync = sync_state
        .begin_remote_auth_attempt()
        .expect("unpaused sync may capture an auth revision");
    let revision_before_pause = sync_state.remote_auth_revision();

    sync_state.pause_remote_auth(
        sync_state.remote_auth_revision(),
        "terminal_identity_out_of_sync",
        r#"{"code":"terminal_not_found"}"#,
        None,
        None,
        Some("terminal_not_found".to_string()),
    );

    assert!(sync_state.remote_auth_revision() > revision_before_pause);
    assert!(!sync_state.clear_remote_auth_pause_if_current(older_sync));
    let snapshot = sync_state.remote_auth_snapshot();
    assert!(snapshot.remote_auth_paused);
    assert_eq!(
        snapshot.remote_auth_code.as_deref(),
        Some("terminal_not_found")
    );
}

#[test]
fn older_heartbeat_success_cannot_clear_a_newer_sync_pause_revision() {
    let sync_state = SyncState::new();
    let older_heartbeat = sync_state
        .begin_remote_auth_attempt()
        .expect("unpaused heartbeat may capture an auth revision");

    sync_state.pause_remote_auth(
        sync_state.remote_auth_revision(),
        "invalid_terminal_credentials",
        r#"{"code":"invalid_terminal_api_key","terminalActive":true}"#,
        None,
        None,
        Some("invalid_terminal_api_key".to_string()),
    );

    assert!(!sync_state.clear_remote_auth_pause_if_current(older_heartbeat));
    assert!(sync_state.remote_auth_snapshot().remote_auth_paused);
}

#[test]
fn explicit_auth_clear_invalidates_an_inflight_force_sync_revision() {
    let sync_state = SyncState::new();
    let inflight_force_sync = sync_state
        .begin_remote_auth_attempt()
        .expect("force sync captures the live auth revision");
    let revision_before_clear = sync_state.remote_auth_revision();

    sync_state.clear_remote_auth_pause();

    assert!(sync_state.remote_auth_revision() > revision_before_clear);
    assert!(!sync_state.clear_remote_auth_pause_if_current(inflight_force_sync));
}

#[test]
#[serial_test::serial]
fn pause_then_clear_in_success_to_parity_gap_rejects_the_legacy_auth_token() {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let db = test_db();
    let sync_state = SyncState::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let legacy_auth_attempt = sync_state
        .begin_remote_auth_attempt()
        .expect("legacy cycle captures auth revision");
    let binding = crate::repairs::acquire_terminal_binding_lease()
        .expect("capture terminal binding generation");
    let generation = binding.generation();
    drop(binding);

    sync_state.pause_remote_auth(
        sync_state.remote_auth_revision(),
        "terminal_identity_out_of_sync",
        r#"{"code":"terminal_not_found"}"#,
        None,
        None,
        Some("terminal_not_found".to_string()),
    );
    sync_state.clear_remote_auth_pause();
    assert!(!sync_state.is_remote_auth_paused());

    let initial_error =
        initial_parity_binding_lease(&db, &sync_state, Some(&cancel), legacy_auth_attempt)
            .expect_err("newer pause/clear revision must close the parity gap");
    assert_eq!(
        initial_error,
        sync_queue::ParityClaimGateBlock::RemoteAuthPaused
    );
    let per_item_error = acquire_live_parity_claim_gate(
        &db,
        &sync_state,
        Some(&cancel),
        generation,
        legacy_auth_attempt.revision,
    )
    .expect_err("per-item gate must reject the stale legacy revision too");
    assert_eq!(
        per_item_error,
        sync_queue::ParityClaimGateBlock::RemoteAuthPaused
    );
}

/// Π1 (21/10/2026), P8: a Repairs access decision during a parity cycle
/// neither refuses the per-item gate nor moves the binding generation the
/// cycle captured; a pending access decision is not a rebind.
#[test]
#[serial_test::serial]
fn a_repairs_access_decision_never_moves_the_parity_binding_generation() {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let scope = serde_json::json!({
        "version": 1,
        "organization_id": "11111111-1111-4111-8111-111111111111",
        "branch_id": "22222222-2222-4222-8222-222222222222",
        "terminal_id": "terminal-alpha",
        "scope_token": "33333333-3333-4333-8333-333333333333",
        "scope_epoch": 7,
        "transition_pending": true,
        "reset_pending": false,
        "pending_purpose": {
            "kind": "access_reconciliation",
            "binding_digest": null,
            "verified": false,
        },
        "offline_terminal_token": null,
        "offline_sequence_lease_start": null,
        "offline_sequence_lease_end": null,
    });
    let _keys = crate::tests::fake_keyring::install_seeded([(
        crate::storage::KEY_REPAIR_SCOPE_V1,
        scope.to_string(),
    )]);
    let db = test_db();
    let sync_state = SyncState::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let auth_attempt = sync_state
        .begin_remote_auth_attempt()
        .expect("the cycle captures its auth revision");
    let initial = initial_parity_binding_lease(&db, &sync_state, Some(&cancel), auth_attempt)
        .expect("a pending Repairs decision is not a terminal rebind");
    let generation = initial.generation();
    drop(initial);

    let decision = crate::repairs::start_authoritative_access_decision().unwrap();
    crate::repairs::latch_authoritative_access_pending(decision).unwrap();
    crate::repairs::latch_startup_access_pending().unwrap();

    let per_item = acquire_live_parity_claim_gate(
        &db,
        &sync_state,
        Some(&cancel),
        generation,
        auth_attempt.revision,
    )
    .expect("the per-item gate admits the same binding generation");
    assert_eq!(per_item.generation(), generation);
}

#[test]
fn bounded_parity_auth_projection_contains_no_response_text_or_terminal_id() {
    let error = bounded_parity_terminal_auth_error(ParityTerminalAuthFailure {
        code: ParityTerminalAuthCode::TerminalIdentityMismatch,
        terminal_active: Some(true),
    });
    assert_eq!(
        serde_json::from_str::<Value>(&error).expect("bounded auth JSON"),
        serde_json::json!({
            "success": false,
            "error": "POS_TERMINAL_AUTH_REQUIRED",
            "code": "terminal_identity_mismatch",
            "terminalActive": true,
        })
    );
    assert!(!error.contains("PRIVATE-PROVIDER-TEXT"));
    assert!(!error.contains("terminal-private-identifier"));
    assert!(error.len() < 256);
}

#[tokio::test]
async fn parity_partial_result_never_becomes_a_full_success_tick() {
    let sync_state = SyncState::new();
    let auth_attempt = sync_state
        .begin_remote_auth_attempt()
        .expect("capture full tick auth revision");
    let mut summary = empty_parity_summary();
    summary.batch_success = false;
    summary.processed = 1;
    summary.failed = 1;
    summary.queue_status.failed = 1;
    let outcome = complete_native_background_sync_tick(
        RemoteAuthExecutionOutcome::Success(
            SyncCycleReport {
                synced: 2,
                pull_error: None,
                orders_pull_incomplete: false,
            },
            auth_attempt,
        ),
        |_auth_attempt| async {
            ParitySyncExecutionOutcome::Partial(summary, "PARITY_SYNC_PARTIAL")
        },
    )
    .await;
    assert_eq!(
        outcome,
        NativeSyncTickOutcome::Partial {
            synced: 3,
            error: "PARITY_SYNC_PARTIAL".to_string(),
        }
    );
}

#[test]
fn live_gate_blocks_have_bounded_non_success_outcomes() {
    for (block, expected) in [
        (sync_queue::ParityClaimGateBlock::RemoteAuthPaused, "paused"),
        (sync_queue::ParityClaimGateBlock::ResetPending, "reset"),
        (sync_queue::ParityClaimGateBlock::Cancelled, "partial"),
        (sync_queue::ParityClaimGateBlock::RebindPending, "partial"),
    ] {
        let outcome = parity_outcome_for_gate_block(empty_parity_summary(), block);
        let actual = match outcome {
            ParitySyncExecutionOutcome::Paused(summary) => {
                assert_eq!(summary.batch_block, Some(block));
                "paused"
            }
            ParitySyncExecutionOutcome::Reset(summary) => {
                assert_eq!(summary.batch_block, Some(block));
                "reset"
            }
            ParitySyncExecutionOutcome::Partial(summary, error) => {
                assert_eq!(summary.batch_block, Some(block));
                assert!(matches!(
                    error,
                    "SYNC_CANCELLED" | "TERMINAL_REBIND_PENDING"
                ));
                "partial"
            }
            _ => "unexpected",
        };
        assert_eq!(actual, expected);
    }
}

#[test]
fn exact_item_boundary_preserves_only_actionable_bounded_errors() {
    for code in [
        "PARITY_ITEM_ID_INVALID",
        "REPAIR_TYPED_CONFLICT_REQUIRED",
        "REPAIR_SETTLEMENT_ROUTE_REQUIRED",
    ] {
        assert_eq!(bounded_renderer_item_error(code.to_string()), code);
    }
    for untrusted in [
        "database path C:\\private\\queue.sqlite failed",
        "provider returned PRIVATE BODY",
        "unknown queue invariant",
    ] {
        assert_eq!(
            bounded_renderer_item_error(untrusted.to_string()),
            "PARITY_SYNC_FAILED"
        );
    }
}

#[test]
fn monetary_dead_letter_projection_emits_each_safe_category_once() {
    let dead_letters = vec![
        sync_queue::MonetaryDeadLetter {
            category: sync_queue::MonetaryDeadLetterCategory::Payment,
        },
        sync_queue::MonetaryDeadLetter {
            category: sync_queue::MonetaryDeadLetterCategory::PaymentAdjustment,
        },
    ];
    let mut emitted = Vec::new();
    emit_monetary_dead_letters_with(&dead_letters, |event| {
        emitted.push(serde_json::to_value(event).expect("serialize safe dead-letter"));
    });
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0], serde_json::json!({ "category": "payment" }));
    assert_eq!(
        emitted[1],
        serde_json::json!({ "category": "payment_adjustment" })
    );
    let exposed = Value::Array(emitted).to_string();
    for forbidden in [
        "PRIVATE-REMOTE-ERROR",
        "PRIVATE-PAYLOAD",
        "item_id",
        "entity_id",
        "record_id",
    ] {
        assert!(!exposed.contains(forbidden));
    }
}

/// `recovery:shift-conflict` had no listener and only the legacy queue
/// emitted it; a refused offline check-in in the parity queue reached
/// nobody. Each notice of a pass is now emitted, with machine codes only.
#[test]
fn shift_conflict_notices_reach_the_recovery_event() {
    struct Sink(std::sync::Mutex<Vec<(String, Value)>>);
    impl TerminalEventSink for Sink {
        fn emit_json(&self, event: &str, payload: Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
    }
    let sink = Sink(std::sync::Mutex::new(Vec::new()));
    emit_shift_conflicts(
        &sink,
        &[
            sync_queue::ShiftConflictNotice {
                shift_id: "shift-offline".to_string(),
                code: sync_queue::OFFLINE_CHECK_IN_CONFLICT.to_string(),
                reason: Some("waiter_terminal".to_string()),
            },
            sync_queue::ShiftConflictNotice {
                shift_id: "shift-elsewhere".to_string(),
                code: sync_queue::SHIFT_CONFLICT.to_string(),
                reason: None,
            },
        ],
    );
    assert_eq!(
        sink.0.into_inner().unwrap(),
        vec![
            (
                "recovery:shift-conflict".to_string(),
                serde_json::json!({ "shiftId": "shift-offline", "code": "OFFLINE_CHECK_IN_CONFLICT", "reason": "waiter_terminal" })
            ),
            (
                "recovery:shift-conflict".to_string(),
                serde_json::json!({ "shiftId": "shift-elsewhere", "code": "SHIFT_CONFLICT" })
            ),
        ]
    );
}

fn seed_active_cashier(db: &DbState, branch_id: &str, terminal_id: &str) {
    seed_active_cashier_in_currency(db, branch_id, terminal_id, "EUR");
}

fn seed_active_cashier_in_currency(
    db: &DbState,
    branch_id: &str,
    terminal_id: &str,
    currency: &str,
) {
    let conn = db.conn.lock().unwrap();
    for (category, key, value) in [
        ("terminal", "branch_id", branch_id),
        ("restaurant", "store_currency_branch_id", branch_id),
        ("restaurant", "store_currency_available", "true"),
        ("restaurant", "store_currency_source", "branch_country"),
        ("restaurant", "currency", currency),
    ] {
        db::set_setting(&conn, category, key, value).unwrap();
    }

    conn.execute(
        "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents,
                status, sync_status, created_at, updated_at, currency
            ) VALUES (
                ?1, ?2, 'Cashier', ?3, ?4, 'cashier',
                datetime('now'), 100.0, 10000,
                'active', 'pending', datetime('now'), datetime('now'), ?5
            )",
        params![
            format!("cashier-shift-{branch_id}-{terminal_id}"),
            format!("cashier-staff-{branch_id}-{terminal_id}"),
            branch_id,
            terminal_id,
            currency,
        ],
    )
    .unwrap();
}

#[test]
fn finish_work_frozen_legacy_insert_uses_original_opening() {
    let db = test_db();
    let payload = serde_json::json!({"orderData":{"branchId":"branch-unit","currency":"CHF","totalAmount":12,
        "items":[{"name":"Meal","price":12,"quantity":1}],"ghost_metadata":{"room_charge":{"currency":"CHF"}}}});
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("INSERT INTO orders(id,order_number,branch_id,items,total_amount,total_amount_cents,status,order_type,created_at,updated_at)
            VALUES ('local','1','branch-unit','[]',12,1200,'pending','dine-in','2026-12-01T19:54:00Z','2026-12-01T20:40:00Z');").unwrap();
        for id in ["local", "queued", "supplied"] {
            let mut body = payload.clone();
            if id == "supplied" {
                body["orderData"]["created_at"] = serde_json::json!("2026-12-01T19:53:00Z");
            }
            conn.execute("INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key,status,created_at,updated_at)
                VALUES ('order',?1,'insert',?2,?1,'pending','2026-12-01 19:55:00','2026-12-01 20:10:00')",
                params![id,body.to_string()]).unwrap();
        }
    }
    let claimed = claim_pending_sync_items(&db.conn.lock().unwrap(), 10).unwrap();
    assert_eq!(claimed.len(), 3);
    for item in claimed {
        let body = serde_json::from_str(&item.4).unwrap();
        let op =
            build_normalized_order_operation(&db, &item.2, "insert", &body, "branch-unit").unwrap();
        let minute = match item.2.as_str() {
            "local" => 54,
            "queued" => 55,
            _ => 53,
        };
        assert_eq!(
            crate::sync_queue::parse_queue_timestamp(
                op["data"]["created_at"].as_str().unwrap_or("")
            ),
            crate::sync_queue::parse_queue_timestamp(&format!("2026-12-01T19:{minute}:00Z")),
            "{}",
            item.2
        );
    }
}

#[test]
fn order_currency_snapshot_survives_country_change_and_queued_rebuild() {
    let db = test_db();
    seed_active_cashier_in_currency(&db, "branch-unit", "terminal-unit", "CHF");
    let invalidator = CountingPrintQueueInvalidator::default();
    let payload = serde_json::json!({"clientRequestId":"folio-currency-order", "branchId":"branch-unit", "terminalId":"terminal-unit",
            "items":[{"name":"Coffee", "quantity":1, "price":3}], "subtotal":3,"totalAmount":3,"orderType":"dine-in","status":"pending",
            "paymentMethod":"room_charge","roomId":"room-unit","currency":"CHF",
            "ghost_metadata":{"room_charge":{"currency":"CHF","room_id":"room-unit"}}});
    let created = create_order(&db, &payload, &invalidator).unwrap();
    let id = created["orderId"].as_str().unwrap();
    assert_eq!(get_order_by_id(&db, id).unwrap()["currency"], "CHF");
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "restaurant", "currency", "EUR").unwrap();
    }
    let duplicate = create_order(&db, &payload, &invalidator).unwrap();
    assert_eq!(duplicate["orderId"], id);
    let normalized =
        build_normalized_order_operation(&db, id, "insert", &payload, "branch-unit").unwrap();
    assert_eq!(normalized["data"]["currency"], "CHF");
    assert_eq!(normalized["data"]["room_id"], "room-unit");
    let conn = db.conn.lock().unwrap();
    let body: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["currency"],
        "CHF"
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM order_payments WHERE order_id=?1",
            [id],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    // Hotel simulation #48: an unknown room charge outcome no longer refuses the sale.
    assert!(crate::commands::ecr::direct_sale_admission(&conn, id, None).is_ok());
    conn.execute("UPDATE orders SET ghost_metadata=json_set(ghost_metadata,'$.room_charge.applied',json('false')) WHERE id=?1", [id]).unwrap();
    assert!(crate::commands::ecr::direct_sale_admission(&conn, id, None).is_ok());
    conn.execute("UPDATE orders SET payment_status='paid' WHERE id=?1", [id])
        .unwrap();
    persist_room_charge_response(
        &conn,
        id,
        &serde_json::json!({"roomCharge":{"applied":false}}),
    )
    .unwrap();
    assert_eq!(
        conn.query_row("SELECT payment_status FROM orders WHERE id=?1", [id], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "paid"
    );
}

#[test]
fn order_currency_shift_change_refuses_new_order_but_proof_preserves_outbox_identity() {
    let db = test_db();
    seed_active_cashier(&db, "branch-unit", "terminal-unit");
    let invalidator = CountingPrintQueueInvalidator::default();
    let payload = serde_json::json!({"clientRequestId":"unit-proof", "branchId":"branch-unit", "terminalId":"terminal-unit", "items":[{"name":"Coffee","quantity":1,"price":3}],"totalAmount":3,"orderType":"pickup","currency":"EUR", "paymentMethod":"room_charge", "ghost_metadata":{"room_charge":{"currency":"EUR","room_id":"room-1"}}});
    let created = create_order(&db, &payload, &invalidator).unwrap();
    let id = created["orderId"].as_str().unwrap();
    let original =
        build_normalized_order_operation(&db, id, "insert", &payload, "branch-unit").unwrap();
    {
        let conn = db.conn.lock().unwrap();
        persist_room_charge_response(&conn, id, &serde_json::json!({"success":true})).unwrap();
        // Hotel simulation #48: an unknown room charge outcome refuses neither the sale nor the
        // cancel (repo-core: never stop a till from taking a payment; the server owns the outcome).
        assert!(crate::commands::ecr::direct_sale_admission(&conn, id, None).is_ok());
        assert_ne!(
            crate::commands::orders::cancel_refusal_code(&conn, id).unwrap(),
            Some("FOLIO_CHARGE_RECONCILIATION_REQUIRED")
        );
        persist_room_charge_response(
            &conn,
            id,
            &serde_json::json!({"roomCharge":{"applied":true}}),
        )
        .unwrap();
        assert_eq!(
            conn.query_row("SELECT folio_charged FROM orders WHERE id=?1", [id], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );
        persist_room_charge_response(
            &conn,
            id,
            &serde_json::json!({"roomCharge":{"applied":false}}),
        )
        .unwrap();
        assert_eq!(
            conn.query_row("SELECT folio_charged FROM orders WHERE id=?1", [id], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );
        db::set_setting(&conn, "restaurant", "currency", "CHF").unwrap();
        conn.execute("UPDATE orders SET status='ready' WHERE id=?1", [id])
            .unwrap();
    }
    let rebuilt =
        build_normalized_order_operation(&db, id, "insert", &payload, "branch-unit").unwrap();
    assert_eq!(original["data"], rebuilt["data"]);
    let mut new = payload.clone();
    new["clientRequestId"] = serde_json::json!("new-unit");
    new["currency"] = serde_json::json!("CHF");
    new["ghost_metadata"]["room_charge"]["currency"] = serde_json::json!("CHF");
    assert!(create_order(&db, &new, &invalidator)
        .unwrap_err()
        .contains("SHIFT_CURRENCY_MISMATCH"));
}

#[test]
fn order_currency_new_order_refuses_unknown_or_stale_unit_before_insert() {
    let db = test_db();
    seed_active_cashier(&db, "branch-unit", "terminal-unit");
    let payload = serde_json::json!({"clientRequestId":"unknown-new", "branchId":"branch-unit", "terminalId":"terminal-unit", "items":[{"name":"Coffee","quantity":1,"price":3}],"totalAmount":3,"orderType":"pickup","currency":"CHF"});
    let invalidator = CountingPrintQueueInvalidator::default();
    assert!(create_order(&db, &payload, &invalidator)
        .unwrap_err()
        .contains("CURRENCY"));
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "restaurant", "store_currency_available", "false").unwrap();
    }
    assert!(create_order(&db, &payload, &invalidator)
        .unwrap_err()
        .contains("CURRENCY"));
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM orders", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn retail_replay_preserves_variant_and_fractional_quantity() {
    let items = serde_json::json!([{
        "menu_item_id": "11111111-1111-4111-8111-111111111111",
        "retail_variant_id": "22222222-2222-4222-8222-222222222222",
        "name": "Brown rice", "quantity": 0.333,
        "unit_price": 1.0 / 0.333, "total_price": 1.0,
        "vat_category_code": "VAT_13", "price_includes_vat": true
    }]);
    let replay = normalize_order_items_for_sync(&items);
    assert_eq!(
        replay[0]["retail_variant_id"],
        items[0]["retail_variant_id"]
    );
    assert_eq!(replay[0]["quantity"], 0.333);
    assert_eq!(replay[0]["total_price"], 1.0);
    assert_eq!(replay[0]["vat_category_code"], "VAT_13");
    assert_eq!(
        normalize_order_items_customizations_for_sync(&items)[0]["retail_variant_id"],
        items[0]["retail_variant_id"]
    );

    let db = test_db();
    seed_active_cashier(&db, "retail-branch", "retail-terminal");
    let payload = serde_json::json!({
        "clientRequestId": "retail-variant-create", "organizationId": "retail-org",
        "branchId": "retail-branch", "terminalId": "retail-terminal", "currency": "EUR",
        "items": items, "subtotal": 1.0, "totalAmount": 1.0,
        "orderType": "pickup", "status": "pending"
    });
    let created = create_order(&db, &payload, &CountingPrintQueueInvalidator::default()).unwrap();
    let id = created["orderId"].as_str().unwrap();
    let saved = get_order_by_id(&db, id).unwrap();
    let saved_items: Value = match &saved["items"] {
        Value::String(raw) => serde_json::from_str(raw).unwrap(),
        other => other.clone(),
    };
    assert_eq!(
        saved_items[0]["retail_variant_id"],
        items[0]["retail_variant_id"]
    );
    assert_eq!(saved_items[0]["quantity"], 0.333);
    let queued =
        build_normalized_order_operation(&db, id, "insert", &payload, "retail-branch").unwrap();
    assert_eq!(
        queued["items"][0]["retail_variant_id"],
        items[0]["retail_variant_id"]
    );
    assert_eq!(queued["items"][0]["quantity"], 0.333);
}

#[test]
fn normalize_order_items_customizations_for_sync_converts_arrays_to_objects() {
    let items = serde_json::json!([{
        "menu_item_id": "00000000-0000-0000-0000-000000000001",
        "quantity": 1,
        "unit_price": 6.4,
        "name": "Crepe",
        "customizations": [{
            "optionId": "extra-honey",
            "name": "Extra Honey"
        }]
    }]);

    let normalized = normalize_order_items_customizations_for_sync(&items);
    let customizations = normalized
        .get(0)
        .and_then(|item| item.get("customizations"))
        .and_then(Value::as_object)
        .expect("customizations object");

    assert_eq!(
        customizations.get("extra-honey"),
        Some(&serde_json::json!({
            "optionId": "extra-honey",
            "name": "Extra Honey"
        }))
    );
}

fn insert_order_sync_queue_row(db: &DbState, order_id: &str, max_retries: i64) -> i64 {
    let conn = db.conn.lock().unwrap();
    let idem = format!("order:{order_id}:insert");
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, retry_delay_ms
             ) VALUES ('order', ?1, 'insert', '{}', ?2, 'pending', 0, ?3, 1000)",
        params![order_id, idem, max_retries],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn load_sync_item(db: &DbState, id: i64) -> SyncItem {
    let conn = db.conn.lock().unwrap();
    conn.query_row(
        "SELECT id, entity_type, entity_id, operation, payload, idempotency_key,
                    retry_count, max_retries, next_retry_at,
                    COALESCE(retry_delay_ms, 5000), remote_receipt_id
             FROM sync_queue
             WHERE id = ?1",
        params![id],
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
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
            ))
        },
    )
    .unwrap()
}

fn spawn_single_json_response_server<AssertFn>(
    body: String,
    assert_request: AssertFn,
) -> (String, std::thread::JoinHandle<()>)
where
    AssertFn: FnOnce(&str) + Send + 'static,
{
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock server address");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept mock request");
        let mut buffer = vec![0u8; 16 * 1024];
        let bytes_read = stream.read(&mut buffer).expect("read mock request");
        let request = String::from_utf8_lossy(&buffer[..bytes_read]).to_string();
        assert_request(&request);

        let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        stream
            .write_all(response.as_bytes())
            .expect("write mock response");
    });

    (format!("http://{}", addr), handle)
}

fn spawn_timed_single_json_response_server<AssertFn>(
    body: String,
    assert_request: AssertFn,
) -> (String, std::thread::JoinHandle<()>)
where
    AssertFn: FnOnce(&str) + Send + 'static,
{
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind timed mock server");
    listener
        .set_nonblocking(true)
        .expect("set timed mock server nonblocking");
    let addr = listener.local_addr().expect("timed mock server address");
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(accepted) => break accepted,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for background repair request"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("accept timed mock request: {error}"),
            }
        };
        stream
            .set_nonblocking(false)
            .expect("restore blocking timed mock stream");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .expect("set timed mock read timeout");
        let mut buffer = vec![0u8; 32 * 1024];
        let bytes_read = stream.read(&mut buffer).expect("read timed mock request");
        let request = String::from_utf8_lossy(&buffer[..bytes_read]).to_string();
        assert_request(&request);

        let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        stream
            .write_all(response.as_bytes())
            .expect("write timed mock response");
    });

    (format!("http://{}", addr), handle)
}

fn spawn_json_sequence_server(
    responses: Vec<(String, String)>,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sequence server");
    let addr = listener.local_addr().expect("mock sequence server address");
    let scripted = Arc::new(Mutex::new(responses));
    let scripted_for_thread = Arc::clone(&scripted);

    let handle = std::thread::spawn(move || loop {
        let next = {
            let mut scripted = scripted_for_thread.lock().expect("lock scripted responses");
            if scripted.is_empty() {
                break;
            }
            scripted.remove(0)
        };

        let (expected_path, body) = next;
        let (mut stream, _) = listener.accept().expect("accept mock request");
        let mut buffer = vec![0u8; 32 * 1024];
        let bytes_read = stream.read(&mut buffer).expect("read mock request");
        let request = String::from_utf8_lossy(&buffer[..bytes_read]).to_string();
        let request_line = request.lines().next().unwrap_or_default().to_string();
        assert!(
            request_line.contains(&expected_path),
            "expected path {expected_path}, got request line {request_line}"
        );

        let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
        stream
            .write_all(response.as_bytes())
            .expect("write mock response");
    });

    (format!("http://{}", addr), handle)
}

fn insert_minimal_order(db: &DbState, order_id: &str, sync_status: &str) {
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (10.0 → 1000).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES (?1, '[]', 10.0, 1000, 'pending', ?2, datetime('now'), datetime('now'))",
            params![order_id, sync_status],
        )
        .unwrap();
}

fn cache_menu_section(db: &DbState, cache_key: &str, items: Value) {
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO menu_cache (cache_key, data, updated_at)
             VALUES (?1, ?2, datetime('now'))
             ON CONFLICT(cache_key) DO UPDATE SET
               data = excluded.data,
               updated_at = excluded.updated_at",
        params![cache_key, items.to_string()],
    )
    .unwrap();
}

fn insert_queue_failure_row(
    db: &DbState,
    entity_id: &str,
    status: &str,
    last_error: &str,
    next_retry_at: Option<&str>,
) -> i64 {
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, next_retry_at, retry_delay_ms,
                 last_error, updated_at
             ) VALUES (
                 'order', ?1, 'insert', '{}', ?2,
                 ?3, 1, 5, ?4, 1000,
                 ?5, datetime('now')
             )",
        params![
            entity_id,
            format!("order:{entity_id}:failure"),
            status,
            next_retry_at,
            last_error
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn insert_order_update_queue_row(
    db: &DbState,
    entity_id: &str,
    queue_status: &str,
    payload_status: Option<&str>,
    synced_at: Option<&str>,
    last_error: Option<&str>,
) -> i64 {
    let conn = db.conn.lock().unwrap();
    let payload = match payload_status {
        Some(status) => serde_json::json!({
            "orderId": entity_id,
            "status": status
        }),
        None => serde_json::json!({
            "orderId": entity_id
        }),
    };
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, synced_at, last_error, updated_at
             ) VALUES (
                 'order', ?1, 'update', ?2, ?3,
                 ?4, 1, 5, ?5, ?6, datetime('now')
             )",
        params![
            entity_id,
            payload.to_string(),
            format!("order:{entity_id}:update:{}", Uuid::new_v4()),
            queue_status,
            synced_at,
            last_error,
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn validate_menu_items_against_cache_skips_explicit_manual_items_only() {
    let db = test_db();
    cache_menu_section(
        &db,
        "subcategories",
        serde_json::json!([
            { "id": "11111111-1111-4111-8111-111111111111", "name": "Synced Item" }
        ]),
    );

    let valid_items = serde_json::json!([
        {
            "menu_item_id": "11111111-1111-4111-8111-111111111111",
            "name": "Synced Item"
        },
        {
            "menu_item_id": "manual",
            "is_manual": true,
            "name": "Open Price Espresso"
        },
        {
            "menu_item_id": null,
            "is_manual": true,
            "name": "Open Price Cake"
        }
    ]);

    assert!(validate_menu_items_against_cache(&db, &valid_items).is_ok());

    let invalid_items = serde_json::json!([
        {
            "menu_item_id": "manual",
            "name": "Bare legacy sentinel"
        }
    ]);

    assert_eq!(
        validate_menu_items_against_cache(&db, &invalid_items).unwrap_err(),
        vec!["manual".to_string()]
    );
}

#[test]
fn vertical_readiness_legacy_replay_keeps_catalog_staff_and_deposit_roles() {
    let input = serde_json::json!([
        {"menu_item_id":"33333333-3333-4333-8333-333333333333", "retail_product_id":"33333333-3333-4333-8333-333333333333", "name":"Rice", "quantity":1, "unit_price":10, "vat_category_code":"gr_reduced_13"},
        {"service_id":"44444444-4444-4444-8444-444444444444", "staff_id":"stylist", "name":"Haircut", "quantity":1, "unit_price":25},
        {"is_manual":true, "line_role":"deposit", "name":"Deposit", "quantity":1, "unit_price":2}
    ]);
    let output = normalize_order_items_for_sync(&input);
    assert_eq!(
        output[0]["retail_product_id"],
        input[0]["retail_product_id"]
    );
    assert_eq!(output[0]["vat_category_code"], "gr_reduced_13");
    assert_eq!(output[1]["staff_id"], "stylist");
    assert_eq!(output[2]["line_role"], "deposit");
    assert_eq!(output[2]["is_manual"], true);
    assert!(output[0].get("line_role").is_none());
    assert!(output[0].get("is_manual").is_none());
    let mut direct = serde_json::json!({});
    retain_vertical_order_line_fields(
        &mut direct,
        &serde_json::json!({"retailProductId":"product", "staffId":"staff", "lineRole":"deposit", "isManual":true}),
    );
    assert_eq!(direct["retail_product_id"], "product");
    assert_eq!(direct["staff_id"], "staff");
    assert_eq!(direct["line_role"], "deposit");
    assert_eq!(direct["is_manual"], true);
}

#[test]
fn validate_menu_items_against_cache_admits_retail_and_service_lines_with_a_menu_cache() {
    // A store with both a menu and products (bakery, salon selling
    // shampoo) used to have every retail line rejected once the menu
    // cache held any item, because retail ids never enter the menu cache.
    let db = test_db();
    cache_menu_section(
        &db,
        "subcategories",
        serde_json::json!([
            { "id": "11111111-1111-4111-8111-111111111111", "name": "Croissant" }
        ]),
    );

    let mixed = serde_json::json!([
        { "menu_item_id": "11111111-1111-4111-8111-111111111111", "name": "Croissant" },
        {
            "menu_item_id": "33333333-3333-4333-8333-333333333333",
            "retail_product_id": "33333333-3333-4333-8333-333333333333",
            "name": "Shampoo"
        },
        {
            "menu_item_id": null,
            "service_id": "44444444-4444-4444-8444-444444444444",
            "name": "Haircut"
        }
    ]);
    assert!(validate_menu_items_against_cache(&db, &mixed).is_ok());

    // An unmarked unknown id is still refused.
    let stale = serde_json::json!([
        { "menu_item_id": "33333333-3333-4333-8333-333333333333", "name": "Shampoo" }
    ]);
    assert_eq!(
        validate_menu_items_against_cache(&db, &stale).unwrap_err(),
        vec!["33333333-3333-4333-8333-333333333333".to_string()]
    );
}

fn update_order_status(db: &DbState, order_id: &str, status: &str, sync_status: &str) {
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders
             SET status = ?1,
                 sync_status = ?2,
                 updated_at = datetime('now')
             WHERE id = ?3",
        params![status, sync_status, order_id],
    )
    .unwrap();
}

fn set_terminal_setting(db: &DbState, key: &str, value: &str) {
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", key, value).expect("set terminal setting");
}

fn insert_sync_queue_row(db: &DbState, entity_type: &str, status: &str) {
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, retry_delay_ms
             ) VALUES (?1, ?2, 'insert', '{}', ?3, ?4, 0, 5, 1000)",
        params![
            entity_type,
            format!("{entity_type}-entity"),
            format!("{entity_type}:{}", Uuid::new_v4()),
            status,
        ],
    )
    .unwrap();
}

fn insert_parity_sync_queue_row(db: &DbState, table_name: &str, record_id: &str, status: &str) {
    let conn = db.conn.lock().unwrap();
    let id = format!("queue-{}-{}", record_id, Uuid::new_v4());
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status
             ) VALUES (?1, ?2, ?3, 'UPDATE', '{}', 'org-test',
                       datetime('now'), 0, 1000, 1, 'orders', 'server-wins', 1, ?4)",
        params![id, table_name, record_id, status],
    )
    .unwrap();
}

#[test]
fn sync_status_merges_safe_parity_counts_without_payload_or_error_text() {
    let db = test_db();
    let sync_state = SyncState::new();
    let sensitive_payload = "PRIVATE-PARITY-PAYLOAD-MUST-NOT-RENDER";
    let rows = [
        ("parity-pending", "pending", 0, None),
        ("parity-processing", "processing", 0, None),
        (
            "parity-quarantined",
            "failed",
            0,
            Some("REPAIR_RESERVED_OWNER_QUARANTINED"),
        ),
        (
            "parity-dead-letter",
            "failed",
            10,
            Some("PRIVATE-REMOTE-ERROR"),
        ),
        (
            "parity-conflict",
            "conflict",
            0,
            Some("PRIVATE-CONFLICT-BODY"),
        ),
    ];
    {
        let conn = db.conn.lock().expect("lock parity status fixture");
        for (id, status, attempts, error_message) in rows {
            conn.execute(
                "INSERT INTO parity_sync_queue (
                         id, table_name, record_id, operation, data, organization_id,
                         created_at, attempts, retry_delay_ms, priority, module_type,
                         conflict_strategy, version, status, error_message
                     ) VALUES (
                         ?1, 'orders', ?1, 'UPDATE', ?2, 'org-status-test',
                         '2026-08-26T00:00:00Z', ?3, 1000, 1, 'orders',
                         'server-wins', 1, ?4, ?5
                     )",
                params![id, sensitive_payload, attempts, status, error_message],
            )
            .expect("seed parity status fixture");
        }
    }

    for status in [
        get_sync_status(&db, &sync_state).expect("command sync status"),
        get_sync_status_for_event(&db, &sync_state, true),
    ] {
        assert_eq!(
            status.pointer("/parityQueue/total").and_then(Value::as_i64),
            Some(5)
        );
        assert_eq!(
            status
                .pointer("/parityQueue/pending")
                .and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(
            status
                .pointer("/parityQueue/inProgress")
                .and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(
            status
                .pointer("/parityQueue/failed")
                .and_then(Value::as_i64),
            Some(2)
        );
        assert_eq!(
            status
                .pointer("/parityQueue/conflicts")
                .and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(
            status
                .pointer("/parityQueue/quarantined")
                .and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(
            status
                .pointer("/parityQueue/deadLettered")
                .and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(status.get("pendingItems").and_then(Value::as_i64), Some(2));
        assert_eq!(status.get("syncErrors").and_then(Value::as_i64), Some(3));
        let exposed = status.to_string();
        for forbidden in [
            sensitive_payload,
            "PRIVATE-REMOTE-ERROR",
            "PRIVATE-CONFLICT-BODY",
            "REPAIR_RESERVED_OWNER_QUARANTINED",
        ] {
            assert!(!exposed.contains(forbidden), "status exposed {forbidden}");
        }
    }
}

#[test]
fn has_outstanding_local_order_queue_returns_true_when_pending_row_exists() {
    // Regression test for the silent revert bug observed 2026-04-22:
    // a freshly-converted pickup→delivery order auto-reverted to
    // pickup because the snapshot guard helper was querying the
    // legacy `sync_queue` table while live writes go to
    // `parity_sync_queue`. The guard always returned false, so the
    // remote-snapshot apply happily overwrote local edits with
    // pre-conversion remote state. This test pins the helper to the
    // active queue table.
    let db = test_db();
    insert_parity_sync_queue_row(&db, "orders", "ord-conv-1", "pending");

    let conn = db.conn.lock().unwrap();
    assert!(
        has_outstanding_local_order_queue(&conn, "ord-conv-1"),
        "pending parity_sync_queue row for orders/ord-conv-1 must register as outstanding"
    );
}

#[test]
fn has_outstanding_local_order_queue_returns_true_for_processing_status() {
    let db = test_db();
    insert_parity_sync_queue_row(&db, "orders", "ord-conv-2", "processing");

    let conn = db.conn.lock().unwrap();
    assert!(
        has_outstanding_local_order_queue(&conn, "ord-conv-2"),
        "an in-flight 'processing' row must still count as outstanding"
    );
}

#[test]
fn has_outstanding_local_order_queue_returns_true_for_legacy_order_rows() {
    let db = test_db();
    insert_order_update_queue_row(&db, "ord-legacy-queue", "pending", None, None, None);

    let conn = db.conn.lock().unwrap();
    assert!(
        has_outstanding_local_order_queue(&conn, "ord-legacy-queue"),
        "legacy sync_queue order rows must block dependent payment sync"
    );
}

#[test]
fn has_outstanding_local_order_queue_returns_false_when_queue_empty() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    assert!(
        !has_outstanding_local_order_queue(&conn, "ord-no-queue"),
        "no parity_sync_queue rows means no outstanding edits"
    );
}

#[test]
fn has_outstanding_local_order_queue_does_not_match_other_orders() {
    let db = test_db();
    insert_parity_sync_queue_row(&db, "orders", "ord-other", "pending");

    let conn = db.conn.lock().unwrap();
    assert!(
        !has_outstanding_local_order_queue(&conn, "ord-mine"),
        "queue rows for a different order must not register as outstanding for this one"
    );
}

#[test]
fn has_outstanding_local_order_queue_does_not_match_other_tables() {
    let db = test_db();
    // Payment-table rows must NOT register as outstanding-order edits
    // even though they share the record_id namespace.
    insert_parity_sync_queue_row(&db, "payments", "ord-mixed", "pending");

    let conn = db.conn.lock().unwrap();
    assert!(
        !has_outstanding_local_order_queue(&conn, "ord-mixed"),
        "payments-table rows must not be confused with orders-table rows"
    );
}

#[test]
fn refreshed_snapshot_keeps_the_recorded_room_charge_outcome() {
    // Hotel simulation #48: the server's copy has no outcome; the refresh must not erase
    // the till's own, or the order can be neither paid nor cancelled.
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");
    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, order_number, items,
                 total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, order_type, status, sync_status, payment_status,
                 ghost_metadata, folio_charged, created_at, updated_at
             ) VALUES (
                 'room-order-48', 'remote-room-order-48', 'ORD-ROOM-48',
                 '[{\"name\":\"Freddo\",\"quantity\":1,\"unit_price\":11,\"total_price\":11}]',
                 11, 1100, 11, 1100, 1.74, 174, 'dine-in', 'pending', 'synced', 'pending',
                 '{\"room_charge\":{\"currency\":\"EUR\",\"folio_id\":\"folio-101\",\"applied\":false}}', 0,
                 datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("insert refused room-charge order");
    assert_eq!(
        crate::commands::orders::cancel_refusal_code(&conn, "room-order-48").unwrap(),
        None,
        "a refused room charge is known: the order may be cancelled"
    );

    let remote_order = serde_json::json!({
        "id": "remote-room-order-48",
        "order_type": "dine-in",
        "status": "pending",
        "payment_status": "pending",
        "total_amount": 11.0,
        "ghost_metadata": {"room_charge": {"currency": "EUR"}},
        "updated_at": "2026-11-28T11:20:00Z"
    });
    sync_remote_order_snapshot_into_local(
        &conn,
        "room-order-48",
        &remote_order,
        "2026-11-28T11:21:00Z",
    )
    .expect("refresh the snapshot");

    let applied: Option<String> = conn
            .query_row("SELECT json_type(ghost_metadata, '$.room_charge.applied') FROM orders WHERE id = 'room-order-48'", [], |row| row.get(0))
            .unwrap();
    assert_eq!(applied.as_deref(), Some("false"));
    assert_eq!(
        crate::commands::orders::cancel_refusal_code(&conn, "room-order-48").unwrap(),
        None,
        "the refresh kept the outcome, so the order is not trapped"
    );
}

fn insert_room_order_with_outcome(
    conn: &Connection,
    id: &str,
    applied: &str,
    folio_charged: i64,
    payment_status: &str,
) {
    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, order_number, items,
                 total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, order_type, status, sync_status, payment_status,
                 ghost_metadata, folio_charged, created_at, updated_at
             ) VALUES (
                 ?1, 'remote-' || ?1, 'ORD-' || ?1,
                 '[{\"name\":\"Freddo\",\"quantity\":1,\"unit_price\":11,\"total_price\":11}]',
                 11, 1100, 11, 1100, 1.74, 174, 'dine-in', 'pending', 'synced', ?4,
                 json_object('room_charge', json_object('currency', 'EUR', 'folio_id', 'folio-101', 'applied', json(?2))), ?3,
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
             )",
            params![id, applied, folio_charged, payment_status],
        )
        .expect("insert room order");
}

fn room_outcome(conn: &Connection, id: &str) -> (Option<String>, i64, String) {
    conn.query_row(
            "SELECT json_type(ghost_metadata, '$.room_charge.applied'), COALESCE(folio_charged, 0), COALESCE(payment_status, '') FROM orders WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

#[test]
fn server_room_charge_outcome_wins_over_the_tills() {
    // Hotel simulation #48: the server owns the outcome (folio_charge_order records it). A
    // till that wrote «not charged» learns «charged» from the server, and the reverse.
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");

    insert_room_order_with_outcome(&conn, "room-up", "false", 0, "pending");
    let charged = serde_json::json!({
        "id": "remote-room-up", "order_type": "dine-in", "status": "pending",
        "payment_status": "paid", "payment_method": "room_charge", "total_amount": 11.0,
        "ghost_metadata": {"room_charge": {"currency": "EUR", "folio_id": "folio-101", "applied": true}},
        "updated_at": "2026-11-28T16:20:00Z"
    });
    sync_remote_order_snapshot_into_local(&conn, "room-up", &charged, "2026-11-28T16:21:00Z")
        .expect("refresh charged");
    stamp_remote_folio_charge(&conn, "room-up", &charged).expect("stamp charged");
    assert_eq!(
        room_outcome(&conn, "room-up"),
        (Some("true".to_string()), 1, "paid".to_string())
    );

    insert_room_order_with_outcome(&conn, "room-down", "true", 1, "paid");
    let refused = serde_json::json!({
        "id": "remote-room-down", "order_type": "dine-in", "status": "pending",
        "payment_status": "pending", "payment_method": null, "total_amount": 11.0,
        "ghost_metadata": {"room_charge": {"currency": "EUR", "folio_id": "folio-101", "applied": false}},
        "updated_at": "2026-11-28T16:20:00Z"
    });
    sync_remote_order_snapshot_into_local(&conn, "room-down", &refused, "2026-11-28T16:21:00Z")
        .expect("refresh refused");
    stamp_remote_folio_charge(&conn, "room-down", &refused).expect("stamp refused");
    let (applied, folio_charged, _) = room_outcome(&conn, "room-down");
    assert_eq!(applied.as_deref(), Some("false"));
    assert_eq!(folio_charged, 0, "the server says the room was not charged");
    assert!(crate::commands::ecr::direct_sale_admission(&conn, "room-down", None).is_ok());
}

#[test]
fn lagged_remote_delivery_payment_delta_requeues_order_update() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, order_number, items,
                 total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, delivery_fee, delivery_fee_cents,
                 order_type, status, sync_status, payment_status,
                 created_at, updated_at
             ) VALUES (
                 'order-lag-delta', 'remote-order-lag-delta', 'ORD-LAG-DELTA',
                 '[{\"name\":\"Chicken\",\"quantity\":1,\"unit_price\":6.4,\"total_price\":6.4}]',
                 7.56, 756, 6.4, 640, 1.16, 116, 0, 0,
                 'delivery', 'pending', 'synced', 'paid',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert lagged order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency,
                 status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-lag-delta', 'order-lag-delta', 'cash', 1.56, 156, 'EUR',
                 'completed', 'pending', 'failed', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert pending payment delta");

    let remote_order = serde_json::json!({
        "id": "remote-order-lag-delta",
        "order_type": "pickup",
        "total_amount": 6.0,
        "total_amount_cents": 600,
        "delivery_fee": 0,
        "updated_at": "2026-04-27T22:05:00Z"
    });

    sync_remote_order_snapshot_into_local(
        &conn,
        "order-lag-delta",
        &remote_order,
        "2026-04-27T22:06:00Z",
    )
    .expect("snapshot guard should skip and requeue");

    let (order_type, total_cents, sync_status): (String, i64, String) = conn
        .query_row(
            "SELECT order_type, total_amount_cents, sync_status
                 FROM orders
                 WHERE id = 'order-lag-delta'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(order_type, "delivery");
    assert_eq!(total_cents, 756);
    assert_eq!(sync_status, "pending");

    let queue_count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-lag-delta'
                   AND status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(queue_count, 1);
    assert!(has_outstanding_local_order_queue(&conn, "order-lag-delta"));
}

#[test]
fn force_requeue_local_order_update_refreshes_failed_order_row() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, order_number, items,
                 total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, delivery_fee, delivery_fee_cents,
                 order_type, status, sync_status, payment_status,
                 created_at, updated_at
             ) VALUES (
                 'order-force-repair', 'remote-order-force-repair', 'ORD-FORCE-REPAIR',
                 '[{\"name\":\"Crepe\",\"quantity\":1,\"unit_price\":6.6,\"total_price\":6.6}]',
                 6.6, 660, 6.6, 660, 1.28, 128, 0, 0,
                 'pickup', 'completed', 'synced', 'paid',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert force repair order");
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-force-repair-order', 'orders', 'order-force-repair', 'UPDATE',
                 '{\"totalAmount\":8.18}', 'org-test',
                 '2000-01-01T00:00:00Z', 3, 1000, 0, 'orders',
                 'server-wins', 1, 'failed', 'old failure'
             )",
        [],
    )
    .expect("insert failed order parity row");

    let queued =
        force_requeue_local_order_update_after_lagged_snapshot(&conn, "order-force-repair")
            .expect("force requeue order");

    assert!(queued);
    let (status, attempts, priority, error_message, data): (
        String,
        i64,
        i64,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT status, attempts, priority, error_message, data
                 FROM parity_sync_queue
                 WHERE id = 'queue-force-repair-order'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&data).unwrap();

    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert_eq!(priority, 2);
    assert_eq!(error_message, None);
    assert_eq!(
        payload.get("totalAmount").and_then(Value::as_f64),
        Some(6.6)
    );
    assert_eq!(
        payload.get("syncRecoveryReason").and_then(Value::as_str),
        Some("remote_snapshot_lags_local_delivery_payment_delta")
    );
}

#[test]
fn force_requeue_local_order_update_preserves_repair_shaped_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, order_number, items,
                 total_amount, total_amount_cents, subtotal, subtotal_cents,
                 order_type, status, sync_status, payment_status,
                 created_at, updated_at
             ) VALUES (
                 'order-force-generic', 'remote-order-force-generic', 'ORD-FORCE-GENERIC',
                 '[{\"name\":\"Service\",\"quantity\":1,\"unit_price\":6.6,\"total_price\":6.6}]',
                 6.6, 660, 6.6, 660, 'pickup', 'completed', 'synced', 'paid',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert local order");
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'repair-force-order-op', 'orders', 'order-force-generic', 'UPDATE',
                 '{\"ciphertext\":\"repair-private-ciphertext\"}', 'repair-private-org',
                 '2000-01-01T00:00:00Z', 3, 1000, 0, 'repairs',
                 'manual', 7, 'conflict', 'repair-private-error'
             )",
        [],
    )
    .expect("insert repair-shaped order row");

    assert!(
        force_requeue_local_order_update_after_lagged_snapshot(&conn, "order-force-generic")
            .expect("force requeue generic order")
    );

    let repair_state: (String, i64, String, String, String, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, module_type, data, organization_id, error_message
                 FROM parity_sync_queue WHERE id = 'repair-force-order-op'",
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
    assert_eq!(repair_state.0, "failed");
    assert_eq!(repair_state.1, 3);
    assert_eq!(repair_state.2, "repairs");
    assert!(repair_state.3.contains("repair-private-ciphertext"));
    assert_eq!(repair_state.4, "repair-private-org");
    assert_eq!(
        repair_state.5.as_deref(),
        Some("REPAIR_RESERVED_OWNER_QUARANTINED")
    );

    let generic_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-force-generic'
                   AND module_type = 'orders'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(generic_rows, 1);
}

#[test]
fn non_repair_unsynced_clear_preserves_repair_shaped_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (id, module_type) in [
        ("generic-driver-row", "financial"),
        ("repair-driver-row", "repairs"),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status
                 ) VALUES (
                     ?1, 'driver_earnings', 'driver-row', 'DELETE', '{}', 'org-test',
                     datetime('now'), 0, 1000, 1, ?2, 'manual', 1, 'conflict'
                 )",
            params![id, module_type],
        )
        .unwrap();
    }

    assert_eq!(
        clear_non_repair_unsynced_parity_items(&conn, "driver_earnings", "driver-row").unwrap(),
        1
    );
    let remaining: Vec<String> = conn
        .prepare("SELECT id FROM parity_sync_queue ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(remaining, vec!["repair-driver-row".to_string()]);
}

#[test]
fn tax_inflated_payment_conflict_repairs_total_and_reviews_bad_delta() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, order_number, items,
                 total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, delivery_fee, delivery_fee_cents,
                 order_type, status, sync_status, payment_status,
                 created_at, updated_at
             ) VALUES (
                 'order-tax-inflated', 'remote-order-tax-inflated', 'ORD-TAX-INFLATED',
                 '[{\"name\":\"Chicken\",\"quantity\":1,\"unit_price\":6.4,\"total_price\":6.4}]',
                 7.56, 756, 6.4, 640, 1.16, 116, 0, 0,
                 'delivery', 'pending', 'synced', 'paid',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert tax-inflated order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency,
                 status, sync_status, sync_state, sync_last_error,
                 created_at, updated_at
             ) VALUES (
                 'payment-tax-inflated-base', 'order-tax-inflated', 'cash', 6.00, 600, 'EUR',
                 'completed', 'synced', 'applied', NULL,
                 datetime('now'), datetime('now')
             ), (
                 'payment-tax-inflated-extra', 'order-tax-inflated', 'cash', 1.56, 156, 'EUR',
                 'completed', 'pending', 'failed', 'Payment exceeds order total',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("insert tax-inflated payments");
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error, retry_delay_ms
             ) VALUES (
                 'payment', 'payment-tax-inflated-extra', 'insert', '{}',
                 'payment-tax-inflated-extra-key', 'failed', 5, 5,
                 'Payment exceeds order total', 1000
             )",
        [],
    )
    .expect("insert payment conflict queue row");

    let repair = repair_tax_inflated_local_order_total_for_payment_conflict(
        &conn,
        "order-tax-inflated",
        "payment-tax-inflated-extra",
        "2026-04-27T22:10:00Z",
    )
    .expect("repair should succeed")
    .expect("repair should apply");

    assert_eq!(repair.previous_total_cents, 756);
    assert_eq!(repair.repaired_total_cents, 640);
    assert_eq!(repair.review_payment_cents, 156);

    let (total_cents, tax_cents, payment_status, sync_status): (i64, i64, String, String) = conn
        .query_row(
            "SELECT total_amount_cents, tax_amount_cents, payment_status, sync_status
                 FROM orders
                 WHERE id = 'order-tax-inflated'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(total_cents, 640);
    assert_eq!(tax_cents, 0);
    assert_eq!(payment_status, "partially_paid");
    assert_eq!(sync_status, "pending");

    let (payment_status, payment_sync_status): (String, String) = conn
        .query_row(
            "SELECT status, sync_status
                 FROM order_payments
                 WHERE id = 'payment-tax-inflated-extra'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(payment_status, "duplicate_review");
    assert_eq!(payment_sync_status, "synced");

    let payment_queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_id = 'payment-tax-inflated-extra'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(payment_queue_status, "synced");

    let order_queue_count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'order-tax-inflated'
                   AND status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(order_queue_count, 1);
}

#[test]
fn tax_inflated_repair_never_fires_for_an_order_storing_its_included_vat() {
    // 07/10/2026: the order stores the VAT inside its 6.40 total. Only a
    // total that carries the VAT on top is "tax inflated".
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, order_number, items, total_amount, total_amount_cents,
                 subtotal, subtotal_cents, tax_amount, tax_amount_cents, delivery_fee,
                 delivery_fee_cents, order_type, status, sync_status, payment_status,
                 created_at, updated_at
             ) VALUES (
                 'order-vat-included', 'remote-order-vat-included', 'ORD-VAT-INCLUDED',
                 '[{\"name\":\"Chicken\",\"quantity\":1,\"unit_price\":6.4,\"total_price\":6.4}]',
                 6.4, 640, 6.4, 640, 1.24, 124, 0, 0, 'delivery', 'pending', 'synced', 'paid',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status, sync_status,
                 sync_state, sync_last_error, created_at, updated_at
             ) VALUES
                 ('payment-vat-base', 'order-vat-included', 'cash', 6.4, 640, 'EUR',
                  'completed', 'synced', 'applied', NULL, datetime('now'), datetime('now')),
                 ('payment-vat-extra', 'order-vat-included', 'cash', 1.24, 124, 'EUR',
                  'completed', 'pending', 'failed', 'Payment exceeds order total',
                  datetime('now'), datetime('now'))",
        [],
    )
    .unwrap();
    let repair = repair_tax_inflated_local_order_total_for_payment_conflict(
        &conn,
        "order-vat-included",
        "payment-vat-extra",
        "2026-10-07T10:00:00Z",
    )
    .unwrap();
    assert!(repair.is_none());
    let (total, tax): (i64, i64) = conn
            .query_row(
                "SELECT total_amount_cents, tax_amount_cents FROM orders WHERE id = 'order-vat-included'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    assert_eq!((total, tax), (640, 124));
}

#[test]
fn a_total_mismatch_create_storing_its_vat_is_requeued_for_the_tip_inference() {
    // The requeue recognises the create the tip inference can now fix:
    // total = subtotal + fee - discount + the payment tips, VAT inside.
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, tip_amount, tip_amount_cents, status,
                 order_type, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-vat-requeue', '[]', 12.0, 1200, 11.5, 1150, 2.23, 223, 0, 0,
                 'pending', 'delivery', 'paid', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status, tip_amount,
                 tip_amount_cents, sync_status, sync_state, created_at, updated_at
             ) VALUES ('payment-vat-requeue', 'order-vat-requeue', 'card', 12.0, 1200, 'EUR',
                 'completed', 0.5, 50, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    crate::sync_queue::enqueue_payload_item(
        &conn,
        "orders",
        "order-vat-requeue",
        "INSERT",
        &serde_json::json!({"orderId": "order-vat-requeue"}),
        Some(1),
        Some("orders"),
        Some("server-wins"),
        Some(1),
    )
    .unwrap();
    conn.execute(
            "UPDATE parity_sync_queue SET status = 'failed', attempts = 5,
                 error_message = 'HTTP 400: Total mismatch - order totals do not match computed values'
             WHERE record_id = 'order-vat-requeue'",
            [],
        )
        .unwrap();
    assert_eq!(
        requeue_failed_order_insert_parent_blockers(&conn).unwrap(),
        1
    );
    let status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE record_id = 'order-vat-requeue'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}

#[test]
fn test_categorize_sync_item_routes_financial_rows_out_of_order_path() {
    assert_eq!(categorize_sync_item("order"), SyncItemCategory::Order);
    assert_eq!(categorize_sync_item("shift"), SyncItemCategory::Shift);
    assert_eq!(
        categorize_sync_item("shift_expense"),
        SyncItemCategory::Financial
    );
    assert_eq!(
        categorize_sync_item("staff_payment"),
        SyncItemCategory::Financial
    );
    assert_eq!(
        categorize_sync_item("driver_earning"),
        SyncItemCategory::Financial
    );
    assert_eq!(
        categorize_sync_item("driver_earnings"),
        SyncItemCategory::Financial
    );
}

#[test]
fn test_create_order_enqueues_order_receipt_print_job() {
    let db = test_db();
    seed_active_cashier(&db, "branch-create-print", "terminal-create-print");
    let invalidator = CountingPrintQueueInvalidator::default();
    let payload = serde_json::json!({
        "clientRequestId": "create-print-request",
        "branchId": "branch-create-print",
        "terminalId": "terminal-create-print",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "pickup"
    });

    let created = create_order(&db, &payload, &invalidator).expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");
    assert_eq!(invalidator.count(), 1);

    let duplicate = create_order(&db, &payload, &invalidator).expect("deduplicate order");
    assert_eq!(duplicate["orderId"], order_id);
    assert_eq!(
        invalidator.count(),
        1,
        "idempotent create must not invalidate without a new print INSERT"
    );

    let conn = db.conn.lock().unwrap();
    let queued_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM print_jobs
                 WHERE entity_type = 'order_receipt'
                   AND entity_id = ?1
                   AND status = 'pending'",
            params![order_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(queued_count, 1);
}

// ------------------------------------------------------------------
// 16/09/2026: no order is BORN paid.
//
// `create_order` used to persist whatever `paymentStatus` the payload
// carried whenever no `initialPayment` came with it. That is how 37 POS
// orders worth EUR 385,93 claimed money the ledger had never seen, and
// how order-level turnover ran EUR 531,13 ahead of payment-level.
// ------------------------------------------------------------------

fn order_payment_state(db: &DbState, order_id: &str) -> (String, i64) {
    let conn = db.conn.lock().unwrap();
    conn.query_row(
        "SELECT LOWER(TRIM(COALESCE(o.payment_status, 'pending'))),
                    (SELECT COUNT(*) FROM order_payments op
                      WHERE op.order_id = o.id AND op.status = 'completed')
             FROM orders o WHERE o.id = ?1",
        params![order_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("read order payment state")
}

#[test]
fn create_order_refuses_a_paid_claim_with_no_payment_behind_it() {
    let db = test_db();
    seed_active_cashier(&db, "branch-born-paid", "terminal-born-paid");
    let payload = serde_json::json!({
        "organizationId": "org-born-paid",
        "branchId": "branch-born-paid",
        "terminalId": "terminal-born-paid",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 10.0 }],
        "totalAmount": 10.0,
        "subtotal": 10.0,
        "status": "completed",
        "orderType": "takeaway",
        // The claim, with nothing behind it.
        "paymentStatus": "paid"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created["orderId"].as_str().expect("order id");

    let (status, completed_rows) = order_payment_state(&db, order_id);
    assert_eq!(completed_rows, 0, "no tender may be invented");
    assert_eq!(
        status, "pending",
        "an unbacked paid claim must be downgraded to what the ledger proves"
    );
}

fn queued_order_create(db: &DbState, order_id: &str) -> Value {
    let conn = db.conn.lock().unwrap();
    let data: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue
                  WHERE table_name = 'orders' AND record_id = ?1 AND operation = 'INSERT'",
            params![order_id],
            |row| row.get(0),
        )
        .expect("queued order create");
    serde_json::from_str(&data).expect("queued create json")
}

/// Founder's rule, 30/09/2026: no order is registered as paid without a
/// payment record. The guard kept the local row honest, but the queued
/// create still carried the caller's `paid`, and the server body prefers
/// the payload's claim to the local row: the server was told `paid`.
#[test]
fn create_order_never_pushes_a_paid_claim_the_ledger_refused() {
    let db = test_db();
    seed_active_cashier(&db, "branch-claim-push", "terminal-claim-push");
    let unbacked = serde_json::json!({
        "organizationId": "org-claim-push",
        "branchId": "branch-claim-push",
        "terminalId": "terminal-claim-push",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 10.0 }],
        "totalAmount": 10.0,
        "subtotal": 10.0,
        "status": "completed",
        "orderType": "delivery",
        "paymentStatus": "paid",
        "payment_status": "paid"
    });
    let created = create_order(&db, &unbacked, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created["orderId"].as_str().expect("order id").to_string();
    assert_eq!(order_payment_state(&db, &order_id).0, "pending");
    let queued = queued_order_create(&db, &order_id);
    assert_eq!(queued["paymentStatus"], "pending", "{queued}");
    assert_eq!(queued["payment_status"], "pending", "{queued}");

    // The legacy `completed` is the same claim: it used to slip past the
    // paid-status guard as an unknown label and stay on the order.
    let mut legacy = unbacked.clone();
    legacy["paymentStatus"] = serde_json::json!("completed");
    legacy.as_object_mut().unwrap().remove("payment_status");
    let created =
        create_order(&db, &legacy, &crate::print::NoopPrintQueueInvalidator).expect("create order");
    let order_id = created["orderId"].as_str().expect("order id").to_string();
    assert_eq!(order_payment_state(&db, &order_id).0, "pending");
    assert_eq!(
        queued_order_create(&db, &order_id)["paymentStatus"],
        "pending"
    );

    // Money that rode in with the order keeps its paid label.
    let backed = serde_json::json!({
        "organizationId": "org-claim-push",
        "branchId": "branch-claim-push",
        "terminalId": "terminal-claim-push",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 10.0 }],
        "totalAmount": 10.0,
        "subtotal": 10.0,
        "status": "completed",
        "orderType": "takeaway",
        "paymentStatus": "paid",
        "initialPayment": {
            "method": "cash",
            "amount": 10.0,
            "currency": "EUR",
            "idempotencyKey": "claim-push-backed-1"
        }
    });
    let created =
        create_order(&db, &backed, &crate::print::NoopPrintQueueInvalidator).expect("create order");
    let order_id = created["orderId"].as_str().expect("order id").to_string();
    assert_eq!(order_payment_state(&db, &order_id).0, "paid");
    assert_eq!(queued_order_create(&db, &order_id)["paymentStatus"], "paid");
}

#[test]
fn create_order_keeps_paid_when_the_initial_payment_covers_it() {
    let db = test_db();
    seed_active_cashier(&db, "branch-real-paid", "terminal-real-paid");
    let payload = serde_json::json!({
        "organizationId": "org-real-paid",
        "branchId": "branch-real-paid",
        "terminalId": "terminal-real-paid",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 10.0 }],
        "totalAmount": 10.0,
        "subtotal": 10.0,
        "status": "completed",
        "orderType": "takeaway",
        "paymentStatus": "paid",
        "initialPayment": {
            "method": "cash",
            "amount": 10.0,
            "currency": "EUR",
            "idempotencyKey": "real-paid-1"
        }
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created["orderId"].as_str().expect("order id");

    let (status, completed_rows) = order_payment_state(&db, order_id);
    assert_eq!(completed_rows, 1);
    assert_eq!(status, "paid", "a real collection still lands as paid");
}

#[test]
fn new_sale_and_receipt_survive_an_exhausted_offline_backlog() {
    let db = test_db();
    seed_active_cashier(&db, "branch-real-paid", "terminal-real-paid");
    db.conn.lock().unwrap().execute("WITH RECURSIVE backlog(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM backlog WHERE i<?1)
                INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,status)
                SELECT 'old-'||i,'orders',i,'INSERT','{}','org',datetime('now'),'pending' FROM backlog",
                [crate::sync_queue::MAX_QUEUE_SIZE+crate::sync_queue::FISCAL_RECEIPT_RESERVE]).unwrap();
    let payload = serde_json::json!({
        "organizationId": "org-real-paid",
        "branchId": "branch-real-paid",
        "terminalId": "terminal-real-paid",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 10.0 }],
        "totalAmount": 10.0,
        "subtotal": 10.0,
        "status": "completed",
        "orderType": "takeaway",
        "paymentStatus": "paid",
        "initialPayment": {
            "method": "cash",
            "amount": 10.0,
            "currency": "EUR",
            "idempotencyKey": "real-paid-1"
        }
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created["orderId"].as_str().expect("order id");

    let (status, completed_rows) = order_payment_state(&db, order_id);
    assert_eq!(completed_rows, 1);
    assert_eq!(status, "paid", "a real collection still lands as paid");
    let c = db.conn.lock().unwrap();
    assert_eq!(c.query_row("SELECT COUNT(*) FROM parity_sync_queue WHERE (table_name='orders' AND operation='INSERT' AND record_id=?1)
        OR (table_name='payments' AND record_id IN (SELECT id FROM order_payments WHERE order_id=?1))",[order_id],|r|r.get::<_,i64>(0)).unwrap(),2);
}

#[test]
fn create_order_settles_a_prepaid_platform_order_through_the_ledger() {
    let db = test_db();
    seed_active_cashier(&db, "branch-plat-paid", "terminal-plat-paid");
    let payload = serde_json::json!({
        "organizationId": "org-plat-paid",
        "branchId": "branch-plat-paid",
        "terminalId": "terminal-plat-paid",
        "items": [{ "name": "Pizza", "quantity": 1, "price": 12.1 }],
        "totalAmount": 12.1,
        "subtotal": 12.1,
        "status": "delivered",
        "orderType": "delivery",
        "plugin": "efood",
        "paymentStatus": "paid",
        // The platform's own disposition: it is holding the money. The
        // amount and the tender are both determined, so the canonical
        // `platform_settlement:*` row can be written without guessing.
        "ghostMetadata": {
            "food_delivery": { "prepaid": true, "payment_method": "online" }
        }
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created["orderId"].as_str().expect("order id");

    let (status, completed_rows) = order_payment_state(&db, order_id);
    assert_eq!(status, "paid");
    assert_eq!(
        completed_rows, 1,
        "the claim is backed by a real ledger row"
    );

    let conn = db.conn.lock().unwrap();
    let (method, transaction_ref): (String, String) = conn
        .query_row(
            "SELECT method, COALESCE(transaction_ref, '') FROM order_payments
                  WHERE order_id = ?1 AND status = 'completed'",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read settlement row");
    // Never cash/card: platform money must not read as drawer money.
    assert_eq!(method, "other");
    assert!(
        transaction_ref.starts_with("platform_settlement:online:"),
        "unexpected settlement reference: {transaction_ref}"
    );
}

#[test]
fn create_order_leaves_a_platform_order_our_driver_carries_to_real_collection() {
    let db = test_db();
    seed_active_cashier(&db, "branch-plat-ours", "terminal-plat-ours");
    let payload = serde_json::json!({
        "organizationId": "org-plat-ours",
        "branchId": "branch-plat-ours",
        "terminalId": "terminal-plat-ours",
        "items": [{ "name": "Pizza", "quantity": 1, "price": 12.1 }],
        "totalAmount": 12.1,
        "subtotal": 12.1,
        "status": "delivered",
        "orderType": "delivery",
        "plugin": "efood",
        "paymentStatus": "paid",
        // OUR driver carries this COD: the cash really enters the drawer,
        // and only the operator knows whether it came as cash or card.
        "ghostMetadata": {
            "food_delivery": {
                "payment_method": "cash",
                "delivery_provider": "vendor_delivery"
            }
        }
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created["orderId"].as_str().expect("order id");

    let (status, completed_rows) = order_payment_state(&db, order_id);
    assert_eq!(
        completed_rows, 0,
        "no tender may be guessed for our own driver"
    );
    assert_eq!(status, "pending");
}

#[test]
fn test_create_order_persists_organization_id_for_fiscal_enqueue() {
    let db = test_db();
    seed_active_cashier(&db, "branch-create-fiscal", "terminal-create-fiscal");
    let payload = serde_json::json!({
        "organizationId": "org-create-fiscal",
        "branchId": "branch-create-fiscal",
        "terminalId": "terminal-create-fiscal",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "dine-in"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");

    let conn = db.conn.lock().unwrap();
    let organization_id: Option<String> = conn
        .query_row(
            "SELECT organization_id FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .expect("query order organization_id");

    assert_eq!(organization_id.as_deref(), Some("org-create-fiscal"));
}

#[test]
#[serial_test::serial]
fn test_create_order_persists_receipt_number_for_fiscal_enqueue() {
    let db = test_db();
    crate::fiscal::active_cache::reset_for_tests();
    crate::fiscal::active_cache::update("branch-create-receipt", true);
    seed_active_cashier(&db, "branch-create-receipt", "terminal-create-receipt");
    let payload = serde_json::json!({
        "organizationId": "org-create-receipt",
        "branchId": "branch-create-receipt",
        "terminalId": "terminal-create-receipt",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "dine-in"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");

    let conn = db.conn.lock().unwrap();
    let order_number: Option<String> = conn
        .query_row(
            "SELECT order_number FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .expect("query order_number");
    let receipt_number: Option<String> = conn
        .query_row(
            "SELECT receipt_number FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .expect("query order receipt_number");

    assert_eq!(receipt_number.as_deref(), order_number.as_deref());
}

#[test]
#[serial_test::serial]
fn test_create_order_omits_receipt_number_when_fiscal_inactive() {
    let db = test_db();
    crate::fiscal::active_cache::reset_for_tests();
    crate::fiscal::active_cache::update("branch-create-no-fiscal-receipt", false);
    seed_active_cashier(
        &db,
        "branch-create-no-fiscal-receipt",
        "terminal-create-no-fiscal-receipt",
    );
    let payload = serde_json::json!({
        "organizationId": "org-create-no-fiscal-receipt",
        "branchId": "branch-create-no-fiscal-receipt",
        "terminalId": "terminal-create-no-fiscal-receipt",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "dine-in"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");

    let conn = db.conn.lock().unwrap();
    let (order_number, receipt_number): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT order_number, receipt_number FROM orders WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query order receipt fields");

    assert!(order_number.is_some());
    assert!(receipt_number.is_none());
}

#[test]
#[serial_test::serial]
fn test_create_order_omits_receipt_number_when_cached_integrations_have_no_fiscal_plugin() {
    let db = test_db();
    crate::fiscal::active_cache::reset_for_tests();
    seed_active_cashier(
        &db,
        "branch-create-cached-no-fiscal-receipt",
        "terminal-create-cached-no-fiscal-receipt",
    );
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(
            &conn,
            "local",
            "admin_api_get::/api/pos/integrations",
            &serde_json::json!({
                "path": "/api/pos/integrations",
                "cachedAt": "2026-06-21T00:00:00Z",
                "data": {
                    "success": true,
                    "integrations": [
                        {
                            "plugin_id": "wolt",
                            "provider": "wolt",
                            "is_purchased": true,
                            "is_enabled": true
                        },
                        {
                            "plugin_id": "mydata",
                            "provider": "mydata",
                            "is_purchased": false,
                            "is_enabled": true
                        }
                    ]
                }
            })
            .to_string(),
        )
        .expect("seed integrations cache");
    }

    let payload = serde_json::json!({
        "organizationId": "org-create-cached-no-fiscal-receipt",
        "branchId": "branch-create-cached-no-fiscal-receipt",
        "terminalId": "terminal-create-cached-no-fiscal-receipt",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "dine-in"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");

    let conn = db.conn.lock().unwrap();
    let (order_number, receipt_number): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT order_number, receipt_number FROM orders WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query order receipt fields");

    assert!(order_number.is_some());
    assert!(receipt_number.is_none());
}

#[test]
#[serial_test::serial]
fn test_create_order_persists_receipt_number_when_cached_mydata_is_acquired() {
    let db = test_db();
    crate::fiscal::active_cache::reset_for_tests();
    seed_active_cashier(
        &db,
        "branch-create-cached-mydata-receipt",
        "terminal-create-cached-mydata-receipt",
    );
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(
            &conn,
            "local",
            "admin_api_get::/api/pos/integrations",
            &serde_json::json!({
                "path": "/api/pos/integrations",
                "cachedAt": "2026-06-21T00:00:00Z",
                "data": {
                    "success": true,
                    "integrations": [
                        {
                            "plugin_id": "mydata",
                            "provider": "mydata",
                            "is_purchased": true,
                            "is_enabled": true
                        }
                    ]
                }
            })
            .to_string(),
        )
        .expect("seed integrations cache");
    }

    let payload = serde_json::json!({
        "organizationId": "org-create-cached-mydata-receipt",
        "branchId": "branch-create-cached-mydata-receipt",
        "terminalId": "terminal-create-cached-mydata-receipt",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "dine-in"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");

    let conn = db.conn.lock().unwrap();
    let (order_number, receipt_number): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT order_number, receipt_number FROM orders WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query order receipt fields");

    assert_eq!(receipt_number.as_deref(), order_number.as_deref());
}

#[test]
#[serial_test::serial]
fn test_create_order_omits_receipt_number_when_fiscal_entitlement_unknown() {
    let db = test_db();
    crate::fiscal::active_cache::reset_for_tests();
    seed_active_cashier(
        &db,
        "branch-create-unknown-fiscal-receipt",
        "terminal-create-unknown-fiscal-receipt",
    );
    let payload = serde_json::json!({
        "organizationId": "org-create-unknown-fiscal-receipt",
        "branchId": "branch-create-unknown-fiscal-receipt",
        "terminalId": "terminal-create-unknown-fiscal-receipt",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "dine-in"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id");

    let conn = db.conn.lock().unwrap();
    let (order_number, receipt_number): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT order_number, receipt_number FROM orders WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query order receipt fields");

    assert!(order_number.is_some());
    assert!(receipt_number.is_none());
}

#[test]
fn test_clear_non_fiscal_order_receipt_numbers_after_late_integrations_cache() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (id, order_number, display_order_number, receipt_number)
             VALUES ('order-late-non-fiscal', '00014', '00014', '00014')",
        [],
    )
    .expect("seed stale receipt_number");
    db::set_setting(
        &conn,
        "local",
        "admin_api_get::/api/pos/integrations",
        r#"{"data":{"success":true,"integrations":[]}}"#,
    )
    .expect("seed non-fiscal integrations cache");

    let cleared = clear_non_fiscal_order_receipt_numbers(&conn).expect("clear non-fiscal receipts");

    let (order_number, receipt_number): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT order_number, receipt_number FROM orders WHERE id = 'order-late-non-fiscal'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query receipt cleanup result");

    assert_eq!(cleared, 1);
    assert_eq!(order_number.as_deref(), Some("00014"));
    assert!(receipt_number.is_none());
}

#[test]
fn test_clear_non_fiscal_order_receipt_numbers_preserves_fiscal_cache() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (id, order_number, display_order_number, receipt_number)
             VALUES ('order-fiscal-cache', '00015', '00015', '00015')",
        [],
    )
    .expect("seed fiscal receipt_number");
    db::set_setting(
            &conn,
            "local",
            "admin_api_get::/api/pos/integrations",
            r#"{"data":{"success":true,"integrations":[{"plugin_id":"mydata","is_purchased":true,"is_enabled":true}]}}"#,
        )
        .expect("seed fiscal integrations cache");

    let cleared = clear_non_fiscal_order_receipt_numbers(&conn).expect("preserve fiscal receipts");
    let receipt_number: Option<String> = conn
        .query_row(
            "SELECT receipt_number FROM orders WHERE id = 'order-fiscal-cache'",
            [],
            |row| row.get(0),
        )
        .expect("query fiscal receipt_number");

    assert_eq!(cleared, 0);
    assert_eq!(receipt_number.as_deref(), Some("00015"));
}

#[test]
fn test_create_delivery_order_uses_active_cashier_without_driver_assignment() {
    let db = test_db();
    seed_active_cashier(&db, "branch-create", "terminal-create");
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (20.0 → 2000).
    conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, opening_cash_amount, opening_cash_amount_cents,
                status, sync_status, created_at, updated_at
            ) VALUES (
                'driver-shift-create', 'driver-create', 'Driver Create', 'branch-create', 'terminal-create', 'driver',
                datetime('now'), 20.0, 2000, 'active', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    drop(conn);

    let payload = serde_json::json!({
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "delivery",
        "branchId": "branch-create",
        "terminalId": "terminal-create",
        "staffShiftId": "driver-shift-create",
        "staffId": "driver-create"
    });

    let created = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect("create order");
    let order_id = created
        .get("orderId")
        .and_then(Value::as_str)
        .expect("order id")
        .to_string();

    let conn = db.conn.lock().unwrap();
    let (staff_shift_id, staff_id, driver_id): (Option<String>, Option<String>, Option<String>) =
        conn.query_row(
            "SELECT staff_shift_id, staff_id, driver_id FROM orders WHERE id = ?1",
            params![order_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(
        staff_shift_id.as_deref(),
        Some("cashier-shift-branch-create-terminal-create")
    );
    assert_eq!(
        staff_id.as_deref(),
        Some("cashier-staff-branch-create-terminal-create")
    );
    assert_eq!(driver_id, None);

    let receipt_jobs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM print_jobs
                 WHERE entity_type = 'order_receipt'
                   AND entity_id = ?1
                   AND status = 'pending'",
            params![order_id],
            |row| row.get(0),
        )
        .unwrap();
    let slip_jobs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM print_jobs
                 WHERE entity_type = 'delivery_slip'
                   AND entity_id = ?1
                   AND status = 'pending'",
            params![order_id],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(receipt_jobs, 0);
    assert_eq!(slip_jobs, 1);
}

#[test]
fn test_create_order_requires_active_cashier_shift() {
    let db = test_db();
    let payload = serde_json::json!({
        "branchId": "branch-no-cashier",
        "terminalId": "terminal-no-cashier",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "totalAmount": 2.5,
        "subtotal": 2.5,
        "status": "pending",
        "orderType": "pickup"
    });

    let error = create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator)
        .expect_err("cashier gate should reject");

    assert_eq!(error, NO_ACTIVE_CASHIER_ORDER_CREATE_ERROR);
    let conn = db.conn.lock().unwrap();
    let order_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    let queue_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
            row.get(0)
        })
        .unwrap();

    assert_eq!(order_count, 0);
    assert_eq!(queue_count, 0);
}

#[test]
fn test_materialize_remote_order_inserts_missing_local_row() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-order-1", "created_at": "2026-02-23T12:00:00Z",
        "order_number": "ORD-REMOTE-1",
        "items": [{ "name": "Toast", "quantity": 2, "price": 3.0 }],
        "total_amount": 6.0,
        "status": "pending",
        "payment_status": "pending",
        "updated_at": "2026-02-23T12:00:00Z"
    });

    let local_id = materialize_remote_order(&conn, &remote_order)
        .expect("materialize remote order")
        .expect("local id");

    let supabase_id: String = conn
        .query_row(
            "SELECT supabase_id FROM orders WHERE id = ?1",
            params![local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(supabase_id, "remote-order-1");
}

#[test]
fn ordinary_pull_updates_explicit_tip_and_preserves_it_on_partial_replay() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let c = db.conn.lock().unwrap();
    let mut row = serde_json::json!({"id":"tip","branch_id":"branch-1","order_type":"pickup","status":"completed",
        "created_at":"2026-02-16T10:00:00Z","updated_at":"2026-02-16T10:01:00Z","version":1,"total_amount":12,"items":[]});
    assert!(apply_remote_orders_page(&c, vec![row.clone()])
        .error
        .is_none());
    row["version"] = 2.into();
    row["tip_amount_cents"] = 200.into();
    assert!(apply_remote_orders_page(&c, vec![row.clone()])
        .error
        .is_none());
    row["version"] = 3.into();
    row.as_object_mut().unwrap().remove("tip_amount_cents");
    assert!(apply_remote_orders_page(&c, vec![row]).error.is_none());
    assert_eq!(
        c.query_row(
            "SELECT tip_amount,tip_amount_cents FROM orders WHERE supabase_id='tip'",
            [],
            |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?))
        )
        .unwrap(),
        (2.0, 200)
    );
}

#[test]
fn platform_driver_tip_import_writes_euros_and_cents_only_on_insert() {
    for (case, expected) in [
        ("original", (0.75, 75)),
        ("explicit_zero", (0.0, 0)),
        ("explicit_zero_cents", (0.0, 0)),
        ("null_tip_fields", (0.75, 75)),
        ("explicit_cents", (0.25, 25)),
        ("courier", (0.0, 0)),
        ("box_daas_wins", (0.75, 75)),
        ("box_provider_fallback", (0.75, 75)),
        ("efood", (0.75, 75)),
        ("wolt", (0.75, 75)),
        ("efood_courier", (0.0, 0)),
        ("pickup", (0.0, 0)),
        ("takeaway", (0.0, 0)),
        ("missing_provider", (0.0, 0)),
        ("string_metadata", (0.75, 75)),
        ("negative", (0.0, 0)),
        ("over_total", (0.0, 0)),
    ] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut remote = b449_list_row_for_test();
        match case {
            "explicit_zero" => remote["tip_amount"] = serde_json::json!(0),
            "explicit_zero_cents" => remote["tipAmountCents"] = serde_json::json!(0),
            "null_tip_fields" => {
                for field in ["tip_amount", "tipAmount", "tip_amount_cents"] {
                    remote[field] = Value::Null;
                }
            }
            "explicit_cents" => remote["tip_amount_cents"] = serde_json::json!(25),
            "courier" => remote["ghost_metadata"]["food_delivery"]["box_daas"] = true.into(),
            "box_daas_wins" => {
                remote["ghost_metadata"]["food_delivery"]["delivery_provider"] =
                    "platform_delivery".into();
            }
            "box_provider_fallback" => {
                remote["ghost_metadata"]["food_delivery"]
                    .as_object_mut()
                    .unwrap()
                    .remove("box_daas");
            }
            "efood" | "wolt" | "efood_courier" | "missing_provider" => {
                let platform = if case == "wolt" { "wolt" } else { "efood" };
                remote["platform"] = platform.into();
                let food = &mut remote["ghost_metadata"]["food_delivery"];
                *food = serde_json::json!({
                    "platform": platform,
                    "prepaid": true,
                    "payment_method": "online",
                    "tip": 0.75
                });
                if case != "missing_provider" {
                    food["delivery_provider"] = if case == "efood_courier" {
                        "platform_delivery".into()
                    } else {
                        "vendor_delivery".into()
                    };
                }
            }
            "pickup" | "takeaway" => remote["order_type"] = case.into(),
            "string_metadata" => {
                remote["ghost_metadata"] = remote["ghost_metadata"].to_string().into();
            }
            "negative" => remote["ghost_metadata"]["food_delivery"]["tip"] = (-0.01).into(),
            "over_total" => remote["ghost_metadata"]["food_delivery"]["tip"] = 7.66.into(),
            _ => {}
        }
        let applied = apply_remote_orders_page(&conn, vec![remote.clone()]);
        assert!(applied.error.is_none(), "{case}: {:?}", applied.error);
        let local_id = &applied.newly_materialized_order_ids[0];
        let read_tip = || {
            conn.query_row(
                "SELECT tip_amount, tip_amount_cents FROM orders WHERE id = ?1",
                [local_id],
                |row| Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(read_tip(), expected, "{case}");

        let mut later = remote;
        for field in [
            "tip_amount",
            "tipAmount",
            "tip_amount_cents",
            "tipAmountCents",
        ] {
            later.as_object_mut().unwrap().remove(field);
        }
        if let Some(encoded) = later["ghost_metadata"].as_str() {
            later["ghost_metadata"] = serde_json::from_str(encoded).unwrap();
        }
        later["ghost_metadata"]["food_delivery"]["tip"] = 2.50.into();
        later["status"] = "out_for_delivery".into();
        later["version"] = 2.into();
        later["updated_at"] = "2026-11-21T12:01:00Z".into();
        let applied = apply_remote_orders_page(&conn, vec![later]);
        assert!(applied.error.is_none(), "{case}: {:?}", applied.error);
        assert_eq!(read_tip(), expected, "{case} on update");
    }
}

#[test]
fn materialize_remote_order_rejects_repair_settlement_contexts() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    for remote_order in [
        serde_json::json!({
            "id": "remote-repair-settlement-snake",
            "order_context": "repair_settlement",
            "items": [],
            "total_amount": 7.0,
            "status": "completed"
        }),
        serde_json::json!({
            "id": "remote-repair-settlement-camel",
            "orderContext": " REPAIR_SETTLEMENT ",
            "items": [],
            "totalAmount": 8.0,
            "status": "completed"
        }),
    ] {
        assert!(materialize_remote_order(&conn, &remote_order)
            .expect("reject repair settlement from generic materializer")
            .is_none());
    }

    let materialized: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orders
                 WHERE supabase_id IN (
                   'remote-repair-settlement-snake',
                   'remote-repair-settlement-camel'
                 )",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(materialized, 0);
}

#[test]
fn materialize_remote_order_never_returns_existing_local_repair_settlement() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents,
                status, sync_status, order_context, created_at, updated_at
             ) VALUES (
                'local-repair-settlement-read-guard', 'remote-repair-settlement-read-guard',
                'REPAIR-ORIGINAL', '[]', 11.0, 1100, 'ready', 'synced',
                'repair_settlement', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();

    let generic_response_missing_context = serde_json::json!({
        "id": "remote-repair-settlement-read-guard",
        "order_number": "GENERIC-OVERWRITE",
        "items": [],
        "total_amount": 1.0,
        "status": "cancelled"
    });

    assert!(
        materialize_remote_order(&conn, &generic_response_missing_context)
            .expect("skip existing local repair settlement")
            .is_none()
    );

    let state: (String, String, i64) = conn
        .query_row(
            "SELECT order_number, status, total_amount_cents
                 FROM orders WHERE id = 'local-repair-settlement-read-guard'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        ("REPAIR-ORIGINAL".to_string(), "ready".to_string(), 1100)
    );
}

#[test]
fn test_materialize_refuses_orders_from_a_z_closed_day() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    crate::db::set_setting(
        &conn,
        "system",
        "last_z_report_timestamp",
        "2026-08-25T03:07:15+00:00",
    )
    .unwrap();

    // The server marks orders already counted by a Z.
    let closed_day_order = serde_json::json!({
        "id": "remote-closed-1",
        "is_closed": true,
        "order_number": "ORD-20260824-zombie",
        "items": [],
        "total_amount": 5.1,
        "status": "completed",
        "payment_status": "paid",
        "created_at": "2026-08-24T21:03:57.17236+00:00",
        "updated_at": "2026-08-25T03:07:15.137767+00:00"
    });
    assert!(materialize_remote_order(&conn, &closed_day_order)
        .expect("materialize call")
        .is_none());

    let mut unmarked = closed_day_order.clone();
    unmarked["id"] = serde_json::json!("unmarked");
    unmarked["is_closed"] = serde_json::json!(false);
    assert!(materialize_remote_order(&conn, &unmarked)
        .unwrap()
        .is_none());

    // A remote status alone cannot move an older order past this close.
    let open_before_cutoff = serde_json::json!({
        "id": "remote-open-1",
        "order_number": "ORD-20260824-open",
        "items": [],
        "total_amount": 3.0,
        "status": "pending",
        "payment_status": "pending",
        "created_at": "2026-08-24T20:00:00+00:00",
        "updated_at": "2026-08-24T20:00:00+00:00"
    });
    assert!(materialize_remote_order(&conn, &open_before_cutoff)
        .expect("materialize call")
        .is_none());

    // A finished order from AFTER the cutoff belongs to the open day.
    let closed_today = serde_json::json!({
        "id": "remote-closed-today",
        "order_number": "ORD-20260825-current",
        "items": [],
        "total_amount": 2.0,
        "status": "completed",
        "payment_status": "paid",
        "created_at": "2026-08-25T10:00:00+00:00",
        "updated_at": "2026-08-25T10:05:00+00:00"
    });
    assert!(materialize_remote_order(&conn, &closed_today)
        .expect("materialize call")
        .is_some());
}

#[test]
fn test_materialize_and_snapshot_preserve_sandbox_test_marker() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // A sandbox platform order pulled through the normal sync must keep
    // its marker: it is what excludes it from the local Z and blocks
    // production printing.
    let remote_order = serde_json::json!({
        "id": "remote-efood-1", "created_at": "2026-08-20T07:01:39Z",
        "order_number": "EFOOD-1787210662238-64656041",
        "platform": "efood",
        "external_plugin_order_id": "64656041",
        "integration_environment": "sandbox",
        "is_test": true,
        "items": [{ "name": "Espresso", "quantity": 1, "price": 1.1 }],
        "total_amount": 1.1,
        "status": "pending",
        "payment_status": "pending",
        "updated_at": "2026-08-20T07:01:39Z"
    });

    let local_id = materialize_remote_order(&conn, &remote_order)
        .expect("materialize remote order")
        .expect("local id");

    let (is_test, environment, plugin): (i64, String, String) = conn
        .query_row(
            "SELECT is_test, integration_environment, plugin FROM orders WHERE id = ?1",
            params![local_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(is_test, 1);
    assert_eq!(environment, "sandbox");
    assert_eq!(plugin, "efood");

    // A snapshot refresh without the marker keys must NOT clear it…
    let refresh_without_marker = serde_json::json!({
        "id": "remote-efood-1",
        "status": "confirmed",
        "updated_at": "2026-08-20T07:05:00Z"
    });
    sync_remote_order_snapshot_into_local(
        &conn,
        &local_id,
        &refresh_without_marker,
        "2026-08-20T07:05:00Z",
    )
    .expect("snapshot refresh");
    let is_test_after: i64 = conn
        .query_row(
            "SELECT is_test FROM orders WHERE id = ?1",
            params![local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(is_test_after, 1, "refresh without keys must keep is_test");

    // …and a refresh that carries `integration_environment: sandbox`
    // alone (no explicit is_test) still derives the marker.
    conn.execute(
        "UPDATE orders SET is_test = 0, integration_environment = 'production' WHERE id = ?1",
        params![local_id],
    )
    .unwrap();
    let refresh_with_environment = serde_json::json!({
        "id": "remote-efood-1",
        "integration_environment": "sandbox",
        "updated_at": "2026-08-20T07:06:00Z"
    });
    sync_remote_order_snapshot_into_local(
        &conn,
        &local_id,
        &refresh_with_environment,
        "2026-08-20T07:06:00Z",
    )
    .expect("snapshot refresh with environment");
    let (is_test_derived, environment_after): (i64, String) = conn
        .query_row(
            "SELECT is_test, integration_environment FROM orders WHERE id = ?1",
            params![local_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(is_test_derived, 1);
    assert_eq!(environment_after, "sandbox");
}

#[test]
fn test_apply_remote_orders_page_preserves_earlier_materialization_when_later_row_fails() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // Real SQLite failure, not a mocked error: a trigger aborts the
    // INSERT that materialize_remote_order issues for the second row's
    // supabase_id, so its statement genuinely fails while leaving the
    // first row's already-committed INSERT (autocommit, prior
    // statement) untouched.
    conn.execute_batch(
        "CREATE TRIGGER test_fail_materialize_insert
             BEFORE INSERT ON orders
             WHEN NEW.supabase_id = 'remote-fail-b'
             BEGIN
                 SELECT RAISE(ABORT, 'induced test failure');
             END;",
    )
    .expect("install failing insert trigger");

    let remote_order_a = serde_json::json!({
        "id": "remote-ok-a", "created_at": "2026-09-01T10:00:00Z",
        "order_number": "ORD-A",
        "items": [{ "name": "Coffee", "quantity": 1, "price": 2.5 }],
        "total_amount": 2.5,
        "status": "pending",
        "payment_status": "pending",
        "updated_at": "2026-09-01T10:00:00Z"
    });
    let remote_order_b = serde_json::json!({
        "id": "remote-fail-b", "created_at": "2026-09-01T10:00:00Z",
        "order_number": "ORD-B",
        "items": [{ "name": "Tea", "quantity": 1, "price": 2.0 }],
        "total_amount": 2.0,
        "status": "pending",
        "payment_status": "pending",
        "updated_at": "2026-09-01T10:00:00Z"
    });

    let first_pass =
        apply_remote_orders_page(&conn, vec![remote_order_a.clone(), remote_order_b.clone()]);

    let error = first_pass
        .error
        .as_deref()
        .expect("second row's induced failure must surface as a page error");
    assert!(error.contains("induced test failure"), "got: {error}");

    // Row A's creation action must still be reported so the caller can
    // flush order_created / auto-print for it despite row B failing.
    assert_eq!(first_pass.newly_materialized_order_ids.len(), 1);
    let local_id_a: String = conn
        .query_row(
            "SELECT id FROM orders WHERE supabase_id = 'remote-ok-a'",
            [],
            |row| row.get(0),
        )
        .expect("row A must already be committed");
    assert_eq!(first_pass.newly_materialized_order_ids[0], local_id_a);

    let row_a_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE supabase_id = 'remote-ok-a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        row_a_count, 1,
        "row A's insert must be durable despite row B's failure"
    );
    let row_b_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE supabase_id = 'remote-fail-b'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        row_b_count, 0,
        "row B's aborted insert must not leave a partial row"
    );

    conn.execute_batch("DROP TRIGGER test_fail_materialize_insert;")
        .expect("remove failing insert trigger");

    // Retry with the same page (the caller never advanced its cursor
    // past this page): row A must resolve to its existing local row
    // instead of materializing a duplicate, and row B must now succeed.
    let retry_pass = apply_remote_orders_page(&conn, vec![remote_order_a, remote_order_b]);

    assert!(retry_pass.error.is_none());
    // Row B genuinely materializes for the first time now; row A must
    // NOT appear again (no duplicate creation action for it).
    assert_eq!(retry_pass.newly_materialized_order_ids.len(), 1);
    let local_id_b: String = conn
        .query_row(
            "SELECT id FROM orders WHERE supabase_id = 'remote-fail-b'",
            [],
            |row| row.get(0),
        )
        .expect("row B must now be committed");
    assert_eq!(retry_pass.newly_materialized_order_ids[0], local_id_b);
    assert_ne!(
        retry_pass.newly_materialized_order_ids[0], local_id_a,
        "row A must not be re-materialized on retry"
    );
    let total_orders: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        total_orders, 2,
        "retry must add exactly row B, no duplicates"
    );
}

#[test]
fn food_item_readiness_empty_sync_preserves_hydrated_list_and_other_updates() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents,
            status, payment_status, sync_status, plugin, created_at, updated_at)
            VALUES ('food-sync', 'food-remote', ?1, 10, 1000, 'pending', 'pending', 'synced',
            'efood', '2026-10-01T10:00:00Z', '2026-10-01T10:00:00Z')",
        [r#"[{"name":"Waffle","quantity":1,"price":8},{"name":"Drink","quantity":1,"price":2}]"#],
    )
    .unwrap();
    let original: String = conn
        .query_row(
            "SELECT items FROM orders WHERE id = 'food-sync'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let applied = apply_remote_orders_page(
        &conn,
        vec![serde_json::json!({
            "id":"food-remote", "created_at": "2026-10-02T09:00:00Z", "plugin":"efood", "items":[], "status":"confirmed",
            "payment_status":"pending", "total_amount":11, "updated_at":"2026-10-02T10:00:00Z"
        })],
    );
    assert!(applied.error.is_none(), "{:?}", applied.error);
    let state: (String, String, f64) = conn
        .query_row(
            "SELECT items, status, total_amount FROM orders WHERE id = 'food-sync'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, (original, "confirmed".into(), 11.0));
}

#[test]
fn food_item_readiness_hydration_claims_are_durable_capped_and_identity_scoped() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let remote_id = uuid::Uuid::new_v4().to_string();
    conn.execute("INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents,
            status, sync_status, plugin, branch_id, created_at, updated_at)
            VALUES ('food-claim', ?1, '[]', 10, 1000, 'confirmed', 'synced', 'efood', 'expected-branch', datetime('now'), datetime('now'))",
            [&remote_id]).unwrap();
    assert!(claim_food_print_item_hydration(
        &conn,
        "food-claim",
        &uuid::Uuid::new_v4().to_string()
    )
    .unwrap()
    .is_none());
    assert!(
        claim_food_print_item_hydration(&conn, "food-claim", &remote_id)
            .unwrap()
            .is_none()
    );
    for (key, value) in [
        ("organization_id", "food-org"),
        ("branch_id", "expected-branch"),
        ("terminal_id", "food-terminal"),
    ] {
        db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    for _ in 0..6 {
        assert!(
            claim_food_print_item_hydration(&conn, "food-claim", &remote_id)
                .unwrap()
                .is_some()
        );
        assert!(
            claim_food_print_item_hydration(&conn, "food-claim", &remote_id)
                .unwrap()
                .is_none()
        );
        conn.execute(
            "UPDATE recovery_action_log SET created_at = datetime('now', '-20 seconds')",
            [],
        )
        .unwrap();
    }
    assert!(
        claim_food_print_item_hydration(&conn, "food-claim", &remote_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM recovery_action_log WHERE action_id = 'hydrate_food_print_items'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        6
    );
    let new_remote_id = uuid::Uuid::new_v4().to_string();
    conn.execute(
            "UPDATE orders SET supabase_id = ?1, plugin = 'pos', order_number = 'BOX-1794948068572-2F43E65D' WHERE id = 'food-claim'",
            [&new_remote_id],
        )
        .unwrap();
    assert!(
        claim_food_print_item_hydration(&conn, "food-claim", &new_remote_id)
            .unwrap()
            .is_none()
    );
    conn.execute("UPDATE orders SET plugin = '' WHERE id = 'food-claim'", [])
        .unwrap();
    assert!(
        claim_food_print_item_hydration(&conn, "food-claim", &new_remote_id)
            .unwrap()
            .is_none()
    );
    conn.execute(
        "UPDATE orders SET ghost_metadata = ?1 WHERE id = 'food-claim'",
        [r#"{"food_delivery":{"platform":"box"}}"#],
    )
    .unwrap();
    assert!(
        claim_food_print_item_hydration(&conn, "food-claim", &new_remote_id)
            .unwrap()
            .is_some()
    );
    conn.execute(
        "UPDATE orders SET plugin = 'efood', branch_id = 'other-branch' WHERE id = 'food-claim'",
        [],
    )
    .unwrap();
    db::set_setting(&conn, "terminal", "branch_id", "expected-branch").unwrap();
    assert!(
        claim_food_print_item_hydration(&conn, "food-claim", &new_remote_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_apply_remote_orders_page_box_new_arrival_waits_for_own_confirmation_before_print() {
    for (plugin, is_test) in [("box", false), ("box", true), ("efood", false)] {
        let db = test_db();
        let mut remote = serde_json::json!({ "id": "box-new-remote", "created_at": "2026-10-01T10:00:00Z", "order_number": "BOX-FIXTURE", "items": [{ "name": "Fixture", "quantity": 1, "price": 7.95 }], "total_amount": 7.95, "status": "pending", "payment_status": "pending", "payment_method": "card", "order_type": "delivery", "plugin": plugin, "platform": plugin, "is_test": is_test, "integration_environment": "production", "updated_at": "2026-10-01T10:00:00Z", "ghost_metadata": { "food_delivery": { "platform": plugin }, "_the_small_box_decision": { "version": 1, "state": "pending", "action": "accepted" } } });
        let initial = apply_remote_orders_page(&db.conn.lock().unwrap(), vec![remote.clone()]);
        assert!(initial.error.is_none());
        assert_eq!(initial.newly_materialized_order_ids.len(), 1);
        let local_id = &initial.newly_materialized_order_ids[0];
        enqueue_materialized_remote_order_prints(
            &db,
            local_id,
            false,
            false,
            print::auto_print_entity_types_for_order_type("delivery"),
            &crate::print::NoopPrintQueueInvalidator,
        );
        let print_count = || {
            db.conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(print_count(), if plugin == "efood" { 1 } else { 0 });
        remote["status"] = serde_json::json!("confirmed");
        remote["updated_at"] = serde_json::json!("2026-10-01T10:01:00Z");
        remote["ghost_metadata"]["_the_small_box_decision"]["state"] =
            serde_json::json!("confirmed");
        let accepted = apply_remote_orders_page(&db.conn.lock().unwrap(), vec![remote]);
        assert!(accepted.error.is_none());
        if plugin == "box" {
            assert_eq!(
                accepted.confirmed_box_approval_order_ids,
                vec![local_id.clone()]
            );
            for id in accepted.confirmed_box_approval_order_ids {
                crate::commands::orders::enqueue_after_approve_platform_prints(
                    &db,
                    &id,
                    &crate::print::NoopPrintQueueInvalidator,
                );
            }
            assert_eq!(print_count(), if is_test { 0 } else { 1 });
        } else {
            assert!(accepted.confirmed_box_approval_order_ids.is_empty());
            assert_eq!(print_count(), 1);
        }
    }
}

#[test]
fn test_apply_remote_orders_page_box_confirmed_acceptance_prints_once_after_pending_unknown() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status, payment_status, sync_status, created_at, updated_at, plugin, order_type) VALUES ('box-late', 'box-remote', '[]', 7.95, 795, 'pending', 'pending', 'synced', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'box', 'delivery')", []).unwrap();
    }
    let mut remote = serde_json::json!({ "id": "box-remote", "created_at": "2026-01-01T00:00:00Z", "status": "pending", "payment_status": "pending", "updated_at": "2026-01-02T00:00:00Z", "ghost_metadata": { "_the_small_box_decision": { "version": 1, "state": "pending", "action": "accepted" } } });
    let unknown = apply_remote_orders_page(&db.conn.lock().unwrap(), vec![remote.clone()]);
    assert!(unknown.error.is_none());
    assert!(unknown.confirmed_box_approval_order_ids.is_empty());
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    remote["status"] = serde_json::json!("confirmed");
    remote["updated_at"] = serde_json::json!("2026-01-03T00:00:00Z");
    remote["ghost_metadata"]["_the_small_box_decision"]["state"] = serde_json::json!("confirmed");
    let confirmed = apply_remote_orders_page(&db.conn.lock().unwrap(), vec![remote.clone()]);
    assert!(confirmed.error.is_none());
    assert_eq!(confirmed.confirmed_box_approval_order_ids, vec!["box-late"]);
    for id in confirmed.confirmed_box_approval_order_ids {
        crate::commands::orders::enqueue_after_approve_platform_prints(
            &db,
            &id,
            &crate::print::NoopPrintQueueInvalidator,
        );
    }
    assert_eq!(db.conn.lock().unwrap().query_row("SELECT COUNT(*) FROM print_jobs WHERE entity_type = 'delivery_slip' AND entity_id = 'box-late'", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    db.conn
        .lock()
        .unwrap()
        .execute("UPDATE print_jobs SET status = 'printed'", [])
        .unwrap();
    crate::commands::orders::enqueue_after_approve_platform_prints(
        &db,
        "box-late",
        &crate::print::NoopPrintQueueInvalidator,
    );
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    remote["updated_at"] = serde_json::json!("2026-01-04T00:00:00Z");
    let repeated = apply_remote_orders_page(&db.conn.lock().unwrap(), vec![remote]);
    assert!(repeated.confirmed_box_approval_order_ids.is_empty());
    db.conn
        .lock()
        .unwrap()
        .execute("DELETE FROM print_jobs", [])
        .unwrap();
    db.conn
        .lock()
        .unwrap()
        .execute("UPDATE orders SET is_test = 1", [])
        .unwrap();
    crate::commands::orders::enqueue_after_approve_platform_prints(
        &db,
        "box-late",
        &crate::print::NoopPrintQueueInvalidator,
    );
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn k2a_apply_remote_orders_page_empty_items_preserves_nonzero_orders() {
    for (total, status, omit_total, expected_empty) in [
        (10.0, "confirmed", false, false),
        (10.0, "confirmed", true, false),
        (0.0, "confirmed", false, true),
        (10.0, "cancelled", false, true),
    ] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let items = r#"[{"name":"Coffee","quantity":1,"price":10}]"#;
        conn.execute(
                "INSERT INTO orders (id, supabase_id, plugin, items, total_amount, total_amount_cents,
                     status, payment_status, sync_status, created_at, updated_at)
                 VALUES ('empty-items', 'remote-empty-items', 'pos', ?1, 10, 1000,
                     'pending', 'pending', 'synced', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [items],
            ).unwrap();
        let mut remote = serde_json::json!({
            "id": "remote-empty-items", "created_at": "2026-01-01T00:00:00Z", "items": [], "total_amount": total,
            "status": status, "payment_status": "pending", "updated_at": "2026-01-02T00:00:00Z"
        });
        if omit_total {
            remote.as_object_mut().unwrap().remove("total_amount");
        }
        let applied = apply_remote_orders_page(&conn, vec![remote]);
        assert!(applied.error.is_none(), "{:?}", applied.error);
        assert_eq!(applied.reconciled, 1);
        let stored: (String, f64, String) = conn
            .query_row(
                "SELECT items, total_amount, status FROM orders WHERE id='empty-items'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored.0, if expected_empty { "[]" } else { items });
        assert_eq!(stored.1, if omit_total { 10.0 } else { total });
        assert_eq!(stored.2, status);
    }
}

#[test]
fn test_apply_remote_orders_page_preserves_earlier_status_update_when_later_row_fails() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    for (local_id, supabase_id) in [("order-a", "remote-a"), ("order-b", "remote-b")] {
        conn.execute(
            "INSERT INTO orders (
                    id, supabase_id, items, total_amount, total_amount_cents,
                    status, payment_status, sync_status, created_at, updated_at
                 ) VALUES (?1, ?2, '[]', 10.0, 1000, 'pending', 'pending', 'synced',
                    '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![local_id, supabase_id],
        )
        .unwrap();
    }

    // Real SQLite failure on the second row's UPDATE only.
    conn.execute_batch(
        "CREATE TRIGGER test_fail_status_update
             BEFORE UPDATE ON orders
             WHEN NEW.id = 'order-b'
             BEGIN
                 SELECT RAISE(ABORT, 'induced update failure');
             END;",
    )
    .expect("install failing update trigger");

    let remote_order_a = serde_json::json!({
        "id": "remote-a", "created_at": "2026-01-01T00:00:00Z",
        "status": "confirmed",
        "payment_status": "pending",
        "updated_at": "2026-01-02T00:00:00Z"
    });
    let remote_order_b = serde_json::json!({
        "id": "remote-b", "created_at": "2026-01-01T00:00:00Z",
        "status": "confirmed",
        "payment_status": "pending",
        "updated_at": "2026-01-02T00:00:00Z"
    });

    let first_pass =
        apply_remote_orders_page(&conn, vec![remote_order_a.clone(), remote_order_b.clone()]);

    let error = first_pass
        .error
        .as_deref()
        .expect("second row's induced UPDATE failure must surface as a page error");
    assert!(error.contains("induced update failure"), "got: {error}");
    assert_eq!(
        first_pass.reconciled_order_events,
        vec![("order-a".to_string(), Some("confirmed".to_string()))],
        "row A's status-change event must still be reported"
    );

    let (status_a, status_b): (String, String) = (
        conn.query_row(
            "SELECT status FROM orders WHERE id = 'order-a'",
            [],
            |row| row.get(0),
        )
        .unwrap(),
        conn.query_row(
            "SELECT status FROM orders WHERE id = 'order-b'",
            [],
            |row| row.get(0),
        )
        .unwrap(),
    );
    assert_eq!(status_a, "confirmed", "row A's update must be durable");
    assert_eq!(
        status_b, "pending",
        "row B's aborted update must not apply partially"
    );

    conn.execute_batch("DROP TRIGGER test_fail_status_update;")
        .expect("remove failing update trigger");

    // Retry with the same page: row A already matches the remote
    // snapshot, so it must not produce a duplicate status-change event;
    // row B must now succeed.
    let retry_pass = apply_remote_orders_page(&conn, vec![remote_order_a, remote_order_b]);

    assert!(retry_pass.error.is_none());
    assert_eq!(
        retry_pass.reconciled_order_events,
        vec![("order-b".to_string(), Some("confirmed".to_string()))],
        "row A must not repeat its status-change event on retry"
    );
    let status_b_after: String = conn
        .query_row(
            "SELECT status FROM orders WHERE id = 'order-b'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status_b_after, "confirmed");
}

#[test]
fn get_all_orders_projects_refund_cents_for_every_status() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        for (id, status, receipt_status, origin, metadata) in [
            ("partial", "completed", "completed", "manual", "{}"),
            (
                "full",
                "delivered",
                "completed",
                "manual",
                r#"{"canonical_return_status":"refunded"}"#,
            ),
            ("edit", "cancelled", "completed", "manual", "{}"),
            ("void", "pending", "voided", "manual", "{}"),
            (
                "platform",
                "completed",
                "completed",
                "manual",
                r#"{"payment_origin":"platform_settlement"}"#,
            ),
            (
                "remote-void",
                "completed",
                "completed",
                "manual",
                r#"{"canonical_return_status":"voided"}"#,
            ),
        ] {
            conn.execute("INSERT INTO orders(id,items,total_amount,status,order_type,table_session_id,payment_status,sync_status,created_at,updated_at) VALUES(?1,'[]',10,?2,'dine-in',?1,'paid','synced','2099-10-10T12:00:00Z','2099-10-10T12:00:00Z')", params![id,status]).unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,amount,amount_cents,currency,method,status,payment_origin,metadata,created_at,updated_at) VALUES(?1,?1,10,1000,'EUR',?2,?3,?4,?5,'now','now')", params![id,if id == "platform" { "other" } else { "cash" },receipt_status,origin,metadata]).unwrap();
        }
        for (id, payment, kind, context, cents) in [
            ("partial-refund", "partial", "refund", "manual", 250),
            ("partial-void", "partial", "void", "manual", 100),
            ("full-refund", "full", "refund", "manual", 1000),
            ("edit-refund", "edit", "refund", "edit_settlement", 300),
            ("void-adjustment", "void", "void", "manual", 1000),
        ] {
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,adjustment_context,amount,amount_cents,reason,sync_state,created_at,updated_at) VALUES(?1,?2,?2,?3,?4,?5/100.0,?5,'Test','applied','now','now')", params![id,payment,kind,context,cents]).unwrap();
        }
    }
    let orders = get_all_orders_since_utc(&db, None).unwrap();
    for (id, received, refunded) in [
        ("partial", 1000, 250),
        ("full", 1000, 1000),
        ("edit", 1000, 0),
        ("void", 0, 0),
        ("platform", 0, 0),
        ("remote-void", 0, 0),
    ] {
        let order = orders.iter().find(|o| o["id"] == id).unwrap();
        assert_eq!(order["received_amount_cents"], received, "{id}");
        assert_eq!(order["receivedAmountCents"], received, "{id}");
        assert_eq!(order["refunded_amount_cents"], refunded, "{id}");
        assert_eq!(order["refundedAmountCents"], refunded, "{id}");
    }
    let full = orders.iter().find(|o| o["id"] == "full").unwrap();
    assert_eq!(full["payment_receipts"][0]["status"], "completed");
    assert_eq!(
        full["payment_receipts"][0]["canonical_return_status"],
        "refunded"
    );
}

#[test]
fn get_all_orders_projects_original_return_receipts_without_changing_payment_status() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        for id in ["returned-check", "unpaid-check"] {
            conn.execute("INSERT INTO orders(id,items,total_amount,status,order_type,table_session_id,payment_status,sync_status,created_at,updated_at) VALUES(?1,'[]',9,'completed','dine-in',?1,'pending','synced','2099-10-10T12:00:00Z','2099-10-10T12:00:00Z')", [id]).unwrap();
        }
        conn.execute("INSERT INTO order_payments(id,order_id,amount,currency,method,status,created_at,updated_at) VALUES('returned-receipt','returned-check',9,'CHF','cash','refunded','2099-10-10T12:01:00Z','2099-10-10T12:01:00Z')", []).unwrap();
    }
    let orders = get_all_orders_since_utc(&db, None).unwrap();
    let returned = orders
        .iter()
        .find(|order| order["id"] == "returned-check")
        .unwrap();
    assert_eq!(returned["paymentStatus"], "pending");
    assert_eq!(
        returned["payment_receipts"],
        serde_json::json!([{"id":"returned-receipt","order_id":"returned-check","amount":9.0,"currency":"CHF","status":"refunded","canonical_return_status":null}])
    );
    let unpaid = orders
        .iter()
        .find(|order| order["id"] == "unpaid-check")
        .unwrap();
    assert_eq!(unpaid["payment_receipts"], serde_json::json!([]));
    let conn = db.conn.lock().unwrap();
    let receipt: (String, f64) = conn
        .query_row(
            "SELECT status,amount FROM order_payments WHERE id='returned-receipt'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(receipt, ("refunded".into(), 9.0));
}

#[test]
fn get_all_orders_filters_other_main_terminal_rows_when_isolated() {
    let db = test_db();
    set_terminal_setting(&db, "pos_operating_mode", "main_isolated");
    set_terminal_setting(&db, "terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "owner_terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "owner_terminal_db_id", "owner-test-db");
    set_terminal_setting(&db, "source_terminal_id", "terminal-efe99d27");

    // The ledger read is Z-bounded; this fixture DB has no Z, so the
    // read is unbounded and the seeded dates only pick stable ordering.
    let today = Local::now().format("%Y-%m-%d").to_string();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents,
                    status, sync_status, terminal_id, created_at, updated_at
                 ) VALUES (
                    'prod-old-local', '#PROD', '[]', 18.4, 1840,
                    'completed', 'synced', 'terminal-d80762ac', ?1, ?1
                 )",
            params![format!("{today}T10:00:00Z")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents,
                    status, sync_status, terminal_id, created_at, updated_at
                 ) VALUES (
                    'test-local', '#TEST', '[]', 4.2, 420,
                    'cancelled', 'synced', 'terminal-efe99d27', ?1, ?1
                 )",
            params![format!("{today}T10:01:00Z")],
        )
        .unwrap();
        conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents,
                    status, sync_status, owner_terminal_id, source_terminal_id, terminal_id,
                    created_at, updated_at
                 ) VALUES (
                    'test-owned-remote', '#TEST-REMOTE', '[]', 6.9, 690,
                    'completed', 'synced', 'owner-test-db', 'terminal-efe99d27', 'terminal-efe99d27',
                    ?1, ?1
                 )",
                params![format!("{today}T10:02:00Z")],
            )
            .unwrap();
    }

    let orders = get_all_orders(&db).expect("get all orders");
    let ids: Vec<String> = orders
        .iter()
        .filter_map(|order| {
            order
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();

    assert_eq!(ids, vec!["test-local", "test-owned-remote"]);
}

#[test]
fn get_all_orders_defensively_isolates_self_owned_main_terminal_scope() {
    let db = test_db();
    set_terminal_setting(&db, "pos_operating_mode", "legacy_branch_shared");
    set_terminal_setting(&db, "terminal_type", "main");
    set_terminal_setting(&db, "terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "owner_terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "owner_terminal_db_id", "owner-test-db");
    set_terminal_setting(&db, "source_terminal_id", "terminal-efe99d27");

    // The ledger read is Z-bounded; this fixture DB has no Z, so the
    // read is unbounded and the seeded dates only pick stable ordering.
    let today = Local::now().format("%Y-%m-%d").to_string();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents,
                    status, sync_status, owner_terminal_id, source_terminal_id, terminal_id,
                    created_at, updated_at
                 ) VALUES (
                    'prod-remote', '#PROD', '[]', 18.4, 1840,
                    'pending', 'synced', 'owner-prod-db', 'terminal-d80762ac', 'terminal-d80762ac',
                    ?1, ?1
                 )",
            params![format!("{today}T10:00:00Z")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents,
                    status, sync_status, owner_terminal_id, source_terminal_id, terminal_id,
                    created_at, updated_at
                 ) VALUES (
                    'test-remote', '#TEST', '[]', 4.2, 420,
                    'pending', 'synced', 'owner-test-db', 'terminal-efe99d27', 'terminal-efe99d27',
                    ?1, ?1
                 )",
            params![format!("{today}T10:01:00Z")],
        )
        .unwrap();
    }

    let orders = get_all_orders(&db).expect("get all orders");
    let ids: Vec<String> = orders
        .iter()
        .filter_map(|order| {
            order
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();

    assert_eq!(ids, vec!["test-remote"]);
}

/// Seed one order row. `columns`/`values` beyond the base set let a test
/// shape prune-relevant fields (order_type, payment_status, table_number).
fn seed_day_bound_order(
    conn: &Connection,
    id: &str,
    created_at: &str,
    status: &str,
    payment_status: &str,
    order_type: &str,
    table_number: Option<&str>,
) {
    conn.execute(
        "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents,
                status, sync_status, payment_status, order_type, table_number,
                created_at, updated_at
             ) VALUES (?1, ?2, '[]', 10.0, 1000, ?3, 'synced', ?4, ?5, ?6, ?7, ?7)",
        params![
            id,
            format!("#{id}"),
            status,
            payment_status,
            order_type,
            table_number,
            created_at,
        ],
    )
    .unwrap();
}

/// The founder's day model, live-reported 2026-08-18: overnight orders
/// made during an open check-in vanished from the till at a clock
/// boundary. The day is Z-BOUNDED — however long it runs, nothing hides
/// until a Z report settles it, and a still-open shift that crosses the
/// Z keeps its whole story visible.
#[test]
fn orders_stay_visible_until_a_z_report_closes_the_day() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        // A day that has been running for five days, exactly as allowed.
        seed_day_bound_order(
            &conn,
            "opened-days-ago",
            "2026-08-13T18:00:00Z",
            "completed",
            "paid",
            "pickup",
            None,
        );
        seed_day_bound_order(
            &conn,
            "overnight",
            "2026-08-18T01:11:00Z",
            "pending",
            "pending",
            "pickup",
            None,
        );
    }

    // No Z has ever closed a day: the whole ledger is the open day.
    let visible = |db: &DbState| {
        get_all_orders(db)
            .expect("get all orders")
            .iter()
            .map(|o| o["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(visible(&db), vec!["opened-days-ago", "overnight"]);

    // A Z between the two rows settles the older day: only the open
    // day's order remains.
    {
        let conn = db.conn.lock().unwrap();
        crate::db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            "2026-08-15T00:00:00Z",
        )
        .unwrap();
    }
    assert_eq!(visible(&db), vec!["overnight"]);

    // A still-active shift that CROSSES that Z floors the cutoff to its
    // check-in: closing a colleague's day must never hide an open one.
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (
                     id, staff_id, staff_name, role_type, branch_id, terminal_id,
                     check_in_time, opening_cash_amount, opening_cash_amount_cents,
                     status, calculation_version, sync_status, created_at, updated_at
                 ) VALUES (
                     'crossing-shift', 'staff-1', 'Crossing', 'cashier', 'b1', 't1',
                     '2026-08-12T09:00:00Z', 0, 0,
                     'active', 2, 'pending', '2026-08-12T09:00:00Z', '2026-08-12T09:00:00Z'
                 )",
            [],
        )
        .unwrap();
    }
    assert_eq!(visible(&db), vec!["opened-days-ago", "overnight"]);
}

/// The paid-without-mirror sweep must not chase orders the last Z
/// already settled: their payment rows were deleted by the rollover on
/// purpose, and every pass that "repaired" them re-applied the remote
/// snapshot, bumped `updated_at`, and dragged a closed day into the open
/// shift's checkout gate (live 05/09/2026, 47 orders re-fetched every
/// two minutes). Orders after the Z — and every order when no Z has ever
/// run — stay on the work list.
#[test]
fn payment_mirror_sweep_skips_orders_settled_by_the_last_z() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_day_bound_order(
        &conn,
        "swept-by-z",
        "2026-09-04T22:14:32Z",
        "completed",
        "paid",
        "pickup",
        None,
    );
    seed_day_bound_order(
        &conn,
        "open-day-missing-mirror",
        "2026-09-05T17:09:34Z",
        "completed",
        "paid",
        "pickup",
        None,
    );

    // No Z yet: both are candidates, newest first.
    assert_eq!(
        paid_orders_missing_local_mirror_candidates(&conn).unwrap(),
        vec!["open-day-missing-mirror", "swept-by-z"]
    );

    crate::db::set_setting(
        &conn,
        "system",
        "last_z_report_timestamp",
        "2026-09-05T03:36:16+00:00",
    )
    .unwrap();
    assert_eq!(
        paid_orders_missing_local_mirror_candidates(&conn).unwrap(),
        vec!["open-day-missing-mirror"]
    );
}

/// 29/09/2026: rows restored from the server ledger before an edit raise
/// the local label to what they prove, and never lower it. A partial or
/// empty restore is not proof that money is gone.
#[test]
fn a_restored_ledger_raises_the_local_payment_label_but_never_lowers_it() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let seed = |order_id: &str, status: &str| {
        conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, payment_status,
                                     sync_status, created_at, updated_at)
                 VALUES (?1, '[]', 13.0, 1300, 'completed', ?2, 'synced', datetime('now'), datetime('now'))",
                params![order_id, status],
            )
            .unwrap();
    };
    let pay = |payment_id: &str, order_id: &str, cents: i64| {
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                             sync_status, sync_state, created_at, updated_at)
                 VALUES (?1, ?2, 'card', ?3, ?4, 'completed', 'synced', 'applied',
                         datetime('now'), datetime('now'))",
            params![payment_id, order_id, cents as f64 / 100.0, cents],
        )
        .unwrap();
    };
    let status = |order_id: &str| -> String {
        conn.query_row(
            "SELECT payment_status FROM orders WHERE id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .unwrap()
    };
    let now = "2026-09-29T14:31:00Z";

    seed("downgraded", "pending");
    pay("restored-card", "downgraded", 1300);
    assert_eq!(
        raise_local_payment_status_to_ledger(&conn, "downgraded", "pending", now).unwrap(),
        Some("paid".to_string())
    );
    assert_eq!(status("downgraded"), "paid");

    seed("still-paid", "paid");
    pay("partial-restore", "still-paid", 500);
    assert_eq!(
        raise_local_payment_status_to_ledger(&conn, "still-paid", "paid", now).unwrap(),
        None
    );
    assert_eq!(
        status("still-paid"),
        "paid",
        "a partial restore never lowers"
    );

    seed("refunded", "refunded");
    pay("refunded-card", "refunded", 1300);
    assert_eq!(
        raise_local_payment_status_to_ledger(&conn, "refunded", "refunded", now).unwrap(),
        None
    );
    assert_eq!(status("refunded"), "refunded");
}

fn seed_restore_order(
    conn: &Connection,
    order_id: &str,
    supabase_id: &str,
    cents: i64,
    status: &str,
) {
    conn.execute(
            "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status,
                                 payment_status, sync_status, created_at, updated_at)
             VALUES (?1, ?2, '[]', ?3, ?4, 'completed', ?5, 'synced', datetime('now'), datetime('now'))",
            params![order_id, supabase_id, cents as f64 / 100.0, cents, status],
        )
        .unwrap();
}

fn server_payment(
    id: &str,
    remote_order_id: &str,
    method: &str,
    amount: f64,
    status: Option<&str>,
) -> Value {
    let mut payment = serde_json::json!({
        "id": id,
        "order_id": remote_order_id,
        "payment_method": method,
        "amount": amount,
        "currency": "EUR",
        "created_at": "2026-09-29T11:05:20Z",
        "updated_at": "2026-09-29T11:30:00Z",
    });
    if let Some(status) = status {
        payment["status"] = Value::String(status.to_string());
    }
    payment
}

fn local_payment_rows(
    conn: &Connection,
    order_id: &str,
) -> Vec<(String, String, i64, Option<String>)> {
    let mut stmt = conn
        .prepare(
            "SELECT method, status, COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER)),
                        remote_payment_id
                 FROM order_payments WHERE order_id = ?1 ORDER BY created_at, id",
        )
        .unwrap();
    stmt.query_map(params![order_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn local_payment_status(conn: &Connection, order_id: &str) -> String {
    conn.query_row(
        "SELECT payment_status FROM orders WHERE id = ?1",
        params![order_id],
        |row| row.get(0),
    )
    .unwrap()
}

/// Review of the 29/09/2026 fixes: the payment mirror never read the
/// server row's `status`, so a payment another terminal voided (or a
/// refunded one) came back as local `completed` money and an edit then
/// asked only for the difference.
#[test]
fn a_voided_or_refunded_server_payment_never_becomes_local_money() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_restore_order(&conn, "order-voided", "remote-order-voided", 1000, "paid");

    for (id, status) in [
        ("srv-voided", "voided"),
        ("srv-refunded", "refunded"),
        ("srv-voided-upper", "VOIDED"),
    ] {
        let remote = server_payment(id, "remote-order-voided", "card", 10.0, Some(status));
        assert!(
            sync_remote_payment_into_local_with_context(&conn, &remote)
                .unwrap()
                .is_none(),
            "{status}"
        );
    }
    assert!(local_payment_rows(&conn, "order-voided").is_empty());

    // Completed money, explicit or without a status (the server's own
    // default), is still mirrored.
    for (id, status) in [
        ("srv-completed", Some("completed")),
        ("srv-no-status", None),
    ] {
        let remote = server_payment(id, "remote-order-voided", "cash", 5.0, status);
        assert!(sync_remote_payment_into_local_with_context(&conn, &remote)
            .unwrap()
            .is_some());
    }
    assert_eq!(local_payment_rows(&conn, "order-voided").len(), 2);

    // The exact identity of a row this terminal already holds stays
    // linked, and (item D2, 30/09/2026) it takes the server's status: a
    // payment voided on the server is not completed money here either.
    let voided_later = server_payment(
        "srv-completed",
        "remote-order-voided",
        "cash",
        5.0,
        Some("voided"),
    );
    let mirrored = sync_remote_payment_into_local_with_context(&conn, &voided_later)
        .unwrap()
        .expect("still linked");
    assert!(mirrored.server_status_applied);
    let rows = local_payment_rows(&conn, "order-voided");
    assert_eq!(rows.len(), 2, "no new row");
    assert_eq!(
        rows.iter()
            .filter(|(_, status, _, _)| status == "voided")
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|(_, status, _, _)| status == "completed")
            .count(),
        1
    );
}

/// Review of the 29/09/2026 fixes: the restore before an edit ran the
/// whole background reconcile. It applied the remote order snapshot (whose
/// payment label could lower the local one), recomputed the label after
/// every mirrored row (a partial restore read `partially_paid`) and then
/// only "raised" from that lowered label, and it reconstructed a payment
/// from the order's label when the server listed none. The real path now
/// mirrors this order's completed money only and never lowers the label
/// the order had.
#[test]
fn the_pre_edit_restore_mirrors_completed_money_only_and_never_lowers_the_label() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let now = "2026-09-29T14:31:00Z";
    seed_restore_order(
        &conn,
        "order-partial-restore",
        "remote-partial-restore",
        1300,
        "paid",
    );
    seed_restore_order(&conn, "order-bystander", "remote-bystander", 500, "pending");

    let rows = vec![
        server_payment(
            "srv-voided-13",
            "remote-partial-restore",
            "card",
            13.0,
            Some("voided"),
        ),
        server_payment(
            "srv-cash-5",
            "remote-partial-restore",
            "cash",
            5.0,
            Some("completed"),
        ),
        server_payment(
            "srv-bystander",
            "remote-bystander",
            "cash",
            5.0,
            Some("completed"),
        ),
    ];
    let changed = apply_order_payment_ledger_before_payment_decision(
        &conn,
        "order-partial-restore",
        "remote-partial-restore",
        &rows,
        now,
    )
    .expect("restore");
    assert_eq!(changed, 1, "only this order's completed money");
    assert_eq!(
        local_payment_rows(&conn, "order-partial-restore"),
        vec![(
            "cash".to_string(),
            "completed".to_string(),
            500,
            Some("srv-cash-5".to_string())
        )]
    );
    assert_eq!(
        local_payment_status(&conn, "order-partial-restore"),
        "paid",
        "a partial restore never lowers the proven label"
    );
    assert!(
        local_payment_rows(&conn, "order-bystander").is_empty(),
        "a row naming another order is never written"
    );

    // The server lists no rows: nothing is reconstructed from the label.
    seed_restore_order(
        &conn,
        "order-empty-restore",
        "remote-empty-restore",
        700,
        "paid",
    );
    assert_eq!(
        apply_order_payment_ledger_before_payment_decision(
            &conn,
            "order-empty-restore",
            "remote-empty-restore",
            &[],
            now,
        )
        .expect("empty restore"),
        0
    );
    assert!(local_payment_rows(&conn, "order-empty-restore").is_empty());
    assert_eq!(local_payment_status(&conn, "order-empty-restore"), "paid");

    // A restore that proves more still raises the label.
    seed_restore_order(
        &conn,
        "order-raised",
        "remote-raised",
        900,
        "partially_paid",
    );
    apply_order_payment_ledger_before_payment_decision(
        &conn,
        "order-raised",
        "remote-raised",
        &[server_payment(
            "srv-card-9",
            "remote-raised",
            "card",
            9.0,
            None,
        )],
        now,
    )
    .expect("full restore");
    assert_eq!(local_payment_status(&conn, "order-raised"), "paid");

    // Nothing a restore writes is queued for push.
    let queued: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE record_id IN ('order-partial-restore', 'order-raised')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn the_pre_edit_ledger_read_asks_for_one_order_and_rejects_a_malformed_answer() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-ledger")]);
    let body = serde_json::json!({
        "success": true,
        "payments": [server_payment(
            "srv-1",
            "remote-ledger-1",
            "card",
            5.0,
            Some("completed"),
        )],
    })
    .to_string();
    let (url, server) = spawn_single_json_response_server(body, |request| {
        let request_line = request.lines().next().unwrap_or_default();
        assert!(
            request_line.starts_with("GET /api/pos/payments?limit=200&order_id=remote-ledger-1 "),
            "{request_line}"
        );
    });
    let rows = fetch_order_payment_ledger(
        &url,
        "test-api-key",
        "remote-ledger-1",
        Duration::from_secs(5),
    )
    .await
    .expect("ledger rows");
    server.join().unwrap();
    assert_eq!(rows.len(), 1);

    let (url, server) = spawn_single_json_response_server(
        serde_json::json!({ "success": true }).to_string(),
        |_| {},
    );
    let error = fetch_order_payment_ledger(
        &url,
        "test-api-key",
        "remote-ledger-1",
        Duration::from_secs(5),
    )
    .await
    .expect_err("an answer without payments is not an empty ledger");
    server.join().unwrap();
    assert!(error.contains("carried no payments"), "{error}");
}

/// The read must return exactly the rows the daily prune
/// (`clear_old_orders_before`) would KEEP: today's rows plus a live,
/// never-settled table tab from a previous day. A stale settled row from
/// yesterday — a row the prune is about to delete — must NOT come back.
/// Dropping the day bound in `get_all_orders` turns this red.
#[test]
fn get_all_orders_excludes_rows_the_daily_prune_would_delete() {
    let db = test_db();
    let today = Local::now().format("%Y-%m-%d").to_string();
    let yesterday = (Local::now() - ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();

    {
        let conn = db.conn.lock().unwrap();
        // Stale, settled pickup from yesterday: the prune deletes it.
        seed_day_bound_order(
            &conn,
            "stale-settled",
            &format!("{yesterday}T09:00:00Z"),
            "completed",
            "paid",
            "pickup",
            None,
        );
        // Live table tab opened yesterday, still unsettled: the prune
        // keeps it (gap review P0-03), so the read must too.
        seed_day_bound_order(
            &conn,
            "stale-open-tab",
            &format!("{yesterday}T22:00:00Z"),
            "pending",
            "pending",
            "dine-in",
            Some("5"),
        );
        // Today's row: always visible.
        seed_day_bound_order(
            &conn,
            "today-order",
            &format!("{today}T08:00:00Z"),
            "pending",
            "pending",
            "pickup",
            None,
        );
    }

    let orders = get_all_orders_since_utc(&db, Some(&format!("{today}T00:00:00+00:00")))
        .expect("get all orders");
    let ids: Vec<&str> = orders
        .iter()
        .filter_map(|order| order.get("id").and_then(Value::as_str))
        .collect();

    // created_at ASC: yesterday's live tab sorts before today's order.
    assert_eq!(ids, vec!["stale-open-tab", "today-order"]);
}

/// A stale table tab is only carved out while it is genuinely live and
/// unsettled — a cancelled tab and a tab with settled payment activity
/// are dead history, exactly as the prune treats them.
#[test]
fn get_all_orders_day_bound_drops_dead_stale_table_tabs() {
    let db = test_db();
    let yesterday = (Local::now() - ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();

    {
        let conn = db.conn.lock().unwrap();
        // Cancelled tab from yesterday: dead, prune deletes it.
        seed_day_bound_order(
            &conn,
            "stale-cancelled-tab",
            &format!("{yesterday}T20:00:00Z"),
            "cancelled",
            "pending",
            "dine-in",
            Some("3"),
        );
        // Tab from yesterday with a completed payment row: settled
        // activity, prune deletes it at rollover.
        seed_day_bound_order(
            &conn,
            "stale-settled-tab",
            &format!("{yesterday}T21:00:00Z"),
            "pending",
            "pending",
            "dine-in",
            Some("4"),
        );
        conn.execute(
            "INSERT INTO order_payments (
                    id, order_id, method, amount, status, created_at, updated_at
                 ) VALUES (
                    'pay-stale-tab', 'stale-settled-tab', 'cash', 10.0, 'completed',
                    ?1, ?1
                 )",
            params![format!("{yesterday}T21:05:00Z")],
        )
        .unwrap();
    }

    let today = Local::now().format("%Y-%m-%d").to_string();
    let orders = get_all_orders_since_utc(&db, Some(&format!("{today}T00:00:00+00:00")))
        .expect("get all orders");
    assert!(
        orders.is_empty(),
        "dead stale tabs must not be returned: {orders:?}"
    );
}

/// The explicit operational-day parameter pins the boundary itself:
/// rows created on the given day stay, rows created before it go.
#[test]
fn get_all_orders_for_operational_day_bounds_at_the_given_day() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_day_bound_order(
            &conn,
            "before-day",
            "2026-05-10T23:59:59Z",
            "completed",
            "paid",
            "pickup",
            None,
        );
        seed_day_bound_order(
            &conn,
            "on-day",
            "2026-05-11T00:00:00Z",
            "completed",
            "paid",
            "pickup",
            None,
        );
        seed_day_bound_order(
            &conn,
            "after-day",
            "2026-05-12T07:00:00Z",
            "pending",
            "pending",
            "pickup",
            None,
        );
    }

    let orders = get_all_orders_since_utc(&db, Some("2026-05-11T00:00:00+00:00"))
        .expect("get orders since cutoff");
    let ids: Vec<&str> = orders
        .iter()
        .filter_map(|order| order.get("id").and_then(Value::as_str))
        .collect();

    assert_eq!(ids, vec!["on-day", "after-day"]);
}

/// The founder's 01:12 regression, pinned: local says 18 Aug, UTC still says
/// 17 Aug, and the old local-DATE filter (`substr(created_at,1,10) >=
/// '2026-08-18'`) dropped every order of the running evening — the first
/// order vanished from the till the moment the second one triggered a
/// refetch. The cutoff is now the business day's start as a UTC INSTANT
/// (17 Aug 04:00Z = 07:00 local), so the whole evening stays visible.
#[test]
fn orders_made_after_local_midnight_survive_the_refetch() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        // The founder's three orders, stamps taken from his own ledger.
        for (id, stamp) in [
            ("ord-00001", "2026-08-17T22:11:30+00:00"),
            ("ord-00002", "2026-08-17T22:12:07+00:00"),
            ("ord-00003", "2026-08-17T22:12:34+00:00"),
        ] {
            seed_day_bound_order(&conn, id, stamp, "pending", "paid", "pickup", None);
        }
        // Yesterday morning's settled order — before the business day began.
        seed_day_bound_order(
            &conn,
            "ord-prior-morning",
            "2026-08-17T03:59:59+00:00",
            "completed",
            "paid",
            "pickup",
            None,
        );
    }

    let orders = get_all_orders_since_utc(&db, Some("2026-08-17T04:00:00+00:00"))
        .expect("get orders since business-day start");
    let ids: Vec<&str> = orders
        .iter()
        .filter_map(|order| order.get("id").and_then(Value::as_str))
        .collect();

    assert_eq!(
        ids,
        vec!["ord-00001", "ord-00002", "ord-00003"],
        "every order of the running evening must survive a refetch"
    );
}

#[test]
fn remote_order_import_requires_matching_explicit_cached_closure() {
    let conn = Connection::open_in_memory().unwrap();
    db::run_migrations_for_test(&conn);
    db::set_setting(&conn, "sync", "orders_open_from", "2000-01-01T00:00:00Z").unwrap();
    let mut sparse = serde_json::json!({"id":"target","created_at":"2026-11-02T00:00:00Z"});
    for proof in [
        "not json",
        r#"{"id":"different","is_closed":true}"#,
        r#"{"id":"target","local_z_cutoff":"2026-11-01T00:00:00Z"}"#,
        r#"{"id":"target","z_report_id":"  "}"#,
        r#"{"id":"target","z_report_id":false}"#,
    ] {
        db::set_setting(&conn, "sync", "payments_closed_parent:target", proof).unwrap();
        assert!(!remote_order_import_z_closed(&conn, "target", &sparse));
    }
    db::set_setting(
        &conn,
        "sync",
        "payments_closed_parent:target",
        r#"{"id":"target","z_report_id":"previous-z"}"#,
    )
    .unwrap();
    assert!(remote_order_import_z_closed(&conn, "target", &sparse));
    sparse["is_closed"] = false.into();
    assert!(!remote_order_import_z_closed(&conn, "target", &sparse));
    sparse["created_at"] = serde_json::Value::Null;
    assert!(remote_order_import_z_closed(&conn, "target", &sparse));
}

#[test]
fn remote_order_already_z_closed_reads_admins_markers() {
    // Admin counted and closed it — never materialize, or the whole remote
    // history lands locally on a terminal that has no Z cutoff of its own and
    // drags the business-day anchor backwards.
    assert!(remote_order_already_z_closed(
        &serde_json::json!({ "is_closed": true })
    ));
    assert!(remote_order_already_z_closed(
        &serde_json::json!({ "z_report_id": "0f6d0a2e-1111-4222-8333-444444444444" })
    ));

    // Live orders.
    assert!(!remote_order_already_z_closed(
        &serde_json::json!({ "is_closed": false, "z_report_id": null })
    ));

    // Backwards compatibility: an Admin build that does not send these columns
    // must behave exactly as before, i.e. materialize normally.
    assert!(!remote_order_already_z_closed(
        &serde_json::json!({ "id": "order-1" })
    ));

    // Defensive: an empty string is not a report id.
    assert!(!remote_order_already_z_closed(
        &serde_json::json!({ "z_report_id": "   " })
    ));
}

#[test]
fn materialize_remote_order_rejects_other_main_terminal_when_isolated() {
    let db = test_db();
    set_terminal_setting(&db, "pos_operating_mode", "main_isolated");
    set_terminal_setting(&db, "terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "owner_terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "owner_terminal_db_id", "owner-test-db");
    set_terminal_setting(&db, "source_terminal_id", "terminal-efe99d27");

    let conn = db.conn.lock().unwrap();
    let prod_remote_order = serde_json::json!({
        "id": "remote-prod-order", "created_at": "2026-01-01T00:00:00Z",
        "order_number": "ORD-PROD",
        "items": [],
        "total_amount": 18.4,
        "status": "completed",
        "owner_terminal_id": "owner-prod-db",
        "source_terminal_id": "terminal-d80762ac",
        "terminal_id": "terminal-d80762ac"
    });

    let skipped =
        materialize_remote_order(&conn, &prod_remote_order).expect("materialize should not error");
    assert!(skipped.is_none());

    let test_remote_order = serde_json::json!({
        "id": "remote-test-order", "created_at": "2026-01-01T00:00:00Z",
        "order_number": "ORD-TEST",
        "items": [],
        "total_amount": 4.2,
        "status": "cancelled",
        "owner_terminal_id": "owner-test-db",
        "source_terminal_id": "terminal-efe99d27",
        "terminal_id": "terminal-efe99d27"
    });

    let local_id = materialize_remote_order(&conn, &test_remote_order)
        .expect("materialize test order")
        .expect("local id");

    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);

    let (owner_terminal_id, source_terminal_id): (String, String) = conn
        .query_row(
            "SELECT owner_terminal_id, source_terminal_id FROM orders WHERE id = ?1",
            params![local_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(owner_terminal_id, "owner-test-db");
    assert_eq!(source_terminal_id, "terminal-efe99d27");
}

#[test]
#[serial_test::serial]
fn build_terminal_heartbeat_payload_includes_identity_platform_and_sync_stats() {
    let db = test_db();
    set_terminal_setting(&db, "terminal_id", "terminal-heartbeat-1");
    set_terminal_setting(&db, "branch_id", "branch-heartbeat-1");
    set_terminal_setting(&db, "name", "Main Counter");
    set_terminal_setting(&db, "location", "Front Desk");

    insert_sync_queue_row(&db, "staff_payment", "pending");
    insert_sync_queue_row(&db, "driver_earning", "failed");

    let sync_state = SyncState::new();
    if let Ok(mut guard) = sync_state.last_sync.lock() {
        *guard = Some("2026-03-22T09:00:00Z".to_string());
    }

    let payload =
        build_terminal_heartbeat_payload(&db, &sync_state, true).expect("heartbeat payload");

    assert_eq!(
        payload.get("terminal_id").and_then(Value::as_str),
        Some("terminal-heartbeat-1")
    );
    assert_eq!(
        payload.get("branch_id").and_then(Value::as_str),
        Some("branch-heartbeat-1")
    );
    assert_eq!(
        payload.get("name").and_then(Value::as_str),
        Some("Main Counter")
    );
    assert_eq!(
        payload.get("location").and_then(Value::as_str),
        Some("Front Desk")
    );
    assert_eq!(
        payload.get("status").and_then(Value::as_str),
        Some("online")
    );
    assert_eq!(
        payload.get("support_protocol_version"),
        crate::support::contracts::shared().protocol.get("version")
    );
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../shared/pos/support/__fixtures__/routes/pos-terminal-heartbeat-support.json"
    ))
    .expect("terminal heartbeat support fixture");
    assert_eq!(
        payload
            .get("support_protocol_version")
            .and_then(Value::as_u64),
        fixture
            .pointer("/request/support_protocol_version")
            .and_then(Value::as_u64)
    );
    assert_eq!(
        payload.get("sync_status").and_then(Value::as_str),
        Some("failed")
    );
    assert_eq!(
        payload
            .pointer("/sync_stats/staff_payments/pending")
            .and_then(Value::as_i64),
        Some(1)
    );
    assert_eq!(
        payload
            .pointer("/sync_stats/driver_earnings/failed")
            .and_then(Value::as_i64),
        Some(1)
    );
}

#[test]
#[serial_test::serial]
fn prepare_terminal_auth_repair_context_repairs_stale_requested_terminal_id() {
    let db = test_db();
    set_terminal_setting(&db, "terminal_type", "main");
    set_terminal_setting(&db, "pos_operating_mode", "main_isolated");
    set_terminal_setting(&db, "owner_terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "source_terminal_id", "terminal-efe99d27");
    set_terminal_setting(&db, "terminal_id", "terminal-manager");

    let error = r#"reconcile remote orders: Terminal not found (HTTP 401): {"success":false,"error":"Terminal not found","code":"terminal_not_found","authSource":"db","terminalId":"terminal-manager"}"#;

    let context = prepare_terminal_auth_repair_context(&db, error);

    assert_eq!(
        context.requested_terminal_id.as_deref(),
        Some("terminal-manager")
    );
    assert_eq!(
        context.canonical_terminal_id.as_deref(),
        Some("terminal-efe99d27")
    );
    assert!(context.repaired_identity);
}

fn replace_cycle_credential(db: &DbState, url: &str) {
    let (_, changed) = crate::commands::settings::publish_terminal_binding_checked(
        db,
        &serde_json::json!({
            "terminalId": "terminal-cycle-test", "adminDashboardUrl": url,
            "organizationId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "branchId": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "apiKey": "replaced-test-key",
        }),
    )
    .unwrap();
    assert!(!changed);
    assert!(storage::get_credential("pos_api_key").as_deref() == Some("replaced-test-key"));
}

#[test]
#[serial_test::serial]
fn guarded_refusal_keeps_paid_sales_and_binding_across_rekey() {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _keys = cycle_test_keyring("https://example.invalid");
    let db = test_db();
    let state = SyncState::new();
    let terminal = "terminal-cycle-test";
    let branch = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    seed_active_cashier(&db, branch, terminal);
    let sale = |id: &str, amount: i64| {
        let payload = serde_json::json!({
            "clientRequestId": id, "organizationId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "branchId": branch, "terminalId": terminal, "status": "completed",
            "orderType": "takeaway", "paymentStatus": "paid",
            "items": [{"name": "Coffee", "quantity": 1, "price": amount}],
            "totalAmount": amount, "subtotal": amount,
            "initialPayment": {"method": "cash", "amount": amount, "currency": "EUR",
                               "idempotencyKey": format!("payment-{id}")}
        });
        let created =
            create_order(&db, &payload, &crate::print::NoopPrintQueueInvalidator).unwrap();
        created["orderId"].as_str().unwrap().to_string()
    };
    let first = sale("before-refusal", 12);
    let before = renderer_boundary_fingerprint(&db);
    handle_terminal_auth_failure_from_sync(
        &state,
        &NoopTerminalEventSink,
        "sync_loop",
        r#"{"code":"invalid_terminal_api_key","error":"private response"}"#,
        state.remote_auth_revision(),
    );
    assert!(state.is_remote_auth_paused());
    assert!(before == renderer_boundary_fingerprint(&db));
    assert_eq!(
        storage::get_credential("terminal_id").as_deref(),
        Some(terminal)
    );
    assert!(!crate::commands::settings::terminal_connection_rebind_pending(&db).unwrap());
    let second = sale("during-refusal", 10);
    replace_cycle_credential(&db, "https://example.invalid");
    state.clear_remote_auth_pause();
    assert_ne!(first, second);
    for id in [first, second] {
        assert_eq!(order_payment_state(&db, &id), ("paid".to_string(), 1));
    }
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("SELECT SUM(amount_cents) FROM order_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2200
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM staff_shifts WHERE status='active'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn terminal_auth_failure_requires_reset_only_for_explicit_revocations() {
    let inactive_error = r#"Terminal inactive (HTTP 401): {"success":false,"code":"terminal_inactive","error":"inactive"}"#;
    let invalid_key_error = r#"Invalid terminal API key (HTTP 401): {"success":false,"code":"invalid_terminal_api_key","error":"invalid"}"#;
    let missing_terminal_error = r#"Terminal not found (HTTP 401): {"success":false,"code":"terminal_not_found","error":"missing"}"#;
    let strict_endpoint_error = r#"Per-terminal authentication required (HTTP 403): {"success":false,"code":"per_terminal_auth_required","error":"Per-terminal authentication required","authSource":"bearer"}"#;
    let missing_terminal_id_error = r#"Missing terminal_id (HTTP 401): {"success":false,"code":"missing_terminal_id","error":"Missing terminal_id"}"#;

    assert!(terminal_auth_failure_requires_reset(inactive_error));
    assert!(terminal_auth_failure_requires_reset(invalid_key_error));
    assert!(!terminal_auth_failure_requires_reset(
        missing_terminal_error
    ));
    assert!(!terminal_auth_failure_requires_reset(strict_endpoint_error));
    assert!(!terminal_auth_failure_requires_reset(
        missing_terminal_id_error
    ));
    assert!(terminal_auth_failure_should_pause(strict_endpoint_error));
    assert!(terminal_auth_failure_should_pause(
        missing_terminal_id_error
    ));
}

#[test]
fn test_order_number_match_can_attach_remote_identity_and_hydrate_payment() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (12.0 → 1200).
    conn.execute(
        "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'ord-repair-by-number', 'ORD-REPAIR-100', '[]', 12.0, 1200, 'completed', 'pickup',
                'partially_paid', 'failed', '2026-03-25T05:10:00Z', '2026-03-25T05:10:00Z'
             )",
        [],
    )
    .unwrap();

    let lookup = load_local_order_remote_lookup(&conn, "ord-repair-by-number")
        .expect("load lookup")
        .expect("local order should exist");
    let remote_order = serde_json::json!({
        "id": "remote-order-repair-100",
        "order_number": "ORD-REPAIR-100",
        "payment_status": "paid",
        "payment_method": "cash",
        "status": "completed",
        "total_amount": 6.0,
        "subtotal": 6.0,
        "discount_amount": 0.0,
        "delivery_fee": 0.0,
        "updated_at": "2026-03-25T05:12:00Z"
    });
    let remote_orders = vec![remote_order.clone()];
    assert_eq!(
        select_remote_order_match(&lookup, &remote_orders)
            .and_then(|matched| str_any(matched, &["id"])),
        Some("remote-order-repair-100".to_string())
    );

    let attached = attach_remote_order_identity_to_local_order(
        &conn,
        "ord-repair-by-number",
        &remote_order,
        "2026-03-25T05:12:30Z",
    )
    .expect("attach remote identity");
    assert_eq!(attached.as_deref(), Some("remote-order-repair-100"));

    let snapshot_changed = sync_remote_order_snapshot_into_local(
        &conn,
        "ord-repair-by-number",
        &remote_order,
        "2026-03-25T05:12:30Z",
    )
    .expect("sync remote order snapshot");
    assert_eq!(snapshot_changed, 1);

    let remote_payment = serde_json::json!({
        "id": "remote-payment-repair-100",
        "order_id": "remote-order-repair-100",
        "amount": 6.0,
        "payment_method": "cash",
        "currency": "EUR",
        "created_at": "2026-03-25T05:12:35Z",
        "updated_at": "2026-03-25T05:12:35Z"
    });
    let changed =
        sync_remote_payment_into_local(&conn, &remote_payment).expect("sync remote payment");
    assert_eq!(changed, 1);

    let (supabase_id, total_amount, payment_status, payment_count): (
        Option<String>,
        f64,
        String,
        i64,
    ) = conn
        .query_row(
            "SELECT
                     supabase_id,
                     total_amount,
                     payment_status,
                     (SELECT COUNT(*) FROM order_payments WHERE order_id = 'ord-repair-by-number')
                 FROM orders
                 WHERE id = 'ord-repair-by-number'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(supabase_id.as_deref(), Some("remote-order-repair-100"));
    assert_eq!(total_amount, 6.0);
    assert_eq!(payment_status, "paid");
    // W6: derive from the hydrated payment row instead of the
    // dropped stored column.
    let payment_method = crate::payments::derive_payment_method(&conn, "ord-repair-by-number")
        .expect("derive method");
    assert_eq!(payment_method.as_deref(), Some("cash"));
    assert_eq!(payment_count, 1);
}

#[test]
fn sync_remote_order_snapshot_skips_stale_snapshot_after_local_edit() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, order_number, items,
                total_amount, total_amount_cents, subtotal, subtotal_cents,
                delivery_fee, delivery_fee_cents, status, order_type,
                payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'ord-stale-snapshot', 'remote-stale-snapshot', 'ORD-STale-1', '[]',
                7.40, 740, 7.00, 700,
                0.40, 40, 'pending', 'delivery',
                'partially_paid', 'synced', '2026-04-27T19:00:00Z', '2026-04-27T19:10:02Z'
             )",
        [],
    )
    .unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-stale-snapshot",
        "order_number": "ORD-STale-1",
        "status": "pending",
        "order_type": "pickup",
        "total_amount": 7.0,
        "subtotal": 7.0,
        "delivery_fee": 0.0,
        "payment_status": "paid",
        "updated_at": "2026-04-27T19:09:00Z"
    });

    let rows = sync_remote_order_snapshot_into_local(
        &conn,
        "ord-stale-snapshot",
        &remote_order,
        "2026-04-27T19:10:30Z",
    )
    .expect("sync remote order snapshot");
    assert_eq!(rows, 0);

    let (order_type, total_amount, delivery_fee, payment_status): (String, f64, f64, String) = conn
        .query_row(
            "SELECT order_type, total_amount, delivery_fee, payment_status
                 FROM orders
                 WHERE id = 'ord-stale-snapshot'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(order_type, "delivery");
    assert_eq!(total_amount, 7.4);
    assert_eq!(delivery_fee, 0.4);
    assert_eq!(payment_status, "partially_paid");
}

#[test]
fn sync_remote_order_snapshot_skips_remote_total_behind_pending_local_delta_payment() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, order_number, items,
                total_amount, total_amount_cents, subtotal, subtotal_cents,
                delivery_fee, delivery_fee_cents, status, order_type,
                payment_status, sync_status, created_at, updated_at, last_synced_at
             ) VALUES (
                'ord-pending-delta', 'remote-pending-delta', 'ORD-DELTA-1', '[]',
                7.56, 756, 6.00, 600,
                1.56, 156, 'pending', 'delivery',
                'partially_paid', 'synced', '2026-04-27T20:00:00Z',
                '2026-04-27T20:04:22Z', '2026-04-27T20:04:51Z'
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status,
                sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-pending-delta', 'ord-pending-delta', 'cash', 1.56, 156, 'completed',
                'pending', 'pending', '2026-04-27T20:04:22Z', '2026-04-27T20:04:22Z'
             )",
        [],
    )
    .unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-pending-delta",
        "order_number": "ORD-DELTA-1",
        "status": "pending",
        "order_type": "pickup",
        "total_amount": 6.0,
        "subtotal": 6.0,
        "delivery_fee": 0.0,
        "payment_status": "paid",
        "updated_at": "2026-04-27T20:04:55Z"
    });

    let rows = sync_remote_order_snapshot_into_local(
        &conn,
        "ord-pending-delta",
        &remote_order,
        "2026-04-27T20:05:03Z",
    )
    .expect("sync remote order snapshot");
    assert_eq!(rows, 0);

    let (order_type, total_amount_cents, delivery_fee_cents): (String, i64, i64) = conn
        .query_row(
            "SELECT order_type, total_amount_cents, delivery_fee_cents
                 FROM orders
                 WHERE id = 'ord-pending-delta'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(order_type, "delivery");
    assert_eq!(total_amount_cents, 756);
    assert_eq!(delivery_fee_cents, 156);
}

#[test]
fn test_materialize_remote_order_reuses_client_request_id_match_without_duplicate() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (10.0 → 1000).
    conn.execute(
            "INSERT INTO orders (
                id, order_number, display_order_number, client_request_id, items,
                total_amount, total_amount_cents, subtotal, subtotal_cents, status, order_type, sync_status, created_at, updated_at
             ) VALUES (
                'ord-existing-client-request', 'ORD-LOCAL-CLIENT-1', 'ORD-LOCAL-CLIENT-1',
                'client-request-remote-1', '[{\"name\":\"Manual Item\",\"quantity\":1,\"price\":10}]',
                10.0, 1000, 10.0, 1000, 'completed', 'pickup', 'synced',
                '2026-03-25T04:59:00Z', '2026-03-25T04:59:00Z'
             )",
            [],
        )
        .unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-order-client-request-1",
        "client_order_id": "client-request-remote-1",
        "order_number": "ORD-REMOTE-CLIENT-1",
        "items": [{ "name": "Manual Item", "quantity": 1, "price": 10.0 }],
        "total_amount": 10.0,
        "subtotal": 10.0,
        "status": "completed",
        "payment_status": "paid",
        "payment_method": "cash",
        "updated_at": "2026-03-25T05:00:00Z"
    });

    assert_eq!(
        resolve_local_order_id(&conn, &remote_order).as_deref(),
        Some("ord-existing-client-request")
    );

    let local_id = materialize_remote_order(&conn, &remote_order)
        .expect("materialize remote order")
        .expect("existing local id");
    assert_eq!(local_id, "ord-existing-client-request");

    let order_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
        .unwrap();
    assert_eq!(order_count, 1);
}

#[test]
fn test_build_remote_order_repair_since_cursor_uses_previous_day_of_updated_at() {
    let lookup = LocalOrderRemoteLookup {
        local_order_id: "ord-repair-window".to_string(),
        supabase_id: Some("remote-order-repair-window".to_string()),
        order_number: Some("ORD-REPAIR-WINDOW".to_string()),
        created_at: Some("2026-03-23T04:15:00Z".to_string()),
        updated_at: Some("2026-03-25T05:10:00Z".to_string()),
    };

    let since_cursor = build_remote_order_repair_since_cursor(&lookup);
    assert_eq!(since_cursor, "2026-03-24T05:10:00Z");
}

#[test]
fn test_build_remote_order_repair_since_cursor_normalizes_sqlite_timestamps() {
    let lookup = LocalOrderRemoteLookup {
        local_order_id: "ord-repair-window-sqlite".to_string(),
        supabase_id: Some("remote-order-repair-window-sqlite".to_string()),
        order_number: Some("ORD-REPAIR-WINDOW-SQLITE".to_string()),
        created_at: Some("2026-03-23 04:15:00".to_string()),
        updated_at: Some("2026-03-25 05:10:00".to_string()),
    };

    let since_cursor = build_remote_order_repair_since_cursor(&lookup);
    assert_eq!(since_cursor, "2026-03-24T05:10:00Z");
}

#[test]
fn test_normalize_remote_order_repair_since_cursor_accepts_offset_timestamps() {
    assert_eq!(
        normalize_remote_order_repair_since_cursor("2026-04-29T01:49:11.103145+02:00"),
        "2026-04-28T23:49:11Z"
    );
    assert_eq!(
        normalize_remote_order_repair_since_cursor("2026-04-28T23:49:11+00:00"),
        "2026-04-28T23:49:11Z"
    );
}

#[test]
fn test_parse_order_pull_cursor_preserves_microseconds_and_rejects_invalid_ids() {
    let input = serde_json::json!({ "timestamp": "2026-09-08T12:00:00.123456+02:00", "id": "11111111-1111-4111-8111-111111111111" });
    let cursor = parse_order_pull_cursor(Some(&input)).expect("valid cursor");
    assert_eq!(cursor.timestamp, "2026-09-08T10:00:00.123456Z");
    assert_eq!(
        cursor.id.as_deref(),
        Some("11111111-1111-4111-8111-111111111111")
    );
    let invalid = serde_json::json!({ "timestamp": cursor.timestamp, "id": "unsafe,filter" });
    assert!(parse_order_pull_cursor(Some(&invalid)).is_none());
}

#[test]
fn test_normalize_remote_order_repair_since_cursor_falls_back_for_invalid_values() {
    assert_eq!(
        normalize_remote_order_repair_since_cursor("not-a-date"),
        ORDER_SYNC_SINCE_FALLBACK
    );
    assert_eq!(
        normalize_remote_order_repair_since_cursor(""),
        ORDER_SYNC_SINCE_FALLBACK
    );
}

#[test]
#[serial_test::serial]
fn terminal_heartbeat_sender_tracks_only_accepted_present_plugin_revisions() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    set_terminal_setting(&db, "organization_id", "org");
    set_terminal_setting(&db, "terminal_id", "till");
    set_terminal_setting(&db, "branch_id", "branch");
    let state = SyncState::new();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (reply, expected) in [
        (
            serde_json::json!({"success":true,"plugin_config_revision":"A"}),
            serde_json::json!("A"),
        ),
        (serde_json::json!({"success":true}), serde_json::json!("A")),
        (
            serde_json::json!({"success":false,"plugin_config_revision":"B"}),
            serde_json::json!("A"),
        ),
        (
            serde_json::json!({"success":true,"plugin_config_revision":null}),
            serde_json::Value::Null,
        ),
    ] {
        runtime
            .block_on(send_terminal_heartbeat_with_sender(
                &db,
                &state,
                true,
                |_| async move { Ok(reply) },
            ))
            .unwrap();
        assert_eq!(
            *state.plugin_revision.lock().unwrap(),
            Some(("org|branch|till".into(), expected))
        );
    }
}

#[test]
#[serial_test::serial]
fn terminal_heartbeat_sender_skips_offline_and_does_not_mutate_sync_queue_on_failure() {
    let db = test_db();
    set_terminal_setting(&db, "terminal_id", "terminal-heartbeat-2");
    set_terminal_setting(&db, "branch_id", "branch-heartbeat-2");
    insert_sync_queue_row(&db, "payment", "pending");

    let sync_state = SyncState::new();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let offline_calls = call_count.clone();
    let offline_result = runtime.block_on(send_terminal_heartbeat_with_sender(
        &db,
        &sync_state,
        false,
        move |_| {
            let offline_calls = offline_calls.clone();
            async move {
                offline_calls.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({ "success": true }))
            }
        },
    ));
    assert!(!offline_result.expect("offline heartbeat result"));
    assert_eq!(call_count.load(Ordering::SeqCst), 0);

    let failure_calls = call_count.clone();
    let failed_result = runtime.block_on(send_terminal_heartbeat_with_sender(
        &db,
        &sync_state,
        true,
        move |_| {
            let failure_calls = failure_calls.clone();
            async move {
                failure_calls.fetch_add(1, Ordering::SeqCst);
                Err("heartbeat failed".to_string())
            }
        },
    ));
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
    assert!(failed_result.is_err());

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_type = 'payment' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}

/// Founder's rule, 30/09/2026: a payment record is never missing, and
/// money is never inferred from an order's own fields. A paid remote order
/// with no local payment row used to get one guessed from its tender and
/// total (`sync_reconstructed`), which a courier's cash was then read
/// from, and which hid the missing record from the Z.
#[test]
fn a_paid_remote_order_never_gets_a_payment_row_guessed_from_its_own_fields() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-paid-order-1", "created_at": "2026-09-30T09:15:00Z",
        "order_number": "ORD-REMOTE-PAID-1",
        "items": [{ "name": "Espresso", "quantity": 1, "price": 4.5 }],
        "total_amount": 4.5,
        "status": "completed",
        "order_type": "delivery",
        "payment_status": "paid",
        "payment_method": "cash",
        "updated_at": "2026-09-30T09:15:00Z",
        "payment_transaction_id": "cash-slip-1"
    });

    let applied = apply_remote_orders_page(&conn, vec![remote_order.clone()]);
    assert!(applied.error.is_none(), "{:?}", applied.error);
    let local_id = applied
        .newly_materialized_order_ids
        .first()
        .cloned()
        .expect("materialized");
    // The same order again, as the next pull would bring it, carrying the
    // legacy `completed` label table-service settlement still writes.
    let mut again_order = remote_order;
    again_order["payment_status"] = serde_json::json!("completed");
    again_order["updated_at"] = serde_json::json!("2026-09-30T09:20:00Z");
    let again = apply_remote_orders_page(&conn, vec![again_order]);
    assert!(again.error.is_none(), "{:?}", again.error);
    let label: String = conn
        .query_row(
            "SELECT payment_status FROM orders WHERE id = ?1",
            params![local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        label, "pending",
        "a server label cannot stand in for the ledger"
    );

    let payment_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id = ?1",
            params![local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(payment_rows, 0, "no payment row is guessed");
    let blockers = crate::payment_integrity::load_order_payment_blockers(&conn, &local_id).unwrap();
    assert_eq!(
        blockers
            .iter()
            .map(|blocker| blocker.reason_code.as_str())
            .collect::<Vec<_>>(),
        vec!["missing_local_payment_row"],
        "the Z names the missing record instead"
    );
}

/// The legacy `sync_queue` order-update sender forwarded the queued
/// `paymentStatus` as it stood. It now settles the claim like the parity
/// queue: `paid` goes only when the server already holds the rows that
/// cover the total (field incident 7c2f75dd, 30/09/2026: 10.20 held + 5.00 not
/// sent yet of 15.20), and the legacy `completed` goes as `paid`.
#[test]
fn legacy_order_update_patch_withholds_a_claim_the_server_does_not_hold() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, supabase_id, items, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES ('ord-legacy-7c2f', 'ORD-LEGACY', 'remote-legacy-7c2f', '[]', 15.2, 1520,
                       'completed', 'paid', 'pending',
                       '2026-09-30T22:08:00Z', '2026-09-30T22:08:24Z')",
        [],
    )
    .unwrap();
    for (payment_id, cents, sync_state, remote_id) in [
        (
            "pay-legacy-1020",
            1020_i64,
            "applied",
            Some("remote-pay-legacy-1020"),
        ),
        ("pay-legacy-500", 500, "pending", None),
    ] {
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     sync_status, sync_state, remote_payment_id, created_at, updated_at
                 ) VALUES (?1, 'ord-legacy-7c2f', 'cash', ?2, ?3, 'EUR', 'completed',
                           'pending', ?4, ?5, '2026-09-30T22:08:20Z', '2026-09-30T22:08:20Z')",
            params![
                payment_id,
                cents as f64 / 100.0,
                cents,
                sync_state,
                remote_id
            ],
        )
        .unwrap();
    }
    let payload = serde_json::json!({
        "orderId": "ord-legacy-7c2f",
        "paymentStatus": "completed",
        "totalAmount": 15.2,
    });

    let before = build_legacy_order_update_patch_body(
        &conn,
        "ord-legacy-7c2f",
        "remote-legacy-7c2f",
        "completed",
        &payload,
    );
    assert!(before.get("payment_status").is_none(), "{before}");
    assert_eq!(before["total_amount"], serde_json::json!(15.2), "{before}");

    conn.execute(
        "UPDATE order_payments
             SET sync_state = 'applied', remote_payment_id = 'remote-pay-legacy-500'
             WHERE id = 'pay-legacy-500'",
        [],
    )
    .unwrap();
    let after = build_legacy_order_update_patch_body(
        &conn,
        "ord-legacy-7c2f",
        "remote-legacy-7c2f",
        "completed",
        &payload,
    );
    assert_eq!(after["payment_status"], "paid", "{after}");
}

/// Server change fd3f6665c: the payment is held back while its order's
/// write is outstanding, so an edit's PATCH can land a sync tick before
/// the payment, and the server shows `pending` in between. A pull in that
/// window never lowers what this till's own completed rows cover.
#[test]
fn a_pull_before_the_payment_lands_never_lowers_what_local_rows_cover() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (order_id, paid_cents, label) in [
        ("ord-window-paid", 900_i64, "paid"),
        ("ord-window-part", 400, "partially_paid"),
    ] {
        conn.execute(
            "INSERT INTO orders (
                     id, order_number, supabase_id, items, total_amount, total_amount_cents,
                     status, payment_status, sync_status, created_at, updated_at
                 ) VALUES (?1, ?1, ?2, '[]', 9.0, 900, 'completed', ?3, 'synced',
                           '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
            params![order_id, format!("remote-{order_id}"), label],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     sync_status, sync_state, created_at, updated_at
                 ) VALUES (?1, ?2, 'card', ?3, ?4, 'EUR', 'completed', 'pending', 'pending',
                           '2026-09-30T10:00:05Z', '2026-09-30T10:00:05Z')",
            params![
                format!("pay-{order_id}"),
                order_id,
                paid_cents as f64 / 100.0,
                paid_cents
            ],
        )
        .unwrap();
    }

    let pulled = ["ord-window-paid", "ord-window-part"]
        .iter()
        .map(|order_id| {
            serde_json::json!({
                "id": format!("remote-{order_id}"),
                "status": "completed",
                "payment_status": "pending",
                "total_amount": 9.0,
                "updated_at": "2026-09-30T10:00:15Z"
            })
        })
        .collect();
    let applied = apply_remote_orders_page(&conn, pulled);
    assert!(applied.error.is_none(), "{:?}", applied.error);

    for (order_id, label) in [
        ("ord-window-paid", "paid"),
        ("ord-window-part", "partially_paid"),
    ] {
        let stored: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = ?1",
                params![order_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, label, "{order_id}");
    }
}

#[test]
fn remote_payment_missing_currency_preserves_original_and_never_invents_eur() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let remote_order = serde_json::json!({
        "id":"currency-remote-order", "created_at": "2026-10-04T10:00:00Z", "order_number":"CURRENCY-1",
        "items":[{"name":"Coffee","quantity":1,"price":5}],
        "total_amount":5, "status":"completed", "payment_status":"paid",
        "payment_method":"cash", "updated_at":"2026-10-04T10:00:00Z"
    });
    let local_id = materialize_remote_order(&conn, &remote_order)
        .unwrap()
        .unwrap();
    let mut remote = serde_json::json!({
        "id":"currency-remote-payment", "order_id":"currency-remote-order",
        "amount":5, "payment_method":"cash", "currency":"CHF",
        "created_at":"2026-10-04T10:00:01Z", "updated_at":"2026-10-04T10:00:01Z"
    });
    sync_remote_payment_into_local(&conn, &remote).unwrap();
    remote.as_object_mut().unwrap().remove("currency");
    sync_remote_payment_into_local(&conn, &remote).unwrap();
    let unit: String = conn
        .query_row(
            "SELECT currency FROM order_payments WHERE order_id=?1",
            [&local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unit, "CHF");
    conn.execute("DELETE FROM order_payments WHERE order_id=?1", [&local_id])
        .unwrap();
    assert!(sync_remote_payment_into_local(&conn, &remote)
        .unwrap_err()
        .contains("PAYMENT_CURRENCY_UNAVAILABLE"));
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id=?1",
            [&local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn test_remote_payment_sync_hydrates_reconstructed_placeholder_without_duplicate() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-paid-order-2", "created_at": "2026-03-20T10:00:00Z",
        "order_number": "ORD-REMOTE-PAID-2",
        "items": [{ "name": "Cappuccino", "quantity": 1, "price": 5.5 }],
        "total_amount": 5.5,
        "status": "completed",
        "payment_status": "paid",
        "payment_method": "card",
        "updated_at": "2026-03-20T10:00:00Z"
    });

    let local_id = materialize_remote_order(&conn, &remote_order)
        .expect("materialize remote order")
        .expect("local id");
    // A placeholder an older version guessed from the order's own fields
    // (no longer written since 30/09/2026): the real server payment still
    // adopts it instead of adding a second row.
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 payment_origin, sync_status, sync_state, created_at, updated_at
             ) VALUES ('legacy-placeholder-2', ?1, 'card', 5.5, 550, 'EUR', 'completed',
                       'sync_reconstructed', 'synced', 'applied',
                       '2026-03-20T10:00:00Z', '2026-03-20T10:00:00Z')",
        params![local_id],
    )
    .expect("seed a legacy placeholder");

    let remote_payment = serde_json::json!({
        "id": "payment-remote-2",
        "order_id": "remote-paid-order-2",
        "amount": 5.5,
        "table_session_id": "qa-session-a",
        "seat_number": 3,
        "tip_amount": 2,
        "payment_method": "card",
        "external_transaction_id": "txn-remote-2",
        "currency": "EUR",
        "created_at": "2026-03-20T10:00:05Z",
        "updated_at": "2026-03-20T10:00:05Z",
        "items": [
            {
                "item_index": 0,
                "item_name": "Cappuccino",
                "item_quantity": 1,
                "item_amount": 5.5,
                "order_item_id": "qa-source-item"
            }
        ]
    });

    let changed =
        sync_remote_payment_into_local(&conn, &remote_payment).expect("sync remote payment");
    assert_eq!(changed, 1);

    let payment_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id = ?1",
            params![local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(payment_count, 1);

    let (remote_payment_id, transaction_ref): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT remote_payment_id, transaction_ref
                 FROM order_payments
                 WHERE order_id = ?1",
            params![local_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(remote_payment_id.as_deref(), Some("payment-remote-2"));
    assert_eq!(transaction_ref.as_deref(), Some("txn-remote-2"));

    let item_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM payment_items
                 WHERE order_id = ?1",
            params![local_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(item_count, 1);
    // Repeated and older snapshots must not erase durable check/item identity.
    let mut sparse = remote_payment.clone();
    sparse.as_object_mut().unwrap().remove("items");
    sparse.as_object_mut().unwrap().remove("table_session_id");
    sparse.as_object_mut().unwrap().remove("tip_amount");
    sync_remote_payment_into_local(&conn, &sparse).unwrap();
    let mut legacy_items = remote_payment.clone();
    legacy_items["items"][0]
        .as_object_mut()
        .unwrap()
        .remove("order_item_id");
    sync_remote_payment_into_local(&conn, &legacy_items).unwrap();
    let (session, seat, tip, item): (String, i64, i64, String) = conn
        .query_row(
            "SELECT op.table_session_id, op.seat_number, op.tip_amount_cents, pi.order_item_id
             FROM order_payments op JOIN payment_items pi ON pi.payment_id = op.id
             WHERE op.order_id = ?1",
            params![local_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (session.as_str(), seat, tip, item.as_str()),
        ("qa-session-a", 3, 200, "qa-source-item")
    );
}

#[test]
fn targeted_lookup_observes_closed_parent_before_copying_money() {
    check_targeted_foreign_lookup(true);
}

#[test]
fn targeted_foreign_lookup_defers_an_unknown_close() {
    check_targeted_foreign_lookup(false);
}

fn check_targeted_foreign_lookup(closed: bool) {
    let _keys = crate::tests::fake_keyring::install_seeded([("terminal_id", "here")]);
    let db = test_db();
    db.conn.lock().unwrap().execute_batch("INSERT INTO orders
        (id,supabase_id,terminal_id,items,total_amount,total_amount_cents,status,order_type,payment_status,sync_status,created_at,updated_at)
        VALUES('local','remote','there','[]',12,1200,'completed','pickup','pending','synced','2026-02-16T19:59:00Z','2026-02-16T19:59:00Z')").unwrap();
    let mut order = serde_json::json!({"id":"remote","terminal_id":"there",
        "created_at":"2026-02-16T19:59:00Z"});
    if closed {
        order["is_closed"] = serde_json::json!(true);
        order["z_report_id"] = serde_json::json!("other-z");
    }
    let (url,server) = spawn_json_sequence_server(vec![
        ("/api/pos/payments?".into(),serde_json::json!({"payments":[{"id":"p","order_id":"remote",
            "amount":12,"payment_method":"cash","currency":"EUR","terminal_id":"there","created_at":"2026-02-16T19:59:00Z"}]}).to_string()),
        ("/api/pos/orders?".into(),serde_json::json!({"orders":[order]}).to_string())
    ]);
    let outcome = tauri::async_runtime::block_on(
        reconcile_remote_payments_for_local_order_with_context(&db, &url, "test-api-key", "local"),
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(outcome.changed, 0);
    assert_eq!(
        remote_order_import_z_closed(&db.conn.lock().unwrap(), "remote", &Value::Null),
        closed
    );
}

#[test]
fn w6x_only_background_sync_retries_repair_money() {
    let commands = include_str!("../commands/shifts.rs");
    assert!(include_str!("../support/app_command_shift_close.rs").contains("::finish_shift_close("));
    assert!(!commands.contains("repair_transport::recover_money"));
    assert!(!include_str!("../commands/analytics.rs").contains("repair_transport::recover_money"));
    assert_eq!(
        include_str!("../sync.rs")
            .matches("repair_transport::recover_money")
            .count(),
        1
    );
}
#[test]
fn one_unapplied_repair_does_not_abort_the_replay_batch() {
    let retry = top_level_fn_body(
        include_str!("../repair_transport.rs"),
        "pub(crate) async fn recover_money(",
    );
    let batch = retry.split_once("for (id, body) in pending").unwrap().1;
    assert!(batch.contains("settle_money_reply"));
    assert!(!batch.contains("settle_money_reply(db, &id, &result)?"));
}

#[test]
fn test_remote_payment_recovery_uses_local_supabase_id_when_order_search_misses() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-sync-test")]);
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (10.0 → 1000).
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'ord-direct-repair', 'remote-order-direct-repair', 'ORD-DIRECT-REPAIR', '[]',
                10.0, 1000, 'completed', 'pickup', 'pending', 'synced',
                '2026-04-18T18:20:00Z', '2026-04-18T18:20:00Z'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let (mock_url, server_handle) = spawn_json_sequence_server(vec![(
        "/api/pos/payments?limit=200&order_id=remote-order-direct-repair".to_string(),
        serde_json::json!({
            "success": true,
            "payments": [{
                "id": "remote-payment-direct-repair",
                "order_id": "remote-order-direct-repair",
                "amount": 10.0,
                "payment_method": "cash",
                "currency": "EUR",
                "created_at": "2026-04-18T18:21:00Z",
                "updated_at": "2026-04-18T18:21:00Z"
            }]
        })
        .to_string(),
    )]);

    let outcome =
        tauri::async_runtime::block_on(reconcile_remote_payments_for_local_order_with_context(
            &db,
            &mock_url,
            "test-api-key",
            "ord-direct-repair",
        ))
        .expect("reconcile remote payments using supabase id");
    assert_eq!(outcome.changed, 1);
    assert_eq!(outcome.mirrored_payments.len(), 1);
    server_handle.join().expect("join mock sequence server");

    let conn = db.conn.lock().unwrap();
    let (payment_status, payment_count, remote_payment_id): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT
                     payment_status,
                     (SELECT COUNT(*) FROM order_payments
                      WHERE order_id = 'ord-direct-repair' AND status = 'completed'),
                     (SELECT remote_payment_id FROM order_payments
                      WHERE order_id = 'ord-direct-repair'
                      ORDER BY created_at DESC
                      LIMIT 1)
                 FROM orders
                 WHERE id = 'ord-direct-repair'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_status, "paid");
    // W6: with a single recovered cash payment row, derive returns
    // "cash" (not "split"). The pre-drop assertion leveraged the
    // old stored-column stickiness; post-v55 we read the actual
    // method from the hydrated payment row.
    let payment_method =
        crate::payments::derive_payment_method(&conn, "ord-direct-repair").expect("derive method");
    assert_eq!(payment_method.as_deref(), Some("cash"));
    assert_eq!(payment_count, 1);
    assert_eq!(
        remote_payment_id.as_deref(),
        Some("remote-payment-direct-repair")
    );
}

#[test]
fn payment_pull_after_429_keeps_pending_cash_until_replayed() {
    for rate_limited in [false, true] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "terminal", "organization_id", "org-test").unwrap();
        conn.execute_batch(
            "INSERT INTO orders (id,supabase_id,items,total_amount,total_amount_cents,status,
                                 payment_status,sync_status,created_at,updated_at)
             VALUES ('sale','server-sale','[]',5,500,'completed','paid','synced',datetime('now'),datetime('now'));
             INSERT INTO order_payments (id,order_id,remote_payment_id,method,amount,amount_cents,currency,
                 cash_received,cash_received_cents,change_given,change_given_cents,status,payment_origin,
                 sync_status,sync_state,idempotency_key,created_at,updated_at)
             VALUES ('receipt','sale','server-receipt','cash',5,500,'EUR',5,500,0,0,'completed','manual',
                 'pending','pending','original-receipt',datetime('now'),datetime('now'));",
        ).unwrap();
        payments::refresh_payment_sync_queue_entry(&conn, "receipt").unwrap();
        if rate_limited {
            conn.execute(
                "UPDATE parity_sync_queue SET error_message='HTTP_429_CLIENT_ERROR',
                          next_retry_at='2099-01-01T00:00:00Z' WHERE record_id='receipt'",
                [],
            )
            .unwrap();
        }
        let queued = || {
            conn.query_row(
                "SELECT id,data,next_retry_at FROM parity_sync_queue
             WHERE table_name='payments' AND record_id='receipt' AND status='pending'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .unwrap()
        };
        let original = queued().unwrap();
        let mut page = serde_json::json!({"next_cursor":"after-card","payments":[{
            "id":"server-receipt", "order_id":"server-sale", "payment_method":"card",
            "amount":5.0, "currency":"EUR", "status":"completed",
            "metadata":{"local_payment_id":"receipt"}
        }]});
        apply_remote_payment_page(&conn, &page).unwrap();
        assert_eq!(queued(), Some(original));
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM order_payments WHERE id='receipt' AND method='cash'
             AND cash_received_cents=500 AND change_given_cents=0 AND sync_state='pending'
             AND remote_payment_id='server-receipt' AND idempotency_key='original-receipt'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
        page["payments"][0]["payment_method"] = serde_json::json!("cash");
        page["next_cursor"] = serde_json::json!("after-cash");
        apply_remote_payment_page(&conn, &page).unwrap();
        assert!(queued().is_none());
        assert_eq!(
            conn.query_row(
                "SELECT sync_state FROM order_payments WHERE id='receipt'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "applied"
        );
    }
}

#[test]
fn test_remote_payment_sync_matches_metadata_local_payment_and_clears_queue_failure() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    let remote_order = serde_json::json!({
        "id": "remote-paid-order-meta", "created_at": "2026-03-20T11:00:00Z",
        "client_order_id": "ord-paid-meta-local",
        "order_number": "ORD-REMOTE-META-1",
        "items": [{ "name": "Toast", "quantity": 1, "price": 6.7 }],
        "total_amount": 6.7,
        "status": "completed",
        "payment_status": "paid",
        "payment_method": "cash",
        "updated_at": "2026-03-20T11:00:00Z"
    });

    let local_order_id = materialize_remote_order(&conn, &remote_order)
        .expect("materialize remote order")
        .expect("local order id");

    // W4e Step 0: dual-populate (6.7 → 670).
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-meta-local', ?1, 'cash', 6.7, 670, 'EUR', 'completed',
                'failed', 'failed', '2026-03-20T11:00:01Z', '2026-03-20T11:00:01Z'
            )",
        params![local_order_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'payment', 'pay-meta-local', 'insert', '{}', 'payment:pay-meta-local',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
        [],
    )
    .unwrap();

    let remote_payment = serde_json::json!({
        "id": "payment-remote-meta",
        "order_id": "remote-paid-order-meta",
        "amount": 6.7,
        "payment_method": "cash",
        "currency": "EUR",
        "created_at": "2026-03-20T11:00:05Z",
        "updated_at": "2026-03-20T11:00:05Z",
        "metadata": {
            "local_payment_id": "pay-meta-local"
        }
    });

    let changed =
        sync_remote_payment_into_local(&conn, &remote_payment).expect("sync remote payment");
    assert_eq!(changed, 1);

    let (remote_payment_id, sync_state, sync_status): (Option<String>, String, String) = conn
        .query_row(
            "SELECT remote_payment_id, sync_state, sync_status
                 FROM order_payments
                 WHERE id = 'pay-meta-local'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(remote_payment_id.as_deref(), Some("payment-remote-meta"));
    assert_eq!(sync_state, "applied");
    assert_eq!(sync_status, "synced");

    let (queue_status, queue_error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'payment' AND entity_id = 'pay-meta-local'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(queue_status, "synced");
    assert!(queue_error.is_none());
}

#[test]
fn test_reconcile_applied_payment_queue_rows_clears_stale_failed_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (13.4/6.7 → 1340/670).
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
            ) VALUES (
                'ord-payment-reconcile', 'remote-payment-reconcile', '[]', 13.4, 1340, 'completed', 'synced',
                datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-applied-stale', 'ord-payment-reconcile', 'cash', 6.7, 670, 'EUR', 'completed',
                'remote-pay-applied', 'synced', 'applied', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'payment', 'pay-applied-stale', 'insert', '{}', 'payment:pay-applied-stale',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'order_payments', 'pay-applied-stale', 'insert', '{}', 'order_payments:pay-applied-stale',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
            [],
        )
        .unwrap();
    drop(conn);

    let reconciled = reconcile_applied_payment_queue_rows(&db).expect("reconcile applied rows");
    assert_eq!(reconciled, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_status, queue_error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'payment' AND entity_id = 'pay-applied-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(queue_status, "synced");
    assert!(queue_error.is_none());

    let (legacy_queue_status, legacy_queue_error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'order_payments' AND entity_id = 'pay-applied-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(legacy_queue_status, "synced");
    assert!(legacy_queue_error.is_none());
}

#[test]
fn equal_gross_with_different_tip_or_reference_is_not_an_exact_copy() {
    let db = test_db();
    insert_minimal_order(&db, "receipt-order", "pending");
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,remote_payment_id,sync_status,sync_state,created_at,updated_at)
        VALUES ('original','receipt-order','card',6,600,'EUR','completed','remote','synced','applied',datetime('now'),datetime('now')),
               ('taken','receipt-order','card',6,600,'EUR','completed',NULL,'failed','failed',datetime('now'),datetime('now'));").unwrap();
    for change in [
        "tip_amount=1,tip_amount_cents=100",
        "tip_amount=0,tip_amount_cents=0,transaction_ref='another'",
        "transaction_ref=NULL,currency='CHF'",
    ] {
        conn.execute(
            &format!("UPDATE order_payments SET {change} WHERE id='taken'"),
            [],
        )
        .unwrap();
        assert!(
            find_canonical_duplicate_payment_target_with_conn(&conn, "taken", None)
                .unwrap()
                .is_none(),
            "{change}"
        );
    }
}

#[test]
fn test_resolve_duplicate_payment_total_conflict_voids_stale_duplicate_and_clears_queue_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (6.0 → 600).
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, payment_status,
                payment_transaction_id, sync_status, created_at, updated_at
            ) VALUES (
                'ord-payment-duplicate', 'remote-payment-duplicate', '[]', 6.0, 600, 'completed',
                'partially_paid', 'pay-duplicate', 'synced', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-canonical', 'ord-payment-duplicate', 'cash', 6.0, 600, 'EUR', 'completed',
                'remote-pay-canonical', 'synced', 'applied', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-duplicate', 'ord-payment-duplicate', 'cash', 6.0, 600, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'payment', 'pay-duplicate', 'insert', '{}', 'payment:pay-duplicate',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'order_payments', 'pay-duplicate', 'insert', '{}', 'order_payments:pay-duplicate',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
        [],
    )
    .unwrap();
    conn.execute("UPDATE order_payments SET metadata=json_object('local_payment_id','pay-duplicate') WHERE id='pay-canonical'", []).unwrap();
    drop(conn);

    let resolved_at = "2026-03-25T11:39:00Z";
    let canonical_payment_id = {
        let conn = db.conn.lock().unwrap();
        resolve_duplicate_payment_total_conflict_with_conn(
            &conn,
            "pay-duplicate",
            resolved_at,
            None,
        )
        .expect("resolve duplicate conflict")
    };

    assert_eq!(canonical_payment_id.as_deref(), Some("pay-canonical"));

    let conn = db.conn.lock().unwrap();
    let (status, sync_status, sync_state, void_reason): (String, String, String, Option<String>) =
        conn.query_row(
            "SELECT status, sync_status, sync_state, void_reason
                 FROM order_payments
                 WHERE id = 'pay-duplicate'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(status, "voided");
    assert_eq!(sync_status, "synced");
    assert_eq!(sync_state, "applied");
    assert!(void_reason
        .as_deref()
        .unwrap_or_default()
        .contains("pay-canonical"));

    let synced_queue_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM sync_queue
                 WHERE entity_id = 'pay-duplicate'
                   AND entity_type IN ('payment', 'order_payments')
                   AND status = 'synced'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(synced_queue_rows, 2);

    let (order_payment_status, order_transaction_id): (String, Option<String>) = conn
        .query_row(
            "SELECT payment_status, payment_transaction_id
                 FROM orders
                 WHERE id = 'ord-payment-duplicate'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(order_payment_status, "paid");
    // W6: derive from actual payment rows instead of reading the
    // dropped column. The canonical cash payment survives → "cash".
    let order_payment_method =
        crate::payments::derive_payment_method(&conn, "ord-payment-duplicate")
            .expect("derive method");
    assert_eq!(order_payment_method.as_deref(), Some("cash"));
    assert_eq!(order_transaction_id.as_deref(), Some("pay-canonical"));
}

#[test]
fn test_resolve_stale_local_payment_total_conflict_reviews_unsynced_overpay_and_preserves_other_payments(
) {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (6.9/2.0/7.4 → 690/200/740).
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, payment_status,
                payment_transaction_id, sync_status, created_at, updated_at
            ) VALUES (
                'ord-payment-stale', 'remote-payment-stale', '[]', 6.9, 690, 'completed',
                'partially_paid', 'pay-stale', 'synced', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-valid', 'ord-payment-stale', 'cash', 2.0, 200, 'EUR', 'completed',
                'remote-pay-valid', 'synced', 'applied', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-stale', 'ord-payment-stale', 'cash', 7.4, 740, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'payment', 'pay-stale', 'insert', '{}', 'payment:pay-stale',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'order_payments', 'pay-stale', 'insert', '{}', 'order_payments:pay-stale',
                'failed', 5, 5, 'Payment exceeds order total'
            )",
        [],
    )
    .unwrap();

    // W4e Step 0: dual-populate (9.5 → 950).
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, payment_status,
                sync_status, created_at, updated_at
            ) VALUES (
                'ord-payment-other', 'remote-payment-other', '[]', 9.5, 950, 'completed',
                'paid', 'synced', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-other', 'ord-payment-other', 'cash', 9.5, 950, 'EUR', 'completed',
                'remote-pay-other', 'synced', 'applied', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    drop(conn);

    let resolved_at = "2026-03-28T11:15:00Z";
    let resolution = {
        let conn = db.conn.lock().unwrap();
        resolve_stale_local_payment_total_conflict_with_conn(&conn, "pay-stale", resolved_at)
            .expect("resolve stale local overpay")
    };

    let resolution = resolution.expect("stale local overpay should resolve");
    assert_eq!(resolution.order_id, "ord-payment-stale");
    assert!((resolution.amount - 7.4).abs() < 0.001);
    assert!((resolution.outstanding_before.unwrap() - 4.9).abs() < 0.001);

    let conn = db.conn.lock().unwrap();
    let (status, sync_status, sync_state, void_reason): (String, String, String, Option<String>) =
        conn.query_row(
            "SELECT status, sync_status, sync_state, void_reason
                 FROM order_payments
                 WHERE id = 'pay-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(status, "duplicate_review");
    let reviews =
        crate::payment_review::load_unresolved_set_aside_payments(&conn, "", None).unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].reason, "exceeds_amount_due");
    assert_eq!(reviews[0].amount_cents, 740);
    let blockers =
        crate::payment_integrity::load_payments_need_review_blockers(&conn, "", None).unwrap();
    assert_eq!(blockers[0].reason_code, "payments_need_review");
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM recovery_action_log WHERE entity_id='pay-stale' AND action_id='payment_set_aside'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    assert_eq!(sync_status, "synced");
    assert_eq!(sync_state, "applied");
    assert!(void_reason.is_none());

    let synced_queue_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM sync_queue
                 WHERE entity_id = 'pay-stale'
                   AND entity_type IN ('payment', 'order_payments')
                   AND status = 'synced'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(synced_queue_rows, 2);

    let (order_payment_status, order_transaction_id): (String, Option<String>) = conn
        .query_row(
            "SELECT payment_status, payment_transaction_id
                 FROM orders
                 WHERE id = 'ord-payment-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(order_payment_status, "partially_paid");
    // W6: after the overpayment is set aside, the remaining valid
    // payment is a single cash row → derive returns "cash".
    let order_payment_method =
        crate::payments::derive_payment_method(&conn, "ord-payment-stale").expect("derive method");
    assert_eq!(order_payment_method.as_deref(), Some("cash"));
    assert_eq!(order_transaction_id.as_deref(), Some("pay-valid"));

    let (other_status, other_remote_id): (String, Option<String>) = conn
        .query_row(
            "SELECT status, remote_payment_id
                 FROM order_payments
                 WHERE id = 'pay-other'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(other_status, "completed");
    assert_eq!(other_remote_id.as_deref(), Some("remote-pay-other"));
}

#[test]
fn excess_payment_without_a_server_breakdown_is_still_money_taken() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO orders(id,supabase_id,items,total_amount,total_amount_cents,status,payment_status,sync_status,created_at,updated_at)
      VALUES('ord-bare','remote-bare','[]',10,1000,'completed','paid','synced',datetime('now'),datetime('now'));
      INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,created_at,updated_at)
      VALUES('pay-bare','ord-bare','cash',10,1000,'EUR','completed','failed','failed',datetime('now'),datetime('now'));").unwrap();
    resolve_payment_total_conflict_with_server_hint_with_conn(
        &conn,
        "pay-bare",
        "HTTP 422: Payment exceeds order total",
        "2026-04-18T04:20:00Z",
    )
    .unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM order_payments WHERE id='pay-bare'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "duplicate_review");
}

#[test]
fn test_resolve_payment_total_conflict_with_server_hint_with_conn_reviews_when_local_order_snapshot_is_stale(
) {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (9.5/4.79/0.55 → 950/479/55).
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, payment_status,
                payment_transaction_id, sync_status, created_at, updated_at
            ) VALUES (
                'ord-payment-server-hint', 'remote-payment-server-hint', '[]', 9.5, 950, 'completed',
                'paid', 'pay-server-valid', 'synced', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-server-valid', 'ord-payment-server-hint', 'cash', 4.79, 479, 'EUR', 'completed',
                'remote-pay-server-valid', 'synced', 'applied', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-server-stale', 'ord-payment-server-hint', 'cash', 0.55, 55, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    drop(conn);

    let resolved_at = "2026-04-18T04:20:00Z";
    {
        let conn = db.conn.lock().unwrap();
        let without_server_hint = resolve_stale_local_payment_total_conflict_with_conn(
            &conn,
            "pay-server-stale",
            resolved_at,
        )
        .expect("run stale local-only conflict resolver");
        assert!(without_server_hint.is_none());
    }

    let resolution = {
        let conn = db.conn.lock().unwrap();
        resolve_payment_total_conflict_with_server_hint_with_conn(
                &conn,
                "pay-server-stale",
                "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55\"}",
                resolved_at,
            )
            .expect("resolve payment total conflict using server hint")
    };

    let resolution = resolution.expect("server hint should resolve stale payment");
    assert_eq!(resolution.order_id, "ord-payment-server-hint");
    assert!((resolution.amount - 0.55).abs() < 0.001);
    assert!(resolution.outstanding_before.unwrap().abs() < 0.001);

    let conn = db.conn.lock().unwrap();
    let (status, sync_status, sync_state, void_reason): (String, String, String, Option<String>) =
        conn.query_row(
            "SELECT status, sync_status, sync_state, void_reason
                 FROM order_payments
                 WHERE id = 'pay-server-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(status, "duplicate_review");
    assert_eq!(sync_status, "synced");
    assert_eq!(sync_state, "applied");
    assert!(void_reason.is_none());
}

#[test]
fn test_resolve_payment_total_conflict_does_not_void_while_order_update_is_pending() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, payment_status,
                payment_transaction_id, sync_status, created_at, updated_at
            ) VALUES (
                'ord-payment-pending-update', 'remote-payment-pending-update', '[]', 7.0, 700, 'completed',
                'paid', 'pay-pending-update-valid', 'pending', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-pending-update-valid', 'ord-payment-pending-update', 'cash', 7.0, 700, 'EUR', 'completed',
                'remote-pay-pending-update-valid', 'synced', 'applied', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-pending-update-extra', 'ord-payment-pending-update', 'cash', 0.5, 50, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    drop(conn);

    insert_parity_sync_queue_row(&db, "orders", "ord-payment-pending-update", "pending");

    let resolved_at = "2026-04-27T18:36:00Z";
    let resolution = {
        let conn = db.conn.lock().unwrap();
        resolve_payment_total_conflict_with_server_hint_with_conn(
                &conn,
                "pay-pending-update-extra",
                "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 7, tip: 0, existing completed: 7, payment: 0.5\"}",
                resolved_at,
            )
            .expect("server hint conflict resolver should not fail")
    };

    assert!(
        resolution.is_none(),
        "pending parent order update means the server total may be stale"
    );

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM order_payments WHERE id = 'pay-pending-update-extra'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "completed");
}

#[test]
fn test_payment_total_conflict_defers_item_backed_table_partial_payment() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let items = serde_json::json!([
        {
            "id": "manual-table-item",
            "name": "Manual Item",
            "quantity": 2,
            "unit_price": 11.0,
            "total_price": 22.0
        }
    ])
    .to_string();

    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents,
                subtotal, subtotal_cents, tax_amount, tax_amount_cents,
                status, payment_status, order_type, sync_status, created_at, updated_at
            ) VALUES (
                'ord-table-lagged-partial', 'remote-table-lagged-partial', 'ORD-TABLE-LAG',
                ?1, 22.0, 2200, 22.0, 2200, 0.0, 0,
                'completed', 'partially_paid', 'dine-in', 'synced', datetime('now'), datetime('now')
            )",
        params![items],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-table-base', 'ord-table-lagged-partial', 'cash', 11.0, 1100, 'EUR', 'completed',
                'remote-pay-table-base', 'synced', 'applied', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, sync_last_error, created_at, updated_at
            ) VALUES (
                'pay-table-extra-partial', 'ord-table-lagged-partial', 'cash', 2.0, 200, 'EUR', 'completed',
                'failed', 'failed', 'Payment exceeds order total', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();

    let resolution = resolve_payment_total_conflict_with_server_hint_with_conn(
            &conn,
            "pay-table-extra-partial",
            "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 11, tip: 0, existing completed: 11, payment: 2\"}",
            "2026-05-21T08:25:00Z",
        )
        .expect("server hint conflict resolver should not fail");

    assert!(
        resolution.is_none(),
        "item-backed local table total should defer the payment instead of voiding it"
    );

    let (payment_status, sync_status, sync_state): (String, String, String) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'pay-table-extra-partial'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_status, "completed");
    assert_eq!(sync_status, "pending");
    assert_eq!(sync_state, "waiting_parent");

    assert!(has_outstanding_local_order_queue(
        &conn,
        "ord-table-lagged-partial"
    ));
}

#[test]
fn test_payment_total_conflict_defers_cumulative_item_backed_table_payments() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let items = serde_json::json!([
        {
            "id": "manual-table-item",
            "name": "Manual Item",
            "quantity": 2,
            "unit_price": 11.0,
            "total_price": 22.0
        }
    ])
    .to_string();

    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents,
                subtotal, subtotal_cents, tax_amount, tax_amount_cents,
                status, payment_status, order_type, sync_status, created_at, updated_at
            ) VALUES (
                'ord-table-lagged-cumulative', 'remote-table-lagged-cumulative', 'ORD-TABLE-LAG-CUM',
                ?1, 22.0, 2200, 22.0, 2200, 0.0, 0,
                'completed', 'partially_paid', 'dine-in', 'synced', datetime('now'), datetime('now')
            )",
            params![items],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-table-cumulative-base', 'ord-table-lagged-cumulative', 'cash', 11.0, 1100, 'EUR', 'completed',
                'remote-pay-table-cumulative-base', 'synced', 'applied', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, sync_last_error, created_at, updated_at
            ) VALUES (
                'pay-table-cumulative-two', 'ord-table-lagged-cumulative', 'cash', 2.0, 200, 'EUR', 'completed',
                'pending', 'waiting_parent', 'Deferred payment because admin order total is stale', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, sync_last_error, created_at, updated_at
            ) VALUES (
                'pay-table-cumulative-nine', 'ord-table-lagged-cumulative', 'cash', 9.0, 900, 'EUR', 'completed',
                'failed', 'failed', 'Payment exceeds order total', datetime('now'), datetime('now')
            )",
            [],
        )
        .unwrap();

    let resolution = resolve_payment_total_conflict_with_server_hint_with_conn(
            &conn,
            "pay-table-cumulative-nine",
            "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 11, tip: 0, existing completed: 11, payment: 9\"}",
            "2026-05-30T21:45:00Z",
        )
        .expect("server hint conflict resolver should not fail");

    assert!(
        resolution.is_none(),
        "cumulative local payments should wait for the item-backed order total to reach admin"
    );

    let (payment_status, sync_status, sync_state): (String, String, String) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'pay-table-cumulative-nine'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_status, "completed");
    assert_eq!(sync_status, "pending");
    assert_eq!(sync_state, "waiting_parent");
    assert!(has_outstanding_local_order_queue(
        &conn,
        "ord-table-lagged-cumulative"
    ));
}

#[test]
fn test_payment_total_conflict_defers_when_remote_order_total_lags_local_delivery_delta() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents,
                subtotal, subtotal_cents, delivery_fee, delivery_fee_cents,
                status, payment_status, order_type, sync_status, branch_id,
                delivery_address, created_at, updated_at
            ) VALUES (
                'ord-lagged-delta', 'remote-lagged-delta', 'ORD-LAGGED', '[]', 6.4, 640,
                6.4, 640, 0.4, 40,
                'completed', 'paid', 'delivery', 'synced', 'branch-1',
                'Lagged Street 1', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
            ) VALUES (
                'pay-lagged-base', 'ord-lagged-delta', 'cash', 6.0, 600, 'EUR', 'completed',
                'remote-pay-lagged-base', 'synced', 'applied', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, sync_last_error, created_at, updated_at
            ) VALUES (
                'pay-lagged-delta', 'ord-lagged-delta', 'cash', 0.4, 40, 'EUR', 'completed',
                'failed', 'failed', 'Payment exceeds order total', datetime('now'), datetime('now')
            )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
            ) VALUES (
                'payment', 'pay-lagged-delta', 'insert', '{}', 'payment:pay-lagged-delta',
                'failed', 5, 5,
                'Payment exceeds order total (HTTP 422): \"Order total: 6, tip: 0, existing completed: 6, payment: 0.4\"'
            )",
            [],
        )
        .unwrap();

    let deferred = defer_payment_total_conflict_while_parent_order_lags_with_conn(
            &conn,
            "pay-lagged-delta",
            "Payment exceeds order total (HTTP 422): \"Order total: 6, tip: 0, existing completed: 6, payment: 0.4\"",
            "2026-04-28T10:00:00Z",
        )
        .expect("defer lagged payment conflict")
        .expect("lagged payment should defer");

    assert_eq!(deferred.order_id, "ord-lagged-delta");
    assert!(deferred.queued_order_update);
    assert!((deferred.local_total - 6.4).abs() < 0.001);
    assert!((deferred.remote_total - 6.0).abs() < 0.001);

    let (payment_status, sync_status, sync_state): (String, String, String) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'pay-lagged-delta'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_status, "completed");
    assert_eq!(sync_status, "pending");
    assert_eq!(sync_state, "waiting_parent");

    let queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'payment'
                   AND entity_id = 'pay-lagged-delta'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(queue_status, "deferred");

    let order_update_payload: String = conn
        .query_row(
            "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'ord-lagged-delta'
                   AND operation = 'UPDATE'
                 ORDER BY id DESC
                 LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&order_update_payload).unwrap();
    assert_eq!(payload["orderType"], "delivery");
    assert_eq!(payload["totalAmount"].as_f64().unwrap(), 6.4);
    assert_eq!(payload["deliveryFee"].as_f64().unwrap(), 0.4);
    assert_eq!(payload["deliveryAddress"], "Lagged Street 1");

    let blockers = crate::payment_integrity::load_order_payment_blockers(&conn, "ord-lagged-delta")
        .expect("load blockers");
    assert!(
        blockers.is_empty(),
        "deferred local repair still settles the order"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_recover_payment_total_conflicts_refreshes_remote_order_snapshot_before_reviewing_stale_local_payment(
) {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-payment-refresh")]);
    let db = test_db();
    set_terminal_setting(&db, "terminal_id", "terminal-payment-refresh");
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (9.95/9.7/0.25 → 995/970/25).
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                payment_transaction_id, sync_status, created_at, updated_at
             ) VALUES (
                'ord-payment-refresh', 'remote-order-refresh', 'ORD-REFRESH-1', '[]', 9.95, 995, 'completed',
                'partially_paid', 'pay-refresh-stale', 'synced',
                '2026-04-16T09:00:00Z', '2026-04-16T09:00:00Z'
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-refresh-canonical', 'ord-payment-refresh', 'cash', 9.7, 970, 'EUR', 'completed',
                'remote-pay-refresh-canonical', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-refresh-stale', 'ord-payment-refresh', 'cash', 0.25, 25, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
             ) VALUES (
                'payment', 'pay-refresh-stale', 'insert', '{}', 'payment:pay-refresh-stale',
                'failed', 5, 5, 'Payment exceeds order total'
             )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
             ) VALUES (
                'order_payments', 'pay-refresh-stale', 'insert', '{}', 'order_payments:pay-refresh-stale',
                'failed', 5, 5, 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let (mock_url, server_handle) = spawn_json_sequence_server(vec![
        (
            "/api/pos/payments?limit=200&order_id=remote-order-refresh".to_string(),
            serde_json::json!({
                "payments": [{
                    "id": "remote-pay-refresh-canonical",
                    "order_id": "remote-order-refresh",
                    "amount": 9.7,
                    "payment_method": "cash",
                    "created_at": "2026-04-16T09:00:00Z",
                    "updated_at": "2026-04-16T09:00:00Z",
                }]
            })
            .to_string(),
        ),
        (
            "/api/pos/orders?limit=25&search=remote-order-refresh".to_string(),
            serde_json::json!({
                "orders": [{
                    "id": "remote-order-refresh", "created_at": "2026-04-16T09:00:00Z",
                    "order_number": "ORD-REFRESH-1",
                    "total_amount": 9.7,
                    "payment_status": "paid",
                    "payment_method": "cash",
                    "updated_at": "2026-04-16T09:39:05Z",
                }]
            })
            .to_string(),
        ),
    ]);

    let recovered = recover_payment_total_conflicts(&db, &mock_url, "test-api-key")
        .await
        .expect("recover stale payment total conflicts");
    assert_eq!(recovered, 1);
    server_handle.join().expect("join mock sequence server");

    let conn = db.conn.lock().unwrap();
    let (order_total, payment_status): (f64, String) = conn
        .query_row(
            "SELECT total_amount, payment_status
                 FROM orders
                 WHERE id = 'ord-payment-refresh'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!((order_total - 9.7).abs() < 0.001);
    assert_eq!(payment_status, "paid");

    let (status, sync_status, sync_state): (String, String, String) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'pay-refresh-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "duplicate_review");
    assert_eq!(sync_status, "synced");
    assert_eq!(sync_state, "applied");
    assert!(!payment_has_unsynced_queue_rows(&conn, "pay-refresh-stale")
        .expect("stale queue rows should be cleared"));
}

#[test]
fn recovery_keeps_the_remote_cash_and_reviews_the_refused_card_separately() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-sync-test")]);
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (15.0/5.0 → 1500/500).
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, order_number, items, total_amount, total_amount_cents, status, payment_status,
                sync_status, created_at, updated_at
             ) VALUES (
                'ord-payment-mirror-only', 'remote-order-mirror-only', 'ORD-MIRROR-1', '[]', 15.0, 1500, 'completed',
                'partially_paid', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-mirror-blocked', 'ord-payment-mirror-only', 'card', 5.0, 500, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
             ) VALUES (
                'payment', 'pay-mirror-blocked', 'insert', '{}', 'payment:pay-mirror-blocked',
                'failed', 5, 5, 'Payment exceeds order total'
             )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
             ) VALUES (
                'order_payments', 'pay-mirror-blocked', 'insert', '{}', 'order_payments:pay-mirror-blocked',
                'failed', 5, 5, 'Payment exceeds order total'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let (mock_url, server_handle) = spawn_json_sequence_server(vec![
        (
            "/api/pos/payments?limit=200&order_id=remote-order-mirror-only".to_string(),
            serde_json::json!({
                "payments": [{
                    "id": "remote-pay-mirror-only",
                    "order_id": "remote-order-mirror-only",
                    "amount": 10.0,
                    "payment_method": "cash",
                    "currency": "EUR",
                    "created_at": "2026-04-16T09:00:00Z",
                    "updated_at": "2026-04-16T09:00:00Z",
                }]
            })
            .to_string(),
        ),
        (
            "/api/pos/orders?limit=25&search=remote-order-mirror-only".to_string(),
            serde_json::json!({
                "orders": [{
                    "id": "remote-order-mirror-only", "created_at": "2026-04-16T09:00:00Z",
                    "order_number": "ORD-MIRROR-1",
                    "total_amount": 15.0,
                    "payment_status": "partially_paid",
                    "payment_method": "split",
                    "updated_at": "2026-04-16T09:39:05Z",
                }]
            })
            .to_string(),
        ),
    ]);

    let recovered = tauri::async_runtime::block_on(recover_payment_total_conflicts(
        &db,
        &mock_url,
        "test-api-key",
    ))
    .expect("recover mirror-only payment conflicts");
    assert_eq!(recovered, 1);
    server_handle.join().expect("join mock sequence server");

    let conn = db.conn.lock().unwrap();
    let mirrored_payment_count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM order_payments
                 WHERE order_id = 'ord-payment-mirror-only'
                   AND payment_origin = 'sync_reconstructed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mirrored_payment_count, 1);
    assert!(!payment_has_unsynced_queue_rows(&conn, "pay-mirror-blocked").unwrap());
    let review =
        crate::payment_review::load_unresolved_set_aside_payments(&conn, "", None).unwrap();
    assert_eq!(review.len(), 1);
    assert_eq!(review[0].amount_cents, 500);
    assert_eq!(review[0].reason, "exceeds_amount_due");
    assert_eq!(
        conn.query_row(
            "SELECT status FROM order_payments WHERE remote_payment_id='remote-pay-mirror-only'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "completed"
    );
}

#[test]
fn test_cleanup_guard_disables_repeated_delete_attempts() {
    STUCK_RECEIPT_CLEANUP_UNSUPPORTED.store(false, Ordering::SeqCst);

    assert!(should_attempt_stuck_receipt_cleanup());
    assert!(disable_stuck_receipt_cleanup_for_session());
    assert!(!should_attempt_stuck_receipt_cleanup());
    assert!(!disable_stuck_receipt_cleanup_for_session());

    STUCK_RECEIPT_CLEANUP_UNSUPPORTED.store(false, Ordering::SeqCst);
}

#[test]
fn test_error_classification_helpers() {
    let backpressure =
        "Queue is backed up. Please retry later. (HTTP 429): {\"queue_age_seconds\": 7200}";
    let permanent = "Invalid menu items: c10e6bdd-3436-4138-b81f-5d0f18354627";
    let transient = "Admin dashboard server error (HTTP 503)";
    let payment_conflict =
            "Payment exceeds order total (HTTP 422): \"Order total: 13.4, tip: 0, existing completed: 13.4, payment: 6.7\"";

    assert!(is_backpressure_error(backpressure));
    assert!(should_use_direct_order_fallback(backpressure));

    assert!(is_permanent_order_sync_error(permanent));
    assert!(!is_transient_order_sync_error(permanent));

    assert!(!is_permanent_order_sync_error(transient));
    assert!(is_transient_order_sync_error(transient));
    assert!(is_payment_total_conflict_error(payment_conflict));
}

#[test]
fn test_extract_last_queue_failure_snapshot_prioritizes_pending_over_failed() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO sync_queue
             (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
             VALUES ('order', 'ord-failed', 'insert', '{}', 'idem-failed', 'failed', 3, 3, 'validation failed')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue
             (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
             VALUES ('order', 'ord-pending', 'insert', '{}', 'idem-pending', 'pending', 1, 3, 'Admin dashboard server error (HTTP 503)')",
            [],
        )
        .unwrap();

    let snapshot = extract_last_queue_failure_snapshot(&conn).expect("snapshot");
    assert_eq!(snapshot.entity_id, "ord-pending");
    assert_eq!(snapshot.status, "pending");
    assert_eq!(snapshot.classification, "transient");
}

#[test]
fn test_queue_failure_classification_variants() {
    assert_eq!(
        classify_queue_failure(
            "order",
            "Queue is backed up. Please retry later. (HTTP 429)"
        ),
        "backpressure"
    );
    assert_eq!(
        classify_queue_failure("order", "Invalid menu items: stale-item"),
        "permanent"
    );
    assert_eq!(
        classify_queue_failure("order", "Admin dashboard server error (HTTP 503)"),
        "transient"
    );
    assert_eq!(
        classify_queue_failure(
            "shift",
            "Staff already has an unresolved active shift from 2026-03-25",
        ),
        "permanent"
    );
    assert_eq!(
        classify_queue_failure("shift", "Network error while syncing shift"),
        "transient"
    );
    assert_eq!(
        classify_queue_failure("payment", "Some unexpected validation branch"),
        "unknown"
    );
}

#[test]
fn test_should_emit_deduped_warn_respects_fingerprint_and_cooldown() {
    if let Some(state) = SYNC_WARN_LOG_DEDUPE_STATE.get() {
        let mut guard = state.lock().unwrap();
        guard.last_fingerprint = None;
        guard.last_warned_at = None;
    }

    let now = Utc::now();
    assert!(should_emit_deduped_warn("order|a", now));
    assert!(!should_emit_deduped_warn(
        "order|a",
        now + ChronoDuration::seconds(10)
    ));
    assert!(should_emit_deduped_warn(
        "order|b",
        now + ChronoDuration::seconds(20)
    ));
    assert!(should_emit_deduped_warn(
        "order|b",
        now + ChronoDuration::seconds(SYNC_LOG_DEDUPE_COOLDOWN_SECS + 30)
    ));
}

#[test]
fn test_ensure_sync_bootstrap_mode_initializes_empty_db_without_cursor() {
    let db = fresh_test_db();

    let mode = ensure_sync_bootstrap_mode(&db).expect("bootstrap mode");

    assert_eq!(mode, SYNC_BOOTSTRAP_MODE_EMPTY_DB);
    assert_eq!(get_sync_bootstrap_mode(&db), SYNC_BOOTSTRAP_MODE_EMPTY_DB);
}

#[test]
fn test_ensure_sync_bootstrap_mode_keeps_live_for_empty_db_with_existing_cursor() {
    let db = test_db();
    local_setting_set(&db, "sync", "orders_since", "2026-03-27T10:48:42.000Z")
        .expect("seed orders_since cursor");

    let mode = ensure_sync_bootstrap_mode(&db).expect("bootstrap mode");

    assert_eq!(mode, SYNC_BOOTSTRAP_MODE_LIVE);
    assert_eq!(get_sync_bootstrap_mode(&db), SYNC_BOOTSTRAP_MODE_LIVE);
}

#[test]
fn test_ensure_sync_bootstrap_mode_preserves_explicit_rebuild_mode() {
    let db = test_db();
    set_sync_bootstrap_mode(&db, SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD)
        .expect("set explicit bootstrap mode");

    let mode = ensure_sync_bootstrap_mode(&db).expect("bootstrap mode");

    assert_eq!(mode, SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD);
    assert_eq!(
        get_sync_bootstrap_mode(&db),
        SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD
    );
}

#[test]
fn test_finalize_sync_bootstrap_mode_after_remote_catchup_keeps_live_sticky() {
    let db = test_db();
    local_setting_set(&db, "sync", "orders_since", "2026-03-27T10:48:42.000Z")
        .expect("seed orders_since cursor");
    set_sync_bootstrap_mode(&db, SYNC_BOOTSTRAP_MODE_EMPTY_DB).expect("seed bootstrap mode");

    let outcome = RemoteOrderReconcileOutcome {
        reconciled: 0,
        history_complete: true,
        bootstrap_mode: SYNC_BOOTSTRAP_MODE_EMPTY_DB.to_string(),
    };

    finalize_sync_bootstrap_mode_after_remote_catchup(&db, &outcome)
        .expect("finalize bootstrap mode");

    assert_eq!(get_sync_bootstrap_mode(&db), SYNC_BOOTSTRAP_MODE_LIVE);
    assert_eq!(
        ensure_sync_bootstrap_mode(&db).expect("sticky live bootstrap mode"),
        SYNC_BOOTSTRAP_MODE_LIVE
    );
}

#[test]
fn test_get_sync_status_includes_last_queue_failure() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO sync_queue
             (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
             VALUES ('order', 'ord-last-failure', 'insert', '{}', 'idem-last-failure', 'pending', 1, 3, 'Admin dashboard server error (HTTP 503)')",
            [],
        )
        .unwrap();
    drop(conn);

    let sync_state = SyncState::new();
    let status = get_sync_status(&db, &sync_state).expect("status");
    let failure = status
        .get("lastQueueFailure")
        .and_then(Value::as_object)
        .expect("lastQueueFailure object");
    assert_eq!(
        failure.get("entityId").and_then(Value::as_str),
        Some("ord-last-failure")
    );
    assert_eq!(
        failure.get("classification").and_then(Value::as_str),
        Some("transient")
    );
}

#[test]
fn test_get_sync_status_parks_historical_z_report_conflicts_separately() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO sync_queue
             (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
             VALUES ('z_report', 'zr-historical', 'insert', '{}', 'idem-zr-historical', 'failed', 5, 5, ?1)",
            params![park_historical_z_report_conflict_error(
                "Finalized Z-report period bounds cannot be changed without a rebuild flow (HTTP 409)"
            )],
        )
        .unwrap();
    drop(conn);

    let sync_state = SyncState::new();
    let status = get_sync_status(&db, &sync_state).expect("status");
    assert_eq!(status["syncErrors"], 0);
    assert_eq!(status["error"], Value::Null);
    assert_eq!(status["historicalZReportConflicts"], 1);
    assert_eq!(status["lastQueueFailure"], Value::Null);
}

#[test]
fn test_apply_historical_z_report_repair_marks_matching_local_row_applied() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, check_out_time, status, sync_status, created_at, updated_at
             ) VALUES (
                'shift-1', 'staff-1', 'Cashier One', 'branch-1', 'terminal-1', 'cashier',
                '2026-03-24T04:01:27Z', '2026-03-25T04:15:55Z', 'closed', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();

    for id in ["zr-a", "zr-b"] {
        // W4e Step 0: dual-populate (10/0 → 1000/0).
        conn.execute(
                "INSERT INTO z_reports (
                    id, shift_id, branch_id, terminal_id, report_date, generated_at,
                    gross_sales, gross_sales_cents,
                    net_sales, net_sales_cents,
                    total_orders,
                    cash_sales, cash_sales_cents,
                    card_sales, card_sales_cents,
                    refunds_total, refunds_total_cents,
                    voids_total, voids_total_cents,
                    discounts_total, discounts_total_cents,
                    tips_total, tips_total_cents,
                    expenses_total, expenses_total_cents,
                    cash_variance, cash_variance_cents,
                    opening_cash, opening_cash_cents,
                    closing_cash, closing_cash_cents,
                    expected_cash, expected_cash_cents,
                    payments_breakdown_json, report_json, sync_state, sync_last_error, sync_retry_count,
                    created_at, updated_at
                 ) VALUES (
                    ?1, 'shift-1', 'branch-1', 'terminal-1', '2026-03-24', '2026-03-25T04:17:02Z',
                    10, 1000, 10, 1000, 1, 10, 1000, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    '{}', ?2, 'failed', ?3, 5,
                    '2026-03-25T04:17:02Z', '2026-03-25T04:17:02Z'
                 )",
                params![
                    id,
                    serde_json::json!({
                        "periodStart": "2026-03-24T04:01:27.396883800+00:00",
                        "periodEnd": "2026-03-25T04:15:55.044004500+00:00"
                    })
                    .to_string(),
                    park_historical_z_report_conflict_error(
                        "Finalized Z-report period bounds cannot be changed without a rebuild flow (HTTP 409)"
                    ),
                ],
            )
            .unwrap();
        conn.execute(
                "INSERT INTO sync_queue
                 (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
                 VALUES ('z_report', ?1, 'insert', '{}', ?2, 'failed', 5, 5, ?3)",
                params![
                    id,
                    format!("idem-{id}"),
                    park_historical_z_report_conflict_error(
                        "Finalized Z-report period bounds cannot be changed without a rebuild flow (HTTP 409)"
                    ),
                ],
            )
            .unwrap();
    }
    drop(conn);

    let conn = db.conn.lock().unwrap();
    let locals = load_historical_local_z_report_rows(&conn).expect("locals");
    drop(conn);

    let mut remote = HashMap::new();
    remote.insert(
        "2026-03-24".to_string(),
        RemoteHistoricalZReportRow {
            report_id: "server-zr-1".to_string(),
            period_start_at: "2026-03-24T04:01:27.396883800+00:00".to_string(),
            period_end_at: "2026-03-25T04:15:55.044004500+00:00".to_string(),
        },
    );

    let conn = db.conn.lock().unwrap();
    let repaired = apply_historical_z_report_repair(&conn, &locals, &remote).unwrap();
    assert!(repaired >= 2);

    let remaining_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
        .unwrap();
    let applied_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM z_reports WHERE sync_state = 'applied'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queue_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_queue WHERE entity_type = 'z_report'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(remaining_rows, 1);
    assert_eq!(applied_rows, 1);
    assert_eq!(queue_rows, 0);
}

#[test]
fn test_apply_historical_z_report_repair_requeues_one_canonical_local_row_when_server_missing() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, check_out_time, status, sync_status, created_at, updated_at
             ) VALUES (
                'shift-1', 'staff-1', 'Cashier One', 'branch-1', 'terminal-1', 'cashier',
                '2026-03-24T04:01:27Z', '2026-03-25T04:15:55Z', 'closed', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();

    for (id, generated_at) in [
        ("zr-retry-a", "2026-03-25T04:17:02Z"),
        ("zr-retry-b", "2026-03-25T04:17:03Z"),
    ] {
        // W4e Step 0: dual-populate (10/0 → 1000/0) on z_reports money cols.
        conn.execute(
                "INSERT INTO z_reports (
                    id, shift_id, branch_id, terminal_id, report_date, generated_at,
                    gross_sales, gross_sales_cents,
                    net_sales, net_sales_cents,
                    total_orders,
                    cash_sales, cash_sales_cents,
                    card_sales, card_sales_cents,
                    refunds_total, refunds_total_cents,
                    voids_total, voids_total_cents,
                    discounts_total, discounts_total_cents,
                    tips_total, tips_total_cents,
                    expenses_total, expenses_total_cents,
                    cash_variance, cash_variance_cents,
                    opening_cash, opening_cash_cents,
                    closing_cash, closing_cash_cents,
                    expected_cash, expected_cash_cents,
                    payments_breakdown_json, report_json, sync_state, sync_last_error, sync_retry_count,
                    created_at, updated_at
                 ) VALUES (
                    ?1, 'shift-1', 'branch-1', 'terminal-1', '2026-03-24', ?2,
                    10, 1000, 10, 1000, 1, 10, 1000, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    '{}', ?3, 'failed', 'Admin dashboard server error (HTTP 500)', 5,
                    ?2, ?2
                 )",
                params![
                    id,
                    generated_at,
                    serde_json::json!({
                        "periodStart": "2026-03-24T04:01:27.396883800+00:00",
                        "periodEnd": "2026-03-25T04:15:55.044004500+00:00"
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        conn.execute(
                "INSERT INTO sync_queue
                 (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
                 VALUES ('z_report', ?1, 'insert', '{}', ?2, 'failed', 5, 5, 'Admin dashboard server error (HTTP 500)')",
                params![id, format!("idem-{id}")],
            )
            .unwrap();
    }
    drop(conn);

    let conn = db.conn.lock().unwrap();
    let locals = load_historical_local_z_report_rows(&conn).expect("locals");
    drop(conn);

    let remote = HashMap::new();
    let conn = db.conn.lock().unwrap();
    let repaired = apply_historical_z_report_repair(&conn, &locals, &remote).unwrap();
    assert!(repaired >= 2);

    let remaining_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
        .unwrap();
    let pending_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM z_reports WHERE sync_state = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    // Wave 5 Session 7 PR 0: canonical z-report queue rows live on
    // `parity_sync_queue` (`ensure_canonical_local_z_report_queue_row`
    // writes there). Any seeded legacy row is drained by the producer's
    // transitional `DELETE FROM sync_queue` — so 0 legacy rows remain
    // and 1 parity row should exist for the single deduplicated
    // z_report the repair keeps.
    let queue_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'z_reports' AND status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(remaining_rows, 1);
    assert_eq!(pending_rows, 1);
    assert_eq!(queue_rows, 1);
}

#[test]
fn test_cleanup_restores_revived_synced_order_update_rows() {
    let db = test_db();
    insert_minimal_order(&db, "ord-history", "pending");
    let queue_id = insert_order_update_queue_row(
        &db,
        "ord-history",
        "failed",
        Some("confirmed"),
        Some("2026-03-19T00:53:28Z"),
        Some("Permanent status update failure: Invalid status transition"),
    );

    let cleaned = cleanup_order_update_queue_rows_for_order(&db, Some("ord-history"))
        .expect("cleanup should succeed");
    assert_eq!(cleaned, 1);

    let conn = db.conn.lock().unwrap();
    let (status, synced_at, last_error): (String, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT status, synced_at, last_error FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "synced");
    assert!(synced_at.is_some());
    assert_eq!(last_error, None);
}

#[test]
fn test_cleanup_resolves_confirmed_row_when_local_order_is_delivered() {
    let db = test_db();
    insert_minimal_order(&db, "ord-delivered", "pending");
    update_order_status(&db, "ord-delivered", "delivered", "pending");
    let queue_id = insert_order_update_queue_row(
        &db,
        "ord-delivered",
        "failed",
        Some("confirmed"),
        None,
        Some("Permanent status update failure: Invalid status transition"),
    );

    let cleaned = cleanup_order_update_queue_rows_for_order(&db, Some("ord-delivered"))
        .expect("cleanup should succeed");
    assert_eq!(cleaned, 1);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "synced");
}

#[test]
fn test_cleanup_resolves_ready_row_when_local_order_is_completed() {
    let db = test_db();
    insert_minimal_order(&db, "ord-completed", "pending");
    update_order_status(&db, "ord-completed", "completed", "pending");
    let queue_id = insert_order_update_queue_row(
        &db,
        "ord-completed",
        "failed",
        Some("ready"),
        None,
        Some("Permanent status update failure: Invalid status transition"),
    );

    let cleaned = cleanup_order_update_queue_rows_for_order(&db, Some("ord-completed"))
        .expect("cleanup should succeed");
    assert_eq!(cleaned, 1);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "synced");
}

#[test]
fn test_cleanup_keeps_latest_invalid_cancelled_row_failed() {
    let db = test_db();
    insert_minimal_order(&db, "ord-invalid", "pending");
    update_order_status(&db, "ord-invalid", "cancelled", "pending");
    let queue_id = insert_order_update_queue_row(
        &db,
        "ord-invalid",
        "failed",
        Some("cancelled"),
        None,
        Some("Permanent status update failure: Invalid status transition"),
    );

    let cleaned = cleanup_order_update_queue_rows_for_order(&db, Some("ord-invalid"))
        .expect("cleanup should succeed");
    assert_eq!(cleaned, 0);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
}

#[test]
fn cleanup_preserves_untyped_manual_lines_with_a_copied_status() {
    let db = test_db();
    insert_minimal_order(&db, "ord-edit", "pending");
    update_order_status(&db, "ord-edit", "completed", "pending");
    let queue =
        insert_order_update_queue_row(&db, "ord-edit", "failed", None, None, Some("HTTP 500"));
    let edit=json!({"orderId":"ord-edit","status":"pending","items":[{"name":"Manual item","quantity":2}]}).to_string();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE sync_queue SET payload=?1 WHERE id=?2",
            params![edit, queue],
        )
        .unwrap();
    assert_eq!(
        cleanup_order_update_queue_rows_for_order(&db, Some("ord-edit")).unwrap(),
        0
    );
}

#[test]
fn test_cleanup_keeps_missing_status_payload_rows_unless_synced_at_exists() {
    let db = test_db();
    insert_minimal_order(&db, "ord-generic", "pending");
    update_order_status(&db, "ord-generic", "completed", "pending");
    let queue_id =
        insert_order_update_queue_row(&db, "ord-generic", "failed", None, None, Some("failure"));

    let cleaned = cleanup_order_update_queue_rows_for_order(&db, Some("ord-generic"))
        .expect("cleanup should succeed");
    assert_eq!(cleaned, 0);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
}

#[test]
fn test_sync_status_snapshot_ignores_obsolete_order_update_failure() {
    let db = test_db();
    insert_minimal_order(&db, "ord-obsolete", "pending");
    update_order_status(&db, "ord-obsolete", "delivered", "pending");
    insert_order_update_queue_row(
        &db,
        "ord-obsolete",
        "failed",
        Some("confirmed"),
        None,
        Some("Permanent status update failure: Invalid status transition"),
    );
    insert_queue_failure_row(
        &db,
        "ord-current",
        "pending",
        "Admin dashboard server error (HTTP 503)",
        None,
    );

    let sync_state = SyncState::new();
    let status = get_sync_status(&db, &sync_state).expect("status");
    let failure = status
        .get("lastQueueFailure")
        .and_then(Value::as_object)
        .expect("lastQueueFailure object");
    assert_eq!(
        failure.get("entityId").and_then(Value::as_str),
        Some("ord-current")
    );
}

#[test]
fn test_mark_batch_failed_backpressure_defers_without_retry_increment() {
    let db = test_db();
    let queue_id = insert_order_sync_queue_row(&db, "ord-backpressure", 3);
    let item = load_sync_item(&db, queue_id);
    let item_ref = [&item];

    let backpressure =
        "Queue is backed up. Please retry later. (HTTP 429): {\"retry_after_seconds\":5}";
    let outcome = mark_batch_failed(&db, &item_ref, backpressure).unwrap();
    assert!(outcome.backpressure_deferred);

    let conn = db.conn.lock().unwrap();
    let (status, retry_count, next_retry_at): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, retry_count, next_retry_at FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(retry_count, 0);
    assert!(next_retry_at.is_some());
}

fn legacy_lock_retry_fixture(adjustment: bool) -> (DbState, i64, String) {
    let db = test_db();
    insert_minimal_order(&db, "lock-order", "synced");
    let conn = db.conn.lock().unwrap();
    conn.execute("UPDATE orders SET supabase_id='10000000-0000-4000-8000-000000000001' WHERE id='lock-order'", []).unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,sync_status,sync_state,remote_payment_id,sync_retry_count,created_at,updated_at)
          VALUES('lock-payment','lock-order','cash',6,600,'completed','pending',?1,'10000000-0000-4000-8000-000000000002',4,datetime('now'),datetime('now'))",
          [if adjustment { "applied" } else { "pending" }]).unwrap();
    let (kind, id, payload) = if adjustment {
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,sync_state,sync_retry_count,created_at,updated_at)
              VALUES('lock-adjustment','lock-payment','lock-order','refund',2,200,'Test','pending',4,datetime('now'),datetime('now'))", []).unwrap();
        (
            "payment_adjustment",
            "lock-adjustment",
            serde_json::json!({"paymentId":"lock-payment","orderId":"lock-order","adjustmentType":"refund","amount":2,"currency":"CHF"}),
        )
    } else {
        (
            "payment",
            "lock-payment",
            serde_json::json!({"paymentId":"lock-payment","orderId":"lock-order","method":"cash","amount":6,"amount_cents":600,"currency":"CHF"}),
        )
    };
    let payload = payload.to_string();
    conn.execute("INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key,status,retry_count,max_retries,retry_delay_ms)
          VALUES(?1,?2,'insert',?3,'original-lock-key','pending',4,5,5000)", params![kind,id,payload]).unwrap();
    let queue_id = conn.last_insert_rowid();
    drop(conn);
    (db, queue_id, payload)
}

#[tokio::test(flavor = "current_thread")]
async fn payment_replay_conflict_preserves_last_attempt_and_honours_retry_after() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "term-replay-retry")]);
    for dated_header in [false, true] {
        let (db, queue_id, payload) = legacy_lock_retry_fixture(false);
        let item = claim_pending_sync_items(&db.conn.lock().unwrap(), 1)
            .unwrap()
            .remove(0);
        let before = Utc::now();
        let header = if dated_header {
            (before + ChronoDuration::seconds(602))
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
        } else {
            "601".to_string()
        };
        let (url, server) = spawn_status_json_server_with_retry_after(
            503,
            r#"{"success":false,"code":"PAYMENT_REPLAY_CONFLICT","retryable":true}"#,
            Some(header),
        );
        assert_eq!(
            sync_payment_items(&url, "test-key", "term-replay-retry", &db, &[&item]).await,
            0
        );
        server.join().unwrap();
        let after = load_sync_item(&db, queue_id);
        assert_eq!(after.6, after.7 - 1);
        assert_eq!(after.4, payload);
        assert_eq!(after.5, "original-lock-key");
        let next = chrono::DateTime::parse_from_rfc3339(after.8.as_deref().unwrap()).unwrap();
        assert!(next.with_timezone(&Utc) >= before + ChronoDuration::seconds(600));
        let conn = db.conn.lock().unwrap();
        let mirror: (String, i64, String) = conn.query_row(
                "SELECT sync_state,sync_retry_count,sync_next_retry_at FROM order_payments WHERE id='lock-payment'", [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(mirror, ("pending".to_string(), 4, after.8.unwrap()));
        assert!(claim_pending_sync_items(&conn, 1).unwrap().is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn financial_retryable_insert_race_preserves_last_attempt_and_honours_retry_after() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "term-financial-race")]);
    let (db, queue_id, _) = legacy_lock_retry_fixture(false);
    db.conn.lock().unwrap().execute(
            "UPDATE sync_queue SET entity_type='driver_earning',entity_id='race-earning',payload=?2 WHERE id=?1", params![queue_id, r#"{"amount":6}"#]).unwrap();
    for _ in 0..3 {
        let item = claim_pending_sync_items(&db.conn.lock().unwrap(), 1)
            .unwrap()
            .remove(0);
        let before = Utc::now();
        let (url, server) = spawn_status_json_server_with_retry_after(
            200,
            r#"{"success":false,"results":[{"idempotency_key":"original-lock-key","success":false,"status":"error","retryable":true,"retry_after_seconds":30,"message":"Insert race"}]}"#,
            Some("601".to_string()),
        );
        let outcome = sync_financial_batch(
            &url,
            "test-key",
            "term-financial-race",
            "branch-1",
            &db,
            &[&item],
        )
        .await
        .unwrap();
        server.join().unwrap();
        assert_eq!(outcome.synced, 0);
        assert!(!outcome.had_non_backpressure_failure);
        let after = load_sync_item(&db, queue_id);
        assert_eq!(after.6, after.7 - 1);
        assert_eq!((after.4, after.5), (item.4, item.5));
        let next = chrono::DateTime::parse_from_rfc3339(after.8.as_deref().unwrap()).unwrap();
        assert!(next.with_timezone(&Utc) >= before + ChronoDuration::seconds(601));
        let conn = db.conn.lock().unwrap();
        assert!(claim_pending_sync_items(&conn, 1).unwrap().is_empty());
        conn.execute(
            "UPDATE sync_queue SET next_retry_at=NULL WHERE id=?1",
            [queue_id],
        )
        .unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_remote_lock_retries_preserve_originals_at_budget_ceiling_then_apply() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-lock-retry")]);
    for adjustment in [false, true] {
        let (db, queue_id, payload) = legacy_lock_retry_fixture(adjustment);
        let table = if adjustment {
            "payment_adjustments"
        } else {
            "order_payments"
        };
        for _ in 0..8 {
            let item = claim_pending_sync_items(&db.conn.lock().unwrap(), 1)
                .unwrap()
                .remove(0);
            let (url, server) = spawn_status_json_server(
                503,
                r#"{"success":false,"code":"REMOTE_HANDOVER_RETRY","error":"The shift is being updated"}"#,
            );
            let synced = if adjustment {
                sync_adjustment_items(
                    &url,
                    "test-key",
                    "term-lock-retry",
                    "branch-1",
                    &db,
                    &[&item],
                )
                .await
            } else {
                sync_payment_items(&url, "test-key", "term-lock-retry", &db, &[&item]).await
            };
            server.join().unwrap();
            assert_eq!(synced, 0);
            let after = load_sync_item(&db, queue_id);
            assert_eq!(
                (after.4.as_str(), after.5.as_str(), after.6),
                (payload.as_str(), "original-lock-key", 4)
            );
            assert!((DEFAULT_RETRY_DELAY_MS..=MAX_RETRY_DELAY_MS).contains(&after.9));
            let retry = after.8.expect("scheduled backoff");
            assert!(chrono::DateTime::parse_from_rfc3339(&retry).unwrap() > Utc::now());
            assert!(claim_pending_sync_items(&db.conn.lock().unwrap(), 1)
                .unwrap()
                .is_empty());
            let conn = db.conn.lock().unwrap();
            let state: (String, i64, i64) = conn
                .query_row(
                    &format!(
                        "SELECT sync_state,sync_retry_count,amount_cents FROM {table} WHERE id=?1"
                    ),
                    [&item.2],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                state,
                ("pending".to_string(), 4, if adjustment { 200 } else { 600 })
            );
            conn.execute(
                "UPDATE sync_queue SET next_retry_at=NULL WHERE id=?1",
                [queue_id],
            )
            .unwrap();
        }
        let mut claimed = claim_pending_sync_items(&db.conn.lock().unwrap(), 1).unwrap();
        assert_eq!(claimed.len(), 1);
        let item = claimed.remove(0);
        let (url, server) = spawn_single_json_response_server(
            r#"{"success":true,"payment_id":"10000000-0000-4000-8000-000000000002"}"#.to_string(),
            |request| {
                assert!(request.contains("original-lock-key"));
            },
        );
        let synced = if adjustment {
            sync_adjustment_items(
                &url,
                "test-key",
                "term-lock-retry",
                "branch-1",
                &db,
                &[&item],
            )
            .await
        } else {
            sync_payment_items(&url, "test-key", "term-lock-retry", &db, &[&item]).await
        };
        server.join().unwrap();
        assert_eq!(synced, 1);
        let conn = db.conn.lock().unwrap();
        let state: String = conn
            .query_row(
                &format!("SELECT sync_state FROM {table} WHERE id=?1"),
                [&item.2],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "applied");
        let status: String = conn
            .query_row(
                "SELECT status FROM sync_queue WHERE id=?1",
                [queue_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "synced");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_remote_lock_retry_never_reclassifies_genuine_409() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "term-lock-refusal")]);
    for adjustment in [false, true] {
        let (db, queue_id, payload) = legacy_lock_retry_fixture(adjustment);
        let item = claim_pending_sync_items(&db.conn.lock().unwrap(), 1)
            .unwrap()
            .remove(0);
        let (url, server) = spawn_status_json_server(
            409,
            r#"{"success":false,"code":"REMOTE_HANDOVER_SNAPSHOT_FROZEN","error":"Custody refused"}"#,
        );
        let synced = if adjustment {
            sync_adjustment_items(
                &url,
                "test-key",
                "term-lock-refusal",
                "branch-1",
                &db,
                &[&item],
            )
            .await
        } else {
            sync_payment_items(&url, "test-key", "term-lock-refusal", &db, &[&item]).await
        };
        server.join().unwrap();
        assert_eq!(synced, 0);
        let after = load_sync_item(&db, queue_id);
        assert_eq!(after.6, 5);
        assert_eq!(after.4, payload);
        let conn = db.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM sync_queue WHERE id=?1",
                [queue_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "failed");
    }
}

#[test]
fn legacy_remote_lock_retry_requires_typed_status_and_code() {
    let (db, queue_id, _) = legacy_lock_retry_fixture(false);
    let item = load_sync_item(&db, queue_id);
    for error in [
        api::AdminFetchError::statusless("REMOTE_HANDOVER_RETRY HTTP 503"),
        api::AdminFetchError::from_http_response_for_test(
            503,
            r#"{"code":"PAYMENT_REPLAY_CONFLICT","retryable":false}"#,
        ),
        api::AdminFetchError::from_http_response_for_test(
            503,
            r#"{"code":"PAYMENT_REPLAY_CONFLICT"}"#,
        ),
        api::AdminFetchError::from_http_response_for_test(
            409,
            r#"{"code":"PAYMENT_REPLAY_CONFLICT","retryable":true}"#,
        ),
        api::AdminFetchError::from_http_response_for_test(
            503,
            r#"{"error":"REMOTE_HANDOVER_RETRY"}"#,
        ),
        api::AdminFetchError::from_http_response_for_test(503, r#"{"code":"OTHER_FAILURE"}"#),
        api::AdminFetchError::from_http_response_for_test(
            409,
            r#"{"code":"REMOTE_HANDOVER_RETRY"}"#,
        ),
    ] {
        assert!(!defer_remote_handover_payment_retry(&db, &item, &error).unwrap());
        assert_eq!(load_sync_item(&db, queue_id), item);
    }
}

#[test]
fn test_mark_batch_failed_marks_active_shift_conflict_as_permanent() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-conflict', 'cashier-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries
             ) VALUES (
                 'shift', 'shift-conflict', 'insert', '{}', 'shift-conflict:open',
                 'pending', 0, 5
             )",
        [],
    )
    .unwrap();
    let queue_id = conn.last_insert_rowid();
    drop(conn);

    let item = load_sync_item(&db, queue_id);
    let item_ref = [&item];
    let error =
            "Staff already has an unresolved active shift from 2026-03-25 (5690cbe0-a1d5-425f-b3c1-513c2451515c). Close or repair it before opening a new shift.";

    let outcome = mark_batch_failed(&db, &item_ref, error).unwrap();
    assert!(!outcome.backpressure_deferred);

    let conn = db.conn.lock().unwrap();
    let (status, retry_count, next_retry_at, last_error): (
        String,
        i64,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT status, retry_count, next_retry_at, last_error
                 FROM sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();

    assert_eq!(status, "failed");
    assert_eq!(retry_count, 1);
    assert_eq!(next_retry_at, None);
    assert_eq!(last_error.as_deref(), Some(error));
}

#[test]
fn test_mark_failed_shift_items_updates_in_progress_conflict_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-deadlock-regression', 'cashier-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries
             ) VALUES (
                 'shift', 'shift-deadlock-regression', 'insert', '{}', 'shift-deadlock-regression:open',
                 'in_progress', 0, 5
             )",
            [],
        )
        .unwrap();
    let queue_id = conn.last_insert_rowid();
    drop(conn);

    let item = load_sync_item(&db, queue_id);
    let item_ref = [&item];
    let error =
            "Staff already has an unresolved active shift from 2026-03-25 (5690cbe0-a1d5-425f-b3c1-513c2451515c). Close or repair it before opening a new shift.";

    let had_non_backpressure = mark_failed_shift_items(
        &db,
        &item_ref,
        &[("shift-deadlock-regression".to_string(), error.to_string())],
    )
    .unwrap();

    assert!(had_non_backpressure);

    let conn = db.conn.lock().unwrap();
    let (status, retry_count, next_retry_at, last_error): (
        String,
        i64,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT status, retry_count, next_retry_at, last_error
                 FROM sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();

    assert_eq!(status, "failed");
    assert_eq!(retry_count, 1);
    assert_eq!(next_retry_at, None);
    assert_eq!(last_error.as_deref(), Some(error));
}

#[test]
fn test_mark_order_batch_failures_uses_permanent_fallback_over_backpressure() {
    let db = test_db();
    let queue_id = insert_order_sync_queue_row(&db, "ord-permanent", 3);

    for attempt in 1..=3 {
        let item = load_sync_item(&db, queue_id);
        let item_refs = vec![&item];
        let mut fallback_outcome = DirectOrderFallbackOutcome::default();
        fallback_outcome.record_permanent_failure(
            queue_id,
            "Permanent direct fallback failure: Invalid menu items: stale-item".to_string(),
        );

        let had_non_backpressure = mark_order_batch_failures(
            &db,
            &item_refs,
            "Queue is backed up. Please retry later. (HTTP 429)",
            &fallback_outcome,
        )
        .unwrap();
        assert!(had_non_backpressure);

        let conn = db.conn.lock().unwrap();
        let (status, retry_count): (String, i64) = conn
            .query_row(
                "SELECT status, retry_count FROM sync_queue WHERE id = ?1",
                params![queue_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(retry_count, attempt as i64);
        if attempt < 3 {
            assert_eq!(status, "pending");
        } else {
            assert_eq!(status, "failed");
        }
    }
}

fn seed_vat_order(conn: &Connection, id: &str, remote: &str) {
    // The create ACK stamped the local `updated_at` after the server's.
    conn.execute(
        "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents,
                subtotal, tax_amount, tax_amount_cents, status, order_type, payment_status,
                sync_status, created_at, updated_at)
             VALUES (?1, ?2, '[]', 13.0, 1300, 13.0, 2.52, 252, 'completed', 'pickup',
                'pending', 'synced', '2026-10-07T08:00:00Z', '2099-01-01T00:00:00Z')",
        params![id, remote],
    )
    .unwrap();
}

fn remote_vat_row(remote: &str, total_cents: i64) -> Value {
    serde_json::json!({
        "id": remote, "status": "completed", "payment_status": "pending",
        "created_at": "2026-10-07T08:00:00Z",
        "order_type": "pickup", "total_amount": total_cents as f64 / 100.0,
        "total_amount_cents": total_cents, "subtotal": 13.0,
        "tax_amount": 2.51, "tax_amount_cents": 251,
        "updated_at": "2026-10-07T08:00:01Z"
    })
}

fn vat_cents(conn: &Connection, id: &str) -> i64 {
    conn.query_row(
        "SELECT tax_amount_cents FROM orders WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn pull_adopts_the_server_vat_when_the_order_s_own_row_reads_stale() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_vat_order(&conn, "pull-vat", "remote-pull-vat");
    assert_eq!(
        apply_remote_orders_page(&conn, vec![remote_vat_row("remote-pull-vat", 1300)]).error,
        None
    );
    assert_eq!(
        vat_cents(&conn, "pull-vat"),
        251,
        "nothing queued: the server's VAT"
    );
    let (status, updated_at): (String, String) = conn
        .query_row(
            "SELECT status, updated_at FROM orders WHERE id = 'pull-vat'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (status.as_str(), updated_at.as_str()),
        ("completed", "2099-01-01T00:00:00Z"),
        "only the VAT is taken from a stale row"
    );

    // Other money: the stale row answers for another version.
    seed_vat_order(&conn, "pull-vat-other", "remote-pull-vat-other");
    apply_remote_orders_page(&conn, vec![remote_vat_row("remote-pull-vat-other", 1400)]);
    assert_eq!(vat_cents(&conn, "pull-vat-other"), 252);

    // A queued local change: the pull leaves the order alone.
    seed_vat_order(&conn, "pull-vat-queued", "remote-pull-vat-queued");
    crate::sync_queue::enqueue_payload_item(
        &conn,
        "orders",
        "pull-vat-queued",
        "UPDATE",
        &serde_json::json!({"orderId": "pull-vat-queued", "status": "completed"}),
        Some(0),
        Some("orders"),
        Some("server-wins"),
        Some(1),
    )
    .unwrap();
    apply_remote_orders_page(&conn, vec![remote_vat_row("remote-pull-vat-queued", 1300)]);
    assert_eq!(vat_cents(&conn, "pull-vat-queued"), 252);
}

#[test]
fn snapshot_older_than_the_local_row_still_brings_the_server_vat() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_vat_order(&conn, "snapshot-vat", "remote-snapshot-vat");
    let changed = sync_remote_order_snapshot_into_local(
        &conn,
        "snapshot-vat",
        &remote_vat_row("remote-snapshot-vat", 1300),
        "2026-10-07T08:05:00Z",
    )
    .unwrap();
    assert_eq!(changed, 0, "the stale snapshot is otherwise skipped");
    assert_eq!(vat_cents(&conn, "snapshot-vat"), 251);
    // A fresh snapshot adopts its VAT with the rest of the order.
    conn.execute(
            "UPDATE orders SET tax_amount = 2.52, tax_amount_cents = 252, updated_at = '2026-10-07T07:00:00Z'
             WHERE id = 'snapshot-vat'",
            [],
        )
        .unwrap();
    sync_remote_order_snapshot_into_local(
        &conn,
        "snapshot-vat",
        &remote_vat_row("remote-snapshot-vat", 1300),
        "2026-10-07T08:05:00Z",
    )
    .unwrap();
    assert_eq!(vat_cents(&conn, "snapshot-vat"), 251);
}

#[test]
fn direct_fallback_create_adopts_the_server_vat() {
    let db = test_db();
    let queue_id = {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, tax_amount,
                    tax_amount_cents, status, sync_status, created_at, updated_at)
                 VALUES ('ord-direct-vat', '[]', 13.0, 1300, 2.52, 252, 'pending', 'pending',
                    datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        conn.execute(
                "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, retry_delay_ms)
                 VALUES ('order', 'ord-direct-vat', 'insert', '{}', 'order:ord-direct-vat', 'in_progress', 1000)",
                [],
            )
            .unwrap();
        conn.last_insert_rowid()
    };
    let created = serde_json::json!({"success": true, "data": {
        "id": "remote-direct-vat", "total_amount": 13.0, "tax_amount": 2.51, "tax_amount_cents": 251
    }});
    mark_order_synced_via_direct_fallback(
        &db,
        queue_id,
        "ord-direct-vat",
        "remote-direct-vat",
        Some(&created),
    )
    .unwrap();
    let conn = db.conn.lock().unwrap();
    assert_eq!(vat_cents(&conn, "ord-direct-vat"), 251);
}

#[test]
#[serial_test::serial]
fn order_json_shows_the_printed_vat_never_the_stored_vat() {
    crate::fiscal::active_cache::reset_for_tests();
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "terminal", "branch_id", "branch-printed").unwrap();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, tip_amount,
                    tip_amount_cents, tax_amount, tax_amount_cents, status, order_type,
                    sync_status, branch_id, created_at, updated_at)
                 VALUES ('printed-vat', '[]', 14.0, 1400, 1.0, 100, 2.52, 252, 'completed',
                    'pickup', 'pending', 'branch-printed', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    }
    let shown = |db: &DbState| {
        let single = get_order_by_id(db, "printed-vat").unwrap()["printedVatAmount"].clone();
        let listed = get_all_orders(db)
            .unwrap()
            .into_iter()
            .find(|order| order["id"] == "printed-vat")
            .unwrap()["printedVatAmount"]
            .clone();
        assert_eq!(single, listed);
        single
    };
    let set_rate = |db: &DbState, rate: Option<&str>| {
        let conn = db.conn.lock().unwrap();
        match rate {
            Some(rate) => db::set_setting(&conn, "tax", "default_tax_rate", rate).unwrap(),
            None => {
                db::delete_setting(&conn, "tax", "default_tax_rate").unwrap();
            }
        }
    };
    // No owner rate (a live shop) and the shop's 0: nothing shown.
    assert_eq!(shown(&db), Value::Null);
    set_rate(&db, Some("0"));
    assert_eq!(shown(&db), Value::Null);
    // A positive legacy owner rate enables printing the stored VAT.
    set_rate(&db, Some("24"));
    assert_eq!(shown(&db), serde_json::json!(2.52));
    // A connected fiscal plugin: the order's own computed VAT.
    set_rate(&db, Some("13"));
    crate::fiscal::active_cache::update_with_status(
        "branch-printed",
        true,
        Some("fiscalization_gr".into()),
        Some("active".into()),
    );
    assert_eq!(shown(&db), serde_json::json!(2.52));
    crate::fiscal::active_cache::reset_for_tests();
    // Without a plugin, the legacy 13% setting still prints the same
    // stored VAT, never 13% of the total (the retired 1.50 quote).
    assert_eq!(shown(&db), serde_json::json!(2.52));
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "tax", "vat_print_on_receipt", "false").unwrap();
    }
    assert_eq!(shown(&db), Value::Null, "the switch overrides the old rate");
    set_rate(&db, Some("0"));
    {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "tax", "vat_print_on_receipt", "true").unwrap();
    }
    assert_eq!(
        shown(&db),
        serde_json::json!(2.52),
        "the switch prints the stored VAT"
    );
}

#[test]
fn test_mark_order_synced_via_direct_fallback_updates_order_and_promotes_payments() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (42.0 → 4200).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-direct', '[]', 42.0, 4200, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-direct', 'ord-direct', 'card', 42.0, 4200, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment', 'pay-direct', 'insert', '{}', 'payment:ord-direct', 'deferred')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, retry_delay_ms)
             VALUES ('order', 'ord-direct', 'insert', '{}', 'order:ord-direct', 'in_progress', 1000)",
            [],
        )
        .unwrap();
    let queue_id = conn.last_insert_rowid();
    drop(conn);

    mark_order_synced_via_direct_fallback(&db, queue_id, "ord-direct", "remote-123", None).unwrap();

    let conn = db.conn.lock().unwrap();
    let (queue_status, order_status, supabase_id): (String, String, String) = conn
        .query_row(
            "SELECT
                    (SELECT status FROM sync_queue WHERE id = ?1),
                    (SELECT sync_status FROM orders WHERE id = 'ord-direct'),
                    (SELECT COALESCE(supabase_id, '') FROM orders WHERE id = 'ord-direct')",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(queue_status, "synced");
    assert_eq!(order_status, "synced");
    assert_eq!(supabase_id, "remote-123");

    let payment_state: String = conn
        .query_row(
            "SELECT sync_state FROM order_payments WHERE id = 'pay-direct'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let payment_queue_status: String = conn
            .query_row(
                "SELECT status FROM sync_queue WHERE entity_type = 'payment' AND entity_id = 'pay-direct'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(payment_state, "pending");
    assert_eq!(payment_queue_status, "pending");
}

#[test]
fn precreate_legacy_direct_fallback_stores_committed_version_and_binds_header() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        crate::sync_queue::create_tables(&conn).unwrap();
        conn.execute("INSERT INTO orders(id,organization_id,items,total_amount,total_amount_cents,status,version,created_at,updated_at)
                VALUES('legacy-precreate','org-precreate','[]',14.5,1450,'pending',9,datetime('now'),datetime('now'))",[]).unwrap();
        conn.execute("INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key,status)
                VALUES('order','legacy-precreate','insert','{}','legacy-precreate-key','in_progress')",[]).unwrap();
        let queue_id = conn.last_insert_rowid();
        conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,module_type,conflict_strategy,version,status)
                VALUES('legacy-precreate-edit','orders','legacy-precreate','UPDATE',?1,'org-precreate',datetime('now'),'orders','manual',1,'pending')",
                [serde_json::json!({"orderId":"legacy-precreate","client_event_id":"legacy-precreate-event","expected_version":1,"status":"pending","customer_name":"Corrected"}).to_string()]).unwrap();
        drop(conn);
        mark_order_synced_via_direct_fallback(
            &db,
            queue_id,
            "legacy-precreate",
            "remote-precreate",
            Some(&serde_json::json!({"data":{"id":"remote-precreate","version":6}})),
        )
        .unwrap();
    }
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT version,remote_version FROM orders WHERE id='legacy-precreate'",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        )
        .unwrap(),
        (9, 6)
    );
    let payload: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id='legacy-precreate-edit'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["expected_version"], 6);
    assert_eq!(payload["client_event_id"], "legacy-precreate-event");
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='bind_order_create_base'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn test_sync_order_batch_via_direct_api_creates_orphaned_update_rows_before_patch() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-sync-test")]);
    let db = test_db();
    let fallback_branch_id = Uuid::new_v4().to_string();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (12.0 → 1200).
    conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, subtotal, subtotal_cents, status, payment_status, order_type,
                 sync_status, branch_id, created_at, updated_at
             ) VALUES (
                 'ord-orphan-update',
                 ?1,
                 12.0, 1200, 12.0, 1200,
                 'completed',
                 'paid',
                 'pickup',
                 'pending', ?2,
                 '2026-06-12 16:22:33',
                 datetime('now')
             )",
            params![r#"[{"name":"Coffee","quantity":1,"price":12.0}]"#, fallback_branch_id],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-orphan-update',
                 'ord-orphan-update',
                 'cash',
                 12.0, 1200,
                 'completed',
                 'pending',
                 'waiting_parent',
                 datetime('now'),
                 datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES (
                 'payment', 'pay-orphan-update', 'insert', '{}', 'payment:ord-orphan-update', 'deferred'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let queue_id = insert_order_update_queue_row(
        &db,
        "ord-orphan-update",
        "pending",
        Some("completed"),
        None,
        None,
    );
    let item = load_sync_item(&db, queue_id);
    let items = vec![&item];

    let (mock_url, server_handle) = spawn_timed_single_json_response_server(
        "{\"data\":{\"id\":\"remote-orphan-update\"}}".to_string(),
        move |request| {
            assert!(request.starts_with("POST /api/pos/orders HTTP/1.1"));
            assert!(request.contains("\"client_order_id\":\"ord-orphan-update\""));
            assert!(request.contains(r#""created_at":"2026-06-12T16:22:33.000Z""#));
            assert!(request.contains("\"status\":\"completed\""));
            assert!(request.contains("\"payment_method\":\"cash\""));
            assert!(request.contains("\"items\""));
        },
    );

    let outcome = tauri::async_runtime::block_on(sync_order_batch_via_direct_api(
        &db,
        &mock_url,
        "test-api-key",
        &fallback_branch_id,
        &items,
    ))
    .unwrap();
    server_handle.join().expect("join mock server");

    assert!(outcome.synced_queue_ids.contains(&queue_id));

    let conn = db.conn.lock().unwrap();
    let (order_supabase_id, order_sync_status, order_queue_status): (String, String, String) = conn
        .query_row(
            "SELECT
                    COALESCE((SELECT supabase_id FROM orders WHERE id = 'ord-orphan-update'), ''),
                    (SELECT sync_status FROM orders WHERE id = 'ord-orphan-update'),
                    (SELECT status FROM sync_queue WHERE id = ?1)",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let (payment_sync_state, payment_queue_status): (String, String) = conn
            .query_row(
                "SELECT
                    (SELECT sync_state FROM order_payments WHERE id = 'pay-orphan-update'),
                    (SELECT status FROM sync_queue WHERE entity_type = 'payment' AND entity_id = 'pay-orphan-update')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

    assert_eq!(order_supabase_id, "remote-orphan-update");
    assert_eq!(order_sync_status, "synced");
    assert_eq!(order_queue_status, "synced");
    assert_eq!(payment_sync_state, "pending");
    assert_eq!(payment_queue_status, "pending");
}

#[test]
fn test_build_normalized_order_operation_includes_cancellation_reason() {
    let db = test_db();
    let fallback_branch_id = Uuid::new_v4().to_string();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                 status, payment_status, order_type, cancellation_reason, sync_status,
                 created_at, updated_at
             ) VALUES (
                 'ord-cancel-before-remote',
                 ?1,
                 4.2, 420, 4.2, 420,
                 'cancelled',
                 'paid',
                 'pickup',
                 'deleted',
                 'pending',
                 datetime('now'),
                 datetime('now')
             )",
        params![r#"[{"name":"Hawaiian","quantity":1,"price":4.2}]"#],
    )
    .unwrap();
    drop(conn);

    let normalized = build_normalized_order_operation(
        &db,
        "ord-cancel-before-remote",
        "insert",
        &serde_json::json!({}),
        &fallback_branch_id,
    )
    .unwrap();
    assert_eq!(
        normalized.pointer("/data/status").and_then(Value::as_str),
        Some("cancelled")
    );
    assert_eq!(
        normalized
            .pointer("/data/cancellation_reason")
            .and_then(Value::as_str),
        Some("deleted")
    );
}

#[test]
fn test_copy_order_update_payload_fields_forwards_cancellation_reason() {
    let payload = serde_json::json!({
        "orderId": "ord-cancel-reason",
        "status": "cancelled",
        "cancellationReason": "Customer request"
    });
    let mut body = serde_json::json!({
        "id": "remote-cancel-reason",
        "status": "cancelled"
    });

    copy_order_update_payload_fields(&payload, &mut body);

    assert_eq!(
        body.get("cancellation_reason").and_then(Value::as_str),
        Some("Customer request")
    );
}

#[test]
fn test_copy_order_update_payload_fields_forwards_decline_reason_alias() {
    let payload = serde_json::json!({
        "orderId": "ord-decline-reason",
        "status": "cancelled",
        "reason": "Customer changed mind"
    });
    let mut body = serde_json::json!({
        "id": "remote-decline-reason",
        "status": "cancelled"
    });

    copy_order_update_payload_fields(&payload, &mut body);

    assert_eq!(
        body.get("cancellation_reason").and_then(Value::as_str),
        Some("Customer changed mind")
    );
}

#[test]
fn test_reconcile_promotes_waiting_parent_payments() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // Insert an order without supabase_id — W4e Step 0: dual-populate (30.0 → 3000).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-a', '[]', 30.0, 3000, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

    // Insert a payment in waiting_parent state
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-a', 'ord-a', 'cash', 30.0, 3000, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

    // Insert a deferred sync_queue entry
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment', 'pay-a', 'insert', '{}', 'payment:pay-a', 'deferred')",
            [],
        )
        .unwrap();

    drop(conn);

    // Before order has supabase_id, reconciliation should find 0
    let promoted = reconcile_deferred_payments(&db).unwrap();
    assert_eq!(promoted, 0, "no promotions when order has no supabase_id");

    // Simulate order sync by setting supabase_id
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders SET supabase_id = 'sup-123', sync_status = 'synced' WHERE id = 'ord-a'",
        [],
    )
    .unwrap();
    drop(conn);

    // Now reconciliation should promote the payment
    let promoted = reconcile_deferred_payments(&db).unwrap();
    assert_eq!(promoted, 1, "should promote 1 payment");

    // Verify payment state
    let conn = db.conn.lock().unwrap();
    let state: String = conn
        .query_row(
            "SELECT sync_state FROM order_payments WHERE id = 'pay-a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "pending");

    // Verify sync_queue promoted
    let sq_status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'pay-a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sq_status, "pending");

    // Running reconciliation again should be a no-op
    drop(conn);
    let promoted = reconcile_deferred_payments(&db).unwrap();
    assert_eq!(promoted, 0, "no double-promotion");
}

#[test]
fn test_reconcile_keeps_payment_waiting_while_order_update_is_pending() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-pending-update', 'remote-pending-update', '[]', 7.5, 750, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-pending-update', 'ord-pending-update', 'cash', 0.5, 50, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES ('payment', 'pay-pending-update', 'insert', '{\"orderId\":\"ord-pending-update\"}', 'payment:pay-pending-update', 'deferred', 'Order update not yet synced')",
            [],
        )
        .unwrap();
    drop(conn);

    insert_parity_sync_queue_row(&db, "orders", "ord-pending-update", "pending");

    let promoted = reconcile_deferred_payments(&db).unwrap();
    assert_eq!(
        promoted, 0,
        "payment must remain blocked until the parent order update syncs"
    );

    let conn = db.conn.lock().unwrap();
    let (payment_state, queue_status): (String, String) = conn
        .query_row(
            "SELECT
                    (SELECT sync_state FROM order_payments WHERE id = 'pay-pending-update'),
                    (SELECT status FROM sync_queue WHERE entity_id = 'pay-pending-update')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(payment_state, "waiting_parent");
    assert_eq!(queue_status, "deferred");
}

#[test]
fn waiting_parent_payment_conflict_is_promoted_after_order_update_clears() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-waiting-parent-clear', 'remote-waiting-parent-clear', '[]', 0.6, 60, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, sync_last_error, created_at, updated_at)
             VALUES ('pay-waiting-parent-clear', 'ord-waiting-parent-clear', 'cash', 0.6, 60, 'pending', 'waiting_parent', 'Order update not yet synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES ('payment', 'pay-waiting-parent-clear', 'insert', '{\"orderId\":\"ord-waiting-parent-clear\"}', 'payment:pay-waiting-parent-clear', 'deferred', 'Order update not yet synced')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-pay-waiting-parent-clear', 'payments', 'pay-waiting-parent-clear', 'INSERT',
                 '{\"orderId\":\"ord-waiting-parent-clear\",\"paymentId\":\"pay-waiting-parent-clear\"}',
                 'org-test', datetime('now'), 50, 1000, 1, 'payment', 'server-wins', 1,
                 'conflict', 'Deferred too many times (50x \"Waiting for parent order update sync\"); escalated to conflict'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_payments(&db).unwrap();
    assert_eq!(promoted, 1);

    let conn = db.conn.lock().unwrap();
    let (payment_state, sync_queue_status, parity_status, parity_attempts, parity_error): (
            String,
            String,
            String,
            i64,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT
                    (SELECT sync_state FROM order_payments WHERE id = 'pay-waiting-parent-clear'),
                    (SELECT status FROM sync_queue WHERE entity_id = 'pay-waiting-parent-clear'),
                    (SELECT status FROM parity_sync_queue WHERE id = 'queue-pay-waiting-parent-clear'),
                    (SELECT attempts FROM parity_sync_queue WHERE id = 'queue-pay-waiting-parent-clear'),
                    (SELECT error_message FROM parity_sync_queue WHERE id = 'queue-pay-waiting-parent-clear')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();

    assert_eq!(payment_state, "pending");
    assert_eq!(sync_queue_status, "pending");
    assert_eq!(parity_status, "pending");
    assert_eq!(parity_attempts, 0);
    assert!(parity_error.is_none());
}

// Wave 5 Session 7 PR 0: `test_reconcile_legacy_payment_parity_rows_migrates_to_canonical_queue`
// was removed together with the reconcile function's bridging logic. The
// function is now a callable no-op (see `reconcile_legacy_financial_parity_rows`
// in sync.rs), so the test's expectations (a bridged legacy row produces
// a sync_queue row with status='deferred', retry_count=2) no longer map
// to the post-migration semantics. The reconcile surface retires
// completely in Session 7 PR 2 (v56 drop) along with every other
// transitional legacy read path.

#[test]
fn test_clear_legacy_financial_parity_orphan_removes_missing_payment_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status, error_message
             ) VALUES (
                'legacy-payment-orphan-a',
                'payments',
                'pay-orphan-clear',
                'INSERT',
                '{\"orderId\":\"ord-orphan-clear\",\"paymentId\":\"pay-orphan-clear\"}',
                'org-1',
                datetime('now'),
                1,
                1000,
                1,
                'financial',
                'manual',
                1,
                'pending',
                'Waiting for parent order sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let orphan_rows =
        count_legacy_financial_parity_orphan_rows(&db, "payment", "pay-orphan-clear").unwrap();
    assert_eq!(orphan_rows, 1);

    let result = clear_legacy_financial_parity_orphan(&db, "payment", "pay-orphan-clear").unwrap();
    assert_eq!(result.cleared, 1);
    assert_eq!(result.legacy_row_ids, vec!["legacy-payment-orphan-a"]);

    let conn = db.conn.lock().unwrap();
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = 'pay-orphan-clear'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn test_clear_legacy_financial_parity_orphan_rejects_when_local_payment_exists() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (4.0 → 400).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-orphan-live', '[]', 4.0, 400, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-orphan-live', 'ord-orphan-live', 'cash', 4.0, 400, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status, error_message
             ) VALUES (
                'legacy-payment-live-a',
                'payments',
                'pay-orphan-live',
                'INSERT',
                '{\"orderId\":\"ord-orphan-live\",\"paymentId\":\"pay-orphan-live\"}',
                'org-1',
                datetime('now'),
                1,
                1000,
                1,
                'financial',
                'manual',
                1,
                'pending',
                'Waiting for parent order sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let error =
        clear_legacy_financial_parity_orphan(&db, "payment", "pay-orphan-live").unwrap_err();
    assert!(
        error.contains("local payment record exists again"),
        "unexpected error: {error}"
    );

    let conn = db.conn.lock().unwrap();
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'payments'
                   AND record_id = 'pay-orphan-live'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 1);
}

#[test]
fn test_clear_all_legacy_financial_parity_orphans_only_removes_missing_records() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-bulk-live', '[]', 4.0, 400, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-bulk-live', 'ord-bulk-live', 'cash', 4.0, 400, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

    for (row_id, table_name, record_id) in [
        ("legacy-bulk-pay-a", "payments", "pay-bulk-orphan-a"),
        (
            "legacy-bulk-adjustment-a",
            "payment_adjustments",
            "adj-bulk-orphan-a",
        ),
        ("legacy-bulk-pay-live", "payments", "pay-bulk-live"),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                    id, table_name, record_id, operation, data, organization_id,
                    created_at, attempts, retry_delay_ms, priority, module_type,
                    conflict_strategy, version, status, error_message
                 ) VALUES (
                    ?1, ?2, ?3, 'INSERT', '{}', 'org-1', datetime('now'), 1, 1000,
                    1, 'financial', 'manual', 1, 'conflict', 'Waiting for parent order sync'
                 )",
            params![row_id, table_name, record_id],
        )
        .unwrap();
    }
    drop(conn);

    let result = clear_all_legacy_financial_parity_orphans(&db).unwrap();
    assert_eq!(result.scanned, 3);
    assert_eq!(result.cleared, 2);
    assert_eq!(result.skipped, 1);
    let mut legacy_row_ids = result.legacy_row_ids;
    legacy_row_ids.sort();
    assert_eq!(
        legacy_row_ids,
        vec![
            "legacy-bulk-adjustment-a".to_string(),
            "legacy-bulk-pay-a".to_string(),
        ]
    );

    let conn = db.conn.lock().unwrap();
    let remaining: Vec<String> = conn
        .prepare("SELECT id FROM parity_sync_queue ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(remaining, vec!["legacy-bulk-pay-live"]);
}

#[test]
fn repair_owned_legacy_financial_orphans_are_invisible_to_single_and_bulk_cleanup() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    for (row_id, table_name, record_id) in [
        (
            "repair-owned-payment-orphan",
            "payments",
            "repair-pay-orphan",
        ),
        (
            "repair-owned-adjustment-orphan",
            "payment_adjustments",
            "repair-adjustment-orphan",
        ),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                    id, table_name, record_id, operation, data, organization_id,
                    created_at, attempts, retry_delay_ms, priority, module_type,
                    conflict_strategy, version, status, error_message
                 ) VALUES (
                    ?1, ?2, ?3, 'INSERT', '{\"ciphertext\":\"repair-private\"}',
                    'repair-private-org', datetime('now'), 8, 60000, 1,
                    'repairs', 'manual', 7, 'conflict', 'repair-private-error'
                 )",
            params![row_id, table_name, record_id],
        )
        .unwrap();
    }
    drop(conn);

    assert_eq!(
        count_legacy_financial_parity_orphan_rows(&db, "payment", "repair-pay-orphan").unwrap(),
        0
    );
    let single = clear_legacy_financial_parity_orphan(&db, "payment", "repair-pay-orphan").unwrap();
    assert_eq!(single.cleared, 0);
    assert!(single.legacy_row_ids.is_empty());

    let bulk = clear_all_legacy_financial_parity_orphans(&db).unwrap();
    assert_eq!(bulk.scanned, 0);
    assert_eq!(bulk.cleared, 0);
    assert!(bulk.legacy_row_ids.is_empty());

    let conn = db.conn.lock().unwrap();
    let repair_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE module_type = 'repairs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(repair_rows, 2);
}

#[test]
fn reconcile_deferred_payments_skips_repair_settlement_and_repair_parity_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                status, sync_status, order_context, created_at, updated_at
             ) VALUES (
                'repair-settlement-order', 'remote-repair-settlement', '[]', 12.0, 1200,
                'completed', 'synced', 'repair_settlement', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, sync_status,
                sync_state, created_at, updated_at
             ) VALUES (
                'repair-settlement-payment', 'repair-settlement-order', 'cash', 12.0, 1200,
                'pending', 'waiting_parent', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES (
                'payment', 'repair-settlement-payment', 'insert', '{}',
                'payment:repair-settlement-payment', 'deferred'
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
                'repair-payment-transport', 'payments', 'repair-settlement-payment', 'INSERT',
                '{\"ciphertext\":\"repair-private\"}', 'repair-private-org', datetime('now'),
                8, 60000, 1, 'repairs', 'manual', 7, 'conflict',
                'Waiting for parent order sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_deferred_payments(&db).unwrap(), 0);

    let conn = db.conn.lock().unwrap();
    let state: (String, String, String, i64, String) = conn
        .query_row(
            "SELECT
                    (SELECT sync_state FROM order_payments
                     WHERE id = 'repair-settlement-payment'),
                    (SELECT status FROM sync_queue
                     WHERE entity_id = 'repair-settlement-payment'),
                    (SELECT status FROM parity_sync_queue
                     WHERE id = 'repair-payment-transport'),
                    (SELECT attempts FROM parity_sync_queue
                     WHERE id = 'repair-payment-transport'),
                    (SELECT data FROM parity_sync_queue
                     WHERE id = 'repair-payment-transport')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(state.0, "waiting_parent");
    assert_eq!(state.1, "deferred");
    assert_eq!(state.2, "conflict");
    assert_eq!(state.3, 8);
    assert!(state.4.contains("repair-private"));
}

#[test]
fn generic_deferred_payment_ignores_repair_owned_order_cokey() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                status, sync_status, created_at, updated_at
             ) VALUES (
                'generic-order-with-repair-cokey', 'remote-generic-order', '[]', 5.0, 500,
                'completed', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, sync_status,
                sync_state, created_at, updated_at
             ) VALUES (
                'generic-payment-with-repair-cokey', 'generic-order-with-repair-cokey',
                'cash', 5.0, 500, 'pending', 'waiting_parent', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES (
                'payment', 'generic-payment-with-repair-cokey', 'insert', '{}',
                'payment:generic-payment-with-repair-cokey', 'deferred'
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status
             ) VALUES (
                'repair-order-cokey', 'orders', 'generic-order-with-repair-cokey', 'INSERT',
                '{\"ciphertext\":\"repair-private\"}', 'repair-private-org', datetime('now'),
                4, 60000, 1, 'repairs', 'manual', 7, 'conflict'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_deferred_payments(&db).unwrap(), 1);

    let conn = db.conn.lock().unwrap();
    let repair_state: (String, i64, String) = conn
        .query_row(
            "SELECT status, attempts, data FROM parity_sync_queue
                 WHERE id = 'repair-order-cokey'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(repair_state.0, "conflict");
    assert_eq!(repair_state.1, 4);
    assert!(repair_state.2.contains("repair-private"));
}

#[test]
fn missing_parent_recreation_skips_repair_settlement_orders() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                status, sync_status, order_context, created_at, updated_at
             ) VALUES (
                'repair-parent-missing', '[{\"name\":\"Repair\",\"quantity\":1}]',
                9.0, 900, 9.0, 900, 'completed', 'pending', 'repair_settlement',
                datetime('now'), datetime('now')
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
                'generic-child-for-repair-parent', 'orders', 'repair-parent-missing', 'UPDATE',
                '{\"orderId\":\"repair-parent-missing\"}', 'org-test', datetime('now'),
                1, 1000, 1, 'orders', 'server-wins', 1, 'failed',
                'Waiting for parent order sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        requeue_missing_parent_order_insert_rows(&db.conn.lock().unwrap()).unwrap(),
        0
    );

    let conn = db.conn.lock().unwrap();
    let parent_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'repair-parent-missing'
                   AND operation = 'INSERT'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parent_rows, 0);
}

#[test]
fn generic_order_recovery_rejects_repair_settlement_with_stable_error() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                status, sync_status, payment_status, order_context, created_at, updated_at
             ) VALUES (
                'repair-force-settlement', '[]', 8.0, 800, 8.0, 800,
                'completed', 'synced', 'paid', 'repair_settlement', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status
             ) VALUES (
                'repair-force-existing', 'orders', 'repair-force-settlement', 'INSERT',
                '{\"ciphertext\":\"repair-private\"}', 'repair-private-org', datetime('now'),
                2, 60000, 1, 'repairs', 'manual', 4, 'conflict'
             )",
        [],
    )
    .unwrap();

    let error =
        force_requeue_local_order_update_after_lagged_snapshot(&conn, "repair-force-settlement")
            .unwrap_err();
    assert_eq!(error, "REPAIR_SETTLEMENT_ROUTE_REQUIRED");

    let state: (String, String, i64, String) = conn
        .query_row(
            "SELECT sync_status,
                    (SELECT status FROM parity_sync_queue WHERE id = 'repair-force-existing'),
                    (SELECT attempts FROM parity_sync_queue WHERE id = 'repair-force-existing'),
                    (SELECT data FROM parity_sync_queue WHERE id = 'repair-force-existing')
                 FROM orders WHERE id = 'repair-force-settlement'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(state.0, "synced");
    assert_eq!(state.1, "conflict");
    assert_eq!(state.2, 2);
    assert!(state.3.contains("repair-private"));
}

#[test]
fn legacy_order_delete_cleanup_preserves_repair_settlement_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, status, sync_status,
                order_context, created_at, updated_at
             ) VALUES (
                'repair-delete-settlement', '[]', 3.0, 300, 'cancelled', 'pending',
                'repair_settlement', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES (
                'order', 'repair-delete-settlement', 'delete', '{}',
                'order:repair-delete-settlement:delete', 'pending'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(cleanup_unsupported_order_delete_ops(&db).unwrap(), 0);
    let conn = db.conn.lock().unwrap();
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_queue
                 WHERE entity_type = 'order'
                   AND entity_id = 'repair-delete-settlement'
                   AND operation = 'delete'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 1);
}

#[test]
fn test_reconcile_promotes_waiting_parent_adjustments() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // Insert order + payment (payment synced) — W4e Step 0: dual-populate (50.0/10.0 → 5000/1000).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj', '[]', 50.0, 5000, 'completed', 'synced', 'sup-adj', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, remote_payment_id, created_at, updated_at)
             VALUES (
                'pay-adj',
                'ord-adj',
                'cash',
                50.0, 5000,
                'synced',
                'applied',
                '51d7c864-772e-40ea-a440-55dbce8108f0',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .unwrap();

    // Insert an adjustment in waiting_parent state
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-1', 'pay-adj', 'ord-adj', 'refund', 10.0, 1000, 'Test', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment_adjustment', 'adj-1', 'insert', '{}', 'adjustment:adj-1', 'deferred')",
            [],
        )
        .unwrap();

    drop(conn);

    // Reconciliation should promote the adjustment
    let promoted = reconcile_deferred_adjustments(&db).unwrap();
    assert_eq!(promoted, 1);

    let conn = db.conn.lock().unwrap();
    let state: String = conn
        .query_row(
            "SELECT sync_state FROM payment_adjustments WHERE id = 'adj-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "pending");

    let sq_status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'adj-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sq_status, "pending");

    // Running again should be a no-op
    drop(conn);
    let promoted2 = reconcile_deferred_adjustments(&db).unwrap();
    assert_eq!(promoted2, 0);
}

#[test]
fn test_reconcile_does_not_promote_unsynced_payment_adjustments() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // Insert order + payment (payment NOT synced) — W4e Step 0: dual-populate (30.0/5.0 → 3000/500).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-uns', '[]', 30.0, 3000, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-uns', 'ord-uns', 'cash', 30.0, 3000, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

    // Insert an adjustment in waiting_parent state
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-uns', 'pay-uns', 'ord-uns', 'refund', 5.0, 500, 'Test', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment_adjustment', 'adj-uns', 'insert', '{}', 'adjustment:adj-uns', 'deferred')",
            [],
        )
        .unwrap();

    drop(conn);

    // Should NOT promote because payment is not synced
    let promoted = reconcile_deferred_adjustments(&db).unwrap();
    assert_eq!(promoted, 0);

    // Verify still waiting_parent
    let conn = db.conn.lock().unwrap();
    let state: String = conn
        .query_row(
            "SELECT sync_state FROM payment_adjustments WHERE id = 'adj-uns'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "waiting_parent");
}

#[tokio::test(flavor = "current_thread")]
async fn test_auto_heal_waiting_adjustment_repairs_missing_canonical_remote_id_and_allows_sync() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-heal")]);
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let queue_payload = serde_json::json!({
        "paymentId": "pay-adj-missing-remote",
        "orderId": "ord-adj-missing-remote",
        "adjustmentType": "refund",
        "amount": 8.0,
        "reason": "Test"
    })
    .to_string();

    // W4e Step 0: dual-populate (40.0/8.0 → 4000/800).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj-missing-remote', '[]', 40.0, 4000, 'completed', 'synced', 'sup-adj-missing-remote', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adj-missing-remote', 'ord-adj-missing-remote', 'cash', 40.0, 4000, 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-missing-remote', 'pay-adj-missing-remote', 'ord-adj-missing-remote', 'refund', 8.0, 800, 'Test', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment_adjustment', 'adj-missing-remote', 'insert', ?1, 'adjustment:adj-missing-remote', 'deferred')",
            params![queue_payload],
        )
        .unwrap();
    let queue_id = conn.last_insert_rowid();

    drop(conn);

    let canonical_payment_id = Uuid::new_v4().to_string();
    let heal_summary =
        auto_heal_waiting_adjustments_missing_canonical_remote_payment_ids_with(&db, |order_ids| {
            assert_eq!(order_ids, vec!["ord-adj-missing-remote".to_string()]);
            let canonical_payment_id = canonical_payment_id.clone();
            let db = &db;
            async move {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE order_payments
                             SET remote_payment_id = ?1,
                                 updated_at = datetime('now')
                             WHERE order_id = 'ord-adj-missing-remote'",
                    params![canonical_payment_id],
                )
                .map_err(|e| e.to_string())?;
                Ok(1usize)
            }
        })
        .await
        .unwrap();

    assert_eq!(heal_summary.candidate_orders, 1);
    assert_eq!(heal_summary.repaired_payment_mirrors, 1);
    assert_eq!(heal_summary.promoted_adjustments, 1);

    let conn = db.conn.lock().unwrap();
    let adjustment_state: String = conn
        .query_row(
            "SELECT sync_state FROM payment_adjustments WHERE id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queue_state: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let adjustment_error: Option<String> = conn
        .query_row(
            "SELECT sync_last_error FROM payment_adjustments WHERE id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queue_error: Option<String> = conn
        .query_row(
            "SELECT last_error FROM sync_queue WHERE entity_id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    assert_eq!(adjustment_state, "pending");
    assert_eq!(queue_state, "pending");
    assert_eq!(adjustment_error, None);
    assert_eq!(queue_error, None);

    let (mock_url, server_handle) =
        spawn_single_json_response_server("{\"success\":true}".to_string(), {
            let canonical_payment_id = canonical_payment_id.clone();
            move |request| {
                assert!(request.starts_with("POST /api/pos/payments/adjustments/sync HTTP/1.1"));
                assert!(request.contains("pay-adj-missing-remote"));
                assert!(request.contains(&canonical_payment_id));
            }
        });
    let item = load_sync_item(&db, queue_id);
    let items = vec![&item];
    let api_key = "test-key";
    let synced =
        sync_adjustment_items(&mock_url, api_key, "term-heal", "branch-1", &db, &items).await;
    assert_eq!(synced, 1);
    server_handle.join().expect("join mock server");

    let conn = db.conn.lock().unwrap();
    let final_adjustment_state: String = conn
        .query_row(
            "SELECT sync_state FROM payment_adjustments WHERE id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let final_queue_state: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    assert_eq!(final_adjustment_state, "applied");
    assert_eq!(final_queue_state, "synced");
    ensure_sync_queue_clear_for_z_report(&db, "pre-Z-report sync").unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn test_auto_heal_rebinds_waiting_adjustment_from_duplicate_parent_to_canonical_payment() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-heal")]);
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let queue_payload = serde_json::json!({
        "paymentId": "pay-adj-stale-parent",
        "orderId": "ord-adj-duplicate-parent",
        "adjustmentType": "refund",
        "amount": 8.0,
        "reason": "Duplicate parent"
    })
    .to_string();

    // W4e Step 0: dual-populate (40.0/8.0 → 4000/800).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj-duplicate-parent', '[]', 40.0, 4000, 'completed', 'synced', 'sup-adj-duplicate-parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, transaction_ref, created_at, updated_at)
             VALUES ('pay-adj-stale-parent', 'ord-adj-duplicate-parent', 'cash', 40.0, 4000, 'EUR', 'completed', 'failed', 'applied', 'txn-adj-dup', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, transaction_ref, created_at, updated_at)
             VALUES ('pay-adj-canonical-parent', 'ord-adj-duplicate-parent', 'cash', 40.0, 4000, 'EUR', 'completed', 'synced', 'applied', 'txn-adj-dup', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, sync_last_error, created_at, updated_at)
             VALUES ('adj-duplicate-parent', 'pay-adj-stale-parent', 'ord-adj-duplicate-parent', 'refund', 8.0, 800, 'Duplicate parent', 'waiting_parent', ?1, datetime('now'), datetime('now'))",
            params![ADJUSTMENT_BLOCKER_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES ('payment_adjustment', 'adj-duplicate-parent', 'insert', ?1, 'adjustment:adj-duplicate-parent', 'deferred', ?2)",
            params![
                queue_payload,
                ADJUSTMENT_QUEUE_ERROR_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID
            ],
        )
        .unwrap();
    let adjustment_queue_id = conn.last_insert_rowid();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
             VALUES ('payment', 'pay-adj-stale-parent', 'insert', '{}', 'payment:pay-adj-stale-parent', 'failed', 5, 5, 'Payment exceeds order total')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, last_error)
             VALUES ('order_payments', 'pay-adj-stale-parent', 'insert', '{}', 'order_payments:pay-adj-stale-parent', 'failed', 5, 5, 'Payment exceeds order total')",
            [],
        )
        .unwrap();
    drop(conn);

    let canonical_remote_payment_id = Uuid::new_v4().to_string();
    let heal_summary =
        auto_heal_waiting_adjustments_missing_canonical_remote_payment_ids_with(&db, |order_ids| {
            assert_eq!(order_ids, vec!["ord-adj-duplicate-parent".to_string()]);
            let canonical_remote_payment_id = canonical_remote_payment_id.clone();
            let db = &db;
            async move {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE order_payments
                             SET remote_payment_id = CASE id
                                 WHEN 'pay-adj-canonical-parent' THEN ?1
                                 ELSE remote_payment_id
                             END,
                             metadata=CASE WHEN id='pay-adj-canonical-parent' THEN json_object('local_payment_id','pay-adj-stale-parent') ELSE metadata END,
                             updated_at = datetime('now')
                             WHERE order_id = 'ord-adj-duplicate-parent'",
                    params![canonical_remote_payment_id],
                )
                .map_err(|e| e.to_string())?;
                Ok(1usize)
            }
        })
        .await
        .unwrap();

    assert_eq!(heal_summary.candidate_orders, 1);
    assert_eq!(heal_summary.repaired_payment_mirrors, 1);
    assert_eq!(heal_summary.rebound_adjustments, 1);
    assert_eq!(heal_summary.promoted_adjustments, 1);

    let conn = db.conn.lock().unwrap();
    let (adjustment_payment_id, adjustment_state, adjustment_error): (
        String,
        String,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT payment_id, sync_state, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'adj-duplicate-parent'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(adjustment_payment_id, "pay-adj-canonical-parent");
    assert_eq!(adjustment_state, "pending");
    assert!(adjustment_error.is_none());

    let (queue_state, queue_error, queue_payload_after): (String, Option<String>, String) = conn
        .query_row(
            "SELECT status, last_error, payload
                 FROM sync_queue
                 WHERE entity_type = 'payment_adjustment'
                   AND entity_id = 'adj-duplicate-parent'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(queue_state, "pending");
    assert!(queue_error.is_none());
    let queue_payload_after: Value = serde_json::from_str(&queue_payload_after).unwrap();
    assert_eq!(
        str_any(&queue_payload_after, &["paymentId"]).as_deref(),
        Some("pay-adj-canonical-parent")
    );

    let (stale_status, stale_void_reason): (String, Option<String>) = conn
        .query_row(
            "SELECT status, void_reason
                 FROM order_payments
                 WHERE id = 'pay-adj-stale-parent'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stale_status, "voided");
    assert!(stale_void_reason
        .as_deref()
        .unwrap_or_default()
        .contains("pay-adj-canonical-parent"));
    let stale_payment_queue_synced: i64 = conn
        .query_row(
            "SELECT COUNT(*)
                 FROM sync_queue
                 WHERE entity_id = 'pay-adj-stale-parent'
                   AND entity_type IN ('payment', 'order_payments')
                   AND status = 'synced'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_payment_queue_synced, 2);
    drop(conn);

    let (mock_url, server_handle) =
        spawn_single_json_response_server("{\"success\":true}".to_string(), {
            let canonical_remote_payment_id = canonical_remote_payment_id.clone();
            move |request| {
                assert!(request.starts_with("POST /api/pos/payments/adjustments/sync HTTP/1.1"));
                assert!(request.contains("pay-adj-canonical-parent"));
                assert!(request.contains(&canonical_remote_payment_id));
                assert!(!request.contains("pay-adj-stale-parent"));
            }
        });
    let item = load_sync_item(&db, adjustment_queue_id);
    let items = vec![&item];
    let api_key = "test-key";
    let synced =
        sync_adjustment_items(&mock_url, api_key, "term-heal", "branch-1", &db, &items).await;
    assert_eq!(synced, 1);
    server_handle.join().expect("join mock server");

    let conn = db.conn.lock().unwrap();
    let final_adjustment_state: String = conn
        .query_row(
            "SELECT sync_state FROM payment_adjustments WHERE id = 'adj-duplicate-parent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let final_queue_state: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'adj-duplicate-parent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    assert_eq!(final_adjustment_state, "applied");
    assert_eq!(final_queue_state, "synced");
    ensure_sync_queue_clear_for_z_report(&db, "pre-Z-report sync").unwrap();
}

#[test]
fn test_auto_heal_keeps_adjustment_waiting_when_parent_payment_missing_canonical_remote_id() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (40.0/8.0 → 4000/800).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj-missing-remote', '[]', 40.0, 4000, 'completed', 'synced', 'sup-adj-missing-remote', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adj-missing-remote', 'ord-adj-missing-remote', 'cash', 40.0, 4000, 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-missing-remote', 'pay-adj-missing-remote', 'ord-adj-missing-remote', 'refund', 8.0, 800, 'Test', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment_adjustment', 'adj-missing-remote', 'insert', '{}', 'adjustment:adj-missing-remote', 'deferred')",
            [],
        )
        .unwrap();
    drop(conn);

    let heal_summary = tauri::async_runtime::block_on(
        auto_heal_waiting_adjustments_missing_canonical_remote_payment_ids_with(&db, |order_ids| {
            assert_eq!(order_ids, vec!["ord-adj-missing-remote".to_string()]);
            async move { Ok(0usize) }
        }),
    )
    .unwrap();

    assert_eq!(heal_summary.candidate_orders, 1);
    assert_eq!(heal_summary.repaired_payment_mirrors, 0);
    assert_eq!(heal_summary.promoted_adjustments, 0);

    let conn = db.conn.lock().unwrap();
    let adjustment_state: String = conn
        .query_row(
            "SELECT sync_state FROM payment_adjustments WHERE id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queue_state: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'adj-missing-remote'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    assert_eq!(adjustment_state, "waiting_parent");
    assert_eq!(queue_state, "deferred");

    let closeout_error = ensure_sync_queue_clear_for_z_report(&db, "pre-Z-report sync")
        .expect_err("closeout should stay blocked while the adjustment is still deferred");
    assert!(closeout_error.contains("payment_adjustment:deferred x1"));
    assert!(closeout_error.contains("Cannot close day during pre-Z-report sync"));
}

#[test]
fn test_auto_heal_marks_waiting_adjustment_ambiguous_when_duplicate_candidates_tie_on_generic_score(
) {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (40.0/8.0 → 4000/800).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj-tie-parent', '[]', 40.0, 4000, 'completed', 'synced', 'sup-adj-tie-parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adj-tie-stale', 'ord-adj-tie-parent', 'cash', 40.0, 4000, 'EUR', 'completed', 'failed', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, remote_payment_id, created_at, updated_at)
             VALUES ('pay-adj-tie-canonical-a', 'ord-adj-tie-parent', 'cash', 40.0, 4000, 'EUR', 'completed', 'synced', 'applied', '11111111-1111-1111-1111-111111111111', datetime('now', '-2 minutes'), datetime('now', '-2 minutes'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, remote_payment_id, created_at, updated_at)
             VALUES ('pay-adj-tie-canonical-b', 'ord-adj-tie-parent', 'cash', 40.0, 4000, 'EUR', 'completed', 'synced', 'applied', '22222222-2222-2222-2222-222222222222', datetime('now', '-1 minutes'), datetime('now', '-1 minutes'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, sync_last_error, created_at, updated_at)
             VALUES ('adj-tie-parent', 'pay-adj-tie-stale', 'ord-adj-tie-parent', 'refund', 8.0, 800, 'Tie parent', 'waiting_parent', ?1, datetime('now'), datetime('now'))",
            params![ADJUSTMENT_BLOCKER_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES ('payment_adjustment', 'adj-tie-parent', 'insert', '{\"paymentId\":\"pay-adj-tie-stale\"}', 'adjustment:adj-tie-parent', 'deferred', ?1)",
            params![ADJUSTMENT_QUEUE_ERROR_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    drop(conn);

    let heal_summary = tauri::async_runtime::block_on(
        auto_heal_waiting_adjustments_missing_canonical_remote_payment_ids_with(
            &db,
            |_order_ids| async move { Ok(0usize) },
        ),
    )
    .unwrap();

    assert_eq!(heal_summary.candidate_orders, 1);
    assert_eq!(heal_summary.repaired_payment_mirrors, 0);
    assert_eq!(heal_summary.rebound_adjustments, 0);
    assert_eq!(heal_summary.promoted_adjustments, 0);

    let conn = db.conn.lock().unwrap();
    let (rebound_payment_id, adjustment_state, adjustment_error): (String, String, Option<String>) =
        conn.query_row(
            "SELECT payment_id, sync_state, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'adj-tie-parent'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(rebound_payment_id, "pay-adj-tie-stale");
    assert_eq!(adjustment_state, "waiting_parent");
    assert_eq!(
        adjustment_error.as_deref(),
        Some(ADJUSTMENT_BLOCKER_AMBIGUOUS_CANONICAL_REMOTE_PAYMENT)
    );
    let (queue_state, queue_error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'payment_adjustment'
                   AND entity_id = 'adj-tie-parent'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(queue_state, "deferred");
    assert_eq!(
        queue_error.as_deref(),
        Some(ADJUSTMENT_QUEUE_ERROR_AMBIGUOUS_CANONICAL_REMOTE_PAYMENT)
    );
}

#[test]
fn test_auto_heal_rebinds_waiting_adjustment_using_unique_remote_metadata_lineage() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (40.0/8.0 → 4000/800).
    conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj-live-shape', 'ORD-LIVE-SHAPE', '[]', 40.0, 4000, 'completed', 'synced', 'sup-live-shape', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adj-live-stale', 'ord-adj-live-shape', 'cash', 40.0, 4000, 'EUR', 'completed', 'failed', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, remote_payment_id, created_at, updated_at)
             VALUES ('pay-adj-live-canonical-a', 'ord-adj-live-shape', 'cash', 40.0, 4000, 'EUR', 'completed', 'synced', 'applied', '33333333-3333-3333-3333-333333333333', datetime('now', '-2 minutes'), datetime('now', '-2 minutes'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, remote_payment_id, created_at, updated_at)
             VALUES ('pay-adj-live-canonical-b', 'ord-adj-live-shape', 'cash', 40.0, 4000, 'EUR', 'completed', 'synced', 'applied', '44444444-4444-4444-4444-444444444444', datetime('now', '-1 minutes'), datetime('now', '-1 minutes'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, sync_last_error, created_at, updated_at)
             VALUES ('adj-live-shape', 'pay-adj-live-stale', 'ord-adj-live-shape', 'refund', 8.0, 800, 'Live shape', 'waiting_parent', ?1, datetime('now'), datetime('now'))",
            params![ADJUSTMENT_BLOCKER_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES ('payment_adjustment', 'adj-live-shape', 'insert', '{\"paymentId\":\"pay-adj-live-stale\"}', 'adjustment:adj-live-shape', 'deferred', ?1)",
            params![ADJUSTMENT_QUEUE_ERROR_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    drop(conn);

    let updated_at = Utc::now().to_rfc3339();
    let heal_summary = tauri::async_runtime::block_on(
        auto_heal_waiting_adjustments_missing_canonical_remote_payment_ids_with_context(
            &db,
            |_order_ids| {
                let updated_at = updated_at.clone();
                async move {
                    let mut mirrored_payments_by_order = HashMap::new();
                    mirrored_payments_by_order.insert(
                        "ord-adj-live-shape".to_string(),
                        vec![
                            build_synced_remote_payment_mirror(
                                "ord-adj-live-shape",
                                "pay-adj-live-canonical-a",
                                "33333333-3333-3333-3333-333333333333",
                                "cash",
                                40.0,
                                None,
                                Some("pay-adj-live-stale"),
                                &updated_at,
                            ),
                            build_synced_remote_payment_mirror(
                                "ord-adj-live-shape",
                                "pay-adj-live-canonical-b",
                                "44444444-4444-4444-4444-444444444444",
                                "cash",
                                40.0,
                                None,
                                Some("different-local-payment-id"),
                                &updated_at,
                            ),
                        ],
                    );

                    Ok(CanonicalPaymentRepairContext {
                        repaired_payment_mirrors: 2,
                        mirrored_payments_by_order,
                    })
                }
            },
        ),
    )
    .unwrap();

    assert_eq!(heal_summary.candidate_orders, 1);
    assert_eq!(heal_summary.repaired_payment_mirrors, 2);
    assert_eq!(heal_summary.rebound_adjustments, 1);
    assert_eq!(heal_summary.promoted_adjustments, 1);

    let conn = db.conn.lock().unwrap();
    let (payment_id, state, last_error): (String, String, Option<String>) = conn
        .query_row(
            "SELECT payment_id, sync_state, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'adj-live-shape'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_id, "pay-adj-live-canonical-a");
    assert_eq!(state, "pending");
    assert!(last_error.is_none());
}

#[test]
fn test_capture_unsynced_sync_queue_snapshot_includes_blocker_detail_identifiers() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (18.0/3.0 → 1800/300).
    conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-blocker-detail', 'ORD-BLOCKER-DETAIL', '[]', 18.0, 1800, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-blocker-detail', 'ord-blocker-detail', 'cash', 18.0, 1800, 'EUR', 'completed', 'pending', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, sync_last_error, created_at, updated_at)
             VALUES ('adj-blocker-detail', 'pay-blocker-detail', 'ord-blocker-detail', 'refund', 3.0, 300, 'Blocker detail', 'waiting_parent', ?1, datetime('now'), datetime('now'))",
            params![ADJUSTMENT_BLOCKER_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES ('payment_adjustment', 'adj-blocker-detail', 'insert', '{\"paymentId\":\"pay-blocker-detail\"}', 'adjustment:adj-blocker-detail', 'deferred', ?1)",
            params![ADJUSTMENT_BLOCKER_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID],
        )
        .unwrap();
    drop(conn);

    let snapshot = capture_unsynced_sync_queue_snapshot(&db).unwrap();
    assert_eq!(snapshot.count, 1);
    assert_eq!(snapshot.blocker_details.len(), 1);

    let blocker = &snapshot.blocker_details[0];
    assert_eq!(blocker.entity_type, "payment_adjustment");
    assert_eq!(blocker.queue_status, "deferred");
    assert_eq!(
        blocker.blocker_reason,
        ADJUSTMENT_BLOCKER_PARENT_PAYMENT_MISSING_CANONICAL_REMOTE_ID
    );
    assert_eq!(blocker.order_id.as_deref(), Some("ord-blocker-detail"));
    assert_eq!(blocker.order_number.as_deref(), Some("ORD-BLOCKER-DETAIL"));
    assert_eq!(blocker.payment_id.as_deref(), Some("pay-blocker-detail"));
    assert_eq!(blocker.adjustment_id.as_deref(), Some("adj-blocker-detail"));
}

#[test]
fn test_auto_heal_waiting_adjustments_repairs_each_order_once_and_promotes_all_children() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (65.0/30.0/35.0/10.0/5.0 → 6500/3000/3500/1000/500).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-adj-batch', '[]', 65.0, 6500, 'completed', 'synced', 'sup-adj-batch', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adj-batch-1', 'ord-adj-batch', 'cash', 30.0, 3000, 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-adj-batch-2', 'ord-adj-batch', 'card', 35.0, 3500, 'synced', 'applied', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-batch-1', 'pay-adj-batch-1', 'ord-adj-batch', 'refund', 10.0, 1000, 'One', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-batch-2', 'pay-adj-batch-2', 'ord-adj-batch', 'refund', 5.0, 500, 'Two', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment_adjustment', 'adj-batch-1', 'insert', '{}', 'adjustment:adj-batch-1', 'deferred')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment_adjustment', 'adj-batch-2', 'insert', '{}', 'adjustment:adj-batch-2', 'deferred')",
            [],
        )
        .unwrap();
    drop(conn);

    let batch_payment_id_1 = Uuid::new_v4().to_string();
    let batch_payment_id_2 = Uuid::new_v4().to_string();
    let heal_summary = tauri::async_runtime::block_on(
        auto_heal_waiting_adjustments_missing_canonical_remote_payment_ids_with(&db, |order_ids| {
            assert_eq!(order_ids, vec!["ord-adj-batch".to_string()]);
            let db = &db;
            let batch_payment_id_1 = batch_payment_id_1.clone();
            let batch_payment_id_2 = batch_payment_id_2.clone();
            async move {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE order_payments
                             SET remote_payment_id = CASE id
                                 WHEN 'pay-adj-batch-1' THEN ?1
                                 WHEN 'pay-adj-batch-2' THEN ?2
                                 ELSE remote_payment_id
                             END,
                             updated_at = datetime('now')
                             WHERE order_id = 'ord-adj-batch'",
                    params![batch_payment_id_1, batch_payment_id_2],
                )
                .map_err(|e| e.to_string())?;
                Ok(1usize)
            }
        }),
    )
    .unwrap();

    assert_eq!(heal_summary.candidate_orders, 1);
    assert_eq!(heal_summary.repaired_payment_mirrors, 1);
    assert_eq!(heal_summary.promoted_adjustments, 2);

    let conn = db.conn.lock().unwrap();
    let pending_adjustments: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payment_adjustments WHERE order_id = 'ord-adj-batch' AND sync_state = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    let pending_queue_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_queue
                 WHERE entity_type = 'payment_adjustment'
                   AND entity_id IN ('adj-batch-1', 'adj-batch-2')
                   AND status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending_adjustments, 2);
    assert_eq!(pending_queue_rows, 2);
}

fn snapshot(count: i64, blockers_summary: &str) -> UnsyncedSyncQueueSnapshot {
    UnsyncedSyncQueueSnapshot {
        count,
        blockers_summary: blockers_summary.to_string(),
        blocker_details: vec![],
    }
}

#[test]
fn test_closeout_sync_drain_runs_second_pass_for_newly_eligible_deferred_adjustment() {
    let mut pass_results = vec![Ok(1usize), Ok(1usize)];
    let mut snapshots = vec![
        Ok(snapshot(1, "payment_adjustment:deferred x1")),
        Ok(snapshot(0, "")),
    ];

    let state = tauri::async_runtime::block_on(drain_sync_until_closeout_stable(
        CLOSEOUT_SYNC_DRAIN_MAX_PASSES,
        || std::future::ready(pass_results.remove(0)),
        || snapshots.remove(0),
    ))
    .expect("closeout drain should succeed");

    assert_eq!(state.passes_executed, 2);
    assert!(state.any_progress);
    assert_eq!(state.remaining_unsynced_count, 0);
    assert!(state.remaining_blockers_summary.is_empty());
}

#[test]
fn test_closeout_sync_drain_stops_after_two_stable_zero_progress_passes() {
    let mut pass_results = vec![Ok(0usize), Ok(0usize), Ok(1usize)];
    let mut snapshots = vec![
        Ok(snapshot(1, "payment_adjustment:deferred x1")),
        Ok(snapshot(1, "payment_adjustment:deferred x1")),
        Ok(snapshot(0, "")),
    ];

    let state = tauri::async_runtime::block_on(drain_sync_until_closeout_stable(
        CLOSEOUT_SYNC_DRAIN_MAX_PASSES,
        || std::future::ready(pass_results.remove(0)),
        || snapshots.remove(0),
    ))
    .expect("closeout drain should return the remaining blockers");

    assert_eq!(state.passes_executed, 2);
    assert!(!state.any_progress);
    assert_eq!(state.remaining_unsynced_count, 1);
    assert_eq!(
        state.remaining_blockers_summary,
        "payment_adjustment:deferred x1"
    );
}

#[test]
fn test_closeout_sync_drain_keeps_single_pass_behavior_for_clean_queue() {
    let mut pass_results = vec![Ok(0usize)];
    let mut snapshots = vec![Ok(snapshot(0, ""))];

    let state = tauri::async_runtime::block_on(drain_sync_until_closeout_stable(
        CLOSEOUT_SYNC_DRAIN_MAX_PASSES,
        || std::future::ready(pass_results.remove(0)),
        || snapshots.remove(0),
    ))
    .expect("clean queue should complete in one pass");

    assert_eq!(state.passes_executed, 1);
    assert!(!state.any_progress);
    assert_eq!(state.remaining_unsynced_count, 0);
    assert!(state.remaining_blockers_summary.is_empty());
}

#[tokio::test]
async fn k2b_closeout_sync_drain_requires_complete_order_pull_even_with_clean_queue() {
    for incomplete in [true, false] {
        let result = drain_z_closeout(
            |scope| async move {
                force_sync_pass_result(
                    complete_native_forced_sync_tick(scope, || async move {
                        (NativeSyncTickOutcome::Success(0), incomplete, false)
                    })
                    .await,
                )
            },
            || Ok(snapshot(0, "")),
        )
        .await;
        if incomplete {
            assert_eq!(result.unwrap_err(), REMOTE_PULL_FAILED);
        } else {
            assert_eq!(result.unwrap().passes_executed, 1);
        }
    }
}

#[tokio::test]
async fn k2b_closeout_sync_drain_continues_progressing_order_pulls_and_bounds_rounds() {
    for (complete_on_round, row_progress, cursor_progress, expected_rounds, expected_ok) in [
        (Some(3), 2, false, 3, true),
        (Some(3), 0, true, 3, true),
        (None, 2, false, CLOSEOUT_SYNC_DRAIN_MAX_PASSES, false),
        (None, 0, true, CLOSEOUT_SYNC_DRAIN_MAX_PASSES, false),
        (Some(2), 0, false, 1, false),
    ] {
        let rounds = std::cell::Cell::new(0);
        let result = drain_z_closeout(
            |scope| {
                let rounds = &rounds;
                async move {
                    force_sync_pass_result(
                        complete_native_forced_sync_tick(scope, || {
                            rounds.set(rounds.get() + 1);
                            std::future::ready((
                                NativeSyncTickOutcome::Success(row_progress),
                                complete_on_round != Some(rounds.get()),
                                cursor_progress,
                            ))
                        })
                        .await,
                    )
                }
            },
            || Ok(snapshot(0, "")),
        )
        .await;
        assert_eq!(rounds.get(), expected_rounds);
        if expected_ok {
            assert_eq!(result.unwrap().passes_executed, 1);
        } else {
            assert_eq!(result.unwrap_err(), REMOTE_PULL_FAILED);
        }
    }
}

#[test]
fn test_closeout_sync_drain_handles_post_submission_z_report_and_child_adjustment() {
    let mut pass_results = vec![Ok(1usize), Ok(1usize)];
    let mut snapshots = vec![
        Ok(snapshot(
            2,
            "payment_adjustment:deferred x1, z_report:pending x1",
        )),
        Ok(snapshot(0, "")),
    ];

    let state = tauri::async_runtime::block_on(drain_sync_until_closeout_stable(
        CLOSEOUT_SYNC_DRAIN_MAX_PASSES,
        || std::future::ready(pass_results.remove(0)),
        || snapshots.remove(0),
    ))
    .expect("post-submission drain should settle the queued z-report and child items");

    assert_eq!(state.passes_executed, 2);
    assert!(state.any_progress);
    assert_eq!(state.remaining_unsynced_count, 0);
    assert!(state.remaining_blockers_summary.is_empty());
}

// -----------------------------------------------------------------------
// Pre-Z closeout gate vs customer-directory rows.
//
// Incident 2026-09-28 (field incident, desktop 1.4.118). Symptom: "Cannot close
// day: pre-Z-report sync failed: PARITY_SYNC_PARTIAL" while closeout
// readiness showed 0 blockers. Root cause: the closeout drain turned any
// failed parity row into PARITY_SYNC_PARTIAL, and one customers INSERT
// rejected with 400 INVALID_PHONE could never replay. Customer-directory
// rows are now left out of the closeout decision only; every other table
// and the background tick keep the fail-closed rule.
// -----------------------------------------------------------------------

const CLOSEOUT_TEST_TERMINAL_ID: &str = "terminal-closeout-test";
const INVALID_PHONE_BODY: &str =
    r#"{"success":false,"error":"The phone number is invalid","code":"INVALID_PHONE"}"#;
/// Nothing listens here; passes that claim no row never connect.
const CLOSEOUT_UNREACHABLE_ADMIN: &str = "http://127.0.0.1:9";

fn spawn_status_json_server(
    status: u16,
    body: &'static str,
) -> (String, std::thread::JoinHandle<()>) {
    spawn_status_json_server_with_retry_after(status, body, None)
}

fn spawn_status_json_server_with_retry_after(
    status: u16,
    body: &'static str,
    retry_after: Option<String>,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind status mock server");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().expect("status mock server address");
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(stream) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("queue did not send status mock request: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(15)))
            .unwrap();
        let mut buffer = vec![0u8; 16 * 1024];
        let _ = stream.read(&mut buffer).expect("read status mock request");
        let retry_header = retry_after
            .map(|value| format!("Retry-After: {value}\r\n"))
            .unwrap_or_default();
        let response = format!(
                "HTTP/1.1 {status} Mock\r\n{retry_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        stream
            .write_all(response.as_bytes())
            .expect("write status mock response");
    });
    (format!("http://{addr}"), handle)
}

fn seed_closeout_terminal_context(db: &DbState) {
    let conn = db.conn.lock().expect("lock closeout db");
    for (key, value) in [
        ("group_organization_id", "org-closeout"),
        ("group_terminal_id", CLOSEOUT_TEST_TERMINAL_ID),
        ("group_branch_id", "11111111-1111-1111-1111-111111111111"),
    ] {
        db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    db::set_setting(&conn, "terminal", "terminal_id", CLOSEOUT_TEST_TERMINAL_ID)
        .expect("store terminal id");
    db::set_setting(
        &conn,
        "terminal",
        "branch_id",
        "11111111-1111-1111-1111-111111111111",
    )
    .expect("store branch id");
}

fn enqueue_offline_customer_insert(db: &DbState, phone: &str) -> String {
    let conn = db.conn.lock().expect("lock closeout db");
    sync_queue::enqueue(
        &conn,
        &sync_queue::EnqueueInput {
            table_name: "customers".to_string(),
            record_id: "cust-5f0e1d2c-0000-4000-8000-00000000c10e".to_string(),
            operation: "INSERT".to_string(),
            data: serde_json::json!({
                "name": "Synthetic Customer",
                "phone": phone,
                "phone_country_code": "GR"
            })
            .to_string(),
            organization_id: "org-closeout".to_string(),
            priority: Some(0),
            module_type: Some("customers".to_string()),
            conflict_strategy: Some("manual".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue offline customer insert")
}

fn seed_failed_parity_row(
    db: &DbState,
    id: &str,
    table_name: &str,
    module_type: &str,
    status: &str,
) {
    let conn = db.conn.lock().expect("lock closeout db");
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, error_message, module_type, conflict_strategy
             ) VALUES (?1, ?2, ?3, 'INSERT', '{}', 'org-closeout',
                datetime('now'), 1, ?4, 'HTTP_422_CLIENT_ERROR', ?5, 'server-wins')",
        params![id, table_name, format!("record-{id}"), status, module_type],
    )
    .expect("seed failed parity row");
    crate::group_scope::record_queue_scope(&conn, id, table_name, "org-closeout").unwrap();
}

/// The parity half of `force_sync_once_scoped`'s mapping.
fn closeout_pass_result(outcome: ParitySyncExecutionOutcome) -> Result<usize, String> {
    match outcome {
        ParitySyncExecutionOutcome::Complete(summary) => Ok(summary.processed),
        ParitySyncExecutionOutcome::Partial(_, error) => Err(error.to_string()),
        ParitySyncExecutionOutcome::Paused(_) => Err("REMOTE_AUTH_PAUSED".to_string()),
        ParitySyncExecutionOutcome::Reset(_) => Err("TERMINAL_AUTH_RESET".to_string()),
        ParitySyncExecutionOutcome::Failed(error) => Err(error.to_string()),
    }
}

/// One parity pass as `force_sync_once_scoped` runs it (replay + the
/// scoped classification), against the unreachable test admin.
async fn closeout_parity_pass(
    db: &DbState,
    sync_state: &SyncState,
    scope: ParityFailureScope,
) -> Result<usize, String> {
    let sink = NoopTerminalEventSink;
    let result = sync_queue::process_queue(&db.conn, CLOSEOUT_UNREACHABLE_ADMIN, "api-key").await?;
    closeout_pass_result(classify_finished_parity_pass(
        db,
        sync_state,
        &sink,
        "force_sync",
        scope,
        &result,
        sync_state.remote_auth_revision(),
    ))
}

/// The production Z drain (`drain_z_closeout`, i.e. the scope
/// `force_sync_until_closeout_stable` really uses) over a real queue.
async fn drain_z_closeout_like_report_submit(
    db: &DbState,
    sync_state: &SyncState,
) -> Result<CloseoutSyncDrainState, String> {
    drain_z_closeout(
        |scope| closeout_parity_pass(db, sync_state, scope),
        || capture_unsynced_sync_queue_snapshot(db),
    )
    .await
}

/// The same drain with an explicitly chosen scope, to reproduce the
/// pre-fix queue-wide rule side by side.
async fn drain_closeout_with_scope(
    db: &DbState,
    sync_state: &SyncState,
    scope: ParityFailureScope,
) -> Result<CloseoutSyncDrainState, String> {
    drain_sync_until_closeout_stable(
        CLOSEOUT_SYNC_DRAIN_MAX_PASSES,
        || closeout_parity_pass(db, sync_state, scope),
        || capture_unsynced_sync_queue_snapshot(db),
    )
    .await
}

/// Body of a top-level `fn` in this file, from its signature to the
/// closing brace in column 0.
fn top_level_fn_body<'a>(source: &'a str, signature: &str) -> &'a str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("missing `{signature}` in sync.rs"));
    let rest = &source[start..];
    let end = rest
        .match_indices("\n}")
        .map(|(index, _)| index)
        .find(|index| matches!(rest.as_bytes().get(index + 2), Some(b'\n' | b'\r') | None))
        .unwrap_or_else(|| panic!("unterminated `{signature}` in sync.rs"));
    &rest[..end + 2]
}

#[test]
fn order_notice_parked_only_background_is_quiet_but_new_failures_remain_partial() {
    let state = SyncState::new();
    let status = sync_queue::QueueStatus {
        total: 1,
        conflicts: 1,
        pending: 0,
        in_progress: 0,
        failed: 0,
        quarantined: 0,
        dead_lettered: 0,
        oldest_item_age: None,
    };
    let summary = || SafeParitySyncSummary::empty(status.clone());
    let events = NoopTerminalEventSink;
    assert!(matches!(
        classify_safe_parity_summary(
            state.remote_auth_revision(),
            &state,
            &events,
            "sync_loop",
            summary()
        ),
        ParitySyncExecutionOutcome::Partial(_, "PARITY_ROWS_PARKED")
    ));
    let mut new_conflict = summary();
    new_conflict.conflicts = 1;
    assert!(matches!(
        classify_safe_parity_summary(
            state.remote_auth_revision(),
            &state,
            &events,
            "sync_loop",
            new_conflict
        ),
        ParitySyncExecutionOutcome::Partial(_, "PARITY_SYNC_PARTIAL")
    ));
    assert!(matches!(
        classify_safe_parity_summary(
            state.remote_auth_revision(),
            &state,
            &events,
            "force_sync",
            summary()
        ),
        ParitySyncExecutionOutcome::Partial(_, "PARITY_SYNC_PARTIAL")
    ));
}

#[test]
fn z_closeout_and_background_paths_keep_their_parity_scopes() {
    // Review 2026-09-29: the regressions below pin the classification,
    // this pins the wiring. Reverting force_sync_until_closeout_stable to
    // the queue-wide scope (the 1.4.118 behaviour that blocked the shop's
    // Z) or leaking the closeout scope into the background tick fails here.
    assert_eq!(
        Z_CLOSEOUT_PARITY_SCOPE,
        ParityFailureScope::CloseoutBlocking
    );
    assert_eq!(BACKGROUND_PARITY_SCOPE, ParityFailureScope::AllRows);

    let source = include_str!("../sync.rs");
    let z_drain = top_level_fn_body(source, "pub async fn force_sync_until_closeout_stable(");
    assert!(z_drain.contains("drain_z_closeout("), "{z_drain}");
    assert!(
        !z_drain.contains("ParityFailureScope::") && !z_drain.contains("force_sync_once("),
        "the Z drain must take its scope from drain_z_closeout only:\n{z_drain}"
    );
    let z_helper = top_level_fn_body(source, "async fn drain_z_closeout<");
    assert!(
        z_helper.contains("run_pass(Z_CLOSEOUT_PARITY_SCOPE)"),
        "{z_helper}"
    );

    // `force_sync_once(` cannot match `force_sync_once_scoped(`.
    for signature in ["pub fn start_sync_loop(", "async fn force_sync_once("] {
        let body = top_level_fn_body(source, signature);
        assert!(body.contains("BACKGROUND_PARITY_SCOPE"), "{signature}");
        assert!(
            !body.contains("CloseoutBlocking") && !body.contains("Z_CLOSEOUT_PARITY_SCOPE"),
            "{signature} must keep the queue-wide rule"
        );
    }
}

fn is_parity_partial(outcome: &ParitySyncExecutionOutcome) -> bool {
    matches!(
        outcome,
        ParitySyncExecutionOutcome::Partial(_, "PARITY_SYNC_PARTIAL")
    )
}

const PLATFORM_HELD_REFUSAL_BODY: &str = r#"{"success":false,"code":"PLATFORM_HELD_ORDER","error":"PLATFORM_HELD_ORDER: the delivery platform already holds this order's money"}"#;

/// A prepaid platform order the till still took a 13.00 card for, queued.
fn seed_card_on_platform_held_order(db: &DbState) {
    let conn = db.conn.lock().expect("lock closeout db");
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, supabase_id, items, order_type, plugin, ghost_metadata,
                 total_amount, total_amount_cents, status, payment_status, sync_status,
                 branch_id, created_at, updated_at, currency
             ) VALUES ('ord-platform-held', 'A-0101', 'remote-ord-platform-held', '[]',
                       'delivery', 'efood',
                       '{\"food_delivery\":{\"prepaid\":true,\"payment_method\":\"online\"}}',
                       13.0, 1300, 'delivered', 'paid', 'synced',
                       '11111111-1111-1111-1111-111111111111',
                       '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z', 'EUR')",
        [],
    )
    .expect("seed platform order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-platform-card', 'ord-platform-held', 'card', 13.0, 1300, 'EUR',
                       'completed', 'pending', 'pending',
                       '2026-09-30T10:05:00Z', '2026-09-30T10:05:00Z')",
        [],
    )
    .expect("seed the card the till took");
    sync_queue::enqueue(
        &conn,
        &sync_queue::EnqueueInput {
            table_name: "payments".to_string(),
            record_id: "pay-platform-card".to_string(),
            operation: "INSERT".to_string(),
            data: serde_json::json!({
                "paymentId": "pay-platform-card",
                "orderId": "ord-platform-held",
                "method": "card",
                "amount": 13.0
            })
            .to_string(),
            organization_id: "org-closeout".to_string(),
            priority: Some(1),
            module_type: Some("payment".to_string()),
            conflict_strategy: Some("manual".to_string()),
            version: Some(1),
        },
    )
    .expect("queue the payment");
}

/// Item D (founder decision 30/09/2026): a `409 PLATFORM_HELD_ORDER` on a
/// payment used to park it as a conflict, and the pre-Z sync then failed
/// with PARITY_SYNC_PARTIAL (desktop 1.4.119). It is set aside instead, the
/// Z sync gate passes (the Z still holds the day on `payments_need_review`
/// until the money is given back), and the canonical reconcile that
/// follows mirrors the platform settlement the server holds.
#[tokio::test]
async fn a_platform_held_refusal_never_blocks_the_z_sync_and_the_settlement_is_mirrored() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", CLOSEOUT_TEST_TERMINAL_ID)]);
    let db = test_db();
    seed_closeout_terminal_context(&db);
    seed_card_on_platform_held_order(&db);
    let sync_state = SyncState::new();
    let sink = NoopTerminalEventSink;

    let (server_url, server) = spawn_status_json_server(409, PLATFORM_HELD_REFUSAL_BODY);
    let pass = sync_queue::process_queue(&db.conn, &server_url, "api-key")
        .await
        .expect("sync pass");
    server.join().expect("join status mock server");
    assert_eq!((pass.processed, pass.failed, pass.conflicts), (1, 0, 0));
    for scope in [
        ParityFailureScope::AllRows,
        ParityFailureScope::CloseoutBlocking,
    ] {
        let outcome = classify_finished_parity_pass(
            &db,
            &sync_state,
            &sink,
            "force_sync",
            scope,
            &pass,
            sync_state.remote_auth_revision(),
        );
        assert!(
            matches!(outcome, ParitySyncExecutionOutcome::Complete(_)),
            "{scope:?}"
        );
    }
    let drained = drain_z_closeout_like_report_submit(&db, &sync_state)
        .await
        .expect("the refused payment never blocks the Z drain");
    assert_eq!(drained.remaining_unsynced_count, 0);
    {
        let conn = db.conn.lock().unwrap();
        let reason: Option<String> = conn
            .query_row(
                "SELECT json_extract(metadata, '$.duplicate_review.reason')
                     FROM order_payments
                     WHERE id = 'pay-platform-card' AND status = 'duplicate_review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason.as_deref(), Some("platform_held"));
    }

    let ledger = serde_json::json!({
        "success": true,
        "payments": [{
            "id": "srv-platform-settlement",
            "order_id": "remote-ord-platform-held",
            "payment_method": "other",
            "currency": "EUR",
            "amount": 13.0,
            "status": "completed",
            "external_transaction_id": "platform_settlement:online:remote-ord-platform-held"
        }]
    })
    .to_string();
    let ledger_server = crate::tests::fake_http::MockServer::new(ledger);
    let mirrored = restore_ledgers_after_set_aside(&db, &ledger_server.url, "api-key")
        .await
        .expect("the canonical reconcile");
    assert_eq!(mirrored, 1);
    let conn = db.conn.lock().unwrap();
    let settlement: (String, String) = conn
        .query_row(
            "SELECT method, COALESCE(transaction_ref, '') FROM order_payments
                 WHERE order_id = 'ord-platform-held' AND status = 'completed'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the platform settlement, mirrored");
    assert_eq!(settlement.0, "other");
    assert!(
        settlement.1.starts_with("platform_settlement:"),
        "{}",
        settlement.1
    );
    assert_eq!(
        crate::payment_integrity::load_order_payment_blockers(&conn, "ord-platform-held")
            .unwrap()
            .len(),
        0,
        "the settlement covers the order and no till money is counted on it"
    );
}

/// Founder rule 13/10/2026, legacy queue: a Z the server holds for open
/// phone shifts (`409 Z_REPORT_UNIT_SHIFTS_OPEN`) waits without spending
/// its retry budget, past every retry it has, and goes through once the
/// phones close.
#[tokio::test]
async fn a_legacy_queued_z_held_for_phone_shifts_waits_and_never_fails() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", CLOSEOUT_TEST_TERMINAL_ID)]);
    let db = test_db();
    seed_closeout_terminal_context(&db);
    let branch_id = "11111111-1111-1111-1111-111111111111";
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO z_reports
                   (id, shift_id, terminal_id, branch_id, report_date,
                    generated_at, sync_state, created_at, updated_at)
                 VALUES ('z-legacy-held', 'shift-legacy', ?1, ?2, '2026-10-14',
                         datetime('now'), 'pending', datetime('now'), datetime('now'))",
            params![CLOSEOUT_TEST_TERMINAL_ID, branch_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue
                   (entity_type, entity_id, operation, payload,
                    idempotency_key, status, retry_count, max_retries, created_at)
                 VALUES ('z_report', 'z-legacy-held', 'insert', ?1,
                         'z_report:z-legacy-held', 'pending', 0, 5, datetime('now'))",
            params![serde_json::json!({
                "terminal_id": CLOSEOUT_TEST_TERMINAL_ID,
                "branch_id": branch_id,
                "report_date": "2026-10-14",
                "report_data": {},
            })
            .to_string()],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    }
    let refusal = r#"{"success":false,"code":"Z_REPORT_UNIT_SHIFTS_OPEN","error":"Close the phone shifts before the Z: Maria (waiter, Phone 1)","open_shifts":[{"id":"phone-shift-1","staff_name":"Maria","role_type":"waiter","terminal_id":"phone-1","terminal_name":"Phone 1"}]}"#;
    let refusals = 7;
    let mut responses = vec![(409, refusal.to_string()); refusals];
    responses.push((200, r#"{"success":true}"#.to_string()));
    let (server_url, served) = spawn_status_sequence_server(responses);

    for _ in 0..refusals {
        let synced = dispatch_pending_z_reports_for_test(
            &server_url,
            "api-key",
            CLOSEOUT_TEST_TERMINAL_ID,
            branch_id,
            &db,
        )
        .await;
        assert_eq!(synced, 0);
        let conn = db.conn.lock().unwrap();
        let (status, retry_count, last_error, waits): (String, i64, Option<String>, bool) = conn
            .query_row(
                "SELECT status, retry_count, last_error,
                            julianday(next_retry_at) > julianday('now', '+50 seconds')
                     FROM sync_queue WHERE entity_id = 'z-legacy-held'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "pending", "never failed, past max_retries = 5");
        assert_eq!(retry_count, 0, "waiting never spends the retry budget");
        assert!(waits, "asks again after a minute");
        assert_eq!(
            last_error.as_deref(),
            Some("Z_REPORT_UNIT_SHIFTS_OPEN: Maria (Phone 1)")
        );
        let (sync_state, z_error): (String, Option<String>) = conn
            .query_row(
                "SELECT sync_state, sync_last_error FROM z_reports WHERE id = 'z-legacy-held'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(sync_state, "pending");
        assert_eq!(z_error, last_error);
    }

    {
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            sync_queue::wake_z_reports_waiting_for_unit_shifts(&conn).unwrap(),
            1,
            "the Z's readiness check sends it at once"
        );
    }
    let synced = dispatch_pending_z_reports_for_test(
        &server_url,
        "api-key",
        CLOSEOUT_TEST_TERMINAL_ID,
        branch_id,
        &db,
    )
    .await;
    assert_eq!(synced, 1, "the phones closed: the Z goes through");
    assert_eq!(
        served.load(std::sync::atomic::Ordering::SeqCst),
        refusals + 1
    );
    let conn = db.conn.lock().unwrap();
    let sync_state: String = conn
        .query_row(
            "SELECT sync_state FROM z_reports WHERE id = 'z-legacy-held'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sync_state, "applied");
}

/// A scripted HTTP server: one `(status, body)` per request, in order,
/// the last one repeated for any later request.
fn spawn_status_sequence_server(
    responses: Vec<(u16, String)>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind status sequence server");
    let addr = listener
        .local_addr()
        .expect("status sequence server address");
    let served = Arc::new(AtomicUsize::new(0));
    let served_for_thread = Arc::clone(&served);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = vec![0u8; 32 * 1024];
            let _ = stream.read(&mut buffer);
            let index = served_for_thread.fetch_add(1, Ordering::SeqCst);
            let (status, body) = responses
                .get(index)
                .or_else(|| responses.last())
                .cloned()
                .unwrap_or((200, "{}".to_string()));
            let response = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}"), served)
}

/// Shared rule R4 (round 3, 01/10/2026): a payment the parity queue set
/// aside lowers its order's label to what the counted rows prove, and the
/// order's server ledger is restored before the pass returns. The queue
/// left the restore to the next sync pass, with the order showing unpaid
/// (and its platform settlement missing) meanwhile.
#[tokio::test]
async fn a_payment_set_aside_by_a_parity_pass_has_its_ledger_restored_before_it_returns() {
    // The targeted ledger GET uses the managed transport, whose terminal
    // identity must agree with the SQLite identity used by the queue POST.
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", CLOSEOUT_TEST_TERMINAL_ID)]);
    let db = test_db();
    seed_closeout_terminal_context(&db);
    seed_card_on_platform_held_order(&db);
    let remote_order_id = "22222222-2222-4222-8222-222222222222";
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE orders SET supabase_id=?1 WHERE id='ord-platform-held'",
            [remote_order_id],
        )
        .unwrap();
    let ledger = serde_json::json!({
        "success": true,
        "payments": [{
            "id": "33333333-3333-4333-8333-333333333333",
            "order_id": remote_order_id,
            "payment_method": "other",
            "currency": "EUR",
            "amount": 13.0,
            "status": "completed",
            "external_transaction_id": format!("platform_settlement:online:{remote_order_id}")
        }]
    })
    .to_string();
    let (server_url, served) = spawn_status_sequence_server(vec![
        (409, PLATFORM_HELD_REFUSAL_BODY.to_string()),
        (200, ledger),
    ]);

    let pass = process_internal_parity_queue_once(&db, &server_url, "api-key", || {
        Ok::<(), sync_queue::ParityClaimGateBlock>(())
    })
    .await
    .expect("parity pass");
    assert_eq!((pass.processed, pass.failed, pass.conflicts), (1, 0, 0));
    assert!(
        served.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "the ledger was read in the same pass"
    );

    let conn = db.conn.lock().unwrap();
    let settlement: String = conn
        .query_row(
            "SELECT COALESCE(transaction_ref, '') FROM order_payments
                 WHERE order_id = 'ord-platform-held' AND status = 'completed'",
            [],
            |row| row.get(0),
        )
        .expect("the platform settlement is mirrored before the pass returns");
    assert!(
        settlement.starts_with("platform_settlement:"),
        "{settlement}"
    );
    let label: String = conn
        .query_row(
            "SELECT payment_status FROM orders WHERE id = 'ord-platform-held'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(label, "paid", "the settlement row counts for the label");
    assert!(
        crate::payment_review::orders_awaiting_ledger_restore(&conn, 25)
            .unwrap()
            .is_empty(),
        "nothing left for the next sync pass"
    );
}

/// The legacy financial queue takes the same refusal the same way.
#[tokio::test(flavor = "current_thread")]
async fn the_legacy_payment_sync_sets_a_platform_held_refusal_aside() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "term-legacy-held")]);
    let db = test_db();
    seed_card_on_platform_held_order(&db);
    let queue_id = {
        let conn = db.conn.lock().unwrap();
        conn.execute("DELETE FROM parity_sync_queue", []).unwrap();
        conn.execute(
                "INSERT INTO sync_queue (
                     entity_type, entity_id, operation, payload, idempotency_key, status,
                     created_at, updated_at
                 ) VALUES (
                     'payment', 'pay-platform-card', 'insert',
                     '{\"paymentId\":\"pay-platform-card\",\"orderId\":\"ord-platform-held\",\"method\":\"card\",\"amount\":13.0}',
                     'payment:pay-platform-card', 'pending',
                     '2026-09-30T10:05:00Z', '2026-09-30T10:05:00Z'
                 )",
                [],
            )
            .unwrap();
        conn.last_insert_rowid()
    };
    let (server_url, server) = spawn_status_json_server(409, PLATFORM_HELD_REFUSAL_BODY);
    let item = load_sync_item(&db, queue_id);
    let synced =
        sync_payment_items(&server_url, "test-key", "term-legacy-held", &db, &[&item]).await;
    server.join().expect("join status mock server");
    assert_eq!(synced, 1);

    let conn = db.conn.lock().unwrap();
    let (status, reason): (String, Option<String>) = conn
        .query_row(
            "SELECT status, json_extract(metadata, '$.duplicate_review.reason')
                 FROM order_payments WHERE id = 'pay-platform-card'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("duplicate_review", Some("platform_held"))
    );
    let queue_status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(queue_status, "synced", "never a failed row");
}

#[tokio::test]
async fn closeout_drain_is_not_blocked_by_a_customer_row_the_server_rejected() {
    let db = test_db();
    seed_closeout_terminal_context(&db);
    let queue_id = enqueue_offline_customer_insert(&db, "69481284741");
    let sync_state = SyncState::new();
    let sink = NoopTerminalEventSink;

    // The replay that stranded the row at the store: 400 INVALID_PHONE.
    let (server_url, server) = spawn_status_json_server(400, INVALID_PHONE_BODY);
    let replay = sync_queue::process_queue(&db.conn, &server_url, "api-key")
        .await
        .expect("replay pass");
    server.join().expect("join status mock server");
    assert_eq!(replay.failed, 1);

    // Background tick semantics are unchanged: that pass is partial.
    let background = classify_finished_parity_pass(
        &db,
        &sync_state,
        &sink,
        "sync_loop",
        ParityFailureScope::AllRows,
        &replay,
        sync_state.remote_auth_revision(),
    );
    assert!(
        is_parity_partial(&background),
        "background tick must stay partial"
    );
    // The closeout view of the same pass does not block the Z.
    let closeout = classify_finished_parity_pass(
        &db,
        &sync_state,
        &sink,
        "force_sync",
        ParityFailureScope::CloseoutBlocking,
        &replay,
        sync_state.remote_auth_revision(),
    );
    assert!(matches!(closeout, ParitySyncExecutionOutcome::Complete(_)));

    // Pressing «Κλείσιμο ημέρας» afterwards: the failed row is not claimed
    // again. The production Z drain now completes...
    let drained = drain_z_closeout_like_report_submit(&db, &sync_state)
        .await
        .expect("a failed customers row must not block the Z drain");
    assert_eq!(drained.remaining_unsynced_count, 0);
    assert!(drained.remaining_blockers_summary.is_empty());
    // ...while the pre-fix, queue-wide rule still reproduces the incident.
    let queue_wide = drain_closeout_with_scope(&db, &sync_state, ParityFailureScope::AllRows)
        .await
        .expect_err("the queue-wide rule is what blocked 1.4.118");
    assert_eq!(queue_wide, "PARITY_SYNC_PARTIAL");

    // The row is untouched and stays visible in Sync health.
    let conn = db.conn.lock().expect("lock closeout db");
    let (status, error_message): (String, Option<String>) = conn
        .query_row(
            "SELECT status, error_message FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read stranded customer row");
    assert_eq!(status, "failed");
    assert_eq!(
        error_message.as_deref(),
        Some("HTTP_400_CLIENT_ERROR:INVALID_PHONE")
    );
    assert_eq!(
        sync_queue::get_status(&conn).expect("queue status").failed,
        1
    );
}

#[tokio::test]
async fn closeout_drain_still_blocks_on_failed_money_order_and_unknown_rows() {
    for (table_name, module_type, status) in [
        ("payments", "payment", "failed"),
        ("payment_adjustments", "payment_adjustment", "failed"),
        ("orders", "orders", "failed"),
        ("orders", "orders", "conflict"),
        ("z_reports", "z_report", "conflict"),
        ("staff_shifts", "shifts", "failed"),
        ("driver_earnings", "driver_earning", "failed"),
        ("loyalty_transactions", "loyalty", "failed"),
        ("fiscal_submissions", "fiscal", "failed"),
        ("mystery_table", "mystery", "failed"),
        // A customers table row outside the customers module is not the
        // directory row the exemption was agreed for.
        ("customers", "orders", "failed"),
    ] {
        let db = test_db();
        seed_closeout_terminal_context(&db);
        seed_failed_parity_row(&db, "blocking-row", table_name, module_type, status);
        let sync_state = SyncState::new();
        let outcome = drain_z_closeout_like_report_submit(&db, &sync_state).await;
        assert_eq!(
            outcome.err().as_deref(),
            Some("PARITY_SYNC_PARTIAL"),
            "a {status} {table_name}/{module_type} row must keep blocking the Z"
        );
    }
}

#[tokio::test]
async fn closeout_view_only_subtracts_customer_directory_failures_of_a_pass() {
    let db = test_db();
    seed_closeout_terminal_context(&db);
    let sync_state = SyncState::new();
    let sink = NoopTerminalEventSink;
    let clean = sync_queue::process_queue(&db.conn, CLOSEOUT_UNREACHABLE_ADMIN, "api-key")
        .await
        .expect("empty pass");
    assert!(clean.success);

    let classify = |result: &sync_queue::SyncResult| {
        classify_finished_parity_pass(
            &db,
            &sync_state,
            &sink,
            "force_sync",
            ParityFailureScope::CloseoutBlocking,
            result,
            sync_state.remote_auth_revision(),
        )
    };

    // A transient customers failure in this pass (e.g. 503): exempt.
    let mut exempt_only = clean.clone();
    exempt_only.success = false;
    exempt_only.failed = 1;
    exempt_only.closeout_exempt.failed = 1;
    assert!(matches!(
        classify(&exempt_only),
        ParitySyncExecutionOutcome::Complete(_)
    ));

    // One more failure from any other row in the same pass: blocks.
    let mut mixed = exempt_only.clone();
    mixed.failed = 2;
    assert!(is_parity_partial(&classify(&mixed)));

    // An exempt dead letter only counts together with its failure.
    let mut dead = exempt_only.clone();
    dead.dead_lettered = 1;
    dead.closeout_exempt.dead_lettered = 1;
    assert!(matches!(
        classify(&dead),
        ParitySyncExecutionOutcome::Complete(_)
    ));
    dead.dead_lettered = 2;
    assert!(is_parity_partial(&classify(&dead)));

    // Quarantines and gate blocks are never exempt.
    let mut quarantined = exempt_only.clone();
    quarantined.quarantined = 1;
    assert!(is_parity_partial(&classify(&quarantined)));
    let mut blocked = exempt_only.clone();
    blocked.batch_block = Some(sync_queue::ParityClaimGateBlock::RebindPending);
    assert!(matches!(
        classify(&blocked),
        ParitySyncExecutionOutcome::Partial(_, "TERMINAL_REBIND_PENDING")
    ));

    // A pass with no failures at all stays complete in both scopes.
    assert!(matches!(
        classify(&clean),
        ParitySyncExecutionOutcome::Complete(_)
    ));
}

#[test]
fn test_build_adjustment_sync_body_omits_missing_optional_identifiers() {
    let body = build_adjustment_sync_body(
        "adj-1",
        "pay-1",
        Some("4c78393f-2fc0-4c35-ac85-f5f09917e3e6"),
        Some("5d78393f-2fc0-4c35-ac85-f5f09917e3e6"),
        Some("refund"),
        Some(14.0),
        Some("Operator correction"),
        None,
        None,
        "terminal-1",
        "2279137a-1a9f-4ef9-85ec-6ebfc126e1dd",
        "adjustment:adj-1",
        Some("cash"),
        Some("cashier_drawer"),
        Some("manual"),
        None,
        None,
    );

    let object = body.as_object().expect("body should be an object");
    assert_eq!(
        object.get("client_order_id").and_then(Value::as_str),
        Some("5d78393f-2fc0-4c35-ac85-f5f09917e3e6")
    );
    assert!(!object.contains_key("staff_id"));
    assert!(!object.contains_key("staff_shift_id"));
    assert!(!object.contains_key("remote_payment_id"));
    assert!(!object.contains_key("canonical_payment_id"));
}

#[test]
fn test_normalize_adjustment_staff_ids_prefers_shift_resolved_database_staff_uuid() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let staff_shift_id = "8576c26a-c6bc-4d8c-bf6a-1f58f903081f";
    let database_staff_id = "159496f0-f218-4d08-bca8-1d8c8d28f7ef";

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            params![staff_shift_id, database_staff_id],
        )
        .unwrap();

    let payload = serde_json::json!({
        "staffId": "STF0008",
        "staffShiftId": staff_shift_id,
    });
    let (staff_id, normalized_staff_shift_id) = normalize_adjustment_staff_ids(&conn, &payload);

    assert_eq!(staff_id.as_deref(), Some(database_staff_id));
    assert_eq!(normalized_staff_shift_id.as_deref(), Some(staff_shift_id));
}

#[test]
fn test_requeue_deferred_driver_earnings_blocked_by_legacy_shift_gating() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, last_error
             ) VALUES (
                 'driver_earning', 'earning-stuck', 'create', '{}', 'driver:stuck',
                 'deferred', 2, 'Parent shift not yet synced'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let requeued = requeue_deferred_driver_earning_parent_shift_rows(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let (status, retry_count, last_error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, retry_count, last_error
                 FROM sync_queue
                 WHERE entity_id = 'earning-stuck'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(retry_count, 0);
    assert_eq!(last_error, None);
}

#[test]
fn test_requeue_failed_shifts_blocked_by_cashier_reference_fk() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-fk', 'staff-driver', 'driver', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, last_error
             ) VALUES (
                 'shift', 'shift-fk', 'insert', '{}', 'shift:fk',
                 'failed', 5, 'Insert shift failed: insert or update on table \"staff_shifts\" violates foreign key constraint \"staff_shifts_transferred_to_cashier_shift_id_fkey\"'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let requeued = requeue_failed_shift_cashier_reference_rows(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_status, retry_count, last_error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, retry_count, last_error
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-fk'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let shift_sync_status: String = conn
        .query_row(
            "SELECT sync_status FROM staff_shifts WHERE id = 'shift-fk'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(retry_count, 0);
    assert_eq!(last_error, None);
    assert_eq!(shift_sync_status, "pending");
}

#[test]
fn test_backfill_active_shift_business_day_context_repairs_shift_and_requeues_insert() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, staff_name, branch_id, terminal_id, role_type,
                 check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-business-day-repair', 'staff-1', 'Cashier One', 'branch-1', 'term-1', 'cashier',
                 '2026-03-22T16:00:00Z', 'active', 'synced', '2026-03-22T16:00:00Z', '2026-03-22T16:00:00Z'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let repaired = backfill_active_shift_business_day_context(&db).unwrap();
    assert_eq!(repaired, 1);

    let conn = db.conn.lock().unwrap();
    let (report_date, period_start_at, sync_status): (Option<String>, Option<String>, String) =
        conn.query_row(
            "SELECT report_date, period_start_at, sync_status
                 FROM staff_shifts
                 WHERE id = 'shift-business-day-repair'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let queue_payload: String = conn
        .query_row(
            "SELECT payload
                 FROM sync_queue
                 WHERE entity_type = 'shift'
                   AND entity_id = 'shift-business-day-repair'
                   AND operation = 'insert'
                 ORDER BY id DESC
                 LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    let parsed_payload: Value = serde_json::from_str(&queue_payload).unwrap();
    let report_date = report_date.expect("report_date should be populated");
    let period_start_at = period_start_at.expect("period_start_at should be populated");

    assert!(!report_date.trim().is_empty());
    assert!(!period_start_at.trim().is_empty());
    assert_eq!(sync_status, "pending");
    assert_eq!(parsed_payload["reportDate"], report_date);
    assert_eq!(parsed_payload["periodStartAt"], period_start_at);
}

#[test]
fn closeout_recurring_recovery_keeps_fiscal_admission_failure_best_effort() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status,
                created_at,updated_at) VALUES ('owed-recovery','[]',10,1000,'pending','synced','now','now')", []).unwrap();
        crate::fiscal::admission_owed::mark_owed(&conn, "owed-recovery").unwrap();
    }
    let _summary = run_recurring_sync_recovery(&db);
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        crate::fiscal::admission_owed::list_owed(&conn, 25).unwrap(),
        vec!["owed-recovery"]
    );
    let attempts: i64 = conn
        .query_row(
            "SELECT json_extract(setting_value, '$.attempts') FROM local_settings
            WHERE setting_category='fiscal_admission_owed' AND setting_key='owed-recovery'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attempts, 1);
}

#[test]
fn test_run_recurring_sync_recovery_repairs_active_shift_business_day_context() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, staff_name, branch_id, terminal_id, role_type,
                 check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-recurring-business-day', 'staff-1', 'Cashier One', 'branch-1', 'term-1', 'cashier',
                 '2026-03-22T16:00:00Z', 'active', 'synced', '2026-03-22T16:00:00Z', '2026-03-22T16:00:00Z'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let summary = run_recurring_sync_recovery(&db);
    assert_eq!(summary.business_day_repairs, 1);

    let conn = db.conn.lock().unwrap();
    let (report_date, period_start_at, sync_status): (Option<String>, Option<String>, String) =
        conn.query_row(
            "SELECT report_date, period_start_at, sync_status
                 FROM staff_shifts
                 WHERE id = 'shift-recurring-business-day'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'shift'
                   AND entity_id = 'shift-recurring-business-day'
                   AND operation = 'insert'
                 ORDER BY id DESC
                 LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert!(report_date.is_some());
    assert!(period_start_at.is_some());
    assert_eq!(sync_status, "pending");
    assert_eq!(queue_status, "pending");
}

#[test]
fn test_run_recurring_sync_recovery_repairs_retryable_z_report_business_dates() {
    let db = test_db();
    let expected_report_date = crate::business_day::report_date_for_business_window(
        "2026-04-01T22:44:47.248Z",
        "2026-04-01T23:38:24.403Z",
        None,
    );
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, staff_name, branch_id, terminal_id, role_type,
                 check_in_time, check_out_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-z-report-repair', 'staff-1', 'Cashier One', 'branch-1', 'term-1', 'cashier',
                 '2026-04-01T20:00:00Z', '2026-04-01T23:38:24Z', 'closed', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    let poisoned_report_json = serde_json::json!({
        "date": "2026-04-01",
        "reportDate": "2026-04-01",
        "report_date": "2026-04-01",
        "periodStart": "2026-04-01T22:44:47.248Z",
        "periodEnd": "2026-04-01T23:38:24.403Z",
        "period": {
            "start": "2026-04-01T22:44:47.248Z",
            "end": "2026-04-01T23:38:24.403Z"
        }
    });
    // W4e Step 0: dual-populate z_reports monetary cents (12/0 → 1200/0).
    conn.execute(
            "INSERT INTO z_reports (
                id, shift_id, branch_id, terminal_id, report_date, generated_at,
                gross_sales, gross_sales_cents,
                net_sales, net_sales_cents,
                total_orders,
                cash_sales, cash_sales_cents,
                card_sales, card_sales_cents,
                refunds_total, refunds_total_cents,
                voids_total, voids_total_cents,
                discounts_total, discounts_total_cents,
                tips_total, tips_total_cents,
                expenses_total, expenses_total_cents,
                cash_variance, cash_variance_cents,
                opening_cash, opening_cash_cents,
                closing_cash, closing_cash_cents,
                expected_cash, expected_cash_cents,
                payments_breakdown_json, report_json, sync_state, sync_last_error, sync_retry_count,
                created_at, updated_at
             ) VALUES (
                'zr-business-date-repair', 'shift-z-report-repair', 'branch-1', 'term-1', '2026-03-31', '2026-04-01T23:40:00Z',
                12, 1200, 12, 1200, 1, 12, 1200, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                '{}', ?1, 'failed', 'report_date must match the branch business date for periodStart (2026-04-02)', 5,
                '2026-04-01T23:40:00Z', '2026-04-01T23:40:00Z'
             )",
            params![poisoned_report_json.to_string()],
        )
        .unwrap();
    // Wave 5 Session 6: z-report repair now operates on parity_sync_queue,
    // so the failed-state fixture is seeded there (with parity's schema:
    // table_name/record_id/data/attempts/error_message) rather than on
    // the legacy queue.
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status,
                 error_message, next_retry_at
             ) VALUES (
                 'parity-zr-repair-id', 'z_reports', 'zr-business-date-repair', 'INSERT', ?1,
                 'org-1', '2026-04-01T23:40:00Z', 5, 1000, 1, 'z_report',
                 'manual', 1, 'failed',
                 'report_date must match the branch business date for periodStart (2026-04-02)',
                 '2026-04-02T00:00:00Z'
             )",
        params![serde_json::json!({
            "terminal_id": "term-1",
            "branch_id": "branch-1",
            "report_date": "2026-03-31",
            "report_data": poisoned_report_json,
        })
        .to_string()],
    )
    .unwrap();
    drop(conn);

    let summary = run_recurring_sync_recovery(&db);
    assert_eq!(summary.z_report_business_date_repairs, 1);

    let conn = db.conn.lock().unwrap();
    let (report_date, sync_state, sync_last_error): (String, String, Option<String>) = conn
        .query_row(
            "SELECT report_date, sync_state, sync_last_error
                 FROM z_reports
                 WHERE id = 'zr-business-date-repair'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let (queue_status, queue_retry_count, queue_last_error, queue_payload): (
        String,
        i64,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT status, attempts, error_message, data
                 FROM parity_sync_queue
                 WHERE table_name = 'z_reports'
                   AND record_id = 'zr-business-date-repair'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();

    assert_eq!(report_date, expected_report_date);
    assert_eq!(sync_state, "pending");
    assert!(sync_last_error.is_none());
    assert_eq!(queue_status, "pending");
    assert_eq!(queue_retry_count, 0);
    assert!(queue_last_error.is_none());

    let queue_payload: Value =
        serde_json::from_str(&queue_payload).expect("queue payload should parse");
    assert_eq!(queue_payload["report_date"], expected_report_date);
    assert_eq!(queue_payload["report_data"]["date"], expected_report_date);
    assert_eq!(
        queue_payload["report_data"]["periodStart"],
        "2026-04-01T22:44:47.248Z"
    );
    assert_eq!(
        queue_payload["report_data"]["periodEnd"],
        "2026-04-01T23:38:24.403Z"
    );
}

#[test]
fn test_run_recurring_sync_recovery_requeues_failed_table_parent_inserts() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-recurring-table-parent-payment-required', 'orders', 'ord-recurring-table-parent', 'INSERT',
                 '{\"orderId\":\"ord-recurring-table-parent\",\"orderType\":\"dine-in\",\"paymentStatus\":\"pending\",\"paymentMethod\":null}',
                 'org-test', datetime('now'), 1, 60000, 1, 'orders',
                 'server-wins', 1, 'failed',
                 'HTTP 400: {\"success\":false,\"error\":\"Validation failed\",\"details\":[{\"field\":\"payment_method\",\"message\":\"Required\"}]}'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let summary = run_recurring_sync_recovery(&db);
    assert_eq!(summary.missing_parent_order_insert_requeues, 1);

    let conn = db.conn.lock().unwrap();
    let (status, attempts, error_message): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = 'queue-recurring-table-parent-payment-required'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert!(error_message.is_none());
}

#[test]
fn test_requeue_stale_in_progress_sync_rows_requeues_abandoned_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, created_at, updated_at
             ) VALUES (
                 'order', 'ord-stale', 'insert', '{}', 'order:ord-stale',
                 'in_progress', datetime('now', '-300 seconds'), datetime('now', '-300 seconds')
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let requeued = requeue_stale_in_progress_sync_rows(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_type = 'order' AND entity_id = 'ord-stale'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}

#[test]
fn test_requeue_stale_in_progress_sync_rows_keeps_fresh_rows_in_progress() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, created_at, updated_at
             ) VALUES (
                 'order', 'ord-fresh', 'insert', '{}', 'order:ord-fresh',
                 'in_progress', datetime('now', '-30 seconds'), datetime('now', '-30 seconds')
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let requeued = requeue_stale_in_progress_sync_rows(&db).unwrap();
    assert_eq!(requeued, 0);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_type = 'order' AND entity_id = 'ord-fresh'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "in_progress");
}

#[test]
fn test_claim_pending_sync_items_ignores_existing_in_progress_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, created_at, updated_at
             ) VALUES (
                 'order', 'ord-pending', 'insert', '{}', 'order:ord-pending',
                 'pending', datetime('now', '-60 seconds'), datetime('now', '-60 seconds')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, created_at, updated_at
             ) VALUES (
                 'order', 'ord-in-progress', 'insert', '{}', 'order:ord-in-progress',
                 'in_progress', datetime('now', '-60 seconds'), datetime('now', '-60 seconds')
             )",
        [],
    )
    .unwrap();

    let claimed = claim_pending_sync_items(&conn, 25).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].2, "ord-pending");

    let pending_status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'ord-pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let in_progress_status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'ord-in-progress'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(pending_status, "in_progress");
    assert_eq!(in_progress_status, "in_progress");
}

#[test]
fn test_claim_pending_sync_items_keeps_stale_timestamp_until_recovery() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, created_at, updated_at
             ) VALUES (
                 'order', 'ord-stale-preserved', 'insert', '{}', 'order:ord-stale-preserved',
                 'in_progress', datetime('now', '-300 seconds'), datetime('now', '-300 seconds')
             )",
        [],
    )
    .unwrap();

    claim_pending_sync_items(&conn, 25).unwrap();

    let age_seconds: i64 = conn
        .query_row(
            "SELECT CAST((julianday('now') - julianday(updated_at)) * 86400 AS INTEGER)
                 FROM sync_queue
                 WHERE entity_id = 'ord-stale-preserved'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert!(
        age_seconds >= 240,
        "expected stale in-progress age to be preserved, got {age_seconds}"
    );
}

/// The persisted opening identity of a gift-bound shift, in the journal
/// column shape the accepted closing fixtures seed (pending: no proof
/// pins). Scope ids are unique per row.
fn seed_gift_opening_for_shift(conn: &Connection, shift_id: &str) {
    let id = || uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO gift_financial_openings (
                opening_key, organization_id, branch_id, terminal_id, staff_id, staff_name,
                shift_id, drawer_id, opening_cents, currency, checked_in_at, business_date,
                period_start_at, is_day_start, calculation_version, queue_item_id, state,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'Maria', ?6, ?7, 10000, 'EUR', ?8, '2026-09-30',
                      ?8, 1, 2, ?9, 'pending', ?8, ?8)",
        params![
            id(),
            id(),
            id(),
            id(),
            id(),
            shift_id,
            id(),
            "2026-09-30T08:00:00.000Z",
            id()
        ],
    )
    .expect("seed the persisted gift opening");
}

#[test]
fn w6_legacy_parent_recovery_never_overtakes_a_drawer_revision() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let shift = "ordinary-correction";
    seed_legacy_shift(&conn, shift, "closed", "pending");
    let at = "2026-10-01T14:30:00Z";
    conn.execute(
        "UPDATE staff_shifts SET closing_cash_amount=30,closing_cash_amount_cents=3000,
        updated_at=?1 WHERE id=?2",
        params![at, shift],
    )
    .unwrap();
    conn.execute("INSERT INTO cash_drawer_sessions(id, staff_shift_id, cashier_id, branch_id, terminal_id, opening_amount,
        closing_amount, total_cash_sales, total_refunds, opened_at, closed_at, created_at, updated_at)
        VALUES('ordinary-drawer',?1,'cashier-1','branch-1','term-1',30,30,7,7,?2,?2,?2,?2)", params![shift,at]).unwrap();
    crate::sync_queue::enqueue_payload_item(&conn, "staff_shifts", shift, "UPDATE",
        &serde_json::json!({"shiftId":shift,"updatedAt":"2026-10-01T14:00:00Z","closingCash":30,
            "checkOutTime":"2026-10-01T13:00:00Z","cashDrawer":{"totalCashSales":5,"totalRefunds":5}}),
        Some(1), Some("shifts"), Some("manual"), Some(1)).unwrap();
    assert_eq!(
        enqueue_reconstructed_shift_sync_row(&conn, shift, at).unwrap(),
        None,
        "reconstructed 700/700 overtook queued 500/500"
    );
    conn.execute("DELETE FROM parity_sync_queue WHERE record_id=?1", [shift])
        .unwrap();
    let raw = build_shift_requeue_payload(&conn, shift, "update").unwrap();
    let parent: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parent["cashDrawer"]["totalCashSales"].as_f64(), Some(7.0));
    assert!(
        parent.get("updatedAt").is_none(),
        "queue maintenance minted a revision"
    );
}

fn seed_legacy_shift(conn: &Connection, shift_id: &str, status: &str, sync_status: &str) {
    conn.execute(
        "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, check_out_time, status, sync_status,
                 created_at, updated_at
             ) VALUES (?1, 'cashier-1', 'cashier', datetime('now', '-2 hours'),
                       CASE WHEN ?2 = 'closed' THEN datetime('now', '-1 hour') END,
                       ?2, ?3, datetime('now', '-2 hours'), datetime('now', '-2 hours'))",
        params![shift_id, status, sync_status],
    )
    .expect("seed legacy shift");
}

fn seed_legacy_shift_row(
    conn: &Connection,
    shift_id: &str,
    status: &str,
    retry_count: i64,
    last_error: Option<&str>,
    age: &str,
) -> i64 {
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error, created_at, updated_at
             ) VALUES ('shift', ?1, 'update', '{\"frozen\":true}', ?1 || ':legacy-close',
                       ?2, ?3, 5, ?4, datetime('now', ?5), datetime('now', ?5))",
        params![shift_id, status, retry_count, last_error, age],
    )
    .expect("seed legacy shift queue row");
    conn.last_insert_rowid()
}

/// (status, retry_count, last_error, payload, key, waits for a later retry)
fn legacy_shift_row_state(
    conn: &Connection,
    queue_id: i64,
) -> (String, i64, Option<String>, String, String, bool) {
    conn.query_row(
        "SELECT status, retry_count, last_error, payload, idempotency_key,
                    COALESCE(julianday(next_retry_at) > julianday('now'), 0)
             FROM sync_queue WHERE id = ?1",
        params![queue_id],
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
    .expect("load legacy shift row")
}

fn legacy_shift_sync_statuses(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT id, sync_status FROM staff_shifts ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn shift_requeue_keys(conn: &Connection) -> Vec<String> {
    conn.prepare(
        "SELECT idempotency_key FROM sync_queue
             WHERE idempotency_key LIKE 'shift:requeue:%'
             ORDER BY idempotency_key",
    )
    .unwrap()
    .query_map([], |row| row.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn gift_bound_legacy_shift_rows_are_withheld_before_send_and_never_marked_synced() {
    const GIFT: &str = "4d5e6f7a-8b9c-4d0e-9f1a-2b3c4d5e6f70";
    const LATE: &str = "4d5e6f7a-8b9c-4d0e-9f1a-2b3c4d5e6f71";
    const ORDINARY: &str = "4d5e6f7a-8b9c-4d0e-9f1a-2b3c4d5e6f72";
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for shift_id in [GIFT, LATE, ORDINARY] {
        seed_legacy_shift(&conn, shift_id, "closed", "pending");
    }
    seed_gift_opening_for_shift(&conn, GIFT);
    let gift_row = seed_legacy_shift_row(&conn, GIFT, "pending", 2, None, "-1 hour");
    let late_row = seed_legacy_shift_row(&conn, LATE, "pending", 0, None, "-1 hour");
    let ordinary_row = seed_legacy_shift_row(&conn, ORDINARY, "pending", 0, None, "-1 hour");
    let claimed = claim_pending_sync_items(&conn, 25).unwrap();
    drop(conn);
    assert_eq!(claimed.len(), 3);

    // Pre-send fence: the gift-bound row never reaches the legacy batch.
    let sendable = withhold_gift_bound_legacy_shift_items(&db, claimed.iter().collect()).unwrap();
    let mut sent: Vec<&str> = sendable.iter().map(|item| item.2.as_str()).collect();
    sent.sort_unstable();
    assert_eq!(sent, vec![LATE, ORDINARY]);

    let conn = db.conn.lock().unwrap();
    let (status, retries, error, payload, key, waits) = legacy_shift_row_state(&conn, gift_row);
    assert_eq!((status.as_str(), retries), ("pending", 2));
    assert!(error
        .unwrap()
        .starts_with("GIFT_CLOSING_LEGACY_BYPASS_REFUSED"));
    assert_eq!(payload, "{\"frozen\":true}");
    assert_eq!(key, format!("{GIFT}:legacy-close"));
    assert!(
        waits,
        "the retained conflict waits for a later retry window"
    );
    assert!(
        claim_pending_sync_items(&conn, 25).unwrap().is_empty(),
        "the retained conflict is not reclaimed inside its window"
    );

    // Bound after the send: an `ok` still cannot mark it synced.
    seed_gift_opening_for_shift(&conn, LATE);
    drop(conn);
    mark_synced_shift_items(
        &db,
        &sendable,
        &[GIFT.to_string(), LATE.to_string(), ORDINARY.to_string()],
    )
    .unwrap();

    let conn = db.conn.lock().unwrap();
    let (status, retries, error, _, key, waits) = legacy_shift_row_state(&conn, late_row);
    assert_eq!((status.as_str(), retries), ("pending", 0));
    assert!(error
        .unwrap()
        .starts_with("GIFT_CLOSING_LEGACY_BYPASS_REFUSED"));
    assert_eq!(key, format!("{LATE}:legacy-close"));
    assert!(waits);
    assert_eq!(legacy_shift_row_state(&conn, gift_row).0, "pending");
    assert_eq!(legacy_shift_row_state(&conn, ordinary_row).0, "synced");
    assert_eq!(
        legacy_shift_sync_statuses(&conn),
        vec![
            (GIFT.to_string(), "pending".to_string()),
            (LATE.to_string(), "pending".to_string()),
            (ORDINARY.to_string(), "synced".to_string()),
        ]
    );
    assert!(shift_requeue_keys(&conn).is_empty());
}

#[test]
fn gift_bound_stale_in_progress_shift_row_keeps_its_retry_budget() {
    const GIFT: &str = "5e6f7a8b-9c0d-4e1f-8a2b-3c4d5e6f7a80";
    const ORDINARY: &str = "5e6f7a8b-9c0d-4e1f-8a2b-3c4d5e6f7a81";
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_legacy_shift(&conn, GIFT, "closed", "pending");
    seed_legacy_shift(&conn, ORDINARY, "closed", "pending");
    seed_gift_opening_for_shift(&conn, GIFT);
    let gift_row = seed_legacy_shift_row(&conn, GIFT, "in_progress", 4, None, "-1 hour");
    let ordinary_row = seed_legacy_shift_row(&conn, ORDINARY, "in_progress", 4, None, "-1 hour");
    drop(conn);

    assert_eq!(requeue_stale_in_progress_sync_rows(&db).unwrap(), 2);

    let conn = db.conn.lock().unwrap();
    let (status, retries, error, payload, key, waits) = legacy_shift_row_state(&conn, gift_row);
    assert_eq!((status.as_str(), retries), ("pending", 4));
    assert!(error
        .unwrap()
        .starts_with("GIFT_CLOSING_LEGACY_BYPASS_REFUSED"));
    assert_eq!(payload, "{\"frozen\":true}");
    assert_eq!(key, format!("{GIFT}:legacy-close"));
    assert!(waits);
    // Ordinary control: the stale lease still burns its last retry.
    let (status, retries, error, ..) = legacy_shift_row_state(&conn, ordinary_row);
    assert_eq!((status.as_str(), retries), ("failed", 5));
    assert!(error.unwrap().contains("exhausted max retries"));
}

#[test]
fn gift_bound_failed_and_synced_shift_rows_survive_recovery_and_prune() {
    const GIFT_FAILED: &str = "6f7a8b9c-0d1e-4f2a-9b3c-4d5e6f7a8b90";
    const GIFT_NO_ROW: &str = "6f7a8b9c-0d1e-4f2a-9b3c-4d5e6f7a8b91";
    const GIFT_SYNCED: &str = "6f7a8b9c-0d1e-4f2a-9b3c-4d5e6f7a8b92";
    const ORDINARY_FAILED: &str = "6f7a8b9c-0d1e-4f2a-9b3c-4d5e6f7a8b93";
    const ORDINARY_SYNCED: &str = "6f7a8b9c-0d1e-4f2a-9b3c-4d5e6f7a8b94";
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_legacy_shift(&conn, GIFT_FAILED, "closed", "failed");
    seed_legacy_shift(&conn, GIFT_NO_ROW, "closed", "failed");
    seed_legacy_shift(&conn, GIFT_SYNCED, "closed", "synced");
    seed_legacy_shift(&conn, ORDINARY_FAILED, "closed", "failed");
    seed_legacy_shift(&conn, ORDINARY_SYNCED, "closed", "synced");
    for shift_id in [GIFT_FAILED, GIFT_NO_ROW, GIFT_SYNCED] {
        seed_gift_opening_for_shift(&conn, shift_id);
    }
    let gift_row = seed_legacy_shift_row(
        &conn,
        GIFT_FAILED,
        "failed",
        3,
        Some("Network error while syncing shift"),
        "-40 days",
    );
    let ordinary_row = seed_legacy_shift_row(
        &conn,
        ORDINARY_FAILED,
        "failed",
        5,
        Some("Validation failed: branch access denied"),
        "-40 days",
    );
    // Control for the prune: an old failed row of a disposable type.
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error, created_at, updated_at
             ) VALUES ('customers', 'customer-old-failure', 'update', '{}',
                       'customer-old-failure:update', 'failed', 5, 5,
                       'Validation failed', datetime('now', '-40 days'),
                       datetime('now', '-40 days'))",
        [],
    )
    .unwrap();
    drop(conn);

    // Neither the retryable reset nor the failed-without-row rebuild
    // touches a gift-bound shift.
    assert_eq!(requeue_retryable_failed_shift_rows(&db).unwrap(), 0);
    // False-synced recovery rebuilds only the ordinary shift.
    assert_eq!(requeue_falsely_synced_shifts(&db).unwrap(), 1);
    // The 30-day prune drops only the disposable control row. A failed
    // shift row is never pruned, gift-bound or not: it can be the only
    // copy left once the end of day removed the local shift (the release's
    // allow-list, fix review 30/09/2026, merged with #308).
    assert_eq!(prune_old_sync_failures(&db).unwrap(), 1);

    let conn = db.conn.lock().unwrap();
    let (status, retries, error, payload, key, _) = legacy_shift_row_state(&conn, gift_row);
    assert_eq!((status.as_str(), retries), ("failed", 3));
    assert_eq!(error.as_deref(), Some("Network error while syncing shift"));
    assert_eq!(payload, "{\"frozen\":true}");
    assert_eq!(key, format!("{GIFT_FAILED}:legacy-close"));
    let (status, retries, ..) = legacy_shift_row_state(&conn, ordinary_row);
    assert_eq!((status.as_str(), retries), ("failed", 5));
    let control_left: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_queue WHERE entity_id = 'customer-old-failure'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(control_left, 0);
    assert_eq!(
        shift_requeue_keys(&conn),
        vec![format!("shift:requeue:{ORDINARY_SYNCED}:update")]
    );
    assert_eq!(
        legacy_shift_sync_statuses(&conn),
        vec![
            (GIFT_FAILED.to_string(), "failed".to_string()),
            (GIFT_NO_ROW.to_string(), "failed".to_string()),
            (GIFT_SYNCED.to_string(), "synced".to_string()),
            (ORDINARY_FAILED.to_string(), "failed".to_string()),
            (ORDINARY_SYNCED.to_string(), "pending".to_string()),
        ]
    );
}

#[test]
fn gift_bound_cashier_reference_recovery_preserves_original_failure() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let gift_shift = "6F7A8B9C-0D1E-4F2A-9B3C-4D5E6F7A8B90";
    let ordinary_shift = "ordinary-cashier-reference";
    let error = "Transfer target cashier shift not found on backend yet";
    seed_legacy_shift(&conn, gift_shift, "closed", "failed");
    seed_legacy_shift(&conn, ordinary_shift, "closed", "failed");
    seed_gift_opening_for_shift(&conn, &gift_shift.to_ascii_lowercase());
    let gift_row = seed_legacy_shift_row(&conn, gift_shift, "failed", 5, Some(error), "-1 day");
    let ordinary_row =
        seed_legacy_shift_row(&conn, ordinary_shift, "failed", 5, Some(error), "-1 day");
    let original = legacy_shift_row_state(&conn, gift_row);
    drop(conn);

    assert_eq!(requeue_failed_shift_cashier_reference_rows(&db).unwrap(), 1);
    let conn = db.conn.lock().unwrap();
    assert_eq!(legacy_shift_row_state(&conn, gift_row), original);
    let (status, retries, error, ..) = legacy_shift_row_state(&conn, ordinary_row);
    assert_eq!((status.as_str(), retries, error), ("pending", 0, None));
    let gift_status: String = conn
        .query_row(
            "SELECT sync_status FROM staff_shifts WHERE id = ?1",
            params![gift_shift],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(gift_status, "failed");
}

#[test]
fn test_requeue_retryable_failed_shift_rows_resets_retryable_shift() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-retryable-auto', 'cashier-1', 'cashier', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error
             ) VALUES (
                 'shift', 'shift-retryable-auto', 'insert', '{}', 'shift-retryable-auto:open',
                 'failed', 4, 5, 'Network error while syncing shift'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let requeued = requeue_retryable_failed_shift_rows(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_status, retry_count, last_error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, retry_count, last_error
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-retryable-auto'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let shift_sync_status: String = conn
        .query_row(
            "SELECT sync_status
                 FROM staff_shifts
                 WHERE id = 'shift-retryable-auto'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(retry_count, 0);
    assert_eq!(last_error, None);
    assert_eq!(shift_sync_status, "pending");
}

#[test]
fn test_requeue_retryable_failed_shift_rows_keeps_permanent_shift_failure() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-permanent-auto', 'cashier-1', 'cashier', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error
             ) VALUES (
                 'shift', 'shift-permanent-auto', 'insert', '{}', 'shift-permanent-auto:open',
                 'failed', 5, 5, 'Validation failed: branch access denied'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let requeued = requeue_retryable_failed_shift_rows(&db).unwrap();
    assert_eq!(requeued, 0);

    let conn = db.conn.lock().unwrap();
    let (queue_status, retry_count): (String, i64) = conn
        .query_row(
            "SELECT status, retry_count
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-permanent-auto'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let shift_sync_status: String = conn
        .query_row(
            "SELECT sync_status
                 FROM staff_shifts
                 WHERE id = 'shift-permanent-auto'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(queue_status, "failed");
    assert_eq!(retry_count, 5);
    assert_eq!(shift_sync_status, "failed");
}

#[test]
fn test_has_actionable_remote_sync_work_only_reports_ready_queue_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key, status, next_retry_at
             ) VALUES (
                 'shift_expense', 'expense-blocked-only', 'insert', '{}', 'expense-blocked-only:insert',
                 'deferred', NULL
             )",
            [],
        )
        .unwrap();
    drop(conn);

    assert!(!has_actionable_remote_sync_work(&db).unwrap());

    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key, status
             ) VALUES (
                 'shift', 'shift-pending-ready', 'insert', '{}', 'shift-pending-ready:insert',
                 'pending'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    assert!(has_actionable_remote_sync_work(&db).unwrap());
}

#[test]
fn canonical_repair_parity_row_is_actionable_for_normal_background_sync() {
    const ORGANIZATION_ID: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR_ID: &str = "22222222-2222-4222-8222-222222222222";
    const OPERATION_ID: &str = "33333333-3333-4333-8333-333333333333";
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, repair_aggregate_id, status
             ) VALUES (
                 ?1, 'repairs', ?2, 'INSERT', 'native-ciphertext', ?3,
                 datetime('now'), 0, 1000, 50, 'repairs', 'manual', 0, ?2, 'pending'
             )",
        params![OPERATION_ID, REPAIR_ID, ORGANIZATION_ID],
    )
    .expect("seed canonical repair parity row");
    drop(conn);

    assert!(
        has_actionable_remote_sync_work(&db).unwrap(),
        "normal background loop must wake for canonical repair parity work"
    );

    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE parity_sync_queue
                SET next_retry_at = datetime('now', '+1 hour')
              WHERE id = ?1",
        [OPERATION_ID],
    )
    .expect("defer repair parity row");
    drop(conn);
    assert!(
        !has_actionable_remote_sync_work(&db).unwrap(),
        "future parity retry must not force an early remote attempt"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn normal_background_tick_reaches_native_repair_processor_and_reconciles_success() {
    const ORGANIZATION_ID: &str = "11111111-1111-4111-8111-111111111111";
    const BRANCH_ID: &str = "22222222-2222-4222-8222-222222222222";
    const SCOPE_TOKEN: &str = "33333333-3333-4333-8333-333333333333";
    const STAFF_SESSION_ID: &str = "44444444-4444-4444-8444-444444444444";
    const STAFF_ID: &str = "55555555-5555-4555-8555-555555555555";
    const REPAIR_ID: &str = "66666666-6666-4666-8666-666666666666";
    const OPERATION_ID: &str = "77777777-7777-4777-8777-777777777777";
    const CUSTOMER_ID: &str = "88888888-8888-4888-8888-888888888888";
    const DEVICE_ID: &str = "99999999-9999-4999-8999-999999999999";
    const TERMINAL_ID: &str = "terminal-background-repair";

    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let now = chrono::Utc::now();
    let issued_at = now - chrono::Duration::minutes(1);
    let expires_at = now + chrono::Duration::hours(1);
    let mut permissions = crate::repair_transport::REPAIR_PERMISSIONS
        .iter()
        .map(|permission| (*permission).to_string())
        .collect::<Vec<_>>();
    permissions.sort();
    let scope = serde_json::json!({
        "version": 1,
        "organization_id": ORGANIZATION_ID,
        "branch_id": BRANCH_ID,
        "terminal_id": TERMINAL_ID,
        "scope_token": SCOPE_TOKEN,
        "scope_epoch": 7,
        "transition_pending": false,
        "reset_pending": false,
        "offline_terminal_token": "A19F",
        "offline_sequence_lease_start": 1,
        "offline_sequence_lease_end": 100
    });
    let entitlement = serde_json::json!({
        "version": 1,
        "organization_id": ORGANIZATION_ID,
        "branch_id": BRANCH_ID,
        "terminal_id": TERMINAL_ID,
        "scope_epoch": 7,
        "enabled": true,
        "verified_at": "2026-08-27T00:00:00Z"
    });
    let actor = serde_json::json!({
        "version": 1,
        "organization_id": ORGANIZATION_ID,
        "branch_id": BRANCH_ID,
        "terminal_public_id": TERMINAL_ID,
        "staff_id": STAFF_ID,
        "staff_session_id": STAFF_SESSION_ID,
        "issued_at": issued_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "session_expires_at": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "offline_expires_at": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "permissions": permissions
    });
    let session = serde_json::json!({
        "sessionId": STAFF_SESSION_ID,
        "staffId": STAFF_ID,
        "branchId": BRANCH_ID,
        "organizationId": ORGANIZATION_ID,
        "terminalId": TERMINAL_ID,
        "staffName": "Background Repair Technician",
        "role": { "name": "technician" }
    });
    let _keyring = crate::tests::fake_keyring::install_seeded([
        ("organization_id", ORGANIZATION_ID.to_string()),
        ("branch_id", BRANCH_ID.to_string()),
        ("terminal_id", TERMINAL_ID.to_string()),
        (crate::storage::KEY_REPAIR_SCOPE_V1, scope.to_string()),
        (
            crate::storage::KEY_REPAIR_ENTITLEMENT_V1,
            entitlement.to_string(),
        ),
        (
            crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1,
            actor.to_string(),
        ),
        ("pos_session", session.to_string()),
    ]);
    let db = test_db();
    let local = {
        let conn = db.conn.lock().expect("lock repair producer database");
        crate::repairs::apply_offline_mutation(
            &conn,
            &crate::repairs::RepairOfflineMutationInput {
                operation_id: OPERATION_ID.to_string(),
                repair_id: REPAIR_ID.to_string(),
                expected_version: 0,
                staff_session_id: STAFF_SESSION_ID.to_string(),
                occurred_at: "2026-08-27T00:10:00Z".to_string(),
                command: crate::repairs::RepairOfflineCommand::CreateIntake {
                    intake_mode: "standard".to_string(),
                    is_anonymous: false,
                    customer_id: Some(CUSTOMER_ID.to_string()),
                    customer_device_id: Some(DEVICE_ID.to_string()),
                    priority: "normal".to_string(),
                    currency: "EUR".to_string(),
                    title: Some("Background drain fixture".to_string()),
                    intake_notes: Some("private local note".to_string()),
                    due_at: None,
                    offline_alias: None,
                    offline_sequence: None,
                },
            },
        )
        .expect("create encrypted offline repair command")
    };
    assert_eq!(local.display_number, "R-OFF-A19F-000001");

    let response = serde_json::json!({
        "results": [{
            "operation_id": OPERATION_ID,
            "repair_id": REPAIR_ID,
            "ok": true,
            "status": 200,
            "signal": {
                "repair_id": REPAIR_ID,
                "status": "received",
                "version": 1,
                "display_number": "R-ATH-26-000001",
                "provisional_alias": local.display_number
            }
        }]
    })
    .to_string();
    let (server_url, server) = spawn_timed_single_json_response_server(response, |request| {
        let lower = request.to_ascii_lowercase();
        assert!(request.starts_with("POST /api/pos/repairs/sync HTTP/1.1"));
        assert!(lower.contains("x-pos-api-key: native-background-api-key"));
        assert!(lower.contains(&format!("x-terminal-id: {TERMINAL_ID}")));
        assert!(lower.contains(&format!("x-staff-session-id: {STAFF_SESSION_ID}")));
        assert!(request.contains(OPERATION_ID));
        assert!(request.contains(REPAIR_ID));
    });

    let sync_state = SyncState::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let auth_attempt = sync_state
        .begin_remote_auth_attempt()
        .expect("capture guarded legacy auth revision");
    let replay_db = &db;

    let outcome = complete_native_background_sync_tick(
        RemoteAuthExecutionOutcome::Success(SyncCycleReport::default(), auth_attempt),
        |auth_attempt| async move {
            let initial_binding = match initial_parity_binding_lease(
                replay_db,
                &sync_state,
                Some(&cancel),
                auth_attempt,
            ) {
                Ok(binding) => binding,
                Err(_) => {
                    return ParitySyncExecutionOutcome::Failed("TERMINAL_BINDING_UNAVAILABLE")
                }
            };
            let binding_generation = initial_binding.generation();
            let auth_revision = auth_attempt.revision;
            drop(initial_binding);
            let result = match process_internal_parity_queue_once(
                replay_db,
                &server_url,
                "native-background-api-key",
                || {
                    acquire_live_parity_claim_gate(
                        replay_db,
                        &sync_state,
                        Some(&cancel),
                        binding_generation,
                        auth_revision,
                    )
                },
            )
            .await
            {
                Ok(result) => result,
                Err(_) => return ParitySyncExecutionOutcome::Failed("PARITY_SYNC_FAILED"),
            };
            let queue_status = match read_parity_queue_status(replay_db) {
                Ok(status) => status,
                Err(_) => return ParitySyncExecutionOutcome::Failed("PARITY_STATUS_UNAVAILABLE"),
            };
            let summary = SafeParitySyncSummary {
                batch_success: result.success,
                processed: usize::try_from(result.processed.max(0)).unwrap_or(0),
                failed: result.failed,
                conflicts: result.conflicts,
                quarantined: result.quarantined,
                dead_lettered: result.dead_lettered,
                auth_outcome: result.auth_outcome,
                batch_block: result.batch_block,
                queue_status,
            };
            if summary.has_unresolved_failure() {
                ParitySyncExecutionOutcome::Partial(summary, "PARITY_SYNC_PARTIAL")
            } else {
                ParitySyncExecutionOutcome::Complete(summary)
            }
        },
    )
    .await;
    server.join().expect("join repair background server");
    assert_eq!(outcome, NativeSyncTickOutcome::Success(1));

    let conn = db.conn.lock().expect("lock reconciled repair database");
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            [OPERATION_ID],
            |row| row.get::<_, i64>(0),
        )
        .expect("count reconciled queue row"),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT display_number, official_number, status,
                        authoritative_status, authoritative_version,
                        optimistic_version, dirty, needs_refetch
                   FROM repair_cache WHERE repair_id = ?1",
            [REPAIR_ID],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )
        .expect("read reconciled repair cache"),
        (
            "R-ATH-26-000001".to_string(),
            Some("R-ATH-26-000001".to_string()),
            "received".to_string(),
            "received".to_string(),
            1,
            1,
            0,
            1,
        )
    );
}

#[tokio::test]
async fn background_parity_drain_is_blocked_by_auth_pause_reset_and_failure() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    // POS audit S-D-01: a failed legacy cycle is now one that must stop
    // before the claim (local database or lock, unreachable admin, order
    // pull while bootstrapping). A pull the admin answered with an error
    // no longer fails the cycle; see
    // `background_parity_drain_runs_after_independent_pull_failure`.
    let guarded = [
        (
            RemoteAuthExecutionOutcome::Paused("paused".to_string()),
            NativeSyncTickOutcome::Paused("paused".to_string()),
        ),
        (
            RemoteAuthExecutionOutcome::Reset("reset".to_string()),
            NativeSyncTickOutcome::Reset("reset".to_string()),
        ),
        (
            RemoteAuthExecutionOutcome::Failed("database is locked".to_string()),
            NativeSyncTickOutcome::Failed("database is locked".to_string()),
        ),
    ];
    for (legacy_outcome, expected) in guarded {
        let outcome = complete_native_background_sync_tick(legacy_outcome, |_auth_attempt| async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ParitySyncExecutionOutcome::Failed("UNEXPECTED_PARITY_CALL")
        })
        .await;
        assert_eq!(outcome, expected);
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

fn cycle_with_failed_pull(synced: usize) -> SyncCycleReport {
    SyncCycleReport {
        synced,
        pull_error: Some("orders: Admin dashboard server error (HTTP 500)".to_string()),
        orders_pull_incomplete: false,
    }
}

#[tokio::test]
async fn k2b_background_tick_with_incomplete_order_pull_still_succeeds() {
    let sync_state = SyncState::new();
    let outcome = complete_native_background_sync_tick(
        RemoteAuthExecutionOutcome::Success(
            SyncCycleReport {
                synced: 2,
                pull_error: None,
                orders_pull_incomplete: true,
            },
            sync_state.begin_remote_auth_attempt().unwrap(),
        ),
        |_| async {
            let mut summary = empty_parity_summary();
            summary.processed = 1;
            ParitySyncExecutionOutcome::Complete(summary)
        },
    )
    .await;
    assert_eq!(outcome, NativeSyncTickOutcome::Success(3));
}

#[tokio::test]
async fn background_parity_drain_runs_after_independent_pull_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let sync_state = SyncState::new();
    let calls = AtomicUsize::new(0);
    let auth_attempt = sync_state
        .begin_remote_auth_attempt()
        .expect("capture tick auth revision");
    let outcome = complete_native_background_sync_tick(
        RemoteAuthExecutionOutcome::Success(cycle_with_failed_pull(2), auth_attempt),
        |_auth_attempt| async {
            calls.fetch_add(1, SeqCst);
            let mut summary = empty_parity_summary();
            summary.processed = 1;
            ParitySyncExecutionOutcome::Complete(summary)
        },
    )
    .await;
    assert_eq!(
        outcome,
        NativeSyncTickOutcome::Partial {
            synced: 3,
            error: REMOTE_PULL_FAILED.to_string(),
        }
    );
    assert_eq!(calls.load(SeqCst), 1, "parity rows replay past the pull");

    // A parity pause, reset or failure still wins over the failed pull.
    for (parity_result, expected) in [
        (
            "paused",
            NativeSyncTickOutcome::Paused("REMOTE_AUTH_PAUSED".into()),
        ),
        (
            "reset",
            NativeSyncTickOutcome::Reset("TERMINAL_AUTH_RESET".into()),
        ),
        (
            "failed",
            NativeSyncTickOutcome::Failed("PARITY_FAILED".into()),
        ),
    ] {
        let auth_attempt = sync_state
            .begin_remote_auth_attempt()
            .expect("capture tick auth revision");
        let outcome = complete_native_background_sync_tick(
            RemoteAuthExecutionOutcome::Success(cycle_with_failed_pull(0), auth_attempt),
            |_auth_attempt| async move {
                match parity_result {
                    "paused" => ParitySyncExecutionOutcome::Paused(empty_parity_summary()),
                    "reset" => ParitySyncExecutionOutcome::Reset(empty_parity_summary()),
                    _ => ParitySyncExecutionOutcome::Failed("PARITY_FAILED"),
                }
            },
        )
        .await;
        assert_eq!(outcome, expected);
    }
}

#[tokio::test]
async fn z_closeout_force_sync_pass_fails_while_a_pull_fails() {
    // Founder, 21/10/2026: the background tick sends past a failed pull,
    // the Z closeout does not.
    let sync_state = SyncState::new();
    let passes = std::sync::atomic::AtomicUsize::new(0);
    let result = drain_z_closeout(
        |scope| {
            assert_eq!(scope, Z_CLOSEOUT_PARITY_SCOPE);
            passes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let auth_attempt = sync_state
                .begin_remote_auth_attempt()
                .expect("capture closeout auth revision");
            async move {
                force_sync_pass_result(
                    complete_native_background_sync_tick(
                        RemoteAuthExecutionOutcome::Success(
                            cycle_with_failed_pull(1),
                            auth_attempt,
                        ),
                        |_auth_attempt| async {
                            ParitySyncExecutionOutcome::Complete(empty_parity_summary())
                        },
                    )
                    .await,
                )
            }
        },
        || -> Result<UnsyncedSyncQueueSnapshot, String> {
            panic!("the closeout drain must stop at the failed pass")
        },
    )
    .await;
    assert_eq!(result.unwrap_err(), REMOTE_PULL_FAILED);
    assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), 1);

    // The forced pass maps its tick through that same rule.
    let source = include_str!("../sync.rs");
    let forced = top_level_fn_body(source, "async fn force_sync_once_scoped(");
    assert!(
        forced.contains("force_sync_pass_result(outcome)?"),
        "{forced}"
    );
    assert_eq!(
        force_sync_pass_result(NativeSyncTickOutcome::Success(4)),
        Ok(4)
    );
}

#[test]
fn pre_claim_pull_failures_stop_the_cycle_unless_the_admin_answered() {
    let live = || SYNC_BOOTSTRAP_MODE_LIVE.to_string();
    let bootstrapping = || SYNC_BOOTSTRAP_MODE_EMPTY_DB.to_string();
    let server_error = "reconcile remote orders: Admin dashboard server error (HTTP 500)";

    // The admin answered a read with an error: the cycle goes on.
    for pull in [
        PreClaimPull::ReceiptStatus,
        PreClaimPull::Orders,
        PreClaimPull::Payments,
        PreClaimPull::PaymentTotalConflicts,
        PreClaimPull::AdjustmentAutoHeal,
    ] {
        assert!(pre_claim_pull_failure_is_independent(
            pull,
            server_error,
            live
        ));
    }
    assert!(pre_claim_pull_failure_is_independent(
        PreClaimPull::Payments,
        r#"reconcile remote payments: Not found (HTTP 404): {"success":false,"error":"Not found"}"#,
        live,
    ));
    assert!(pre_claim_pull_failure_is_independent(
        PreClaimPull::Payments,
        "Internal error (HTTP 503)",
        bootstrapping,
    ));

    // Everything else still ends the cycle before the claim.
    for error in [
        // Terminal auth: the pause/reset/repair barrier comes first.
        r#"reconcile remote orders: Invalid terminal API key (HTTP 401): {"success":false,"code":"invalid_terminal_api_key","error":"invalid"}"#,
        "reconcile remote orders: API key is invalid or expired (HTTP 401)",
        r#"Forbidden (HTTP 403): {"success":false,"error":"Forbidden"}"#,
        // A proxy or captive portal, not the admin.
        "Unexpected response from admin dashboard (HTTP 407)",
        "Unexpected response from admin dashboard (HTTP 511)",
        // Unreachable admin: the sends would fail and spend retries.
        "reconcile remote orders: Cannot reach admin dashboard at http://127.0.0.1:9",
        "reconcile remote payments: Connection to https://admin.example timed out",
        "Invalid JSON from admin dashboard: expected value at line 1 column 1",
        // The local database or its lock.
        "database is locked",
        "poisoned lock: another task failed inside",
        "Failed to apply remote order page: UNIQUE constraint failed: orders.id",
        // Credential and rebind refusals.
        "TERMINAL_REBIND_PENDING",
        "TERMINAL_CREDENTIAL_READ_FAILED",
        // Malformed status markers.
        "(HTTP 5)",
        "(HTTP 500",
    ] {
        assert!(
            !pre_claim_pull_failure_is_independent(PreClaimPull::Payments, error, live),
            "{error}"
        );
    }

    // The order pull while the till still bootstraps its history.
    assert!(!pre_claim_pull_failure_is_independent(
        PreClaimPull::Orders,
        server_error,
        bootstrapping,
    ));
    assert!(!pre_claim_pull_failure_is_independent(
        PreClaimPull::Orders,
        server_error,
        || SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD.to_string(),
    ));
}

impl crate::print::PrintQueueInvalidator for NoopTerminalEventSink {
    fn invalidate_print_queue(&self) {}
}

/// Answers every request by its request line and records the lines seen.
fn spawn_routed_json_server(
    route: fn(&str) -> (u16, &'static str),
) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind routed mock server");
    let addr = listener.local_addr().expect("routed mock server address");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_for_thread = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            // Read the head and any declared body so the reply never
            // races an unread request.
            let mut request = Vec::new();
            let mut chunk = [0u8; 8 * 1024];
            loop {
                let Ok(read) = stream.read(&mut chunk) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let declared = text[..head_end]
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if request.len() >= head_end + 4 + declared {
                        break;
                    }
                }
            }
            let request_line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let (status, body) = route(&request_line);
            seen_for_thread
                .lock()
                .expect("record mock request")
                .push(request_line);
            let response = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}"), seen)
}

/// A paid order whose queued update has never reached the admin, so the
/// cycle sends it as a create (`POST /api/pos/orders`).
fn seed_queued_order_for_cycle(db: &DbState) -> i64 {
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                     status, payment_status, order_type, sync_status, created_at, updated_at
                 ) VALUES (
                     'ord-cycle', ?1, 12.0, 1200, 12.0, 1200,
                     'completed', 'paid', 'pickup', 'pending', datetime('now'), datetime('now')
                 )",
            params![r#"[{"name":"Coffee","quantity":1,"price":12.0}]"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                     created_at, updated_at
                 ) VALUES (
                     'pay-cycle', 'ord-cycle', 'cash', 12.0, 1200, 'completed', 'pending',
                     'waiting_parent', datetime('now'), datetime('now')
                 )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                     entity_type, entity_id, operation, payload, idempotency_key, status
                 ) VALUES (
                     'payment', 'pay-cycle', 'insert', '{}', 'payment:ord-cycle', 'deferred'
                 )",
            [],
        )
        .unwrap();
        // A till past its first catch-up: the order pull runs live.
        db::set_setting(&conn, "sync", "orders_since", "2026-10-21T08:00:00.000Z").unwrap();
    }
    insert_order_update_queue_row(db, "ord-cycle", "pending", Some("completed"), None, None)
}

fn cycle_test_keyring(admin_url: &str) -> crate::tests::fake_keyring::Guard {
    crate::tests::fake_keyring::install_seeded([
        ("pos_api_key", "cycle-test-api-key"),
        ("terminal_id", "terminal-cycle-test"),
        ("admin_dashboard_url", admin_url),
        ("organization_id", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
        ("branch_id", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
    ])
}

fn queue_row_status(db: &DbState, queue_id: i64) -> String {
    db.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT status FROM sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn counted_history_finishes_before_import_and_upgrades_once() {
    for mode in ["shared", "upgrade", "separate", "older"] {
        let db = fresh_test_db();
        let floor = "2026-02-16T16:00:00Z";
        let close = "2026-02-16T21:00:00Z";
        if mode == "upgrade" {
            let c = db.conn.lock().unwrap();
            db::set_setting(&c, "sync", "orders_open_from", floor).unwrap();
            db::set_setting(&c, "sync", "orders_closed_until", close).unwrap();
            assert!(order_import_floor(&c).is_none());
        }
        let mut first = serde_json::json!({
            "success":true, "open_day_from":floor, "open_day_closed_at":close,
            "total":1, "reports":[{"id":"own","branch_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "terminal_id":"terminal-cycle-test","report_data":{"closedOrderClientIds":["mine"]}}]
        });
        if mode != "older" {
            first["counted_total"] = (if mode == "separate" { 1 } else { 12 }).into();
            first["counted_orders"] = serde_json::json!({"closedOrderClientIds":["mine"],"closedOrderServerIds":["first"]});
        }
        let mut script = vec![("counted_offset=0".into(), first.to_string())];
        let shared = matches!(mode, "shared" | "upgrade");
        if shared {
            let mut second = first.clone();
            second["reports"] = serde_json::json!([]);
            second["counted_orders"] = serde_json::json!({"closedOrderClientIds":["peer"],"closedOrderServerIds":["uploaded"]});
            script.push(("counted_offset=10".into(), second.to_string()));
        }
        script.push((
            "/api/pos/terminal-recovery".into(),
            r#"{"success":true,"shifts":[]}"#.into(),
        ));
        let (url, server) = spawn_json_sequence_server(script);
        let _keys = cycle_test_keyring(&url);
        for _ in 0..2 {
            recover_order_close(&db, &url, "cycle-test-api-key")
                .await
                .unwrap();
        }
        server.join().unwrap();
        let c = db.conn.lock().unwrap();
        let sale = |id: &str, client: &str, amount: i64| {
            serde_json::json!({
                "id":id,"client_order_id":client,"status":"completed","items":[],"is_closed":false,
                "created_at":"2026-02-16T20:30:00Z","total_amount":amount
            })
        };
        assert!(remote_order_import_z_closed(
            &c,
            "own-id",
            &sale("own-id", "mine", 5)
        ));
        assert_eq!(
            remote_order_import_z_closed(&c, "uploaded", &sale("uploaded", "other", 12)),
            shared
        );
        for _ in 0..2 {
            assert!(
                apply_remote_orders_page(&c, vec![sale("a", "peer", 12), sale("b", "new", 9)])
                    .error
                    .is_none()
            );
        }
        assert_eq!(
            c.query_row("SELECT SUM(total_amount) FROM orders", [], |r| r
                .get::<_, f64>(0))
                .unwrap(),
            if shared { 9.0 } else { 21.0 }
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn counted_history_retries_failed_or_changed_peer_only_pages() {
    let db = fresh_test_db();
    let first = serde_json::json!({"success":true,"total":0,"reports":[],
        "open_day_from":"2026-02-16T16:00:00Z","counted_total":12,
        "counted_orders":{"closedOrderClientIds":[],"closedOrderServerIds":["first"]}});
    let mut second = first.clone();
    second["counted_orders"]["closedOrderClientIds"] = serde_json::json!(["peer"]);
    let mut script = Vec::new();
    for (key, value) in [
        ("success", Value::Bool(false)),
        ("counted_total", 13.into()),
        ("total", 1.into()),
        ("open_day_from", "2026-02-16T17:00:00Z".into()),
        ("counted_orders", Value::Null),
        ("success", Value::Bool(true)),
    ] {
        let mut next = second.clone();
        next[key] = value;
        script.push(("counted_offset=0".into(), first.to_string()));
        script.push(("counted_offset=10".into(), next.to_string()));
    }
    script.push((
        "/api/pos/terminal-recovery".into(),
        r#"{"success":true,"shifts":[]}"#.into(),
    ));
    let (url, server) = spawn_json_sequence_server(script);
    let _keys = cycle_test_keyring(&url);
    for _ in 0..5 {
        assert!(recover_order_close(&db, &url, "cycle-test-api-key")
            .await
            .is_err());
        assert!(order_import_floor(&db.conn.lock().unwrap()).is_none());
    }
    recover_order_close(&db, &url, "cycle-test-api-key")
        .await
        .unwrap();
    server.join().unwrap();
    let c = db.conn.lock().unwrap();
    assert!(order_import_floor(&c).is_some());
    assert!(counted_order(&c, "first", &Value::Null).unwrap());
    assert!(counted_order(&c, "peer", &Value::Null).unwrap());
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn w6x_reset_recovers_unmarked_membership_from_older_pages() {
    let db = fresh_test_db();
    let pages = [
        ("z2", serde_json::json!({})),
        (
            "z1",
            serde_json::json!({
        "closedOrderClientIds":["offline"],"closedOrderServerIds":["uploaded"]}),
        ),
    ];
    let (url, server) = spawn_json_sequence_server(
        pages
            .into_iter()
            .map(|(id, data)| {
                (
                    "/api/pos/z-report/history?".into(),
                    serde_json::json!({"success":true,"total":2,
            "open_day_from":"2026-02-16T16:00:00Z","open_day_closed_at":"2026-02-16T21:00:00Z",
            "reports":[{"id":id,"terminal_id":"terminal-cycle-test",
            "branch_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","report_data":data}]})
                    .to_string(),
                )
            })
            .chain(std::iter::once((
                "/api/pos/terminal-recovery".into(),
                r#"{"success":true,"shifts":[]}"#.into(),
            )))
            .collect(),
    );
    let _keys = cycle_test_keyring(&url);
    recover_order_close(&db, &url, "cycle-test-api-key")
        .await
        .unwrap();
    let c = db.conn.lock().unwrap();
    for (id, client, skip) in [
        ("new-id", "offline", true),
        ("uploaded", "other", true),
        ("new", "sale", false),
    ] {
        let order = serde_json::json!({"id":id,"client_order_id":client,"is_closed":false,"created_at":"2026-02-17T09:00:00Z"});
        assert_eq!(remote_order_import_z_closed(&c, id, &order), skip, "{id}");
    }
    server.join().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn w6x_reset_restores_active_repair_counters_once() {
    let db = fresh_test_db();
    set_sync_bootstrap_mode(&db, SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD).unwrap();
    let terminal = "terminal-cycle-test";
    let branch = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let org = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let shift = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let at = "2026-02-17T09:00:00Z";
    let active = serde_json::json!({"success":true,
        "terminal_unit":{"source_terminal_id":terminal,"owner_terminal_id":terminal,"owner_terminal_db_id":"owner"},
        "shifts":[{"id":shift,"staff_id":"cashier","role_type":"cashier","status":"active",
            "check_in_time":at,"organization_id":org,"branch_id":branch,"terminal_id":terminal,
            "owner_terminal_id":"owner","currency":"EUR","opening_cash_amount":100,
            "total_cash_sales":14,"total_card_sales":15,"total_sales_amount":29,"total_orders_count":2,
            "repair_projection_version":7,"repair_projection_updated_at":at,"repair_cash_sales":14,
            "repair_card_sales":15,"repair_tender_sales":29,"repair_orders_count":2}],
        "cash_drawer_sessions":[{"id":"active-drawer","staff_shift_id":shift,"cashier_id":"cashier",
            "organization_id":org,"branch_id":branch,"terminal_id":terminal,"owner_terminal_id":"owner",
            "opening_amount":100,"opened_at":at,"currency":"EUR","gift_funding_currency":null}]});
    let (url, server) = spawn_json_sequence_server(vec![
        (
            "/api/pos/z-report/history?".into(),
            serde_json::json!({"success":true,"total":0,"reports":[],
            "open_day_from":"2026-02-16T21:00:00Z","open_day_basis":"registration"})
            .to_string(),
        ),
        ("/api/pos/terminal-recovery".into(), active.to_string()),
    ]);
    let _keys = cycle_test_keyring(&url);
    for _ in 0..2 {
        recover_order_close(&db, &url, "cycle-test-api-key")
            .await
            .unwrap();
    }
    let c = db.conn.lock().unwrap();
    let totals: (i64,i64,f64,f64,f64,i64) = c.query_row("SELECT repair_projection_version,repair_orders_count,
        repair_tender_sales,repair_cash_sales,repair_card_sales,d.opening_amount_cents FROM staff_shifts s
        JOIN cash_drawer_sessions d ON d.staff_shift_id=s.id WHERE s.id=?1", [shift],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap();
    assert_eq!(totals, (7, 2, 29.0, 14.0, 15.0, 10000));
    server.join().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn w6_shared_history_separates_position_from_close_after_reset() {
    let db = fresh_test_db();
    set_sync_bootstrap_mode(&db, SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD).unwrap();
    let history = serde_json::json!({"success":true,"total":0,"reports":[],
        "open_day_from":"2026-02-16T16:00:00.000001Z","open_day_basis":"report",
        "open_day_closed_at":"2026-02-16T21:00:00Z"});
    let (url, server) = spawn_json_sequence_server(vec![
        ("/api/pos/z-report/history?".into(), history.to_string()),
        (
            "/api/pos/terminal-recovery".into(),
            r#"{"success":true,"shifts":[]}"#.into(),
        ),
    ]);
    let _keys = cycle_test_keyring(&url);
    recover_order_close(&db, &url, "cycle-test-api-key")
        .await
        .unwrap();
    server.join().unwrap();
    let c = db.conn.lock().unwrap();
    let mut orders = Vec::new();
    for (id, stamp) in [
        ("old", "16:00:00.000001"),
        ("late", "16:00:00.000002"),
        ("new", "21:00:01"),
        ("counted", "22:00:00"),
    ] {
        let mut order = serde_json::json!({"id":id,"client_order_id":id,"status":"completed","items":[],
            "created_at":format!("2026-02-16T{stamp}Z"),"total_amount":12,"is_closed":false});
        if id == "counted" {
            order["z_report_id"] = "earlier".into();
            order["z_report_terminal_id"] = "terminal-cycle-test".into();
        }
        orders.push(order);
    }
    for _ in 0..2 {
        assert!(apply_remote_orders_page(&c, orders.clone()).error.is_none());
    }
    assert_eq!(
        c.query_row("SELECT SUM(total_amount) FROM orders", [], |r| r
            .get::<_, f64>(0))
            .unwrap(),
        24.0
    );
    assert_eq!(
        db::get_setting(&c, "late_order", "late").as_deref(),
        Some("2026-02-16T16:00:00.000002Z")
    );
    assert!(db::get_setting(&c, "late_order", "new").is_none());
}

#[test]
fn w6_unknown_history_before_bootstrap_defers_an_unmarked_sale() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = fresh_test_db();
    let c = db.conn.lock().unwrap();
    let order = serde_json::json!({"id":"old","is_closed":false,"total_amount":12,
        "created_at":"2026-02-16T12:00:00Z"});
    assert!(materialize_remote_order(&c, &order).unwrap().is_none());
}

#[test]
fn w6_unknown_history_defers_direct_import_even_in_live_mode() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = fresh_test_db();
    let c = db.conn.lock().unwrap();
    db::set_setting(&c, "terminal", "terminal_id", "here").unwrap();
    db::set_setting(&c, "terminal", "branch_id", "branch-1").unwrap();
    db::set_setting(&c, "sync", "bootstrap_mode", SYNC_BOOTSTRAP_MODE_LIVE).unwrap();
    let row = serde_json::json!({"id":"old","is_closed":false,"total_amount":12,"created_at":"2026-02-16T12:00:00Z"});
    assert!(remote_order_import_z_closed(&c, "old", &row));
    assert!(materialize_remote_order(&c, &row).unwrap().is_none());
}

#[test]
fn w6x_returned_table_still_follows_a_move() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let c = db.conn.lock().unwrap();
    db::set_setting(&c, "sync", "orders_open_from", "2026-02-16T21:00:00Z").unwrap();
    db::set_setting(&c, "sync", "orders_closed_until", "2026-02-16T21:00:00Z").unwrap();
    c.execute_batch("INSERT INTO orders(id,supabase_id,items,total_amount,status,order_type,table_number,
        payment_status,sync_status,remote_version,created_at,updated_at)
        VALUES('local','remote','[]',12,'completed','dine-in','5','paid','synced',3,'2026-02-16T19:00:00Z','2026-02-17T10:00:00Z');
        INSERT INTO order_payments(id,order_id,method,amount,status,created_at,updated_at)
        VALUES('receipt','local','card',12,'completed','2026-02-17T10:00:00Z','2026-02-17T10:00:00Z');").unwrap();
    c.execute_batch("UPDATE order_payments SET status='refunded';
        INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,reason,created_at,updated_at)
        VALUES('return','receipt','local','refund',12,'','2026-02-17T10:00:30Z','2026-02-17T10:00:30Z');").unwrap();
    let row = serde_json::json!({"id":"remote","version":4,"status":"completed","order_type":"dine-in",
        "table_number":"4","payment_status":"paid","total_amount":12,"created_at":"2026-02-16T19:00:00Z",
        "updated_at":"2026-02-17T10:01:00Z"});
    assert!(apply_remote_orders_page(&c, vec![row]).error.is_none());
    assert_eq!(
        c.query_row(
            "SELECT table_number FROM orders WHERE id='local'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "4"
    );
}

#[test]
fn w6x_moved_table_keeps_discount_through_partial_replay() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let c = db.conn.lock().unwrap();
    db::set_setting(&c, "sync", "orders_open_from", "2026-02-16T21:00:00Z").unwrap();
    db::set_setting(&c, "sync", "orders_closed_until", "2026-02-16T21:00:00Z").unwrap();
    c.execute_batch("INSERT INTO orders(id,supabase_id,items,total_amount,status,order_type,table_number,
        payment_status,sync_status,remote_version,created_at,updated_at)
        VALUES('local','remote','[]',12,'completed','dine-in','5','paid','synced',3,'2026-02-16T19:00:00Z','2026-02-17T10:00:00Z');
        INSERT INTO order_payments(id,order_id,method,amount,status,created_at,updated_at)
        VALUES('receipt','local','card',12,'completed','2026-02-17T10:00:00Z','2026-02-17T10:00:00Z');").unwrap();
    let row = serde_json::json!({"id":"remote","version":4,"discount_amount":2,"discount_percentage":10,"status":"completed","order_type":"dine-in",
        "table_number":"4","payment_status":"paid","total_amount":12,"created_at":"2026-02-16T19:00:00Z",
        "updated_at":"2026-02-17T10:01:00Z"});
    assert!(apply_remote_orders_page(&c, vec![row.clone()])
        .error
        .is_none());
    assert_eq!(
        c.query_row(
            "SELECT table_number FROM orders WHERE id='local'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "4"
    );
    let mut replay = row;
    replay.as_object_mut().unwrap().remove("discount_amount");
    replay
        .as_object_mut()
        .unwrap()
        .remove("discount_percentage");
    replay["version"] = 5.into();
    assert!(apply_remote_orders_page(&c, vec![replay]).error.is_none());
    let amounts: (f64, i64, f64) = c
        .query_row(
            "SELECT discount_amount,discount_amount_cents,discount_percentage
        FROM orders WHERE id='local'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(amounts, (2.0, 200, 10.0));
}

#[test]
fn w6_settled_carried_table_follows_its_next_revision() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let c = db.conn.lock().unwrap();
    db::set_setting(&c, "sync", "orders_open_from", "2026-02-16T21:00:00Z").unwrap();
    db::set_setting(&c, "sync", "orders_closed_until", "2026-02-16T21:00:00Z").unwrap();
    c.execute_batch("INSERT INTO orders(id,supabase_id,items,total_amount,status,order_type,table_number,
        payment_status,sync_status,remote_version,created_at,updated_at)
        VALUES('local','remote','[]',12,'completed','dine-in','5','paid','synced',3,'2026-02-16T19:00:00Z','2026-02-17T10:00:00Z');
        INSERT INTO order_payments(id,order_id,method,amount,status,created_at,updated_at)
        VALUES('receipt','local','card',12,'completed','2026-02-17T10:00:00Z','2026-02-17T10:00:00Z');").unwrap();
    let row = serde_json::json!({"id":"remote","version":4,"status":"completed","order_type":"dine-in",
        "table_number":"4","payment_status":"paid","total_amount":12,"created_at":"2026-02-16T19:00:00Z",
        "updated_at":"2026-02-17T10:01:00Z"});
    assert!(apply_remote_orders_page(&c, vec![row]).error.is_none());
    assert_eq!(
        c.query_row(
            "SELECT table_number FROM orders WHERE id='local'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "4"
    );
}

#[test]
fn w6_nullable_platform_tip_survives_two_reads() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let c = db.conn.lock().unwrap();
    let mut row = b449_list_row_for_test();
    row["tip_amount"] = Value::Null;
    row["tip_amount_cents"] = Value::Null;
    row["ghost_metadata"]["food_delivery"]["tip"] = 1.25.into();
    for version in [1, 2] {
        row["version"] = version.into();
        assert!(apply_remote_orders_page(&c, vec![row.clone()])
            .error
            .is_none());
        assert_eq!(
            c.query_row("SELECT tip_amount_cents FROM orders", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            125
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn startup_and_realtime_pulls_after_reset_skip_unmarked_history() {
    let db = fresh_test_db();
    set_sync_bootstrap_mode(&db, SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD).unwrap();
    let history = serde_json::json!({"success":true,"total":1,"reports":[{
        "terminal_id":"terminal-cycle-test","branch_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        "period_end_at":"2026-02-16T20:00:00Z"
    }]});
    let mut script = vec![("/api/pos/z-report/history?".into(), history.to_string())];
    for day in [17, 18] {
        for page in 0..2 {
            let stamp = format!("2026-02-{day}T12:0{page}:00Z");
            let rows: Vec<_> = (0..150)
                .map(|i| {
                    serde_json::json!({
                        "id":format!("old-{page}-{i}"),"created_at":"2026-02-12T11:00:00Z",
                        "updated_at":stamp,"branch_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                        "status":"completed","payment_status":"paid","total_amount":12,
                        "is_closed":false,"items":[]
                    })
                })
                .collect();
            script.push((
                "/api/pos/orders/sync?".into(),
                serde_json::json!({
                    "orders":rows,"has_more":page==0,"sync_timestamp":stamp
                })
                .to_string(),
            ));
        }
    }
    let (url, server) = spawn_json_sequence_server(script);
    let _keys = cycle_test_keyring(&url);
    for _ in 0..2 {
        assert!(
            reconcile_remote_orders(&db, &url, "cycle-test-api-key", &NoopTerminalEventSink)
                .await
                .unwrap()
                .history_complete
        );
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    server.join().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn k2b_z_closeout_force_sync_pass_rejects_successful_incomplete_order_pull() {
    let (admin_url, seen) = spawn_routed_json_server(|request| {
        if request.starts_with("GET /api/pos/z-report/history?") {
            (
                200,
                r#"{"success":true,"total":0,"reports":[],"open_day_from":"2026-01-01T00:00:00Z","open_day_basis":"registration"}"#,
            )
        } else if request.starts_with("GET /api/pos/orders/sync") {
            (
                200,
                r#"{"orders":[],"has_more":true,"sync_timestamp":"2026-11-11T00:00:00Z"}"#,
            )
        } else if request.starts_with("GET /api/pos/payments") {
            (200, r#"{"payments":[],"has_more":false}"#)
        } else {
            (404, r#"{"error":"Not found"}"#)
        }
    });
    let _keyring = cycle_test_keyring(&admin_url);
    let db = fresh_test_db();
    let report = run_sync_cycle(&db, &NoopTerminalEventSink, true)
        .await
        .unwrap();
    assert!(report.orders_pull_incomplete, "{report:?}");
    assert!(report.pull_error.is_none(), "{report:?}");
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("GET /api/pos/orders/sync"))
            .count(),
        4
    );
    let sync_state = SyncState::new();
    let outcome = complete_native_forced_sync_tick(Z_CLOSEOUT_PARITY_SCOPE, || async {
        let incomplete = report.orders_pull_incomplete;
        let outcome = complete_native_background_sync_tick(
            RemoteAuthExecutionOutcome::Success(
                report.clone(),
                sync_state.begin_remote_auth_attempt().unwrap(),
            ),
            |_| async { ParitySyncExecutionOutcome::Complete(empty_parity_summary()) },
        )
        .await;
        (outcome, incomplete, false)
    })
    .await;
    assert_eq!(
        force_sync_pass_result(outcome),
        Err(REMOTE_PULL_FAILED.into())
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn sync_cycle_sends_queued_rows_when_the_order_pull_answers_500() {
    let (admin_url, seen) = spawn_routed_json_server(|request_line| {
        if request_line.starts_with("GET /api/pos/z-report/history?") {
            (
                200,
                r#"{"success":true,"total":0,"reports":[],"open_day_from":"2026-01-01T00:00:00Z","open_day_basis":"registration"}"#,
            )
        } else if request_line.starts_with("GET /api/pos/orders/sync") {
            (500, r#"{"success":false,"error":"Internal server error"}"#)
        } else if request_line.starts_with("POST /api/pos/orders ") {
            (200, r#"{"data":{"id":"remote-ord-cycle"}}"#)
        } else if request_line.starts_with("GET /api/pos/payments") {
            (200, r#"{"success":true,"payments":[],"has_more":false}"#)
        } else {
            (404, r#"{"success":false,"error":"Not found"}"#)
        }
    });
    let _keyring = cycle_test_keyring(&admin_url);
    let db = fresh_test_db();
    let queue_id = seed_queued_order_for_cycle(&db);

    let report = run_sync_cycle(&db, &NoopTerminalEventSink, true)
        .await
        .expect("a failed order pull no longer fails the cycle");

    let pull_error = report
        .pull_error
        .as_deref()
        .expect("the failed pull is reported");
    assert!(pull_error.starts_with("orders: "), "{pull_error}");
    assert!(pull_error.contains("(HTTP 500)"), "{pull_error}");
    assert!(report.synced >= 1, "{report:?}");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("POST /api/pos/orders ")),
        "the queued order was sent"
    );
    assert_eq!(queue_row_status(&db, queue_id), "synced");
    // A failed catch-up never leaves the bootstrap mode it is in.
    assert_eq!(get_sync_bootstrap_mode(&db), SYNC_BOOTSTRAP_MODE_LIVE);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn sync_cycle_order_pull_failure_while_bootstrapping_still_holds_the_queue() {
    let (admin_url, seen) = spawn_routed_json_server(|request_line| {
        if request_line.starts_with("GET /api/pos/z-report/history?") {
            (
                200,
                r#"{"success":true,"total":0,"reports":[],"open_day_from":"2026-01-01T00:00:00Z","open_day_basis":"registration"}"#,
            )
        } else if request_line.starts_with("GET /api/pos/orders/sync") {
            (500, r#"{"success":false,"error":"Internal server error"}"#)
        } else {
            (404, r#"{"success":false,"error":"Not found"}"#)
        }
    });
    let _keyring = cycle_test_keyring(&admin_url);
    let db = fresh_test_db();
    let queue_id = seed_queued_order_for_cycle(&db);
    set_sync_bootstrap_mode(&db, SYNC_BOOTSTRAP_MODE_REMOTE_REBUILD).unwrap();

    let error = run_sync_cycle(&db, &NoopTerminalEventSink, true)
        .await
        .expect_err("the order pull still gates a bootstrapping till");
    assert!(error.contains("(HTTP 500)"), "{error}");
    assert!(!seen
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.starts_with("POST /api/pos/orders ")));
    assert_eq!(queue_row_status(&db, queue_id), "pending");
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn refusal_then_same_terminal_rekey_resumes_original_sync_and_heartbeat_tasks() {
    static PULLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (url, _) = spawn_routed_json_server(|line| {
        if line.starts_with("GET /api/pos/orders/sync") {
            match PULLS.fetch_add(1, Ordering::SeqCst) {
                0 => (
                    200,
                    r#"{"orders":[{"id":"incoming-1","order_number":"IN-1","status":"pending",
                    "items":[{"name":"Tea","quantity":1,"price":3}],"total_amount":3,
                    "created_at":"2026-10-21T08:01:00Z","updated_at":"2026-10-21T08:01:00Z"}],
                    "has_more":false,"sync_timestamp":"2026-10-21T08:01:00Z"}"#,
                ),
                1 => (
                    401,
                    r#"{"success":false,"code":"invalid_terminal_api_key","error":"Invalid terminal API key"}"#,
                ),
                _ => (
                    200,
                    r#"{"orders":[{"id":"incoming-2","order_number":"IN-2","status":"pending",
                    "items":[{"name":"Tea","quantity":1,"price":3}],"total_amount":3,
                    "created_at":"2026-10-21T08:02:00Z","updated_at":"2026-10-21T08:02:00Z"}],
                    "has_more":false,"sync_timestamp":"2026-10-21T08:02:00Z"}"#,
                ),
            }
        } else if line.starts_with("GET /api/pos/payments") {
            (200, r#"{"payments":[],"has_more":false}"#)
        } else {
            (200, r#"{"success":true,"total":0,"reports":[]}"#)
        }
    });
    let _keys = cycle_test_keyring(&url);
    let db = test_db();
    seed_active_cashier(
        &db,
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        "terminal-cycle-test",
    );
    set_terminal_setting(&db, "terminal_id", "terminal-cycle-test");
    db::set_setting(
        &db.conn.lock().unwrap(),
        "sync",
        "orders_since",
        "2026-10-21T08:00:00Z",
    )
    .unwrap();
    let state = SyncState::new();
    let incoming = || {
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE supabase_id IN ('incoming-1','incoming-2')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    let pull = || run_sync_cycle_with_auth_guard(&db, &state, &NoopTerminalEventSink, "sync_loop");
    assert!(matches!(
        pull().await,
        RemoteAuthExecutionOutcome::Success(..)
    ));
    assert_eq!(incoming(), 1);
    let old_heartbeat = state.begin_remote_auth_attempt().unwrap();
    let tick = complete_native_background_sync_tick(pull().await, |_| async {
        panic!("a refused pull must not replay")
    })
    .await;
    assert!(matches!(tick, NativeSyncTickOutcome::Paused(_)));
    assert!(matches!(
        pull().await,
        RemoteAuthExecutionOutcome::Paused(_)
    ));
    assert!(!send_terminal_heartbeat_now(&db, &state).await.unwrap());
    assert_eq!(PULLS.load(Ordering::SeqCst), 2);

    replace_cycle_credential(&db, &url);
    state.clear_remote_auth_pause();
    assert!(!state.clear_remote_auth_pause_if_current(old_heartbeat));
    let refusal = || {
        let mut summary = empty_parity_summary();
        summary.auth_outcome = Some(sync_queue::ParityAuthOutcome::HardTerminalAuth {
            code: ParityTerminalAuthCode::TerminalInactive,
            terminal_active: Some(false),
        });
        summary
    };
    assert!(matches!(
        classify_safe_parity_summary(
            old_heartbeat.revision,
            &state,
            &NoopTerminalEventSink,
            "sync_loop",
            refusal()
        ),
        ParitySyncExecutionOutcome::Failed("REMOTE_AUTH_REVISION_CHANGED")
    ));
    assert!(!state.is_remote_auth_paused());
    assert!(
        send_terminal_heartbeat_with_sender(&db, &state, true, |_| async {
            Ok(serde_json::json!({"success":true}))
        })
        .await
        .unwrap()
    );
    assert!(matches!(
        pull().await,
        RemoteAuthExecutionOutcome::Success(..)
    ));
    assert_eq!(incoming(), 2);
    assert_eq!(PULLS.load(Ordering::SeqCst), 3);
    assert!(matches!(
        classify_safe_parity_summary(
            state.remote_auth_revision(),
            &state,
            &NoopTerminalEventSink,
            "sync_loop",
            refusal()
        ),
        ParitySyncExecutionOutcome::Paused(_)
    ));
    assert!(state.is_remote_auth_paused());
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn refused_pull_pauses_without_replaying_the_queued_sale() {
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (admin_url, seen) = spawn_routed_json_server(|request_line| {
        if request_line.starts_with("GET /api/pos/z-report/history?") {
            (
                200,
                r#"{"success":true,"total":0,"reports":[],"open_day_from":"2026-01-01T00:00:00Z","open_day_basis":"registration"}"#,
            )
        } else if request_line.starts_with("GET /api/pos/orders/sync") {
            (
                401,
                r#"{"success":false,"code":"invalid_terminal_api_key","error":"Invalid terminal API key"}"#,
            )
        } else if request_line.starts_with("GET /api/pos/payments") {
            (200, r#"{"success":true,"payments":[],"has_more":false}"#)
        } else {
            (404, r#"{"success":false,"error":"Not found"}"#)
        }
    });
    let _keyring = cycle_test_keyring(&admin_url);
    let db = fresh_test_db();
    let queue_id = seed_queued_order_for_cycle(&db);

    let state = SyncState::new();
    let parity_calls = std::sync::atomic::AtomicUsize::new(0);
    let outcome = complete_native_background_sync_tick(
        run_sync_cycle_with_auth_guard(&db, &state, &NoopTerminalEventSink, "sync_loop").await,
        |_auth_attempt| async {
            parity_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ParitySyncExecutionOutcome::Complete(empty_parity_summary())
        },
    )
    .await;
    assert!(
        matches!(outcome, NativeSyncTickOutcome::Paused(_)),
        "{outcome:?}"
    );
    assert!(state.is_remote_auth_paused());
    let requests = seen.lock().unwrap();
    assert!(requests
        .iter()
        .any(|line| line.starts_with("GET /api/pos/orders/sync")));
    assert!(!requests.iter().any(|line| line.starts_with("POST ")));
    assert_eq!(queue_row_status(&db, queue_id), "pending");
    assert_eq!(parity_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn test_requeue_failed_payment_adjustments_blocked_by_missing_endpoint_404() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (12.0/2.0 → 1200/200).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-adj-requeue', '[]', 12.0, 1200, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-adj-requeue', 'ord-adj-requeue', 'cash', 12.0, 1200, 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                sync_state, sync_retry_count, sync_last_error, sync_next_retry_at, created_at, updated_at
             ) VALUES (
                'adj-404', 'pay-adj-requeue', 'ord-adj-requeue', 'refund', 2.0, 200, 'Missing endpoint',
                'failed', 5, 'HTTP 404 /api/pos/payments/adjustments/sync not found', datetime('now', '+10 minutes'), datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error, next_retry_at
             ) VALUES (
                'payment_adjustment', 'adj-404', 'insert', '{}', 'adjustment:adj-404',
                'failed', 5, 5, 'Sync failed: POST /api/pos/payments/adjustments/sync returned HTTP 404 endpoint not found', datetime('now', '+10 minutes')
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let requeued = requeue_failed_adjustment_missing_endpoint_rows(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_status, queue_retry_count, queue_error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, retry_count, last_error
                 FROM sync_queue
                 WHERE entity_type = 'payment_adjustment' AND entity_id = 'adj-404'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let (adjustment_state, adjustment_retry_count, adjustment_error): (
        String,
        i64,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT sync_state, sync_retry_count, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'adj-404'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(queue_retry_count, 0);
    assert_eq!(queue_error, None);
    assert_eq!(adjustment_state, "pending");
    assert_eq!(adjustment_retry_count, 0);
    assert_eq!(adjustment_error, None);
}

#[test]
fn test_requeue_failed_payment_adjustments_blocked_by_legacy_validation_payload() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (12.0/10.9 → 1200/1090).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-adj-legacy', '[]', 12.0, 1200, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-adj-legacy', 'ord-adj-legacy', 'card', 12.0, 1200, 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                sync_state, sync_retry_count, sync_last_error, sync_next_retry_at, created_at, updated_at
             ) VALUES (
                'adj-legacy', 'pay-adj-legacy', 'ord-adj-legacy', 'refund', 10.9, 1090, 'Legacy payload',
                'failed', 5, 'Validation failed (HTTP 400): [{\"field\":\"staff_id\",\"message\":\"Invalid uuid\"},{\"field\":\"remote_payment_id\",\"message\":\"Expected string, received null\"},{\"field\":\"canonical_payment_id\",\"message\":\"Expected string, received null\"}]', datetime('now', '+10 minutes'), datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error, next_retry_at
             ) VALUES (
                'payment_adjustment', 'adj-legacy', 'insert',
                '{\"staffId\":\"admin-user\",\"staffShiftId\":\"a027f49e-ebe2-45f4-b444-eff5ecc10cce\"}',
                'adjustment:adj-legacy',
                'failed', 5, 5,
                'Validation failed (HTTP 400): [{\"field\":\"staff_id\",\"message\":\"Invalid uuid\"},{\"field\":\"remote_payment_id\",\"message\":\"Expected string, received null\"},{\"field\":\"canonical_payment_id\",\"message\":\"Expected string, received null\"}]',
                datetime('now', '+10 minutes')
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let requeued = requeue_failed_adjustment_legacy_validation_rows(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_status, queue_retry_count, queue_error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, retry_count, last_error
                 FROM sync_queue
                 WHERE entity_type = 'payment_adjustment' AND entity_id = 'adj-legacy'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let (adjustment_state, adjustment_retry_count, adjustment_error): (
        String,
        i64,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT sync_state, sync_retry_count, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'adj-legacy'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(queue_retry_count, 0);
    assert_eq!(queue_error, None);
    assert_eq!(adjustment_state, "pending");
    assert_eq!(adjustment_retry_count, 0);
    assert_eq!(adjustment_error, None);
}

#[test]
fn test_retry_financial_queue_item_resets_adjustment_sync_state() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (8.0/2.0 → 800/200).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-adj-retry', '[]', 8.0, 800, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-adj-retry', 'ord-adj-retry', 'cash', 8.0, 800, 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                sync_state, sync_retry_count, sync_last_error, sync_next_retry_at, created_at, updated_at
             ) VALUES (
                'adj-retry', 'pay-adj-retry', 'ord-adj-retry', 'refund', 2.0, 200, 'Retry me',
                'failed', 4, 'Validation failed', datetime('now', '+5 minutes'), datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error, next_retry_at
             ) VALUES (
                'payment_adjustment', 'adj-retry', 'insert', '{}', 'adjustment:adj-retry',
                'failed', 4, 5, 'Validation failed', datetime('now', '+5 minutes')
             )",
        [],
    )
    .unwrap();
    let queue_id: i64 = conn
        .query_row(
            "SELECT id FROM sync_queue
                 WHERE entity_type = 'payment_adjustment' AND entity_id = 'adj-retry'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    retry_financial_queue_item(&db, queue_id).unwrap();

    let conn = db.conn.lock().unwrap();
    let (queue_status, queue_retry_count): (String, i64) = conn
        .query_row(
            "SELECT status, retry_count
                 FROM sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let (adjustment_state, adjustment_retry_count, adjustment_error): (
        String,
        i64,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT sync_state, sync_retry_count, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'adj-retry'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(queue_retry_count, 0);
    assert_eq!(adjustment_state, "pending");
    assert_eq!(adjustment_retry_count, 0);
    assert_eq!(adjustment_error, None);
}

#[test]
fn test_repair_orphaned_financial_queue_items_rewrites_adjustment_order_reference() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (8.0/2.0 → 800/200).
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
                'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
                '[]',
                8.0, 800,
                'completed',
                'synced',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'cccccccc-cccc-4ccc-8ccc-cccccccccccc',
                'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
                'cash',
                8.0, 800,
                'completed',
                'synced',
                'applied',
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                sync_state, sync_retry_count, sync_last_error, sync_next_retry_at, created_at, updated_at
             ) VALUES (
                'dddddddd-dddd-4ddd-8ddd-dddddddddddd',
                'cccccccc-cccc-4ccc-8ccc-cccccccccccc',
                'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
                'refund',
                2.0, 200,
                'Repair me',
                'failed',
                4,
                'Order not found (HTTP 404)',
                datetime('now', '+5 minutes'),
                datetime('now'),
                datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error, next_retry_at
             ) VALUES (
                'payment_adjustment',
                'dddddddd-dddd-4ddd-8ddd-dddddddddddd',
                'insert',
                '{\"paymentId\":\"cccccccc-cccc-4ccc-8ccc-cccccccccccc\",\"orderId\":\"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\",\"adjustmentType\":\"refund\",\"amount\":2,\"reason\":\"Repair me\"}',
                'adjustment:dddddddd-dddd-4ddd-8ddd-dddddddddddd',
                'failed',
                4,
                5,
                'Order not found (HTTP 404)',
                datetime('now', '+5 minutes')
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let stats = runtime
        .block_on(repair_orphaned_financial_queue_items(
            &db,
            "https://admin.example",
            "test-api-key",
        ))
        .unwrap();

    assert_eq!(
        stats,
        OrphanedFinancialRepairStats {
            repaired: 1,
            requeued: 1,
            skipped: 0,
        }
    );

    let conn = db.conn.lock().unwrap();
    let (queue_status, queue_retry_count, payload): (String, i64, String) = conn
        .query_row(
            "SELECT status, retry_count, payload
                 FROM sync_queue
                 WHERE entity_type = 'payment_adjustment'
                   AND entity_id = 'dddddddd-dddd-4ddd-8ddd-dddddddddddd'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let (adjustment_state, adjustment_retry_count, adjustment_error): (
        String,
        i64,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT sync_state, sync_retry_count, sync_last_error
                 FROM payment_adjustments
                 WHERE id = 'dddddddd-dddd-4ddd-8ddd-dddddddddddd'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let payload_json: Value = serde_json::from_str(&payload).unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(queue_retry_count, 0);
    assert_eq!(adjustment_state, "pending");
    assert_eq!(adjustment_retry_count, 0);
    assert_eq!(adjustment_error, None);
    assert_eq!(
        payload_json.get("orderId").and_then(Value::as_str),
        Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
    );
    assert_eq!(
        payload_json.get("clientOrderId").and_then(Value::as_str),
        Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
    );
}

#[test]
fn test_reconcile_promotes_driver_earnings_when_order_syncs_even_if_shift_is_pending() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // W4e Step 0: dual-populate (6.4 → 640).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-driver', '[]', 6.4, 640, 'delivered', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES (
                 'driver_earning', 'earning-driver', 'create',
                 '{\"id\":\"earning-driver\",\"order_id\":\"ord-driver\",\"staff_shift_id\":\"shift-pending\"}',
                 'driver:earning-driver',
                 'deferred',
                 'Order not yet synced'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 0);

    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders
             SET supabase_id = 'remote-order-driver',
                 sync_status = 'synced'
             WHERE id = 'ord-driver'",
        [],
    )
    .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 1);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'earning-driver'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}

#[test]
fn test_reconcile_financials_keeps_shift_bound_items_waiting_for_shift_sync() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, last_error)
             VALUES (
                 'shift_expense', 'expense-driver', 'create',
                 '{\"shiftId\":\"shift-waiting\",\"staffShiftId\":\"shift-waiting\"}',
                 'expense:shift-waiting',
                 'deferred',
                 'Parent shift not yet synced'
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-waiting', 'staff-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 0);

    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE staff_shifts
             SET sync_status = 'synced'
             WHERE id = 'shift-waiting'",
        [],
    )
    .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 1);

    let conn = db.conn.lock().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'expense-driver'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}

#[test]
fn test_reconcile_financials_promotes_shift_expense_delete_after_parent_shift_sync() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'shift_expense',
                'expense-delete-waiting',
                'delete',
                '{\"expenseId\":\"expense-delete-waiting\",\"shiftId\":\"shift-delete-waiting\",\"staffShiftId\":\"shift-delete-waiting\",\"branchId\":\"branch-1\",\"deletedAt\":\"2026-03-26T10:00:00Z\"}',
                'expense-delete-waiting:delete',
                'deferred',
                'Parent shift not yet synced'
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-delete-waiting', 'staff-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 0);

    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE staff_shifts
             SET sync_status = 'synced'
             WHERE id = 'shift-delete-waiting'",
        [],
    )
    .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 1);

    let conn = db.conn.lock().unwrap();
    let (status, operation): (String, String) = conn
        .query_row(
            "SELECT status, operation
                 FROM sync_queue
                 WHERE entity_type = 'shift_expense' AND entity_id = 'expense-delete-waiting'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(operation, "delete");
}

#[test]
fn test_reconcile_staff_payment_requeues_missing_parent_shift_queue_row() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-parent-payment', 'cashier-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'staff_payment',
                'payment-parent-blocked',
                'insert',
                '{\"cashierShiftId\":\"shift-parent-payment\",\"amount\":20}',
                'payment-parent-blocked:insert',
                'deferred',
                'Waiting for cashier shift sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 0);

    let conn = db.conn.lock().unwrap();
    let shift_queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-parent-payment'
                 ORDER BY id DESC
                 LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let child_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'staff_payment' AND entity_id = 'payment-parent-blocked'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(shift_queue_status, "pending");
    assert_eq!(child_status, "deferred");
}

#[test]
fn test_reconcile_shift_expense_requeues_missing_parent_shift_queue_row() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-parent-expense', 'cashier-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'shift_expense',
                'expense-parent-blocked',
                'insert',
                '{\"shiftId\":\"shift-parent-expense\",\"amount\":10}',
                'expense-parent-blocked:insert',
                'deferred',
                'Waiting for cashier shift sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 0);

    let conn = db.conn.lock().unwrap();
    let shift_queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-parent-expense'
                 ORDER BY id DESC
                 LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let child_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'shift_expense' AND entity_id = 'expense-parent-blocked'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(shift_queue_status, "pending");
    assert_eq!(child_status, "deferred");
}

#[test]
fn test_reconcile_failed_shift_bound_financials_recovers_retryable_parent_shift_blocker() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-parent-retryable-failed-child', 'cashier-1', 'cashier', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error
             ) VALUES (
                 'shift', 'shift-parent-retryable-failed-child', 'insert', '{}', 'shift-parent-retryable-failed-child:open',
                 'failed', 3, 5, 'Network error while syncing shift'
             )",
            [],
        )
        .unwrap();
    // W4e Step 0: dual-populate shift_expenses.amount + amount_cents (10.0 → 1000).
    conn.execute(
            "INSERT INTO shift_expenses (
                 id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents, description,
                 sync_status, created_at, updated_at
             ) VALUES (
                 'expense-failed-recovery', 'shift-parent-retryable-failed-child', 'cashier-1', 'branch-1', 'other', 10.0, 1000, 'Test expense',
                 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
             ) VALUES (
                'shift_expense', 'expense-failed-recovery', 'insert',
                '{\"shiftId\":\"shift-parent-retryable-failed-child\",\"amount\":10}',
                'expense-failed-recovery:insert',
                'failed', 5, 5, 'Parent shift sync failed temporarily'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let recovered = reconcile_failed_shift_bound_financials(&db).unwrap();
    assert_eq!(recovered, 1);

    let conn = db.conn.lock().unwrap();
    let (shift_queue_status, shift_sync_status): (String, String) = conn
            .query_row(
                "SELECT
                    (SELECT status FROM sync_queue WHERE entity_type = 'shift' AND entity_id = 'shift-parent-retryable-failed-child' ORDER BY id DESC LIMIT 1),
                    (SELECT sync_status FROM staff_shifts WHERE id = 'shift-parent-retryable-failed-child')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    let (child_status, child_error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'shift_expense' AND entity_id = 'expense-failed-recovery'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let local_expense_sync_status: String = conn
        .query_row(
            "SELECT sync_status
                 FROM shift_expenses
                 WHERE id = 'expense-failed-recovery'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(shift_queue_status, "pending");
    assert_eq!(shift_sync_status, "pending");
    assert_eq!(child_status, "deferred");
    assert_eq!(
        child_error.as_deref(),
        Some("Waiting for cashier shift sync")
    );
    assert_eq!(local_expense_sync_status, "pending");
}

#[test]
fn test_reconcile_financials_keeps_child_blocked_when_parent_shift_failure_is_permanent() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-parent-permanent', 'cashier-1', 'cashier', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, last_error
             ) VALUES (
                 'shift', 'shift-parent-permanent', 'insert', '{}', 'shift-parent-permanent:open',
                 'failed', 5, 'Validation failed: branch access denied'
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES (
                'staff_payment',
                'payment-permanent-blocked',
                'insert',
                '{\"cashierShiftId\":\"shift-parent-permanent\",\"amount\":20}',
                'payment-permanent-blocked:insert',
                'deferred',
                'Waiting for cashier shift sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let promoted = reconcile_deferred_financials(&db).unwrap();
    assert_eq!(promoted, 0);

    let conn = db.conn.lock().unwrap();
    let (child_status, child_error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'staff_payment' AND entity_id = 'payment-permanent-blocked'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let shift_queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-parent-permanent'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(child_status, "deferred");
    assert_eq!(
        child_error.as_deref(),
        Some("Cashier shift sync needs attention")
    );
    assert_eq!(shift_queue_status, "failed");
}

#[test]
fn test_reconcile_failed_shift_bound_financials_keeps_failed_child_blocked_for_permanent_parent() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-parent-permanent-failed-child', 'cashier-1', 'cashier', datetime('now'), 'active', 'failed', datetime('now'), datetime('now')
             )",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key,
                 status, retry_count, max_retries, last_error
             ) VALUES (
                 'shift', 'shift-parent-permanent-failed-child', 'insert', '{}', 'shift-parent-permanent-failed-child:open',
                 'failed', 5, 5, 'Validation failed: branch access denied'
             )",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, last_error
             ) VALUES (
                'staff_payment', 'payment-failed-permanent-parent', 'insert',
                '{\"cashierShiftId\":\"shift-parent-permanent-failed-child\",\"amount\":20}',
                'payment-failed-permanent-parent:insert',
                'failed', 5, 5, 'Parent shift sync failed'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let recovered = reconcile_failed_shift_bound_financials(&db).unwrap();
    assert_eq!(recovered, 0);

    let conn = db.conn.lock().unwrap();
    let (child_status, child_error): (String, Option<String>) = conn
            .query_row(
                "SELECT status, last_error
                 FROM sync_queue
                 WHERE entity_type = 'staff_payment' AND entity_id = 'payment-failed-permanent-parent'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    let shift_queue_status: String = conn
        .query_row(
            "SELECT status
                 FROM sync_queue
                 WHERE entity_type = 'shift' AND entity_id = 'shift-parent-permanent-failed-child'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(child_status, "failed");
    assert_eq!(
        child_error.as_deref(),
        Some("Cashier shift sync needs attention")
    );
    assert_eq!(shift_queue_status, "failed");
}

#[test]
fn test_promote_payments_for_order_inline() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();

    // Insert an order — W4e Step 0: dual-populate (25.0/15.0/10.0 → 2500/1500/1000).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-b', '[]', 25.0, 2500, 'completed', 'synced', 'sup-456', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

    // Insert 2 payments in waiting_parent state
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-b1', 'ord-b', 'cash', 15.0, 1500, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-b2', 'ord-b', 'card', 10.0, 1000, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();

    // Insert deferred sync_queue entries
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment', 'pay-b1', 'insert', '{}', 'payment:pay-b1', 'deferred')",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('payment', 'pay-b2', 'insert', '{}', 'payment:pay-b2', 'deferred')",
            [],
        )
        .unwrap();

    // Inline promote
    promote_payments_for_order(&conn, "ord-b");

    // Verify both promoted
    let s1: String = conn
        .query_row(
            "SELECT sync_state FROM order_payments WHERE id = 'pay-b1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let s2: String = conn
        .query_row(
            "SELECT sync_state FROM order_payments WHERE id = 'pay-b2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(s1, "pending");
    assert_eq!(s2, "pending");

    // Verify sync_queue promoted
    let sq1: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'pay-b1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let sq2: String = conn
        .query_row(
            "SELECT status FROM sync_queue WHERE entity_id = 'pay-b2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sq1, "pending");
    assert_eq!(sq2, "pending");
}

#[test]
fn test_has_outstanding_local_order_queue_picks_up_active_parity_queue_rows() {
    // Original version of this test inserted into the legacy
    // `sync_queue` table with status='queued_remote'. That contract no
    // longer exists: the active queue is `parity_sync_queue` with
    // statuses ('pending', 'processing', 'failed', 'conflict'). The
    // intent — "the helper detects outstanding local queue items for
    // the order, ignores other orders" — is preserved here against
    // the live table.
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status
             ) VALUES (
                 'queue-ord-queued', 'orders', 'ord-queued', 'UPDATE', '{}', 'org-test',
                 datetime('now'), 0, 1000, 1, 'orders', 'server-wins', 1, 'pending'
             )",
        [],
    )
    .unwrap();

    assert!(has_outstanding_local_order_queue(&conn, "ord-queued"));
    assert!(!has_outstanding_local_order_queue(&conn, "ord-missing"));
}

#[test]
fn order_update_replay_blockers_are_requeued_without_touching_other_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-order-replay-blocked', 'orders', 'ord-replay-blocked', 'UPDATE',
                 '{\"status\":\"completed\"}', 'org-test', datetime('now'), 7, 60000,
                 1, 'orders', 'server-wins', 1, 'failed',
                 'HTTP 500: {\"success\":false,\"error\":\"Failed to update order\"}'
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
                 'queue-payment-unchanged', 'payments', 'pay-unchanged', 'INSERT',
                 '{}', 'org-test', datetime('now'), 3, 1000,
                 1, 'payment', 'server-wins', 1, 'conflict',
                 'Waiting for parent order update sync'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let requeued = requeue_order_update_replay_blockers(&db).unwrap();
    assert_eq!(requeued, 1);

    let conn = db.conn.lock().unwrap();
    let (order_status, order_attempts, order_error, payment_status): (
            String,
            i64,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT
                    (SELECT status FROM parity_sync_queue WHERE id = 'queue-order-replay-blocked'),
                    (SELECT attempts FROM parity_sync_queue WHERE id = 'queue-order-replay-blocked'),
                    (SELECT error_message FROM parity_sync_queue WHERE id = 'queue-order-replay-blocked'),
                    (SELECT status FROM parity_sync_queue WHERE id = 'queue-payment-unchanged')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

    assert_eq!(order_status, "pending");
    assert_eq!(order_attempts, 0);
    assert!(order_error.is_none());
    assert_eq!(payment_status, "conflict");
}

#[test]
fn manual_order_update_replay_preserves_the_stored_edit() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'ord-manual-replay', 'ORD-MANUAL-REPLAY',
                 '[{\"menu_item_id\":null,\"name\":\"Manual item\",\"quantity\":2,\"unit_price\":11,\"total_price\":22}]',
                 22.0, 2200, 'pending', 'pending', 'synced', datetime('now'), datetime('now')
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
                 'queue-manual-order-replay', 'orders', 'ord-manual-replay', 'UPDATE',
                 '{\"orderId\":\"ord-manual-replay\",\"status\":\"pending\",\"totalAmount\":22,\"subtotal\":22,\"items\":[{\"menu_item_id\":null,\"quantity\":2,\"unit_price\":11}]}',
                 'org-test', datetime('now'), 7, 60000, 1, 'orders', 'server-wins', 1, 'failed',
                 'HTTP 500: {\"success\":false,\"error\":\"Failed to update order\"}'
             )",
            [],
        )
        .unwrap();

    let original: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id='queue-manual-order-replay'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);
    requeue_order_update_replay_blockers(&db).unwrap();
    let conn = db.conn.lock().unwrap();

    let (status, attempts, error, data): (String, i64, Option<String>, String) = conn
        .query_row(
            "SELECT status, attempts, error_message, data
                 FROM parity_sync_queue
                 WHERE id = 'queue-manual-order-replay'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert!(error.is_none());
    assert_eq!(data, original);
}

#[test]
fn settled_table_session_close_blockers_are_force_requeued_for_repair() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status, error_message
             ) VALUES (
                 'queue-table-close-blocked', 'restaurant_table_sessions', 'session-paid-local', 'UPDATE',
                 '{\"action\":\"close\",\"status\":\"closed\",\"release_status\":\"cleaning\",\"client_event_id\":\"table-close-session-paid-local\"}',
                 'org-test', datetime('now'), 50, 60000, 1, 'orders',
                 'server-wins', 1, 4, 'conflict',
                 'Deferred too many times (50x \"Waiting for table payment sync\"); escalated to conflict'
             )",
            [],
        )
        .unwrap();

    let requeued = force_requeue_settled_table_session_close_rows(&conn).unwrap();
    assert_eq!(requeued, 1);

    let (status, attempts, error, next_retry_at, retry_delay_ms, generation, data): (
            String,
            i64,
            Option<String>,
            Option<String>,
            i64,
            i64,
            String,
        ) = conn
            .query_row(
                "SELECT status, attempts, error_message, next_retry_at, retry_delay_ms, claim_generation, data
                 FROM parity_sync_queue
                 WHERE id = 'queue-table-close-blocked'",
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
                    ))
                },
            )
            .unwrap();
    let payload: Value = serde_json::from_str(&data).unwrap();

    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert!(error.is_none());
    assert!(next_retry_at.is_none());
    assert_eq!(retry_delay_ms, 1000);
    assert_eq!(generation, 5);
    assert_eq!(payload.get("force").and_then(Value::as_bool), Some(true));
}

#[test]
fn failed_order_insert_parent_blockers_are_requeued_before_child_repairs() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-order-insert-parent-blocked', 'orders', 'ord-parent-blocked', 'INSERT',
                 '{\"orderId\":\"ord-parent-blocked\",\"customerId\":\"cust-remote\"}', 'org-test',
                 datetime('now'), 50, 60000, 1, 'orders', 'server-wins', 1, 'failed',
                 'HTTP 500: {\"success\":false,\"error\":\"Failed to create order\",\"details\":\"Customer not found in organization\"}'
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
                 'queue-order-update-parent-wait', 'orders', 'ord-parent-blocked', 'UPDATE',
                 '{\"orderId\":\"ord-parent-blocked\",\"status\":\"delivered\"}', 'org-test',
                 datetime('now'), 50, 60000, 1, 'orders', 'server-wins', 1, 'conflict',
                 'Deferred too many times (50x \"Waiting for parent order sync\"); escalated to conflict'
             )",
            [],
        )
        .unwrap();

    let requeued = requeue_failed_order_insert_parent_blockers(&conn).unwrap();
    assert_eq!(requeued, 1);

    let (insert_status, insert_attempts, insert_error, update_status): (
            String,
            i64,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT
                    (SELECT status FROM parity_sync_queue WHERE id = 'queue-order-insert-parent-blocked'),
                    (SELECT attempts FROM parity_sync_queue WHERE id = 'queue-order-insert-parent-blocked'),
                    (SELECT error_message FROM parity_sync_queue WHERE id = 'queue-order-insert-parent-blocked'),
                    (SELECT status FROM parity_sync_queue WHERE id = 'queue-order-update-parent-wait')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

    assert_eq!(insert_status, "pending");
    assert_eq!(insert_attempts, 0);
    assert!(insert_error.is_none());
    assert_eq!(update_status, "conflict");
}

#[test]
fn malformed_admin_url_failures_are_requeued_without_touching_other_network_failures() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (id, table_name, operation, error_message) in [
            (
                "queue-poisoned-order-insert",
                "orders",
                "INSERT",
                "Network error: error sending request for url (https://https/api/pos/orders)",
            ),
            (
                "queue-poisoned-order-update",
                "orders",
                "UPDATE",
                "Network error: error sending request for url (https://https/api/pos/orders/remote-order)",
            ),
            (
                "queue-poisoned-fiscal-submit",
                "fiscal_submission",
                "INSERT",
                "Network error: error sending request for url (https://https/api/plugins/fiscal/submit)",
            ),
            (
                "queue-real-offline-failure",
                "orders",
                "INSERT",
                "Network error: error sending request for url (https://admin.example.com/api/pos/orders)",
            ),
        ] {
            conn.execute(
                "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status, error_message, next_retry_at
                 ) VALUES (
                     ?1, ?2, ?1, ?3, '{}', 'org-test', datetime('now'), 50, 60000,
                     1, 'orders', 'server-wins', 1, 'failed', ?4,
                     '2026-08-06T03:00:00Z'
                 )",
                params![id, table_name, operation, error_message],
            )
            .unwrap();
        }

    let requeued = requeue_malformed_admin_url_failures(&conn).unwrap();
    assert_eq!(requeued, 3);

    for queue_id in [
        "queue-poisoned-order-insert",
        "queue-poisoned-order-update",
        "queue-poisoned-fiscal-submit",
    ] {
        let (status, attempts, error_message, next_retry_at): (
            String,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT status, attempts, error_message, next_retry_at
                     FROM parity_sync_queue
                     WHERE id = ?1",
                params![queue_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(attempts, 0);
        assert!(error_message.is_none());
        assert!(next_retry_at.is_none());
    }

    let (status, attempts, error_message): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = 'queue-real-offline-failure'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(attempts, 50);
    assert_eq!(
            error_message.as_deref(),
            Some(
                "Network error: error sending request for url (https://admin.example.com/api/pos/orders)"
            )
        );
}

#[test]
fn malformed_admin_url_recovery_preserves_repair_shaped_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message, next_retry_at
             ) VALUES (
                 'repair-poisoned-url-op', 'fiscal_submission',
                 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 'INSERT',
                 '{\"ciphertext\":\"repair-private-ciphertext\"}', 'repair-private-org',
                 datetime('now'), 50, 60000, 1, 'repairs', 'manual', 7,
                 'conflict',
                 'Network error: error sending request for url (https://https/api/pos/repairs)',
                 '2026-08-26T03:00:00Z'
             )",
        [],
    )
    .unwrap();

    assert_eq!(requeue_malformed_admin_url_failures(&conn).unwrap(), 0);
    let state: (String, i64, Option<String>, Option<String>, String, String) = conn
        .query_row(
            "SELECT status, attempts, error_message, next_retry_at, data, organization_id
                 FROM parity_sync_queue WHERE id = 'repair-poisoned-url-op'",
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
    assert_eq!(state.0, "conflict");
    assert_eq!(state.1, 50);
    assert!(state
        .2
        .as_deref()
        .unwrap_or_default()
        .contains("https://https"));
    assert_eq!(state.3.as_deref(), Some("2026-08-26T03:00:00Z"));
    assert!(state.4.contains("repair-private-ciphertext"));
    assert_eq!(state.5, "repair-private-org");
}

#[test]
fn unrepaired_total_mismatch_parent_is_quarantined_instead_of_requeued_forever() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-unrepaired-total-mismatch', 'orders', 'ord-unrepaired-total-mismatch', 'INSERT',
                 '{\"orderId\":\"ord-unrepaired-total-mismatch\",\"totalAmount\":12.0,\"subtotal\":11.5}',
                 'org-test', datetime('now'), 10, 60000, 1, 'orders',
                 'server-wins', 1, 'failed',
                 'HTTP 500: {\"success\":false,\"error\":\"Failed to create order: Total mismatch - order totals do not match computed values\"}'
             )",
            [],
        )
        .unwrap();

    let requeued = requeue_failed_order_insert_parent_blockers(&conn).unwrap();
    assert_eq!(requeued, 0);

    let (status, attempts): (String, i64) = conn
        .query_row(
            "SELECT status, attempts
                 FROM parity_sync_queue
                 WHERE id = 'queue-unrepaired-total-mismatch'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(attempts, 10);
}

#[test]
fn tipped_total_mismatch_parent_is_requeued_when_completed_payment_reconciles_it() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                 tax_amount, tax_amount_cents, delivery_fee, delivery_fee_cents,
                 discount_amount, discount_amount_cents, tip_amount, tip_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'ord-recoverable-tipped-total', '[]', 12.0, 1200, 11.5, 1150,
                 0.0, 0, 0.0, 0, 0.0, 0, 0.0, 0,
                 'completed', 'paid', 'failed', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 tip_amount, tip_amount_cents, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (
                 'payment-recoverable-tip', 'ord-recoverable-tipped-total', 'card',
                 12.0, 1200, 'EUR', 'completed', 0.5, 50, 'failed', 'waiting_parent',
                 datetime('now'), datetime('now')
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
                 'queue-recoverable-tipped-total', 'orders', 'ord-recoverable-tipped-total', 'INSERT',
                 '{\"orderId\":\"ord-recoverable-tipped-total\",\"totalAmount\":12.0,\"subtotal\":11.5}',
                 'org-test', datetime('now'), 10, 60000, 1, 'orders',
                 'server-wins', 1, 'failed',
                 'HTTP 500: {\"success\":false,\"error\":\"Failed to create order: Total mismatch\"}'
             )",
            [],
        )
        .unwrap();

    let requeued = requeue_failed_order_insert_parent_blockers(&conn).unwrap();
    assert_eq!(requeued, 1);

    let (status, attempts): (String, i64) = conn
        .query_row(
            "SELECT status, attempts
                 FROM parity_sync_queue
                 WHERE id = 'queue-recoverable-tipped-total'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
}

#[test]
fn failed_table_order_insert_payment_method_validation_is_requeued_as_parent_blocker() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-table-order-insert-payment-required', 'orders', 'ord-table-parent', 'INSERT',
                 '{\"orderId\":\"ord-table-parent\",\"orderType\":\"dine-in\",\"paymentStatus\":\"pending\",\"paymentMethod\":null}',
                 'org-test', datetime('now'), 1, 60000, 1, 'orders',
                 'server-wins', 1, 'failed',
                 'HTTP 400: {\"success\":false,\"error\":\"Validation failed\",\"details\":[{\"field\":\"payment_method\",\"message\":\"Required\"}]}'
             )",
            [],
        )
        .unwrap();

    let requeued = requeue_failed_order_insert_parent_blockers(&conn).unwrap();
    assert_eq!(requeued, 1);

    let (status, attempts, error_message): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = 'queue-table-order-insert-payment-required'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert!(error_message.is_none());
}

#[test]
fn parent_wait_blocker_count_ignores_children_while_parent_insert_is_pending() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message
             ) VALUES (
                 'queue-parent-insert-now-pending', 'orders', 'ord-parent-pending', 'INSERT',
                 '{\"orderId\":\"ord-parent-pending\",\"orderType\":\"dine-in\",\"paymentStatus\":\"pending\",\"paymentMethod\":null}',
                 'org-test', datetime('now'), 0, 1000, 1, 'orders',
                 'server-wins', 1, 'pending', NULL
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
                 'queue-child-waits-parent-pending', 'orders', 'ord-parent-pending', 'UPDATE',
                 '{\"orderId\":\"ord-parent-pending\",\"status\":\"pending\"}',
                 'org-test', datetime('now'), 50, 60000, 1, 'orders',
                 'server-wins', 1, 'conflict',
                 'Deferred too many times (50x \"Waiting for parent order sync\"); escalated to conflict'
             )",
            [],
        )
        .unwrap();

    let (count, last_error) = count_order_update_parent_wait_blockers(&conn).unwrap();
    assert_eq!(count, 0);
    assert!(last_error.is_none());
}

#[test]
fn order_update_replay_parent_wait_repair_attaches_remote_id_and_requeues() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, items, total_amount, total_amount_cents,
                 status, sync_status, created_at, updated_at
             ) VALUES (
                 'ord-parent-wait', 'ORD-PARENT-WAIT', '[]', 7.7, 770,
                 'completed', 'pending', '2026-04-28T22:38:22Z', '2026-04-28T23:49:11+00:00'
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message, next_retry_at
             ) VALUES (
                 'queue-parent-wait', 'orders', 'ord-parent-wait', 'UPDATE',
                 '{\"orderId\":\"ord-parent-wait\",\"status\":\"completed\",\"totalAmount\":7.7}',
                 'org-test', datetime('now'), 29, 60000, 1, 'orders',
                 'server-wins', 1, 'pending', 'Waiting for parent order sync',
                 '2026-04-30T01:41:54Z'
             )",
        [],
    )
    .unwrap();
    drop(conn);

    let body = serde_json::json!({
        "success": true,
        "orders": [{
            "id": "remote-parent-wait",
            "client_order_id": "ord-parent-wait",
            "order_number": "ORD-PARENT-WAIT",
            "updated_at": "2026-04-28T23:49:12Z"
        }]
    })
    .to_string();
    let (mock_url, server_handle) = spawn_json_sequence_server(vec![(
        "/api/pos/orders?limit=25&search=ORD-PARENT-WAIT".to_string(),
        body,
    )]);

    let (repaired, requeued, quarantined) =
        tauri::async_runtime::block_on(run_parent_wait_recovery_with_context(&db, &mock_url))
            .expect("repair parent-wait order update");
    server_handle.join().expect("join mock server");

    assert_eq!(repaired, 1);
    assert_eq!(requeued, 1);
    assert_eq!(quarantined, 0);

    let conn = db.conn.lock().unwrap();
    let (supabase_id, queue_status, attempts, error_message, next_retry_at): (
        Option<String>,
        String,
        i64,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT
                    (SELECT supabase_id FROM orders WHERE id = 'ord-parent-wait'),
                    (SELECT status FROM parity_sync_queue WHERE id = 'queue-parent-wait'),
                    (SELECT attempts FROM parity_sync_queue WHERE id = 'queue-parent-wait'),
                    (SELECT error_message FROM parity_sync_queue WHERE id = 'queue-parent-wait'),
                    (SELECT next_retry_at FROM parity_sync_queue WHERE id = 'queue-parent-wait')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();

    assert_eq!(supabase_id.as_deref(), Some("remote-parent-wait"));
    assert_eq!(queue_status, "pending");
    assert_eq!(attempts, 0);
    assert!(error_message.is_none());
    assert!(next_retry_at.is_none());
}

#[test]
fn order_update_parent_wait_repair_relinks_rolled_over_queue_payload() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message, next_retry_at
             ) VALUES (
                 'queue-z-rollover-parent-wait', 'orders', 'ord-z-rollover', 'UPDATE',
                 '{\"orderId\":\"ord-z-rollover\",\"items\":[{\"name\":\"Water\",\"quantity\":1,\"unit_price\":1.0}],\"paymentStatus\":\"paid\",\"totalAmount\":7.7}',
                 'org-test', '2026-04-28T23:49:11+00:00', 29, 60000, 1, 'orders',
                 'server-wins', 1, 'pending', 'Waiting for parent order sync',
                 '2026-04-30T01:41:54Z'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let search_body = serde_json::json!({
        "success": true,
        "orders": []
    })
    .to_string();
    let sync_body = serde_json::json!({
        "success": true,
        "orders": [{
            "id": "remote-z-rollover",
            "client_order_id": "ord-z-rollover",
            "order_number": "ORD-Z-ROLLOVER",
            "status": "completed",
            "updated_at": "2026-04-28T23:49:12Z"
        }],
        "has_more": false
    })
    .to_string();
    let (mock_url, server_handle) = spawn_json_sequence_server(vec![
        (
            "/api/pos/orders?limit=25&search=ord-z-rollover".to_string(),
            search_body,
        ),
        (
            "/api/pos/orders/sync?limit=200&since=2026-04-27T23%3A49%3A11Z".to_string(),
            sync_body,
        ),
    ]);

    let (repaired, requeued, quarantined) =
        tauri::async_runtime::block_on(run_parent_wait_recovery_with_context(&db, &mock_url))
            .expect("repair rolled-over parent-wait order update");
    server_handle.join().expect("join mock server");

    assert_eq!(repaired, 1);
    assert_eq!(requeued, 1);
    assert_eq!(quarantined, 0);

    let conn = db.conn.lock().unwrap();
    let (queue_status, attempts, error_message, next_retry_at, raw_data): (
        String,
        i64,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT status, attempts, error_message, next_retry_at, data
                 FROM parity_sync_queue
                 WHERE id = 'queue-z-rollover-parent-wait'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let data: Value = serde_json::from_str(&raw_data).unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(attempts, 0);
    assert!(error_message.is_none());
    assert!(next_retry_at.is_none());
    assert_eq!(
        data.get("remoteOrderId").and_then(Value::as_str),
        Some("remote-z-rollover")
    );
    assert_eq!(
        data.get("remote_order_id").and_then(Value::as_str),
        Some("remote-z-rollover")
    );
    assert_eq!(
        data.get("status").and_then(Value::as_str),
        Some("completed")
    );
    assert_eq!(
        data.get("orderNumber").and_then(Value::as_str),
        Some("ORD-Z-ROLLOVER")
    );
}

#[test]
fn stale_order_parent_wait_repair_quarantines_missing_local_parent_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, items, total_amount, total_amount_cents,
                 status, sync_status, created_at, updated_at
             ) VALUES (
                 'ord-unrelated', 'ORD-UNRELATED', '[]', 1.0, 100,
                 'completed', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-unrelated', 'ord-unrelated', 'cash', 1.0, 100, 'completed',
                 'synced', 'applied', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO staff_shifts (
                 id, staff_id, staff_name, branch_id, terminal_id, role_type,
                 check_in_time, check_out_time, status, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-unrelated', 'staff-1', 'Cashier One', 'branch-1', 'term-1', 'cashier',
                 '2026-04-29T20:00:00Z', '2026-04-29T23:00:00Z', 'closed', 'synced',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO z_reports (
                 id, shift_id, branch_id, terminal_id, report_date, generated_at,
                 gross_sales, gross_sales_cents, net_sales, net_sales_cents,
                 total_orders, cash_sales, cash_sales_cents, card_sales, card_sales_cents,
                 payments_breakdown_json, report_json, sync_state, created_at, updated_at
             ) VALUES (
                 'zr-unrelated', 'shift-unrelated', 'branch-1', 'term-1', '2026-04-29',
                 '2026-04-30T03:03:44Z', 1.0, 100, 1.0, 100, 1, 1.0, 100, 0, 0,
                 '{}', '{}', 'applied', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message, next_retry_at
             ) VALUES (
                 'queue-stale-parent-wait', 'orders', 'ord-stale-parent', 'UPDATE',
                 '{\"orderId\":\"ord-stale-parent\",\"items\":[{\"name\":\"Water\",\"quantity\":1,\"unit_price\":1.0}],\"paymentStatus\":\"paid\",\"totalAmount\":7.7}',
                 'org-test', '2026-04-28T23:49:11+00:00', 50, 60000, 1, 'orders',
                 'server-wins', 1, 'conflict',
                 'Deferred too many times (50× \"Waiting for parent order sync\"); escalated to conflict',
                 '2026-04-30T01:41:54Z'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let search_body = serde_json::json!({
        "success": true,
        "orders": []
    })
    .to_string();
    let sync_body = serde_json::json!({
        "success": true,
        "orders": [],
        "has_more": false
    })
    .to_string();
    let (mock_url, server_handle) = spawn_json_sequence_server(vec![
        (
            "/api/pos/orders?limit=25&search=ord-stale-parent".to_string(),
            search_body,
        ),
        (
            "/api/pos/orders/sync?limit=200&since=2026-04-27T23%3A49%3A11Z".to_string(),
            sync_body,
        ),
    ]);

    let (repaired, requeued, quarantined) =
        tauri::async_runtime::block_on(run_parent_wait_recovery_with_context(&db, &mock_url))
            .expect("repair stale parent-wait order update");
    server_handle.join().expect("join mock server");

    assert_eq!(repaired, 0);
    assert_eq!(requeued, 0);
    assert_eq!(quarantined, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_rows, audit_rows, order_rows, payment_rows, z_report_rows): (
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = conn
        .query_row(
            "SELECT
                    (SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'queue-stale-parent-wait'),
                    (SELECT COUNT(*) FROM conflict_audit_log
                     WHERE entity_id = 'ord-stale-parent'
                       AND resolution = 'stale_order_parent_wait_quarantined'),
                    (SELECT COUNT(*) FROM orders WHERE id = 'ord-unrelated'),
                    (SELECT COUNT(*) FROM order_payments WHERE id = 'pay-unrelated'),
                    (SELECT COUNT(*) FROM z_reports WHERE id = 'zr-unrelated')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();

    assert_eq!(queue_rows, 0);
    assert_eq!(audit_rows, 1);
    assert_eq!(order_rows, 1);
    assert_eq!(payment_rows, 1);
    assert_eq!(z_report_rows, 1);
}

#[test]
fn stale_order_parent_wait_repair_keeps_live_local_parent_rows_blocked() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, items, total_amount, total_amount_cents,
                 status, sync_status, created_at, updated_at
             ) VALUES (
                 'ord-live-parent', 'ORD-LIVE-PARENT', '[]', 7.7, 770,
                 'completed', 'pending', '2026-04-28T22:38:22Z', '2026-04-28T23:49:11+00:00'
             )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message, next_retry_at
             ) VALUES (
                 'queue-live-parent-wait', 'orders', 'ord-live-parent', 'UPDATE',
                 '{\"orderId\":\"ord-live-parent\",\"status\":\"completed\",\"totalAmount\":7.7}',
                 'org-test', '2026-04-28T23:49:11+00:00', 50, 60000, 1, 'orders',
                 'server-wins', 1, 'conflict',
                 'Deferred too many times (50× \"Waiting for parent order sync\"); escalated to conflict',
                 '2026-04-30T01:41:54Z'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let search_body = serde_json::json!({
        "success": true,
        "orders": []
    })
    .to_string();
    let sync_body = serde_json::json!({
        "success": true,
        "orders": [],
        "has_more": false
    })
    .to_string();
    let (mock_url, server_handle) = spawn_json_sequence_server(vec![
        (
            "/api/pos/orders?limit=25&search=ORD-LIVE-PARENT".to_string(),
            search_body,
        ),
        (
            "/api/pos/orders?limit=25&search=ord-live-parent".to_string(),
            serde_json::json!({ "success": true, "orders": [] }).to_string(),
        ),
        (
            "/api/pos/orders/sync?limit=200&since=2026-04-27T23%3A49%3A11Z".to_string(),
            sync_body,
        ),
    ]);

    let (repaired, requeued, quarantined) =
        tauri::async_runtime::block_on(run_parent_wait_recovery_with_context(&db, &mock_url))
            .expect("repair live parent-wait order update");
    server_handle.join().expect("join mock server");

    assert_eq!(repaired, 0);
    assert_eq!(requeued, 0);
    assert_eq!(quarantined, 0);

    let conn = db.conn.lock().unwrap();
    let (queue_rows, audit_rows): (i64, i64) = conn
        .query_row(
            "SELECT
                    (SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'queue-live-parent-wait'),
                    (SELECT COUNT(*) FROM conflict_audit_log
                     WHERE entity_id = 'ord-live-parent'
                       AND resolution = 'stale_order_parent_wait_quarantined')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();

    assert_eq!(queue_rows, 1);
    assert_eq!(audit_rows, 0);
}

#[test]
fn missing_parent_order_insert_repair_recreates_parent_from_local_order_once() {
    check_missing_parent_identity(&test_db(), None);
}

#[test]
fn missing_parent_reuses_checkout_identity() {
    check_missing_parent_identity(&test_db(), Some("original-checkout"));
}

#[test]
fn missing_parent_replays_at_the_conflict_limit_with_original_opening() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        sync_queue::tests::insert_raw_queue_rows(&conn, sync_queue::MAX_CONFLICT_ROWS, "conflict");
        assert!(sync_queue::ensure_enqueue_capacity(&conn, 1).is_err());
    }
    check_missing_parent_identity(&db, Some("original-checkout"));
}

fn check_missing_parent_identity(db: &DbState, request_id: Option<&str>) {
    let conn = db.conn.lock().unwrap();
    db::set_setting(&conn, "terminal", "organization_id", "org-test").expect("set org setting");
    db::set_setting(
        &conn,
        "terminal",
        "branch_id",
        "11111111-1111-4111-8111-111111111111",
    )
    .expect("set branch setting");
    db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
        .expect("set terminal setting");
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, items, total_amount, total_amount_cents,
                 status, payment_status, order_type, branch_id, terminal_id,
                 sync_status, created_at, updated_at
             ) VALUES (
                 'ord-missing-parent-insert', 'ORD-MISSING-PARENT',
                 '[{\"name\":\"Water\",\"quantity\":1,\"price\":2.5,\"total_price\":2.5}]',
                 2.5, 250, 'pending', 'pending', 'dine-in',
                 '11111111-1111-4111-8111-111111111111', 'terminal-test',
                 'pending', '2026-05-20T18:00:00Z', '2026-05-20T18:00:00Z'
             )",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message, next_retry_at
             ) VALUES (
                 'queue-child-parent-wait', 'orders', 'ord-missing-parent-insert', 'UPDATE',
                 '{\"orderId\":\"ord-missing-parent-insert\",\"status\":\"pending\",\"totalAmount\":2.5}',
                 'org-test', datetime('now'), 3, 60000, 1, 'orders',
                 'server-wins', 1, 'conflict',
                 'Deferred too many times (50× \"Waiting for parent order sync\"); escalated to conflict',
                 '2026-05-20T18:05:00Z'
             )",
            [],
        )
        .unwrap();

    conn.execute(
        "UPDATE orders SET client_request_id=?1 WHERE id='ord-missing-parent-insert'",
        params![request_id],
    )
    .unwrap();
    let recreated =
        requeue_missing_parent_order_insert_rows(&conn).expect("recreate missing parent insert");
    let recreated_again =
        requeue_missing_parent_order_insert_rows(&conn).expect("do not duplicate parent insert");

    assert_eq!(recreated, 1);
    assert_eq!(recreated_again, 0);

    let (parent_count, parent_operation, parent_status, parent_priority, payload_raw): (
        i64,
        String,
        String,
        i64,
        String,
    ) = conn
        .query_row(
            "SELECT
                    COUNT(*),
                    COALESCE(MAX(operation), ''),
                    COALESCE(MAX(status), ''),
                    COALESCE(MAX(priority), 0),
                    COALESCE(MAX(data), '{}')
                 FROM parity_sync_queue
                 WHERE table_name = 'orders'
                   AND record_id = 'ord-missing-parent-insert'
                   AND operation = 'INSERT'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&payload_raw).expect("parse parent payload");
    let body =
        sync_queue::build_order_insert_body(&conn, "ord-missing-parent-insert", &payload).unwrap();
    assert_eq!(
        body["client_order_id"],
        request_id.unwrap_or("ord-missing-parent-insert")
    );
    assert_eq!(body["created_at"], "2026-05-20T18:00:00.000Z");

    assert_eq!(parent_count, 1);
    assert_eq!(parent_operation, "INSERT");
    assert_eq!(parent_status, "pending");
    assert_eq!(parent_priority, 10);
    assert_eq!(
        payload.get("syncRecoveryReason").and_then(Value::as_str),
        Some("missing_parent_order_insert_recreated")
    );
}

#[test]
fn test_move_receipt_back_to_pending_releases_queued_remote_receipt() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // W4e Step 0: dual-populate (11.1 → 1110).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-receipt', '[]', 11.1, 1110, 'out_for_delivery', 'queued', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, retry_count, max_retries, remote_receipt_id
             ) VALUES (
                'order', 'ord-receipt', 'update', '{}', 'order:receipt', 'queued_remote', 0, 5, 'receipt-1'
             )",
            [],
        )
        .unwrap();
    drop(conn);

    let moved = move_receipt_back_to_pending(&db, "receipt-1", "remote failed", 5_000)
        .expect("move receipt back to pending");
    assert_eq!(moved, 1);

    let conn = db.conn.lock().unwrap();
    let (queue_status, retry_count, remote_receipt_id, last_error, order_sync_status): (
        String,
        i64,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT
                    (SELECT status FROM sync_queue WHERE entity_id = 'ord-receipt'),
                    (SELECT retry_count FROM sync_queue WHERE entity_id = 'ord-receipt'),
                    (SELECT remote_receipt_id FROM sync_queue WHERE entity_id = 'ord-receipt'),
                    (SELECT last_error FROM sync_queue WHERE entity_id = 'ord-receipt'),
                    (SELECT sync_status FROM orders WHERE id = 'ord-receipt')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();

    assert_eq!(queue_status, "pending");
    assert_eq!(retry_count, 1);
    assert_eq!(remote_receipt_id, None);
    assert_eq!(last_error.as_deref(), Some("remote failed"));
    assert_eq!(order_sync_status, "pending");
}

#[test]
fn test_receipt_status_recovery_hint_prefers_structured_direct_fallback() {
    let response = serde_json::json!({
        "reason_code": "legacy_receipt_unclaimed_timeout",
        "recovery_hint": "direct_order_fallback"
    });

    assert_eq!(
        receipt_status_recovery_hint(&response, "some other error"),
        ReceiptStatusRecoveryHint::DirectOrderFallback
    );
}

#[test]
fn test_receipt_status_recovery_hint_falls_back_to_legacy_timeout_message() {
    assert_eq!(
        receipt_status_recovery_hint(
            &serde_json::json!({}),
            "legacy pos_ingest_queue receipt was not claimed within 30s"
        ),
        ReceiptStatusRecoveryHint::DirectOrderFallback
    );

    assert_eq!(
        receipt_status_recovery_hint(&serde_json::json!({}), "remote receipt processing failed"),
        ReceiptStatusRecoveryHint::RetryLocalQueue
    );
}

#[test]
fn test_extract_last_queue_failure_snapshot_deprioritizes_future_retry_pending_rows() {
    let db = test_db();
    let future_retry_at = (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339();
    insert_queue_failure_row(
        &db,
        "ord-retry-later",
        "pending",
        "Transient direct fallback failure: timed out",
        Some(future_retry_at.as_str()),
    );
    let failed_queue_id =
        insert_queue_failure_row(&db, "ord-hard-fail", "failed", "validation failed", None);

    let conn = db.conn.lock().unwrap();
    let snapshot = extract_last_queue_failure_snapshot(&conn).expect("queue failure snapshot");
    assert_eq!(snapshot.queue_id, failed_queue_id);
    assert_eq!(snapshot.status, "failed");
    assert_eq!(snapshot.classification, "permanent");
}

#[test]
fn test_release_queued_remote_item_retryable_schedules_retry_and_clears_receipt_claim() {
    let db = test_db();
    insert_minimal_order(&db, "ord-release-retry", "queued");
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, remote_receipt_id, retry_delay_ms
             ) VALUES (
                'order', 'ord-release-retry', 'insert', '{}', 'order:ord-release-retry:insert',
                'queued_remote', 1, 5, 'receipt-retry', 1000
             )",
        [],
    )
    .unwrap();
    let queue_id = conn.last_insert_rowid();
    drop(conn);

    let item = load_sync_item(&db, queue_id);
    release_queued_remote_item(
        &db,
        &item,
        "Transient direct fallback failure: timed out",
        QueuedRemoteDisposition::Retryable,
    )
    .expect("release queued remote item");

    let conn = db.conn.lock().unwrap();
    let (status, retry_count, next_retry_at, remote_receipt_id, last_error, order_sync_status): (
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT
                    (SELECT status FROM sync_queue WHERE id = ?1),
                    (SELECT retry_count FROM sync_queue WHERE id = ?1),
                    (SELECT next_retry_at FROM sync_queue WHERE id = ?1),
                    (SELECT remote_receipt_id FROM sync_queue WHERE id = ?1),
                    (SELECT last_error FROM sync_queue WHERE id = ?1),
                    (SELECT sync_status FROM orders WHERE id = 'ord-release-retry')",
            params![queue_id],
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

    assert_eq!(status, "pending");
    assert_eq!(retry_count, 2);
    assert!(next_retry_at.is_some());
    assert_eq!(remote_receipt_id, None);
    assert_eq!(
        last_error.as_deref(),
        Some("Transient direct fallback failure: timed out")
    );
    assert_eq!(order_sync_status, "pending");
}

#[test]
fn test_mark_order_synced_via_direct_fallback_clears_remote_receipt_and_last_error() {
    let db = test_db();
    insert_minimal_order(&db, "ord-direct-synced", "queued");
    let conn = db.conn.lock().unwrap();
    conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, max_retries, remote_receipt_id, last_error
             ) VALUES (
                'order', 'ord-direct-synced', 'insert', '{}', 'order:ord-direct-synced:insert',
                'queued_remote', 1, 5, 'receipt-direct', 'legacy pos_ingest_queue receipt was not claimed within 30s'
             )",
            [],
        )
        .unwrap();
    let queue_id = conn.last_insert_rowid();
    drop(conn);

    mark_order_synced_via_direct_fallback(
        &db,
        queue_id,
        "ord-direct-synced",
        "remote-order-123",
        None,
    )
    .expect("mark order synced via direct fallback");

    let conn = db.conn.lock().unwrap();
    let (queue_status, remote_receipt_id, last_error, order_sync_status, supabase_id): (
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT
                    (SELECT status FROM sync_queue WHERE id = ?1),
                    (SELECT remote_receipt_id FROM sync_queue WHERE id = ?1),
                    (SELECT last_error FROM sync_queue WHERE id = ?1),
                    (SELECT sync_status FROM orders WHERE id = 'ord-direct-synced'),
                    (SELECT supabase_id FROM orders WHERE id = 'ord-direct-synced')",
            params![queue_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();

    assert_eq!(queue_status, "synced");
    assert_eq!(remote_receipt_id, None);
    assert_eq!(last_error, None);
    assert_eq!(order_sync_status, "synced");
    assert_eq!(supabase_id.as_deref(), Some("remote-order-123"));
}

#[test]
fn test_remote_order_changed_at_falls_back_to_created_at() {
    let remote_order = serde_json::json!({
        "id": "remote-1",
        "created_at": "2026-03-05T10:00:00Z"
    });

    assert_eq!(
        remote_order_changed_at(&remote_order),
        "2026-03-05T10:00:00Z"
    );
    assert_eq!(
        remote_order_changed_at(&serde_json::json!({ "id": "remote-2" })),
        ""
    );
}

#[test]
fn test_should_preserve_local_cancelled_blocks_non_cancelled_remote_status() {
    assert!(should_preserve_local_cancelled(
        Some("cancelled"),
        "completed"
    ));
    assert!(should_preserve_local_cancelled(
        Some("canceled"),
        "delivered"
    ));
    assert!(!should_preserve_local_cancelled(
        Some("cancelled"),
        "cancelled"
    ));
    assert!(!should_preserve_local_cancelled(
        Some("completed"),
        "cancelled"
    ));
}

#[test]
fn test_on_complete_trigger_enqueues_when_enabled() {
    let db = test_db();

    // Insert a local order
    {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (20.0 → 2000).
        conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
                 VALUES ('ord-complete', '[]', 20.0, 2000, 'pending', 'synced', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
        // Enable the on_complete receipt action
        crate::db::set_setting(&conn, "receipt_actions", "on_complete", "true")
            .expect("set on_complete setting");
    }

    // Simulate what the reconciled_order_events loop does: enqueue when status is 'completed'
    let new_status = "completed".to_string();
    if matches!(new_status.as_str(), "completed" | "delivered")
        && crate::print::is_print_action_enabled(&db, "on_complete")
    {
        print::enqueue_print_job(
            &db,
            "order_completed_receipt",
            "ord-complete",
            None,
            &crate::print::NoopPrintQueueInvalidator,
        )
        .expect("enqueue order_completed_receipt");
    }

    // Verify a print job was created
    let conn = db.conn.lock().unwrap();
    let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM print_jobs WHERE entity_type = 'order_completed_receipt' AND entity_id = 'ord-complete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(count, 1, "expected one order_completed_receipt print job");
}

#[test]
fn test_on_cancel_trigger_suppressed_when_disabled() {
    let db = test_db();

    // Insert a local order with a cancellation reason
    {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (15.0 → 1500).
        conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, cancellation_reason, created_at, updated_at)
                 VALUES ('ord-cancel', '[]', 15.0, 1500, 'cancelled', 'synced', 'Out of stock', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
        // Do NOT set on_cancel — it defaults to false (not in the always-enabled list)
    }

    // Simulate what the reconciled_order_events loop does: on_cancel is NOT enabled
    let new_status = "cancelled".to_string();
    if matches!(new_status.as_str(), "cancelled" | "canceled")
        && crate::print::is_print_action_enabled(&db, "on_cancel")
    {
        // This block should NOT run because on_cancel is disabled by default
        let payload = serde_json::json!({ "cancellationReason": "Out of stock" });
        print::enqueue_print_job_with_payload(
            &db,
            "order_canceled_receipt",
            "ord-cancel",
            None,
            Some(&payload),
            &crate::print::NoopPrintQueueInvalidator,
        )
        .expect("enqueue order_canceled_receipt");
    }

    // Verify no print job was created
    let conn = db.conn.lock().unwrap();
    let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM print_jobs WHERE entity_type = 'order_canceled_receipt' AND entity_id = 'ord-cancel'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(
        count, 0,
        "expected no order_canceled_receipt print job when on_cancel is disabled"
    );
}

#[test]
fn test_on_cancel_trigger_enqueues_when_enabled() {
    let db = test_db();

    // Enable on_cancel and insert an order with a cancellation reason
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
                "INSERT OR REPLACE INTO local_settings (setting_category, setting_key, setting_value) VALUES ('receipt_actions', 'on_cancel', 'true')",
                [],
            ).unwrap();
        // W4e Step 0: dual-populate (10.0 → 1000).
        conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, cancellation_reason, created_at, updated_at)
                 VALUES ('ord-cancel2', '[]', 10.0, 1000, 'cancelled', 'synced', 'Customer request', datetime('now'), datetime('now'))",
                [],
            ).unwrap();
    }

    // Simulate the reconciled_order_events on_cancel path
    let new_status = "cancelled".to_string();
    if matches!(new_status.as_str(), "cancelled" | "canceled")
        && crate::print::is_print_action_enabled(&db, "on_cancel")
    {
        let reason: Option<String> = {
            let conn = db.conn.lock().unwrap();
            conn.query_row(
                "SELECT cancellation_reason FROM orders WHERE id = ?1",
                rusqlite::params!["ord-cancel2"],
                |row| row.get(0),
            )
            .ok()
            .flatten()
        };
        let payload = serde_json::json!({ "cancellationReason": reason });
        print::enqueue_print_job_with_payload(
            &db,
            "order_canceled_receipt",
            "ord-cancel2",
            None,
            Some(&payload),
            &crate::print::NoopPrintQueueInvalidator,
        )
        .expect("enqueue order_canceled_receipt");
    }

    // Verify the print job was created
    let conn = db.conn.lock().unwrap();
    let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM print_jobs WHERE entity_type = 'order_canceled_receipt' AND entity_id = 'ord-cancel2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(
        count, 1,
        "expected one order_canceled_receipt print job when on_cancel is enabled"
    );
}

/// Regression for `deterministic_jitter_ms`: when N sync_queue rows are
/// claimed in a burst, their rowids are sequential (id, id+1, id+2, …).
/// Before mixing in the golden-ratio constant the raw seed produced
/// jitter values like 50, 51, 52, … — adjacent rows rescheduled
/// near-simultaneously and the anti-stampede protection collapsed.
/// Mixing with `0x9E37_79B9_7F4A_7C15` (Knuth's golden-ratio multiplier)
/// must spread sequential seeds across (close to) the full 700-ms
/// bucket range so a burst of claims is genuinely distributed.
///
/// Two assertions, each picked to FAIL for the broken raw-seed
/// implementation while PASSING for the hash-mixed fix:
///
/// 1. **Spread test (the anti-clustering check)** — a 100-seed burst
///    must span > 600 ms of the 700 ms range. The raw-seed
///    implementation would span only ~99 ms for seeds 0..99
///    (jitter 50..149), so this assertion was the actual bug.
///
/// 2. **Coverage test** — over 5000 sequential seeds, > 90 % of the
///    700-ms buckets must be hit. (1000 seeds was insufficient: by
///    pigeonhole the best a uniform hash can achieve is
///    `1 - (1 - 1/700)^1000 ≈ 76%`. Bumping to 5000 makes 90 %
///    comfortably reachable while still small enough to stay
///    deterministic and fast.)
#[test]
fn test_deterministic_jitter_ms_spreads_sequential_seeds() {
    // Spread test: 100 sequential seeds must span > 600 ms.
    const BURST_SIZE: i64 = 100;
    let burst: Vec<i64> = (0..BURST_SIZE).map(deterministic_jitter_ms).collect();
    let burst_min = *burst.iter().min().unwrap();
    let burst_max = *burst.iter().max().unwrap();
    let burst_range = burst_max - burst_min;
    for &v in &burst {
        assert!(
            (50..=749).contains(&v),
            "jitter {v} outside the documented 50..=749 range"
        );
    }
    assert!(
        burst_range > 600,
        "deterministic_jitter_ms must spread a 100-seed burst across \
             > 600 ms of the 700-ms range so adjacent rows do not cluster — \
             actual spread {burst_range} ms (min {burst_min}, max {burst_max}). \
             Raw-seed implementation would have spread = 99 ms (the bug)."
    );

    // Coverage test: 5000 sequential seeds must hit > 90% of buckets.
    const SEED_COUNT: i64 = 5000;
    const BUCKET_RANGE_MS: i64 = 700;
    let mut hits = vec![false; BUCKET_RANGE_MS as usize];
    for seed in 0..SEED_COUNT {
        let bucket = (deterministic_jitter_ms(seed) - 50) as usize;
        hits[bucket] = true;
    }
    let unique_buckets: usize = hits.iter().filter(|h| **h).count();
    let coverage_pct = (unique_buckets as f64) / (BUCKET_RANGE_MS as f64) * 100.0;
    assert!(
        coverage_pct >= 90.0,
        "deterministic_jitter_ms must hit >= 90% of the 700-ms buckets \
             over 5000 sequential seeds — actual coverage {coverage_pct:.1}% \
             ({unique_buckets} of {BUCKET_RANGE_MS} buckets hit)"
    );
}

// ----------------------------------------------------------------------
// Wave 5 Session 7 PR 0 — dual-queue assertions for the three producers
// Session 6 missed in sync.rs (caught by the PR 1 legacy-producer seal).
// Each test seeds a stale legacy `sync_queue` row, calls the migrated
// function once, and asserts (a) the legacy row is drained by the
// transitional DELETE and (b) a canonical parity row lands under
// `(table_name, record_id)` with the right op / status / module_type.
// ----------------------------------------------------------------------

#[test]
fn upsert_payment_sync_queue_row_writes_to_parity() {
    // Wave 5 Session 7 PR 2a: the legacy-seed + legacy-count-==-0
    // halves of this test were removed together with the producer's
    // transitional `DELETE FROM sync_queue` drain. Producers no
    // longer touch the legacy table; canonical writes land on
    // `parity_sync_queue` under `(table_name='payments',
    // record_id=payment_id)`.
    let db = test_db();
    let now = "2026-04-24T12:00:00Z";

    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                     id, order_number, items, total_amount, status, payment_status,
                     sync_status, created_at, updated_at
                 ) VALUES (
                     'ord-pr0-pay', 'ORD-PR0-1', '[]', 10.0, 'completed', 'partially_paid',
                     'synced', ?1, ?1
                 )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, status,
                     sync_status, sync_state, created_at, updated_at
                 ) VALUES (
                     'pay-pr0', 'ord-pr0-pay', 'cash', 10.0, 'completed',
                     'pending', 'pending', ?1, ?1
                 )",
            params![now],
        )
        .unwrap();
    }

    let payload = serde_json::json!({
        "paymentId": "pay-pr0",
        "orderId": "ord-pr0-pay",
        "method": "cash",
        "amount": 10.0,
    })
    .to_string();

    {
        let conn = db.conn.lock().unwrap();
        super::upsert_payment_sync_queue_row(
            &conn, "pay-pr0", &payload, "pending", 0, None, None, None, now,
        )
        .expect("payment producer must migrate to parity");
    }

    let conn = db.conn.lock().unwrap();
    let parity_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'payments' AND record_id = 'pay-pr0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let (op, status, module_type, data): (String, String, String, String) = conn
        .query_row(
            "SELECT operation, status, module_type, data FROM parity_sync_queue
                 WHERE table_name = 'payments' AND record_id = 'pay-pr0'
                 ORDER BY created_at DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    let parsed: Value = serde_json::from_str(&data).expect("parity data is json");

    assert_eq!(
        parity_count, 1,
        "single parity row expected on (payments, pay-pr0)"
    );
    assert_eq!(
        op, "INSERT",
        "producer enqueues with canonical uppercase op"
    );
    assert_eq!(status, "pending");
    assert_eq!(module_type, "payment");
    assert_eq!(parsed["paymentId"], "pay-pr0");
    assert_eq!(parsed["orderId"], "ord-pr0-pay");
}

#[tokio::test(flavor = "current_thread")]
async fn payment_sync_body_forwards_table_service_metadata_and_cents() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-table-sync")]);
    let db = test_db();
    let now = "2026-05-21T07:26:26Z";
    let payload = serde_json::json!({
        "paymentId": "pay-table-sync",
        "orderId": "ord-table-sync",
        "method": "cash",
        "amount": 11.0,
        "amount_cents": 1100,
        "tipAmount": 2.5,
        "tip_amount_cents": 250,
        "tableSessionId": "session-table-sync",
        "table_session_id": "session-table-sync",
        "seatNumber": 2,
        "seat_number": 2,
        "staffId": "recorded-cashier",
        "staffShiftId": "recorded-till-shift",
        "collectedBy": "cashier_drawer",
        "metadata": { "receipt_note": "original table receipt" }
    })
    .to_string();

    let queue_id = {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, order_number, items, total_amount, total_amount_cents,
                     status, payment_status, sync_status, created_at, updated_at
                 ) VALUES (
                     'ord-table-sync', 'remote-ord-table-sync', 'ORD-TABLE-SYNC', '[]', 22.0, 2200,
                     'pending', 'partially_paid', 'synced', ?1, ?1
                 )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, status,
                     sync_status, sync_state, created_at, updated_at
                 ) VALUES (
                     'pay-table-sync', 'ord-table-sync', 'cash', 11.0, 1100, 'completed',
                     'pending', 'pending', ?1, ?1
                 )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                     entity_type, entity_id, operation, payload, idempotency_key, status,
                     created_at, updated_at
                 ) VALUES (
                     'payment', 'pay-table-sync', 'insert', ?1, 'payment:pay-table-sync', 'pending',
                     ?2, ?2
                 )",
            params![payload, now],
        )
        .unwrap();
        conn.last_insert_rowid()
    };

    let (mock_url, server_handle) = spawn_single_json_response_server(
        r#"{"success":true,"payment_id":"remote-pay-table-sync"}"#.to_string(),
        |request| {
            assert!(request.starts_with("POST /api/pos/payments HTTP/1.1"));
            // Item D (30/09/2026): the terminal declares it takes a
            // platform-held refusal.
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("x-pos-capabilities: platform-held-refusal-v1"),
                "{request}"
            );
            assert!(request.contains(r#""amount_cents":1100"#));
            assert!(request.contains(r#""tip_amount_cents":250"#));
            assert!(request.contains(r#""table_session_id":"session-table-sync""#));
            assert!(request.contains(r#""seat_number":2"#));
            assert!(request.contains(r#""staff_id":"recorded-cashier""#));
            assert!(request.contains(r#""staff_shift_id":"recorded-till-shift""#));
            assert!(request.contains(r#""collected_by":"cashier_drawer""#));
            assert!(request.contains(r#""receipt_note":"original table receipt""#));
            assert!(request.contains(r#""idempotency_key":"payment:pay-table-sync""#));
        },
    );
    let item = load_sync_item(&db, queue_id);
    let items = vec![&item];
    let api_key = "test-key";
    let synced = sync_payment_items(&mock_url, api_key, "term-table-sync", &db, &items).await;
    assert_eq!(synced, 1);
    server_handle.join().expect("join mock server");
}

#[test]
fn k4b_mark_local_payment_applied_accepts_missing_null_and_legacy_tender_keys() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute("INSERT INTO orders (id,items,total_amount,total_amount_cents,status,sync_status,created_at,updated_at)
            VALUES ('optional-tender-order','[]',10,1000,'completed','synced',datetime('now'),datetime('now'))", []).unwrap();
    conn.execute("INSERT INTO order_payments (id,order_id,method,amount,amount_cents,status,payment_origin,sync_status,sync_state,created_at,updated_at)
            VALUES ('optional-tender-payment','optional-tender-order','cash',10,1000,'completed','terminal','pending','pending',datetime('now'),datetime('now'))", []).unwrap();
    for (cash, change, sent, expected) in [
        (Some(0), Some(0), serde_json::json!({"method":"cash"}), true),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"paymentMethod":"cash"}),
            true,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"method":"cash", "paymentOrigin":null, "cashReceived":null, "cash_received_cents":null, "changeGiven":null, "change_given_cents":null}),
            true,
        ),
        (
            None,
            None,
            serde_json::json!({"payment_method":"cash", "payment_origin":"terminal", "cash_received":0, "change_given":0}),
            true,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"payment_method":"cash", "payment_origin":"terminal", "cash_received":20, "change_given":10}),
            true,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"paymentMethod":"cash", "paymentOrigin":"terminal", "cashReceivedCents":2000, "changeGivenCents":1000}),
            true,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"method":"card"}),
            false,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"method":"cash", "payment_origin":"manual"}),
            false,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"method":"cash", "cash_received":10}),
            false,
        ),
        (
            Some(2000),
            Some(1000),
            serde_json::json!({"method":"cash", "change_given":0}),
            false,
        ),
    ] {
        conn.execute("UPDATE order_payments SET cash_received=?1 / 100.0,cash_received_cents=?1,change_given=?2 / 100.0,change_given_cents=?2,sync_status='pending',sync_state='pending' WHERE id='optional-tender-payment'", params![cash, change]).unwrap();
        assert_eq!(
            mark_local_payment_applied_if_tender_unchanged(
                &conn,
                "optional-tender-payment",
                "2026-11-11T01:00:00Z",
                Some("remote-optional-tender"),
                &sent,
            )
            .unwrap(),
            expected,
            "cash={cash:?}, change={change:?}, sent={sent}"
        );
        let state: String = conn
            .query_row(
                "SELECT sync_state FROM order_payments WHERE id='optional-tender-payment'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, if expected { "applied" } else { "pending" });
    }
}

#[test]
fn k2c_mark_local_payment_applied_tender_guard_ignores_metadata_but_checks_cash_fields() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute("INSERT INTO orders (id,items,total_amount,total_amount_cents,status,sync_status,created_at,updated_at)
            VALUES ('tender-order','[]',10,1000,'completed','synced',datetime('now'),datetime('now'))", []).unwrap();
    conn.execute("INSERT INTO order_payments (id,order_id,method,amount,amount_cents,cash_received,cash_received_cents,
            change_given,change_given_cents,status,payment_origin,sync_status,sync_state,created_at,updated_at)
            VALUES ('tender-payment','tender-order','cash',10,1000,20,2000,10,1000,'completed','manual','pending','pending',datetime('now'),datetime('now'))", []).unwrap();
    let sent: Value = serde_json::from_str(
        &crate::payments::build_payment_sync_payload_for_payment(&conn, "tender-payment").unwrap(),
    )
    .unwrap();
    conn.execute("UPDATE order_payments SET cash_received=10,cash_received_cents=1000,change_given=0,change_given_cents=0 WHERE id='tender-payment'", []).unwrap();
    assert!(!mark_local_payment_applied_if_tender_unchanged(
        &conn,
        "tender-payment",
        "2026-11-11T01:00:00Z",
        Some("remote-tender"),
        &sent
    )
    .unwrap());
    let sent: Value = serde_json::from_str(
        &crate::payments::build_payment_sync_payload_for_payment(&conn, "tender-payment").unwrap(),
    )
    .unwrap();
    conn.execute("UPDATE order_payments SET metadata='{\"receipt\":\"new\"}', updated_at='2026-11-11T00:59:00Z' WHERE id='tender-payment'", []).unwrap();
    assert!(mark_local_payment_applied_if_tender_unchanged(
        &conn,
        "tender-payment",
        "2026-11-11T01:00:00Z",
        Some("remote-tender"),
        &sent
    )
    .unwrap());
    let state: (String, String) = conn
        .query_row(
            "SELECT sync_state,remote_payment_id FROM order_payments WHERE id='tender-payment'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, ("applied".into(), "remote-tender".into()));
}

#[test]
fn mark_local_payment_applied_recomputes_partial_order_status() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, payment_status,
                 sync_status, created_at, updated_at
             ) VALUES (
                 'ord-applied-partial', '[]', 22.0, 2200, 'pending', 'paid',
                 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-applied-partial', 'ord-applied-partial', 'cash', 11.0, 1100, 'completed',
                 'pending', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();

    mark_local_payment_applied(
        &conn,
        "pay-applied-partial",
        "2026-05-21T07:27:05Z",
        Some("remote-pay-applied-partial"),
    )
    .expect("mark payment applied");

    let payment_status: String = conn
        .query_row(
            "SELECT payment_status FROM orders WHERE id = 'ord-applied-partial'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(payment_status, "partially_paid");
}

// Wave 5 Session 7 PR 2: the adjustment dual-queue test was
// retired together with the producer itself (see the retirement
// comment above `mark_local_payment_applied` in sync.rs). There is
// no production caller of the adjustment producer post-v56, and
// the legacy-seed half of the test can't run against a dropped
// `sync_queue` table anyway.

#[test]
fn ensure_canonical_local_z_report_queue_row_writes_to_parity() {
    // Wave 5 Session 7 PR 2a: legacy-seed + legacy-count-==-0
    // halves removed together with the producer's transitional
    // `DELETE FROM sync_queue` drain. The canonical repair row
    // lands on `parity_sync_queue` under `(table_name='z_reports',
    // record_id=row.id)` with `sync_state='pending'` reset on the
    // local `z_reports` row.
    let db = test_db();
    let now = "2026-04-24T12:00:00Z";

    {
        let conn = db.conn.lock().unwrap();
        // staff_shift parent for z_reports.shift_id FK.
        conn.execute(
            "INSERT INTO staff_shifts (
                     id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                     opening_cash_amount, status, calculation_version, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'shift-pr0-z', 'staff-pr0', 'cashier', 'branch-pr0', 'term-pr0', ?1,
                     100.0, 'closed', 2, 'synced', ?1, ?1
                 )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO z_reports (
                     id, shift_id, branch_id, terminal_id, report_date, generated_at,
                     report_json, sync_state, created_at, updated_at
                 ) VALUES (
                     'zr-pr0', 'shift-pr0-z', 'branch-pr0', 'term-pr0',
                     '2026-04-24', ?1, '{\"gross_sales\":123.45}',
                     'failed', ?1, ?1
                 )",
            params![now],
        )
        .unwrap();
    }

    let row = super::LocalHistoricalZReportRow {
        id: "zr-pr0".to_string(),
        branch_id: "branch-pr0".to_string(),
        terminal_id: "term-pr0".to_string(),
        report_date: "2026-04-24".to_string(),
        report_json: serde_json::json!({"gross_sales": 123.45}),
        sync_state: "failed".to_string(),
        sort_key: "2026-04-24T12:00:00Z|zr-pr0".to_string(),
    };

    {
        let conn = db.conn.lock().unwrap();
        super::ensure_canonical_local_z_report_queue_row(&conn, &row, now)
            .expect("z-report canonical requeue must migrate to parity");
    }

    let conn = db.conn.lock().unwrap();
    let parity_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'z_reports' AND record_id = 'zr-pr0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let (op, status, module_type, data): (String, String, String, String) = conn
        .query_row(
            "SELECT operation, status, module_type, data FROM parity_sync_queue
                 WHERE table_name = 'z_reports' AND record_id = 'zr-pr0'
                 ORDER BY created_at DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    let parsed: Value = serde_json::from_str(&data).expect("parity data is json");

    // Local z_reports sync_state reset assertion — proves the
    // downstream UPDATE still fires after the parity cutover.
    let local_sync_state: String = conn
        .query_row(
            "SELECT sync_state FROM z_reports WHERE id = 'zr-pr0'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(
        parity_count, 1,
        "single parity row expected on (z_reports, zr-pr0)"
    );
    assert_eq!(op, "INSERT");
    assert_eq!(status, "pending");
    assert_eq!(module_type, "z_report");
    assert_eq!(parsed["terminal_id"], "term-pr0");
    assert_eq!(parsed["branch_id"], "branch-pr0");
    assert_eq!(parsed["report_date"], "2026-04-24");
    assert_eq!(parsed["report_data"]["gross_sales"], 123.45);
    assert_eq!(
        local_sync_state, "pending",
        "z_reports.sync_state must be reset to 'pending' after canonical requeue"
    );
}

#[test]
fn generic_order_reads_and_payment_recovery_hide_repair_settlements() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (id, remote_id, context) in [
        ("generic-visible-order", "remote-generic-visible", ""),
        (
            "repair-hidden-order",
            "remote-repair-hidden",
            "  RePaIr_SeTtLeMeNt  ",
        ),
    ] {
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, order_number, items, total_amount, total_amount_cents,
                     status, sync_status, payment_status, order_context, created_at, updated_at
                 ) VALUES (?1, ?2, ?1, '[]', 12.0, 1200, 'completed', 'synced', 'paid', ?3,
                           datetime('now'), datetime('now'))",
            params![id, remote_id, context],
        )
        .unwrap();
    }

    let remote_payment = serde_json::json!({
        "id": "remote-repair-payment",
        "order_id": "remote-repair-hidden",
        "payment_method": "cash",
        "amount": 12.0,
        "created_at": "2026-08-26T08:00:00Z",
        "updated_at": "2026-08-26T08:00:00Z"
    });
    assert!(
        sync_remote_payment_into_local_with_context(&conn, &remote_payment)
            .unwrap()
            .is_none()
    );
    assert!(load_local_order_remote_lookup(&conn, "repair-hidden-order")
        .unwrap()
        .is_none());
    drop(conn);

    let visible = get_all_orders(&db).unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["id"], "generic-visible-order");
    assert_eq!(
        get_order_by_id(&db, "repair-hidden-order").unwrap_err(),
        REPAIR_SETTLEMENT_ROUTE_REQUIRED
    );
    assert_eq!(
        create_order(
            &db,
            &serde_json::json!({
                "clientRequestId": "repair-hidden-order",
                "orderContext": "ordinary",
                "items": []
            }),
            &crate::print::NoopPrintQueueInvalidator,
        )
        .unwrap_err(),
        REPAIR_SETTLEMENT_ROUTE_REQUIRED
    );

    let conn = db.conn.lock().unwrap();
    let repair_payment_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id = 'repair-hidden-order'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(repair_payment_count, 0);
}

#[test]
fn generic_adjustment_and_conflict_candidates_exclude_repair_settlements() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, sync_status,
                 order_context, created_at, updated_at
             ) VALUES (
                 'repair-financial-candidate', '[]', 10.0, 1000, 'completed', 'synced',
                 'repair_settlement', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (
                 'repair-financial-payment', 'repair-financial-candidate', 'cash', 10.0, 1000,
                 'completed', 'failed', 'applied', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                 sync_state, created_at, updated_at
             ) VALUES (
                 'repair-financial-adjustment', 'repair-financial-payment',
                 'repair-financial-candidate', 'refund', 2.0, 200, 'repair refund',
                 'waiting_parent', datetime('now'), datetime('now')
             )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_queue (
                 entity_type, entity_id, operation, payload, idempotency_key, status, last_error
             ) VALUES
                 ('payment', 'repair-financial-payment', 'insert', '{}',
                  'repair-financial-payment', 'failed', 'Payment exceeds order total'),
                 ('payment_adjustment', 'repair-financial-adjustment', 'insert', '{}',
                  'repair-financial-adjustment', 'deferred', 'Waiting for parent')",
        [],
    )
    .unwrap();

    assert!(
        collect_applied_payment_queue_reconciliation_candidates(&conn, None)
            .unwrap()
            .is_empty()
    );
    assert!(
        load_local_payment_total_conflict_context(&conn, "repair-financial-payment")
            .unwrap()
            .is_none()
    );
    drop(conn);

    assert!(
        collect_waiting_adjustment_order_ids_missing_canonical_remote_payment_id(&db)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        rebind_waiting_adjustments_to_canonical_duplicate_payments(&db, None).unwrap(),
        0
    );
    assert_eq!(reconcile_deferred_adjustments(&db).unwrap(), 0);
    assert_eq!(
        tauri::async_runtime::block_on(recover_payment_total_conflicts(
            &db,
            "http://127.0.0.1:9",
            "never-send-this-key",
        ))
        .expect("repair-only conflict set must short-circuit before network"),
        0
    );

    let conn = db.conn.lock().unwrap();
    let state: (String, String, String) = conn
        .query_row(
            "SELECT
                     (SELECT status FROM order_payments WHERE id = 'repair-financial-payment'),
                     (SELECT sync_state FROM payment_adjustments
                      WHERE id = 'repair-financial-adjustment'),
                     (SELECT status FROM sync_queue
                      WHERE entity_type = 'payment' AND entity_id = 'repair-financial-payment')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        ("completed".into(), "waiting_parent".into(), "failed".into())
    );
}

#[test]
fn targeted_remote_payment_recovery_for_repair_settlement_never_enters_network_or_mutates() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, items, total_amount, total_amount_cents, status,
                     sync_status, order_context, created_at, updated_at
                 ) VALUES (
                     'repair-targeted-recovery', 'remote-repair-targeted', '[]', 14.0, 1400,
                     'ready', 'synced', 'repair_settlement', datetime('now'), datetime('now')
                 )",
            [],
        )
        .unwrap();
    }

    let outcome =
        tauri::async_runtime::block_on(reconcile_remote_payments_for_local_order_with_context(
            &db,
            "http://127.0.0.1:9",
            "never-send-this-key",
            "repair-targeted-recovery",
        ))
        .expect("repair settlement recovery must short-circuit before network");
    assert_eq!(outcome.changed, 0);
    assert!(outcome.mirrored_payments.is_empty());

    let conn = db.conn.lock().unwrap();
    let state: (String, String, i64) = conn
        .query_row(
            "SELECT status, sync_status,
                        (SELECT COUNT(*) FROM order_payments
                         WHERE order_id = 'repair-targeted-recovery')
                 FROM orders WHERE id = 'repair-targeted-recovery'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, ("ready".into(), "synced".into(), 0));
}

// ------------------------------------------------------------------
// Payments set aside for review (B1, fix review 30/09/2026). A set-aside
// row is never the local representative of a server payment, never
// auto-voided, never re-queued, and its order is never given a tender
// inferred from order-level fields.
// ------------------------------------------------------------------

fn seed_set_aside_cash(db: &DbState, order_id: &str, payment_id: &str) {
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO orders (
                 id, order_number, supabase_id, items, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (?1, 'A-0042', ?2, '[]', 13.0, 1300, 'completed', 'paid', 'synced',
                       '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
        params![order_id, format!("remote-{order_id}")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (?1, ?2, 'cash', 13.0, 1300, 'EUR', 'completed', 'pending', 'syncing',
                       '2026-09-30T10:05:00Z', '2026-09-30T10:05:00Z')",
        params![payment_id, order_id],
    )
    .unwrap();
    let outcome = crate::payment_review::set_aside_already_paid_payment(
        &conn,
        payment_id,
        Some("srv-card-1"),
        "2026-09-30T10:06:00Z",
    )
    .unwrap();
    assert!(matches!(
        outcome,
        crate::payment_review::SetAsideOutcome::SetAside { .. }
    ));
}

fn payment_status_and_remote(db: &DbState, payment_id: &str) -> (String, Option<String>) {
    let conn = db.conn.lock().unwrap();
    conn.query_row(
        "SELECT status, remote_payment_id FROM order_payments WHERE id = ?1",
        params![payment_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn the_mirror_never_adopts_a_set_aside_payment_even_by_its_own_id() {
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-mirror", "pay-sa-cash");
    // A server row that names the set-aside payment's id in its metadata
    // (the exact-identity path) and one with the same method and amount.
    let conn = db.conn.lock().unwrap();
    let mirrored = sync_remote_payment_into_local_with_context(
        &conn,
        &serde_json::json!({
            "id": "srv-card-1",
            "order_id": "remote-ord-sa-mirror",
            "payment_method": "card",
            "currency": "EUR",
            "amount": 13.0,
            "status": "completed",
            "metadata": { "local_payment_id": "pay-sa-cash" }
        }),
    )
    .unwrap()
    .expect("the server's card is mirrored as its own row");
    assert_ne!(mirrored.local_payment_id, "pay-sa-cash");
    drop(conn);

    let (status, remote) = payment_status_and_remote(&db, "pay-sa-cash");
    assert_eq!(status, "duplicate_review");
    assert_eq!(remote, None, "the set-aside cash never takes the card's id");
    let conn = db.conn.lock().unwrap();
    let (method, cents): (String, i64) = conn
        .query_row(
            "SELECT method, amount_cents FROM order_payments WHERE id = 'pay-sa-cash'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((method.as_str(), cents), ("cash", 1300), "never relabelled");
    assert_eq!(
        crate::payments::load_net_paid_for_order(&conn, "ord-sa-mirror").unwrap(),
        13.0,
        "the card counts once"
    );
}

#[test]
fn a_set_aside_payment_is_never_auto_voided_as_a_stale_duplicate_or_overpay() {
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-void", "pay-sa-cash");
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     remote_payment_id, sync_status, sync_state, created_at, updated_at
                 ) VALUES ('pay-canonical-cash', 'ord-sa-void', 'cash', 13.0, 1300, 'EUR',
                           'completed', 'srv-cash-1', 'synced', 'applied',
                           '2026-09-30T10:01:00Z', '2026-09-30T10:01:00Z')",
            [],
        )
        .unwrap();
        let now = "2026-09-30T11:00:00Z";
        assert_eq!(
            resolve_duplicate_payment_total_conflict_with_conn(&conn, "pay-sa-cash", now, None)
                .unwrap(),
            None,
            "the duplicate resolver never voids a set-aside payment"
        );
        assert!(
            resolve_stale_local_payment_total_conflict_with_conn(&conn, "pay-sa-cash", now)
                .unwrap()
                .is_none(),
            "the stale-overpayment review never sees it"
        );
        assert!(
                resolve_payment_total_conflict_with_server_hint_with_conn(
                    &conn,
                    "pay-sa-cash",
                    "HTTP 422: Payment exceeds order total. Order total: 13.00, existing completed: 13.00, payment: 13.00",
                    now,
                )
                .unwrap()
                .is_none(),
                "nor the server-hinted auto-void"
            );
        // Nor is it anyone's canonical representative.
        assert_eq!(
            find_canonical_duplicate_payment_target_with_conn(&conn, "pay-canonical-cash", None)
                .unwrap(),
            None
        );
    }
    assert_eq!(
        payment_status_and_remote(&db, "pay-sa-cash").0,
        "duplicate_review"
    );
}

#[test]
fn waiting_adjustments_of_a_set_aside_payment_are_never_rebound_to_a_sibling() {
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-rebind", "pay-sa-cash");
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     remote_payment_id, sync_status, sync_state, created_at, updated_at
                 ) VALUES ('pay-sibling-cash', 'ord-sa-rebind', 'cash', 13.0, 1300, 'EUR',
                           'completed', '44444444-4444-4444-8444-444444444444', 'synced', 'applied',
                           '2026-09-30T10:01:00Z', '2026-09-30T10:01:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO payment_adjustments (
                     id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                     sync_state, created_at, updated_at
                 ) VALUES ('adj-sa', 'pay-sa-cash', 'ord-sa-rebind', 'refund', 1.0, 100,
                           'test', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    }
    assert_eq!(
        rebind_waiting_adjustments_to_canonical_duplicate_payments(&db, None).unwrap(),
        0
    );
    let conn = db.conn.lock().unwrap();
    let parent: String = conn
        .query_row(
            "SELECT payment_id FROM payment_adjustments WHERE id = 'adj-sa'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parent, "pay-sa-cash");
    drop(conn);
    assert!(
        collect_waiting_adjustment_order_ids_missing_canonical_remote_payment_id(&db)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_set_aside_payment_is_never_queued_or_linked_again() {
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-queue", "pay-sa-cash");
    let conn = db.conn.lock().unwrap();
    upsert_payment_sync_queue_row(
        &conn,
        "pay-sa-cash",
        r#"{"paymentId":"pay-sa-cash","orderId":"ord-sa-queue","method":"cash","amount":13.0}"#,
        "pending",
        0,
        None,
        None,
        None,
        "2026-09-30T11:00:00Z",
    )
    .unwrap();
    crate::payments::refresh_payment_sync_queue_entry(&conn, "pay-sa-cash").unwrap();
    mark_local_payment_applied(&conn, "pay-sa-cash", "2026-09-30T11:00:00Z", Some("srv-x"))
        .unwrap();
    let queued: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE record_id = 'pay-sa-cash'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(queued, 0);
    let (status, remote, sync_state): (String, Option<String>, String) = conn
            .query_row(
                "SELECT status, remote_payment_id, sync_state FROM order_payments WHERE id = 'pay-sa-cash'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert_eq!(
        (status.as_str(), remote, sync_state.as_str()),
        ("duplicate_review", None, "applied")
    );
}

#[test]
fn an_order_holding_a_set_aside_payment_never_gets_an_inferred_tender() {
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-reconstruct", "pay-sa-cash");
    let conn = db.conn.lock().unwrap();
    let applied = apply_remote_orders_page(
        &conn,
        vec![serde_json::json!({
            "id": "remote-ord-sa-reconstruct",
            "status": "completed",
            "payment_status": "paid",
            "payment_method": "cash",
            "total_amount": 13.0,
            "updated_at": "2026-09-30T10:10:00Z"
        })],
    );
    assert!(applied.error.is_none(), "{:?}", applied.error);
    assert_eq!(
        crate::payments::load_net_paid_for_order(&conn, "ord-sa-reconstruct").unwrap(),
        0.0
    );
}

/// Round 3 item DR5 (01/10/2026): the set-aside restore stopped at the
/// first failure in a fixed order (`ORDER BY order_id`), so one order the
/// server could not answer for held every later one forever. A failed
/// restore now sends that order to the back of the line.
#[tokio::test(flavor = "current_thread")]
async fn a_failing_set_aside_restore_never_blocks_the_orders_after_it() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-set-aside")]);
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-first", "pay-sa-first");
    seed_set_aside_cash(&db, "ord-sa-second", "pay-sa-second");
    {
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            crate::payment_review::orders_awaiting_ledger_restore(&conn, 25).unwrap(),
            vec!["ord-sa-first".to_string(), "ord-sa-second".to_string()]
        );
    }

    // Nothing answers: the first order fails and the pass stops.
    let mirrored = restore_ledgers_after_set_aside(&db, "http://127.0.0.1:9", "api-key")
        .await
        .expect("a failed restore is retried, never an error");
    assert_eq!(mirrored, 0);

    let conn = db.conn.lock().unwrap();
    assert_eq!(
        crate::payment_review::orders_awaiting_ledger_restore(&conn, 25).unwrap(),
        vec!["ord-sa-second".to_string(), "ord-sa-first".to_string()],
        "the next pass starts with the order not tried yet"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn the_sync_pass_restores_the_server_ledger_of_a_set_aside_order_once() {
    let _keyring = crate::tests::fake_keyring::install_seeded([("terminal_id", "term-set-aside")]);
    let db = test_db();
    seed_set_aside_cash(&db, "ord-sa-restore", "pay-sa-cash");
    let ledger = serde_json::json!({
        "success": true,
        "payments": [{
            "id": "srv-card-1",
            "order_id": "remote-ord-sa-restore",
            "payment_method": "card",
            "currency": "EUR",
            "amount": 13.0,
            "status": "completed",
            "metadata": { "local_payment_id": "android-card" }
        }]
    })
    .to_string();
    let server = crate::tests::fake_http::MockServer::new(ledger);

    let mirrored = restore_ledgers_after_set_aside(&db, &server.url, "api-key")
        .await
        .expect("restore");
    assert_eq!(mirrored, 1);
    // Stamped: the next pass does not fetch it again.
    let requests_after_first = server.count();
    let again = restore_ledgers_after_set_aside(&db, &server.url, "api-key")
        .await
        .expect("second pass");
    assert_eq!(again, 0);
    assert_eq!(
        server.count(),
        requests_after_first,
        "nothing left to restore"
    );

    let conn = db.conn.lock().unwrap();
    let rows: Vec<(String, String, i64)> = {
        let mut statement = conn
            .prepare(
                "SELECT status, method, amount_cents FROM order_payments
                     WHERE order_id = 'ord-sa-restore' ORDER BY status, method",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        rows,
        vec![
            ("completed".to_string(), "card".to_string(), 1300),
            ("duplicate_review".to_string(), "cash".to_string(), 1300),
        ]
    );
    let payment_status: String = conn
        .query_row(
            "SELECT payment_status FROM orders WHERE id = 'ord-sa-restore'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(payment_status, "paid");
}

/// Legacy queue rows of every kind that exists today, plus a type added
/// later, all failed; two disposable ones failed and one pending.
fn seed_failed_queue_rows(db: &DbState, updated_at: &str) {
    let conn = db.conn.lock().unwrap();
    for (id, entity_type) in [
        (1, "order"),
        (2, "payment"),
        (3, "payment_adjustment"),
        (4, "shift"),
        (5, "shift_expense"),
        (6, "staff_payment"),
        (7, "driver_earning"),
        (8, "z_report"),
        (9, "loyalty_transaction"),
        (10, "stock_movements"),
        (11, "customers"),
        (12, "menu_items"),
    ] {
        conn.execute(
            "INSERT INTO sync_queue (
                     id, entity_type, entity_id, operation, payload, idempotency_key,
                     status, retry_count, max_retries, last_error, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 'insert', '{}', ?4, 'failed', 5, 5, 'HTTP 500', ?5, ?5)",
            params![
                id,
                entity_type,
                format!("entity-{id}"),
                format!("idem-{id}"),
                updated_at
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO sync_queue (
                 id, entity_type, entity_id, operation, payload, idempotency_key,
                 status, created_at, updated_at
             ) VALUES (13, 'customers', 'entity-13', 'update', '{}', 'idem-13', 'pending', ?1, ?1)",
        params![updated_at],
    )
    .unwrap();
}

fn queued_entity_types(db: &DbState) -> Vec<String> {
    let conn = db.conn.lock().unwrap();
    let mut statement = conn
        .prepare("SELECT entity_type FROM sync_queue ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap()
}

/// "Clear failed" deleted every failed legacy row, the day's payments and
/// shifts included (fix review 30/09/2026, Android 1.0.13 parity). Only
/// disposable rows go now; a failed row of a type added later stays too.
#[test]
fn clearing_failed_rows_never_deletes_a_financial_row() {
    let db = test_db();
    seed_failed_queue_rows(&db, "2026-09-30T10:00:00Z");

    let (cleared, kept) = {
        let conn = db.conn.lock().unwrap();
        clear_failed_disposable_sync_rows(&conn).unwrap()
    };

    assert_eq!(cleared, 2, "only the failed customer and menu rows");
    assert_eq!(kept, 10);
    assert_eq!(
        queued_entity_types(&db),
        vec![
            "order",
            "payment",
            "payment_adjustment",
            "shift",
            "shift_expense",
            "staff_payment",
            "driver_earning",
            "z_report",
            "loyalty_transaction",
            "stock_movements",
            "customers",
        ],
        "every financial row, the unknown type and the pending row stay"
    );
}

/// The once-per-session prune deleted failed legacy rows of every kind
/// after 30 days, payments and shifts included. It follows the same
/// allow-list now.
#[test]
fn pruning_old_failures_never_deletes_a_financial_row() {
    let db = test_db();
    seed_failed_queue_rows(&db, "2026-01-01 00:00:00");

    let pruned = prune_old_sync_failures(&db).unwrap();

    assert_eq!(pruned, 2, "only the old failed customer and menu rows");
    let kept = queued_entity_types(&db);
    for financial in [
        "order",
        "payment",
        "payment_adjustment",
        "shift",
        "z_report",
    ] {
        assert!(
            kept.iter().any(|entity_type| entity_type == financial),
            "{financial} row kept: {kept:?}"
        );
    }
    assert!(!kept.iter().any(|entity_type| entity_type == "menu_items"));
}

/// Salon simulation #79 (29/11/2026, sampled live): a server change made inside the till's own push (the
/// server completes a paid service sale in the payment's transaction) carries the server's clock, before the
/// stamp the till writes after that push. The pull judged it «stale» by comparing the two clocks, skipped it,
/// and moved its cursor past it: the till kept the order pending at version 2 while the server was at 5.
/// The server's order version decides instead, as on Android; a lower version never overwrites.
#[test]
fn a_newer_server_version_applies_even_when_its_clock_is_behind_the_till() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut row = b449_list_row_for_test();
    row["id"] = json!("r79-remote");
    row["order_number"] = json!("ORD-29112026-00079");
    row["platform"] = Value::Null;
    row["ghost_metadata"] = Value::Null;
    row["order_type"] = json!("pickup");
    row["status"] = json!("pending");
    row["version"] = json!(2);
    row["updated_at"] = json!("2026-11-29T03:38:16.794Z");
    assert!(apply_remote_orders_page(&conn, vec![row.clone()])
        .error
        .is_none());
    let local_id: String = conn
        .query_row(
            "SELECT id FROM orders WHERE supabase_id='r79-remote'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // The till stamps its copy after its own push (its clock, later than the server's change).
    conn.execute(
        "UPDATE orders SET updated_at='2026-11-29T03:38:32.417+00:00' WHERE id=?1",
        params![local_id],
    )
    .unwrap();

    let mut completed = row.clone();
    completed["status"] = json!("completed");
    completed["version"] = json!(5);
    completed["updated_at"] = json!("2026-11-29T03:38:32.329Z");
    assert!(apply_remote_orders_page(&conn, vec![completed])
        .error
        .is_none());
    let (status, remote_version): (String, Option<i64>) = conn
        .query_row(
            "SELECT status, remote_version FROM orders WHERE id=?1",
            params![local_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(remote_version, Some(5));

    // An older server version never overwrites what the till has, whatever its clock says.
    let mut older = row;
    older["status"] = json!("ready");
    older["version"] = json!(4);
    older["updated_at"] = json!("2026-11-29T04:00:00Z");
    assert!(apply_remote_orders_page(&conn, vec![older]).error.is_none());
    let status: String = conn
        .query_row(
            "SELECT status FROM orders WHERE id=?1",
            params![local_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "completed");
}

/// Release 1.4.124 (06/10/2026): legacy shift retries, the revival of a
/// parent-wait escalation, the legacy reconciliation refusal and the
/// pulled order's cents.
mod money_sync_regressions {
    use super::*;

    /// The legacy shift path marked a remote-handover lock refusal as a
    /// permanent failure: the same close succeeds once the shift is free.
    /// A frozen snapshot stays permanent.
    #[test]
    fn the_legacy_shift_classifier_retries_the_remote_handover_lock() {
        for retryable in [
            "Update drawer closing_amount failed: REMOTE_HANDOVER_RETRY",
            "Insert closed shift failed: could not obtain lock on row in relation \"staff_shifts\"",
            "Shift sync failed (HTTP 409): {\"code\":\"55P03\"}",
            "lock_not_available",
        ] {
            assert!(
                is_retryable_shift_sync_error(Some(retryable)),
                "{retryable}"
            );
        }
        for permanent in [
            "Update drawer closing_amount failed: REMOTE_HANDOVER_SNAPSHOT_FROZEN",
            "Shift currency does not match the recorded currency",
        ] {
            assert!(
                !is_retryable_shift_sync_error(Some(permanent)),
                "{permanent}"
            );
        }
    }

    /// A payment whose parity row escalated to a conflict after 50
    /// parent-order deferrals had its mirror turned `failed`; only
    /// `waiting_parent` rows were ever revived, so it stayed parked after
    /// its offline order synced. It is revived now, with an audit entry.
    #[test]
    fn a_parent_wait_escalation_is_revived_once_its_order_synced() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents,
                                     status, sync_status, created_at, updated_at)
                 VALUES ('order-was-offline', '10000000-0000-4000-8000-0000000000aa', '[]',
                         8.0, 800, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                                             status, sync_status, sync_state, created_at, updated_at)
                 VALUES ('pay-escalated', 'order-was-offline', 'cash', 8.0, 800, 'completed',
                         'failed', 'failed', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
        conn.execute(
                "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id, created_at,
                     attempts, retry_delay_ms, priority, module_type, conflict_strategy, version,
                     status, error_message
                 ) VALUES (
                     'q-escalated', 'payments', 'pay-escalated', 'INSERT',
                     '{\"paymentId\":\"pay-escalated\",\"orderId\":\"order-was-offline\"}', 'org-1',
                     datetime('now'), 50, 5000, 1, 'payment', 'manual', 1, 'conflict',
                     'Deferred too many times (50× \"Waiting for parent order sync\"); escalated to conflict'
                 )",
                [],
            )
            .unwrap();
        // Another conflict on another payment is a row the office
        // disagreed with: it stays for review.
        conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                                             status, sync_status, sync_state, created_at, updated_at)
                 VALUES ('pay-real-conflict', 'order-was-offline', 'card', 1.0, 100, 'completed',
                         'failed', 'failed', datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id, created_at,
                     attempts, retry_delay_ms, priority, module_type, conflict_strategy, version,
                     status, error_message
                 ) VALUES (
                     'q-real-conflict', 'payments', 'pay-real-conflict', 'INSERT', '{}', 'org-1',
                     datetime('now'), 1, 5000, 1, 'payment', 'manual', 1, 'conflict',
                     'SERVER_CONFLICT_PAYMENT_CONFLICT: Payment conflicts with the server'
                 )",
            [],
        )
        .unwrap();
        drop(conn);

        assert_eq!(reconcile_deferred_payments(&db).unwrap(), 1);

        let conn = db.conn.lock().unwrap();
        let revived: (String, i64, Option<String>, String) = conn
            .query_row(
                "SELECT q.status, q.attempts, q.error_message, op.sync_state
                     FROM parity_sync_queue q JOIN order_payments op ON op.id = q.record_id
                     WHERE q.id = 'q-escalated'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            revived,
            ("pending".to_string(), 0, None, "pending".to_string())
        );
        let audited: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_retry_schedule_audit_v1
                     WHERE queue_id = 'q-escalated' AND outcome = 'parent_wait_revived'
                       AND json_extract(before_json, '$.status') = 'conflict'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audited, 1, "the scheduling it had is audited");
        let untouched: (String, String) = conn
            .query_row(
                "SELECT q.status, op.sync_state
                     FROM parity_sync_queue q JOIN order_payments op ON op.id = q.record_id
                     WHERE q.id = 'q-real-conflict'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(untouched, ("conflict".to_string(), "failed".to_string()));
    }

    /// The legacy payment path burned its retries on a typed
    /// reconciliation refusal and ended `failed`. The money moved at the
    /// till, so it is set aside for review like the parity path does.
    #[tokio::test(flavor = "current_thread")]
    async fn a_legacy_reconciliation_refusal_sets_the_payment_aside() {
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", "term-reconcile")]);
        let (db, queue_id, _) = legacy_lock_retry_fixture(false);
        let item = claim_pending_sync_items(&db.conn.lock().unwrap(), 1)
            .unwrap()
            .remove(0);
        let (url, server) = spawn_status_json_server(
            409,
            r#"{"success":false,"code":"PAYMENT_ADMISSION_CONFLICT","error":"The canonical order changed; reconcile the original payment attempt","reconciliation_required":true,"retry_same_identity":true}"#,
        );
        let synced = sync_payment_items(&url, "test-key", "term-reconcile", &db, &[&item]).await;
        server.join().unwrap();
        assert_eq!(synced, 1);
        let conn = db.conn.lock().unwrap();
        let (status, reason): (String, Option<String>) = conn
            .query_row(
                "SELECT status, json_extract(metadata, '$.duplicate_review.reason')
                     FROM order_payments WHERE id = 'lock-payment'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "duplicate_review");
        assert_eq!(reason.as_deref(), Some("reconciliation_required"));
        let queue_status: String = conn
            .query_row(
                "SELECT status FROM sync_queue WHERE id = ?1",
                [queue_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queue_status, "synced", "never retried into a failure");
    }

    /// The typed classifier reads only the reconciliation refusal.
    #[test]
    fn only_a_typed_reconciliation_refusal_is_read_as_one() {
        let refusal = |status: u16, body: &str| {
            crate::payment_review::admin_error_reports_reconciliation_required(
                &api::AdminFetchError::from_http_response_for_test(status, body),
            )
        };
        assert!(refusal(
            409,
            r#"{"success":false,"code":"PAYMENT_REPLAY_CONFLICT","reconciliation_required":true}"#
        ));
        assert!(!refusal(
            409,
            r#"{"success":false,"code":"PAYMENT_ADMISSION_CONFLICT","reconciliation_required":false}"#
        ));
        assert!(!refusal(
            503,
            r#"{"success":false,"code":"PAYMENT_ADMISSION_RETRY_REQUIRED","reconciliation_required":false}"#
        ));
        assert!(!refusal(
            409,
            r#"{"success":false,"code":"PLATFORM_HELD_ORDER","reconciliation_required":true}"#
        ));
    }

    /// The pull moved `total_amount` but left `total_amount_cents`, the
    /// value every reader prefers: a later paid-order edit sent the stale
    /// cents as its original total and got a 409 after money moved.
    #[test]
    fn a_pulled_order_total_refreshes_its_cents() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let remote_order = serde_json::json!({
            "id": "remote-total-moves", "created_at": "2026-10-06T09:00:00Z",
            "order_number": "ORD-TOTAL-MOVES",
            "items": [{ "name": "Espresso", "quantity": 1, "price": 4.5 }],
            "total_amount": 4.5,
            "subtotal": 4.0,
            "tax_amount": 0.5,
            "status": "pending",
            "order_type": "pickup",
            "payment_status": "pending",
            "updated_at": "2026-10-06T09:00:00Z"
        });
        let applied = apply_remote_orders_page(&conn, vec![remote_order.clone()]);
        assert!(applied.error.is_none(), "{:?}", applied.error);
        let local_id = applied
            .newly_materialized_order_ids
            .first()
            .cloned()
            .expect("materialized");

        let mut moved = remote_order;
        moved["items"] = serde_json::json!([
            { "name": "Espresso", "quantity": 1, "price": 4.5 },
            { "name": "Croissant", "quantity": 1, "price": 2.75 }
        ]);
        moved["total_amount"] = serde_json::json!(7.25);
        moved["subtotal"] = serde_json::json!(6.45);
        moved["tax_amount"] = serde_json::json!(0.8);
        moved["updated_at"] = serde_json::json!("2026-10-06T09:05:00Z");
        let again = apply_remote_orders_page(&conn, vec![moved]);
        assert!(again.error.is_none(), "{:?}", again.error);

        let money: (f64, i64, i64, i64) = conn
            .query_row(
                "SELECT total_amount, total_amount_cents, subtotal_cents, tax_amount_cents
                     FROM orders WHERE id = ?1",
                params![local_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(money, (7.25, 725, 645, 80));
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn idle_sync_skips_both_pulls_but_shift_open_and_forced_sync_pull_now() {
    let (url, seen) = spawn_routed_json_server(|request| {
        if request.starts_with("GET /api/pos/orders/sync") {
            (
                200,
                r#"{"orders":[],"has_more":false,"sync_timestamp":"2026-11-11T00:00:00Z"}"#,
            )
        } else if request.starts_with("GET /api/pos/payments") {
            (200, r#"{"payments":[],"has_more":false}"#)
        } else {
            (200, r#"{"success":true,"total":0,"reports":[]}"#)
        }
    });
    let _keyring = cycle_test_keyring(&url);
    let db = test_db();
    let state = SyncState::new();
    for (source, expected) in [
        ("sync_loop", 1),
        ("sync_loop", 1),
        ("force_sync", 2),
        ("sync_loop", 3),
    ] {
        if expected == 3 {
            db.conn.lock().unwrap().execute("INSERT INTO staff_shifts(id,staff_id,role_type,status,check_in_time,created_at,updated_at,branch_id,terminal_id,currency) VALUES('s','staff','cashier','active',datetime('now'),datetime('now'),datetime('now'),'branch','terminal','EUR')",[]).unwrap();
        }
        let _ = run_sync_cycle_with_auth_guard(&db, &state, &NoopTerminalEventSink, source).await;
        for path in ["GET /api/pos/orders/sync", "GET /api/pos/payments"] {
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|line| line.starts_with(path))
                    .count(),
                expected,
                "{path}"
            );
        }
    }
}

#[test]
fn idle_periodic_pull_is_due_at_sixty_seconds() {
    let db = test_db();
    let state = SyncState::new();
    let at = std::time::Instant::now();
    assert!(periodic_pull_due(&db, &state, at));
    assert!(!periodic_pull_due(
        &db,
        &state,
        at + Duration::from_secs(59)
    ));
    assert!(periodic_pull_due(&db, &state, at + Duration::from_secs(60)));
}

#[test]
fn distinct_cash_receipts_are_reviewed_even_when_both_references_are_empty() {
    let db = test_db();
    insert_minimal_order(&db, "sale", "synced");
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("UPDATE orders SET total_amount=10,total_amount_cents=1000 WHERE id='sale';
        INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,remote_payment_id,idempotency_key,sync_status,sync_state,created_at,updated_at)
        VALUES ('first','sale','cash',6,600,'EUR','completed','server-first','key-a','synced','applied',datetime('now'),datetime('now')),
               ('second','sale','cash',6,600,'EUR','completed',NULL,'key-b','failed','failed',datetime('now'),datetime('now'));").unwrap();
    let at = Utc::now().to_rfc3339();
    assert!(
        resolve_duplicate_payment_total_conflict_with_conn(&conn, "second", &at, None)
            .unwrap()
            .is_none()
    );
    conn.execute(
        "UPDATE order_payments SET transaction_ref='cash' WHERE order_id='sale'",
        [],
    )
    .unwrap();
    assert!(
        resolve_duplicate_payment_total_conflict_with_conn(&conn, "second", &at, None)
            .unwrap()
            .is_none()
    );
    resolve_stale_local_payment_total_conflict_with_conn(&conn, "second", &at)
        .unwrap()
        .unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT status FROM order_payments WHERE id='second'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "duplicate_review"
    );
}

#[test]
fn remote_void_leaves_room_for_the_replacement_receipt() {
    let db = test_db();
    insert_minimal_order(&db, "sale", "synced");
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("UPDATE orders SET total_amount=10,total_amount_cents=1000 WHERE id='sale';
        INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,metadata,sync_status,sync_state,created_at,updated_at)
        VALUES ('old','sale','cash',10,1000,'EUR','completed',json_object('canonical_return_status','voided'),'synced','applied',datetime('now'),datetime('now')),
               ('replacement','sale','cash',10,1000,'EUR','completed',NULL,'pending','pending',datetime('now'),datetime('now'));").unwrap();
    assert!(resolve_stale_local_payment_total_conflict_with_conn(
        &conn,
        "replacement",
        &Utc::now().to_rfc3339()
    )
    .unwrap()
    .is_none());
}

#[test]
fn legacy_cancellation_is_not_claimed_until_its_return_is_sent() {
    let db = test_db();
    insert_minimal_order(&db, "sale", "pending");
    let id = insert_order_sync_queue_row(&db, "sale", 10);
    let conn = db.conn.lock().unwrap();
    conn.execute("UPDATE sync_queue SET operation='update',payload=json_object('status','cancelled'),retry_count=9 WHERE id=?1",[id]).unwrap();
    conn.execute("INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key,status)
        VALUES('payment_adjustment','refund','insert',json_object('orderId','sale'),'return','pending')",[]).unwrap();
    let batch = claim_pending_sync_items(&conn, 25).unwrap();
    assert!(batch.iter().all(|row| row.0 != id));
    conn.execute(
        "UPDATE sync_queue SET status='synced' WHERE entity_id='refund'",
        [],
    )
    .unwrap();
    let next = claim_pending_sync_items(&conn, 25).unwrap();
    assert!(next.iter().any(|row| row.0 == id && row.6 == 9));
}

#[test]
fn legacy_create_500_survives_the_attempt_limit_but_not_a_day() {
    let db = test_db();
    let id = insert_order_sync_queue_row(&db, "legacy", 1);
    let item = load_sync_item(&db, id);
    mark_batch_failed(&db, &[&item], "HTTP_500_SERVER_ERROR").unwrap();
    {
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT status FROM sync_queue WHERE id=?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .unwrap(),
            "pending"
        );
        conn.execute("UPDATE sync_queue SET next_retry_at=NULL WHERE id=?1", [id])
            .unwrap();
        assert!(claim_pending_sync_items(&conn, 25)
            .unwrap()
            .iter()
            .any(|row| row.0 == id));
        conn.execute("UPDATE sync_queue SET last_error='HTTP_500_SERVER_ERROR:SINCE_20200101T000000Z' WHERE id=?1",[id]).unwrap();
    }
    let item = load_sync_item(&db, id);
    mark_batch_failed(&db, &[&item], "HTTP_500_SERVER_ERROR").unwrap();
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("SELECT status FROM sync_queue WHERE id=?1", [id], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "failed"
    );
}

#[test]
fn ignored_status_adopts_legacy_reply_only_after_sending_a_marked_patch() {
    let _keyring =
        crate::tests::fake_keyring::install_seeded([("terminal_id", "terminal-sync-test")]);
    let db = test_db();
    insert_minimal_order(&db, "sale", "pending");
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE orders SET supabase_id='remote',status='ready' WHERE id='sale'",
            [],
        )
        .unwrap();
    let queue_id =
        insert_order_update_queue_row(&db, "sale", "in_progress", Some("ready"), None, None);
    let item = load_sync_item(&db, queue_id);
    let (url, server) = spawn_timed_single_json_response_server(
        serde_json::json!({"data":{"id":"remote","status":"completed","status_replay_ignored":true}}).to_string(),
        |request| {
            assert!(request.starts_with("PATCH /api/pos/orders HTTP/1.1"));
            assert!(request.to_ascii_lowercase().contains("x-pos-replay: 1"));
        },
    );
    let outcome = tauri::async_runtime::block_on(sync_order_batch_via_direct_api(
        &db,
        &url,
        "test-api-key",
        "branch",
        &[&item],
    ))
    .unwrap();
    server.join().unwrap();
    assert!(outcome.synced_queue_ids.contains(&queue_id));
}

#[test]
fn queued_cancellation_fields_clear_on_a_legacy_reset() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let body = build_legacy_order_update_patch_body(
        &conn,
        "sale",
        "remote",
        "pending",
        &serde_json::json!({"status":"pending","resetToActive":true,"cancelled_at":null,"cancellationReason":null}),
    );
    for key in [
        "cancelled_at",
        "cancellation_reason",
        "driver_id",
        "driver_name",
    ] {
        assert_eq!(body.get(key), Some(&Value::Null), "{key}");
    }
}

#[test]
fn order_edit_keeps_every_malformed_neighbour_out_of_automatic_replay() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    for (id, data) in [
        ("valid", r#"{"items":[{"quantity":2,"unit_price":11}]}"#),
        ("broken", "{"),
    ] {
        conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,status,error_message)
            VALUES(?1,'orders',?1,'UPDATE',?2,'org','failed','Failed to update order')", params![id,data]).unwrap();
    }
    drop(conn);
    assert_eq!(requeue_order_update_replay_blockers(&db).unwrap(), 1);
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT status FROM parity_sync_queue WHERE id='valid'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "pending"
    );
    assert_eq!(
        conn.query_row(
            "SELECT status FROM parity_sync_queue WHERE id='broken' AND data='{'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "failed"
    );
}

#[test]
fn distinct_cash_receipts_keep_their_own_waiting_returns() {
    let db = test_db();
    insert_minimal_order(&db, "sale", "synced");
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,remote_payment_id,sync_status,sync_state,created_at,updated_at)
        VALUES ('first','sale','cash',6,600,'EUR','completed','11111111-1111-4111-8111-111111111111','synced','applied',datetime('now'),datetime('now')),
               ('second','sale','cash',6,600,'EUR','completed',NULL,'failed','applied',datetime('now'),datetime('now'));
        INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,sync_state,created_at,updated_at)
        VALUES('return','second','sale','refund',1,100,'return','waiting_parent',datetime('now'),datetime('now'));").unwrap();
    drop(conn);
    assert_eq!(
        rebind_waiting_adjustments_to_canonical_duplicate_payments(&db, None).unwrap(),
        0
    );
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT payment_id FROM payment_adjustments WHERE id='return'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "second"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn legacy_empty_history_cannot_admit_old_sales() {
    let db = fresh_test_db();
    let (url, _seen) =
        spawn_routed_json_server(|_| (200, r#"{"success":true,"total":0,"reports":[]}"#));
    let _keys = cycle_test_keyring(&url);
    for _ in 0..2 {
        assert!(recover_order_close(&db, &url, "cycle-test-api-key")
            .await
            .is_err());
        let c = db.conn.lock().unwrap();
        let old = serde_json::json!({"id":"old","created_at":"2025-01-01T20:00:00Z","is_closed":false,"total_amount":12});
        assert!(remote_order_import_z_closed(&c, "old", &old));
        assert!(db::get_setting(&c, "sync", "orders_open_from").is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn legacy_history_keeps_late_sales_after_the_seen_position() {
    let db = fresh_test_db();
    db::set_setting(&db.conn.lock().unwrap(), "sync", "orders_open_from", "").unwrap();
    let (url, _seen) = spawn_routed_json_server(|_| {
        (
            200,
            r#"{"success":true,"total":1,"reports":[{"terminal_id":"terminal-cycle-test","branch_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","period_end_at":"2026-02-16T21:00:00Z","report_data":{"serverOrdersSeenUntil":"2026-02-16T20:00:00Z"}}]}"#,
        )
    });
    let _keys = cycle_test_keyring(&url);
    recover_order_close(&db, &url, "cycle-test-api-key")
        .await
        .unwrap();
    let c = db.conn.lock().unwrap();
    assert_eq!(
        order_import_floor(&c).as_deref(),
        Some("2026-02-16T20:00:00Z")
    );
    let late = serde_json::json!({"id":"late","created_at":"2026-02-16T20:30:00Z","is_closed":false,"total_amount":12});
    assert!(!remote_order_import_z_closed(&c, "late", &late));
    assert!(before_closed_day(&c, "2026-02-16T20:30:00Z"));
}

#[test]
fn closed_payout_without_its_parent_keeps_the_original_for_review() {
    let db = fresh_test_db();
    let c = db.conn.lock().unwrap();
    db::set_setting(&c, "terminal", "terminal_id", "here").unwrap();
    let proof = serde_json::json!({"id":"old","is_closed":true});
    remember_closed_payment_parent(&c, &proof).unwrap();
    let payment = serde_json::json!({"id":"bank","order_id":"old","payment_method":"card","amount":12,"currency":"EUR","status":"completed","created_at":"2026-02-15T12:00:00Z",
        "adjustments":[{"id":"return","adjustment_type":"refund","amount_cents":300,"currency":"EUR","refund_method":"cash","terminal_id":"here","staff_shift_id":"today","cash_handler":"cashier_drawer","client_occurred_at":"2026-02-16T12:00:00Z","created_at":"2026-02-16T12:00:00Z"}]});
    for _ in 0..2 {
        apply_or_retain_remote_payment(&c, &payment).unwrap();
        remember_closed_payment_parent(&c, &proof).unwrap();
    }
    assert_eq!(
        c.query_row(
            "SELECT payload FROM unresolved_remote_payments WHERE id='bank'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        payment.to_string()
    );
}
