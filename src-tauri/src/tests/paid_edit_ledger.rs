use super::*;
fn retained_edit_after_pull_fixture(conn: &Connection) -> (Value, OrderUpdateItemsPayload, String) {
    let mut request = journaled_edit_fixture(conn, false);
    request["items"].as_array_mut().unwrap().pop();
    let mut original = serde_json::json!({"id":"remote-edit","status":"pending","expected_version":1,"items":request["items"]});
    original["client_event_id"] = request["client_event_id"].clone();
    crate::table_session_cache::item_edit_attempt(conn, "legacy-edit", &mut original).unwrap();
    let raw = conn
        .query_row(
            "SELECT request_json FROM table_attempt_recovery_v1",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE table_attempt_recovery_v1 SET status='conflict',generation=1",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE orders SET version=2,remote_version=2,sync_status='synced' WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
    (request, payload, raw)
}

#[test]
fn retained_edit_ack_does_not_start_a_metadata_preflight_after_canonical_pull() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let (_, payload, _) = retained_edit_after_pull_fixture(&conn);
    assert_eq!(
        metadata_item_edit_candidate(&conn, &payload).unwrap(),
        None,
        "the original item edit owns recovery before metadata classification"
    );
}

#[test]
fn retained_edit_ack_does_not_become_a_new_header_edit_after_canonical_pull() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let (request, payload, raw) = retained_edit_after_pull_fixture(&conn);
    assert_eq!(
        try_metadata_only_item_edit(&conn, &payload, &request, None)
            .expect("original recovery must bypass current-version metadata checks"),
        None
    );
    assert_eq!(
        conn.query_row(
            "SELECT request_json FROM table_attempt_recovery_v1",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        raw
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='orders'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='order_header_edit'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

use crate::db;
use rusqlite::{params, Connection};

fn journaled_edit_fixture(conn: &Connection, legacy: bool) -> Value {
    for (category, key, value) in [
        ("terminal", "organization_id", "edit-org"),
        ("terminal", "branch_id", "edit-branch"),
        (
            "terminal",
            "terminal_id",
            "11111111-1111-4111-8111-111111111111",
        ),
        ("restaurant", "store_currency_branch_id", "edit-branch"),
        ("restaurant", "store_currency_available", "true"),
        ("restaurant", "store_currency_source", "branch_country"),
        ("restaurant", "currency", "EUR"),
    ] {
        db::set_setting(conn, category, key, value).unwrap();
    }
    seed_order(conn, "legacy-edit", 6.0, "paid", Some("remote-edit"));
    conn.execute("UPDATE orders SET items=?1 WHERE id='legacy-edit'",[serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":6,"total_price":6}]).to_string()]).unwrap();
    conn.execute("UPDATE orders SET organization_id='edit-org',branch_id='edit-branch',terminal_id='11111111-1111-4111-8111-111111111111',status='pending',order_type='pickup',version=1,remote_version=1,staff_shift_id='edit-shift' WHERE id='legacy-edit'",[]).unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,transaction_ref,created_at,updated_at) VALUES('original-six','legacy-edit','card',6,600,'EUR','completed','synced','applied','manual','CASH-123','now','now')",[]).unwrap();
    conn.execute("UPDATE order_payments SET remote_payment_id='33333333-3333-4333-8333-333333333333' WHERE id='original-six'",[]).unwrap();
    let currency = if legacy { None } else { Some("EUR") };
    conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at) VALUES('edit-shift','cashier','cashier','edit-branch','11111111-1111-4111-8111-111111111111','now','active','pending',?1,'now','now')",[currency]).unwrap();
    conn.execute("INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,opening_amount,opening_amount_cents,currency,opened_at,created_at,updated_at) VALUES('edit-drawer','edit-shift','cashier','edit-branch','11111111-1111-4111-8111-111111111111',0,0,?1,'now','now','now')",[currency]).unwrap();
    serde_json::json!({"orderId":"legacy-edit","client_event_id":"edit-event","expected_version":1,
            "items":[{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":6,"total_price":6},{"name":"Added","quantity":1,"unit_price":4.5,"total_price":4.5}],
            "action":{"type":"collect","payments":[{"method":"cash","amount":4.5,"paymentOrigin":"manual","collectedBy":"cashier_drawer"}]}})
}

/// The fixture's cashier on shift holds the right to return money.
fn cashier_may_refund(conn: &Connection) {
    let roster = serde_json::json!({
        "version": 1, "branch_id": "edit-branch", "synced_at": "2026-10-05T14:00:00Z",
        "staff": [{
            "id": "cashier", "is_active": true, "can_login_pos": true,
            "permissions": ["pos.refunds.process"],
        }],
    });
    db::set_setting(
        conn,
        "staff_auth_cache",
        "branch_edit-branch",
        &roster.to_string(),
    )
    .unwrap();
}

fn run_journaled_edit(conn: &Connection, request: &Value) -> Result<Value, String> {
    let (payload, action) = parse_order_edit_settlement_apply_payload(Some(request.clone()))?;
    apply_journaled_edit_settlement(
        conn,
        "legacy-edit",
        &payload,
        action,
        request,
        "2026-10-05T14:00:00Z",
    )
}

mod win6_tests {
    use super::*;
    use serde_json::json;

    fn refund_request(conn: &Connection) -> Value {
        let mut request = journaled_edit_fixture(conn, false);
        request["items"] = json!([{"id":"22222222-2222-4222-8222-222222222222", "name":"Original",
                "quantity":1,"unit_price":5,"total_price":5}]);
        request["financials"] = json!({"totalAmount":5,"subtotal":5});
        request["action"] = json!({"type":"refund","refunds":[{"paymentId":"original-six",
                "amount":1,"reason":"Edit refund","refundMethod":"card"}]});
        request
    }

    fn authorize(
        conn: &Connection,
        auth: &crate::auth::AuthState,
        request: &Value,
        prepare: bool,
    ) -> Result<(), String> {
        let (payload, action) = parse_order_edit_settlement_apply_payload(Some(request.clone()))?;
        authorize_new_edit_refund(
            conn,
            auth,
            "legacy-edit",
            &payload,
            &action,
            request,
            prepare,
        )
    }

    // Expected red on 06o. Both entry modes refuse before creating even
    // the journal table, with the native reason intact at the IPC boundary.
    #[test]
    #[serial_test::serial]
    fn refund_edit_refusal_leaves_no_event_hold_or_adjustment() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = refund_request(&conn);
        let auth = crate::auth::AuthState::new();
        crate::auth::tests::win3_staff_session(&auth, Utc::now());
        let changes = || {
            conn.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let before = changes();
        for prepare in [true, false] {
            let error = authorize(&conn, &auth, &request, prepare).unwrap_err();
            let error = crate::edit_settlement_recovery::normalize_edit_error(error);
            let refusal: Value = serde_json::from_str(&error).unwrap();
            assert_eq!(refusal["code"], "REAUTH_REQUIRED");
            assert_eq!(refusal["operation"], "refund");
            assert_eq!(refusal["reasonCode"], "approver_required");
            assert_eq!(changes(), before);
            assert!(
                existing_edit_refund_attempt(&conn, "legacy-edit", Some("edit-event"))
                    .unwrap()
                    .is_none()
            );
        }
        // The action flag alone cannot turn a native refund into a free edit.
        request["action"] = json!({"type":"none"});
        let error: Value =
            serde_json::from_str(&authorize(&conn, &auth, &request, false).unwrap_err()).unwrap();
        assert_eq!(error["operation"], "refund");
        assert_eq!(changes(), before);
    }

    // Characterization: no right or session is needed at the refund gate
    // for collection, no delta, or a contact/header edit.
    #[test]
    #[serial_test::serial]
    fn no_refund_guard_for_collection_or_nonfinancial_edits() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let auth = crate::auth::AuthState::new();
        let mut request = journaled_edit_fixture(&conn, false);
        authorize(&conn, &auth, &request, false).unwrap();
        request["items"].as_array_mut().unwrap().pop();
        request["action"] = json!({"type":"none"});
        authorize(&conn, &auth, &request, false).unwrap();
        request["orderUpdates"] =
            json!({"customerName":"Contact", "customerPhone":"", "orderNotes":"Changed"});
        authorize(&conn, &auth, &request, false).unwrap();
    }

    // Characterization: recovery uses the original journal without asking
    // for the refund right, even in a new authentication session.
    #[test]
    #[serial_test::serial]
    fn persisted_refund_resumes_without_new_approval() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = refund_request(&conn);
        prepare_authorized_edit_refund(&conn, "legacy-edit", "edit-event", &request).unwrap();
        let auth = crate::auth::AuthState::new();
        assert_eq!(
            existing_edit_refund_attempt(&conn, "legacy-edit", Some("edit-event"))
                .unwrap()
                .unwrap()["state"],
            "prepared"
        );
        authorize(&conn, &auth, &request, false).unwrap();
        authorize(&conn, &auth, &request, true).unwrap();
        let mut changed = request.clone();
        changed["action"]["refunds"][0]["amount"] = json!(2);
        assert_eq!(
            authorize(&conn, &auth, &changed, false).unwrap_err(),
            "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
        );
    }

    // The held close asks its own approval, for a held refund too.
    #[test]
    #[serial_test::serial]
    fn a_held_refund_reconciles_with_the_held_close_approval() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _isolation = crate::repairs::isolate_lifecycle_for_test();
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            let request = refund_request(&conn);
            prepare_authorized_edit_refund(&conn, "legacy-edit", "edit-event", &request).unwrap();
        }
        let auth = crate::auth::AuthState::new();
        crate::auth::tests::win3_staff_session(&auth, Utc::now());
        let close = || {
            reconcile_unapplied_edit_settlement(
                &db,
                &auth,
                &json!({"orderId":"legacy-edit",
                "client_event_id":"edit-event","reconcile":{"decision":"close_without_money","reason":"Checked drawer"}}),
            )
        };
        assert!(close().is_err());
        cashier_may_refund(&db.conn.lock().unwrap());
        let answer = close().unwrap();
        assert_eq!(answer["state"], "reconciled");
    }
}

#[test]
fn journaled_unclassified_edit_refusal_retains_its_hash_without_raw_detail() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = journaled_edit_fixture(&conn, false);
    let response = crate::edit_settlement_recovery::run(
        &conn,
        "legacy-edit",
        &request,
        |_| Ok(()),
        |_| Err("unexpected PRIVATE_CANARY".into()),
    )
    .unwrap();
    assert_eq!(response["success"], false);
    assert_eq!(response["error"], "EDIT_LOCAL_OPERATION_FAILED");
    assert_eq!(response["edit_detail_hash"], "8a6637f2");
    assert!(!response.to_string().contains("PRIVATE_CANARY"));
    let journal = crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
        .unwrap()
        .unwrap();
    assert_eq!(journal["response"]["edit_detail_hash"], "8a6637f2");
}

#[test]
fn journaled_edit_storage_constraint_has_a_specific_code_and_rolls_back() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = journaled_edit_fixture(&conn, false);
    conn.execute_batch(
        "CREATE TRIGGER edit_payment_storage_refusal BEFORE INSERT ON order_payments
            BEGIN SELECT RAISE(ABORT, 'PRIVATE_CANARY'); END;",
    )
    .unwrap();
    let response = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(response["success"], false);
    assert_eq!(response["error"], "EDIT_LOCAL_STORAGE_CONSTRAINT");
    assert!(response.get("edit_detail_hash").is_none());
    assert!(!response.to_string().contains("PRIVATE_CANARY"));
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT total_amount FROM orders WHERE id='legacy-edit'",
            [],
            |row| row.get::<_, f64>(0)
        )
        .unwrap(),
        6.0
    );
    assert!(crate::edit_settlement_recovery::proven_not_applied(
        &conn,
        "legacy-edit",
        "edit-event"
    )
    .unwrap());
}

fn nine_twenty_edit_collect_fixture(conn: &Connection) -> Value {
    let mut request = journaled_edit_fixture(conn, false);
    let original = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":9.2,"total_price":9.2}]);
    conn.execute("UPDATE orders SET total_amount=9.2,total_amount_cents=920,subtotal=9.2,items=?1 WHERE id='legacy-edit'", [original.to_string()]).unwrap();
    conn.execute(
        "UPDATE order_payments SET amount=9.2,amount_cents=920 WHERE id='original-six'",
        [],
    )
    .unwrap();
    request["items"] = original;
    request["items"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"name":"Added","quantity":1,"unit_price":1.9,"total_price":1.9}));
    request["action"]["payments"][0]["amount"] = serde_json::json!(1.9000000000000004);
    request
}

#[test]
fn edit_preview_exposes_required_collect_cents_for_nine_twenty_to_eleven_ten() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = nine_twenty_edit_collect_fixture(&conn);
    let payload = parse_order_edit_settlement_preview_payload(Some(request)).unwrap();
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["requiredAction"], "collect");
    assert_eq!(preview["requiredCollectCents"], 190);
    assert_eq!(preview["requiredRefundCents"], 0);
}

#[test]
fn edit_preview_returns_zero_required_cents_for_no_money_action() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"].as_array_mut().unwrap().truncate(1);
    request["action"] = serde_json::json!({"type":"none"});
    let payload = parse_order_edit_settlement_preview_payload(Some(request)).unwrap();
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["requiredAction"], "none");
    assert_eq!(preview["requiredCollectCents"], 0);
    assert_eq!(preview["requiredRefundCents"], 0);
}

#[test]
fn journaled_edit_collect_normalizes_float_tail_in_ledger_and_settlement_envelope() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = nine_twenty_edit_collect_fixture(&conn);
    let answer = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    let stored: (f64, i64) = conn.query_row(
            "SELECT amount,amount_cents FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
    assert_eq!(stored, (1.9, 190));
    let push = queued_order_push(&conn, "legacy-edit");
    assert_eq!(
        push["settlement_context"]["payments"][0]["amount_cents"],
        190
    );
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn journaled_edit_refund_normalizes_float_tail_in_ledger_and_settlement_envelope() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"] = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":5.7,"total_price":5.7}]);
    request["action"] = serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":0.1 + 0.2,"reason":"Correction","refundMethod":"card"}]});
    let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["requiredAction"], "refund");
    assert_eq!(preview["requiredCollectCents"], 0);
    assert_eq!(preview["requiredRefundCents"], 30);
    let answer = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    let stored: (f64, i64) = conn.query_row(
            "SELECT amount,amount_cents FROM payment_adjustments WHERE idempotency_key='edit:edit-event:refund:0'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
    assert_eq!(stored, (0.3, 30));
    let push = queued_order_push(&conn, "legacy-edit");
    assert_eq!(push["settlement_context"]["refunds"][0]["amount_cents"], 30);
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

fn canonical_preflight_fixture(conn: &Connection, version: i64) -> (Value, Value) {
    let original = crate::edit_settlement_recovery::capture_preflight(conn, "legacy-edit").unwrap();
    let mut order = original.clone();
    order["version"] = serde_json::json!(version);
    order
        .as_object_mut()
        .unwrap()
        .extend(original["headers"].as_object().unwrap().clone());
    let rows = original["payments"].as_array().unwrap();
    let payments:Vec<Value>=rows.iter().map(|p|serde_json::json!({"id":p["id"],"organization_id":"edit-org","branch_id":"edit-branch","order_id":original["id"],
            "payment_method":p["method"],"amount_cents":p["amountCents"],"tip_amount_cents":p["tipCents"],"currency":p["currency"],"status":"completed","metadata":{"payment_origin":"manual"}})).collect();
    let adjustments:Vec<Value>=rows.iter().filter(|p|p["returnedCents"].as_i64().unwrap()>0).map(|p|serde_json::json!({"payment_id":p["id"],"organization_id":"edit-org","branch_id":"edit-branch","order_id":original["id"],"adjustment_type":"refund","amount_cents":p["returnedCents"]})).collect();
    let remote = serde_json::json!({"order":order,"payments":payments,"adjustments":adjustments,"retained_paid_cents":original["paidCents"]});
    (original, remote)
}

fn prepare_fresh_canonical_edit(conn: &Connection, request: &mut Value, version: i64) {
    let (original, remote) = canonical_preflight_fixture(conn, version);
    let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight(
        conn,
        "legacy-edit",
        request["client_event_id"].as_str().unwrap(),
        &original,
        &remote,
    )
    .unwrap();
    request["expected_version"] = serde_json::json!(wire);
    request["expected_local_version"] = serde_json::json!(local);
}

// ORD-00008: the picker stays open across a pull of an already verified revision.
const PICKUP_REFUND_PROOF_KEY: &str =
    "edit-org:edit-branch:11111111-1111-4111-8111-111111111111:edit-event";

fn pickup_refund_proof(conn: &Connection) -> Value {
    serde_json::from_str(
        &db::get_setting(
            conn,
            "edit_settlement_preflight_v1",
            PICKUP_REFUND_PROOF_KEY,
        )
        .unwrap(),
    )
    .unwrap()
}

/// The till's remote revision when the preview recorded its proof. The
/// generic reset acknowledgement projects no revision, so the realistic
/// case is the one the acknowledgement left (`AsAcknowledged`).
#[derive(Clone, Copy, Debug)]
enum RemoteBeforePreview {
    Verified,
    AsAcknowledged,
    Unknown,
}

const REMOTE_BEFORE_PREVIEW: [RemoteBeforePreview; 3] = [
    RemoteBeforePreview::Verified,
    RemoteBeforePreview::AsAcknowledged,
    RemoteBeforePreview::Unknown,
];

fn request_remote(remote_before: RemoteBeforePreview) -> Value {
    match remote_before {
        RemoteBeforePreview::Verified => serde_json::json!(8),
        RemoteBeforePreview::AsAcknowledged => serde_json::json!(7),
        RemoteBeforePreview::Unknown => Value::Null,
    }
}

fn preview_pickup_refund_after_reset(
    conn: &mut Connection,
    remote_before: RemoteBeforePreview,
) -> (Value, Value) {
    let mut request = journaled_edit_fixture(conn, false);
    conn.execute(
        "UPDATE orders SET supabase_id='4f1a0e2c-1111-4111-8111-000000000019',
             status='completed',version=7,remote_version=7,currency='EUR' WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    reset_order_to_active_locally(conn, "legacy-edit", "2026-12-05T18:21:39Z").unwrap();
    let answer = serde_json::json!({"success":true,"data":{
        "id":"4f1a0e2c-1111-4111-8111-000000000019","status":"pending","version":8
    }});
    let sent =
        crate::sync_queue::apply_ack_for_test(conn, "orders", "legacy-edit", &answer).unwrap();
    assert_eq!(sent["status"], "pending");
    let acknowledged =
        crate::edit_settlement_recovery::capture_preflight(conn, "legacy-edit").unwrap();
    assert_eq!(acknowledged["status"], "pending");
    assert_eq!(acknowledged["order_type"], "pickup");
    assert_eq!(acknowledged["localVersion"], 7);
    assert_eq!(acknowledged["remoteVersion"], 7);

    // The generic reset ACK does not project the server revision. `Verified`
    // seeds a remote-only projection (a header or paid-edit acknowledgement
    // can write one); `Unknown` is a mirror that never recorded one.
    match remote_before {
        RemoteBeforePreview::Verified => {
            conn.execute(
                    "UPDATE orders SET remote_version=?1,sync_status='synced',last_synced_at=?2 WHERE id=?3",
                    rusqlite::params![8, "2026-12-05T18:21:39Z", "legacy-edit"],
                )
                .unwrap();
        }
        RemoteBeforePreview::AsAcknowledged => {}
        RemoteBeforePreview::Unknown => {
            conn.execute(
                "UPDATE orders SET remote_version=NULL WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
        }
    }
    let (original, remote) = canonical_preflight_fixture(conn, 8);
    let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight_detailed(
        conn,
        "legacy-edit",
        "edit-event",
        &original,
        &remote,
    )
    .unwrap();
    assert_eq!((wire, local), (8, 7));
    request["expected_version"] = serde_json::json!(wire);
    request["expected_local_version"] = serde_json::json!(local);
    assert_eq!(pickup_refund_proof(conn)["original"], original);

    request["items"] = serde_json::json!([{
        "id":"22222222-2222-4222-8222-222222222222","name":"Original",
        "quantity":1,"unit_price":5.2,"total_price":5.2
    }]);
    let financials = financials_from_server_quote(&serde_json::json!({
        "total_amount":5.2,"subtotal":5.2,"tax_amount":0,"discount_amount":0,
        "delivery_fee":0,"tip_amount":0,"tax_breakdown":[]
    }))
    .unwrap();
    request["financials"] = financials_for_renderer(&financials);
    let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
    let input = quoted_edit_input(conn, "legacy-edit", &payload).unwrap();
    db::set_setting(
            conn,
            "edit_settlement_quote_v1",
            PICKUP_REFUND_PROOF_KEY,
            &serde_json::json!({"orderId":"legacy-edit","input":input,"financials":request["financials"]})
                .to_string(),
        )
        .unwrap();
    let mut preview = preview_edit_settlement_in_connection(conn, &payload).unwrap();
    dry_run_edit_settlement_preview(conn, &payload, &[], &mut preview).unwrap();
    assert_eq!(preview["requiredAction"], "refund");
    assert_eq!(preview["requiredRefundCents"], 80);
    assert!(preview["allowedMethods"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("card")));
    request["action"] = serde_json::json!({"type":"refund","refunds":[{
        "paymentId":"original-six","amount":0.8,"reason":"Correction","refundMethod":"card"
    }]});
    let mut incoming = remote["order"].clone();
    incoming["updated_at"] = serde_json::json!("2026-12-05T18:21:40Z");
    (request, incoming)
}

fn pull_pickup_refund_revision(conn: &Connection, incoming: Value) {
    assert_eq!(
        crate::sync::apply_remote_orders_page_for_test(conn, vec![incoming]),
        None
    );
    let fresh = crate::edit_settlement_recovery::capture_preflight(conn, "legacy-edit").unwrap();
    let mut expected = pickup_refund_proof(conn)["original"].clone();
    assert_eq!(expected["localVersion"], 7);
    expected["localVersion"] = serde_json::json!(8);
    expected["remoteVersion"] = serde_json::json!(8);
    assert_eq!(fresh, expected, "only the revisions may change");
}

fn commit_frozen_pickup_refund(conn: &Connection, request: &Value) -> Value {
    let (payload, action) =
        parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
    let methods = edit_settlement_action_methods(&action);
    apply_journaled_edit_settlement_admitted(
        conn,
        "legacy-edit",
        &payload,
        action,
        request,
        "2026-12-05T18:21:57Z",
        |conn| {
            require_journaled_edit_admission(conn, "legacy-edit", &payload, "edit-event", &methods)
                .map_err(|refusal| refusal.code)
        },
    )
    .unwrap()
}

fn assert_pickup_refund_committed_once(
    conn: &Connection,
    request: &Value,
    remote_before: RemoteBeforePreview,
) {
    let answer = commit_frozen_pickup_refund(conn, request);
    let attempt = crate::edit_settlement_recovery::inspect(conn, "edit-event", "legacy-edit")
        .unwrap()
        .unwrap();
    let held =
        crate::edit_settlement_recovery::pending_financial_events(conn, "legacy-edit").unwrap();
    assert_eq!(attempt["request"], *request);
    assert_eq!(
        answer["success"], true,
        "{answer}, state={}, held={held:?}",
        attempt["state"]
    );
    assert_eq!(attempt["state"], "applied");
    assert!(held.is_empty());
    let proof = pickup_refund_proof(conn);
    assert_eq!(proof["localVersion"], 7);
    assert_eq!(proof["original"]["localVersion"], 7);
    assert_eq!(proof["adoptedLocalVersion"], 8);
    assert_eq!(proof["replacedLocalVersion"], 7);
    match remote_before {
        RemoteBeforePreview::Verified => {
            assert!(proof.get("adoptedRemoteVersion").is_none());
        }
        RemoteBeforePreview::AsAcknowledged => {
            assert_eq!(proof["adoptedRemoteVersion"], 8);
            assert_eq!(proof["replacedRemoteVersion"], 7);
        }
        RemoteBeforePreview::Unknown => {
            assert_eq!(proof["adoptedRemoteVersion"], 8);
            assert_eq!(proof["replacedRemoteVersion"], Value::Null);
        }
    }
    assert_eq!(
        proof["original"]["remoteVersion"],
        request_remote(remote_before)
    );
    assert_eq!(commit_frozen_pickup_refund(conn, request), answer);
    let refunds: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),SUM(amount_cents) FROM payment_adjustments WHERE order_id='legacy-edit'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    assert_eq!(refunds, (1, 80));
    let payments: (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*),SUM(amount_cents) FROM order_payments WHERE order_id='legacy-edit'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(payments, (1, 600));
}

#[test]
fn pickup_refund_commits_after_the_local_version_catches_up() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for remote_before in REMOTE_BEFORE_PREVIEW {
        let db = test_db();
        let mut conn = db.conn.lock().unwrap();
        let (request, incoming) = preview_pickup_refund_after_reset(&mut conn, remote_before);
        pull_pickup_refund_revision(&conn, incoming);
        // The preview's own check stays strict.
        let strict = crate::edit_settlement_recovery::require_canonical_preflight_detailed(
            &conn,
            "legacy-edit",
            "edit-event",
            8,
            7,
        )
        .unwrap_err();
        let moved = match remote_before {
            RemoteBeforePreview::Verified => "local_version",
            _ => "canonical_version",
        };
        assert_eq!(strict.field, Some(moved), "{remote_before:?}");
        assert_pickup_refund_committed_once(&conn, &request, remote_before);
    }
}

#[test]
fn frozen_pickup_refund_replays_after_a_refused_attempt_and_local_catch_up() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for remote_before in REMOTE_BEFORE_PREVIEW {
        let db = test_db();
        let mut conn = db.conn.lock().unwrap();
        let (request, incoming) = preview_pickup_refund_after_reset(&mut conn, remote_before);
        pull_pickup_refund_revision(&conn, incoming);
        // Reopen the same frozen attempt in the state left by an older build.
        assert!(
            crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
                .unwrap()
                .is_none()
        );
        let refused = serde_json::json!({
            "success":false,"code":"EDIT_SETTLEMENT_NOT_APPLIED",
            "error":"EDIT_CANONICAL_ORIGINAL_CHANGED","clientEventId":"edit-event",
            "orderId":"legacy-edit","transactionRolledBack":true,"paymentPersisted":false,
            "requiresReconciliation":true,"requoteAllowed":true
        });
        conn.execute(
            "INSERT INTO edit_settlement_attempts_v1
             (organization_id,branch_id,terminal_id,client_event_id,order_id,request_json,state,created_at,response_json)
             VALUES('edit-org','edit-branch','11111111-1111-4111-8111-111111111111',
                 'edit-event','legacy-edit',?1,'refused','2026-12-05T18:21:57Z',?2)",
            rusqlite::params![request.to_string(), refused.to_string()],
        )
        .unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                .unwrap(),
            ["edit-event"]
        );
        assert_pickup_refund_committed_once(&conn, &request, remote_before);
    }
}

