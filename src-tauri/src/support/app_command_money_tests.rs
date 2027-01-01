use super::*;
use crate::{
    device_admission,
    fiscal::active_cache,
    gift_financial_opening::OpeningScope,
    manual_order_cancellation::{CanonicalReceipts, ProviderAdmission, ReturnEvidence},
};

const PAYMENT: &str = "support-local-payment";
const SERVER_PAYMENT: &str = "10000000-0000-4000-8000-000000000016";
const CASHIER: &str = "10000000-0000-4000-8000-000000000017";

fn paid_fixture() -> Fixture {
    let f = fixture();
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET payment_status='paid' WHERE id=?1",
            [LOCAL],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments(id,order_id,remote_payment_id,method,amount,amount_cents,currency,
                status,payment_origin,sync_state,sync_status,created_at,updated_at)
             VALUES(?1,?2,?3,'cash',12,1200,'EUR','completed','manual','applied','synced',?4,?4)",
            params![PAYMENT,LOCAL,SERVER_PAYMENT,AT],
        ).unwrap();
    }
    f
}

fn open_drawer(f: &Fixture) -> String {
    {
        let conn = f.db.state.conn.lock().unwrap();
        for (key, value) in [
            ("currency", "EUR"),
            ("store_currency_branch_id", BRANCH),
            ("store_currency_available", "true"),
            ("store_currency_source", "branch_country"),
        ] {
            crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
        }
    }
    let shift = crate::shifts::open_shift(
        &f.db.state,
        &json!({"staffId":CASHIER,"staffName":"Test cashier","branchId":BRANCH,
            "terminalId":TERMINAL,"roleType":"cashier","openingCash":20.0}),
    )
    .unwrap();
    shift["shiftId"].as_str().unwrap().to_owned()
}

fn card_mark(f: &Fixture, branch: &str, mark: ProviderAdmission) {
    let conn = f.db.state.conn.lock().unwrap();
    device_admission::record_card_admission(
        &conn,
        &OpeningScope {
            organization_id: ORG.into(),
            branch_id: branch.into(),
            terminal_id: TERMINAL.into(),
        },
        mark,
    )
    .unwrap();
}

fn method_preview() -> Command {
    command(
        "payment.change_method",
        "preview",
        json!({"order_id":REMOTE,"payment_ref":SERVER_PAYMENT,"tender_to":"card"}),
        1,
    )
}

fn refund_preview(cents: i64, tender: &str) -> Command {
    command(
        "order.refund",
        "preview",
        json!({"order_id":LOCAL,"payment_ref":PAYMENT,"amount_minor":cents,"tender":tender}),
        1,
    )
}

fn approved_run(preview: &Command, p: &money::MoneyProof) -> Command {
    let step = input(preview);
    let mut run = command(
        step["operation"].as_str().unwrap(),
        "run",
        step["args"].clone(),
        2,
    );
    run.payload["action"]["inputs"]["money_legs"] = p.effect()["money_legs"].clone();
    run.payload_sha256 = confirmed_hash::hash(&run.payload);
    assert_eq!(validate(&run, None), Ok(()));
    run
}

fn money_proof(f: &Fixture, c: &Command) -> Result<money::MoneyProof, String> {
    money::MoneyProof::read(&f.db.state.conn.lock().unwrap(), &f.scope, c)
}

fn assert_money_refused(f: &Fixture, c: &Command, code: &str, denial: Option<&str>) {
    let error = money_proof(f, c)
        .err()
        .expect("guard must fire before the owner");
    let data = result_for_error(c, &error, f.now).unwrap();
    app_command_result(&data);
    assert_eq!(data["status"], "refused");
    assert_eq!(data["refusal_code"], code);
    assert_eq!(data["denied_reason"].as_str(), denial);
    assert_eq!(data["effect"], empty_effect());
}

fn preview_and_intent(
    f: &mut Fixture,
    preview: &Command,
) -> (Command, money::MoneyProof, snapshot::Snapshot) {
    assert_eq!(validate(preview, None), Ok(()));
    let p = money_proof(f, preview).unwrap();
    let run = approved_run(preview, &p);
    finish_preview(f, preview, &p, p.effect());
    let p = money_proof(f, &run).unwrap();
    preview_matches(&f.executor.db.conn, &run, &p).unwrap();
    let snap = run_intent(f, &run, &p);
    (run, p, snap)
}

fn assert_writes(effect: &Value, rows: &[(&str, u64)]) {
    let map: std::collections::BTreeMap<_, _> = rows
        .iter()
        .map(|(table, count)| (("main".to_owned(), table.to_string()), *count))
        .collect();
    let count: u64 = rows.iter().map(|(_, count)| count).sum();
    assert_eq!(expected_writes(effect).unwrap(), (map, count));
}

