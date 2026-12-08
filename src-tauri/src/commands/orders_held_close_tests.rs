use super::*;

fn fixture() -> (db::DbState, crate::auth::AuthState) {
    let db = test_db();
    legacy_held_chain(&db.conn.lock().unwrap());
    let auth = crate::auth::AuthState::new();
    crate::auth::tests::login_as_admin(&db, &auth);
    (db, auth)
}

fn close(db: &db::DbState, auth: &crate::auth::AuthState) -> Result<Value, String> {
    cashier_may_refund(&db.conn.lock().unwrap());
    reconcile_unapplied_edit_settlement(
        db,
        auth,
        &json!({
            "orderId": "legacy-edit", "items": [], "action": {"type": "none"},
            "reconcile": {"decision": "close_without_money", "scope": "order",
                "reason": "Checked drawer"}
        }),
    )
}

#[test]
#[serial_test::serial]
fn manager_close_reports_every_held_attempt() {
    let _isolation = crate::repairs::isolate_lifecycle_for_test();
    let _keyring = crate::tests::fake_keyring::install_seeded([
        ("terminal_id", "11111111-1111-4111-8111-111111111111"),
        ("branch_id", "edit-branch"),
    ]);
    let (db, auth) = fixture();
    let closed = close(&db, &auth).unwrap();
    assert_eq!(closed["closedEvents"], json!(["chain-b", "edit-event"]));
    let conn = db.conn.lock().unwrap();
    assert_eq!(edit_journal(&conn, "chain-b")["state"], "reconciled");
    assert_eq!(edit_journal(&conn, "edit-event")["state"], "reconciled");
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
}

#[test]
#[serial_test::serial]
fn second_held_close_failure_rolls_back_and_retry_reports_both_attempts() {
    let _isolation = crate::repairs::isolate_lifecycle_for_test();
    let _keyring = crate::tests::fake_keyring::install_seeded([
        ("terminal_id", "11111111-1111-4111-8111-111111111111"),
        ("branch_id", "edit-branch"),
    ]);
    let (db, auth) = fixture();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER refuse_second_close
             BEFORE UPDATE OF state ON edit_settlement_attempts_v1
             WHEN OLD.client_event_id='edit-event' AND NEW.state='reconciled'
             BEGIN SELECT RAISE(ABORT,'second close failed'); END;",
        )
        .unwrap();
    }
    assert!(close(&db, &auth).is_err());
    let after_failure = {
        let conn = db.conn.lock().unwrap();
        let states = [
            edit_journal(&conn, "chain-b")["state"].clone(),
            edit_journal(&conn, "edit-event")["state"].clone(),
        ];
        conn.execute_batch("DROP TRIGGER refuse_second_close")
            .unwrap();
        states
    };
    let closed = close(&db, &auth).unwrap();
    assert_eq!(closed["closedEvents"], json!(["chain-b", "edit-event"]));
    assert_eq!(after_failure, [json!("refused"), json!("refused")]);
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM edit_settlement_reconciliations_v1"
        ),
        2
    );
}

#[test]
#[serial_test::serial]
fn a_new_hold_at_the_first_transition_refuses_the_whole_close() {
    let _isolation = crate::repairs::isolate_lifecycle_for_test();
    let _keyring = crate::tests::fake_keyring::install_seeded([
        ("terminal_id", "11111111-1111-4111-8111-111111111111"),
        ("branch_id", "edit-branch"),
    ]);
    let (db, auth) = fixture();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER add_hold_after_proof
             BEFORE UPDATE OF state ON edit_settlement_attempts_v1
             WHEN OLD.client_event_id='chain-b' AND NEW.state='reconciled'
             BEGIN
               INSERT INTO edit_settlement_attempts_v1
               SELECT organization_id,branch_id,terminal_id,'new-hold',order_id,
                 json_set(request_json,'$.client_event_id','new-hold'),'refused',
                 response_json,created_at
               FROM edit_settlement_attempts_v1 WHERE client_event_id='chain-b';
             END;",
        )
        .unwrap();
    }
    assert_eq!(
        close(&db, &auth).unwrap_err(),
        "EDIT_RECONCILIATION_NOT_PROVEN"
    );
    let conn = db.conn.lock().unwrap();
    assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
    assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
}

/// 9.3 (ORD-00008): `orders_apply_edit_settlement` rejects with
/// `normalize_edit_error(error)`. The money guard's envelope must survive it
/// whole, so the PIN prompt can say which operation asks and why.
#[test]
#[serial_test::serial]
fn a_refused_held_close_keeps_its_operation_and_reason_for_the_prompt() {
    let _isolation = crate::repairs::isolate_lifecycle_for_test();
    let _keyring = crate::tests::fake_keyring::install_seeded([
        ("terminal_id", "11111111-1111-4111-8111-111111111111"),
        ("branch_id", "edit-branch"),
    ]);
    let (db, auth) = fixture();
    crate::auth::tests::clear_grants_for_test(&auth);
    let request = json!({
        "orderId": "legacy-edit", "items": [], "action": {"type": "none"},
        "reconcile": {"decision": "close_without_money", "scope": "order",
            "reason": "Checked drawer"}
    });
    let rejected = |auth: &crate::auth::AuthState| -> Value {
        let error = crate::edit_settlement_recovery::normalize_edit_error(
            reconcile_unapplied_edit_settlement(&db, auth, &request).unwrap_err(),
        );
        serde_json::from_str(&error).unwrap_or_else(|_| panic!("flattened: {error}"))
    };

    let asked = rejected(&auth);
    assert_eq!(asked["code"], json!("REAUTH_REQUIRED"), "{asked}");
    assert_eq!(asked["operation"], json!("close_held_correction"), "{asked}");
    assert!(
        matches!(
            asked["reasonCode"].as_str(),
            Some("till_pin_stale" | "approver_required" | "no_eligible_shift")
        ),
        "{asked}"
    );

    let signed_out = rejected(&crate::auth::AuthState::new());
    assert_eq!(signed_out["code"], json!("AUTH_SESSION_REQUIRED"), "{signed_out}");
    assert_eq!(signed_out["operation"], json!("close_held_correction"), "{signed_out}");
    assert_eq!(signed_out["reasonCode"], json!("session_not_signed_in"), "{signed_out}");

    let conn = db.conn.lock().unwrap();
    assert_eq!(edit_journal(&conn, "chain-b")["state"], "refused");
    assert_eq!(edit_journal(&conn, "edit-event")["state"], "refused");
}