#[test]
fn pickup_refund_refuses_other_drift_even_when_the_local_version_changed() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for (table, drift, field) in [
        ("orders", "status='ready',remote_version=9", "status"),
        ("orders", "order_type='delivery'", "order_type"),
        ("orders", "items='[]'", "items"),
        ("orders", "total_amount=7", "total_amount"),
        ("orders", "customer_name='Changed'", "customer_name"),
        (
            "orders",
            "supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'",
            "supabase_id",
        ),
        ("order_payments", "amount=5,amount_cents=500", "paid_cents"),
        ("order_payments", "method='cash'", "payments"),
        ("orders", "remote_version=9", "canonical_version"),
        ("orders", "remote_version=7", "canonical_version"),
        ("orders", "remote_version=NULL", "canonical_version"),
        ("orders", "version=9", "local_version"),
        ("orders", "version=6", "local_version"),
    ] {
        let db = test_db();
        let mut conn = db.conn.lock().unwrap();
        let (request, incoming) =
            preview_pickup_refund_after_reset(&mut conn, RemoteBeforePreview::Verified);
        pull_pickup_refund_revision(&conn, incoming);
        let id = if table == "orders" {
            "legacy-edit"
        } else {
            "original-six"
        };
        conn.execute(&format!("UPDATE {table} SET {drift} WHERE id=?1"), [id])
            .unwrap();
        let refused = commit_frozen_pickup_refund(&conn, &request);
        assert_eq!(
            refused["error"], "EDIT_CANONICAL_ORIGINAL_CHANGED",
            "{drift}"
        );
        let attempt = crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
            .unwrap()
            .unwrap();
        assert_eq!(attempt["state"], "refused");
        assert_eq!(attempt["request"], request);
        assert_eq!(refused["edit_field"], field, "{drift}");
        assert_eq!(attempt["response"]["edit_field"], field, "{drift}");
        assert!(pickup_refund_proof(&conn)
            .get("adoptedLocalVersion")
            .is_none());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
    }
}

fn prepare_preview_dry_run(
    conn: &Connection,
    request: &mut Value,
) -> (OrderEditSettlementPayload, Value) {
    // A canonical preview needs a synced order with a server UUID, as the
    // other canonical preflight tests set up.
    conn.execute(
            "UPDATE orders SET supabase_id='4f1a0e2c-1111-4111-8111-000000000019',sync_status='synced' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
    prepare_fresh_canonical_edit(conn, request, 1);
    let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
    let (total, subtotal) = resolve_edit_settlement_totals(conn, "legacy-edit", &payload).unwrap();
    let financials = financials_from_server_quote(&serde_json::json!({
        "total_amount":total,"subtotal":subtotal,"tax_amount":0,"discount_amount":0,
        "delivery_fee":0,"tip_amount":0,"tax_breakdown":[]
    }))
    .unwrap();
    request["financials"] = financials_for_renderer(&financials);
    let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
    let proposed = quoted_edit_input(conn, "legacy-edit", &payload).unwrap();
    db::set_setting(conn,"edit_settlement_quote_v1",
            "edit-org:edit-branch:11111111-1111-4111-8111-111111111111:edit-event",
            &serde_json::json!({"orderId":"legacy-edit","input":proposed,"financials":request["financials"]}).to_string()).unwrap();
    // Refuse even a rolled-back attempt to create a journal entry. The
    // preview must call the real writers without entering recovery::run.
    assert!(
        crate::edit_settlement_recovery::inspect(conn, "edit-event", "legacy-edit")
            .unwrap()
            .is_none()
    );
    conn.execute_batch(
        "CREATE TRIGGER preview_must_not_journal BEFORE INSERT ON edit_settlement_attempts_v1
            BEGIN SELECT RAISE(ABORT, 'preview must not journal'); END;",
    )
    .unwrap();
    let mut preview = preview_edit_settlement_superseding(conn, &payload, &[]).unwrap();
    preview["allowedMethods"] = serde_json::json!(["cash", "card"]);
    (payload, preview)
}

/// Compare complete SQLite images, the requested row counts, and every
/// order column as JSON. The canonical proof/quote are stored BEFORE this
/// baseline; only the money/save proof must leave no changes behind.
fn preview_database_snapshot(conn: &Connection) -> (Vec<u8>, Value) {
    let path = std::env::temp_dir().join(format!(
        "small-edit-preview-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let mut counts = serde_json::Map::new();
    for table in [
        "orders",
        "order_payments",
        "payment_adjustments",
        "parity_sync_queue",
        "edit_settlement_attempts_v1",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        counts.insert(table.into(), serde_json::json!(count));
    }
    let mut statement = conn
        .prepare("SELECT * FROM orders WHERE id='legacy-edit'")
        .unwrap();
    let names: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let order = statement
        .query_row([], |row| {
            let mut values = serde_json::Map::new();
            for (index, name) in names.iter().enumerate() {
                use rusqlite::types::ValueRef;
                let value = match row.get_ref(index)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(value) => serde_json::json!(value),
                    ValueRef::Real(value) => serde_json::json!(value),
                    ValueRef::Text(value) => {
                        serde_json::json!(std::str::from_utf8(value).unwrap())
                    }
                    ValueRef::Blob(value) => serde_json::json!(value),
                };
                values.insert(name.clone(), value);
            }
            Ok(Value::Object(values))
        })
        .unwrap();
    (bytes, serde_json::json!({"counts":counts,"order":order}))
}

#[test]
fn edit_preview_dry_run_refuses_missing_child_outbox_before_any_journal() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
    conn.execute_batch(
        "CREATE TRIGGER preview_drop_payment_outbox AFTER INSERT ON parity_sync_queue
            WHEN NEW.table_name='payments'
            BEGIN DELETE FROM parity_sync_queue WHERE id=NEW.id; END;",
    )
    .unwrap();
    let before = preview_database_snapshot(&conn);
    assert_eq!(
        dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap_err(),
        "EDIT_SETTLEMENT_CHILD_OUTBOX_REQUIRED"
    );
    assert_eq!(preview_database_snapshot(&conn), before);
    assert_eq!(before.1["counts"]["edit_settlement_attempts_v1"], 0);
}

#[test]
fn edit_preview_dry_run_removes_cash_on_a_real_cash_only_storage_constraint() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
    // An absent drawer is not a cash-only refusal in today's writer.
    // Exercise a genuine SQLite failure through that writer instead.
    conn.execute_batch(
        "CREATE TRIGGER preview_cash_constraint BEFORE INSERT ON order_payments
            WHEN NEW.method='cash'
            BEGIN SELECT RAISE(ABORT, 'cash constraint'); END;",
    )
    .unwrap();
    let before = preview_database_snapshot(&conn);
    dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
    assert_eq!(preview["allowedMethods"], serde_json::json!(["card"]));
    assert_eq!(
        preview["methodRefusals"],
        serde_json::json!({"cash":"EDIT_LOCAL_STORAGE_CONSTRAINT"})
    );
    assert_eq!(preview_database_snapshot(&conn), before);
}

#[test]
fn edit_preview_dry_run_refuses_changed_currency_before_method_choice() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
    // A shift's currency is fixed once recorded: the till's drawer owner
    // changes to a cashier whose shift runs in another currency.
    conn.execute(
        "UPDATE staff_shifts SET status='closed' WHERE id='edit-shift'",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
            VALUES('chf-shift','chf-cashier','cashier','edit-branch','11111111-1111-4111-8111-111111111111','later','active','pending','CHF','now','now')", []).unwrap();
    let before = preview_database_snapshot(&conn);
    assert_eq!(
        dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap_err(),
        "PAYMENT_CURRENCY_MISMATCH"
    );
    assert!(preview.get("methodRefusals").is_none());
    assert_eq!(preview_database_snapshot(&conn), before);
}

#[test]
fn edit_preview_dry_run_success_leaves_database_byte_for_byte_unchanged() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
    let before = preview_database_snapshot(&conn);
    dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
    assert_eq!(
        preview["allowedMethods"],
        serde_json::json!(["cash", "card"])
    );
    assert_eq!(preview["methodRefusals"], serde_json::json!({}));
    assert_eq!(preview_database_snapshot(&conn), before);
}

#[test]
fn edit_preview_dry_run_refund_and_no_money_leave_database_unchanged() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for total in [5.7, 6.0] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"] = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222",
                "name":"Original","quantity":1,"unit_price":total,"total_price":total}]);
        let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
        let before = preview_database_snapshot(&conn);
        dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
        assert_eq!(
            preview["requiredRefundCents"],
            if total == 5.7 { 30 } else { 0 }
        );
        assert_eq!(
            preview["allowedMethods"],
            serde_json::json!(["cash", "card"])
        );
        assert_eq!(preview_database_snapshot(&conn), before);
    }
}

#[test]
fn edit_preview_refund_action_spreads_exact_cents_in_renderer_order() {
    let preview = serde_json::json!({"requiredAction":"refund","requiredRefundCents":330,"completedPayments":[
        {"id":"cash-original","method":"cash","remainingRefundable":2.0},
        {"id":"platform","method":"card","remainingRefundable":100,"platformSettlement":true},
        {"id":"card-original","method":"card","remainingRefundable":0.1 + 0.2},
        {"id":"card-second","method":"card","remainingRefundable":1.0}
    ]});
    let EditSettlementActionPayload::Refund { refunds } =
        edit_preview_action(&preview, "card").unwrap()
    else {
        panic!("refund action");
    };
    assert_eq!(
        refunds
            .iter()
            .map(|row| (row.payment_id.as_str(), row.amount))
            .collect::<Vec<_>>(),
        vec![
            ("card-original", 0.3),
            ("card-second", 1.0),
            ("cash-original", 2.0)
        ]
    );
    assert!(refunds
        .iter()
        .all(|row| row.refund_method.as_deref() == Some("card")
            && row.staff_id.is_none()
            && row.staff_shift_id.is_none()));
}

#[test]
fn field_nineteen_card_preview_proves_both_methods_with_a_driver_on_screen() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = nine_twenty_edit_collect_fixture(&conn);
    conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
            VALUES('screen-driver','driver','driver','edit-branch','11111111-1111-4111-8111-111111111111','later','active','pending','EUR','now','now')", []).unwrap();
    request["action"]["payments"][0]["method"] = serde_json::json!("card");
    request["action"]["payments"][0]["staffShiftId"] = serde_json::json!("screen-driver");
    let (payload, mut preview) = prepare_preview_dry_run(&conn, &mut request);
    let before = preview_database_snapshot(&conn);
    dry_run_edit_settlement_preview(&conn, &payload, &[], &mut preview).unwrap();
    assert_eq!(preview["requiredAction"], "collect");
    assert_eq!(preview["requiredCollectCents"], 190);
    assert_eq!(
        preview["allowedMethods"],
        serde_json::json!(["cash", "card"])
    );
    assert_eq!(preview_database_snapshot(&conn), before);
}

/// field incident #00055 (27/10/2026) and #19 (02/11/2026): the screen named a
/// collector shift this till could not use, and the card difference was
/// refused on every retry. The till now names its own drawer owner, so the
/// same request saves once and exact retries replay it without new money.
#[test]
fn field_card_edit_with_an_unusable_screen_collector_saves_once_on_the_drawer_owner() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["action"]["payments"][0]["method"] = serde_json::json!("card");
    request["action"]["payments"][0]["staffShiftId"] =
        serde_json::json!("missing-explicit-collector");
    let preview = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
    assert_eq!(
        preview_edit_settlement_in_connection(&conn, &preview).unwrap()["requiredAction"],
        "collect"
    );
    let first = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(first["success"], true, "{first}");
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), first);
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), first);
    let retained = crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
        .unwrap()
        .unwrap();
    assert_eq!(retained["state"], "applied");
    assert_eq!(retained["request"], request);
    let collected: (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(staff_shift_id) FROM order_payments WHERE idempotency_key LIKE 'edit:edit-event:%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
    assert_eq!(collected, (1, "edit-shift".to_string()));
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        conn.query_row(
            "SELECT total_amount FROM orders WHERE id='legacy-edit'",
            [],
            |r| r.get::<_, f64>(0)
        )
        .unwrap(),
        10.5
    );
}

#[test]
fn field_00055_card_delta_after_two_round_preview() {
    for stale_order_shift in [false, true] {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        let lines = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":13.2,"total_price":13.2}]);
        conn.execute("UPDATE orders SET total_amount=13.2,total_amount_cents=1320,subtotal=13.2,items=?1,staff_id=NULL,staff_shift_id=NULL,supabase_id='dd4930fa-0758-4e7f-87c6-acdf3c91130b',currency='EUR' WHERE id='legacy-edit'",[lines.to_string()]).unwrap();
        conn.execute("UPDATE order_payments SET amount=13.2,amount_cents=1320,staff_id=NULL,staff_shift_id=NULL,transaction_ref=NULL WHERE id='original-six'",[]).unwrap();
        conn.execute(
            "UPDATE staff_shifts SET check_in_time='2026-10-27T15:07:00Z' WHERE id='edit-shift'",
            [],
        )
        .unwrap();
        request["items"] = lines;
        request["items"].as_array_mut().unwrap().push(
            serde_json::json!({"name":"Added","quantity":1,"unit_price":3.9,"total_price":3.9}),
        );
        request["action"] = serde_json::json!({"type":"collect","payments":[{"method":"card","amount":3.9,"paymentOrigin":"manual","collectedBy":"cashier_drawer","staffId":"cashier","staffShiftId":"edit-shift"}]});
        if stale_order_shift {
            // Missing renderer attribution is legal (the UUID filter omits it
            // when activeShift is not hydrated). Historical order ownership is
            // not the collector of this new, explicitly at-the-till difference.
            conn.execute("UPDATE orders SET staff_shift_id='historical-shift-not-mirrored' WHERE id='legacy-edit'",[]).unwrap();
            request["action"]["payments"][0]
                .as_object_mut()
                .unwrap()
                .remove("staffShiftId");
            request["action"]["payments"][0]
                .as_object_mut()
                .unwrap()
                .remove("staffId");
        }
        // The first capability round races an ACK advancing canonical revision.
        let (original, mut remote) = canonical_preflight_fixture(&conn, 2);
        conn.execute(
            "UPDATE orders SET remote_version=2 WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "edit-event",
                &original,
                &remote
            )
            .unwrap_err(),
            "EDIT_SETTLEMENT_VERSION_CHANGED"
        );
        let original =
            crate::edit_settlement_recovery::capture_preflight(&conn, "legacy-edit").unwrap();
        remote["order"]["version"] = serde_json::json!(2);
        let (wire, local) = crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "legacy-edit",
            "edit-event",
            &original,
            &remote,
        )
        .unwrap();
        request["expected_version"] = serde_json::json!(wire);
        request["expected_local_version"] = serde_json::json!(local);
        let financials=financials_from_server_quote(&serde_json::json!({"total_amount":17.1,"subtotal":17.1,"tax_amount":0,"discount_amount":0,"delivery_fee":0,"tip_amount":0,"tax_breakdown":[]})).unwrap();
        request["financials"] = financials_for_renderer(&financials);
        let payload = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
        let proposed = quoted_edit_input(&conn, "legacy-edit", &payload).unwrap();
        db::set_setting(&conn,"edit_settlement_quote_v1","edit-org:edit-branch:11111111-1111-4111-8111-111111111111:edit-event",&serde_json::json!({"orderId":"legacy-edit","input":proposed,"financials":request["financials"]}).to_string()).unwrap();
        assert_eq!(
            preview_edit_settlement_in_connection(&conn, &payload).unwrap()["requiredAction"],
            "collect"
        );
        let currency_probe = payments::resolve_local_payment_currency(&conn, &payments::build_payment_record_input(&serde_json::json!({"orderId":"legacy-edit","method":"card","amount":3.9,"paymentOrigin":"manual","collectedBy":"cashier_drawer"})).unwrap());
        let apply = || {
            let (payload, action) =
                parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
            let methods = edit_settlement_action_methods(&action);
            apply_journaled_edit_settlement_admitted(
                &conn,
                "legacy-edit",
                &payload,
                action,
                &request,
                "2026-10-27T21:37:24Z",
                |conn| {
                    require_journaled_edit_admission(
                        conn,
                        "legacy-edit",
                        &payload,
                        "edit-event",
                        &methods,
                    )
                    .map_err(|refusal| refusal.code)
                },
            )
        };
        let answer = apply().unwrap();
        assert_eq!(
            answer["success"], true,
            "stale_order_shift={stale_order_shift}, currency={currency_probe:?}, {answer}"
        );
        assert_eq!(apply().unwrap(), answer);
        let (count, cents): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),SUM(amount_cents) FROM order_payments",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, cents), (2, 1710));
        let original_owner: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT staff_id,staff_shift_id FROM order_payments WHERE id='original-six'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(original_owner, (None, None));
        assert_eq!(
            conn.query_row(
                "SELECT amount_cents FROM order_payments WHERE id='original-six'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1320
        );
        assert_eq!(answer["paymentStatus"], "paid");
        let collector: (String, String, i64, String, String) = conn
                .query_row(
                    "SELECT staff_id,staff_shift_id,amount_cents,method,currency FROM order_payments WHERE id<>'original-six'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .unwrap();
        assert_eq!(
            collector,
            (
                "cashier".into(),
                "edit-shift".into(),
                390,
                "card".into(),
                "EUR".into()
            )
        );
    }
}