#[test]
fn method_change_uses_the_exact_payment_and_counts_courier_and_queue_writes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = paid_fixture();
    let _drawer = open_drawer(&f);
    card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,
                status,check_in_time,created_at,updated_at)
             VALUES('driver-shift','driver','Driver',?1,?2,'driver','active',?3,?3,?3)",
            params![BRANCH, TERMINAL, AT],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET driver_id='driver',staff_shift_id='driver-shift',order_type='delivery'
               WHERE id=?1", [LOCAL],
        ).unwrap();
        conn.execute(
            "INSERT INTO driver_earnings(id,driver_id,staff_shift_id,order_id,branch_id,
                payment_method,total_earning,cash_collected,cash_collected_cents,created_at,updated_at)
             VALUES('earning','driver','driver-shift',?1,?2,'cash',0,12,1200,?3,?3)",
            params![LOCAL,BRANCH,AT],
        ).unwrap();
        conn.execute(
            "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,created_at,updated_at)
               VALUES('separate-payment',?1,'cash',1,100,'EUR',?2,?2)", params![LOCAL,AT],
        ).unwrap();
        for (table, id) in [("payments", PAYMENT), ("driver_earnings", "earning")] {
            crate::sync_queue::enqueue_payload_item(
                &conn,
                table,
                id,
                "INSERT",
                &json!({"organization_id":ORG}),
                None,
                Some("financial"),
                Some("manual"),
                None,
            )
            .unwrap();
        }
    }
    let preview = method_preview();
    let (run, p, snap) = preview_and_intent(&mut f, &preview);
    let effect = p.effect();
    assert_eq!(
        effect["money_legs"],
        json!([{
            "leg_id":format!("move:{SERVER_PAYMENT}"),"payment_ref":SERVER_PAYMENT,
            "direction":"move","amount_minor":1200,"currency":"EUR","tender_from":"cash","tender_to":"card"
        }])
    );
    assert_writes(
        &effect,
        &[
            ("orders", 2),
            ("order_payments", 3),
            ("driver_earnings", 1),
            ("recovery_action_log", 1),
            ("parity_sync_queue", 4),
        ],
    );
    let before = recover_order(&f, &run);
    assert_eq!(before["status"], "refused");
    assert_eq!(before["refusal_code"], NOT_PROVEN);
    let done = run_apply(&f, &run, p, &snap).unwrap();
    assert_eq!(done["status"], "done");
    assert_eq!(done["effect"], effect);
    assert_eq!(recover_order(&f, &run), done);
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT method FROM order_payments WHERE id='separate-payment'"
        ),
        "cash"
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT card_amount_cents FROM driver_earnings WHERE id='earning'"
        ),
        1200
    );
    assert_eq!(scalar::<i64>(&f,
        "SELECT count(*) FROM recovery_action_log WHERE action_id='manual_payment_method_correction'
         AND json_extract(payload_json,'$.support.actor')='support' AND actor_staff_id IS NULL AND actor_staff_name IS NULL"), 1);
    f.executor.finish(&run, done.clone(), f.now).unwrap();
    assert!(!f
        .executor
        .accept(&run, &admission(true), &server_clock(15_000))
        .unwrap());
    assert_eq!(scalar::<i64>(&f,
        "SELECT count(*) FROM recovery_action_log WHERE action_id='manual_payment_method_correction'"), 1);
}

#[test]
fn support_cash_refund_uses_the_drivers_remaining_order_cash() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = paid_fixture();
    open_drawer(&f);
    sql(&f,&format!("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,check_in_time,currency,created_at,updated_at)
        VALUES('driver-shift','driver','{BRANCH}','{TERMINAL}','driver','active','{AT}','EUR','{AT}','{AT}');
        UPDATE orders SET driver_id='driver',staff_shift_id='driver-shift',order_type='delivery' WHERE id='{LOCAL}';
        UPDATE order_payments SET staff_id='driver',staff_shift_id='driver-shift' WHERE id='{PAYMENT}';
        INSERT INTO driver_earnings(id,driver_id,staff_shift_id,order_id,branch_id,payment_method,total_earning,
            cash_collected,cash_collected_cents,cash_to_return,cash_to_return_cents,created_at,updated_at)
        VALUES('earning','driver','driver-shift','{LOCAL}','{BRANCH}','cash',0,12,1200,12,1200,'{AT}','{AT}');"));
    let (run, p, snap) = preview_and_intent(&mut f, &refund_preview(425, "cash"));
    assert_eq!(run_apply(&f, &run, p, &snap).unwrap()["status"], "done");
    assert_eq!(
        scalar::<String>(&f, "SELECT cash_handler FROM payment_adjustments"),
        "driver_shift"
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT cash_to_return_cents FROM driver_earnings"),
        775
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT COALESCE(total_refunds_cents,0) FROM cash_drawer_sessions"
        ),
        0
    );
}

#[test]
fn cash_refund_spends_this_drawer_with_no_staff_actor_and_recovers_from_the_key() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = paid_fixture();
    let drawer_shift = open_drawer(&f);
    sql(
        &f,
        "UPDATE orders SET status='completed' WHERE id='support-order-local'",
    );
    let (run, p, snap) = preview_and_intent(&mut f, &refund_preview(425, "cash"));
    let effect = p.effect();
    assert_eq!(
        effect["money_legs"],
        json!([{"leg_id":format!("refund:{PAYMENT}"),"direction":"refund",
        "payment_ref":PAYMENT,"amount_minor":425,"currency":"EUR","tender_from":"cash"}])
    );
    assert_writes(
        &effect,
        &[
            ("cash_drawer_sessions", 1),
            ("orders", 1),
            ("payment_adjustments", 1),
            ("parity_sync_queue", 1),
            ("recovery_action_log", 1),
        ],
    );
    let before = recover_order(&f, &run);
    assert_eq!(before["status"], "refused");
    assert_eq!(before["refusal_code"], NOT_PROVEN);
    let done = run_apply(&f, &run, p, &snap).unwrap();
    assert_eq!(done["status"], "done");
    assert_eq!(done["effect"], effect);
    assert_eq!(recover_order(&f, &run), done);
    assert_eq!(
        scalar::<Option<String>>(&f, "SELECT staff_id FROM payment_adjustments"),
        None
    );
    assert_eq!(
        scalar::<String>(&f, "SELECT staff_shift_id FROM payment_adjustments"),
        drawer_shift
    );
    assert_eq!(
        scalar::<String>(&f, "SELECT cash_handler FROM payment_adjustments"),
        "cashier_drawer"
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT amount_cents FROM payment_adjustments"),
        425
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT total_refunds_cents FROM cash_drawer_sessions"),
        425
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT status FROM order_payments WHERE id='support-local-payment'"
        ),
        "completed"
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT payment_status FROM orders WHERE id='support-order-local'"
        ),
        "paid"
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT count(*) FROM recovery_action_log WHERE action_id='support.order.refund'
        AND json_extract(payload_json,'$.support.actor')='support' AND actor_staff_id IS NULL"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT count(*) FROM parity_sync_queue WHERE table_name='payment_adjustments'
        AND json_type(data,'$.staffId') IS NULL AND json_extract(data,'$.amount_cents')=425"
        ),
        1
    );
}

#[test]
fn refunded_payment_replay_accepts_an_exact_key_and_refuses_to_apply_a_conflicting_key() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = paid_fixture();
    open_drawer(&f);
    let preview = refund_preview(1200, "cash");
    let (run, p, snap) = preview_and_intent(&mut f, &preview);
    assert_writes(
        &p.effect(),
        &[
            ("cash_drawer_sessions", 1),
            ("orders", 1),
            ("payment_adjustments", 1),
            ("order_payments", 1),
            ("parity_sync_queue", 1),
            ("recovery_action_log", 1),
        ],
    );
    assert_eq!(run_apply(&f, &run, p, &snap).unwrap()["status"], "done");
    let conn = f.db.state.conn.lock().unwrap();
    let repeated = money::refund_replay(&conn, &f.scope, &run, f.now)
        .unwrap()
        .unwrap();
    app_command_result(&repeated);
    assert_eq!(repeated["status"], "done");
    assert_eq!(repeated["effect"]["writes"], json!([]));
    let mut conflict = run.clone();
    conflict.payload["action"]["inputs"]["args"]["amount_minor"] = json!(1199);
    conflict.payload["action"]["inputs"]["money_legs"][0]["amount_minor"] = json!(1199);
    let unknown = money::refund_replay(&conn, &f.scope, &conflict, f.now)
        .unwrap()
        .unwrap();
    app_command_result(&unknown);
    assert_eq!(unknown["status"], "unknown");
    drop(conn);
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM payment_adjustments"),
        1
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT status FROM order_payments WHERE id='support-local-payment'"
        ),
        "refunded"
    );
}

#[test]
fn refund_protects_last_retained_money_and_requires_a_synced_receipt_and_drawer() {
    let _keys = fake_keyring::install_empty();
    let f = paid_fixture();
    let small = refund_preview(91, "cash");
    assert_money_refused(&f, &small, DENIED, Some("refund_drawer_required"));
    open_drawer(&f);
    sql(
        &f,
        "UPDATE cash_drawer_sessions SET terminal_id='other-till'",
    );
    assert_money_refused(&f, &small, DENIED, Some("refund_drawer_required"));
    sql(
        &f,
        &format!("UPDATE cash_drawer_sessions SET terminal_id='{TERMINAL}'"),
    );
    sql(&f, "UPDATE order_payments SET sync_state='pending'");
    assert_money_refused(&f, &small, UNSUPPORTED, None);
    sql(&f, "UPDATE order_payments SET sync_state='applied'");
    let over = refund_preview(1201, "cash");
    assert_money_refused(&f, &over, EFFECT, None);
    let full = refund_preview(1200, "cash");
    for status in ["completed", "delivered"] {
        sql(
            &f,
            &format!("UPDATE orders SET status='{status}' WHERE id='{LOCAL}'"),
        );
        assert_money_refused(&f, &full, DENIED, Some("paid_order"));
        assert!(money_proof(&f, &small).is_ok());
    }
    sql(&f, &format!(
        "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,created_at,updated_at)
              VALUES('other-retained','{LOCAL}','cash',1,100,'{AT}','{AT}');
         INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,created_at,updated_at)
              VALUES('older-return','other-retained','{LOCAL}','refund',0.99,99,'prior return','{AT}','{AT}')"
    ));
    assert!(money_proof(&f, &full).is_ok()); // one cent remains in the other payment
    sql(
        &f,
        "UPDATE payment_adjustments SET amount=1,amount_cents=100 WHERE id='older-return'",
    );
    assert_money_refused(&f, &full, DENIED, Some("paid_order"));
}