#[test]
fn header_correction_menu_metadata_proves_unchanged_items_money_and_replays_original() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"].as_array_mut().unwrap().pop();
    request["orderUpdates"] = serde_json::json!({"customerName":"New name"});
    request["financials"] = serde_json::json!({"totalAmount":6,"deliveryFee":0});
    request["orderNotes"] = serde_json::json!("New customer note");
    conn.execute(
        "UPDATE orders SET special_instructions='Kitchen original' WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-proof' WHERE id='original-six'",[]).unwrap();
    let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
    assert!(is_metadata_only_item_edit(
        &conn,
        "legacy-edit",
        &payload.items,
        payload.order_updates.as_ref(),
        payload.financials.as_ref()
    )
    .unwrap());
    for (key, value) in [
        ("quantity", serde_json::json!(2)),
        ("unit_price", serde_json::json!(7)),
        ("notes", serde_json::json!("Changed item note")),
        (
            "customizations",
            serde_json::json!({"extra":"paid modifier"}),
        ),
    ] {
        let mut changed = payload.items.clone();
        changed[0][key] = value;
        assert!(
            !is_metadata_only_item_edit(
                &conn,
                "legacy-edit",
                &changed,
                payload.order_updates.as_ref(),
                payload.financials.as_ref()
            )
            .unwrap(),
            "{key}"
        );
    }
    assert_eq!(
        try_metadata_only_item_edit(
            &conn,
            &payload,
            &request,
            Some(&header_test_proof(&conn, 1))
        )
        .unwrap(),
        Some("legacy-edit".into())
    );
    let snapshot:(String,String,String,i64)=conn.query_row("SELECT o.customer_name,o.notes,o.special_instructions,p.amount_cents FROM orders o JOIN order_payments p ON p.order_id=o.id WHERE p.id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(
        snapshot,
        (
            "New name".into(),
            "New customer note".into(),
            "Kitchen original".into(),
            600
        )
    );
    conn.execute(
        "UPDATE orders SET remote_version=9,customer_name='Later name' WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    assert!(try_metadata_only_item_edit(&conn, &payload, &request, None)
        .unwrap()
        .is_some());
    assert_eq!(
        conn.query_row(
            "SELECT customer_name FROM orders WHERE id='legacy-edit'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "Later name"
    );
    let mut changed = request.clone();
    changed["orderUpdates"]["customerName"] = serde_json::json!("Changed replay");
    assert_eq!(
        try_metadata_only_item_edit(&conn, &payload, &changed, None).unwrap_err(),
        "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
    );
}

fn header_snapshot_answer(original: &Value, version: i64) -> Value {
    let mut canonical = original["headers"].clone();
    for (key, value) in [
        ("id", original["id"].clone()),
        ("organization_id", original["organizationId"].clone()),
        ("branch_id", original["branchId"].clone()),
        ("status", original["status"].clone()),
        ("version", serde_json::json!(version)),
        (
            "total_amount",
            serde_json::json!(original["totalCents"].as_i64().unwrap() as f64 / 100.0),
        ),
        (
            "items",
            serde_json::from_str(original["items"].as_str().unwrap()).unwrap(),
        ),
        ("notes", original["notes"].clone()),
        (
            "special_instructions",
            original["special_instructions"].clone(),
        ),
    ] {
        canonical[key] = value;
    }
    serde_json::json!({"success":true,"exact_order_lookup":true,"orders":[canonical]})
}
fn header_test_proof(conn: &Connection, version: i64) -> Value {
    let before =
        crate::order_header_preflight::capture(conn, "legacy-edit", &serde_json::json!({}))
            .unwrap();
    crate::order_header_preflight::verify(
        conn,
        "legacy-edit",
        &before,
        &header_snapshot_answer(&before, version),
    )
    .unwrap()
}

#[test]
fn till_screen_bulk_customer_failure_rolls_back_the_first_edit() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    let proof = header_test_proof(&conn, 1);
    let request = serde_json::json!({"orderId":"legacy-edit","customerName":"First",
        "customerPhone":"123","deliveryAddress":"Main 1","deliveryNotes":"Call"});
    let error = crate::db::with_immediate_admission(&conn, || {
        update_customer_headers_in_connection(&conn, request.clone(), Some(&proof))?;
        update_customer_headers_in_connection(&conn, request, Some(&proof))
    })
    .unwrap_err();
    assert_eq!(error, "ORDER_HEADER_SYNC_REQUIRED");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='order_customer_header_edit'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn till_screen_notes_only_patch_preserves_absent_contact() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute(
        "UPDATE orders SET customer_phone=NULL,customer_id='77777777-7777-4777-8777-777777777777' WHERE id='legacy-edit'",
        [],
    ).unwrap();
    let request =
        serde_json::json!({"orderId":"legacy-edit","deliveryNotes":"Call","expectedVersion":1});
    let proof = header_test_proof(&conn, 1);
    update_customer_headers_in_connection(&conn, request, Some(&proof)).unwrap();
    let queue = queued_order_push(&conn, "legacy-edit");
    assert_eq!(queue["delivery_notes"], "Call");
    assert!(queue.get("customer_phone").is_none());
    assert!(queue.get("customer_name").is_none());
    assert!(queue.get("customer_id").is_none());
}

#[test]
fn header_correction_captures_fresh_wire_version_without_rebasing_local_or_money() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced',remote_version=NULL WHERE id='legacy-edit'",[]).unwrap();
    let request = serde_json::json!({"orderId":"legacy-edit","customerName":"Corrected","customerPhone":"123","deliveryAddress":"","deliveryFloor":"2","expectedVersion":1,"expectedLocalVersion":1});
    let before = crate::order_header_preflight::capture(&conn, "legacy-edit", &request).unwrap();
    let mut answer = header_snapshot_answer(&before, 5);
    answer["orders"][0]["payment_method"] = serde_json::json!("card");
    answer["orders"][0]["items"][0]["customizations"] =
        serde_json::json!({"_meta":{"product_name":"Original"}});
    let proof =
        crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &answer).unwrap();
    assert_eq!(
        update_customer_headers_in_connection(&conn, request.clone(), None).unwrap_err(),
        "EDIT_CANONICAL_PREFLIGHT_REQUIRED"
    );
    update_customer_headers_in_connection(&conn, request, Some(&proof)).unwrap();
    let queue = queued_order_push(&conn, "legacy-edit");
    assert_eq!(queue["expected_version"], 5);
    assert_eq!(queue["header_edit_original"], proof);
    assert_eq!(queue["delivery_floor"], "2");
    let (local,remote,amount):(i64,Option<i64>,i64)=conn.query_row("SELECT o.version,o.remote_version,p.amount_cents FROM orders o JOIN order_payments p ON p.order_id=o.id WHERE p.id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!((local, remote, amount), (1, None, 600));
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM recovery_action_log WHERE action_id='order_customer_header_edit' AND json_extract(payload_json,'$.originalProof.canonicalVersion')=5",[],|r|r.get::<_,i64>(0)).unwrap(),1);
}

#[test]
fn header_correction_refuses_changed_canonical_scope_headers_money_items_and_async_local_race() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    let request = serde_json::json!({"expectedVersion":1,"expectedLocalVersion":1});
    let before = crate::order_header_preflight::capture(&conn, "legacy-edit", &request).unwrap();
    let answer = header_snapshot_answer(&before, 5);
    for (key, value) in [
        ("branch_id", serde_json::json!("foreign")),
        ("customer_name", serde_json::json!("Other")),
        ("delivery_floor", serde_json::json!("9")),
        ("total_amount", serde_json::json!(7)),
        ("status", serde_json::json!("cancelled")),
    ] {
        let mut changed = answer.clone();
        changed["orders"][0][key] = value;
        assert!(
            crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &changed).is_err(),
            "{key}"
        );
    }
    let mut changed = answer.clone();
    changed["orders"][0]["items"][0]["quantity"] = serde_json::json!(2);
    assert!(
        crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &changed).is_err()
    );
    assert_eq!(
        crate::order_header_preflight::capture(
            &conn,
            "legacy-edit",
            &serde_json::json!({"expectedVersion":1,"expectedLocalVersion":2})
        )
        .unwrap_err(),
        "ORDER_VERSION_CONFLICT"
    );
    conn.execute(
        "UPDATE orders SET delivery_floor='Later local edit' WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    assert_eq!(
        crate::order_header_preflight::verify(&conn, "legacy-edit", &before, &answer).unwrap_err(),
        "ORDER_VERSION_CONFLICT"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='orders'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn header_correction_offline_keeps_base_and_metadata_proof_binds_intent() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"].as_array_mut().unwrap().pop();
    request["orderUpdates"] = serde_json::json!({"customerName":"Corrected"});
    conn.execute(
        "UPDATE orders SET remote_version=5 WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    let original = crate::order_header_preflight::capture(
        &conn,
        "legacy-edit",
        &serde_json::json!({"expectedVersion":5,"expectedLocalVersion":1}),
    )
    .unwrap();
    let offline = crate::order_header_preflight::offline(
        &conn,
        "legacy-edit",
        &original,
        &crate::api::AdminFetchError::transport("offline"),
    )
    .unwrap();
    assert_eq!(offline["canonicalVersion"], 5);
    assert_eq!(offline["source"], "offline_cached_revision");
    for status in [401, 403, 404, 409, 500] {
        assert!(crate::order_header_preflight::offline(
            &conn,
            "legacy-edit",
            &original,
            &crate::api::AdminFetchError::with_status("refused", status)
        )
        .is_err());
    }
    crate::order_header_preflight::remember(
        &conn,
        "legacy-edit",
        "metadata-event",
        &offline,
        &request,
    )
    .unwrap();
    let mut commit = request.clone();
    commit.as_object_mut().unwrap().remove("expected_version");
    commit["expectedVersion"] = serde_json::json!(5);
    commit["expectedLocalVersion"] = serde_json::json!(1);
    assert_eq!(
        crate::order_header_preflight::remembered(&conn, "legacy-edit", "metadata-event", &commit)
            .unwrap(),
        Some(offline.clone())
    );
    for alias in ["notes", "special_instructions", "order_notes"] {
        let mut changed = commit.clone();
        changed[alias] = serde_json::json!("Changed intent");
        assert_eq!(
            crate::order_header_preflight::remembered(
                &conn,
                "legacy-edit",
                "metadata-event",
                &changed
            )
            .unwrap_err(),
            "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
        );
    }
    commit["orderUpdates"]["customerName"] = serde_json::json!("Different intent");
    assert_eq!(
        crate::order_header_preflight::remembered(&conn, "legacy-edit", "metadata-event", &commit)
            .unwrap_err(),
        "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
    );
    conn.execute(
        "UPDATE order_payments SET amount=7,amount_cents=700 WHERE id='original-six'",
        [],
    )
    .unwrap();
    assert_eq!(
        crate::order_header_preflight::verify_local(&conn, "legacy-edit", &offline).unwrap_err(),
        "ORDER_VERSION_CONFLICT"
    );
}

#[test]
fn metadata_header_correction_uses_fresh_wire_revision_without_touching_provider_receipt() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"].as_array_mut().unwrap().pop();
    request["orderUpdates"] = serde_json::json!({"customerName":"Metadata edit"});
    conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-original' WHERE id='original-six'",[]).unwrap();
    let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
    let proof = header_test_proof(&conn, 5);
    assert_eq!(
        try_metadata_only_item_edit(&conn, &payload, &request, Some(&proof)).unwrap(),
        Some("legacy-edit".into())
    );
    let wire = queued_order_push(&conn, "legacy-edit");
    assert_eq!(wire["expected_version"], 5);
    assert_eq!(wire["header_edit_original"], proof);
    assert_eq!(conn.query_row("SELECT amount_cents || ':' || payment_origin || ':' || transaction_ref FROM order_payments WHERE id='original-six'",[],|r|r.get::<_,String>(0)).unwrap(),"600:terminal:provider-original");
    assert_eq!(
        try_metadata_only_item_edit(&conn, &payload, &request, None).unwrap(),
        Some("legacy-edit".into())
    );
}

#[test]
fn header_correction_ack_advances_version_and_pending_header_cannot_be_overwritten() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
    let first = serde_json::json!({"orderId":"legacy-edit","customerName":"First","customerPhone":"123","deliveryAddress":"","expectedVersion":1});
    update_customer_headers_in_connection(&conn, first.clone(), Some(&header_test_proof(&conn, 1)))
        .unwrap();
    let mut second = first.clone();
    second["customerName"] = serde_json::json!("Second");
    assert_eq!(
        update_customer_headers_in_connection(&conn, second.clone(), None).unwrap_err(),
        "ORDER_HEADER_SYNC_REQUIRED"
    );
    let mut canonical =
        crate::edit_settlement_recovery::capture_order_headers(&conn, "legacy-edit").unwrap();
    canonical["id"] = serde_json::json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
    canonical["organization_id"] = serde_json::json!("edit-org");
    canonical["branch_id"] = serde_json::json!("edit-branch");
    canonical["version"] = serde_json::json!(2);
    canonical["status"] = serde_json::json!("pending");
    crate::sync_queue::apply_ack_for_test(
        &conn,
        "orders",
        "legacy-edit",
        &serde_json::json!({"success":true,"data":canonical}),
    )
    .unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT remote_version FROM orders WHERE id='legacy-edit'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    second["expectedVersion"] = serde_json::json!(2);
    update_customer_headers_in_connection(&conn, second, Some(&header_test_proof(&conn, 2)))
        .unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT customer_name FROM orders WHERE id='legacy-edit'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "Second"
    );
    assert_eq!(
        conn.query_row(
            "SELECT amount_cents FROM order_payments WHERE id='original-six'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        600
    );
}

#[test]
fn header_correction_authoritative_quote_preserves_rules_and_refuses_changed_input() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    let quote = serde_json::json!({"total_amount":9.9,"subtotal":11,"tax_amount":0,"discount_amount":1.1,"discount_percentage":10,"delivery_fee":0,"tip_amount":0,"manual_discount_mode":"percentage","manual_discount_value":10,"coupon_discount_amount":0,"service_fee":0});
    let financials = financials_from_server_quote(&quote).unwrap();
    request["financials"] = financials_for_renderer(&financials);
    let payload = parse_order_edit_settlement_payload_value(request.clone()).unwrap();
    let proof = serde_json::json!({"orderId":"legacy-edit","input":quoted_edit_input(&conn,"legacy-edit",&payload).unwrap(),"financials":request["financials"]});
    db::set_setting(
        &conn,
        "edit_settlement_quote_v1",
        "edit-org:edit-branch:11111111-1111-4111-8111-111111111111:legacy-edit-event",
        &proof.to_string(),
    )
    .unwrap();
    require_original_edit_quote(&conn, "legacy-edit", "legacy-edit-event", &payload).unwrap();
    let mut altered = request;
    altered["financials"]["totalAmount"] = serde_json::json!(10);
    let altered = parse_order_edit_settlement_payload_value(altered).unwrap();
    assert_eq!(
        require_original_edit_quote(&conn, "legacy-edit", "legacy-edit-event", &altered)
            .unwrap_err(),
        "EDIT_CANONICAL_QUOTE_CHANGED"
    );
    let fields = edit_settlement_financial_sync_fields(Some(&financials), 11.0);
    assert_eq!(fields["manual_discount_mode"], "percentage");
    assert_eq!(fields["discountAmount"], 1.1);
    assert_eq!(fields["coupon_discount_amount"], 0);
}

#[test]
fn header_correction_requires_fulfillment_capability_before_confirmation() {
    let original = serde_json::json!({"order_type":"pickup"});
    assert!(validate_fulfillment_repricing_capability(
        &original,
        Some("delivery"),
        &serde_json::json!({"settlement_version":1})
    )
    .is_err());
    assert!(validate_fulfillment_repricing_capability(
        &original,
        Some("pickup"),
        &serde_json::json!({"settlement_version":1})
    )
    .is_ok());
    assert!(validate_fulfillment_repricing_capability(
        &original,
        Some("delivery"),
        &serde_json::json!({"fulfillment_repricing":true})
    )
    .is_ok());
}

#[test]
fn header_correction_paid_conversion_is_atomic_and_preserves_original_money() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
    request["items"] = serde_json::json!([{"id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":7,"total_price":7}]);
    request["orderUpdates"] = serde_json::json!({"orderType":"delivery","customerName":"Selected","customerPhone":"123","deliveryAddress":"New street","deliveryAddressId":null,"deliveryLatitude":null,"deliveryLongitude":null});
    request["financials"] = serde_json::json!({"totalAmount":7,"deliveryFee":0});
    request["action"]["payments"][0]["amount"] = serde_json::json!(1);
    prepare_fresh_canonical_edit(&conn, &mut request, 3);
    let result = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(result["success"], true);
    let row: (String, String, f64) = conn
        .query_row(
            "SELECT order_type,customer_name,total_amount FROM orders WHERE id='legacy-edit'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, ("delivery".into(), "Selected".into(), 7.0));
    let original: (String, i64) = conn
        .query_row(
            "SELECT method,amount_cents FROM order_payments WHERE id='original-six'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(original, ("card".into(), 600));
    let wire:String=conn.query_row("SELECT data FROM parity_sync_queue WHERE table_name='orders' AND record_id='legacy-edit'",[],|r|r.get(0)).unwrap();
    let wire: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(wire["orderType"], "delivery");
    assert_eq!(wire["deliveryAddress"], "New street");
    assert!(wire.get("deliveryLatitude").unwrap().is_null());
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), result);
}

#[test]
fn header_correction_distinguishes_absence_from_clear_and_metadata_preserves_provider_money() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET delivery_address='Old street',delivery_address_id='old-address',delivery_latitude=37,delivery_longitude=23,customer_id='original-customer' WHERE id='legacy-edit'",[]).unwrap();
    conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-proof' WHERE id='original-six'",[]).unwrap();
    update_customer_headers_in_connection(&conn,serde_json::json!({"orderId":"legacy-edit","customerName":"Corrected","customerPhone":"123","deliveryAddress":"New street","deliveryLatitude":null,"deliveryLongitude":null,"expectedVersion":1}),Some(&header_test_proof(&conn,1))).unwrap();
    let row:(Option<String>,Option<f64>,Option<String>,String)=conn.query_row("SELECT delivery_address_id,delivery_latitude,customer_id,customer_name FROM orders WHERE id='legacy-edit'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(
        row,
        (
            None,
            None,
            Some("original-customer".into()),
            "Corrected".into()
        )
    );
    let proof:(String,String,i64)=conn.query_row("SELECT payment_origin,transaction_ref,amount_cents FROM order_payments WHERE id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(proof, ("terminal".into(), "provider-proof".into(), 600));
    let parsed: EditSettlementOrderUpdatesPayload =
        serde_json::from_value(serde_json::json!({"customerEmail":null})).unwrap();
    assert_eq!(parsed.customer_email, Some(Value::Null));
    assert_eq!(parsed.customer_id, None);
    let wire = edit_header_wire_fields(Some(&parsed)).unwrap();
    assert_eq!(wire.get("customer_email"), Some(&Value::Null));
    assert!(!wire.contains_key("customer_id"));
}

#[test]
fn canonical_preflight_captures_remote_version_without_rebasing_local_and_next_acknowledged_edit_works(
) {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
    conn.execute("UPDATE orders SET notes='Internal order note',special_instructions='Keep toppings separate' WHERE id='legacy-edit'",[]).unwrap();
    conn.execute("UPDATE orders SET items=json_set(items,'$[0].customizations',json(?1)) WHERE id='legacy-edit'",[serde_json::json!({"ingredient-a":{"ingredient":{"id":"ingredient-a","price":0},"quantity":1,"isLittle":false,"isWithout":false}}).to_string()]).unwrap();
    prepare_fresh_canonical_edit(&conn, &mut request, 3);
    assert_eq!(request["expected_version"], 3);
    assert_eq!(request["expected_local_version"], 1);
    let response = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), response);
    assert_eq!(
        queued_order_push(&conn, "legacy-edit")["expected_version"],
        3
    );
    assert!(queued_order_push(&conn, "legacy-edit")
        .get("expected_local_version")
        .is_none());
    let frozen = queued_order_push(&conn, "legacy-edit");
    assert_eq!(frozen["notes"], "Internal order note");
    assert_eq!(frozen["special_instructions"], "Keep toppings separate");
    assert!(frozen.get("orderNotes").is_none());
    assert_ne!(
        frozen["items"], request["items"],
        "native merges the preserved recipe before queueing"
    );
    let mut original_items = frozen["items"].clone();
    original_items[1]["id"] = serde_json::json!("55555555-5555-4555-8555-555555555555");
    let canonical_reply = serde_json::json!({"success":true,"data":{
            "id":"44444444-4444-4444-8444-444444444444","organization_id":"edit-org","branch_id":"edit-branch",
            "terminal_id":"11111111-1111-4111-8111-111111111111","version":4,"status":"pending","order_type":"pickup",
            "items":original_items,"total_amount":10.5,"subtotal":10.5,"tax_amount":0,"discount_amount":0,"delivery_fee":0,"tip_amount":0,
            "notes":"Internal order note","special_instructions":"Keep toppings separate"}});
    let parent_wire =
        crate::sync_queue::apply_ack_for_test(&conn, "orders", "legacy-edit", &canonical_reply)
            .unwrap();
    assert_eq!(parent_wire["expected_version"], 3);
    assert_eq!(parent_wire["notes"], "Internal order note");
    assert_eq!(
        parent_wire["special_instructions"],
        "Keep toppings separate"
    );
    assert!(parent_wire.get("order_notes").is_none());
    let revisions: (i64, i64) = conn
        .query_row(
            "SELECT version,remote_version FROM orders WHERE id='legacy-edit'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(revisions, (1, 4));
    let child = frozen["settlement_context"]["payments"][0]["payment_id"]
        .as_str()
        .unwrap();
    let child_wire = crate::sync_queue::apply_ack_for_test(
        &conn,
        "payments",
        child,
        &serde_json::json!({"success":true,"payment_id":child}),
    )
    .unwrap();
    assert_eq!(child_wire["idempotency_key"], "edit:edit-event:payment:0");
    assert_eq!(child_wire["amount_cents"], 450);
    request["client_event_id"] = serde_json::json!("second-canonical-edit");
    request["items"] = original_items;
    request["items"][1]["unit_price"] = serde_json::json!(5.5);
    request["items"][1]["total_price"] = serde_json::json!(5.5);
    request["action"]["payments"][0]["amount"] = serde_json::json!(1);
    prepare_fresh_canonical_edit(&conn, &mut request, 4);
    assert_eq!(request["expected_version"], 4);
    assert_eq!(request["expected_local_version"], 1);
    let second = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(second["success"], true, "{second}");
    assert_eq!(
        queued_order_push(&conn, "legacy-edit")["expected_version"],
        4
    );
    assert_eq!(
        conn.query_row("SELECT SUM(amount) FROM order_payments", [], |r| r
            .get::<_, f64>(0))
            .unwrap(),
        11.5
    );
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), second);
}

#[test]
fn canonical_preflight_rejects_changed_original_contents_scope_money_or_provider_before_any_delta()
{
    let _keyring = crate::tests::fake_keyring::install_empty();
    for changed in [
        "items",
        "notes",
        "scope",
        "money",
        "currency",
        "provider",
        "table",
        "local",
        "missing_money",
    ] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
        if changed == "missing_money" {
            conn.execute("DELETE FROM order_payments", []).unwrap();
        }
        let (original, mut remote) = canonical_preflight_fixture(&conn, 3);
        match changed {
            "items" => {
                remote["order"]["items"][0]["quantity"] = serde_json::json!(2);
                remote["order"]["items"][0]["unit_price"] = serde_json::json!(3);
            }
            "notes" => remote["order"]["notes"] = serde_json::json!("Changed elsewhere"),
            "scope" => remote["order"]["branch_id"] = serde_json::json!("elsewhere"),
            "money" => remote["retained_paid_cents"] = serde_json::json!(500),
            "currency" => remote["payments"][0]["currency"] = serde_json::json!("CHF"),
            "provider" => {
                remote["payments"][0]["metadata"]["provider"] = serde_json::json!("stripe")
            }
            "table" => remote["order"]["table_session_id"] = serde_json::json!("another-check"),
            "local" => {
                conn.execute("UPDATE orders SET version=2 WHERE id='legacy-edit'", [])
                    .unwrap();
            }
            "missing_money" => {}
            _ => unreachable!(),
        }
        assert!(
            crate::edit_settlement_recovery::remember_canonical_preflight(
                &conn,
                "legacy-edit",
                "fresh-event",
                &original,
                &remote
            )
            .is_err(),
            "{changed}"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            if changed == "missing_money" { 0 } else { 1 }
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn canonical_preflight_ignores_cache_decoration_but_preserves_recipe_changes_and_original_unit_price(
) {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
    let mut item = serde_json::json!({"id":"22222222-2222-4222-8222-222222222222","name":"Yogurt bowl","menu_item_id":"66666666-6666-4666-8666-666666666666","quantity":1,"unit_price":6,"total_price":6,
            "customizations":{"_meta":{"product_name":"Yogurt bowl","line_kind":"item"},"ingredient-a":{"ingredient":{"id":"ingredient-a","name":"Sauce","price":0,"pickup_price":2,"category_id":"category"},"quantity":1,"isLittle":false,"isWithout":false}}});
    conn.execute(
        "UPDATE orders SET items=?1 WHERE id='legacy-edit'",
        [serde_json::json!([item]).to_string()],
    )
    .unwrap();
    let (original, mut remote) = canonical_preflight_fixture(&conn, 3);
    item["customizations"] = serde_json::json!([{"ingredient":{"id":"ingredient-a","name":"Sauce","name_el":"Sauce translation","price":0,"dine_in_price":2},"quantity":1,"isLittle":false,"isWithout":false}]);
    item["original_unit_price"] = serde_json::json!(6);
    remote["order"]["items"] = serde_json::json!([item]);
    assert_eq!(
        crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "legacy-edit",
            "fresh-event",
            &original,
            &remote
        )
        .unwrap(),
        (3, 1)
    );
    remote["order"]["items"][0]["customizations"][0]["quantity"] = serde_json::json!(2);
    assert!(
        crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "legacy-edit",
            "fresh-event",
            &original,
            &remote
        )
        .is_err()
    );
    remote["order"]["items"][0]["customizations"][0]["quantity"] = serde_json::json!(1);
    remote["order"]["items"][0]["original_unit_price"] = serde_json::json!(7);
    assert!(
        crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "legacy-edit",
            "fresh-event",
            &original,
            &remote
        )
        .is_err()
    );
}

// 06/10/2026 (1.4.123): a delivery order made from the dashboard was kept
// with tax 0 while the server computed 4.37 of VAT. Converting it to
// pickup was refused as "changed, refresh the order" before the refund
// question. Tax is derived from the compared lines and totals.
#[test]
fn canonical_preflight_ignores_a_different_server_derived_tax() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444',tax_amount=0 WHERE id='legacy-edit'",[]).unwrap();
    let (original, mut remote) = canonical_preflight_fixture(&conn, 3);
    remote["order"]["tax_amount"] = serde_json::json!(4.37);
    assert_eq!(
        crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "legacy-edit",
            "fresh-event",
            &original,
            &remote
        )
        .unwrap(),
        (3, 1)
    );
    // A real change of the money it is derived from is still refused.
    remote["order"]["total_amount"] = serde_json::json!(99);
    assert_eq!(
        crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "legacy-edit",
            "fresh-event",
            &original,
            &remote
        )
        .unwrap_err(),
        "EDIT_CANONICAL_ORIGINAL_CHANGED"
    );
}

#[test]
fn delivery_cash_edit_drawer_delta_becomes_driver_delta_once() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = journaled_edit_fixture(&conn, false);
    conn.execute_batch(
        "INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,currency,created_at,updated_at)
         VALUES('courier-shift','courier','driver','edit-branch','11111111-1111-4111-8111-111111111111',
                'now','active','EUR','now','now');
         UPDATE orders SET order_type='delivery',driver_id='courier',staff_id='courier',
            staff_shift_id='courier-shift',currency='EUR' WHERE id='legacy-edit';
         INSERT INTO driver_earnings(id,driver_id,staff_shift_id,order_id,branch_id,total_earning,
            payment_method,card_amount,card_amount_cents,currency,created_at,updated_at)
         VALUES('earning','courier','courier-shift','legacy-edit','edit-branch',0,'card',6,600,'EUR','now','now');"
    ).unwrap();
    let saved = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(saved["success"], true);
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), saved);
    let (owner, cents, receipts): (String, i64, i64) = conn
        .query_row(
            "SELECT staff_shift_id,amount_cents,(SELECT COUNT(*) FROM order_payments)
         FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((owner.as_str(), cents, receipts), ("courier-shift", 450, 2));
    let tender = crate::order_ownership::courier_order_tender_cents(&conn, "legacy-edit").unwrap();
    assert_eq!((tender.cash_cents, tender.card_cents), (450, 600));
    let push = queued_order_push(&conn, "legacy-edit");
    let receipt = &push["settlement_context"]["payments"][0];
    assert_eq!(receipt["idempotency_key"], "edit:edit-event:payment:0");
    assert_eq!(receipt["amount_cents"], 450);
    assert_eq!(receipt["metadata"]["staff_id"], "courier");
    assert_eq!(receipt["metadata"]["staff_shift_id"], "courier-shift");
    assert_eq!(receipt["metadata"]["collected_by"], "driver_shift");
    let raw: String = conn
        .query_row(
            "SELECT setting_value FROM local_settings WHERE setting_category='local'
         AND setting_key GLOB 'delivery_cash_custody:*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let correction: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        correction["body"]["idempotency_key"],
        receipt["idempotency_key"]
    );
    assert_eq!(correction["body"]["amount_cents"], 450);
    assert_eq!(
        correction["body"]["metadata"]["staff_shift_id"],
        "courier-shift"
    );
}

#[test]
fn journaled_edit_legacy_order_collects_only_delta_and_exact_retry_never_duplicates() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = journaled_edit_fixture(&conn, false);
    let answer = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["nextTotal"], 10.5);
    assert_eq!(answer["paidTotal"], 10.5);
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
    let (count,total,original,currency):(i64,f64,f64,Option<String>)=conn.query_row("SELECT (SELECT COUNT(*) FROM order_payments),(SELECT SUM(amount) FROM order_payments),(SELECT amount FROM order_payments WHERE id='original-six'),currency FROM orders WHERE id='legacy-edit'",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap();
    assert_eq!((count, total, original, currency), (2, 10.5, 6.0, None));
    let mut conflict = request.clone();
    conflict["action"]["payments"][0]["method"] = serde_json::json!("card");
    assert_eq!(
        run_journaled_edit(&conn, &conflict).unwrap_err(),
        "RECOVERY_ORIGINAL_REQUEST_REQUIRED"
    );
    let push = queued_order_push(&conn, "legacy-edit");
    assert_eq!(push["client_event_id"], "edit-event");
    assert_eq!(push["expected_version"], 1);
    let metadata = &push["settlement_context"]["payments"][0]["metadata"];
    assert_eq!(metadata["staff_shift_id"], "edit-shift");
    assert_eq!(metadata["collected_by"], "cashier_drawer");
}

#[test]
fn journaled_edit_null_shift_refusal_keeps_original_money_and_retries_same_confirmed_action() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = journaled_edit_fixture(&conn, true);
    let answer = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(answer["success"], false);
    assert_eq!(answer["transactionRolledBack"], true);
    assert_eq!(answer["requiresReconciliation"], true);
    assert_eq!(answer["error"], "SHIFT_CURRENCY_UNAVAILABLE");
    assert_eq!(
        crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch").unwrap(),
        vec!["legacy-edit"]
    );
    assert!(
        crate::edit_settlement_recovery::pending_financial_edits(&conn, "other-branch")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        crate::edit_settlement_recovery::require_original_financial_attempt(
            &conn,
            "legacy-edit",
            None
        )
        .unwrap_err(),
        "ORDER_EDIT_SETTLEMENT_PENDING"
    );
    let blockers =
        crate::payment_integrity::load_payments_not_saved_blockers(&conn, "edit-branch").unwrap();
    assert!(blockers
        .iter()
        .any(|blocker| blocker.reason_code == "edit_settlement_not_saved"
            && blocker.unsaved_payment.is_none()
            && blocker.difference_cents == 0));
    assert_eq!(
        conn.query_row(
            "SELECT total_amount FROM orders WHERE id='legacy-edit'",
            [],
            |row| row.get::<_, f64>(0)
        )
        .unwrap(),
        6.0
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    // Equivalent of separately authorized legacy adoption; the edit retry
    // itself never changes historical NULL order/payment provenance.
    conn.execute(
        "UPDATE staff_shifts SET currency='EUR' WHERE id='edit-shift'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE cash_drawer_sessions SET currency='EUR' WHERE id='edit-drawer'",
        [],
    )
    .unwrap();
    let retry = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(retry["success"], true, "{retry}");
    assert!(
        crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn journaled_edit_stale_or_shared_order_refuses_without_financial_writes() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for shared in [false, true] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        if shared {
            conn.execute(
                "UPDATE orders SET table_id='shared-table' WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
        } else {
            conn.execute(
                "UPDATE orders SET remote_version=2 WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
        }
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], false);
        assert_eq!(
            answer["error"],
            if shared {
                "TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED"
            } else {
                "EDIT_SETTLEMENT_VERSION_CHANGED"
            }
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

#[test]
fn journaled_edit_refund_then_collect_uses_net_retained_principal_and_original_rows() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"] = serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Changed price","quantity":2,"unit_price":2,"total_price":4}]);
    request["action"] = serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":2,"reason":"Correction","refundMethod":"cash"}]});
    let answer = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["paidTotal"], 4.0);
    assert_eq!(answer["nextTotal"], 4.0);
    let push = queued_order_push(&conn, "legacy-edit");
    assert_eq!(push["settlement_context"]["original_paid_cents"], 600);
    assert_eq!(
        push["settlement_context"]["refunds"][0]["payment_id"],
        "33333333-3333-4333-8333-333333333333"
    );
    assert_eq!(run_journaled_edit(&conn, &request).unwrap(), answer);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    conn.execute(
        "DELETE FROM parity_sync_queue WHERE table_name='orders' AND record_id='legacy-edit'",
        [],
    )
    .unwrap();
    request["client_event_id"] = serde_json::json!("edit-event-2");
    request["items"][0]["unit_price"] = serde_json::json!(2.5);
    request["items"][0]["total_price"] = serde_json::json!(5);
    request["action"] = serde_json::json!({"type":"collect","payments":[{"method":"card","amount":1,"paymentOrigin":"manual","collectedBy":"cashier_drawer"}]});
    let (payload, _) = parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["paidTotal"], 4.0);
    assert_eq!(preview["requiredAction"], "collect");
    let next = run_journaled_edit(&conn, &request).unwrap();
    assert_eq!(next["success"], true, "{next}");
    assert_eq!(next["paidTotal"], 5.0);
    let push = queued_order_push(&conn, "legacy-edit");
    assert_eq!(push["settlement_context"]["original_paid_cents"], 400);
    assert_eq!(
        push["settlement_context"]["payments"][0]["amount_cents"],
        100
    );
    assert_eq!(
        conn.query_row(
            "SELECT amount FROM order_payments WHERE id='original-six'",
            [],
            |row| row.get::<_, f64>(0)
        )
        .unwrap(),
        6.0
    );
}

#[test]
fn journaled_edit_removal_and_equal_total_customization_preserve_original_tender() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for removal in [true, false] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        request["items"] = if removal {
            serde_json::json!([{ "name":"Replacement","quantity":1,"unit_price":4,"total_price":4}])
        } else {
            serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":6,"total_price":6,"notes":"No sugar"}])
        };
        request["action"] = if removal {
            serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":2,"reason":"Remove item","refundMethod":"card"}]})
        } else {
            serde_json::json!({"type":"none"})
        };
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(
            conn.query_row(
                "SELECT amount,method FROM order_payments WHERE id='original-six'",
                [],
                |row| Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?))
            )
            .unwrap(),
            (6.0, "card".into())
        );
    }
}

#[test]
fn journaled_edit_refund_provider_original_is_refused_before_picker_or_writes() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE order_payments SET payment_origin='terminal',transaction_ref='provider-sale' WHERE id='original-six'",[]).unwrap();
    request["items"] = serde_json::json!([{ "id":"22222222-2222-4222-8222-222222222222","name":"Original","quantity":1,"unit_price":4,"total_price":4}]);
    request["action"] = serde_json::json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":2,"reason":"Correction","refundMethod":"cash"}]});
    let (payload, _) = parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
    assert_eq!(
        preview_edit_settlement_in_connection(&conn, &payload).unwrap_err(),
        "EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED"
    );
    assert_eq!(
        run_journaled_edit(&conn, &request).unwrap()["success"],
        false
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn journaled_edit_reply_loss_then_process_restart_reuses_exact_saved_delta() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let test = crate::tests::harness::TestDb::open();
    let (request, original_response) = {
        let conn = test.state.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let response = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(response["success"], true);
        (request, response)
    };
    let test = test.restart();
    let conn = test.state.conn.lock().unwrap();
    assert_eq!(
        run_journaled_edit(&conn, &request).unwrap(),
        original_response
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id='legacy-edit'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    assert_eq!(
        conn.query_row(
            "SELECT amount_cents FROM order_payments WHERE id='original-six'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        600
    );
    assert!(
        crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn journaled_edit_refund_metadata_provider_evidence_refuses_even_with_manual_columns() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for metadata in [
        serde_json::json!({"provider":"stripe"}),
        serde_json::json!({"terminal_processed":true}),
        serde_json::json!({"terminalTransactionId":"original-terminal-sale"}),
    ] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute(
            "UPDATE order_payments SET metadata=?1 WHERE id='original-six'",
            [metadata.to_string()],
        )
        .unwrap();
        assert_eq!(
            validate_manual_edit_refund_originals(&conn, "legacy-edit").unwrap_err(),
            "EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn journaled_edit_preflight_refuses_known_unit_or_scoped_owner_before_confirmation() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for mutation in [
        "UPDATE orders SET currency='CHF' WHERE id='legacy-edit'",
        "UPDATE staff_shifts SET currency='CHF' WHERE id='edit-shift'",
        "UPDATE orders SET order_type='dine-in' WHERE id='legacy-edit'",
        "UPDATE orders SET folio_charged=1 WHERE id='legacy-edit'",
        "UPDATE order_payments SET method='twint' WHERE id='original-six'",
        "UPDATE order_payments SET remote_payment_id=NULL WHERE id='original-six'",
    ] {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, true);
        conn.execute(mutation, []).unwrap();
        let (payload, _) = parse_order_edit_settlement_apply_payload(Some(request)).unwrap();
        assert!(
            preview_edit_settlement_in_connection(&conn, &payload).is_err(),
            "{mutation}"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM order_payments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM payment_adjustments", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn journaled_edit_partial_original_collects_exact_uncovered_difference() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    conn.execute(
        "UPDATE order_payments SET amount=3,amount_cents=300 WHERE id='original-six'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE orders SET payment_status='partially_paid' WHERE id='legacy-edit'",
        [],
    )
    .unwrap();
    // Fix 7 (06/10/2026): an edit collects or returns only the difference
    // it causes. The partly paid order's old 3.00 balance is not collected
    // through the edit; the grown balance stays open for the ordinary
    // payment flow (the settlement contract can only collect it whole).
    request["action"] = serde_json::json!({"type":"none"});
    let (payload, _) = parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
    let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
    assert_eq!(preview["requiredAction"], "none", "{preview}");
    assert_eq!(
        run_journaled_edit(&conn, &request).unwrap()["success"],
        true
    );
    assert_eq!(
        payments::load_principal_paid_for_order(&conn, "legacy-edit").unwrap(),
        3.0
    );
    let envelope = queued_order_push(&conn, "legacy-edit");
    assert_eq!(envelope["settlement_context"]["action"], "none");
    assert_eq!(envelope["settlement_context"]["original_paid_cents"], 300);
    assert_eq!(
        envelope["settlement_context"]["payments"],
        serde_json::json!([])
    );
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

/// A server-known order the checkout marked paid, whose local payment
/// mirror was never written (the 29/09 state).
fn seed_order(
    conn: &Connection,
    order_id: &str,
    total: f64,
    payment_status: &str,
    supabase_id: Option<&str>,
) {
    let total_cents = Cents::round_half_even(total).as_i64();
    let items = serde_json::json!([{
        "name": "Crepe",
        "quantity": 1,
        "unit_price": total,
        "total_price": total,
    }])
    .to_string();
    let sync_status = if supabase_id.is_some() {
        "synced"
    } else {
        "pending"
    };
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, subtotal, subtotal_cents, total_amount, total_amount_cents,
                 status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?4, ?5, 'completed', ?6, ?7,
                 '2026-09-29T11:05:13Z', '2026-09-29T11:05:13Z'
             )",
        params![
            order_id,
            supabase_id,
            items,
            total,
            total_cents,
            payment_status,
            sync_status,
        ],
    )
    .expect("seed order");
}

fn insert_completed_payment(
    conn: &Connection,
    payment_id: &str,
    order_id: &str,
    method: &str,
    amount: f64,
) {
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'completed', 'synced', 'applied', datetime('now'), datetime('now'))",
            params![
                payment_id,
                order_id,
                method,
                amount,
                Cents::round_half_even(amount).as_i64()
            ],
        )
        .expect("insert completed payment");
}