#[test]
fn card_legs_require_the_native_none_mark_for_this_scope() {
    let _keys = fake_keyring::install_empty();
    let f = paid_fixture();
    let method = method_preview();
    let refund = refund_preview(301, "card");
    for c in [&method, &refund] {
        assert_money_refused(&f, c, DENIED, Some("payment_plugin")); // unknown
    }
    card_mark(&f, BRANCH, ProviderAdmission::Connected);
    for c in [&method, &refund] {
        assert_money_refused(&f, c, DENIED, Some("payment_plugin"));
    }
    card_mark(&f, "another-branch", ProviderAdmission::NotConnected);
    for c in [&method, &refund] {
        assert_money_refused(&f, c, DENIED, Some("payment_plugin"));
    }
    card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
    assert_writes(
        &money_proof(&f, &refund).unwrap().effect(),
        &[
            ("orders", 1),
            ("payment_adjustments", 1),
            ("parity_sync_queue", 1),
            ("recovery_action_log", 1),
        ],
    );
    assert_writes(
        &money_proof(&f, &method).unwrap().effect(),
        &[
            ("orders", 2),
            ("order_payments", 3),
            ("parity_sync_queue", 1),
            ("recovery_action_log", 1),
        ],
    );
    sql(&f, "UPDATE order_payments SET method='card'");
    let outgoing = command(
        "payment.change_method",
        "preview",
        json!({"order_id":LOCAL,"payment_ref":PAYMENT,"tender_to":"cash"}),
        1,
    );
    assert!(money_proof(&f, &outgoing).is_ok());
    card_mark(&f, BRANCH, ProviderAdmission::Connected);
    assert_money_refused(&f, &outgoing, DENIED, Some("payment_plugin"));
}