fn edit_payload(order_id: &str, total: f64, notes: Option<&str>) -> OrderEditSettlementPayload {
    OrderEditSettlementPayload {
        client_event_id: None,
        expected_version: None,
        expected_local_version: None,
        order_id: order_id.to_string(),
        items: vec![serde_json::json!({
            "name": "Crepe",
            "quantity": 1,
            "unit_price": total,
            "total_price": total,
        })],
        order_notes: notes.map(ToString::to_string),
        order_updates: None,
        financials: None,
    }
}

fn stored_payment_status(conn: &Connection, order_id: &str) -> String {
    conn.query_row(
        "SELECT payment_status FROM orders WHERE id = ?1",
        params![order_id],
        |row| row.get(0),
    )
    .expect("read payment status")
}

/// The newest queued order push for this order.
fn queued_order_push(conn: &Connection, order_id: &str) -> serde_json::Value {
    let data: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue
                 WHERE table_name = 'orders' AND record_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            params![order_id],
            |row| row.get(0),
        )
        .expect("queued order push");
    serde_json::from_str(&data).expect("parse queued order push")
}

#[test]
fn an_edit_keeps_a_card_paid_order_paid_when_its_local_payment_rows_are_missing() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-lpp-7",
        7.0,
        "paid",
        Some("remote-order-lpp-7"),
    );

    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-lpp-7", 7.0, Some("no sugar")),
        EditSettlementActionPayload::None,
        "2026-09-29T12:31:57Z",
    )
    .expect("apply edit");

    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(stored_payment_status(&conn, "order-lpp-7"), "paid");
    let push = queued_order_push(&conn, "order-lpp-7");
    assert_eq!(push["paymentStatus"], "paid", "{push}");
    assert!(
        push.get("paymentMethod").is_none(),
        "no tender may be invented for rows the terminal does not hold: {push}"
    );
}

#[test]
fn a_financials_update_keeps_the_proven_paid_status_without_local_rows() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-lpp-13",
        13.0,
        "paid",
        Some("remote-order-lpp-13"),
    );
    let payload: OrderUpdateFinancialsPayload = serde_json::from_value(serde_json::json!({
        "orderId": "order-lpp-13",
        "totalAmount": 13.0,
        "subtotal": 13.0,
    }))
    .unwrap();

    let (response, _) =
        update_order_financials_in_connection(&conn, &payload, "2026-09-29T16:42:00Z")
            .expect("update financials");

    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(stored_payment_status(&conn, "order-lpp-13"), "paid");
    let push = queued_order_push(&conn, "order-lpp-13");
    assert_eq!(push["paymentStatus"], "paid", "{push}");
    assert!(push.get("paymentMethod").is_none(), "{push}");
}

#[test]
fn a_grown_paid_order_without_local_rows_asks_only_for_the_difference() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-grown",
        7.0,
        "paid",
        Some("remote-order-grown"),
    );

    let preview =
        preview_edit_settlement_in_connection(&conn, &edit_payload("order-grown", 9.0, None))
            .expect("preview");
    assert_eq!(preview["requiredAction"], "collect", "{preview}");
    assert_eq!(preview["paidTotal"], 7.0, "{preview}");
    assert_eq!(preview["ledgerPaidTotal"], 0.0, "{preview}");

    // Without a collection the order is honestly partially paid, never
    // pending: the proven 7.00 still counts.
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-grown", 9.0, None),
        EditSettlementActionPayload::MarkPartial,
        "2026-09-29T12:40:00Z",
    )
    .expect("apply grown edit");
    assert_eq!(response["paymentStatus"], "partially_paid", "{response}");
    assert_eq!(response["requiredAction"], "collect", "{response}");
    assert_eq!(
        queued_order_push(&conn, "order-grown")["paymentStatus"],
        "partially_paid"
    );
}

#[test]
fn collecting_the_difference_completes_a_grown_order_whose_rows_are_missing() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-grown-paid",
        7.0,
        "paid",
        Some("remote-order-grown-paid"),
    );
    conn.execute(
        "UPDATE orders SET currency='EUR', branch_id='edit-branch' WHERE id='order-grown-paid'",
        [],
    )
    .unwrap();
    for (category, key, value) in [
        ("terminal", "branch_id", "edit-branch"),
        ("restaurant", "store_currency_branch_id", "edit-branch"),
        ("restaurant", "store_currency_available", "true"),
        ("restaurant", "store_currency_source", "branch_country"),
        ("restaurant", "currency", "EUR"),
    ] {
        db::set_setting(&conn, category, key, value).unwrap();
    }
    conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                check_in_time, status, sync_status, created_at, updated_at, currency)
             VALUES ('edit-cashier-shift', 'edit-cashier', 'cashier', 'edit-branch', 'edit-terminal',
                datetime('now'), 'active', 'pending', datetime('now'), datetime('now'), 'EUR')",
            [],
        ).unwrap();
    conn.execute(
            "INSERT INTO cash_drawer_sessions (id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at, currency)
             VALUES ('edit-drawer', 'edit-cashier-shift', 'edit-cashier', 'edit-branch', 'edit-terminal',
                0, 0, datetime('now'), datetime('now'), datetime('now'), 'EUR')",
            [],
        ).unwrap();
    let action: EditSettlementActionPayload = serde_json::from_value(serde_json::json!({
        "type": "collect",
        "payments": [{ "method": "card", "amount": 2.0 }],
    }))
    .unwrap();

    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-grown-paid", 9.0, None),
        action,
        "2026-09-29T12:45:00Z",
    )
    .expect("collect the difference");

    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(stored_payment_status(&conn, "order-grown-paid"), "paid");

    // Collecting the whole new total again (the pre-fix outstanding) is
    // refused: the proven 7.00 is already money in hand.
    seed_order(
        &conn,
        "order-grown-over",
        7.0,
        "paid",
        Some("remote-order-grown-over"),
    );
    let over: EditSettlementActionPayload = serde_json::from_value(serde_json::json!({
        "type": "collect",
        "payments": [{ "method": "cash", "amount": 9.0 }],
    }))
    .unwrap();
    let error = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-grown-over", 9.0, None),
        over,
        "2026-09-29T12:46:00Z",
    )
    .expect_err("collecting the proven money twice must be refused");
    assert_eq!(error, "EDIT_COLLECTION_AMOUNT_MISMATCH");
    assert_eq!(stored_payment_status(&conn, "order-grown-over"), "paid");
}

#[test]
fn a_pending_status_the_edit_did_not_change_is_never_pushed() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-unpaid",
        8.5,
        "pending",
        Some("remote-order-unpaid"),
    );

    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-unpaid", 9.5, None),
        EditSettlementActionPayload::None,
        "2026-09-29T13:00:00Z",
    )
    .expect("apply edit to unpaid order");

    assert_eq!(response["paymentStatus"], "pending");
    let push = queued_order_push(&conn, "order-unpaid");
    assert!(
        push.get("paymentStatus").is_none() && push.get("paymentMethod").is_none(),
        "a local default must not overwrite what the server knows: {push}"
    );
}

#[test]
fn a_reviewed_overpayment_no_longer_backs_the_payment_status() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-void",
        10.0,
        "partially_paid",
        Some("remote-order-void"),
    );
    // The 7.40 row was never accepted by the server (it exceeded the
    // total); the financial update sets it aside.
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES ('payment-void', 'order-void', 'cash', 7.4, 740, 'completed', 'failed', 'failed',
                 datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
    let payload: OrderUpdateFinancialsPayload = serde_json::from_value(serde_json::json!({
        "orderId": "order-void",
        "totalAmount": 6.9,
        "subtotal": 6.9,
    }))
    .unwrap();

    let (response, _) =
        update_order_financials_in_connection(&conn, &payload, "2026-09-29T13:10:00Z")
            .expect("update financials");

    assert_eq!(response["stalePaymentIdsVoided"], serde_json::json!([]));
    assert_eq!(
        response["stalePaymentIdsForReview"],
        serde_json::json!(["payment-void"])
    );
    assert_eq!(response["paymentStatus"], "pending", "{response}");
    assert_eq!(
        queued_order_push(&conn, "order-void")["paymentStatus"],
        "pending",
        "review money no longer counts toward coverage"
    );
}

#[test]
fn imported_customer_refund_matches_local_master_edit_snapshot() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut snapshots = Vec::new();
    for (order, payment, imported) in [
        ("local-return-edit", "local-edit-payment", 0),
        ("import-return-edit", "import-edit-payment", 1),
    ] {
        seed_order(&conn, order, 10.0, "paid", None);
        insert_completed_payment(&conn, payment, order, "cash", 10.0);
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,imported_remote,created_at,updated_at) VALUES(?1,?2,?3,'refund',6,600,'customer return',?4,'now','now')",rusqlite::params![format!("{payment}-return"),payment,order,imported]).unwrap();
        payments::recompute_order_payment_state(&conn, order, "now", payment).unwrap();
        let proof = capture_proven_payment_coverage(&conn, order).unwrap();
        let snapshot =
            refresh_order_payment_snapshot_with_coverage(&conn, order, "now", &proof).unwrap();
        assert_eq!(proof.missing_cents, 0);
        // Ω12: a customer return keeps the sale paid; the money stays net.
        assert_eq!(snapshot.status, "paid");
        assert_eq!(snapshot.effective_paid, 4.0);
        assert_eq!(
            payments::load_order_payment_balance_snapshot(&conn, order)
                .unwrap()
                .outstanding_amount,
            6.0
        );
        snapshots.push((
            snapshot.status,
            snapshot.ledger_paid,
            snapshot.effective_paid,
        ));
    }
    assert_eq!(snapshots[0], snapshots[1]);
}

#[test]
fn a_complete_local_ledger_alone_decides_the_status() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "order-mirrored",
        12.0,
        "paid",
        Some("remote-order-mirrored"),
    );
    insert_completed_payment(&conn, "payment-mirrored", "order-mirrored", "card", 12.0);

    let coverage = capture_proven_payment_coverage(&conn, "order-mirrored").unwrap();
    assert_eq!(coverage.missing_cents, 0);
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-mirrored", 12.0, Some("extra napkins")),
        EditSettlementActionPayload::None,
        "2026-09-29T13:20:00Z",
    )
    .expect("apply edit");
    assert_eq!(response["paymentStatus"], "paid");
    assert_eq!(
        queued_order_push(&conn, "order-mirrored")["paymentMethod"],
        "card"
    );
}

#[test]
fn only_server_known_orders_that_claim_money_they_do_not_hold_need_a_restore() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(
        &conn,
        "needs-restore",
        7.0,
        "paid",
        Some("remote-needs-restore"),
    );
    seed_order(
        &conn,
        "partial-needs-restore",
        7.0,
        "partially_paid",
        Some("remote-partial"),
    );
    seed_order(&conn, "local-only", 7.0, "paid", None);
    seed_order(&conn, "unpaid", 7.0, "pending", Some("remote-unpaid"));
    seed_order(&conn, "mirrored", 7.0, "paid", Some("remote-mirrored"));
    insert_completed_payment(&conn, "payment-mirrored-7", "mirrored", "cash", 7.0);
    seed_order(&conn, "repair", 7.0, "paid", Some("remote-repair"));
    conn.execute(
        "UPDATE orders SET order_context = 'repair_settlement' WHERE id = 'repair'",
        [],
    )
    .unwrap();

    for (order_id, expected) in [
        ("needs-restore", true),
        ("partial-needs-restore", true),
        ("local-only", false),
        ("unpaid", false),
        ("mirrored", false),
        ("repair", false),
        ("missing-order", false),
    ] {
        assert_eq!(
            order_needs_ledger_restore_before_payment_decision(&conn, order_id).unwrap(),
            expected,
            "{order_id}"
        );
    }
}

/// A row of `GET /api/pos/payments?order_id=` as the server answers it.
fn server_payment(
    id: &str,
    remote_order_id: &str,
    method: &str,
    amount: f64,
    status: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "order_id": remote_order_id,
        "payment_method": method,
        "amount": amount,
        "status": status,
        "currency": "EUR",
        "created_at": "2026-09-29T11:05:20Z",
        "updated_at": "2026-09-29T11:30:00Z",
    })
}

fn completed_local_payments(conn: &Connection, order_id: &str) -> Vec<(String, i64)> {
    let mut stmt = conn
        .prepare(
            "SELECT method, COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))
                 FROM order_payments WHERE order_id = ?1 AND status = 'completed'
                 ORDER BY created_at, id",
        )
        .unwrap();
    stmt.query_map(params![order_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[tokio::test]
async fn the_server_ledger_is_restored_before_the_edit_decides() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-restore",
            13.0,
            "paid",
            Some("remote-order-restore"),
        );
    }

    let outcome = restore_payment_ledger_before_payment_decision_with(
        &db,
        "order-restore",
        LedgerRestoreStep::Write,
        Duration::from_secs(1),
        |remote_order_id| async move {
            assert_eq!(remote_order_id, "remote-order-restore");
            Ok(vec![server_payment(
                "payment-restored",
                &remote_order_id,
                "card",
                13.0,
                "completed",
            )])
        },
    )
    .await;
    assert_eq!(outcome, LedgerRestoreOutcome::Restored(1));

    let conn = db.conn.lock().unwrap();
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-restore", 13.0, Some("to go")),
        EditSettlementActionPayload::None,
        "2026-09-29T14:31:00Z",
    )
    .expect("apply edit after restore");
    assert_eq!(response["paymentStatus"], "paid");
    let push = queued_order_push(&conn, "order-restore");
    assert_eq!(push["paymentStatus"], "paid");
    assert_eq!(
        push["paymentMethod"], "card",
        "the tender comes from the restored row, as recorded"
    );
}

#[tokio::test]
async fn an_unreachable_or_slow_server_leaves_the_proven_status_in_place() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_order(
            &conn,
            "order-offline",
            7.0,
            "paid",
            Some("remote-order-offline"),
        );
        seed_order(&conn, "order-slow", 7.0, "paid", Some("remote-order-slow"));
        seed_order(
            &conn,
            "order-unpaid-check",
            7.0,
            "pending",
            Some("remote-unpaid-check"),
        );
    }

    let failed = restore_payment_ledger_before_payment_decision_with(
        &db,
        "order-offline",
        LedgerRestoreStep::Write,
        Duration::from_secs(1),
        |_| async { Err::<Vec<serde_json::Value>, String>("network unreachable".to_string()) },
    )
    .await;
    assert_eq!(
        failed,
        LedgerRestoreOutcome::Failed("network unreachable".to_string())
    );

    let timed_out = restore_payment_ledger_before_payment_decision_with(
        &db,
        "order-slow",
        LedgerRestoreStep::Write,
        Duration::from_millis(20),
        |_| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<Vec<serde_json::Value>, String>(Vec::new())
        },
    )
    .await;
    assert_eq!(timed_out, LedgerRestoreOutcome::TimedOut);

    let mut restore_called = false;
    let not_needed = restore_payment_ledger_before_payment_decision_with(
        &db,
        "order-unpaid-check",
        LedgerRestoreStep::Write,
        Duration::from_secs(1),
        |_| {
            restore_called = true;
            async { Ok::<Vec<serde_json::Value>, String>(Vec::new()) }
        },
    )
    .await;
    assert_eq!(not_needed, LedgerRestoreOutcome::NotNeeded);
    assert!(
        !restore_called,
        "an order that claims no money is never fetched"
    );

    let conn = db.conn.lock().unwrap();
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("order-offline", 7.0, Some("offline edit")),
        EditSettlementActionPayload::None,
        "2026-09-29T15:00:00Z",
    )
    .expect("offline edit");
    assert_eq!(response["paymentStatus"], "paid");
    assert_eq!(
        queued_order_push(&conn, "order-offline")["paymentStatus"],
        "paid"
    );
}

/// Review of the 29/09/2026 fixes (probe ported): shrinking a paid order
/// whose local payment rows are missing (offline, or the restore timed
/// out) demanded a refund of money no local row held — the refund picker
/// had no payment to refund against and the edit could not be saved.
#[test]
fn a_shrunk_paid_order_whose_rows_are_missing_saves_without_a_refund() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(&conn, "o-shrink", 10.0, "paid", Some("remote-o-shrink"));

    let preview =
        preview_edit_settlement_in_connection(&conn, &edit_payload("o-shrink", 8.0, None))
            .expect("preview");
    assert_eq!(preview["requiredAction"], "none", "{preview}");
    assert_eq!(preview["refundAmount"], 0.0, "{preview}");
    assert_eq!(preview["paidTotal"], 10.0, "the proven money still counts");
    assert_eq!(preview["ledgerPaidTotal"], 0.0);
    assert_eq!(
        preview["completedPayments"].as_array().map(Vec::len),
        Some(0)
    );

    // A refund cannot be asked of rows that do not exist.
    let refund: EditSettlementActionPayload = serde_json::from_value(serde_json::json!({
            "type": "refund",
            "refunds": [{ "paymentId": "no-such-payment", "amount": 2.0, "reason": "probe", "refundMethod": "cash" }],
        }))
        .unwrap();
    let error = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-shrink", 8.0, None),
        refund,
        "2026-09-29T12:00:00Z",
    )
    .expect_err("nothing to refund locally");
    assert_eq!(error, "EDIT_REFUND_AMOUNT_MISMATCH");

    // The save goes through and the order stays paid; the server ledger
    // settles the missing money later.
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-shrink", 8.0, None),
        EditSettlementActionPayload::None,
        "2026-09-29T12:01:00Z",
    )
    .expect("the shrunk order saves");
    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(response["requiredAction"], "none", "{response}");
    assert_eq!(stored_payment_status(&conn, "o-shrink"), "paid");
    assert_eq!(
        queued_order_push(&conn, "o-shrink")["paymentStatus"],
        "paid"
    );
}

/// When the local rows do hold more than the new total, the refund is the
/// money THEY hold beyond it — never the proven-but-missing money.
#[test]
fn a_refund_is_only_asked_of_the_money_the_local_rows_hold() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    // Paid 15.00; this terminal holds a 10.00 card row, 5.00 is missing.
    seed_order(&conn, "o-mixed", 15.0, "paid", Some("remote-o-mixed"));
    insert_completed_payment(&conn, "pay-mixed-card", "o-mixed", "card", 10.0);

    let preview = preview_edit_settlement_in_connection(&conn, &edit_payload("o-mixed", 8.0, None))
        .expect("preview");
    assert_eq!(preview["requiredAction"], "refund", "{preview}");
    assert_eq!(preview["refundAmount"], 2.0, "{preview}");
    assert_eq!(preview["paidTotal"], 15.0);
    assert_eq!(preview["ledgerPaidTotal"], 10.0);

    // The pre-fix amount (everything proven minus the new total) is refused.
    let refund = |amount: f64| -> EditSettlementActionPayload {
        serde_json::from_value(serde_json::json!({
                "type": "refund",
                "refunds": [{ "paymentId": "pay-mixed-card", "amount": amount, "reason": "edit", "refundMethod": "card" }],
            }))
            .unwrap()
    };
    let error = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-mixed", 8.0, None),
        refund(7.0),
        "2026-09-29T12:10:00Z",
    )
    .expect_err("the missing money is not refunded here");
    assert_eq!(error, "EDIT_REFUND_AMOUNT_MISMATCH");

    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-mixed", 8.0, None),
        refund(2.0),
        "2026-09-29T12:11:00Z",
    )
    .expect("refund what the local rows hold");
    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(response["requiredAction"], "none", "{response}");
}

/// Review of the 29/09/2026 fixes (probe ported): the restore reused the
/// payment mirror, which ignored the server row's `status` and inserted a
/// payment another terminal had VOIDED as completed money.
#[tokio::test]
async fn a_voided_server_payment_is_never_restored_as_collected_money() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "o-voided", 10.0, "paid", Some("remote-o-voided"));
    }

    let outcome = restore_payment_ledger_before_payment_decision_with(
        &db,
        "o-voided",
        LedgerRestoreStep::Preview,
        Duration::from_secs(2),
        |remote_order_id| async move {
            Ok(vec![
                server_payment(
                    "remote-pay-voided",
                    &remote_order_id,
                    "card",
                    10.0,
                    "voided",
                ),
                server_payment(
                    "remote-pay-refunded",
                    &remote_order_id,
                    "cash",
                    10.0,
                    "refunded",
                ),
            ])
        },
    )
    .await;
    assert_eq!(outcome, LedgerRestoreOutcome::NothingToRestore);

    let conn = db.conn.lock().unwrap();
    assert!(
        completed_local_payments(&conn, "o-voided").is_empty(),
        "voided or refunded server money is not money in hand"
    );
    let preview =
        preview_edit_settlement_in_connection(&conn, &edit_payload("o-voided", 12.0, None))
            .expect("preview");
    assert_eq!(preview["ledgerPaidTotal"], 0.0, "{preview}");
    assert_eq!(stored_payment_status(&conn, "o-voided"), "paid");
    drop(conn);
    forget_ledger_restores_for_tests();
}