#[test]
fn both_money_steps_check_scope_provenance_fiscal_and_owner_refusals_on_each_read() {
    let _keys = fake_keyring::install_empty();
    let f = paid_fixture();
    open_drawer(&f);
    card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
    let mut commands = Vec::new();
    for preview in [method_preview(), refund_preview(400, "cash")] {
        let p = money_proof(&f, &preview).unwrap();
        commands.push(approved_run(&preview, &p));
        commands.push(preview);
    }
    for (table, predicate, set, clear, code, denied) in [
        (
            "orders",
            "id='support-order-local'",
            "plugin='wolt'",
            "plugin=NULL",
            DENIED,
            Some("live_plugin"),
        ),
        (
            "orders",
            "id='support-order-local'",
            "plugin='unknown-plugin'",
            "plugin=NULL",
            DENIED,
            Some("live_plugin"),
        ),
        (
            "orders",
            "id='support-order-local'",
            "external_plugin_order_id='external'",
            "external_plugin_order_id=NULL",
            DENIED,
            Some("live_plugin"),
        ),
        (
            "orders",
            "id='support-order-local'",
            "receipt_number='issued'",
            "receipt_number=NULL",
            DENIED,
            Some("fiscal_document"),
        ),
        (
            "orders",
            "id='support-order-local'",
            r#"ghost_metadata='{"gift_card":{}}'"#,
            "ghost_metadata=NULL",
            UNSUPPORTED,
            None,
        ),
        (
            "orders",
            "id='support-order-local'",
            "status='cancelled'",
            "status='pending'",
            UNSUPPORTED,
            None,
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            "status='voided'",
            "status='completed'",
            UNSUPPORTED,
            None,
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            "status='refunded'",
            "status='completed'",
            UNSUPPORTED,
            None,
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            "status='duplicate_review'",
            "status='completed'",
            UNSUPPORTED,
            None,
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            "transaction_ref='bank-1'",
            "transaction_ref=NULL",
            DENIED,
            Some("payment_plugin"),
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            "terminal_device_id='terminal-reader'",
            "terminal_device_id=NULL",
            DENIED,
            Some("payment_plugin"),
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            r#"metadata='{"provider":"worldline"}'"#,
            "metadata=NULL",
            DENIED,
            Some("payment_plugin"),
        ),
        (
            "order_payments",
            "id='support-local-payment'",
            "transaction_ref='woocommerce:123:payment'",
            "transaction_ref=NULL",
            DENIED,
            Some("payment_plugin"),
        ),
    ] {
        sql(&f, &format!("UPDATE {table} SET {set} WHERE {predicate}"));
        for c in &commands {
            assert_money_refused(&f, c, code, denied);
        }
        sql(&f, &format!("UPDATE {table} SET {clear} WHERE {predicate}"));
    }
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(&conn, "system", "last_z_report_timestamp", AT).unwrap();
    }
    for c in &commands {
        assert_money_refused(&f, c, DENIED, Some("z"));
    }
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_key='last_z_report_timestamp'",
    );
    sql(
        &f,
        &format!(
            "INSERT INTO edit_settlement_attempts_v1(organization_id,branch_id,terminal_id,
        client_event_id,order_id,request_json,state,created_at)
        VALUES('{ORG}','{BRANCH}','{TERMINAL}','held-money','{LOCAL}','{{}}','prepared','{AT}')"
        ),
    );
    for c in &commands {
        assert_money_refused(&f, c, NOT_PROVEN, None);
    }
    sql(
        &f,
        "DELETE FROM edit_settlement_attempts_v1 WHERE client_event_id='held-money'",
    );
    sql(&f, &format!("CREATE TABLE IF NOT EXISTS checkout_drafts_v1(organization_id TEXT,branch_id TEXT,
        terminal_id TEXT,generation INTEGER,draft_json TEXT,updated_at TEXT);
        INSERT INTO checkout_drafts_v1(organization_id,branch_id,terminal_id,generation,draft_json,updated_at)
        VALUES('{ORG}','{BRANCH}','{TERMINAL}',1,'{{\"phase\":\"checkout_pending\"}}','{AT}')"));
    for c in &commands {
        assert_money_refused(&f, c, BUSY, None);
    }
    sql(&f, "DELETE FROM checkout_drafts_v1");
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(&conn, "fiscal_admission_owed", LOCAL, "{}").unwrap();
    }
    for c in &commands {
        assert_money_refused(&f, c, DENIED, Some("fiscal_document"));
    }
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_category='fiscal_admission_owed'",
    );
    sql(&f, &format!("INSERT INTO driver_earnings(id,driver_id,order_id,branch_id,payment_method,total_earning,
             settled,is_transferred,created_at,updated_at)
        VALUES('frozen-earning','driver','{LOCAL}','{BRANCH}','cash',0,1,0,'{AT}','{AT}')"));
    for c in &commands[..2] {
        assert_money_refused(&f, c, UNSUPPORTED, None);
    }
    assert!(money_proof(&f, &refund_preview(400, "cash")).is_ok());
    sql(&f, "DELETE FROM driver_earnings");
    sql(&f, &format!("INSERT INTO ecr_devices(id,name,device_type,connection_type)
           VALUES('provider-device','Provider terminal','payment_terminal','network');
         INSERT INTO ecr_transactions(id,device_id,order_id,transaction_type,amount,status,started_at)
           VALUES('provider-sale','provider-device','{REMOTE}','sale',1200,'approved','{AT}');"));
    for c in &commands {
        assert_money_refused(&f, c, DENIED, Some("payment_plugin"));
    }
    sql(&f, "DELETE FROM ecr_transactions");
    sql(&f, &format!("INSERT INTO ecr_transactions(id,device_id,order_id,transaction_type,amount,status,started_at)
           VALUES('pending-fiscal','provider-device','{LOCAL}','fiscal_receipt',1200,'processing','{AT}');"));
    for c in &commands {
        assert_money_refused(&f, c, DENIED, Some("fiscal_document"));
    }
    sql(&f, "DELETE FROM ecr_transactions");
    sql(&f, "UPDATE order_payments SET method='twint'");
    for c in &commands {
        assert_money_refused(&f, c, DENIED, Some("payment_plugin"));
    }
    sql(&f, "UPDATE order_payments SET method='gift_card'");
    for c in &commands {
        assert_money_refused(&f, c, UNSUPPORTED, None);
    }
    sql(&f, "UPDATE order_payments SET method='cash'");
    sql(
        &f,
        &format!(
            "CREATE TABLE IF NOT EXISTS table_order_history_v1(organization_id TEXT,branch_id TEXT,
            owner_terminal_id TEXT,order_id TEXT);
        INSERT INTO table_order_history_v1(organization_id,branch_id,owner_terminal_id,order_id)
            VALUES('{ORG}','{BRANCH}','{TERMINAL}','{REMOTE}');"
        ),
    );
    for c in &commands {
        if input(c)["operation"] == "payment.change_method" {
            assert_money_refused(&f, c, DENIED, Some("approver_session"));
        } else {
            assert!(money_proof(&f, c).unwrap().owner_tables().is_some());
        }
    }
    sql(&f, "DELETE FROM table_order_history_v1");

    sql(
        &f,
        "UPDATE orders SET organization_id='foreign' WHERE id='support-order-local'",
    );
    for c in &commands {
        assert_money_refused(&f, c, NOT_PROVEN, None);
    }
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM payment_adjustments"),
        0
    );
}

#[test]
fn money_steps_refuse_ambiguous_payment_references() {
    let _keys = fake_keyring::install_empty();
    let f = paid_fixture();
    sql(
        &f,
        &format!(
            "INSERT INTO order_payments(id,order_id,method,amount,created_at,updated_at)
        VALUES('{SERVER_PAYMENT}','{LOCAL}','cash',1,'{AT}','{AT}')"
        ),
    );
    for (operation, args) in [
        ("payment.change_method", json!({"tender_to":"card"})),
        ("order.refund", json!({"tender":"cash","amount_minor":400})),
    ] {
        let mut args = args;
        args["order_id"] = json!(REMOTE);
        args["payment_ref"] = json!(SERVER_PAYMENT);
        assert_money_refused(
            &f,
            &command(operation, "preview", args, 1),
            NOT_PROVEN,
            None,
        );
    }
}

/// What the till's own sync and the next sales change in the ten minutes a preview is valid.
const STAMPS: &str = "UPDATE orders SET updated_at='2026-12-05T12:01:00Z',sync_status='synced';
    UPDATE order_payments SET updated_at='2026-12-05T12:01:00Z',sync_retry_count=1;
    UPDATE driver_earnings SET updated_at='2026-12-05T12:01:00Z';
    UPDATE cash_drawer_sessions SET updated_at='2026-12-05T12:01:00Z',
      total_cash_sales=COALESCE(total_cash_sales,0)+5,total_cash_sales_cents=COALESCE(total_cash_sales_cents,0)+500,
      total_refunds=COALESCE(total_refunds,0)+1,total_refunds_cents=COALESCE(total_refunds_cents,0)+100";

#[test]
fn approved_money_still_runs_after_the_sync_stamped_its_rows_and_the_till_kept_selling() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    for preview in [method_preview(), refund_preview(400, "cash")] {
        let mut f = paid_fixture();
        open_drawer(&f);
        card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
        let (run, p, snap) = preview_and_intent(&mut f, &preview);
        sql(&f, STAMPS);
        assert_eq!(run_apply(&f, &run, p, &snap).unwrap()["status"], "done");
    }
    for table in [false, true] {
        let mut f = paid_fixture();
        open_drawer(&f);
        if table {
            sql(&f, "UPDATE orders SET table_id='table-1',table_session_id='session-1',status='completed'");
            let preview = refund_preview(500, "cash");
            let proof = rehearse_money::<money::MoneyProof>(&f, &preview).unwrap();
            let run = bind_owner_run(&mut f, &preview, &proof);
            let snap = run_intent(&mut f, &run, &proof);
            sql(&f, STAMPS);
            assert_eq!(run_apply(&f, &run, proof, &snap).unwrap()["status"], "done");
        } else {
            let preview = paid_cancel_command("cash");
            let proof = rehearse_money::<paid_cancel::PaidCancelProof>(&f, &preview).unwrap();
            let run = bind_owner_run(&mut f, &preview, &proof);
            let snap = run_intent(&mut f, &run, &proof);
            sql(&f, STAMPS);
            assert_eq!(run_apply(&f, &run, proof, &snap).unwrap()["status"], "done");
        }
    }
}

#[test]
fn money_run_refuses_changed_legs_or_write_counts_after_preview() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    for preview in [method_preview(), refund_preview(400, "cash")] {
        let mut f = paid_fixture();
        open_drawer(&f);
        card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
        let (run, p, snap) = preview_and_intent(&mut f, &preview);
        let mut changed = run.clone();
        changed.payload["action"]["inputs"]["money_legs"][0]["amount_minor"] = json!(33);
        assert_eq!(
            preview_matches(&f.executor.db.conn, &changed, &p),
            Err(EFFECT.into())
        );
        let min_rows = expected_writes(&p.effect()).unwrap().1;
        let mut capped = preview.clone();
        capped.payload["rows_cap"] = json!(min_rows - 1);
        assert_money_refused(&f, &capped, EFFECT, None);
        capped.payload["rows_cap"] = json!(min_rows);
        assert!(money_proof(&f, &capped).is_ok());
        sql(&f, "CREATE TABLE money_unplanned_write (x TEXT);
            CREATE TRIGGER money_unplanned_row AFTER UPDATE OF payment_status ON orders
            WHEN NEW.id='support-order-local' BEGIN INSERT INTO money_unplanned_write VALUES(NEW.id); END;");
        assert_eq!(run_apply(&f, &run, p, &snap), Err(EFFECT.into()));
        assert_eq!(
            scalar::<i64>(&f, "SELECT count(*) FROM money_unplanned_write"),
            0
        );
        assert_eq!(
            scalar::<i64>(&f, "SELECT count(*) FROM payment_adjustments"),
            0
        );
        assert_eq!(
            scalar::<i64>(&f, "SELECT count(*) FROM recovery_action_log"),
            0
        );
    }
}

#[test]
fn staff_preemption_after_both_money_owners_rolls_back_and_reports_staff_busy() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    for preview in [method_preview(), refund_preview(400, "cash")] {
        let mut f = paid_fixture();
        open_drawer(&f);
        card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
        let (run, p, snap) = preview_and_intent(&mut f, &preview);
        let gate = critical_op::global();
        let writer = gate.try_begin_support(true, None).unwrap();
        let checks = std::cell::Cell::new(0);
        let error = apply(
            &f.executor.db.conn,
            &f.db.state.db_path,
            &run,
            &f.scope,
            p,
            &writer,
            &snap,
            &|| {
                checks.set(checks.get() + 1);
                if checks.get() == 3 {
                    drop(gate.begin_critical(critical_op::CriticalKind::Checkout));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(checks.get(), 3);
        let refused = result_for_error(&run, &error, f.now).unwrap();
        app_command_result(&refused);
        assert_eq!(refused["status"], "refused");
        assert_eq!(refused["refusal_code"], BUSY);
        assert_eq!(recover_order(&f, &run)["status"], "refused");
        assert_eq!(
            scalar::<i64>(&f, "SELECT count(*) FROM payment_adjustments"),
            0
        );
        assert_eq!(
            scalar::<i64>(&f, "SELECT count(*) FROM recovery_action_log"),
            0
        );
        assert_eq!(
            scalar::<String>(
                &f,
                "SELECT method FROM order_payments WHERE id='support-local-payment'"
            ),
            "cash"
        );
    }
}

#[tokio::test]
async fn support_fiscal_refresh_is_skipped_when_fresh_and_runs_once_when_stale_or_active() {
    const CHECK_BRANCH: &str = "support-fiscal-refresh";
    use active_cache::{pin_fresh_for_test as pin, FRESHNESS_TTL};
    let calls = std::cell::Cell::new(0);
    pin(CHECK_BRANCH, Some((false, Duration::ZERO)));
    check_fiscal_refresh(CHECK_BRANCH, async {
        calls.set(calls.get() + 1);
        false
    })
    .await
    .unwrap();
    assert_eq!(calls.get(), 0);
    pin(CHECK_BRANCH, Some((false, FRESHNESS_TTL)));
    check_fiscal_refresh(CHECK_BRANCH, async {
        calls.set(calls.get() + 1);
        pin(CHECK_BRANCH, Some((false, Duration::ZERO)));
        true
    })
    .await
    .unwrap();
    assert_eq!(calls.get(), 1);
    for (answer, refresh_succeeds) in [
        (Some((true, Duration::ZERO)), true), // confirms active
        (None, false),                        // failed / unknown
        (None, true),                         // refresh recorded another branch
    ] {
        pin(CHECK_BRANCH, answer);
        assert_eq!(
            check_fiscal_refresh(CHECK_BRANCH, async {
                calls.set(calls.get() + 1);
                refresh_succeeds
            })
            .await,
            Err(orders::FISCAL.into())
        );
    }
    assert_eq!(calls.get(), 4);
}

#[test]
fn fiscal_inactive_admits_production_cancel_and_money_steps_but_active_or_unknown_refuses() {
    let _keys = fake_keyring::install_empty();
    let unpaid = fixture();
    sql(
        &unpaid,
        "UPDATE orders SET integration_environment='production' WHERE id='support-order-local'",
    );
    let paid = paid_fixture();
    open_drawer(&paid);
    card_mark(&paid, BRANCH, ProviderAdmission::NotConnected);
    for mode in ["preview", "run"] {
        assert!(proof(&unpaid, &cancel_command(mode, 1)).is_ok());
    }
    for answer in [Some((true, Duration::ZERO)), None] {
        active_cache::pin_fresh_for_test(BRANCH, answer);
        for mode in ["preview", "run"] {
            assert_refused(
                &unpaid,
                &cancel_command(mode, 1),
                DENIED,
                Some("fiscal_document"),
            );
            for preview in [method_preview(), refund_preview(400, "cash")] {
                let mut c = preview;
                c.payload["action"]["inputs"]["mode"] = json!(mode);
                assert_money_refused(&paid, &c, DENIED, Some("fiscal_document"));
            }
        }
    }
}

#[test]
fn w6_card_return_cannot_promise_a_write_to_an_inactive_courier() {
    let _keys = fake_keyring::install_empty();
    let f = paid_fixture();
    card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
    attach_driver(&f);
    sql(&f, "UPDATE order_payments SET method='card';
        UPDATE driver_earnings SET payment_method='card', cash_collected=0, cash_collected_cents=0,
            cash_to_return=0, cash_to_return_cents=0, card_amount=12, card_amount_cents=1200;
        UPDATE staff_shifts SET status='closed',check_out_time=check_in_time WHERE id='driver-shift'");
    assert_money_refused(&f, &refund_preview(500, "card"), UNSUPPORTED, None);
    sql(&f, "UPDATE driver_earnings SET staff_shift_id=NULL");
    assert_money_refused(&f, &refund_preview(500, "card"), UNSUPPORTED, None);
    assert_eq!(
        scalar::<i64>(&f, "SELECT card_amount_cents FROM driver_earnings"),
        1200
    );
}

#[test]
fn card_refund_reduces_card_courier_money_without_using_a_drawer() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = paid_fixture();
    card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
    attach_driver(&f);
    sql(
        &f,
        "UPDATE order_payments SET method='card';
         UPDATE driver_earnings SET payment_method='card',cash_collected=0,cash_collected_cents=0,
            cash_to_return=0,cash_to_return_cents=0,card_amount=12,card_amount_cents=1200",
    );
    let (run, p, snap) = preview_and_intent(&mut f, &refund_preview(500, "card"));
    assert_writes(
        &p.effect(),
        &[
            ("driver_earnings", 1),
            ("orders", 1),
            ("payment_adjustments", 1),
            ("parity_sync_queue", 1),
            ("recovery_action_log", 1),
        ],
    );
    assert_eq!(run_apply(&f, &run, p, &snap).unwrap()["status"], "done");
    assert_eq!(
        scalar::<i64>(&f, "SELECT card_amount_cents FROM driver_earnings"),
        700
    );
    assert_eq!(
        scalar::<Option<String>>(&f, "SELECT cash_handler FROM payment_adjustments"),
        None
    );
    assert_eq!(
        scalar::<Option<String>>(&f, "SELECT staff_shift_id FROM payment_adjustments"),
        None
    );
}

#[test]
fn startup_reports_money_intents_on_both_sides_of_commit() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    for commit in [false, true] {
        for preview in [method_preview(), refund_preview(400, "cash")] {
            let mut f = paid_fixture();
            open_drawer(&f);
            card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
            let (run, p, snap) = preview_and_intent(&mut f, &preview);
            if commit {
                run_apply(&f, &run, p, &snap).unwrap();
            }
            f.executor.recover(f.now).unwrap();
            let output = f
                .executor
                .pending_results(f.now)
                .unwrap()
                .into_iter()
                .find(|row| row["command_id"] == run.command_id)
                .unwrap();
            let data = &output["data"];
            app_command_result(data);
            if commit {
                assert_eq!(data["status"], "done");
            } else {
                assert_eq!(data["status"], "refused");
                assert_eq!(data["refusal_code"], NOT_PROVEN);
            }
            assert_eq!(
                scalar::<i64>(&f, "SELECT count(*) FROM recovery_action_log"),
                if commit { 1 } else { 0 }
            );
        }
    }
}

fn paid_cancel_command(tender: &str) -> Command {
    command(
        "order.cancel",
        "preview",
        json!({"order_id":LOCAL,"tender":tender}),
        1,
    )
}

fn business_bytes(f: &Fixture) -> (Vec<u8>, Vec<u8>) {
    let path = &f.db.state.db_path;
    (
        std::fs::read(path).unwrap(),
        std::fs::read(format!("{}-wal", path.display())).unwrap_or_default(),
    )
}

/// What the server answers for a store without a connected payment plugin,
/// unless the till's own mark already names one.
fn server_evidence(f: &Fixture, receipts: CanonicalReceipts) -> ReturnEvidence {
    let scope = paid_cancel::opening_scope(&f.scope);
    let admission = if device_admission::manual_card_mark(&scope) == Some(false) {
        ProviderAdmission::Connected
    } else {
        ProviderAdmission::NotConnected
    };
    ReturnEvidence {
        scope: Some(scope),
        admission,
        receipts,
    }
}

fn rehearse_money<P: MutationProof>(f: &Fixture, c: &Command) -> Result<P, String> {
    rehearse_with(f, c, &server_evidence(f, CanonicalReceipts::NotChecked))
}

fn rehearse_with<P: MutationProof>(
    f: &Fixture,
    c: &Command,
    evidence: &ReturnEvidence,
) -> Result<P, String> {
    let reader = critical_op::global().try_begin_support(false, None)?;
    owner::rehearse(
        &f.db.state.db_path,
        &reader,
        Instant::now() + Duration::from_secs(20),
        |scratch| {
            let mut proof = P::read_owner(scratch.connection(), &f.scope, c, Some(evidence))?;
            let (_, writes) =
                owner::observe_writes(scratch.observer(), proof.owner_tables().unwrap(), || {
                    proof.rehearse(scratch, &f.scope, c)
                })?;
            proof.set_owner_writes(writes);
            Ok(proof)
        },
    )
}

fn bind_owner_run<P: MutationProof>(f: &mut Fixture, preview: &Command, proof: &P) -> Command {
    let mut c = command(
        input(preview)["operation"].as_str().unwrap(),
        "run",
        input(preview)["args"].clone(),
        2,
    );
    c.payload["action"]["inputs"]["money_legs"] = proof.effect()["money_legs"].clone();
    c.payload_sha256 = confirmed_hash::hash(&c.payload);
    assert_eq!(validate(&c, None), Ok(()));
    finish_preview(f, preview, proof, proof.effect());
    preview_matches(&f.executor.db.conn, &c, proof).unwrap();
    c
}

#[test]
fn paid_cancel_rehearses_cash_bank_split_completed_delivered_and_prior_refunds() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    for (method, tender, status, split, partial, count, amount) in [
        ("cash", "cash", "pending", false, false, 8, 1200),
        ("card", "cash", "completed", false, false, 8, 1200),
        ("card", "card", "delivered", false, false, 7, 1200),
        ("card", "cash", "completed", true, false, 13, 500),
        ("cash", "cash", "pending", false, true, 8, 1000),
    ] {
        let mut f = paid_fixture();
        open_drawer(&f);
        card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
        sql(
            &f,
            &format!(
                "UPDATE orders SET status='{status}'; UPDATE order_payments SET method='{method}'"
            ),
        );
        if split {
            sql(&f, &format!("UPDATE order_payments SET amount=5,amount_cents=500;
                INSERT INTO order_payments(id,order_id,remote_payment_id,method,amount,amount_cents,currency,
                    status,payment_origin,sync_state,sync_status,created_at,updated_at)
                 VALUES('split-cash','{LOCAL}','10000000-0000-4000-8000-000000000018','cash',7,700,'EUR',
                    'completed','manual','applied','synced','{AT}','{AT}')"));
        }
        if partial {
            sql(&f, &format!("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,
               amount_cents,reason,refund_method,cash_handler,created_at,updated_at)
               VALUES('earlier','{PAYMENT}','{LOCAL}','refund',2,200,'earlier','cash','cashier_drawer','{AT}','{AT}')"));
        }
        let before = business_bytes(&f);
        let preview = paid_cancel_command(tender);
        let proof = rehearse_money::<paid_cancel::PaidCancelProof>(&f, &preview).unwrap();
        assert_eq!(business_bytes(&f), before);
        assert_eq!(
            expected_writes(&proof.effect()).unwrap().1,
            count,
            "{}",
            proof.effect()
        );
        let legs = proof.effect()["money_legs"].as_array().unwrap().clone();
        assert!(legs
            .iter()
            .any(|leg| leg["payment_ref"] == PAYMENT && leg["amount_minor"] == amount));
        let run = bind_owner_run(&mut f, &preview, &proof);
        let snap = run_intent(&mut f, &run, &proof);
        assert_eq!(recover_order(&f, &run)["status"], "refused");
        let result = run_apply(&f, &run, proof, &snap).unwrap();
        assert_eq!(result["status"], "done");
        assert_eq!(recover_order(&f, &run), result);
        let conn = f.db.state.conn.lock().unwrap();
        let replay = paid_cancel::replay(&conn, &f.scope, &run, f.now)
            .unwrap()
            .unwrap();
        assert_eq!(replay["status"], "done");
        assert_eq!(
            replay["effect"]["money_legs"],
            result["effect"]["money_legs"]
        );
        let audit: (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT json_extract(payload_json,'$.actor'),actor_staff_id,actor_staff_name
             FROM recovery_action_log WHERE action_id=?1",
                [crate::manual_order_cancellation::ACTION],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(audit, (support_actor(&run), None, None));
        assert_eq!(conn.query_row("SELECT count(*) FROM payment_adjustments WHERE idempotency_key LIKE 'manual-cancel:support:%' AND staff_id IS NULL", [], |r| r.get::<_,i64>(0)).unwrap(), 1 + i64::from(split));
    }
}

fn attach_driver(f: &Fixture) {
    sql(f, &format!("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,check_in_time,currency,created_at,updated_at)
           VALUES('driver-shift','driver','{BRANCH}','{TERMINAL}','driver','active','{AT}','EUR','{AT}','{AT}');
        UPDATE orders SET order_type='delivery',driver_id='driver',staff_shift_id='driver-shift';
        UPDATE order_payments SET staff_id='driver',staff_shift_id='driver-shift';
        INSERT INTO driver_earnings(id,driver_id,staff_shift_id,order_id,branch_id,delivery_fee,tip_amount,total_earning,
           payment_method,cash_collected,cash_collected_cents,cash_to_return,cash_to_return_cents,card_amount,
           card_amount_cents,settled,is_transferred,currency,created_at,updated_at)
        VALUES('earning','driver','driver-shift','{LOCAL}','{BRANCH}',0,0,0,'cash',12,1200,12,1200,0,0,0,0,'EUR','{AT}','{AT}')"));
}

#[test]
fn paid_cancel_returns_driver_cash_to_the_drawer_with_real_custody_and_null_staff_actor() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = paid_fixture();
    let cashier = open_drawer(&f);
    attach_driver(&f);
    let preview = paid_cancel_command("cash");
    let proof = rehearse_money::<paid_cancel::PaidCancelProof>(&f, &preview).unwrap();
    assert_eq!(
        proof.effect()["money_legs"][1],
        json!({"leg_id":format!("move:{PAYMENT}"),
        "direction":"move","payment_ref":PAYMENT,"amount_minor":1200,"currency":"EUR",
        "tender_from":"staff_cash","tender_to":"cash"})
    );
    assert_eq!(
        expected_writes(&proof.effect()).unwrap().1,
        14,
        "{}",
        proof.effect()
    );
    let run = bind_owner_run(&mut f, &preview, &proof);
    let snap = run_intent(&mut f, &run, &proof);
    assert_eq!(run_apply(&f, &run, proof, &snap).unwrap()["status"], "done");
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT receiving_cashier_shift_id FROM staff_order_cash_returns"
        ),
        cashier
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT source_staff_shift_id FROM staff_order_cash_returns"
        ),
        "driver-shift"
    );
    assert_eq!(
        scalar::<String>(&f, "SELECT actor_staff_id FROM staff_order_cash_returns"),
        support_actor(&run)
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT driver_cash_returned_cents FROM cash_drawer_sessions"
        ),
        1200
    );
}

#[test]
fn paid_cancel_refusals_leave_business_bytes_identical() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    for (sql_change, tender, expected) in [
        (
            "UPDATE order_payments SET metadata='{\"provider\":\"stripe\"}'",
            "cash",
            "APP_COMMAND_DENIED: payment_plugin",
        ),
        (
            "UPDATE order_payments SET method='gift_card'",
            "cash",
            UNSUPPORTED,
        ),
        (
            "UPDATE order_payments SET method='other',idempotency_key='platform-settle-1'",
            "cash",
            "APP_COMMAND_DENIED: payment_plugin",
        ),
        ("DELETE FROM order_payments", "cash", UNSUPPORTED),
        (
            "UPDATE order_payments SET sync_status='pending'",
            "cash",
            NOT_PROVEN,
        ),
        (
            "UPDATE order_payments SET payment_origin='sync_reconstructed'",
            "cash",
            NOT_PROVEN,
        ),
        (
            "UPDATE order_payments SET currency='CHF'",
            "cash",
            UNSUPPORTED,
        ),
        ("DELETE FROM cash_drawer_sessions", "cash", UNSUPPORTED),
        (
            "UPDATE orders SET table_id='table-1'",
            "cash",
            "APP_COMMAND_DENIED: approver_session",
        ),
        (
            "UPDATE orders SET plugin='wolt'",
            "cash",
            "APP_COMMAND_DENIED: live_plugin",
        ),
        (
            "UPDATE orders SET receipt_number='fiscal-document'",
            "cash",
            orders::FISCAL,
        ),
        (
            "UPDATE orders SET payment_status='unpaid'; DELETE FROM order_payments",
            "cash",
            EFFECT,
        ),
    ] {
        let f = paid_fixture();
        open_drawer(&f);
        sql(&f, sql_change);
        let before = business_bytes(&f);
        let c = paid_cancel_command(tender);
        assert_eq!(
            rehearse_money::<paid_cancel::PaidCancelProof>(&f, &c)
                .err()
                .as_deref(),
            Some(expected),
            "{sql_change}"
        );
        assert_eq!(business_bytes(&f), before);
    }
    for (setup, expected) in [
        ("provider", "APP_COMMAND_DENIED: payment_plugin"),
        ("z", "APP_COMMAND_DENIED: z"),
        ("checkout", BUSY),
        ("held", NOT_PROVEN),
        ("fiscal", orders::FISCAL),
    ] {
        let f = paid_fixture();
        open_drawer(&f);
        match setup {
            "provider" => card_mark(&f, BRANCH, ProviderAdmission::Connected),
            "z" => {
                let conn = f.db.state.conn.lock().unwrap();
                crate::db::set_setting(&conn, "system", "last_z_report_timestamp", AT).unwrap();
            }
            "checkout" => sql(&f, &format!("CREATE TABLE IF NOT EXISTS checkout_drafts_v1(
                organization_id TEXT,branch_id TEXT,terminal_id TEXT,generation INTEGER,draft_json TEXT,updated_at TEXT);
                INSERT INTO checkout_drafts_v1 VALUES('{ORG}','{BRANCH}','{TERMINAL}',1,'{{\"phase\":\"checkout_pending\"}}','{AT}');")),
            "held" => sql(&f, &format!("INSERT INTO edit_settlement_attempts_v1(organization_id,branch_id,terminal_id,
                client_event_id,order_id,request_json,state,created_at)
                VALUES('{ORG}','{BRANCH}','{TERMINAL}','hold-order','{LOCAL}','{{}}','prepared','{AT}')")),
            "fiscal" => active_cache::pin_fresh_for_test(BRANCH, Some((true, Duration::ZERO))),
            _ => unreachable!(),
        }
        let before = business_bytes(&f);
        let refused =
            rehearse_money::<paid_cancel::PaidCancelProof>(&f, &paid_cancel_command("cash"));
        assert_eq!(refused.err().as_deref(), Some(expected), "{setup}");
        assert_eq!(business_bytes(&f), before);
        card_mark(&f, BRANCH, ProviderAdmission::NotConnected);
    }
    let f = paid_fixture();
    open_drawer(&f);
    attach_driver(&f);
    sql(&f, "UPDATE order_payments SET staff_shift_id=NULL");
    let before = business_bytes(&f);
    assert_eq!(
        rehearse_money::<paid_cancel::PaidCancelProof>(&f, &paid_cancel_command("cash"))
            .err()
            .as_deref(),
        Some(UNSUPPORTED)
    );
    assert_eq!(business_bytes(&f), before);
}

#[test]
fn a_receipt_taken_on_another_till_is_cancelled_on_the_servers_proof_only() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = paid_fixture();
    open_drawer(&f);
    sql(
        &f,
        "UPDATE order_payments SET payment_origin='sync_reconstructed'",
    );
    let preview = paid_cancel_command("cash");
    let before = business_bytes(&f);
    for (receipts, expected) in [
        (CanonicalReceipts::Unavailable, NOT_PROVEN),
        (
            CanonicalReceipts::Verified(Default::default()),
            "APP_COMMAND_DENIED: payment_plugin",
        ),
    ] {
        let refused = rehearse_with::<paid_cancel::PaidCancelProof>(
            &f,
            &preview,
            &server_evidence(&f, receipts),
        );
        assert_eq!(refused.err().as_deref(), Some(expected));
    }
    let verified = CanonicalReceipts::Verified([PAYMENT.to_owned()].into());
    let proof =
        rehearse_with::<paid_cancel::PaidCancelProof>(&f, &preview, &server_evidence(&f, verified))
            .unwrap();
    assert_eq!(business_bytes(&f), before);
    assert_eq!(proof.effect()["money_legs"][0]["amount_minor"], 1200);
    let run = bind_owner_run(&mut f, &preview, &proof);
    let snap = run_intent(&mut f, &run, &proof);
    assert_eq!(run_apply(&f, &run, proof, &snap).unwrap()["status"], "done");
    assert_eq!(
        scalar::<String>(&f, "SELECT status FROM orders"),
        "cancelled"
    );
}

#[test]
fn paid_cancel_rolls_back_changed_ledger_counts_legs_and_staff_preemption() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    for change in ["ledger", "counts", "legs", "staff"] {
        let mut f = paid_fixture();
        open_drawer(&f);
        let preview = paid_cancel_command("cash");
        let proof = rehearse_money::<paid_cancel::PaidCancelProof>(&f, &preview).unwrap();
        let mut run = bind_owner_run(&mut f, &preview, &proof);
        if change == "legs" {
            run.payload["action"]["inputs"]["money_legs"][0]["amount_minor"] = json!(1199);
            assert_eq!(
                preview_matches(&f.executor.db.conn, &run, &proof).unwrap_err(),
                EFFECT
            );
            continue;
        }
        let snap = run_intent(&mut f, &run, &proof);
        if change == "ledger" {
            sql(
                &f,
                "UPDATE order_payments SET remote_payment_id='changed-evidence'",
            );
        } else if change == "counts" {
            sql(
                &f,
                "CREATE TRIGGER test_extra_update AFTER INSERT ON payment_adjustments BEGIN
                 UPDATE orders SET total_amount=total_amount WHERE id=NEW.order_id; END;",
            );
        } else {
            BEFORE_EFFECT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(|| {
                    drop(critical_op::global().begin_critical(critical_op::CriticalKind::Checkout));
                }))
            });
        }
        let before = business_bytes(&f);
        assert_eq!(
            run_apply(&f, &run, proof, &snap).unwrap_err(),
            if change == "staff" { BUSY } else { EFFECT }
        );
        assert_eq!(business_bytes(&f), before);
    }
}

#[test]
fn table_refund_uses_owner_and_preserves_session_and_seat_while_conflicts_refuse() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = paid_fixture();
    open_drawer(&f);
    sql(
        &f,
        "UPDATE orders SET table_id='table-1',table_session_id='session-1',status='completed';
             UPDATE order_payments SET table_session_id='session-1',seat_number=2",
    );
    assert_money_refused(
        &f,
        &refund_preview(1200, "cash"),
        DENIED,
        Some("paid_order"),
    );
    let preview = refund_preview(500, "cash");
    sql(&f, &format!("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,status)
        VALUES('table-conflict','orders','{LOCAL}','UPDATE','{{}}','{ORG}','{AT}','conflict')"));
    let before = business_bytes(&f);
    assert_money_refused(&f, &preview, DENIED, Some("approver_session"));
    assert_eq!(business_bytes(&f), before);
    sql(
        &f,
        "DELETE FROM parity_sync_queue WHERE id='table-conflict'",
    );
    let proof = rehearse_money::<money::MoneyProof>(&f, &preview).unwrap();
    assert_eq!(expected_writes(&proof.effect()).unwrap().1, 5);
    let run = bind_owner_run(&mut f, &preview, &proof);
    let snap = run_intent(&mut f, &run, &proof);
    assert_eq!(run_apply(&f, &run, proof, &snap).unwrap()["status"], "done");
    assert_eq!(
        scalar::<String>(&f, "SELECT table_session_id FROM orders"),
        "session-1"
    );
    assert_eq!(
        scalar::<String>(&f, "SELECT table_session_id FROM order_payments"),
        "session-1"
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT seat_number FROM order_payments"),
        2
    );
}

#[test]
fn owner_rehearsal_outlives_sql_budget_and_is_preempted_and_deleted() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = paid_fixture();
    let gate = critical_op::global();
    let reader = gate.try_begin_support(false, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let live = &f.db.state.db_path;
    assert_eq!(
        owner::rehearse(live, &reader, deadline, |scratch| {
            std::thread::sleep(Duration::from_millis(130));
            scratch
                .connection()
                .execute("UPDATE orders SET status='completed' WHERE id=?1", [LOCAL])
                .map_err(guards::error)
        })
        .unwrap(),
        1
    );
    assert_eq!(
        owner::rehearse(live, &reader, deadline, |scratch| {
            scratch
                .connection()
                .execute("UPDATE orders SET status='completed' WHERE id=?1", [LOCAL])
                .map_err(guards::error)?;
            drop(gate.begin_critical(critical_op::CriticalKind::Checkout));
            scratch
                .connection()
                .query_row(
                    "WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL
          SELECT x+1 FROM seq WHERE x<1000000) SELECT sum(x) FROM seq",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(guards::error)
        })
        .unwrap_err(),
        BUSY
    );
    assert_eq!(
        scalar::<String>(&f, &format!("SELECT status FROM orders WHERE id='{LOCAL}'")),
        "pending"
    );
    assert_eq!(
        std::fs::read_dir(live.parent().unwrap().join("support-replicas"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn owner_observer_counts_implicit_replace_deletes_and_denies_another_table() {
    let mut conn = Connection::open_in_memory().unwrap();
    let observer = owner::WriteObserver::install(&mut conn).unwrap();
    let conn = observer.connection();
    conn.execute_batch(
        "CREATE TABLE allowed(id PRIMARY KEY); CREATE TABLE unrelated(id PRIMARY KEY);
        INSERT INTO allowed VALUES(1); BEGIN",
    )
    .unwrap();
    let (_, counts) = owner::observe_writes(&observer, &["allowed"], || {
        conn.execute("INSERT OR REPLACE INTO allowed VALUES (1)", [])
            .map_err(guards::error)
    })
    .unwrap();
    assert_eq!(counts, json!([{"table":"allowed","count":2}]));
    conn.execute_batch("ROLLBACK; BEGIN").unwrap();
    assert_eq!(
        owner::observe_writes(&observer, &["allowed"], || {
            let _ = conn.execute("INSERT INTO unrelated VALUES(1)", []);
            Ok(())
        })
        .unwrap_err(),
        EFFECT
    );
}

#[test]
fn cancel_legs_admit_only_refunds_and_exact_staff_cash_handbacks() {
    let args = json!({"order_id":LOCAL,"tender":"cash"});
    let refund = json!({"leg_id":format!("refund:{PAYMENT}"),"direction":"refund","payment_ref":PAYMENT,
        "amount_minor":1,"currency":"EUR","tender_from":"cash"});
    let handback = json!({"leg_id":format!("move:{PAYMENT}"),"direction":"move","payment_ref":PAYMENT,
        "amount_minor":1,"currency":"EUR","tender_from":"staff_cash","tender_to":"cash"});
    assert!(money_legs_fit(
        "order.cancel",
        &args,
        &[refund.clone(), handback.clone()]
    ));
    for (field, bad) in [
        ("leg_id", json!("any")),
        ("payment_ref", Value::Null),
        ("amount_minor", json!(0)),
        ("tender_from", json!("card")),
        ("tender_to", json!("card")),
        ("direction", json!("payout")),
    ] {
        let mut leg = refund.clone();
        leg[field] = bad;
        assert!(!money_legs_fit("order.cancel", &args, &[leg]), "{field}");
    }
    let mut leg = handback;
    leg["tender_from"] = json!("card");
    assert!(!money_legs_fit("order.cancel", &args, &[leg]));
}

#[test]
fn cash_refund_refuses_a_drawer_in_another_currency() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let f = paid_fixture();
    sql(&f,&format!("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,check_in_time,currency,created_at,updated_at)
        VALUES('other-shift','other','{BRANCH}','{TERMINAL}','cashier','active','{AT}','CHF','{AT}','{AT}');
        INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,currency,opened_at,created_at,updated_at)
        VALUES('other','other-shift','other','{BRANCH}','{TERMINAL}','CHF','{AT}','{AT}','{AT}')"));
    assert_money_refused(
        &f,
        &refund_preview(425, "cash"),
        DENIED,
        Some("refund_drawer_required"),
    );
}

#[test]
fn committed_payment_survives_session_result_limit() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = paid_fixture();
    open_drawer(&f);
    let (run, p, snap) = preview_and_intent(&mut f, &refund_preview(425, "cash"));
    let done = run_apply(&f, &run, p, &snap).unwrap();
    assert_eq!(done["status"], "done");
    f.executor
        .db
        .conn
        .execute(
            "UPDATE support_session_state SET result_bytes=?1",
            [contracts::cap("accountability", "sessionResultBytes") - 1],
        )
        .unwrap();
    f.executor.finish(&run, done.clone(), f.now).unwrap();
    let saved: String = f
        .executor
        .db
        .conn
        .query_row(
            "SELECT result_json FROM support_accepted_commands WHERE command_id=?1",
            [&run.command_id],
            |r| r.get(0),
        )
        .unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["data"]["status"], "done");
    assert_eq!(saved["data"]["effect"], done["effect"]);
    assert!(saved["data"].get("snapshot_ref").is_none());
}