/// The real restore path keeps the label the order proved even when the
/// server holds only part of the money, and the edit then decides on the
/// restored rows plus the proven remainder.
#[tokio::test]
async fn a_partial_server_ledger_never_lowers_the_proven_label_before_an_edit() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "o-partial", 13.0, "paid", Some("remote-o-partial"));
    }

    let outcome = restore_payment_ledger_before_payment_decision_with(
        &db,
        "o-partial",
        LedgerRestoreStep::Write,
        Duration::from_secs(2),
        |remote_order_id| async move {
            Ok(vec![server_payment(
                "remote-pay-partial",
                &remote_order_id,
                "cash",
                5.0,
                "completed",
            )])
        },
    )
    .await;
    assert_eq!(outcome, LedgerRestoreOutcome::Restored(1));

    let conn = db.conn.lock().unwrap();
    assert_eq!(
        stored_payment_status(&conn, "o-partial"),
        "paid",
        "the mirror's recompute read partially_paid; the proven label stays"
    );
    assert_eq!(
        completed_local_payments(&conn, "o-partial"),
        vec![("cash".to_string(), 500)]
    );
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-partial", 13.0, Some("no onions")),
        EditSettlementActionPayload::None,
        "2026-09-29T14:40:00Z",
    )
    .expect("apply edit");
    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(response["requiredAction"], "none", "{response}");
    assert_eq!(
        queued_order_push(&conn, "o-partial")["paymentStatus"],
        "paid"
    );
}

/// Review of the 29/09/2026 fixes: the 4 s bound was soft (the DB lock
/// and credential reads ran inside the timed future) and the preview and
/// the save each waited on the server. Only the fetch is timed now, the
/// DB is free while it runs, and the save reuses the preview's attempt.
#[tokio::test]
async fn one_server_check_serves_the_preview_and_the_save_of_an_edit() {
    let db = test_db();
    {
        let conn = db.conn.lock().unwrap();
        seed_order(&conn, "o-shared", 7.0, "paid", Some("remote-o-shared"));
    }

    let db_ref = &db;
    let preview = restore_payment_ledger_before_payment_decision_with(
        db_ref,
        "o-shared",
        LedgerRestoreStep::Preview,
        Duration::from_millis(50),
        |_| async move {
            assert!(
                db_ref.conn.try_lock().is_ok(),
                "no DB lock is held while the server is asked"
            );
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<Vec<serde_json::Value>, String>(Vec::new())
        },
    )
    .await;
    assert_eq!(preview, LedgerRestoreOutcome::TimedOut);

    let started = Instant::now();
    let mut asked_again = false;
    let save = restore_payment_ledger_before_payment_decision_with(
        db_ref,
        "o-shared",
        LedgerRestoreStep::Write,
        Duration::from_secs(4),
        |_| {
            asked_again = true;
            async { Ok::<Vec<serde_json::Value>, String>(Vec::new()) }
        },
    )
    .await;
    assert!(!asked_again, "the save must not ask the server again");
    assert_eq!(save, LedgerRestoreOutcome::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(1));

    // The save ended the edit: the next edit asks the server again.
    let mut asked = false;
    let next_edit = restore_payment_ledger_before_payment_decision_with(
        db_ref,
        "o-shared",
        LedgerRestoreStep::Preview,
        Duration::from_secs(1),
        |_| {
            asked = true;
            async { Ok::<Vec<serde_json::Value>, String>(Vec::new()) }
        },
    )
    .await;
    assert!(asked);
    assert_eq!(next_edit, LedgerRestoreOutcome::NothingToRestore);
    forget_ledger_restores_for_tests();
}

/// Review of the 29/09/2026 fixes: a comp (zero total) the order had
/// settled read `pending` after any edit — no money to count — and that
/// was pushed.
#[test]
fn a_comped_order_stays_paid_through_an_edit() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(&conn, "o-comp", 0.0, "paid", Some("remote-o-comp"));

    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-comp", 0.0, Some("on the house")),
        EditSettlementActionPayload::None,
        "2026-09-29T16:00:00Z",
    )
    .expect("edit the comp");
    assert_eq!(response["paymentStatus"], "paid", "{response}");
    assert_eq!(stored_payment_status(&conn, "o-comp"), "paid");
    assert_eq!(queued_order_push(&conn, "o-comp")["paymentStatus"], "paid");

    let payload: OrderUpdateFinancialsPayload = serde_json::from_value(serde_json::json!({
        "orderId": "o-comp",
        "totalAmount": 0.0,
        "subtotal": 0.0,
    }))
    .unwrap();
    let (response, _) =
        update_order_financials_in_connection(&conn, &payload, "2026-09-29T16:05:00Z")
            .expect("update financials");
    assert_eq!(response["paymentStatus"], "paid", "{response}");

    // A zero-total order nobody settled is not turned into a paid one.
    seed_order(&conn, "o-zero-pending", 0.0, "pending", Some("remote-zero"));
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("o-zero-pending", 0.0, None),
        EditSettlementActionPayload::None,
        "2026-09-29T16:10:00Z",
    )
    .expect("edit the zero order");
    assert_eq!(response["paymentStatus"], "pending", "{response}");
}

/// Paid/unpaid order corrections, review of 06/10/2026 (fixes 1-7).
mod corrections_20261006 {
    use super::*;
    use serde_json::json;

    const INCIDENT_ORDER: &str = "ord-06102026-00084";
    const INCIDENT_REMOTE: &str = "9a0f0c5e-6b3c-4d2e-9f61-2f0b9d6c0084";
    const ORIGINAL_LINE: &str = "7d1e2c4a-0d8b-4c1f-9a77-5b2f0e9c1a01";
    const ORIGINAL_PAYMENT: &str = "pay-original-720";
    const DIFFERENCE_PAYMENT: &str = "5ca68709-9650-4f31-8615-578c739187f1";
    const IDENTITY_REFUSAL: &str =
            "SERVER_CONFLICT: POS_ORDER_EDIT_CONFLICT: Stable client_event_id and request identity required";

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// The real field incident case (06/10/2026, desktop 1.4.122), customer data
    /// omitted: a delivered delivery order of 7.20 with one 7.20 cash
    /// receipt, edited at 23:41:32Z to add a 4.70 line (11.90, VAT 2.30)
    /// with 4.70 collected in cash. The identity-less `orders` UPDATE was
    /// refused (409) and its payment escalated after 50 parent waits.
    fn incident(conn: &Connection) -> (String, String) {
        journaled_edit_fixture(conn, false);
        let items = json!([
            {"id":ORIGINAL_LINE,"order_item_id":ORIGINAL_LINE,"source_order_item_id":ORIGINAL_LINE,
             "menuItemId":"11111111-aaaa-4aaa-8aaa-000000000001","name":"Κρέπα Αλμυρή","quantity":1,
             "unit_price":7.2,"price":7.2,"total_price":7.2,"customizations":[]},
            {"id":"edit-local-1759707692000","menuItemId":"11111111-aaaa-4aaa-8aaa-000000000002",
             "name":"Γλυκιά Κρέπα","quantity":1,"unit_price":4.7,"price":4.7,"total_price":4.7,
             "customizations":[{"name":"Nutella","price":1.5,"quantity":1},{"name":"Banana","price":0.6,"quantity":1},
               {"name":"Biscuit","price":0.7,"quantity":1}]}
        ]);
        conn.execute("INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,items,total_amount,total_amount_cents,subtotal,subtotal_cents,tax_amount,status,payment_status,order_type,sync_status,version,remote_version,created_at,updated_at)
                VALUES(?1,?2,'edit-org','edit-branch','11111111-1111-4111-8111-111111111111',?3,11.9,1190,11.9,1190,2.3,'delivered','paid','delivery','pending',2,2,'2026-10-05T23:40:10Z','2026-10-05T23:41:32Z')",
                params![INCIDENT_ORDER, INCIDENT_REMOTE, items.to_string()]).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,remote_payment_id,idempotency_key,created_at,updated_at)
                VALUES(?1,?2,'cash',7.2,720,'EUR','completed','synced','applied','manual','b1b1b1b1-0000-4000-8000-000000000720','payment:pay-original-720','2026-10-05T23:40:34Z','2026-10-05T23:40:34Z')",
                params![ORIGINAL_PAYMENT, INCIDENT_ORDER]).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,payment_origin,created_at,updated_at)
                VALUES(?1,?2,'cash',4.7,470,'EUR','completed','pending','waiting_parent','manual','2026-10-05T23:41:32Z','2026-10-05T23:41:32Z')",
                params![DIFFERENCE_PAYMENT, INCIDENT_ORDER]).unwrap();
        // The exact payload `enqueue_order_edit_sync` wrote in 1.4.122.
        let parent = json!({"orderId":INCIDENT_ORDER,"items":items,"orderNotes":null,"totalAmount":11.9,
                "total_amount_cents":1190,"subtotal":11.9,"subtotal_cents":1190,"paymentStatus":"paid","paymentMethod":"cash",
                "taxAmount":2.3,"tax_amount_cents":230}).to_string();
        conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,attempts,priority,module_type,conflict_strategy,version,status,error_message)
                VALUES('legacy-parent-row','orders',?1,'UPDATE',?2,'edit-org','2026-10-05T23:41:32.511+00:00',0,0,'orders','server-wins',1,'conflict',?3)",
                params![INCIDENT_ORDER, parent, IDENTITY_REFUSAL]).unwrap();
        let child = json!({"paymentId":DIFFERENCE_PAYMENT,"orderId":INCIDENT_ORDER,"method":"cash","amount":4.7,"amount_cents":470,
                "currency":"EUR","paymentOrigin":"manual","collectedBy":"cashier_drawer","staffShiftId":"edit-shift","items":[]}).to_string();
        conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,attempts,priority,module_type,conflict_strategy,version,status,error_message)
                VALUES('legacy-payment-row','payments',?1,'INSERT',?2,'edit-org','2026-10-05T23:41:32.511+00:00',50,1,'payment','manual',1,'conflict',
                'Deferred too many times (50x \"Waiting for parent order update sync\"); escalated to conflict')",
                params![DIFFERENCE_PAYMENT, child]).unwrap();
        (parent, child)
    }

    #[test]
    fn legacy_1_4_122_edit_is_retried_unchanged_and_its_payment_released_once_acknowledged() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let (parent, child) = incident(&conn);
        // The refused row goes back in line byte-for-byte: the server derives
        // the legacy event from the unchanged request (hotfix PR #329).
        assert_eq!(
            crate::edit_settlement_recovery::requeue_legacy_edits(&conn).unwrap(),
            1
        );
        let row: (String, i64, Option<String>, String) = conn.query_row("SELECT status,attempts,error_message,data FROM parity_sync_queue WHERE id='legacy-parent-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(row, ("pending".into(), 0, None, parent.clone()));
        let guard: (i64, String) = conn.query_row("SELECT attempts,audit_json FROM legacy_edit_replays_v1 WHERE queue_id='legacy-parent-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(guard.0, 1);
        assert!(
            guard.1.contains("\"status\":\"conflict\"")
                && guard.1.contains("Stable client_event_id"),
            "{}",
            guard.1
        );
        // Persisted cooldown: no second requeue inside the window.
        assert_eq!(
            crate::edit_settlement_recovery::requeue_legacy_edits(&conn).unwrap(),
            0
        );
        // The PATCH is the identity-less legacy request, not a rewritten one.
        let canonical = json!({"success":true,"data":{"id":INCIDENT_REMOTE,"organization_id":"edit-org","branch_id":"edit-branch",
                "terminal_id":"11111111-1111-4111-8111-111111111111","version":3,"status":"delivered","order_type":"delivery",
                "total_amount":11.9,"payment_status":"partially_paid","items":[]}});
        let sent =
            crate::sync_queue::apply_ack_for_test(&conn, "orders", INCIDENT_ORDER, &canonical)
                .unwrap();
        assert!(sent.get("client_event_id").is_none(), "{sent}");
        assert!(sent.get("settlement_context").is_none(), "{sent}");
        assert_eq!(sent["items"].as_array().unwrap().len(), 2, "{sent}");
        // Released: the parked difference row is back in line, unchanged.
        let payment: (String, i64, Option<String>, String) = conn.query_row("SELECT status,attempts,error_message,data FROM parity_sync_queue WHERE id='legacy-payment-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(payment, ("pending".into(), 0, None, child));
        // It syncs idempotently on its original identity and records nothing new.
        let wire = crate::sync_queue::apply_ack_for_test(
            &conn,
            "payments",
            DIFFERENCE_PAYMENT,
            &json!({"success":true,"payment_id":"c0ffee00-0000-4000-8000-000000000470"}),
        )
        .unwrap();
        assert_eq!(
            wire["idempotency_key"],
            format!("payment:{DIFFERENCE_PAYMENT}")
        );
        assert_eq!(wire["payment_id"], DIFFERENCE_PAYMENT);
        assert_eq!(wire["amount_cents"], 470);
        assert_eq!(
            count(
                &conn,
                &format!("SELECT COUNT(*) FROM order_payments WHERE order_id='{INCIDENT_ORDER}'")
            ),
            2
        );
        assert_eq!(count(&conn, &format!("SELECT SUM(amount_cents) FROM order_payments WHERE order_id='{INCIDENT_ORDER}'")), 1190);
        assert_eq!(count(&conn, &format!("SELECT COUNT(*) FROM order_payments WHERE order_id='{INCIDENT_ORDER}' AND remote_payment_id IS NULL")), 0);
        assert_eq!(count(&conn, &format!("SELECT COUNT(*) FROM parity_sync_queue WHERE record_id IN ('{INCIDENT_ORDER}','{DIFFERENCE_PAYMENT}')")), 0);
    }

    #[test]
    fn legacy_edit_refused_by_the_new_server_is_named_for_a_manager_and_never_retried() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let (parent, _) = incident(&conn);
        conn.execute("UPDATE parity_sync_queue SET error_message='SERVER_CONFLICT: POS_ORDER_EDIT_CONFLICT: A newer canonical edit exists' WHERE id='legacy-parent-row'",[]).unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::requeue_legacy_edits(&conn).unwrap(),
            0
        );
        assert_eq!(
            crate::edit_settlement_recovery::mark_legacy_edits_for_review(&conn).unwrap(),
            1
        );
        assert_eq!(
            crate::edit_settlement_recovery::mark_legacy_edits_for_review(&conn).unwrap(),
            0
        );
        let row: (String, String, String) = conn.query_row("SELECT status,error_message,data FROM parity_sync_queue WHERE id='legacy-parent-row'",[],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(row.0, "conflict");
        assert!(
            row.1.starts_with("LEGACY_EDIT_REVIEW_REQUIRED")
                && row.1.contains("newer canonical edit"),
            "{}",
            row.1
        );
        assert_eq!(row.2, parent);
        assert_eq!(
            crate::edit_settlement_recovery::capture_preflight(&conn, INCIDENT_ORDER).unwrap_err(),
            "LEGACY_EDIT_REVIEW_REQUIRED"
        );
        // Its payment stays held; nothing is sent, voided or recorded.
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue WHERE id='legacy-payment-row' AND status='conflict'"), 1);
        assert_eq!(
            count(
                &conn,
                &format!("SELECT COUNT(*) FROM order_payments WHERE order_id='{INCIDENT_ORDER}'")
            ),
            2
        );
    }

    #[test]
    fn identity_less_item_edit_is_refused_before_any_write() {
        let mut payload = edit_payload("legacy-edit", 10.5, None);
        assert_eq!(
            refuse_identity_less_item_edit(&payload).unwrap_err(),
            "EDIT_SETTLEMENT_ID_REQUIRED"
        );
        payload.client_event_id = Some("identified".into());
        assert!(refuse_identity_less_item_edit(&payload).is_ok());
    }

    fn acknowledged_edit(conn: &Connection, request: &mut Value) -> (Value, String) {
        conn.execute("UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",[]).unwrap();
        prepare_fresh_canonical_edit(conn, request, 3);
        let response = run_journaled_edit(conn, request).unwrap();
        assert_eq!(response["success"], true, "{response}");
        let frozen = queued_order_push(conn, "legacy-edit");
        let payment = frozen["settlement_context"]["payments"][0]["payment_id"]
            .as_str()
            .unwrap()
            .to_string();
        (frozen, payment)
    }

    fn discounted_answer(frozen: &Value, payment: &str) -> Value {
        let mut items = frozen["items"].clone();
        items[1]["id"] = json!("55555555-5555-4555-8555-555555555555");
        // The server spreads an order-level discount over the lines.
        items[0]["total_price"] = json!(5.7);
        items[1]["total_price"] = json!(4.8);
        json!({"success":true,"data":{"id":"44444444-4444-4444-8444-444444444444","organization_id":"edit-org","branch_id":"edit-branch",
                "terminal_id":"11111111-1111-4111-8111-111111111111","version":4,"status":"pending","order_type":"pickup","items":items,
                "total_amount":10.5,"subtotal":11.3,"tax_amount":0,"discount_amount":0.8,"delivery_fee":0,"tip_amount":0,
                "notes":null,"special_instructions":null,"customer_id":"66666666-6666-4666-8666-666666666666",
                "customer_name":"Maria","customer_phone":"6900000000",
                "edit_settlement":{"version":1,"client_event_id":"edit-event","payments":[{"payment_id":"77777777-7777-4777-8777-777777777770",
                    "local_payment_id":payment,"amount_cents":450}],"refunds":[]}}})
    }

    #[test]
    fn paid_edit_ack_accepts_allocated_discount_and_linked_customer_but_refuses_another_money_outcome(
    ) {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for scenario in ["accepted", "total", "receipt", "quantity", "product"] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            request["orderUpdates"] =
                json!({"customerId":null,"customerName":"Maria","customerPhone":"6900000000"});
            let (frozen, payment) = acknowledged_edit(&conn, &mut request);
            let mut answer = discounted_answer(&frozen, &payment);
            match scenario {
                "total" => answer["data"]["total_amount"] = json!(11.0),
                "receipt" => {
                    answer["data"]["edit_settlement"]["payments"][0]["amount_cents"] = json!(400)
                }
                "quantity" => answer["data"]["items"][1]["quantity"] = json!(2),
                "product" => {
                    answer["data"]["items"][1]["menu_item_id"] =
                        json!("99999999-9999-4999-8999-999999999999")
                }
                _ => {}
            }
            let result =
                crate::sync_queue::apply_ack_for_test(&conn, "orders", "legacy-edit", &answer);
            let state: (String, i64, Option<String>) = conn.query_row("SELECT items,COALESCE(remote_version,0),customer_id FROM orders WHERE id='legacy-edit'",[],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            if scenario == "accepted" {
                result.unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&state.0).unwrap(),
                    answer["data"]["items"]
                );
                assert_eq!(state.1, 4);
                assert_eq!(
                    state.2.as_deref(),
                    Some("66666666-6666-4666-8666-666666666666")
                );
                // The confirmed money is unchanged: 6.00 original + 4.50 difference.
                assert_eq!(
                    count(
                        &conn,
                        "SELECT SUM(amount_cents) FROM order_payments WHERE order_id='legacy-edit'"
                    ),
                    1050
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .contains("EDIT_SETTLEMENT_ACK_CANONICAL_SNAPSHOT_REQUIRED"),
                    "{scenario}"
                );
                assert_ne!(state.1, 4, "{scenario}");
            }
        }
    }

    #[test]
    fn header_ack_adopts_a_server_linked_customer() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced' WHERE id='legacy-edit'",[]).unwrap();
        let edit = json!({"orderId":"legacy-edit","customerId":null,"customerName":"Maria","customerPhone":"6900000000","deliveryAddress":"","expectedVersion":1});
        update_customer_headers_in_connection(&conn, edit, Some(&header_test_proof(&conn, 1)))
            .unwrap();
        let mut canonical =
            crate::edit_settlement_recovery::capture_order_headers(&conn, "legacy-edit").unwrap();
        canonical["id"] = json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        canonical["organization_id"] = json!("edit-org");
        canonical["branch_id"] = json!("edit-branch");
        canonical["version"] = json!(2);
        canonical["status"] = json!("pending");
        canonical["customer_id"] = json!("cccccccc-cccc-4ccc-8ccc-cccccccccccc");
        crate::sync_queue::apply_ack_for_test(
            &conn,
            "orders",
            "legacy-edit",
            &json!({"success":true,"data":canonical}),
        )
        .unwrap();
        let state: (i64, Option<String>) = conn
            .query_row(
                "SELECT remote_version,customer_id FROM orders WHERE id='legacy-edit'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            (2, Some("cccccccc-cccc-4ccc-8ccc-cccccccccccc".into()))
        );
    }

    // 06/10/2026 (field incident): a contact correction of a linked delivery
    // order queued the name and phone without the customer id; the server
    // refused to create a second customer for that phone ("select it
    // explicitly") every two minutes, and the queued row held the Z.
    #[test]
    fn header_correction_keeps_the_recorded_customer_link_when_the_request_names_none() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute("UPDATE orders SET customer_id='77777777-7777-4777-8777-777777777777' WHERE id='legacy-edit'",[]).unwrap();
        let edit = json!({"orderId":"legacy-edit","customerName":"Μαριλένα","customerPhone":"6955391363","deliveryAddress":"","deliveryFloor":"2","expectedVersion":1});
        update_customer_headers_in_connection(&conn, edit, Some(&header_test_proof(&conn, 1)))
            .unwrap();
        let queue = queued_order_push(&conn, "legacy-edit");
        assert_eq!(queue["customer_id"], "77777777-7777-4777-8777-777777777777");
        assert_eq!(queue["customer_phone"], "6955391363");
        let linked: Option<String> = conn
            .query_row(
                "SELECT customer_id FROM orders WHERE id='legacy-edit'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            linked.as_deref(),
            Some("77777777-7777-4777-8777-777777777777")
        );
    }

    #[test]
    fn header_correction_never_sends_a_local_customer_id() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        journaled_edit_fixture(&conn, false);
        conn.execute(
            "UPDATE orders SET customer_id='local-customer-1' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        let edit = json!({"orderId":"legacy-edit","customerName":"Maria","customerPhone":"6900000000","deliveryAddress":"","expectedVersion":1});
        update_customer_headers_in_connection(&conn, edit, Some(&header_test_proof(&conn, 1)))
            .unwrap();
        let queue = queued_order_push(&conn, "legacy-edit");
        assert!(queue.get("customer_id").is_none(), "{queue}");
    }

    #[test]
    fn settlement_original_total_is_the_verified_total_not_a_stale_cents_cache() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        // A canonical pull refreshed the REAL total; the cents cache is stale.
        conn.execute(
            "UPDATE orders SET total_amount_cents=550 WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        assert_eq!(
            capture_proven_payment_coverage(&conn, "legacy-edit")
                .unwrap()
                .missing_cents,
            0
        );
        let answer = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        let context = &queued_order_push(&conn, "legacy-edit")["settlement_context"];
        assert_eq!(context["original_total_cents"], 600, "{context}");
        assert_eq!(context["original_paid_cents"], 600);
        assert_eq!(context["payments"][0]["amount_cents"], 450);
    }

    #[test]
    fn a_confirmed_edit_refused_by_its_first_checks_is_journaled_held_and_then_requoted_once() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let (payload, action) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        // The canonical order changed while the picker was open: the first
        // attempt checks refuse AFTER the operator confirmed the cash.
        let refused = apply_journaled_edit_settlement_admitted(
            &conn,
            "legacy-edit",
            &payload,
            action,
            &request,
            "2026-10-06T10:00:00Z",
            |_| Err("EDIT_CANONICAL_ORIGINAL_CHANGED".into()),
        )
        .unwrap();
        assert_eq!(refused["success"], false);
        assert_eq!(refused["code"], "EDIT_SETTLEMENT_NOT_APPLIED");
        assert_eq!(refused["requoteAllowed"], true);
        assert_eq!(
            crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
                .unwrap()
                .unwrap()["state"],
            "refused"
        );
        // The declared money is traced: the Z is held and nothing was recorded.
        assert_eq!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch").unwrap(),
            vec!["legacy-edit"]
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        assert!(crate::edit_settlement_recovery::proven_not_applied(
            &conn,
            "legacy-edit",
            "edit-event"
        )
        .unwrap());
        // An unrelated new attempt still waits for the original.
        let mut unrelated = request.clone();
        unrelated["client_event_id"] = json!("unrelated-event");
        assert_eq!(
            run_journaled_edit(&conn, &unrelated).unwrap_err(),
            "ORDER_EDIT_SETTLEMENT_PENDING"
        );
        assert!(
            crate::edit_settlement_recovery::inspect(&conn, "unrelated-event", "legacy-edit")
                .unwrap()
                .is_none()
        );
        // A re-quote names the attempt it replaces and records the money once.
        let mut requote = request.clone();
        requote["client_event_id"] = json!("requote-event");
        requote["supersedes_client_event_id"] = json!("edit-event");
        let applied = run_journaled_edit(&conn, &requote).unwrap();
        assert_eq!(applied["success"], true, "{applied}");
        assert_eq!(
            crate::edit_settlement_recovery::inspect(&conn, "edit-event", "legacy-edit")
                .unwrap()
                .unwrap()["state"],
            "superseded"
        );
        assert!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                .unwrap()
                .is_empty()
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 2);
        assert_eq!(
            count(&conn, "SELECT SUM(amount_cents) FROM order_payments"),
            1050
        );
        // The replaced attempt can never run again.
        assert_eq!(
            run_journaled_edit(&conn, &request).unwrap()["code"],
            "EDIT_SETTLEMENT_CLOSED"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 2);
    }

    #[test]
    fn a_manager_closes_an_attempt_that_can_never_apply_without_recording_money() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let (payload, action) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        apply_journaled_edit_settlement_admitted(
            &conn,
            "legacy-edit",
            &payload,
            action,
            &request,
            "2026-10-06T10:00:00Z",
            |_| Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into()),
        )
        .unwrap();
        let approval = json!({"approvedBy":"manager-1","via":"manager_pin"});
        assert_eq!(
            crate::edit_settlement_recovery::reconcile_unapplied(
                &conn,
                "legacy-edit",
                "edit-event",
                &approval,
                " "
            )
            .unwrap_err(),
            "EDIT_RECONCILIATION_REASON_REQUIRED"
        );
        let closed = crate::edit_settlement_recovery::reconcile_unapplied(
            &conn,
            "legacy-edit",
            "edit-event",
            &approval,
            "Cash was handed back",
        )
        .unwrap();
        assert_eq!(closed["state"], "reconciled");
        assert_eq!(closed["audit"]["charged"], false);
        assert!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch")
                .unwrap()
                .is_empty()
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
            ),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                [],
                |r| r.get::<_, f64>(0)
            )
            .unwrap(),
            6.0
        );
        // Idempotent; an applied attempt is never reconcilable.
        assert_eq!(
            crate::edit_settlement_recovery::reconcile_unapplied(
                &conn,
                "legacy-edit",
                "edit-event",
                &approval,
                "again"
            )
            .unwrap()["replayed"],
            true
        );
        let mut applied = request.clone();
        applied["client_event_id"] = json!("applied-event");
        assert_eq!(
            run_journaled_edit(&conn, &applied).unwrap()["success"],
            true
        );
        assert_eq!(
            crate::edit_settlement_recovery::reconcile_unapplied(
                &conn,
                "legacy-edit",
                "applied-event",
                &approval,
                "no"
            )
            .unwrap_err(),
            "EDIT_RECONCILIATION_NOT_PROVEN"
        );
    }

    fn refuse_confirmed_edit(conn: &Connection, request: &Value, admission: bool) -> Value {
        crate::edit_settlement_recovery::run(
            conn,
            "legacy-edit",
            request,
            |_| {
                if admission {
                    Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into())
                } else {
                    Ok(())
                }
            },
            |_| Err("EDIT_COLLECTION_AMOUNT_MISMATCH".into()),
        )
        .unwrap()
    }

    fn edit_journal(conn: &Connection, event: &str) -> Value {
        crate::edit_settlement_recovery::inspect(conn, event, "legacy-edit")
            .unwrap()
            .unwrap()
    }

    // The legacy incident left two refused rows with no committed replacement.
    fn legacy_held_chain(conn: &Connection) -> Value {
        let request = journaled_edit_fixture(conn, false);
        refuse_confirmed_edit(conn, &request, true);
        let mut latest = request.clone();
        latest["client_event_id"] = json!("chain-b");
        latest["supersedes_client_event_id"] = json!("edit-event");
        conn.execute("INSERT INTO edit_settlement_attempts_v1
                SELECT organization_id,branch_id,terminal_id,'chain-b',order_id,?1,'refused',response_json,created_at
                FROM edit_settlement_attempts_v1 WHERE client_event_id='edit-event'",
                [latest.to_string()]).unwrap();
        latest
    }

    #[test]
    #[serial_test::serial]
    fn cashier_discards_a_proven_live_chain_without_pin_with_audit_and_closed_replay() {
        let _isolation = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let (request, before) = {
            let conn = db.conn.lock().unwrap();
            let request = legacy_held_chain(&conn);
            conn.execute(
                "UPDATE staff_shifts SET staff_name='Maria' WHERE id='edit-shift'",
                [],
            )
            .unwrap();
            db::set_setting(
                &conn,
                "staff",
                "staff_pin_hash",
                &bcrypt::hash("4321", 4).unwrap(),
            )
            .unwrap();
            (request, preview_database_snapshot(&conn).1)
        };
        let auth = crate::auth::AuthState::new();
        crate::auth::login(Some(json!({"pin":"4321"})), &db, &auth).unwrap();
        // The ordinary staff login is enough. No privileged/PIN grant.
        let answer = reconcile_unapplied_edit_settlement(&db,&auth,&json!({"orderId":"legacy-edit",
                "reconcile":{"decision":"discard_by_cashier","moneyChangedHands":false,"scope":"order"}})).unwrap();
        assert_eq!(answer["success"], true);
        assert_eq!(answer["closedEvents"].as_array().unwrap().len(), 2);
        let conn = db.conn.lock().unwrap();
        assert_eq!(preview_database_snapshot(&conn).1, before);
        assert!(
            crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
            ),
            2
        );
        let audit: String = conn.query_row("SELECT audit_json FROM edit_settlement_reconciliations_v1 WHERE client_event_id='edit-event'",[],|row|row.get(0)).unwrap();
        let audit: Value = serde_json::from_str(&audit).unwrap();
        assert_eq!(audit["decision"], "discarded_by_cashier");
        assert_eq!(audit["actor"]["staffId"], "cashier");
        assert_eq!(audit["actor"]["name"], "Maria");
        assert_eq!(audit["action"], "collect");
        assert_eq!(
            audit["methods"],
            json!([{"method":"cash","amountCents":450}])
        );
        assert_eq!(audit["charged"], false);
        assert_eq!(
            run_journaled_edit(&conn, &request).unwrap()["code"],
            "EDIT_SETTLEMENT_CLOSED"
        );
    }

    #[test]
    fn cashier_discard_requires_exact_false_and_an_on_shift_session() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        legacy_held_chain(&conn);
        let events =
            crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                .unwrap();
        for declared in [
            None,
            Some(json!(true)),
            Some(json!("false")),
            Some(json!(0)),
            Some(Value::Null),
        ] {
            assert_eq!(
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &json!({"staffId":"staff-user"}),
                    declared.as_ref()
                )
                .unwrap_err(),
                "EDIT_DISCARD_MONEY_DECLARED"
            );
        }
        assert_eq!(
            crate::edit_settlement_recovery::discard_by_cashier(
                &conn,
                "legacy-edit",
                &events,
                true,
                &Value::Null,
                Some(&json!(false))
            )
            .unwrap_err(),
            "STAFF_SESSION_EXPIRED"
        );
        assert_eq!(
            crate::edit_settlement_recovery::discard_by_cashier(
                &conn,
                "legacy-edit",
                &events,
                true,
                &json!({"staffId":"somebody-else"}),
                Some(&json!(false))
            )
            .unwrap_err(),
            "CASHIER_REQUIRED"
        );
        conn.execute("UPDATE staff_shifts SET status='closed'", [])
            .unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::discard_by_cashier(
                &conn,
                "legacy-edit",
                &events,
                true,
                &json!({"staffId":"staff-user"}),
                Some(&json!(false))
            )
            .unwrap_err(),
            "CASHIER_REQUIRED"
        );
        assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
    }

    #[test]
    fn cashier_discard_refuses_an_admitted_card_provider_but_not_plain_card() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for connected in [false, true] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            request["action"]["payments"][0]["method"] = json!("card");
            refuse_confirmed_edit(&conn, &request, true);
            if connected {
                crate::device_admission::admit_for_test(&conn, &["payment_terminal"]);
            }
            assert_eq!(
                crate::device_admission::is_admitted(&conn, "payment_terminal"),
                connected
            );
            let answer = crate::edit_settlement_recovery::discard_by_cashier(
                &conn,
                "legacy-edit",
                &["edit-event".into()],
                false,
                &json!({"staffId":"staff-user"}),
                Some(&json!(false)),
            );
            if connected {
                assert_eq!(answer.unwrap_err(), "EDIT_DISCARD_PROVIDER_CHECK_REQUIRED");
                assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
            } else {
                assert_eq!(answer.unwrap()["state"], "reconciled");
            }
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        }
    }

    #[test]
    fn cashier_discard_refuses_unproven_or_changed_event_sets_without_partial_closure() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for changed_set in [false, true] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            legacy_held_chain(&conn);
            let mut events =
                crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                    .unwrap();
            if changed_set {
                events.pop();
            } else {
                conn.execute("UPDATE order_payments SET idempotency_key='edit:chain-b:payment:0' WHERE id='original-six'",[]).unwrap();
            }
            assert_eq!(
                crate::edit_settlement_recovery::discard_by_cashier(
                    &conn,
                    "legacy-edit",
                    &events,
                    true,
                    &json!({"staffId":"staff-user"}),
                    Some(&json!(false))
                )
                .unwrap_err(),
                "EDIT_RECONCILIATION_NOT_PROVEN"
            );
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
            assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
        }
    }

    #[test]
    fn cashier_discard_audit_failure_rolls_back_the_whole_chain() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        legacy_held_chain(&conn);
        conn.execute_batch(
            "CREATE TRIGGER discard_second_refusal BEFORE UPDATE ON edit_settlement_attempts_v1
                WHEN NEW.client_event_id='edit-event' AND NEW.state='reconciled'
                BEGIN SELECT RAISE(ABORT,'test constraint'); END;",
        )
        .unwrap();
        let events =
            crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                .unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::discard_by_cashier(
                &conn,
                "legacy-edit",
                &events,
                true,
                &json!({"staffId":"staff-user"}),
                Some(&json!(false))
            )
            .unwrap_err(),
            "EDIT_LOCAL_STORAGE_CONSTRAINT"
        );
        assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
        assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
    }

    #[test]
    fn z_data_lists_cashier_discard_audits_in_its_scoped_window() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            legacy_held_chain(&conn);
            conn.execute(
                "UPDATE orders SET order_number='00055' WHERE id='legacy-edit'",
                [],
            )
            .unwrap();
            let opened = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
            conn.execute(
                    "UPDATE staff_shifts SET staff_name='Maria',check_in_time=?1,created_at=?1,updated_at=?1 WHERE id='edit-shift'",
                    [opened],
                )
                .unwrap();
            let events =
                crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                    .unwrap();
            crate::edit_settlement_recovery::discard_by_cashier(
                &conn,
                "legacy-edit",
                &events,
                true,
                &json!({"staffId":"staff-user"}),
                Some(&json!(false)),
            )
            .unwrap();
            // Neither another terminal nor an earlier window may leak in.
            conn.execute("UPDATE edit_settlement_reconciliations_v1 SET terminal_id='other-till' WHERE client_event_id='chain-b'",[]).unwrap();
            let rows = crate::edit_settlement_recovery::discarded_corrections(
                &conn,
                "edit-branch",
                "2000-01-01T00:00:00Z",
                "2100-01-01T00:00:00Z",
            )
            .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["amountCents"], 450);
            assert_eq!(rows[0]["orderNumber"], "00055");
            assert_eq!(rows[0]["actorName"], "Maria");
            assert!(crate::edit_settlement_recovery::discarded_corrections(
                &conn,
                "other-branch",
                "2000-01-01T00:00:00Z",
                "2100-01-01T00:00:00Z"
            )
            .unwrap()
            .is_empty());
            assert!(crate::edit_settlement_recovery::discarded_corrections(
                &conn,
                "edit-branch",
                "2000-01-01T00:00:00Z",
                "2001-01-01T00:00:00Z"
            )
            .unwrap()
            .is_empty());
        }
        let preview = crate::zreport::preview_z_report_for_date(
            &db,
            &json!({"branchId":"edit-branch",
                "date":chrono::Utc::now().format("%Y-%m-%d").to_string()}),
        )
        .unwrap();
        assert_eq!(
            preview["report"]["reportJson"]["discardedCorrections"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "{preview}"
        );
    }

    #[test]
    fn renewal_supersedes_the_whole_held_chain_even_when_it_is_refused() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        // Both failure boundaries must leave the replacement committed.
        for admission in [false, true] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let a = journaled_edit_fixture(&conn, false);
            refuse_confirmed_edit(&conn, &a, true);
            let mut b = a.clone();
            b["client_event_id"] = json!("chain-b");
            b["supersedes_client_event_id"] = json!("edit-event");
            assert_eq!(
                refuse_confirmed_edit(&conn, &b, admission)["success"],
                false
            );
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "superseded");
            assert_eq!(
                edit_journal(&conn, "edit-event")["response"]["supersededBy"],
                "chain-b"
            );
            assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
            assert_eq!(
                crate::edit_settlement_recovery::pending_financial_events(&conn, "legacy-edit")
                    .unwrap(),
                vec!["chain-b"]
            );
            // An exact refused replay still reaches its original failure;
            // its already committed replacement is never reopened.
            assert_eq!(
                refuse_confirmed_edit(&conn, &b, admission)["success"],
                false
            );
            let mut c = a.clone();
            c["client_event_id"] = json!("chain-c");
            c["supersedes_client_event_id"] = json!("chain-b");
            let applied = run_journaled_edit(&conn, &c).unwrap();
            assert_eq!(applied["success"], true, "{applied}");
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "superseded");
            assert_eq!(edit_journal(&conn, "chain-b")["state"], "superseded");
            assert_eq!(edit_journal(&conn, "chain-c")["state"], "applied");
            assert!(crate::edit_settlement_recovery::pending_financial_events(
                &conn,
                "legacy-edit"
            )
            .unwrap()
            .is_empty());
            assert_eq!(
                run_journaled_edit(&conn, &a).unwrap()["code"],
                "EDIT_SETTLEMENT_CLOSED"
            );
            assert_eq!(run_journaled_edit(&conn, &c).unwrap(), applied);
        }
    }

    #[test]
    fn renewal_naming_only_the_latest_also_closes_older_proven_attempts() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = legacy_held_chain(&conn);
        request["client_event_id"] = json!("chain-c");
        request["supersedes_client_event_id"] = json!("chain-b");
        let preview = parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
        assert_eq!(
            preview_edit_settlement_superseding(&conn, &preview, &["chain-b".into()]).unwrap()
                ["requiredAction"],
            "collect"
        );
        let applied = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(applied["success"], true, "{applied}");
        for event in ["edit-event", "chain-b"] {
            assert_eq!(edit_journal(&conn, event)["state"], "superseded");
            assert_eq!(
                edit_journal(&conn, event)["response"]["supersededBy"],
                "chain-c"
            );
        }
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 2);
    }

    #[test]
    fn renewal_never_closes_an_attempt_that_is_not_proven_unapplied() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = legacy_held_chain(&conn);
        conn.execute("UPDATE order_payments SET idempotency_key='edit:edit-event:payment:0' WHERE id='original-six'", []).unwrap();
        let before_a = edit_journal(&conn, "edit-event");
        let before_b = edit_journal(&conn, "chain-b");
        request["client_event_id"] = json!("chain-c");
        request["supersedes_client_event_id"] = json!("chain-b");
        assert_eq!(
            run_journaled_edit(&conn, &request).unwrap_err(),
            "ORDER_EDIT_SETTLEMENT_PENDING"
        );
        assert_eq!(edit_journal(&conn, "edit-event"), before_a);
        assert_eq!(edit_journal(&conn, "chain-b"), before_b);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM edit_settlement_attempts_v1"),
            2
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
    }

    #[test]
    fn startup_collapses_a_proven_chain_to_its_newest_attempt() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        // Chronological order, then event id, decide the newest.
        for different_time in [false, true] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            legacy_held_chain(&conn);
            if different_time {
                conn.execute("UPDATE edit_settlement_attempts_v1 SET created_at='9999-01-01' WHERE client_event_id='chain-b'", []).unwrap();
            }
            let (newest, older) = if different_time {
                ("chain-b", "edit-event")
            } else {
                ("edit-event", "chain-b")
            };
            assert_eq!(
                crate::edit_settlement_recovery::collapse_proven_chains_on_startup(&conn).unwrap(),
                1
            );
            assert_eq!(edit_journal(&conn, newest)["state"], "refused");
            let closed = edit_journal(&conn, older);
            assert_eq!(closed["state"], "superseded");
            assert_eq!(closed["response"]["supersededBy"], newest);
            assert_eq!(closed["response"]["reason"], "chain_collapsed_on_startup");
            assert_eq!(
                crate::edit_settlement_recovery::collapse_proven_chains_on_startup(&conn).unwrap(),
                0
            );
            assert_eq!(edit_journal(&conn, older), closed);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
        }
    }

    #[test]
    fn startup_leaves_an_unproven_chain_untouched() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        legacy_held_chain(&conn);
        conn.execute("UPDATE order_payments SET idempotency_key='edit:edit-event:payment:0' WHERE id='original-six'", []).unwrap();
        let before = [
            edit_journal(&conn, "edit-event"),
            edit_journal(&conn, "chain-b"),
        ];
        for _ in 0..2 {
            assert_eq!(
                crate::edit_settlement_recovery::collapse_proven_chains_on_startup(&conn).unwrap(),
                0
            );
            assert_eq!(
                [
                    edit_journal(&conn, "edit-event"),
                    edit_journal(&conn, "chain-b")
                ],
                before
            );
        }
    }

    mod held_order_close {
        include!("../commands/orders_held_close_tests.rs");
    }

    #[test]
    #[serial_test::serial]
    fn a_live_orders_held_correction_closes_from_the_z_checks_with_approval() {
        let _isolation = crate::repairs::isolate_lifecycle_for_test();
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "11111111-1111-4111-8111-111111111111"),
            ("branch_id", "edit-branch"),
        ]);
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            let request = journaled_edit_fixture(&conn, false);
            refuse_confirmed_edit(&conn, &request, true);
            db::set_setting(
                &conn,
                "staff",
                "admin_pin_hash",
                &bcrypt::hash("1234", 4).unwrap(),
            )
            .unwrap();
        }
        let auth = crate::auth::AuthState::new();
        crate::auth::login(Some(json!({"pin":"1234"})), &db, &auth).unwrap();
        let close = json!({"orderId":"legacy-edit","items":[],"action":{"type":"none"},
                "reconcile":{"decision":"close_without_money","scope":"order","reason":"Checked bank POS and drawer"}});
        assert!(reconcile_unapplied_edit_settlement(&db, &auth, &close).is_err());
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
        }
        cashier_may_refund(&db.conn.lock().unwrap());
        let closed = reconcile_unapplied_edit_settlement(&db, &auth, &close).unwrap();
        assert_eq!(closed["closedEvents"], json!(["edit-event"]));
        let conn = db.conn.lock().unwrap();
        assert_eq!(edit_journal(&conn, "edit-event")["state"], "reconciled");
        assert!(
            crate::payment_integrity::load_payments_not_saved_blockers(&conn, "edit-branch")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
            ),
            1
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
    }

    #[test]
    fn a_held_correction_that_is_not_proven_never_closes() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        refuse_confirmed_edit(&conn, &request, true);
        conn.execute("UPDATE order_payments SET idempotency_key='edit:edit-event:payment:0' WHERE id='original-six'", []).unwrap();
        assert_eq!(
            proven_held_corrections(&conn, "legacy-edit", None).unwrap_err(),
            "EDIT_RECONCILIATION_NOT_PROVEN"
        );
        assert_eq!(
            crate::edit_settlement_recovery::reconcile_unapplied(
                &conn,
                "legacy-edit",
                "edit-event",
                &json!({"approvedBy":"manager"}),
                "Checked drawer"
            )
            .unwrap_err(),
            "EDIT_RECONCILIATION_NOT_PROVEN"
        );
        assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
    }

    #[test]
    fn journaled_edit_collect_uses_the_drawer_owner_after_three_driver_check_ins() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for amount in [1.90, 1.9000000000000004] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            conn.execute("UPDATE staff_shifts SET check_in_time='2026-11-02T14:59:41Z' WHERE id='edit-shift'", []).unwrap();
            for index in 1..=3 {
                conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
                        VALUES(?1,?2,'driver','edit-branch','11111111-1111-4111-8111-111111111111',?3,'active','pending','EUR','now','now')",
                        params![format!("driver-shift-{index}"),format!("driver-{index}"),format!("2026-11-02T15:00:0{index}Z")]).unwrap();
            }
            request["items"][1]["unit_price"] = json!(1.9);
            request["items"][1]["total_price"] = json!(1.9);
            request["action"] = json!({"type":"collect","payments":[{"method":"card","amount":amount,"paymentOrigin":"manual",
                    "staffId":"driver-3","staffShiftId":"driver-shift-3","collectedBy":"cashier_drawer"}]});
            let response = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(response["success"], true, "{response}");
            let owner: (String, String, i64) = conn.query_row("SELECT staff_shift_id,staff_id,amount_cents FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
                    [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
            assert_eq!(owner, ("edit-shift".into(), "cashier".into(), 190));
        }
    }

    /// As for a sale: a till without its own cashier records an edit's
    /// money on the branch's cashier, never on a driver of this till.
    #[test]
    fn journaled_edit_collect_falls_back_to_the_branch_drawer_owner() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        conn.execute(
            "UPDATE staff_shifts SET terminal_id='another-terminal' WHERE id='edit-shift'",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
                VALUES('driver-shift-1','driver-1','driver','edit-branch','11111111-1111-4111-8111-111111111111','2026-11-02T15:00:01Z','active','pending','EUR','now','now')",
                []).unwrap();
        request["items"][1]["unit_price"] = json!(1.9);
        request["items"][1]["total_price"] = json!(1.9);
        request["action"] = json!({"type":"collect","payments":[{"method":"card","amount":1.9,"paymentOrigin":"manual",
                "staffId":"driver-1","staffShiftId":"driver-shift-1","collectedBy":"cashier_drawer"}]});
        let response = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(response["success"], true, "{response}");
        let owner: (String, String) = conn.query_row("SELECT staff_shift_id,staff_id FROM order_payments WHERE idempotency_key='edit:edit-event:payment:0'",
                [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_eq!(owner, ("edit-shift".into(), "cashier".into()));
    }

    #[test]
    fn journaled_edit_drawer_refund_ignores_the_screens_driver_shift() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for requested_handler in [None, Some("cashier_drawer")] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            let drawer_shift = "aaaaaaaa-1111-4111-8111-111111111111";
            let drawer_staff = "bbbbbbbb-2222-4222-8222-222222222222";
            conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,terminal_id,check_in_time,status,sync_status,currency,created_at,updated_at)
                    VALUES(?1,?2,'cashier','edit-branch','11111111-1111-4111-8111-111111111111','2026-11-02T14:59:41Z','active','pending','EUR','now','now')",
                    params![drawer_shift, drawer_staff]).unwrap();
            conn.execute(
                "UPDATE staff_shifts SET status='closed' WHERE id='edit-shift'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE cash_drawer_sessions SET staff_shift_id=?1,cashier_id=?2",
                params![drawer_shift, drawer_staff],
            )
            .unwrap();
            request["items"] = json!([{ "id":"22222222-2222-4222-8222-222222222222", "name":"Original", "quantity":1,"unit_price":4.1,"total_price":4.1 }]);
            request["action"] = json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":1.9,"refundMethod":"cash",
                    "reason":"Correction","cashHandler":requested_handler,"staffId":"cccccccc-3333-4333-8333-333333333333","staffShiftId":"dddddddd-4444-4444-8444-444444444444"}]});
            let response = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(response["success"], true, "{response}");
            let owner: (String, String, String) = conn
                .query_row(
                    "SELECT staff_shift_id,staff_id,cash_handler FROM payment_adjustments",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                owner,
                (
                    drawer_shift.into(),
                    drawer_staff.into(),
                    "cashier_drawer".into()
                )
            );
            assert_eq!(
                count(
                    &conn,
                    "SELECT total_refunds_cents FROM cash_drawer_sessions"
                ),
                190
            );
        }
    }

    #[test]
    fn journaled_edit_without_a_branch_drawer_owner_refuses_preview_and_commit() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        // A historical owner, another branch's owner and later drivers
        // never substitute for a current cashier/manager of this branch.
        for (other_branch, refund) in [(false, false), (true, false), (false, true), (true, true)] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            let mut request = journaled_edit_fixture(&conn, false);
            if refund {
                request["items"] = json!([{ "id":"22222222-2222-4222-8222-222222222222", "name":"Original", "quantity":1,"unit_price":4.1,"total_price":4.1 }]);
                request["action"] = json!({"type":"refund","refunds":[{"paymentId":"original-six","amount":1.9,"refundMethod":"card","reason":"Correction"}]});
            }
            if other_branch {
                conn.execute(
                        "UPDATE staff_shifts SET terminal_id='another-terminal', branch_id='another-branch'",
                        [],
                    )
                    .unwrap();
            } else {
                conn.execute("UPDATE staff_shifts SET status='closed'", [])
                    .unwrap();
            }
            let payload =
                parse_order_edit_settlement_preview_payload(Some(request.clone())).unwrap();
            assert_eq!(
                preview_edit_settlement_in_connection(&conn, &payload).unwrap_err(),
                "EDIT_NO_DRAWER_OWNER_ON_SHIFT"
            );
            let response = run_journaled_edit(&conn, &request).unwrap();
            assert_eq!(
                response["error"], "EDIT_NO_DRAWER_OWNER_ON_SHIFT",
                "{response}"
            );
            assert_eq!(
                edit_journal(&conn, "edit-event")["response"]["error"],
                "EDIT_NO_DRAWER_OWNER_ON_SHIFT"
            );
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue"), 0);
            assert_eq!(
                conn.query_row(
                    "SELECT total_amount FROM orders WHERE id='legacy-edit'",
                    [],
                    |row| row.get::<_, f64>(0)
                )
                .unwrap(),
                6.0
            );
        }
    }

    /// field incident #00055 (28/10/2026): refused card collections of an order
    /// cancelled afterwards held every Z, and the editor that offers the
    /// manager's close could no longer be opened.
    #[test]
    fn a_cancelled_orders_held_corrections_close_from_the_z_checks() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let (payload, action) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        apply_journaled_edit_settlement_admitted(
            &conn,
            "legacy-edit",
            &payload,
            action,
            &request,
            "2026-10-06T10:00:00Z",
            |_| Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into()),
        )
        .unwrap();
        let blockers = |conn: &rusqlite::Connection| {
            crate::payment_integrity::load_payments_not_saved_blockers(conn, "edit-branch").unwrap()
        };
        assert_eq!(
            blockers(&conn)[0].reason_variant.as_deref(),
            Some("order_open")
        );
        assert_eq!(
            proven_held_corrections(&conn, "legacy-edit", None).unwrap(),
            vec!["edit-event"]
        );
        conn.execute(
            "UPDATE orders SET status='cancelled' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        let held = blockers(&conn);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].reason_code, "edit_settlement_not_saved");
        assert_eq!(held[0].reason_variant.as_deref(), Some("order_cancelled"));
        let proven = proven_held_corrections(&conn, "legacy-edit", None).unwrap();
        assert_eq!(proven, vec!["edit-event".to_string()]);
        let approval = json!({"approvedBy":"manager-1","via":"manager_pin"});
        for event in &proven {
            crate::edit_settlement_recovery::reconcile_unapplied(
                &conn,
                "legacy-edit",
                event,
                &approval,
                "Order cancelled; closed from the Z checks",
            )
            .unwrap();
        }
        assert!(blockers(&conn).is_empty());
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
            ),
            1
        );
        // Nothing is left to close.
        assert_eq!(
            proven_held_corrections(&conn, "legacy-edit", None).unwrap_err(),
            "EDIT_RECONCILIATION_NOT_PROVEN"
        );
    }

    #[test]
    fn edit_policy_reads_the_server_gate_then_terminal_flags_and_refuses_after_journaling() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let request = journaled_edit_fixture(&conn, false);
        let server = crate::edit_settlement_recovery::edit_method_policy(
            &conn,
            &json!({"method_policy":{"payment_processing":true,"cash_payments":false,"card_payments":true,"cash":false,"card":true},"max_lines":50}),
        );
        assert_eq!(server["allowedMethods"], json!(["card"]));
        assert_eq!(server["maxLines"], 50);
        db::set_setting(
            &conn,
            "terminal",
            "enabled_features",
            r#"{"payment_processing":false}"#,
        )
        .unwrap();
        let fallback = crate::edit_settlement_recovery::edit_method_policy(&conn, &json!({}));
        assert_eq!(fallback["allowedMethods"], json!([]));
        assert_eq!(fallback["source"], "terminal_settings");
        db::set_setting(
            &conn,
            "terminal",
            "enabled_features",
            r#"{"cashPayments":true,"card_payments":"false"}"#,
        )
        .unwrap();
        assert_eq!(
            crate::edit_settlement_recovery::edit_method_policy(&conn, &json!({}))
                ["allowedMethods"],
            json!(["cash"])
        );
        assert_eq!(
            crate::edit_settlement_recovery::require_edit_policy(
                &conn,
                "legacy-edit",
                "edit-event",
                &["card".into()],
                2
            )
            .unwrap_err(),
            "EDIT_SETTLEMENT_METHOD_UNAVAILABLE"
        );
        assert_eq!(
            crate::edit_settlement_recovery::require_edit_policy(
                &conn,
                "legacy-edit",
                "edit-event",
                &["cash".into()],
                51
            )
            .unwrap_err(),
            "EDIT_TOO_MANY_LINES"
        );
        // A tender the terminal may not record is refused after the confirmed
        // action is journaled: traced and held, never sent to a 403.
        let (payload, action) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        let methods = edit_settlement_action_methods(&action);
        db::set_setting(
            &conn,
            "terminal",
            "enabled_features",
            r#"{"cash_payments":false}"#,
        )
        .unwrap();
        let refused = apply_journaled_edit_settlement_admitted(
            &conn,
            "legacy-edit",
            &payload,
            action,
            &request,
            "2026-10-06T10:00:00Z",
            |conn| {
                crate::edit_settlement_recovery::require_edit_policy(
                    conn,
                    "legacy-edit",
                    "edit-event",
                    &methods,
                    2,
                )
            },
        )
        .unwrap();
        assert_eq!(refused["error"], "EDIT_SETTLEMENT_METHOD_UNAVAILABLE");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='orders' AND record_id='legacy-edit'"), 0);
        assert_eq!(
            crate::edit_settlement_recovery::pending_financial_edits(&conn, "edit-branch").unwrap(),
            vec!["legacy-edit"]
        );
    }

    #[test]
    fn an_edit_collects_or_returns_only_the_difference_it_causes_in_exact_cents() {
        // (original total, effective paid, ledger paid, next total) -> action
        for (original, effective, ledger, next, expected) in [
            (1000, 1000, 1000, 1001, "collect"), // one cent more: collect one cent
            (1000, 1000, 1000, 999, "refund"),   // one cent less: return one cent
            (1000, 1000, 1000, 1000, "none"),
            (1000, 400, 400, 1000, "none"), // partly paid, equal total: nothing
            (1000, 400, 400, 1500, "none"), // partly paid grows: balance stays open
            (1000, 400, 400, 700, "none"),  // drops but stays above what was paid
            (1000, 400, 400, 300, "refund"), // drops below what was paid: return 1.00
            (0, 0, 0, 500, "none"),         // unpaid
            (1000, 1000, 0, 1200, "collect"), // proven paid, rows missing: collect the growth
            (1000, 1000, 0, 800, "none"),   // a refund needs the local rows
        ] {
            assert_eq!(
                edit_settlement_action_for_cents(original, effective, ledger, next),
                expected,
                "{original} {effective} {ledger} {next}"
            );
        }
    }

    #[test]
    fn a_partly_paid_order_correction_never_collects_the_old_balance() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let mut request = journaled_edit_fixture(&conn, false);
        conn.execute(
            "UPDATE order_payments SET amount=3,amount_cents=300 WHERE id='original-six'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET payment_status='partially_paid' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
        let (payload, _) =
            parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
        let preview = preview_edit_settlement_in_connection(&conn, &payload).unwrap();
        assert_eq!(preview["requiredAction"], "none", "{preview}");
        // A confirmed collection of the old balance is refused before any write.
        request["action"]["payments"][0]["amount"] = json!(7.5);
        let refused = run_journaled_edit(&conn, &request).unwrap();
        assert_eq!(
            refused["error"], "EDIT_SETTLEMENT_EXACT_ACTION_REQUIRED",
            "{refused}"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
    }
}

fn stored_vat(conn: &Connection, order_id: &str) -> (f64, Option<i64>) {
    conn.query_row(
        "SELECT tax_amount, tax_amount_cents FROM orders WHERE id = ?1",
        [order_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn a_financial_update_recomputes_the_vat_from_the_order_lines() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(&conn, "financial-vat", 13.0, "pending", None);
    // The split modal still sends the renderer's own figure.
    let payload = parse_order_update_financials_payload(Some(serde_json::json!({
        "orderId": "financial-vat", "totalAmount": 12.0, "subtotal": 13.0,
        "discountAmount": 1.0, "discountPercentage": 0, "taxAmount": 9.99,
        "deliveryFee": 0, "tipAmount": 0
    })))
    .unwrap();
    update_order_financials_in_connection(&conn, &payload, "2026-10-07T10:00:00Z").unwrap();
    // 12.00 at 24% included: VAT 2.32, never the renderer's 9.99.
    assert_eq!(stored_vat(&conn, "financial-vat"), (2.32, Some(232)));
    let push = queued_order_push(&conn, "financial-vat");
    assert_eq!(push["tax_amount_cents"], 232);
    assert_eq!(
        push["totalAmount"], 12.0,
        "the money the cashier set is unchanged"
    );
    assert_eq!(push["subtotal"], 13.0);
}

#[test]
fn an_edit_without_a_server_quote_recomputes_the_vat_and_a_quote_keeps_its_own() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    seed_order(&conn, "edit-vat", 7.0, "pending", None);
    let (response, _) = apply_edit_settlement_in_connection(
        &conn,
        &edit_payload("edit-vat", 7.0, None),
        EditSettlementActionPayload::None,
        "2026-10-07T10:00:00Z",
    )
    .expect("apply edit");
    assert_eq!(response["success"], true, "{response}");
    // 7.00 at 24% included: VAT 1.35.
    assert_eq!(stored_vat(&conn, "edit-vat"), (1.35, Some(135)));

    // The server's quoted VAT is the canonical one and stays.
    let quoted = financials_from_server_quote(&serde_json::json!({
        "total_amount": 7.0, "subtotal": 7.0, "tax_amount": 1.34, "discount_amount": 0,
        "delivery_fee": 0, "tip_amount": 0
    }))
    .unwrap();
    apply_edit_settlement_financial_adjustments(
        &conn,
        "edit-vat",
        Some(&quoted),
        "2026-10-07T10:01:00Z",
    )
    .unwrap();
    refresh_edited_order_vat(&conn, "edit-vat", Some(&quoted));
    assert_eq!(stored_vat(&conn, "edit-vat"), (1.34, Some(134)));
}

#[test]
fn a_header_only_edit_stays_metadata_only_whatever_vat_the_order_stores() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let mut request = journaled_edit_fixture(&conn, false);
    request["items"].as_array_mut().unwrap().pop();
    // The renderer derives its own single-rate figure (0 here, 24% of the
    // total at a till without a stored checkout rate).
    request["financials"] = serde_json::json!({"totalAmount": 6, "deliveryFee": 0, "taxAmount": 0});
    for stored in [0.0, 1.16] {
        conn.execute(
            "UPDATE orders SET tax_amount = ?1, tax_amount_cents = ?2 WHERE id = 'legacy-edit'",
            params![stored, Cents::round_half_even(stored).as_i64()],
        )
        .unwrap();
        let payload = parse_order_update_items_payload(Some(request.clone()), None).unwrap();
        assert!(
            is_metadata_only_item_edit(
                &conn,
                "legacy-edit",
                &payload.items,
                payload.order_updates.as_ref(),
                payload.financials.as_ref()
            )
            .unwrap(),
            "stored VAT {stored}"
        );
    }
    // A real money change is still no header edit.
    let mut changed = request.clone();
    changed["financials"]["totalAmount"] = serde_json::json!(7);
    let payload = parse_order_update_items_payload(Some(changed), None).unwrap();
    assert!(!is_metadata_only_item_edit(
        &conn,
        "legacy-edit",
        &payload.items,
        payload.order_updates.as_ref(),
        payload.financials.as_ref()
    )
    .unwrap());
}

#[test]
fn the_paid_edit_preflight_and_preview_are_unchanged_by_the_stored_vat() {
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    let request = journaled_edit_fixture(&conn, false);
    conn.execute(
            "UPDATE orders SET supabase_id='44444444-4444-4444-8444-444444444444' WHERE id='legacy-edit'",
            [],
        )
        .unwrap();
    let (payload, _) = parse_order_edit_settlement_apply_payload(Some(request.clone())).unwrap();
    let read = |conn: &Connection| {
        let mut preflight =
            crate::edit_settlement_recovery::capture_preflight(conn, "legacy-edit").unwrap();
        // The stored VAT is part of the restore snapshot, never compared.
        for key in ["tax_amount", "tax_amount_cents"] {
            if let Some(object) = preflight.as_object_mut() {
                object.remove(key);
            }
        }
        (
            preview_edit_settlement_in_connection(conn, &payload).unwrap(),
            preflight,
        )
    };
    conn.execute(
        "UPDATE orders SET tax_amount = 0, tax_amount_cents = NULL WHERE id = 'legacy-edit'",
        [],
    )
    .unwrap();
    let previous = read(&conn);
    conn.execute(
        "UPDATE orders SET tax_amount = 1.16, tax_amount_cents = 116 WHERE id = 'legacy-edit'",
        [],
    )
    .unwrap();
    assert_eq!(read(&conn), previous);
}

#[test]
fn a_header_correction_ack_adopts_the_server_vat() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let db = test_db();
    let conn = db.conn.lock().unwrap();
    journaled_edit_fixture(&conn, false);
    conn.execute("UPDATE orders SET supabase_id='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',sync_status='synced',tax_amount=1.16,tax_amount_cents=116 WHERE id='legacy-edit'",[]).unwrap();
    let first = serde_json::json!({"orderId":"legacy-edit","customerName":"First","customerPhone":"123","deliveryAddress":"","expectedVersion":1});
    update_customer_headers_in_connection(&conn, first, Some(&header_test_proof(&conn, 1)))
        .unwrap();
    let mut canonical =
        crate::edit_settlement_recovery::capture_order_headers(&conn, "legacy-edit").unwrap();
    canonical["id"] = serde_json::json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
    canonical["organization_id"] = serde_json::json!("edit-org");
    canonical["branch_id"] = serde_json::json!("edit-branch");
    canonical["version"] = serde_json::json!(2);
    canonical["status"] = serde_json::json!("pending");
    canonical["total_amount"] = serde_json::json!(6.0);
    canonical["tax_amount"] = serde_json::json!(1.15);
    canonical["tax_amount_cents"] = serde_json::json!(115);
    crate::sync_queue::apply_ack_for_test(
        &conn,
        "orders",
        "legacy-edit",
        &serde_json::json!({"success": true, "data": canonical}),
    )
    .unwrap();
    assert_eq!(stored_vat(&conn, "legacy-edit"), (1.15, Some(115)));
}
